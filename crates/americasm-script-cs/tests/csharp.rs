//! Runs the C# fixture (dotnet/tests/Fixture) as a server resource. Needs .NET 8 and the two
//! builds:
//!
//! ```text
//! dotnet build dotnet/AmericasM.Runtime -c Release -o target/dotnet
//! dotnet build dotnet/tests/Fixture -c Release -o target/dotnet-fixture
//! ```
//!
//! Without them the test is skipped, unless `AMERICASM_CS_TESTS` is set, when it fails.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use americasm_proto::PlayerId;
use americasm_resources::ResourceBundle;
use americasm_script_cs::CsLoader;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_script_lua::{AssemblyLoader, LuaScriptRuntime};
use americasm_scripting::{
    InMemoryHostApi, OutboundEvent, ScriptEvent, ScriptRuntime, ScriptSide, ScriptValue,
};

/// The .NET side serves one server thread; the tests take turns.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn target() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"))
}

fn make_resource(dir: &Path, name: &str, server: &[&str], lua: &str) -> ResourceBundle {
    fs::create_dir_all(dir.join("server")).unwrap();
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
    fs::write(dir.join("server/main.lua"), lua).unwrap();
    ResourceBundle::load_from_dir(dir).unwrap()
}

fn logs(host: &InMemoryHostApi, out: &mut Vec<String>) {
    out.extend(host.drain_logs().into_iter().map(|(_, line)| line));
}

