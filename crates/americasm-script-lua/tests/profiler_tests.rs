//! `profiler record` sees each resource's script calls and the scopes scripts mark.

use std::fs;

use americasm_resources::ResourceBundle;
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_scripting::{InMemoryHostApi, ScriptRuntime, ScriptSide, profiler};

#[test]
fn a_recording_shows_resources_and_script_scopes() {
    let dir = std::env::temp_dir().join(format!("am_profiler_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("server")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"prof-demo\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\"]\n",
    )
    .unwrap();
    fs::write(
        dir.join("server/main.lua"),
        r#"
CreateThread(function()
    while true do
        ProfilerEnterScope("busy work")
        local x = 0
        for i = 1, 2000 do x = x + i end
        ProfilerExitScope()
        recording = ProfilerIsRecording()
        Wait(0)
    end
end)
"#,
    )
    .unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        LuaSandboxConfig {
            hard_budget_us: 200_000,
            ..LuaSandboxConfig::default()
        },
    );
    rt.load_resource(&bundle, &host).unwrap();
    profiler::start(10);
    for _ in 0..5 {
        rt.tick(16, &host).unwrap();
    }
    profiler::stop();
    let rec = profiler::last().expect("a recording");
    let mine: Vec<_> = rec.spans.iter().filter(|s| s.resource == "prof-demo").collect();
    assert!(mine.iter().filter(|s| s.name == "thread").count() >= 5, "{mine:?}");
    assert!(mine.iter().any(|s| s.name == "scope:busy work"), "{mine:?}");
    assert!(rec.totals().iter().any(|t| t.resource == "prof-demo" && t.calls >= 5));
    let _ = fs::remove_dir_all(&dir);
}
