//! Runs JavaScript server scripts with Node.js over a resource's Lua API. Needs `node` 22 or
//! newer on the PATH (or `AMERICASM_NODE`); without it the test is skipped, unless
//! `AMERICASM_NODE_TESTS` is set, when it fails.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use americasm_proto::PlayerId;
use americasm_resources::ResourceBundle;
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_script_node::NodeLoader;
use americasm_scripting::{
    InMemoryHostApi, OutboundEvent, ScriptEvent, ScriptRuntime, ScriptSide, ScriptValue,
};

fn make_resource(dir: &Path, name: &str, files: &[(&str, &str)], server: &[&str]) -> ResourceBundle {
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

fn logs(host: &InMemoryHostApi, out: &mut Vec<String>) {
    out.extend(host.drain_logs().into_iter().map(|(_, line)| line));
}

const JS: &str = r#"
const os = require('os');
const { greet } = require('./lib/greet.cjs');
const dep = require('tiny-dep');
let hits = 0;
onNet('js:hello', (name, n) => {
  console.log(`hi ${name} ${n + 1} from ${source}`);
});
onNet('js:net', (a) => {
  emitNet('js:reply', source, a * 2);
});
on('js:lua', () => {
  const times = MakeTimes(6);
  console.log(`lua says ${times(7)} ${typeof os.cpus}`);
  SetPlayerStatePrivate(7, 'js:salary');
  SetStateBag('player:7', 'js:salary', 5, true);
  console.log(`bank ${exports.bank.balance(4)} ${greet('node')} ${dep()}`);
});
on('js:throw', () => { throw new Error('boom'); });
exports('twice', (x) => x * 2);
exports('hits', () => ++hits);
RegisterCommand('jscmd', (src, args, raw) => {
  console.log(`cmd ${src} ${args.length} ${raw}`);
}, false);
setTimeout(() => {
  emit('js:later', 1, { a: [1, 2] });
  console.log('timer ran');
}, 20);
let ticked = 0;
const t = setTick(async () => {
  ticked++;
  if (ticked === 2) { clearTick(t); await Wait(5); console.log('tick done'); }
});
"#;

#[test]
fn node_scripts_run_over_the_lua_api() {
    let node = americasm_script_node::node_command(
        &std::env::var("AMERICASM_NODE").unwrap_or_default(),
    );
    if americasm_script_node::check_node(&node).is_err() {
        assert!(
            std::env::var_os("AMERICASM_NODE_TESTS").is_none(),
            "Node.js 22+ is missing"
        );
        eprintln!("skipped: no Node.js 22+");
        return;
    }
    let root = std::env::temp_dir().join(format!("americasm_node_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let bank = make_resource(
        &root.join("bank"),
        "bank",
        &[(
            "server/main.lua",
            "exports('balance', function(p) return p * 10 end)\n\
             exports('shop', function() return exports.js:twice(21) end)",
        )],
        &["server/main.lua"],
    );
    let js = make_resource(
        &root.join("js"),
        "js",
        &[
            (
                "server/main.lua",
                "function MakeTimes(k) return function(x) return x * k end end",
            ),
            ("server/main.js", JS),
            (
                "lib/greet.cjs",
                "exports.greet = (n) => `hello ${n}`;",
            ),
            // A package as npm leaves it (no install runs: node_modules exists).
            ("package.json", r#"{"name":"js","dependencies":{"tiny-dep":"1.0.0"}}"#),
            (
                "node_modules/tiny-dep/package.json",
                r#"{"name":"tiny-dep","version":"1.0.0","main":"index.js"}"#,
            ),
            ("node_modules/tiny-dep/index.js", "module.exports = () => 'dep ok';"),
        ],
        &["server/main.lua", "server/main.js"],
    );

    let host = InMemoryHostApi::new();
    let config = LuaSandboxConfig {
        hard_budget_us: 200_000,
        ..LuaSandboxConfig::default()
    };

    // Without a loader a resource with JavaScript does not start.
    let mut plain = LuaScriptRuntime::new(ScriptSide::Server, config);
    let refused = plain.load_resource(&js, &host).unwrap_err().to_string();
    assert!(refused.contains("allow_node_resources"), "{refused}");

    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config);
    rt.set_node_loader(Some(Arc::new(NodeLoader { node: node.clone() })));
    rt.load_resource(&bank, &host).unwrap();
    rt.load_resource(&js, &host)
        .unwrap_or_else(|e| panic!("load: {e}"));
    let mut out = Vec::new();
    logs(&host, &mut out);

    for (name, source, args) in [
        (
            "js:hello",
            Some(PlayerId(7)),
            vec![ScriptValue::Str("Lucia".into()), ScriptValue::Int(1)],
        ),
        ("js:lua", None, vec![]),
        ("js:throw", None, vec![]),
    ] {
        let r = rt.dispatch_event(
            &ScriptEvent {
                name: name.to_owned(),
                source,
                args,
            },
            &host,
        );
        if name == "js:throw" {
            let e = format!("{r:?}");
            assert!(e.contains("boom"), "{e}");
        } else {
            r.unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        logs(&host, &mut out);
    }
    assert!(
        rt.dispatch_command(PlayerId(3), "jscmd", &["a".to_owned(), "b".to_owned()], "jscmd a b", &host)
            .unwrap()
    );
    logs(&host, &mut out);

    assert_eq!(
        host.drain_private_state_keys(),
        [(PlayerId(7), "js:salary".to_owned(), true)]
    );

    // A Lua resource calls the JavaScript export, and its state is kept between calls.
    assert_eq!(
        rt.call_export("bank", "shop", vec![], &host).unwrap(),
        ScriptValue::Int(42)
    );
    rt.call_export("js", "hits", vec![], &host).unwrap();
    assert_eq!(
        rt.call_export("js", "hits", vec![], &host).unwrap(),
        ScriptValue::Int(2)
    );

    // Calls Node makes on its own (timers, ticks) are served on later ticks.
    let mut events = Vec::new();
    for _ in 0..40 {
        rt.tick(16, &host).unwrap();
        logs(&host, &mut out);
        events.extend(host.drain_outbound_events());
        std::thread::sleep(Duration::from_millis(10));
    }
    let all = out.join("\n");
    for want in [
        "hi Lucia 2 from 7",
        "lua says 42 function",
        "bank 40 hello node dep ok",
        "cmd 3 2 jscmd a b",
        "timer ran",
        "tick done",
    ] {
        assert!(all.contains(want), "no {want:?} in:\n{all}");
    }
    let later = events
        .iter()
        .find_map(|e| match e {
            OutboundEvent::Local { name, args, .. } if name == "js:later" => Some(args),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no event from the timer in {events:?}"));
    assert_eq!(later[0], ScriptValue::Int(1));

    // Stopping the resource stops its Node process.
    rt.unload_resource_with_host("js", &host).unwrap();
    let _ = fs::remove_dir_all(&root);
    let _: PathBuf = node;
}

#[test]
fn node_resources_load_from_a_relative_resources_dir() {
    // Servers usually set `resources_dir = "resources"`, so the resource folder is relative.
    let node = americasm_script_node::node_command(
        &std::env::var("AMERICASM_NODE").unwrap_or_default(),
    );
    if americasm_script_node::check_node(&node).is_err() {
        assert!(
            std::env::var_os("AMERICASM_NODE_TESTS").is_none(),
            "Node.js 22+ is missing"
        );
        eprintln!("skipped: no Node.js 22+");
        return;
    }
    let rel = PathBuf::from(format!("node-rel-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&rel);
    let js = make_resource(
        &rel.join("rel"),
        "rel",
        &[
            ("server/main.js", "const { v } = require('./lib/v.cjs'); console.log(`rel up ${v}`);"),
            ("lib/v.cjs", "exports.v = 7;"),
        ],
        &["server/main.js"],
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    rt.set_node_loader(Some(Arc::new(NodeLoader { node })));
    let loaded = rt.load_resource(&js, &host);
    let mut out = Vec::new();
    logs(&host, &mut out);
    let _ = fs::remove_dir_all(&rel);
    loaded.unwrap_or_else(|e| panic!("load: {e}"));
    assert!(out.iter().any(|l| l.contains("rel up 7")), "{out:?}");
}

#[test]
fn typescript_server_scripts_run_with_their_types_stripped() {
    let node = americasm_script_node::node_command(
        &std::env::var("AMERICASM_NODE").unwrap_or_default(),
    );
    if americasm_script_node::check_node(&node).is_err() {
        assert!(
            std::env::var_os("AMERICASM_NODE_TESTS").is_none(),
            "Node.js 22+ is missing"
        );
        eprintln!("skipped: no Node.js 22+");
        return;
    }
    let root = std::env::temp_dir().join(format!("americasm_node_ts_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let ts = make_resource(
        &root.join("ts"),
        "ts",
        &[
            (
                "server/main.ts",
                "interface Pay { to: number; amount: number }\n\
                 const { fee } = require('./lib/fee.cts') as { fee: (n: number) => number };\n\
                 function pay(p: Pay): string { return `${p.to}:${p.amount - fee(p.amount)}`; }\n\
                 on('ts:pay', (to: number, amount: number) => console.log(`paid ${pay({ to, amount })}`));\n\
                 exports('typed', (n: number): number => n + 1);",
            ),
            (
                "lib/fee.cts",
                "exports.fee = (n: number): number => n / 10;",
            ),
            (
                "server/late.mts",
                "const when: string = 'module';\nconsole.log(`ts ${when} up`);",
            ),
            ("types/api.d.ts", "declare function on(name: string, cb: Function): void;"),
        ],
        &["server/main.ts", "server/late.mts", "types/api.d.ts"],
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    rt.set_node_loader(Some(Arc::new(NodeLoader { node })));
    let loaded = rt.load_resource(&ts, &host);
    let mut out = Vec::new();
    logs(&host, &mut out);
    loaded.unwrap_or_else(|e| panic!("load: {e}\n{out:?}"));
    rt.dispatch_event(
        &ScriptEvent {
            name: "ts:pay".to_owned(),
            source: None,
            args: vec![ScriptValue::Int(4), ScriptValue::Int(50)],
        },
        &host,
    )
    .unwrap();
    logs(&host, &mut out);
    assert_eq!(
        rt.call_export("ts", "typed", vec![ScriptValue::Int(41)], &host).unwrap(),
        ScriptValue::Int(42)
    );
    let all = out.join("\n");
    for want in ["ts module up", "paid 4:45"] {
        assert!(all.contains(want), "no {want:?} in:\n{all}");
    }
    rt.unload_resource_with_host("ts", &host).unwrap();
    let _ = fs::remove_dir_all(&root);
}

fn node_or_skip() -> Option<PathBuf> {
    let node =
        americasm_script_node::node_command(&std::env::var("AMERICASM_NODE").unwrap_or_default());
    match americasm_script_node::check_node(&node) {
        Ok(_) => Some(node),
        Err(_) => {
            assert!(
                std::env::var_os("AMERICASM_NODE_TESTS").is_none(),
                "Node.js 22+ is missing"
            );
            eprintln!("skipped: no Node.js 22+");
            None
        }
    }
}

/// Node's built-in type stripping, which `.ts` modules need (22.18+, on by default).
fn node_strips_types(node: &Path) -> bool {
    std::process::Command::new(node)
        .args(["-p", "process.features.typescript ? 1 : 0"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() != "0")
}

#[test]
fn typescript_modules_import_each_other_by_typescript_paths() {
    let Some(node) = node_or_skip() else { return };
    if !node_strips_types(&node) {
        eprintln!("skipped: Node.js without built-in type stripping");
        return;
    }
    let root = std::env::temp_dir().join(format!("americasm_node_tsmod_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let ts = make_resource(
        &root.join("tsmod"),
        "tsmod",
        &[
            (
                "server/main.ts",
                "import { add } from './math';\n\
                 import { label } from './text.js';\n\
                 import { unit } from './units';\n\
                 const total: number = add(2, 3);\n\
                 console.log(`${label('sum')} ${total}${unit}`);\n\
                 on('tsmod:boom', (): void => { throw new Error(`bad ${total}`); });\n\
                 export {};\n",
            ),
            (
                "server/math.ts",
                "export function add(a: number, b: number): number { return a + b; }\n",
            ),
            (
                "server/text.ts",
                "export const label = (s: string): string => `[${s}]`;\n",
            ),
            (
                "server/units/index.ts",
                "export const unit: string = 'kg';\n",
            ),
        ],
        &["server/main.ts"],
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    rt.set_node_loader(Some(Arc::new(NodeLoader { node })));
    let loaded = rt.load_resource(&ts, &host);
    let mut out = Vec::new();
    logs(&host, &mut out);
    loaded.unwrap_or_else(|e| panic!("load: {e}\n{out:?}"));
    // An error thrown in a .ts module points at the .ts file and line.
    if let Err(e) = rt.dispatch_event(
        &ScriptEvent {
            name: "tsmod:boom".to_owned(),
            source: None,
            args: vec![],
        },
        &host,
    ) {
        out.push(e.to_string());
    }
    logs(&host, &mut out);
    let all = out.join("\n");
    assert!(all.contains("[sum] 5kg"), "{all}");
    assert!(all.contains("main.ts:6"), "no main.ts:6 in:\n{all}");
    rt.unload_resource_with_host("tsmod", &host).unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn typescript_syntax_errors_name_the_file_and_line() {
    let Some(node) = node_or_skip() else { return };
    let root = std::env::temp_dir().join(format!("americasm_node_tsbad_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let ts = make_resource(
        &root.join("tsbad"),
        "tsbad",
        &[(
            "server/broken.ts",
            "const ok: number = 1;\nfunction f(x: string {\n  return x;\n}\n",
        )],
        &["server/broken.ts"],
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    rt.set_node_loader(Some(Arc::new(NodeLoader { node })));
    let err = rt
        .load_resource(&ts, &host)
        .expect_err("a syntax error must fail the load")
        .to_string();
    let _ = fs::remove_dir_all(&root);
    // Only the part of the path below the temp folder: Windows runners hand out %TEMP% in its
    // short 8.3 form (C:\Users\RUNNER~1\...) while Node reports the long one
    // (C:\Users\runneradmin\...), so the two prefixes differ for the same file.
    let want = format!(
        "{}:2",
        Path::new(&format!("americasm_node_tsbad_{}", std::process::id()))
            .join("tsbad")
            .join("server")
            .join("broken.ts")
            .display()
    );
    assert!(err.contains(&want), "no {want:?} in:\n{err}");
    assert!(err.contains("SyntaxError"), "{err}");
}