#[test]
fn csharp_scripts_run_over_the_lua_api() {
    let _serial = serial();
    let runtime = target().join("dotnet");
    let fixture = target().join("dotnet-fixture").join("Fixture.dll");
    if !fixture.is_file()
        || !runtime
            .join(americasm_script_cs::RUNTIME_ASSEMBLY)
            .is_file()
    {
        assert!(
            std::env::var_os("AMERICASM_CS_TESTS").is_none(),
            "the C# builds are missing"
        );
        eprintln!("skipped: build the C# runtime and fixture first");
        return;
    }
    let root = std::env::temp_dir().join(format!("americasm_cs_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let bank = make_resource(
        &root.join("bank"),
        "bank",
        &["server/main.lua"],
        "exports('balance', function(p) return p * 10 end)\n\
         exports('shop', function() return exports.cs:twice(21) end)",
    );
    let cs_dir = root.join("cs");
    fs::create_dir_all(cs_dir.join("bin")).unwrap();
    fs::copy(&fixture, cs_dir.join("bin/Fixture.dll")).unwrap();
    // A library it references, loaded from beside it.
    fs::copy(
        fixture.with_file_name("FixtureLib.dll"),
        cs_dir.join("bin/FixtureLib.dll"),
    )
    .unwrap();
    let cs = make_resource(
        &cs_dir,
        "cs",
        &["server/main.lua", "bin/Fixture.dll"],
        "function MakeTimes(k) return function(x) return x * k end end\n\
         function Empty() return {} end",
    );

    let host = InMemoryHostApi::new();
    let config = LuaSandboxConfig {
        hard_budget_us: 200_000,
        ..LuaSandboxConfig::default()
    };

    // Without a loader a resource with assemblies does not start.
    let mut plain = LuaScriptRuntime::new(ScriptSide::Server, config);
    let refused = plain.load_resource(&cs, &host).unwrap_err().to_string();
    assert!(refused.contains("compiled assemblies"), "{refused}");

    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config);
    rt.set_assembly_loader(Some(Arc::new(CsLoader { dir: runtime })));
    rt.load_resource(&bank, &host).unwrap();
    rt.load_resource(&cs, &host).unwrap();
    let mut out = Vec::new();
    logs(&host, &mut out);

    let vec = ScriptValue::Map(
        [("x", 1.5), ("y", 2.0), ("z", 3.0)]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), ScriptValue::Float(v)))
            .collect(),
    );
    for (name, source, args) in [
        (
            "cs:hello",
            Some(PlayerId(7)),
            vec![ScriptValue::Str("Lucia".into()), ScriptValue::Int(1)],
        ),
        ("cs:vec", None, vec![vec]),
        ("cs:fn", None, vec![]),
        ("cs:empty", None, vec![]),
        ("cs:exports", None, vec![]),
        ("cs:throw", None, vec![]),
    ] {
        rt.dispatch_event(
            &ScriptEvent {
                name: name.to_owned(),
                source,
                args,
            },
            &host,
        )
        .unwrap_or_else(|e| panic!("{name}: {e}"));
        logs(&host, &mut out);
    }
    assert!(
        rt.dispatch_command(
            PlayerId(3),
            "cscmd",
            &["a".to_owned(), "b".to_owned()],
            "cscmd a b",
            &host
        )
        .unwrap()
    );
    logs(&host, &mut out);

    // A Lua resource calls the C# export.
    let twice = rt.call_export("bank", "shop", vec![], &host).unwrap();
    assert_eq!(twice, ScriptValue::Int(42));

    // Ticks: the C# tick runs, awaits a delay, then sends an event.
    let mut events = Vec::new();
    for _ in 0..5 {
        rt.tick(60, &host).unwrap();
        logs(&host, &mut out);
        events.extend(host.drain_outbound_events());
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let all = out.join("\n");
    for want in [
        "hi Lucia 2 from 7",
        "vec 1.5 2 3 cs",
        "lua says 42",
        "empty 0 0",
        "bank 40 50",
        "cs:throw: InvalidOperationException: boom",
        "cmd 3 2 cscmd a b",
        "after delay",
        "lib greets cs",
    ] {
        assert!(all.contains(want), "no {want:?} in:\n{all}");
    }
    // The C# tick's TriggerEvent, its vector as a table with x, y and z.
    let ticked = events
        .iter()
        .find_map(|e| match e {
            OutboundEvent::Local { name, args, .. } if name == "cs:ticked" => Some(args),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no event from the tick in {events:?}"));
    assert_eq!(ticked[0], ScriptValue::Int(1));
    assert!(
        matches!(&ticked[1], ScriptValue::Map(m) if m.len() == 3),
        "{ticked:?}"
    );

    // PR53-01 regression: 120 ticks at 30 Hz MUST NOT leak delegates into Resource.ids/delegates!
    let delegates_before = rt.call_export("cs", "delegateCount", vec![], &host).unwrap();
    let ticks_before = match rt.call_export("cs", "tickCount", vec![], &host).unwrap() {
        ScriptValue::Int(n) => n,
        other => panic!("expected tickCount Int, got {other:?}"),
    };
    for _ in 0..120 {
        rt.tick(33, &host).unwrap();
    }
    let delegates_after = rt.call_export("cs", "delegateCount", vec![], &host).unwrap();
    assert_eq!(
        delegates_before, delegates_after,
        "PR53-01: ticking C# resource leaked managed delegates ({delegates_before:?} -> {delegates_after:?})"
    );
    let ticks_after = match rt.call_export("cs", "tickCount", vec![], &host).unwrap() {
        ScriptValue::Int(n) => n,
        other => panic!("expected tickCount Int, got {other:?}"),
    };
    assert_eq!(
        ticks_after - ticks_before,
        120,
        "expected exactly 120 C# ticks to run ({ticks_before} -> {ticks_after})"
    );

    // PR53-03 regression: path traversal / separator characters in transitive assembly names are rejected.
    for bad_name in ["../outside", "sub/Evil", r"sub\Evil", ".."] {
        let res = rt
            .call_export(
                "cs",
                "tryLoadUnsafeName",
                vec![ScriptValue::Str(bad_name.to_owned())],
                &host,
            )
            .unwrap();
        let ScriptValue::Str(msg) = res else {
            panic!("expected string error for {bad_name:?}, got {res:?}");
        };
        assert!(
            msg.contains("UnauthorizedAccessException") || msg.contains("FileLoadException"),
            "PR53-03: unsafe assembly name {bad_name:?} must be rejected, got {msg:?}"
        );
    }

    // Stopping the resource via `unload_resource_with_host` unloads its C# cleanly (PR53-02 + unload parity).
    rt.unload_resource_with_host("cs", &host).unwrap();
    assert!(rt.call_export("bank", "shop", vec![], &host).is_err());

    // PR53-03 regression: a transitive reference `.dll` reachable via symlink/junction outside
    // the resource's canonical `root_dir` MUST be refused!
    let escape_root = root.join("cs_escape");
    let outside_dir = root.join("outside_libs");
    fs::create_dir_all(&escape_root).unwrap();
    fs::create_dir_all(&outside_dir).unwrap();
    fs::copy(&fixture, escape_root.join("Fixture.dll")).unwrap();
    fs::copy(
        fixture.with_file_name("FixtureLib.dll"),
        outside_dir.join("FixtureLib.dll"),
    )
    .unwrap();
    let link_path = escape_root.join("FixtureLib.dll");
    #[cfg(windows)]
    let link_created = std::os::windows::fs::symlink_file(
        outside_dir.join("FixtureLib.dll"),
        &link_path,
    )
    .is_ok();
    #[cfg(unix)]
    let link_created =
        std::os::unix::fs::symlink(outside_dir.join("FixtureLib.dll"), &link_path).is_ok();
    if link_created {
        let cs_res = americasm_script_cs::CsResource::new(&mlua::Lua::new()).unwrap();
        let err = cs_res
            .load_in_root(&escape_root, &escape_root.join("Fixture.dll"))
            .expect_err("PR53-03: transitive symlink .dll pointing outside root_dir must be refused");
        assert!(
            err.contains("outside resource root")
                || err.contains("UnauthorizedAccessException")
                || err.contains("Access is denied"),
            "unexpected symlink confinement error: {err}"
        );
    } else {
        // Fallback on Windows hosts without symlink privilege: verify directory junction escape!
        #[cfg(windows)]
        {
            let junc_escape = root.join("cs_junc_escape");
            let junc_bin = junc_escape.join("bin");
            fs::create_dir_all(&junc_escape).unwrap();
            let outside_bin = root.join("outside_bin");
            fs::create_dir_all(&outside_bin).unwrap();
            fs::copy(&fixture, outside_bin.join("Fixture.dll")).unwrap();
            fs::copy(
                fixture.with_file_name("FixtureLib.dll"),
                outside_bin.join("FixtureLib.dll"),
            )
            .unwrap();
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &junc_bin.to_string_lossy(),
                    &outside_bin.to_string_lossy(),
                ])
                .output();
            if status.is_ok_and(|o| o.status.success()) {
                let cs_res = americasm_script_cs::CsResource::new(&mlua::Lua::new()).unwrap();
                let err = cs_res
                    .load_in_root(&junc_escape, &junc_bin.join("Fixture.dll"))
                    .expect_err("PR53-03: junction-escaped .dll outside root_dir must be refused");
                assert!(
                    err.contains("outside resource root")
                        || err.contains("UnauthorizedAccessException"),
                    "unexpected junction confinement error: {err}"
                );
            }
        }
    }

    let _ = fs::remove_dir_all(&root);
}

