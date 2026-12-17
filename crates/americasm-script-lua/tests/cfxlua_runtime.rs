use std::fs;
use std::path::PathBuf;

use americasm_resources::ResourceBundle;
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_scripting::{InMemoryHostApi, ScriptRuntime, ScriptSide};

fn roomy_config() -> LuaSandboxConfig {
    LuaSandboxConfig {
        hard_budget_us: 200_000,
        ..LuaSandboxConfig::default()
    }
}

/// Builds a temp resource whose scripts for `side_key` are the given compat files, then `main.lua`.
fn build(label: &str, side_key: &str, files: &[&str]) -> (PathBuf, ResourceBundle) {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let compat_dir = repo_root.join("resources/americasm-compat-fivem");
    let dir = std::env::temp_dir().join(format!(
        "cta_lua_test_cfxlua_{label}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("scripts")).unwrap();
    let mut names = Vec::new();
    for (i, f) in files.iter().enumerate() {
        let name = format!("scripts/{i}_{}", f.replace('/', "_"));
        fs::copy(compat_dir.join(f), dir.join(&name)).unwrap();
        names.push(format!("\"{name}\""));
    }
    names.push("\"scripts/main.lua\"".to_owned());
    fs::write(
        dir.join("resource.toml"),
        format!(
            "[resource]\nname = \"cfxlua-{label}\"\nversion = \"1.0.0\"\n[scripts]\n{side_key} = [{}]\n",
            names.join(", ")
        ),
    )
    .unwrap();
    fs::write(
        dir.join("scripts/main.lua"),
        "local r = Compat.CfxLuaSelfTest(); assert(r.ok, table.concat(r.failures, '; ')); assert(type(vector3(1,2,3)) == 'vector3'); print('cfxlua ok')",
    )
    .unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    (dir, bundle)
}

fn run(label: &str, side: ScriptSide, side_key: &str, files: &[&str]) {
    let (dir, bundle) = build(label, side_key, files);
    let host = InMemoryHostApi::new();
    LuaScriptRuntime::new(side, roomy_config())
        .load_resource(&bundle, &host)
        .unwrap();
    let logs = format!("{:?}", host.drain_logs());
    assert!(logs.contains("cfxlua ok"), "logs: {logs}");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cfxlua_selftest_server() {
    run(
        "server",
        ScriptSide::Server,
        "server",
        &[
            "shared/compat.lua",
            "shared/cfxlua.lua",
            "server/compat.lua",
            "server/install.lua",
        ],
    );
}

#[test]
fn cfxlua_selftest_client() {
    run(
        "client",
        ScriptSide::Client,
        "client",
        &[
            "shared/compat.lua",
            "shared/cfxlua.lua",
            "client/compat.lua",
            "client/natives_named.lua",
            "client/install.lua",
        ],
    );
}
