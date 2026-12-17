//! NUI callbacks whose handler answers later (`cb` called after the handler returned, the way
//! pages expect it when a script asks the server first).

use std::fs;

use americasm_resources::ResourceBundle;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_script_lua::{LuaScriptRuntime, NuiCallbackOutcome};
use americasm_scripting::{InMemoryHostApi, ScriptEvent, ScriptRuntime, ScriptSide};

fn runtime_with(name: &str, script: &str) -> (std::path::PathBuf, LuaScriptRuntime, InMemoryHostApi) {
    let dir = std::env::temp_dir().join(format!("am_nui_deferred_{name}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("client")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        format!(
            "[resource]\napi_version = 2\nname = \"{name}\"\nversion = \"1.0.0\"\n\n[capabilities]\nnui = true\n\n[scripts]\nclient = [\"client/main.lua\"]\n"
        ),
    )
    .unwrap();
    fs::write(dir.join("client/main.lua"), script).unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Client,
        LuaSandboxConfig {
            hard_budget_us: 500_000,
            ..LuaSandboxConfig::default()
        },
    );
    rt.load_resource(&bundle, &host).unwrap();
    (dir, rt, host)
}

fn fire(rt: &mut LuaScriptRuntime, host: &InMemoryHostApi, name: &str) {
    rt.dispatch_event(
        &ScriptEvent {
            name: name.to_owned(),
            source: None,
            args: Vec::new(),
        },
        host,
    )
    .unwrap();
}

const SCRIPT: &str = r#"
local saved = {}
RegisterNUICallback("now", function(data, cb) cb({ got = data.n }) end)
RegisterNUICallback("ret", function(data) return { r = data.n } end)
RegisterNUICallback("later", function(data, cb) saved[#saved + 1] = { cb = cb, n = data.n } end)
RegisterNUICallback("never", function(data) end)
AddEventHandler("test:answer", function()
    for _, s in ipairs(saved) do
        s.cb({ late = s.n })
        s.cb({ ignored = true })
    end
    saved = {}
end)
AddEventHandler("test:garbage", function()
    for i = 1, 50000 do local t = { i, tostring(i) } end
end)
"#;

#[test]
fn a_handler_may_answer_later_and_replies_keep_their_request() {
    let (dir, mut rt, host) = runtime_with("later-ui", SCRIPT);
    let ask = |rt: &mut LuaScriptRuntime, cb: &str, n: u32, id: u64| {
        rt.dispatch_nui_callback_deferred(
            Some("later-ui"),
            cb,
            &format!(r#"{{"n":{n}}}"#),
            &host,
            ("later-ui".to_owned(), id),
        )
        .unwrap()
    };

    // Answered at once: `cb` called in the handler, or a value returned.
    assert_eq!(
        ask(&mut rt, "now", 5, 1),
        NuiCallbackOutcome::Reply {
            ok: true,
            json: r#"{"got":5}"#.to_owned()
        }
    );
    assert_eq!(
        ask(&mut rt, "ret", 6, 2),
        NuiCallbackOutcome::Reply {
            ok: true,
            json: r#"{"r":6}"#.to_owned()
        }
    );
    assert_eq!(ask(&mut rt, "missing", 0, 3), NuiCallbackOutcome::Unknown);

    // Answered later: both requests wait, nothing is ready yet.
    assert_eq!(ask(&mut rt, "later", 10, 4), NuiCallbackOutcome::Pending);
    assert_eq!(ask(&mut rt, "later", 11, 5), NuiCallbackOutcome::Pending);
    assert_eq!(rt.pending_nui_replies(), 2);
    assert!(rt.take_ready_nui_replies().is_empty());

    fire(&mut rt, &host, "test:answer");
    let mut ready = rt.take_ready_nui_replies();
    ready.sort_by_key(|((_, id), _, _)| *id);
    assert_eq!(
        ready,
        vec![
            (("later-ui".to_owned(), 4), true, r#"{"late":10}"#.to_owned()),
            (("later-ui".to_owned(), 5), true, r#"{"late":11}"#.to_owned()),
        ]
    );
    assert_eq!(rt.pending_nui_replies(), 0);
    assert!(rt.take_ready_nui_replies().is_empty());

    // The plain dispatch (no later answer) still replies `{}` at once.
    assert_eq!(
        rt.dispatch_nui_callback(Some("later-ui"), "later", r#"{"n":1}"#, &host)
            .unwrap(),
        (true, "{}".to_owned())
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_callback_that_never_answers_gets_an_empty_reply_once_cb_is_collected() {
    let (dir, mut rt, host) = runtime_with("never-ui", SCRIPT);
    assert_eq!(
        rt.dispatch_nui_callback_deferred(
            Some("never-ui"),
            "never",
            "{}",
            &host,
            ("never-ui".to_owned(), 9),
        )
        .unwrap(),
        NuiCallbackOutcome::Pending
    );
    let mut got = Vec::new();
    for _ in 0..50 {
        got = rt.take_ready_nui_replies();
        if !got.is_empty() {
            break;
        }
        fire(&mut rt, &host, "test:garbage");
    }
    assert_eq!(
        got,
        vec![(("never-ui".to_owned(), 9), true, "{}".to_owned())]
    );
    let _ = fs::remove_dir_all(dir);
}