struct FailingLoader;

impl AssemblyLoader for FailingLoader {
    fn load(
        &self,
        _resource: &str,
        _root_dir: &Path,
        _lua: &mlua::Lua,
        _dlls: &[PathBuf],
    ) -> Result<Box<dyn std::any::Any + Send>, String> {
        Err("simulated managed load failure".to_owned())
    }
}

/// PR53-04 regression (runs offline without .NET 8): if `.dll` loading fails AFTER `server/main.lua`
/// already executed, every command, net event, export, server callback, and queued outbound event
/// registered by `server/main.lua` MUST be completely rolled back!
#[test]
fn failed_dll_load_rolls_back_lua_commands_events_exports_and_outbound_ops() {
    let _serial = serial();
    let root = std::env::temp_dir().join(format!(
        "americasm_cs_rollback_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let dir = root.join("half_broken");
    fs::create_dir_all(dir.join("bin")).unwrap();
    fs::write(dir.join("bin/Broken.dll"), b"not-a-valid-pe").unwrap();
    let bundle = make_resource(
        &dir,
        "half_broken",
        &["server/main.lua", "bin/Broken.dll"],
        r#"
RegisterCommand("ghostcmd", function() end, false)
RegisterNetEvent("ghost:ev", function() end)
exports("ghostExport", function() return 123 end)
RegisterServerCallback("ghost:cb", function() return "leaked" end)
TriggerClientEvent("ghost:client", -1, "leaked")
"#,
    );

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    rt.set_assembly_loader(Some(Arc::new(FailingLoader)));

    let err = rt
        .load_resource(&bundle, &host)
        .expect_err("failing .dll load must fail load_resource");
    assert!(
        err.to_string().contains("simulated managed load failure"),
        "unexpected error: {err}"
    );

    // Zero leaked commands, events, exports, callbacks, or outbound events!
    assert!(
        !rt.dispatch_command(PlayerId::SERVER, "ghostcmd", &[], "ghostcmd", &host)
            .unwrap(),
        "PR53-04: command from Lua before failed .dll must be rolled back"
    );
    assert!(
        !rt.has_event_handler("ghost:ev"),
        "PR53-04: net event handler from Lua before failed .dll must be rolled back"
    );
    assert!(
        rt.call_export("half_broken", "ghostExport", vec![], &host)
            .is_err(),
        "PR53-04: export from Lua before failed .dll must be rolled back"
    );
    assert!(
        host.drain_outbound_events().is_empty(),
        "PR53-04: outbound events queued by Lua before failed .dll must be purged"
    );
    assert!(
        host.commands().is_empty(),
        "PR53-04: host commands registered by Lua before failed .dll must be purged"
    );

    let _ = fs::remove_dir_all(&root);
}

/// FiveM-style C# (`CitizenFX.Core`): needs the runtime build (with
/// `dotnet build dotnet/CitizenFX.Core.Server -c Release -o target/dotnet`) and
/// `dotnet build dotnet/tests/CfxFixture -c Release -o target/dotnet-cfx-fixture`.
#[test]
fn fivem_csharp_scripts_run_through_the_citizenfx_api() {
    let _serial = serial();
    let runtime = target().join("dotnet");
    let fixture = target().join("dotnet-cfx-fixture").join("CfxFixture.dll");
    if !fixture.is_file() || !runtime.join("CitizenFX.Core.Server.dll").is_file() {
        assert!(
            std::env::var_os("AMERICASM_CS_TESTS").is_none(),
            "the CitizenFX builds are missing"
        );
        eprintln!("skipped: build CitizenFX.Core.Server and the CfxFixture first");
        return;
    }
    let root = std::env::temp_dir().join(format!("americasm_cfx_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let bank = make_resource(
        &root.join("bank"),
        "bank",
        &["server/main.lua"],
        "exports('balance', function(p) return p * 10 end)\n\
         exports('quote', function() return exports.shop:price('bread'), exports.shop:spot() end)",
    );
    let shop_dir = root.join("shop");
    fs::create_dir_all(shop_dir.join("bin")).unwrap();
    fs::copy(&fixture, shop_dir.join("bin/CfxFixture.dll")).unwrap();
    let shop = make_resource(&shop_dir, "shop", &["server/main.lua", "bin/CfxFixture.dll"], "");

    let host = InMemoryHostApi::new();
    let config = LuaSandboxConfig {
        hard_budget_us: 200_000,
        ..LuaSandboxConfig::default()
    };
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config);
    rt.set_assembly_loader(Some(Arc::new(CsLoader { dir: runtime })));
    rt.load_resource(&bank, &host).unwrap();
    rt.load_resource(&shop, &host).unwrap();
    let mut out = Vec::new();
    logs(&host, &mut out);

    let vec = ScriptValue::Map(
        [("x", 3.0), ("y", 4.0), ("z", 0.0)]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), ScriptValue::Float(v)))
            .collect(),
    );
    for (name, source, args) in [
        (
            "cfx:buy",
            Some(PlayerId(7)),
            vec![ScriptValue::Str("bread".into()), ScriptValue::Int(2)],
        ),
        ("cfx:where", None, vec![vec]),
        ("cfx:attr", Some(PlayerId(9)), vec![ScriptValue::Int(21)]),
    ] {
        rt.dispatch_event(
            &ScriptEvent {
                name: name.to_owned(),
                source,
                args,
            },
            &host,
        )
        .unwrap_or_else(|e| panic!("{name}: {e}"));
        logs(&host, &mut out);
    }
    let mut events = host.drain_outbound_events();
    assert!(
        rt.dispatch_command(PlayerId(3), "cfxcmd", &["a".to_owned()], "cfxcmd a", &host)
            .unwrap()
    );
    logs(&host, &mut out);

    // A Lua resource calls the C# exports: an int, and a CitizenFX vector as a table.
    let price = rt.call_export("bank", "quote", vec![], &host).unwrap();
    assert_eq!(price, ScriptValue::Int(5));

    for _ in 0..5 {
        rt.tick(60, &host).unwrap();
        logs(&host, &mut out);
        events.extend(host.drain_outbound_events());
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let all = out.join("\n");
    for want in [
        "buy 7 bread 2",
        "where 3 4 0 5",
        "attr 9 42 shop 1.0.0",
        "bank 30",
        "cfxcmd 3 1 cfxcmd a",
    ] {
        assert!(all.contains(want), "no {want:?} in:\n{all}");
    }
    let bought = events
        .iter()
        .find_map(|e| match e {
            OutboundEvent::Client { name, args, .. } if name == "cfx:bought" => Some(args),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no cfx:bought in {events:?}"));
    assert_eq!(bought[0], ScriptValue::Str("bread".into()));
    assert!(matches!(&bought[1], ScriptValue::Map(m) if m.len() == 3), "{bought:?}");
    assert!(
        events.iter().any(|e| matches!(e, OutboundEvent::Local { name, .. } if name == "cfx:ticked")),
        "no cfx:ticked from the [Tick] method in {events:?}"
    );
    rt.unload_resource_with_host("shop", &host).unwrap();
    let _ = fs::remove_dir_all(&root);
}
