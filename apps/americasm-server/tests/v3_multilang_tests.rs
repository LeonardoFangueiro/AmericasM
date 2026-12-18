//! Track V3.4 Integration Tests — Multi-Language Resource Runtimes (Lua + JS + WASM).
//!
//! Verifies:
//! - Simultaneous boot of Lua (`api_version = 2` default), JS (`runtime = "js"`), and WASM
//!   (`runtime = "wasm"`) resources in [`ResourceManager`].
//! - Seamless cross-language `exports` calls (JS -> Lua, JS -> WASM, WASM -> Lua, WASM -> JS)
//!   and cross-language event dispatch (Lua <-> JS <-> WASM).
//! - Independent hot-reloading (`restart`) of JS & WASM resources with BLAKE3 diffs without
//!   disturbing sibling resources.
//! - Deterministic infinite-loop watchdog/fuel containment in both JS and WASM.

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_script_wasm::builder::{WasmModuleBuilder, push_i32_leb, push_u32_leb};
use americasm_scripting::{ScriptError, ScriptValue};
use americasm_server::ResourceManager;

mod common;

fn temp_resources_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_v3_multilang_{tag}_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Builds a WASM 1.0 module with:
/// - `env.am_log`, `env.am_emit_event`, `env.am_call_export`
/// - `on_resource_start()` -> logs `"wasm_started"` and emits `"v3:wasm_booted"`
/// - `add(a: i64, b: i64) -> i64` returning `a + b + bonus`
/// - `call_lua_triple(x: i64) -> i64` calling `lua_core:triple(x)`
/// - `call_js_double(x: i64) -> i64` calling `js_logic:double(x)`
/// - `spin()` -> infinite loop to test fuel metering
fn build_wasm_calc_module(bonus: i64) -> Vec<u8> {
    let mut b = WasmModuleBuilder::new();
    b.set_memory(1, Some(4));

    let t_log = b.add_type(&[0x7F, 0x7F], &[]);
    let t_emit = b.add_type(&[0x7F, 0x7F, 0x7F, 0x7F], &[]);
    let t_call_exp = b.add_type(&[0x7F, 0x7F, 0x7F, 0x7F, 0x7E], &[0x7E]);
    let t_void = b.add_type(&[], &[]);
    let t_add = b.add_type(&[0x7E, 0x7E], &[0x7E]);
    let t_i64_i64 = b.add_type(&[0x7E], &[0x7E]);

    let fn_log = b.add_import_func("env", "am_log", t_log);
    let fn_emit = b.add_import_func("env", "am_emit_event", t_emit);
    let fn_call_exp = b.add_import_func("env", "am_call_export", t_call_exp);

    // Static strings in linear memory:
    // 0..12: "wasm_started"
    // 32..46: "v3:wasm_booted"
    // 64..71: "from_ws"
    // 96..104: "lua_core"
    // 112..118: "triple"
    // 128..136: "js_logic"
    // 144..150: "double"
    b.add_data(0, b"wasm_started");
    b.add_data(32, b"v3:wasm_booted");
    b.add_data(64, b"from_ws");
    b.add_data(96, b"lua_core");
    b.add_data(112, b"triple");
    b.add_data(128, b"js_logic");
    b.add_data(144, b"double");

    // on_resource_start()
    let mut start_body = Vec::new();
    start_body.push(0x41);
    push_i32_leb(&mut start_body, 0);
    start_body.push(0x41);
    push_i32_leb(&mut start_body, 12);
    start_body.push(0x10);
    push_u32_leb(&mut start_body, fn_log);

    start_body.push(0x41);
    push_i32_leb(&mut start_body, 32);
    start_body.push(0x41);
    push_i32_leb(&mut start_body, 14);
    start_body.push(0x41);
    push_i32_leb(&mut start_body, 64);
    start_body.push(0x41);
    push_i32_leb(&mut start_body, 7);
    start_body.push(0x10);
    push_u32_leb(&mut start_body, fn_emit);
    let f_start = b.add_func(t_void, start_body);
    b.export_func("on_resource_start", f_start);

    // add(a, b) -> a + b + bonus
    let mut add_body = vec![0x20, 0x00, 0x20, 0x01, 0x7C, 0x42];
    // signed LEB128 for small positive bonus (0..63)
    add_body.push((bonus & 0x7F) as u8);
    add_body.push(0x7C);
    let f_add = b.add_func(t_add, add_body);
    b.export_func("add", f_add);

    // call_lua_triple(x) -> am_call_export("lua_core", "triple", x)
    let mut call_lua_body = Vec::new();
    call_lua_body.push(0x41);
    push_i32_leb(&mut call_lua_body, 96);
    call_lua_body.push(0x41);
    push_i32_leb(&mut call_lua_body, 8);
    call_lua_body.push(0x41);
    push_i32_leb(&mut call_lua_body, 112);
    call_lua_body.push(0x41);
    push_i32_leb(&mut call_lua_body, 6);
    call_lua_body.push(0x20);
    call_lua_body.push(0x00);
    call_lua_body.push(0x10);
    push_u32_leb(&mut call_lua_body, fn_call_exp);
    let f_call_lua = b.add_func(t_i64_i64, call_lua_body);
    b.export_func("call_lua_triple", f_call_lua);

    // call_js_double(x) -> am_call_export("js_logic", "double", x)
    let mut call_js_body = Vec::new();
    call_js_body.push(0x41);
    push_i32_leb(&mut call_js_body, 128);
    call_js_body.push(0x41);
    push_i32_leb(&mut call_js_body, 8);
    call_js_body.push(0x41);
    push_i32_leb(&mut call_js_body, 144);
    call_js_body.push(0x41);
    push_i32_leb(&mut call_js_body, 6);
    call_js_body.push(0x20);
    call_js_body.push(0x00);
    call_js_body.push(0x10);
    push_u32_leb(&mut call_js_body, fn_call_exp);
    let f_call_js = b.add_func(t_i64_i64, call_js_body);
    b.export_func("call_js_double", f_call_js);

    // spin() -> infinite loop
    let f_spin = b.add_func(t_void, vec![0x03, 0x40, 0x0C, 0x00, 0x0B]);
    b.export_func("spin", f_spin);

    b.finish()
}

