//! Lua and Node.js resources calling each other: exports, events, callbacks, errors and
//! promises, with the values that cross between them. Needs `node` 22 or newer on the PATH (or
//! `AMERICASM_NODE`); without it the test is skipped, unless `AMERICASM_NODE_TESTS` is set, when
//! it fails.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use americasm_resources::ResourceBundle;
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_script_node::NodeLoader;
use americasm_scripting::{
    DbBridge, DbRow, DbValue, InMemoryHostApi, OutboundEvent, ScriptEvent, ScriptRuntime,
    ScriptSide, ScriptValue,
};

/// Far above the few milliseconds an export may be awaited, even on a busy test machine, and far
/// below the 10 s a call to Node may take in all.
const FROZEN: Duration = Duration::from_secs(2);

fn node_or_skip() -> Option<PathBuf> {
    let node =
        americasm_script_node::node_command(&std::env::var("AMERICASM_NODE").unwrap_or_default());
    if americasm_script_node::check_node(&node).is_err() {
        assert!(
            std::env::var_os("AMERICASM_NODE_TESTS").is_none(),
            "Node.js 22+ is missing"
        );
        eprintln!("skipped: no Node.js 22+");
        return None;
    }
    Some(node)
}

fn make_resource(
    dir: &Path,
    name: &str,
    files: &[(&str, &str)],
    server: &[&str],
) -> ResourceBundle {
    for (rel, text) in files {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    let list = server
        .iter()
        .map(|s| format!("\"{s}\""))
        .collect::<Vec<_>>()
        .join(", ");
    fs::write(
        dir.join("resource.toml"),
        format!(
            "[resource]\nname = \"{name}\"\nversion = \"1.0.0\"\n[scripts]\nserver = [{list}]\n"
        ),
    )
    .unwrap();
    ResourceBundle::load_from_dir(dir).unwrap()
}

/// Runs the local events the resources queued, as the server's resource manager does.
fn run_local_events(rt: &mut LuaScriptRuntime, host: &InMemoryHostApi) {
    for _ in 0..4 {
        let queued = host.drain_outbound_events();
        if queued.is_empty() {
            return;
        }
        for ev in queued {
            if let OutboundEvent::Local { name, args, .. } = ev {
                rt.dispatch_event(
                    &ScriptEvent {
                        name,
                        source: None,
                        args,
                    },
                    host,
                )
                .unwrap_or_else(|e| panic!("event: {e}"));
            }
        }
    }
}

fn map(pairs: &[(&str, ScriptValue)]) -> ScriptValue {
    ScriptValue::Map(
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect::<BTreeMap<_, _>>(),
    )
}

fn s(v: &str) -> ScriptValue {
    ScriptValue::Str(v.to_owned())
}

const LUA: &str = r#"
local seen = nil
exports('nested', function()
  return { id = 7, price = 2.5, whole = 3.0, tags = { 'a', 'b' }, inner = { ok = true },
           list = { { x = 1 }, { x = 2 } } }
end)
exports('echo', function(a, b, c) return { a = a, b = b, c = c } end)
exports('fail', function() error('lua says no') end)
exports('withCb', function(cb) return cb(20) + 1 end)
exports('callJs', function(v) return exports.shop:double(v) end)
exports('callJsAsync', function(v) return exports.shop:later(v) end)
exports('callJsRejects', function() return exports.shop:rejects() end)
exports('callJsThrow', function() return exports.shop:explode() end)
exports('callJsMissing', function() return exports.shop:nope() end)
exports('callJsCb', function() return exports.shop:applyTwice(function(x) return x + 3 end, 1) end)
exports('seen', function() return seen end)
AddEventHandler('lua:got', function(data) seen = data end)
exports('emitToJs', function()
  TriggerEvent('js:got', { list = { 1, 2.5, 'x', { deep = { n = 1 } } }, flag = false, name = 'lucia' })
end)
"#;

const JS: &str = r#"
let last = null;
exports('double', (v) => ({ v: v * 2, arr: [1, 2.5, null, 'x'], obj: { deep: { n: 1 } }, none: undefined }));
exports('later', async (v) => { await null; return v + 1; });
exports('rejects', async () => { await null; throw new Error('async js says no'); });
exports('explode', () => { throw new Error('js says no'); });
exports('applyTwice', (f, x) => f(f(x)));
exports('fromLua', () => exports.bank.nested());
exports('echoLua', () => exports.bank.echo(1, undefined, { k: [true, null] }));
exports('luaFails', () => {
  try { exports.bank.fail(); return 'no error'; } catch (e) { return String(e.message); }
});
exports('passCb', () => exports.bank.withCb((x) => x * 2));
exports('laterLua', async (v) => { await null; return exports.bank.echo(v); });
exports('viaLuaAsync', () => exports.bank.callJsAsync(1));
exports('viaOwnLua', () => OwnLater(1));
exports('last', () => last);
on('js:got', (data) => { last = data; });
exports('emitToLua', () => emit('lua:got', { a: [1, { b: 2 }], s: 'x', f: 1.5 }));
"#;

#[test]
fn lua_and_node_resources_call_each_other() {
    let Some(node) = node_or_skip() else { return };
    let root = std::env::temp_dir().join(format!("americasm_node_interop_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let bank = make_resource(
        &root.join("bank"),
        "bank",
        &[("server/main.lua", LUA)],
        &["server/main.lua"],
    );
    let shop = make_resource(
        &root.join("shop"),
        "shop",
        &[
            (
                "server/own.lua",
                "function OwnLater(v) return exports.shop:later(v) end",
            ),
            ("server/main.js", JS),
        ],
        &["server/own.lua", "server/main.js"],
    );
    let host = InMemoryHostApi::new();
    let config = LuaSandboxConfig {
        hard_budget_us: 200_000,
        ..LuaSandboxConfig::default()
    };
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config);
    rt.set_node_loader(Some(Arc::new(NodeLoader { node })));
    rt.load_resource(&bank, &host).unwrap();
    rt.load_resource(&shop, &host)
        .unwrap_or_else(|e| panic!("load: {e}"));
    let mut call =
        |res: &str, name: &str, args: Vec<ScriptValue>| rt.call_export(res, name, args, &host);
    let err = |r: Result<ScriptValue, americasm_scripting::ScriptError>| match r {
        Ok(v) => panic!("expected an error, got {v:?}"),
        Err(e) => e.to_string(),
    };

    // Lua calls a JavaScript export. `undefined` fields drop out; a `null` inside an array is a
    // hole in the Lua table, which then has gaps and comes back as an object keyed "1", "2", "4".
    assert_eq!(
        call("bank", "callJs", vec![ScriptValue::Int(21)]).unwrap(),
        map(&[
            ("v", ScriptValue::Int(42)),
            (
                "arr",
                map(&[
                    ("1", ScriptValue::Int(1)),
                    ("2", ScriptValue::Float(2.5)),
                    ("4", s("x")),
                ]),
            ),
            ("obj", map(&[("deep", map(&[("n", ScriptValue::Int(1))]))])),
        ])
    );

    // JavaScript calls a Lua export. JavaScript has one number type, so Lua's 3.0 comes back
    // as the integer 3.
    assert_eq!(
        call("shop", "fromLua", vec![]).unwrap(),
        map(&[
            ("id", ScriptValue::Int(7)),
            ("price", ScriptValue::Float(2.5)),
            ("whole", ScriptValue::Int(3)),
            ("tags", ScriptValue::Array(vec![s("a"), s("b")])),
            ("inner", map(&[("ok", ScriptValue::Bool(true))])),
            (
                "list",
                ScriptValue::Array(vec![
                    map(&[("x", ScriptValue::Int(1))]),
                    map(&[("x", ScriptValue::Int(2))]),
                ]),
            ),
        ])
    );
    // `undefined` and `null` arguments arrive as nil without moving the later ones; a trailing
    // `null` in an array is dropped.
    assert_eq!(
        call("shop", "echoLua", vec![]).unwrap(),
        map(&[
            ("a", ScriptValue::Int(1)),
            (
                "c",
                map(&[("k", ScriptValue::Array(vec![ScriptValue::Bool(true)]))])
            ),
        ])
    );

    // A promise an export returns is awaited for the caller, and the export may call the
    // server while it runs.
    assert_eq!(
        call("bank", "callJsAsync", vec![ScriptValue::Int(41)]).unwrap(),
        ScriptValue::Int(42)
    );
    assert_eq!(
        call("shop", "laterLua", vec![ScriptValue::Int(5)]).unwrap(),
        map(&[("a", ScriptValue::Int(5))])
    );
    let e = err(call("bank", "callJsRejects", vec![]));
    assert!(e.contains("export 'shop:rejects' failed"), "{e}");
    assert!(e.contains("async js says no"), "{e}");
    // A call back into a resource that is waiting on the server: through another Lua resource
    // it is a cycle; through the resource's own Lua the promise cannot settle, so the caller
    // gets nil when the short wait runs out.
    let e = err(call("shop", "viaLuaAsync", vec![]));
    assert!(e.contains("cycle calling 'shop:later'"), "{e}");
    let started = Instant::now();
    assert_eq!(
        call("shop", "viaOwnLua", vec![]).unwrap(),
        ScriptValue::Null
    );
    assert!(started.elapsed() < FROZEN, "{:?}", started.elapsed());

    // Errors name the export that failed, in both directions.
    let e = err(call("bank", "callJsThrow", vec![]));
    assert!(e.contains("export 'shop:explode' failed"), "{e}");
    assert!(e.contains("js says no"), "{e}");
    assert!(e.contains("export 'bank:callJsThrow' failed"), "{e}");
    let e = err(call("bank", "callJsMissing", vec![]));
    assert!(e.contains("export 'shop:nope' not found"), "{e}");
    let caught = call("shop", "luaFails", vec![]).unwrap();
    let ScriptValue::Str(caught) = caught else {
        panic!("{caught:?}")
    };
    assert!(caught.contains("export 'bank:fail' failed"), "{caught}");
    assert!(caught.contains("lua says no"), "{caught}");

    // Functions cross between resources in both directions, as FiveM function references.
    assert_eq!(call("shop", "passCb", vec![]).unwrap(), ScriptValue::Int(41));
    assert_eq!(call("bank", "callJsCb", vec![]).unwrap(), ScriptValue::Int(7));
    drop(call);

    // Events carry nested values both ways.
    rt.call_export("shop", "emitToLua", vec![], &host).unwrap();
    rt.call_export("bank", "emitToJs", vec![], &host).unwrap();
    run_local_events(&mut rt, &host);
    assert_eq!(
        rt.call_export("bank", "seen", vec![], &host).unwrap(),
        map(&[
            (
                "a",
                ScriptValue::Array(vec![
                    ScriptValue::Int(1),
                    map(&[("b", ScriptValue::Int(2))])
                ]),
            ),
            ("s", s("x")),
            ("f", ScriptValue::Float(1.5)),
        ])
    );
    assert_eq!(
        rt.call_export("shop", "last", vec![], &host).unwrap(),
        map(&[
            (
                "list",
                ScriptValue::Array(vec![
                    ScriptValue::Int(1),
                    ScriptValue::Float(2.5),
                    s("x"),
                    map(&[("deep", map(&[("n", ScriptValue::Int(1))]))]),
                ]),
            ),
            ("flag", ScriptValue::Bool(false)),
            ("name", s("lucia")),
        ])
    );

    rt.unload_resource_with_host("shop", &host).unwrap();
    let _ = fs::remove_dir_all(&root);
}

/// A database with one row, for the real `MySQL` library.
struct OneRowDb;

impl DbBridge for OneRowDb {
    fn query(&self, _: &str, _: &str, _: &[DbValue]) -> Result<Vec<DbRow>, String> {
        Ok(vec![vec![(
            "name".to_owned(),
            DbValue::Text("Medkit".to_owned()),
        )]])
    }

    fn execute(&self, _: &str, _: &str, _: &[DbValue]) -> Result<u64, String> {
        Ok(1)
    }
}

#[test]
fn an_export_awaiting_a_mysql_callback_does_not_freeze_the_server() {
    let Some(node) = node_or_skip() else { return };
    let root = std::env::temp_dir().join(format!("americasm_node_mysql_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let mysql = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../resources/americasm-mysql/lib/MySQL.lua"
    );
    let mysql = fs::read_to_string(mysql).unwrap();
    let items = make_resource(
        &root.join("items"),
        "items",
        &[
            ("lib/MySQL.lua", &mysql),
            (
                "server/own.lua",
                "function QueryItems(cb) MySQL.query('SELECT name FROM items', {}, cb) end",
            ),
            (
                "server/main.js",
                r#"
let loaded = null;
exports('load', async () => {
  loaded = await new Promise((done) => QueryItems(done));
  emit('items:loaded', loaded);
  return loaded;
});
exports('loaded', () => loaded);
exports('lateFail', async () => { await Wait(50); throw new Error('too late'); });
"#,
            ),
        ],
        &["lib/MySQL.lua", "server/own.lua", "server/main.js"],
    );
    let host = InMemoryHostApi::new();
    host.set_db_bridge(Some(Arc::new(OneRowDb)));
    let config = LuaSandboxConfig {
        hard_budget_us: 200_000,
        ..LuaSandboxConfig::default()
    };
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config);
    rt.set_node_loader(Some(Arc::new(NodeLoader { node })));
    rt.load_resource(&items, &host)
        .unwrap_or_else(|e| panic!("load: {e}"));
    let _ = host.drain_logs();

    // The callback runs on a later tick, so the caller gets nil at once instead of a server
    // that stands still until the 10 s call limit.
    for name in ["load", "load", "lateFail"] {
        let started = Instant::now();
        let got = rt
            .call_export("items", name, vec![], &host)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let took = started.elapsed();
        assert_eq!(got, ScriptValue::Null, "{name}");
        assert!(took < FROZEN, "{name} held the server for {took:?}");
        eprintln!("{name}: {took:?}");
    }

    // The export goes on: the rows arrive over the next ticks, and so does its event.
    let want = ScriptValue::Array(vec![map(&[("name", s("Medkit"))])]);
    let mut logs = Vec::new();
    let mut event = None;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline
        && !(event.is_some() && logs.iter().any(|l: &String| l.contains("too late")))
    {
        rt.tick(16, &host).unwrap();
        for ev in host.drain_outbound_events() {
            if let OutboundEvent::Local { name, args, .. } = ev
                && name == "items:loaded"
            {
                event = Some(args);
            }
        }
        logs.extend(host.drain_logs().into_iter().map(|(_, m)| m));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(event, Some(vec![want.clone()]));
    assert_eq!(
        rt.call_export("items", "loaded", vec![], &host).unwrap(),
        want
    );
    // The console says why the caller got nil, once per export, and a late error is not lost.
    let warned = |name: &str| {
        logs.iter()
            .filter(|l| l.contains(&format!("export '{name}' returned a Promise")))
            .count()
    };
    assert_eq!((warned("load"), warned("lateFail")), (1, 1), "{logs:?}");
    assert!(logs.iter().any(|l| l.contains("too late")), "{logs:?}");

    rt.unload_resource_with_host("items", &host).unwrap();
    let _ = fs::remove_dir_all(&root);
}
