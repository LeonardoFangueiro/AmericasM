//! Client JavaScript resources: FiveM's client JS API over the Lua runtime, and Lua and
//! JavaScript in one resource.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use americasm_resources::ResourceBundle;
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_script_qjs::QuickJsLoader;
use americasm_scripting::{InMemoryHostApi, ScriptEvent, ScriptRuntime, ScriptSide, ScriptValue};

fn resource(label: &str, name: &str, files: &[(&str, &str)]) -> (PathBuf, ResourceBundle) {
    let dir = std::env::temp_dir().join(format!(
        "am_qjs_{label}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("client")).unwrap();
    let list: Vec<String> = files.iter().map(|(p, _)| format!("\"{p}\"")).collect();
    fs::write(
        dir.join("resource.toml"),
        format!(
            "[resource]\nname = \"{name}\"\nversion = \"1.0.0\"\n[scripts]\nclient = [{}]\n",
            list.join(", ")
        ),
    )
    .unwrap();
    for (p, text) in files {
        fs::write(dir.join(p), text).unwrap();
    }
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    (dir, bundle)
}

fn runtime() -> LuaScriptRuntime {
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Client,
        LuaSandboxConfig {
            hard_budget_us: 200_000,
            ..LuaSandboxConfig::default()
        },
    );
    rt.set_client_js_loader(Some(Arc::new(QuickJsLoader::new())));
    rt
}

fn texts(host: &InMemoryHostApi) -> Vec<String> {
    host.drain_logs().into_iter().map(|(_, t)| t).collect()
}

#[test]
fn fivem_client_javascript_runs_with_lua_in_one_resource() {
    let (dir, bundle) = resource(
        "mixed",
        "mixed",
        &[
            (
                "client/a.lua",
                r#"
AddEventHandler("toLua", function(a, b)
    print("lua got " .. a .. " " .. tostring(b))
end)
function LuaAdd(a, b) return a + b, "two" end
"#,
            ),
            (
                "client/b.js",
                r#"
on("fromLua", (n, obj) => {
  console.log(`js got ${n} ${obj.x} ${typeof obj}`);
});
exports("jsDouble", (n) => n * 2);
const r = LuaAdd(2, 3);
console.log("LuaAdd", JSON.stringify(r));
let frames = 0;
const tick = setTick(() => {
  frames++;
  if (frames === 3) { console.log("three frames"); clearTick(tick); }
});
(async () => {
  await Wait(100);
  console.log("waited", frames >= 3);
})();
setTimeout((x) => console.log("timeout", x), 50, "arg");
"#,
            ),
        ],
    );
    let host = InMemoryHostApi::new();
    let mut rt = runtime();
    rt.load_resource(&bundle, &host)
        .expect("a mixed resource loads");
    let ev = |name: &str, args: Vec<ScriptValue>| ScriptEvent {
        name: name.to_owned(),
        args,
        source: None,
    };
    rt.dispatch_event(
        &ev(
            "toLua",
            vec![ScriptValue::Str("hi".into()), ScriptValue::Bool(true)],
        ),
        &host,
    )
    .unwrap();
    rt.dispatch_event(
        &ev(
            "fromLua",
            vec![
                ScriptValue::Int(7),
                ScriptValue::Map(std::collections::BTreeMap::from([(
                    "x".to_owned(),
                    ScriptValue::Int(1),
                )])),
            ],
        ),
        &host,
    )
    .unwrap();
    for _ in 0..10 {
        rt.tick(16, &host).unwrap();
    }
    let logs = texts(&host);
    for want in [
        "lua got hi true",
        "js got 7 1 object",
        "LuaAdd [5,\"two\"]",
        "three frames",
        "timeout arg",
        "waited true",
    ] {
        assert!(
            logs.iter().any(|l| l == want),
            "missing {want:?} in {logs:?}"
        );
    }
    rt.unload_resource("mixed").unwrap();
    // Loading it again after a stop works (nothing left behind).
    rt.load_resource(&bundle, &host).expect("loads again");
    rt.unload_resource("mixed").unwrap();
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn errors_name_the_file_and_a_runaway_loop_is_stopped() {
    let (dir, bundle) = resource(
        "errors",
        "errs",
        &[(
            "client/main.js",
            "on('boom', () => { null.x; });\non('spin', () => { for (;;) {} });\nconsole.log('loaded');\n",
        )],
    );
    let host = InMemoryHostApi::new();
    let mut rt = runtime();
    rt.load_resource(&bundle, &host).unwrap();
    let ev = |name: &str| ScriptEvent {
        name: name.to_owned(),
        args: Vec::new(),
        source: None,
    };
    let err = rt.dispatch_event(&ev("boom"), &host);
    let text = format!("{err:?}");
    assert!(text.contains("main.js"), "{text}");
    let started = std::time::Instant::now();
    let _ = rt.dispatch_event(&ev("spin"), &host);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "a runaway loop is stopped"
    );
    let _ = fs::remove_dir_all(dir);

    let (dir, bundle) = resource("syntax", "syn", &[("client/main.js", "let = ;\n")]);
    let mut rt = runtime();
    let err = rt.load_resource(&bundle, &host).unwrap_err().to_string();
    assert!(err.contains("client/main.js"), "{err}");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn without_a_loader_client_javascript_is_refused_plainly() {
    let (dir, bundle) = resource("refused", "refused", &[("client/main.js", "1;")]);
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, LuaSandboxConfig::default());
    let err = rt.load_resource(&bundle, &host).unwrap_err().to_string();
    assert!(err.contains("client JavaScript"), "{err}");
    let _ = fs::remove_dir_all(dir);
}
