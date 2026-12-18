//! Resources whose scripts are TypeScript: they compile as they start and run in the same Lua
//! sandbox as Lua scripts, next to Lua files, with errors that name the TypeScript line.

use std::path::{Path, PathBuf};

use americasm_proto::{PlayerIdentity, encode_ed25519_pubkey_hex};
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_scripting::{InMemoryHostApi, ScriptRuntime, ScriptSide, ScriptValue};
use americasm_server::resource_mgr::{ResourceManager, sign_resource_bundle};

mod common;

fn root(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "americasm-ts-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(dir.join("resources")).unwrap();
    dir
}

fn write(dir: &Path, files: &[(&str, &str)]) {
    for (rel, text) in files {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

const SHOP: &[(&str, &str)] = &[
    (
        "resource.toml",
        "[resource]\nname = \"shop\"\nversion = \"1.0.0\"\n\n\
         [scripts]\nshared = [\"shared/config.ts\"]\nserver = [\"server/old.lua\", \"server/main.ts\"]\n\
         client = [\"client/main.ts\"]\n\n\
         [exports]\nserver = [{ name = \"price\", params = [\"item: string\"], returns = \"integer\" }]\n",
    ),
    (
        "shared/config.ts",
        "const Config = { items: { bread: 3, water: 2 } as Record<string, number> };\n",
    ),
    ("server/old.lua", "Legacy = { tax = 1 }\n"),
    (
        "server/main.ts",
        "import { total } from \"./math\";\n\
         declare const Legacy: { tax: number };\n\n\
         exports(\"price\", (item: string) => total(Config.items[item] ?? 0, Legacy.tax));\n\
         exports(\"boom\", () => {\n  const missing = undefined as unknown as () => number;\n  return missing();\n});\n",
    ),
    (
        "server/math.ts",
        "export function total(base: number, tax: number): number {\n  return base + tax;\n}\n",
    ),
    (
        "client/main.ts",
        "let shown = 0;\nexports(\"show\", (): number => {\n  shown += 1;\n  return shown * Config.items.water;\n});\n",
    ),
];

fn manager(dir: &Path) -> ResourceManager {
    let mut mgr = ResourceManager::new(dir.join("resources"), common::roomy_lua());
    let (_, errors) = mgr.refresh();
    assert!(errors.is_empty(), "{errors:?}");
    mgr
}

#[test]
fn typescript_scripts_run_on_both_sides_next_to_lua() {
    let dir = root("run");
    write(&dir.join("resources/shop"), SHOP);
    write(
        &dir.join("resources/plain"),
        &[
            ("resource.toml", "[resource]\nname = \"plain\"\n[scripts]\nserver = [\"main.lua\"]\n"),
            ("main.lua", "exports('hi', function() return 'lua' end)\n"),
        ],
    );
    let mut mgr = manager(&dir);
    mgr.start("plain").unwrap();
    mgr.start("shop").unwrap();
    assert_eq!(
        mgr.call_export("shop", "price", vec![ScriptValue::Str("bread".into())])
            .unwrap(),
        ScriptValue::Int(4)
    );
    assert_eq!(
        mgr.call_export("plain", "hi", vec![]).unwrap(),
        ScriptValue::Str("lua".into())
    );

    // A runtime error names the TypeScript file and line.
    let err = mgr.call_export("shop", "boom", vec![]).unwrap_err().to_string();
    assert!(err.contains("shop/server/main.ts:7:"), "{err}");

    // What players download is Lua, under the script's own name, and has nothing of the server.
    let bundle = &mgr.catalog().running()["shop"];
    let client = &bundle.files["client/main.ts"];
    let lua = std::fs::read_to_string(&client.disk_path).unwrap();
    assert!(lua.contains("\"show\"") && !lua.contains(": number"), "{lua}");
    assert!(!bundle.files.values().any(|f| f.disk_path.ends_with("math.ts")));
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, LuaSandboxConfig::default());
    rt.load_resource(bundle, &host).unwrap();
    assert_eq!(
        rt.call_export("shop", "show", vec![], &host).unwrap(),
        ScriptValue::Int(2)
    );

    // Editors get the game's types and a tsconfig.json per side.
    let server_config =
        std::fs::read_to_string(dir.join("resources/shop/server/tsconfig.json")).unwrap();
    assert!(server_config.contains("server.d.ts"), "{server_config}");
    assert!(server_config.contains("../shared/**/*"), "{server_config}");
    let exports = std::fs::read_to_string(
        americasm_typescript::types_dir(&dir.join("resources/shop")).join("server-exports.d.ts"),
    )
    .unwrap();
    assert!(exports.contains("'price'(this: void, item: string): number;"), "{exports}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_script_that_does_not_compile_names_its_line_and_does_not_start() {
    let dir = root("broken");
    write(&dir.join("resources/shop"), SHOP);
    write(
        &dir.join("resources/shop"),
        &[("server/math.ts", "export function total(base: number {\n  return base;\n}\n")],
    );
    let mut mgr = manager(&dir);
    let err = mgr.start("shop").unwrap_err().to_string();
    assert!(err.contains("server/math.ts:1:"), "{err}");
    assert!(!mgr.catalog().is_running("shop"));

    // Fixed and restarted, it runs; a type error alone is only a warning.
    write(
        &dir.join("resources/shop"),
        &[(
            "server/math.ts",
            "export function total(base: number, tax: number): number {\n  return base + tax + undefinedName;\n}\n\
             declare const undefinedName: number;\n",
        )],
    );
    let mut mgr = manager(&dir);
    mgr.start("shop").unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn signed_restart_queues_compilation_and_keeps_the_old_vm_until_commit() {
    use americasm_server::{Server, ServerCommand, ServerConfig};
    use std::time::{Duration, Instant};

    let dir = root("async_restart");
    let res = dir.join("resources/shop");
    write(&res, SHOP);
    manager(&dir).start("shop").unwrap();
    let signer = PlayerIdentity::generate().unwrap();
    sign_resource_bundle(&res, "1.0.0", &signer).unwrap();
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".into(),
        asset_http_bind: None,
        web_panel_bind: None,
        resources_dir: dir.join("resources"),
        ensured_resources: vec!["shop".into()],
        require_signed_resources: true,
        resource_signing_pubkeys: vec![encode_ed25519_pubkey_hex(&signer.verifying_key_bytes())],
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    })
    .unwrap();
    let price = |server: &mut Server| {
        server.resource_manager_mut()
            .call_export("shop", "price", vec![ScriptValue::Str("water".into())])
            .unwrap()
    };
    assert_eq!(price(&mut server), ScriptValue::Int(3));
    write(&res, &[("server/math.ts", "export function total(a: number, b: number): number { return a + b + 5; }\n")]);
    sign_resource_bundle(&res, "1.0.0", &signer).unwrap();
    let (reply, _) = server.execute_command(ServerCommand::Restart("shop".into()));
    assert!(reply.contains("Queued"), "{reply}");
    assert_eq!(price(&mut server), ScriptValue::Int(3));
    let deadline = Instant::now() + Duration::from_secs(30);
    while price(&mut server) != ScriptValue::Int(8) {
        assert!(Instant::now() < deadline, "restart did not commit");
        server.step(Instant::now());
        std::thread::sleep(Duration::from_millis(10));
    }
    let since = server.log_buffer().latest_seq();
    write(&res, &[("server/math.ts", "export function total(a: number, b: number): number { return a + b + 9; }\n")]);
    let (reply, _) = server.execute_command(ServerCommand::Restart("shop".into()));
    assert!(reply.contains("Queued"), "{reply}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        server.step(Instant::now());
        let (_, logs) = server.log_buffer().tail_since(since, 100);
        if logs.iter().any(|entry| entry.message.contains("bundle tree")) {
            break;
        }
        assert!(Instant::now() < deadline, "unsigned change was not refused");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(price(&mut server), ScriptValue::Int(8));
    drop(server);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn signed_typescript_is_checked_by_its_sources() {
    let dir = root("signed");
    let res = dir.join("resources/shop");
    write(&res, SHOP);
    // Editor files written later would change the signed folder; sign it with them in place.
    let mut first = manager(&dir);
    first.start("shop").unwrap();
    let signer = PlayerIdentity::generate().unwrap();
    let key = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
    sign_resource_bundle(&res, "1.0.0", &signer).unwrap();

    let signed = |dir: &Path| {
        let mut mgr = manager(dir);
        mgr.set_signed_resource_policy(true, std::slice::from_ref(&key));
        mgr
    };
    let mut mgr = signed(&dir);
    mgr.start("shop").unwrap();
    assert_eq!(
        mgr.call_export("shop", "price", vec![ScriptValue::Str("water".into())])
            .unwrap(),
        ScriptValue::Int(3)
    );

    // A changed import is refused even though resource.toml does not list it.
    write(
        &res,
        &[("server/math.ts", "export const total = (a: number, b: number) => a * 100 + b;\n")],
    );
    let err = signed(&dir).start("shop").unwrap_err().to_string();
    assert!(err.contains("bundle tree"), "{err}");
    std::fs::remove_dir_all(&dir).unwrap();
}