#[test]
fn lua_js_wasm_multilang_exports_events_hot_reload_and_watchdog() {
    let root = temp_resources_root("full");

    // 1. Lua resource (V2 api_version = 2, default runtime = "lua")
    let lua_dir = root.join("lua_core");
    fs::create_dir_all(&lua_dir).unwrap();
    fs::write(
        lua_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "lua_core"
version = "1.0.0"

[scripts]
server = ["main.lua"]
"#,
    )
    .unwrap();
    fs::write(
        lua_dir.join("main.lua"),
        r#"
local seen_events = 0

AddEventHandler("v3:wasm_booted", function(tag)
    seen_events = seen_events + 1
    print("lua_saw_wasm:" .. tostring(tag))
end)

AddEventHandler("v3:js_ping", function(msg)
    seen_events = seen_events + 1
    print("lua_saw_js:" .. tostring(msg))
end)

exports("triple", function(x)
    return x * 3
end)

exports("getSeenEvents", function()
    return seen_events
end)
"#,
    )
    .unwrap();

    // 2. JS resource (runtime = "js")
    let js_dir = root.join("js_logic");
    fs::create_dir_all(&js_dir).unwrap();
    fs::write(
        js_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "js_logic"
version = "1.0.0"
runtime = "js"

[scripts]
server = ["main.js"]
"#,
    )
    .unwrap();
    fs::write(
        js_dir.join("main.js"),
        r#"
let wasm_events = 0;

RegisterNetEvent("v3:wasm_booted", (tag) => {
    wasm_events += 1;
    TriggerEvent("v3:js_ping", "ack_" + tag);
});

exports.register("double", (x) => x * 2);
exports.register("combineLuaAndWasm", (a, b) => {
    let fromLua = exports.call("lua_core", "triple", a);
    let fromWasm = exports.call("wasm_calc", "add", b, 10);
    return fromLua + fromWasm;
});
exports.register("getWasmEvents", () => wasm_events);
exports.register("hang", () => {
    while (true) {}
});
"#,
    )
    .unwrap();

    // 3. WASM resource (runtime = "wasm")
    let wasm_dir = root.join("wasm_calc");
    fs::create_dir_all(&wasm_dir).unwrap();
    fs::write(
        wasm_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "wasm_calc"
version = "1.0.0"
runtime = "wasm"

[scripts]
server = ["calc.wasm"]
"#,
    )
    .unwrap();
    fs::write(wasm_dir.join("calc.wasm"), build_wasm_calc_module(0)).unwrap();

    // Boot all 3 runtimes simultaneously!
    let mut rm = ResourceManager::new(&root, LuaSandboxConfig::default());
    let (discovered, errs) = rm.refresh();
    assert_eq!(discovered, 3, "manifest errors: {errs:?}");

    rm.start("lua_core").unwrap();
    rm.start("js_logic").unwrap();
    rm.start("wasm_calc").unwrap();

    // Flush cross-language local events:
    // wasm_calc emitted "v3:wasm_booted" -> Lua & JS receive it -> JS emits "v3:js_ping" -> Lua receives it!
    let flush1 = rm.drain_flush();
    assert!(
        flush1
            .logs
            .iter()
            .any(|(r, m)| r == "wasm_calc" && m == "wasm_started"),
        "expected wasm_started log, got {:?}",
        flush1.logs
    );
    let _flush2 = rm.drain_flush();

    assert_eq!(
        rm.call_export("js_logic", "getWasmEvents", vec![]).unwrap(),
        ScriptValue::Int(1)
    );
    assert_eq!(
        rm.call_export("lua_core", "getSeenEvents", vec![]).unwrap(),
        ScriptValue::Int(2)
    );

    // Cross-language exports:
    // JS -> Lua (triple(4) = 12) + JS -> WASM (add(5, 10) = 15) = 27
    assert_eq!(
        rm.call_export(
            "js_logic",
            "combineLuaAndWasm",
            vec![ScriptValue::Int(4), ScriptValue::Int(5)]
        )
        .unwrap(),
        ScriptValue::Int(27)
    );

    // WASM -> Lua (triple(7) = 21) and WASM -> JS (double(9) = 18)
    assert_eq!(
        rm.call_export("wasm_calc", "call_lua_triple", vec![ScriptValue::Int(7)])
            .unwrap(),
        ScriptValue::Int(21)
    );
    assert_eq!(
        rm.call_export("wasm_calc", "call_js_double", vec![ScriptValue::Int(9)])
            .unwrap(),
        ScriptValue::Int(18)
    );

    // Infinite-loop watchdog / fuel containment in BOTH JS and WASM!
    let js_err = rm.call_export("js_logic", "hang", vec![]).unwrap_err();
    assert!(
        matches!(js_err, ScriptError::WatchdogTimeout { .. }),
        "expected JS WatchdogTimeout, got {js_err:?}"
    );
    let wasm_err = rm.call_export("wasm_calc", "spin", vec![]).unwrap_err();
    assert!(
        matches!(wasm_err, ScriptError::WatchdogTimeout { .. }),
        "expected WASM WatchdogTimeout, got {wasm_err:?}"
    );

    // Hot-reload JS independently (change `double(x)` to `x * 10`)!
    fs::write(
        js_dir.join("main.js"),
        r#"
exports.register("double", (x) => x * 10);
"#,
    )
    .unwrap();
    let js_diff = rm.restart("js_logic").unwrap();
    assert!(
        !js_diff.modified.is_empty(),
        "expected BLAKE3 diff on JS hot-reload"
    );
    assert_eq!(
        rm.call_export("wasm_calc", "call_js_double", vec![ScriptValue::Int(9)])
            .unwrap(),
        ScriptValue::Int(90)
    );

    // Hot-reload WASM independently (change bonus from 0 -> 5)!
    fs::write(wasm_dir.join("calc.wasm"), build_wasm_calc_module(5)).unwrap();
    let wasm_diff = rm.restart("wasm_calc").unwrap();
    assert!(
        !wasm_diff.modified.is_empty(),
        "expected BLAKE3 diff on WASM hot-reload"
    );
    assert_eq!(
        rm.call_export(
            "wasm_calc",
            "add",
            vec![ScriptValue::Int(10), ScriptValue::Int(20)]
        )
        .unwrap(),
        ScriptValue::Int(35)
    );

    // Lua remained running untouched throughout both hot-reloads!
    assert_eq!(
        rm.call_export("lua_core", "triple", vec![ScriptValue::Int(6)])
            .unwrap(),
        ScriptValue::Int(18)
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn client_net_event_cannot_trigger_wasm_lifecycle_exports() {
    let root = temp_resources_root("wasm_gate");
    let wasm_dir = root.join("wasm_calc");
    fs::create_dir_all(&wasm_dir).unwrap();
    fs::write(
        wasm_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "wasm_calc"
version = "1.0.0"
runtime = "wasm"

[scripts]
server = ["calc.wasm"]
"#,
    )
    .unwrap();
    fs::write(wasm_dir.join("calc.wasm"), build_wasm_calc_module(0)).unwrap();

    let mut rm = ResourceManager::new(&root, LuaSandboxConfig::default());
    let (discovered, errs) = rm.refresh();
    assert_eq!(discovered, 1, "manifest errors: {errs:?}");
    rm.start("wasm_calc").unwrap();
    let boot = rm.drain_flush();
    assert!(
        boot.logs
            .iter()
            .any(|(r, m)| r == "wasm_calc" && m == "wasm_started")
    );

    // A player spoofing the lifecycle event must not re-run `on_resource_start`.
    rm.dispatch_client_net_event(
        americasm_proto::PlayerId(1),
        "onResourceStart",
        b"wasm_calc",
    )
    .unwrap();
    let after = rm.drain_flush();
    assert!(
        !after.logs.iter().any(|(_, m)| m == "wasm_started"),
        "client NetEvent re-ran on_resource_start: {:?}",
        after.logs
    );

    let _ = fs::remove_dir_all(&root);
}

/// Audit ace-01 (V3 part): a JS resource calling a Lua export must not look like the host
/// (`GetInvokingResource() == nil`), or it would pass caller gates such as the one in
/// americasm-permissions. It must be named exactly, so an operator can trust one JS resource
/// in `trustedExportCallers` without trusting every JS resource.
#[test]
fn js_caller_of_lua_export_is_not_seen_as_host() {
    let root = temp_resources_root("invoker");
    let lua_dir = root.join("lua_gate");
    fs::create_dir_all(&lua_dir).unwrap();
    fs::write(
        lua_dir.join("resource.toml"),
        "[resource]\napi_version = 2\nname = \"lua_gate\"\nversion = \"1.0.0\"\n\n[scripts]\nserver = [\"main.lua\"]\n",
    )
    .unwrap();
    fs::write(
        lua_dir.join("main.lua"),
        "exports('whoCalled', function() return tostring(GetInvokingResource()) end)\n",
    )
    .unwrap();
    let js_dir = root.join("js_caller");
    fs::create_dir_all(&js_dir).unwrap();
    fs::write(
        js_dir.join("resource.toml"),
        "[resource]\napi_version = 2\nname = \"js_caller\"\nversion = \"1.0.0\"\nruntime = \"js\"\n\n[scripts]\nserver = [\"main.js\"]\n",
    )
    .unwrap();
    fs::write(
        js_dir.join("main.js"),
        "exports.register(\"ask\", () => exports.call(\"lua_gate\", \"whoCalled\"));\n",
    )
    .unwrap();

    let mut rm = ResourceManager::new(&root, common::roomy_lua());
    let (discovered, errs) = rm.refresh();
    assert_eq!(discovered, 2, "manifest errors: {errs:?}");
    rm.start("lua_gate").unwrap();
    rm.start("js_caller").unwrap();

    assert_eq!(
        rm.call_export("lua_gate", "whoCalled", vec![]).unwrap(),
        ScriptValue::Str("nil".to_owned()),
        "a direct host call has no invoking resource"
    );
    assert_eq!(
        rm.call_export("js_caller", "ask", vec![]).unwrap(),
        ScriptValue::Str("js_caller".to_owned()),
        "a JS caller must be reported by its own resource name, not the runtime tag"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn csharp_server_natives_trigger_event_flattens_varargs_for_zero_and_multiple_args() {
    use std::sync::Arc;
    use americasm_proto::{EventTarget, PlayerId};
    use americasm_resources::ResourceBundle;
    use americasm_script_cs::CsLoader;
    use americasm_script_lua::LuaScriptRuntime;
    use americasm_scripting::{
        InMemoryHostApi, OutboundEvent, ScriptEvent, ScriptRuntime, ScriptSide,
    };

    let target_root = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let runtime = target_root.join("dotnet");
    let fixture = target_root.join("dotnet-fixture").join("Fixture.dll");
    if !fixture.is_file()
        || !runtime
            .join(americasm_script_cs::RUNTIME_ASSEMBLY)
            .is_file()
    {
        assert!(
            std::env::var_os("AMERICASM_CS_TESTS").is_none(),
            "C# builds missing in {}",
            target_root.display()
        );
        eprintln!(
            "skipped: build dotnet/AmericasM.Runtime -> {}/dotnet and dotnet/tests/Fixture -> {}/dotnet-fixture",
            target_root.display(),
            target_root.display()
        );
        return;
    }

    let root = temp_resources_root("cs_varargs");
    let cs_dir = root.join("cs");
    fs::create_dir_all(cs_dir.join("server")).unwrap();
    fs::create_dir_all(cs_dir.join("bin")).unwrap();
    fs::copy(&fixture, cs_dir.join("bin/Fixture.dll")).unwrap();
    fs::copy(
        fixture.with_file_name("FixtureLib.dll"),
        cs_dir.join("bin/FixtureLib.dll"),
    )
    .unwrap();
    fs::write(
        cs_dir.join("resource.toml"),
        "[resource]\nname = \"cs\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\", \"bin/Fixture.dll\"]\n",
    )
    .unwrap();
    fs::write(
        cs_dir.join("server/main.lua"),
        r##"
local seen = {}
AddEventHandler("cs:varargs_zero", function(...)
    seen.zero_n = select("#", ...)
end)
AddEventHandler("cs:varargs_two", function(...)
    seen.two_n = select("#", ...)
    local a, b = ...
    seen.two_a = a
    seen.two_b = b
end)
exports("getSeen", function() return seen end)
"##,
    )
    .unwrap();

    let host = InMemoryHostApi::new();
    let cfg = LuaSandboxConfig {
        hard_budget_us: 200_000,
        ..LuaSandboxConfig::default()
    };
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, cfg);
    rt.set_assembly_loader(Some(Arc::new(CsLoader { dir: runtime })));
    rt.load_resource(&ResourceBundle::load_from_dir(&cs_dir).unwrap(), &host)
        .unwrap();

    rt.dispatch_event(
        &ScriptEvent {
            name: "cs:varargs".to_owned(),
            source: None,
            args: vec![],
        },
        &host,
    )
    .unwrap();

    let events = host.drain_outbound_events();
    let find_local = |want: &str| {
        events
            .iter()
            .find_map(|e| match e {
                OutboundEvent::Local { name, args, .. } if name == want => Some(args.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing local event {want} in {events:?}"))
    };
    let find_net = |want: &str| {
        events
            .iter()
            .find_map(|e| match e {
                OutboundEvent::Client {
                    name, target, args, ..
                } if name == want => Some((*target, args.clone())),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing client event {want} in {events:?}"))
    };

    // Zero trailing args must emit an empty arg list (zero spurious `[]`).
    let zero_args = find_local("cs:varargs_zero");
    assert!(
        zero_args.is_empty(),
        "expected 0 args for TriggerEvent(\"cs:varargs_zero\"), got {zero_args:?}"
    );
    // Multiple args must be flattened (not wrapped in a nested array).
    let two_args = find_local("cs:varargs_two");
    assert_eq!(
        two_args,
        vec![ScriptValue::Int(1), ScriptValue::Str("a".to_owned())]
    );

    let (t0, c0) = find_net("cs:client_zero");
    assert_eq!(t0, EventTarget::Broadcast);
    assert!(
        c0.is_empty(),
        "expected 0 args for TriggerClientEvent(\"cs:client_zero\", -1), got {c0:?}"
    );
    let (t2, c2) = find_net("cs:client_two");
    assert_eq!(t2, EventTarget::Player(PlayerId(7)));
    assert_eq!(
        c2,
        vec![ScriptValue::Int(42), ScriptValue::Str("ok".to_owned())]
    );

    // Also dispatch those local events back into Lua handlers to verify Lua receives exact arity.
    for (name, args) in [("cs:varargs_zero", zero_args), ("cs:varargs_two", two_args)] {
        rt.dispatch_event(
            &ScriptEvent {
                name: name.to_owned(),
                source: None,
                args,
            },
            &host,
        )
        .unwrap();
    }
    let ScriptValue::Map(seen) = rt.call_export("cs", "getSeen", vec![], &host).unwrap() else {
        panic!("expected seen table");
    };
    assert_eq!(seen.get("zero_n"), Some(&ScriptValue::Int(0)));
    assert_eq!(seen.get("two_n"), Some(&ScriptValue::Int(2)));
    assert_eq!(seen.get("two_a"), Some(&ScriptValue::Int(1)));
    assert_eq!(
        seen.get("two_b"),
        Some(&ScriptValue::Str("a".to_owned()))
    );

    let _ = fs::remove_dir_all(&root);
}
