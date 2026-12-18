use std::fs;
use std::path::PathBuf;

use americasm_proto::{BagTarget, BagValue, EventTarget, PlayerId};
use americasm_resources::ResourceBundle;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_script_lua::{LuaScriptRuntime, MAX_THREADS_PER_VM};
use americasm_scripting::{
    InMemoryHostApi, OutboundEvent, ScriptError, ScriptEvent, ScriptHostApi, ScriptRuntime,
    ScriptSide, ScriptValue,
};

fn make_resource(label: &str, name: &str, server_lua: &str) -> (PathBuf, ResourceBundle) {
    let dir = std::env::temp_dir().join(format!(
        "cta_lua_test_{label}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("server")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        format!(
            "[resource]\nname = \"{name}\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\"]\n"
        ),
    )
    .unwrap();
    fs::write(dir.join("server/main.lua"), server_lua).unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    (dir, bundle)
}

/// The sandbox defaults with a roomy watchdog, for tests that check behaviour rather than
/// timing: the 2 ms default trips on a busy shared CI machine. Tests of the watchdog itself
/// keep the real budget.
fn roomy_config() -> LuaSandboxConfig {
    LuaSandboxConfig {
        hard_budget_us: 200_000,
        ..LuaSandboxConfig::default()
    }
}
#[test]
fn citizen_invoke_native_shares_the_client_binding_only() {
    let (dir, bundle) = make_resource(
        "citizen_native",
        "citizen-native",
        "assert(Citizen.InvokeNative == nil and InvokeNative == nil)",
    );
    let host = InMemoryHostApi::new();
    LuaScriptRuntime::new(ScriptSide::Server, roomy_config())
        .load_resource(&bundle, &host)
        .unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"citizen-native\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client.lua\"]\n",
    ).unwrap();
    fs::write(
        dir.join("client.lua"),
        "assert(type(Citizen.InvokeNative) == 'function' and Citizen.InvokeNative == InvokeNative)",
    ).unwrap();
    let client = ResourceBundle::load_from_dir(&dir).unwrap();
    LuaScriptRuntime::new(ScriptSide::Client, roomy_config())
        .load_resource(&client, &host)
        .unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sandbox_blocks_os_execute_io_debug_loadfile_dofile_and_package() {
    let (dir, bundle) = make_resource(
        "sandbox",
        "sec-test",
        r#"
assert(io == nil, "io must be stripped")
assert(debug == nil, "debug must be stripped")
assert(package == nil, "package must be stripped")
assert(dofile == nil, "dofile must be stripped")
assert(loadfile == nil, "loadfile must be stripped")
assert(load == nil, "load must be stripped")
assert(require == nil, "require must be stripped")
assert(collectgarbage == nil, "collectgarbage must be stripped")
assert(os ~= nil and os.execute == nil and os.remove == nil and os.getenv == nil and os.exit == nil, "unsafe os funcs must be nil")
assert(type(os.time()) == "number", "safe os.time() should work")
assert(type(os.clock()) == "number", "safe os.clock() should work")
assert(os.date("!%Y-%m-%d %H:%M:%S", 0) == "1970-01-01 00:00:00", "os.date formats UTC")
local t = os.date("!*t", 86400 + 3661)
assert(t.year == 1970 and t.month == 1 and t.day == 2 and t.hour == 1 and t.min == 1 and t.sec == 1, "os.date *t")
assert(type(os.date()) == "string", "os.date() with no args")
assert(os.difftime(10, 4) == 6, "os.difftime")
assert(os.time({year = 2026, month = 12, day = 15, hour = 12}) > 0, "os.time takes a date table")
assert(not pcall(os.date, string.rep("%Y", 200)), "long os.date format is refused")
assert(os.rename == nil and os.tmpname == nil and os.setlocale == nil, "os file funcs stay nil")
print("sandbox verified")
"#,
    );

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host)
        .expect("sandbox assertions should pass");
    let logs = host.drain_logs();
    assert_eq!(
        logs,
        vec![("sec-test".to_owned(), "sandbox verified".to_owned())]
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn watchdog_aborts_infinite_loop_and_isolates_healthy_resources() {
    let (dir_bad, bundle_bad) = make_resource(
        "bad_loop",
        "rogue-loop",
        r#"
OnTick(function(dt)
    while true do end
end)
"#,
    );
    let (dir_ok, bundle_ok) = make_resource(
        "good_tick",
        "healthy-res",
        r#"
local ticks = 0
OnTick(function(dt)
    ticks = ticks + 1
    GlobalState.healthy_ticks = ticks
end)
"#,
    );

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        LuaSandboxConfig {
            hard_budget_us: 50_000, // the rogue spin trips this; healthy ticks are ~100x under it
            warn_budget_us: 25_000,
            ..LuaSandboxConfig::default()
        },
    );
    rt.load_resource(&bundle_bad, &host).unwrap();
    rt.load_resource(&bundle_ok, &host).unwrap();

    // Ticking aborts `rogue-loop` cleanly via WatchdogTimeout WHILE `healthy-res` still runs!
    let err = rt
        .tick(40, &host)
        .expect_err("rogue loop must trip watchdog");
    assert!(
        matches!(err, ScriptError::WatchdogTimeout { ref resource, .. } if resource == "rogue-loop")
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "healthy_ticks"),
        Some(BagValue::Int(1))
    );
    let m = rt.metrics("rogue-loop").unwrap();
    assert!(m.throttled_ticks >= 1);

    let _ = fs::remove_dir_all(&dir_bad);
    let _ = fs::remove_dir_all(&dir_ok);
}

#[test]
fn memory_limit_contains_allocation_bomb() {
    let (dir, bundle) = make_resource(
        "oom",
        "oom-bomb",
        r#"
local bomb = {}
for i = 1, 100000 do
    bomb[i] = string.rep("A", 4096)
end
"#,
    );

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        LuaSandboxConfig {
            memory_limit_bytes: 2 * 1024 * 1024, // 2 MiB hard cap
            hard_budget_us: 200_000,
            ..LuaSandboxConfig::default()
        },
    );
    let err = rt
        .load_resource(&bundle, &host)
        .expect_err("allocation bomb must hit memory cap");
    assert!(matches!(err, ScriptError::Runtime { .. }));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn resource_style_events_exports_commands_keybinds_and_state_bags() {
    let (dir_a, bundle_a) = make_resource(
        "res_a",
        "cta-math",
        r#"
exports("add", function(a, b)
    return a + b
end)

RegisterNetEvent("cta:greet", function(who)
    TriggerClientEvent("cta:greetReply", source, "Hello " .. tostring(who))
end)

RegisterCommand("ping", function(src, args)
    GlobalState.last_ping = tostring(src) .. ":" .. tostring(args[1] or "")
end, false)

RegisterKeyMapping("+openmenu", "Open Menu", "keyboard", "F2")
"#,
    );

    let (dir_b, bundle_b) = make_resource(
        "res_b",
        "cta-consumer",
        r#"
exports("compute", function(x)
    local sum = exports["cta-math"]:add(x, 10)
    SetStateBag("global", "computed", sum, true)
    return sum
end)
"#,
    );

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle_a, &host).unwrap();
    rt.load_resource(&bundle_b, &host).unwrap();

    // 1. Cross-resource export invocation!
    let result = rt
        .call_export("cta-consumer", "compute", vec![ScriptValue::Int(32)], &host)
        .expect("cross-resource export");
    assert_eq!(result, ScriptValue::Int(42));
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "computed"),
        Some(BagValue::Int(42))
    );

    // 2. Network event dispatch invokes RegisterNetEvent handler & emits TriggerClientEvent!
    rt.dispatch_event(
        &ScriptEvent {
            name: "cta:greet".to_owned(),
            source: Some(PlayerId(5)),
            args: vec![ScriptValue::Str("Alex".to_owned())],
        },
        &host,
    )
    .unwrap();
    let out = host.drain_outbound_events();
    assert_eq!(
        out,
        vec![OutboundEvent::Client {
            resource: "cta-math".to_owned(),
            name: "cta:greetReply".to_owned(),
            target: EventTarget::Player(PlayerId(5)),
            args: vec![ScriptValue::Str("Hello Alex".to_owned())],
        }]
    );

    // 3. Command dispatch & KeyMapping registration verified.
    assert!(
        rt.dispatch_command(PlayerId(3), "ping", &["now".to_owned()], "ping now", &host)
            .unwrap()
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "last_ping"),
        Some(BagValue::Str("3:now".to_owned()))
    );
    assert_eq!(host.commands().len(), 1);
    assert_eq!(host.key_mappings().len(), 1);
    assert_eq!(host.key_mappings()[0].key, "F2");

    // 4. Clean unload removes resource.
    rt.unload_resource("cta-consumer").unwrap();
    assert!(matches!(
        rt.call_export("cta-consumer", "compute", vec![], &host),
        Err(ScriptError::ResourceNotLoaded(_))
    ));

    let _ = fs::remove_dir_all(&dir_a);
    let _ = fs::remove_dir_all(&dir_b);
}

#[test]
fn self_exports_and_post_load_registrations_work() {
    let (dir, bundle) = make_resource(
        "self_export_and_late_reg",
        "self-mod",
        r#"
exports("double", function(x)
    return x * 2
end)

exports("quad", function(x)
    return exports["self-mod"]:double(exports["self-mod"]:double(x))
end)

AddEventHandler("onResourceStart", function(res)
    if res == "self-mod" then
        exports("lateExport", function(v)
            return v + 100
        end)
        RegisterNetEvent("self:lateNet", function(val)
            GlobalState.late_net_val = val
        end)
        OnTick(function(dt)
            GlobalState.late_tick_ran = true
        end)
    end
end)
"#,
    );

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();

    // 1. Self-export (`exports["self-mod"]:double(...)`) succeeds after load!
    let quad = rt
        .call_export("self-mod", "quad", vec![ScriptValue::Int(7)], &host)
        .expect("self-export must succeed");
    assert_eq!(quad, ScriptValue::Int(28));

    // 2. Fire `onResourceStart` -> dynamically registers `lateExport`, `self:lateNet`, and `OnTick`!
    rt.dispatch_event(
        &ScriptEvent {
            name: "onResourceStart".to_owned(),
            source: None,
            args: vec![ScriptValue::Str("self-mod".to_owned())],
        },
        &host,
    )
    .unwrap();

    let late = rt
        .call_export("self-mod", "lateExport", vec![ScriptValue::Int(23)], &host)
        .expect("post-load export must succeed");
    assert_eq!(late, ScriptValue::Int(123));

    rt.dispatch_event(
        &ScriptEvent {
            name: "self:lateNet".to_owned(),
            source: Some(PlayerId(1)),
            args: vec![ScriptValue::Str("dynamic-ok".to_owned())],
        },
        &host,
    )
    .unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "late_net_val"),
        Some(BagValue::Str("dynamic-ok".to_owned()))
    );

    rt.tick(33, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "late_tick_ran"),
        Some(BagValue::Bool(true))
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn client_engine_natives_blips_hud_and_shop_zone() {
    use americasm_proto::{ShopKind, ShopZone};
    use americasm_scripting::{LocalPlayerSnapshot, MAX_BLIPS_PER_RESOURCE};

    let dir = std::env::temp_dir().join(format!(
        "cta_lua_client_natives_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let res_dir = dir.join("client-hud");
    fs::create_dir_all(res_dir.join("client")).unwrap();
    fs::write(
        res_dir.join("resource.toml"),
        r#"[resource]
name = "client-hud"
version = "1.0.0"

[scripts]
client = ["client/main.lua"]
"#,
    )
    .unwrap();
    fs::write(
        res_dir.join("client/main.lua"),
        r#"
RegisterNetEvent("test:run", function()
    local x, y, z = GetPlayerCoords()
    local hdg = GetPlayerHeading()
    local hp = GetPlayerHealth()
    local inVeh = IsPlayerInVehicle()
    local zone = GetCurrentShopZone()

    GlobalState.nat_x = x
    GlobalState.nat_hdg = hdg
    GlobalState.nat_hp = hp
    GlobalState.nat_veh = inVeh
    GlobalState.nat_zone = zone and zone.id or "none"

    -- NaN blip must be rejected (returns 0)
    GlobalState.bad_blip = AddBlipForCoord(0/0, 1.0, 2.0, "Bad")

    local b1 = AddBlipForCoord(10.0, 20.0, 30.0, "Downtown Shop")
    local b2 = AddBlipForCoord(40.0, 50.0, 60.0, "Hospital")
    GlobalState.blip1 = b1
    GlobalState.blip2 = b2
    GlobalState.removed_b1 = RemoveBlip(b1)

    -- Cap test: fill up to 64 active blips (1 already active from b2, so 63 more succeed, 64th returns 0)
    local last_ok = 0
    for i = 1, 63 do
        last_ok = AddBlipForCoord(i * 1.0, 0.0, 10.0, "B" .. i)
    end
    GlobalState.last_ok = last_ok
    GlobalState.over_cap = AddBlipForCoord(999.0, 0.0, 10.0, "Overflow")

    ShowNotification("Welcome to Harbor City RP!")
    ShowHelpText("[E] Open Boutique")
end)

RegisterNetEvent("test:ground", function()
    local gz = GetGroundZAt(10.0, 2.5)
    GlobalState.ground_z = gz or -1.0
    GlobalState.ground_nan = GetGroundZAt(0/0, 1.0) == nil
end)

RegisterNetEvent("test:ground-bounds", function()
    GlobalState.ground_edge = GetGroundZAt(20000, -20000)
    -- The fractional excess rounds away in f32, but the Lua input is outside.
    for _, v in ipairs({ 1e9, -1e9, 20000.0001, -20000.0001, 0/0, 1/0, -1/0 }) do
        assert(GetGroundZAt(v, 0) == nil, "unexpected ground at x=" .. tostring(v))
        assert(GetGroundZAt(0, v) == nil, "unexpected ground at y=" .. tostring(v))
    end
    GlobalState.ground_checked = true
end)
"#,
    )
    .unwrap();

    let bundle = ResourceBundle::load_from_dir(&res_dir).unwrap();
    let host = InMemoryHostApi::new();
    host.set_local_player_snapshot(LocalPlayerSnapshot {
        player_id: PlayerId(4),
        pos: [125.5, -310.25, 42.0],
        heading: 1.5,
        health: 175.0,
        in_vehicle: true,
        current_shop_zone: Some(ShopZone {
            id: "downtown_clothing_1".to_owned(),
            name: "Downtown Boutique".to_owned(),
            kind: ShopKind::Clothing,
            pos: [125.0, -310.0, 42.0],
            radius: 12.0,
        }),
        ..LocalPlayerSnapshot::default()
    });

    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();
    rt.dispatch_event(
        &ScriptEvent {
            name: "test:run".to_owned(),
            source: Some(PlayerId::SERVER),
            args: vec![],
        },
        &host,
    )
    .unwrap();

    assert_eq!(
        host.get_state_bag(BagTarget::Global, "nat_x"),
        Some(BagValue::Float(125.5))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "nat_hdg"),
        Some(BagValue::Float(1.5))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "nat_hp"),
        Some(BagValue::Float(175.0))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "nat_veh"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "nat_zone"),
        Some(BagValue::Str("downtown_clothing_1".to_owned()))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "bad_blip"),
        Some(BagValue::Int(0))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "removed_b1"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "over_cap"),
        Some(BagValue::Int(0))
    );
    assert_eq!(host.blips().len(), MAX_BLIPS_PER_RESOURCE);

    let notices = host.drain_hud_notices();
    assert_eq!(notices.len(), 2);
    assert_eq!(notices[0].text, "Welcome to Harbor City RP!");
    assert!(!notices[0].is_help);
    assert_eq!(notices[1].text, "[E] Open Boutique");
    assert!(notices[1].is_help);

    // `GetGroundZAt`: nil until the host attaches its ground probe, then the probe's answer.
    let ground = |rt: &mut LuaScriptRuntime| {
        rt.dispatch_event(
            &ScriptEvent {
                name: "test:ground".to_owned(),
                source: Some(PlayerId::SERVER),
                args: vec![],
            },
            &host,
        )
        .unwrap();
        host.get_state_bag(BagTarget::Global, "ground_z")
    };
    assert_eq!(ground(&mut rt), Some(BagValue::Float(-1.0)));
    rt.set_ground_probe(Some(std::sync::Arc::new(|x: f32, y: f32| {
        (x > 0.0).then_some(x + y)
    })));
    assert_eq!(ground(&mut rt), Some(BagValue::Float(12.5)));
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "ground_nan"),
        Some(BagValue::Bool(true))
    );

    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = calls.clone();
    rt.set_ground_probe(Some(std::sync::Arc::new(move |_, _| {
        count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(17.5)
    })));
    rt.dispatch_event(
        &ScriptEvent {
            name: "test:ground-bounds".to_owned(),
            source: Some(PlayerId::SERVER),
            args: vec![],
        },
        &host,
    )
    .unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "ground_edge"),
        Some(BagValue::Float(17.5))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "ground_checked"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn server_routing_bucket_natives_work() {
    use americasm_proto::NetEntityId;
    use americasm_scripting::RoutingBucketOp;
    use std::collections::{BTreeMap, HashMap};

    let (dir, bundle) = make_resource(
        "routing_buckets_lua",
        "bucket-test",
        r#"
RegisterNetEvent("buckets:run", function()
    GlobalState.initial_b1 = GetPlayerRoutingBucket(1)
    GlobalState.initial_b2 = GetPlayerRoutingBucket(2)
    -- Invalid / negative IDs must safely no-op without enqueuing host ops.
    SetPlayerRoutingBucket(0, 5)
    SetPlayerRoutingBucket(-1, 5)
    SetEntityRoutingBucket(0, 5)
    SetEntityRoutingBucket(-2, 5)
    SetPlayerRoutingBucket(1, 42)
    GlobalState.after_b1 = GetPlayerRoutingBucket(1)
    SetEntityRoutingBucket(99, 42)
end)
"#,
    );

    let host = InMemoryHostApi::new();
    let mut initial_host = BTreeMap::new();
    initial_host.insert(PlayerId(1), 0);
    initial_host.insert(PlayerId(2), 7);
    host.set_player_routing_buckets(initial_host);

    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    let mut initial_cache = HashMap::new();
    initial_cache.insert(PlayerId(1), 0);
    initial_cache.insert(PlayerId(2), 7);
    rt.sync_routing_buckets(initial_cache);
    rt.load_resource(&bundle, &host).unwrap();
    rt.dispatch_event(
        &ScriptEvent {
            name: "buckets:run".to_owned(),
            source: Some(PlayerId(1)),
            args: vec![],
        },
        &host,
    )
    .unwrap();

    assert_eq!(
        host.get_state_bag(BagTarget::Global, "initial_b1"),
        Some(BagValue::Int(0))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "initial_b2"),
        Some(BagValue::Int(7))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "after_b1"),
        Some(BagValue::Int(42))
    );

    let ops = host.drain_routing_bucket_ops();
    assert_eq!(
        ops,
        vec![
            RoutingBucketOp::Player(PlayerId(1), 42),
            RoutingBucketOp::Entity(NetEntityId(99), 42),
        ]
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn coroutine_watchdog_uncatchable_in_pcall_quarantines_and_isolates_dispatch() {
    // 1. Rogue resource tries to bypass LUA_MASKCOUNT via `coroutine.create` AND catch the abort
    //    inside `pcall` + `xpcall`!
    let (dir_bad1, bundle_bad1) = make_resource(
        "coro_pcall_attack",
        "aaa-coro-pcall",
        r#"
RegisterNetEvent("audit:go", function()
    local ok = pcall(function()
        local co = coroutine.create(function()
            while true do end
        end)
        coroutine.resume(co)
    end)
    -- Must NEVER reach here if watchdog aborts are uncatchable!
    GlobalState.escaped_pcall = ok
end)
"#,
    );
    // 2. Second rogue resource tries `coroutine.wrap` inside `xpcall` with a hostile error handler!
    let (dir_bad2, bundle_bad2) = make_resource(
        "coro_xpcall_attack",
        "aab-coro-wrap",
        r#"
RegisterNetEvent("audit:go", function()
    xpcall(function()
        local f = coroutine.wrap(function()
            while true do end
        end)
        f()
    end, function(err)
        GlobalState.escaped_xpcall = true
        while true do end
    end)
end)
"#,
    );
    // 3. Healthy resource sorted AFTER both rogue VMs MUST STILL receive the event!
    let (dir_ok, bundle_ok) = make_resource(
        "healthy_after_coro",
        "zzz-healthy-vm",
        r#"
local count = 0
RegisterNetEvent("audit:go", function()
    count = count + 1
    GlobalState.healthy_event_count = count
end)
"#,
    );

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        LuaSandboxConfig {
            hard_budget_us: 50_000, // the rogue spins trip this; the healthy sibling is ~100x under it
            warn_budget_us: 25_000,
            ..LuaSandboxConfig::default()
        },
    );
    rt.load_resource(&bundle_bad1, &host).unwrap();
    rt.load_resource(&bundle_bad2, &host).unwrap();
    rt.load_resource(&bundle_ok, &host).unwrap();

    let ev = ScriptEvent {
        name: "audit:go".to_owned(),
        source: Some(PlayerId(1)),
        args: vec![],
    };
    // 3 strikes within 60 s quarantine both offending VMs; on EVERY strike the watchdog abort
    // is uncatchable by `pcall`/`xpcall` AND the healthy sibling still receives the event!
    for strike in 1..=3 {
        let err = rt
            .dispatch_event(&ev, &host)
            .expect_err("coroutine infinite loop inside pcall must trip watchdog");
        assert!(
            matches!(err, ScriptError::WatchdogTimeout { .. }),
            "strike {strike}: err={err:?}"
        );

        // Neither `pcall` nor `xpcall` could catch/swallow the watchdog abort!
        assert_eq!(host.get_state_bag(BagTarget::Global, "escaped_pcall"), None);
        assert_eq!(
            host.get_state_bag(BagTarget::Global, "escaped_xpcall"),
            None
        );

        // Healthy resource sorted AFTER both rogue VMs STILL received the event!
        assert_eq!(
            host.get_state_bag(BagTarget::Global, "healthy_event_count"),
            Some(BagValue::Int(strike))
        );

        if strike < 3 {
            assert!(!rt.is_quarantined("aaa-coro-pcall"));
            assert!(!rt.is_quarantined("aab-coro-wrap"));
        }
    }

    // After 3 strikes within 60 s, BOTH offending resources are stopped & quarantined!
    assert!(rt.is_quarantined("aaa-coro-pcall"));
    assert!(rt.is_quarantined("aab-coro-wrap"));
    assert!(!rt.is_quarantined("zzz-healthy-vm"));

    // Subsequent dispatch succeeds cleanly with ZERO CPU wasted on quarantined rogue VMs!
    rt.dispatch_event(&ev, &host)
        .expect("quarantined VMs no longer run");
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "healthy_event_count"),
        Some(BagValue::Int(4))
    );

    let _ = fs::remove_dir_all(&dir_bad1);
    let _ = fs::remove_dir_all(&dir_bad2);
    let _ = fs::remove_dir_all(&dir_ok);
}

#[test]
fn pathological_string_pattern_and_rep_blocked_by_sandbox() {
    let (dir, bundle) = make_resource(
        "pattern_dos",
        "pattern-guard",
        r#"
RegisterNetEvent("pat:test", function()
    -- Catastrophic backtracking pattern (>8 quantifiers) -> blocked immediately!
    local ok_bt, err_bt = pcall(function()
        return string.find(string.rep("a", 40), string.rep("a?", 40) .. string.rep("a", 40))
    end)
    GlobalState.bt_blocked = not ok_bt

    -- Oversized pattern (>128 bytes) -> blocked immediately!
    local ok_len = pcall(function()
        return string.gsub("hello world", string.rep("a", 200), "x")
    end)
    GlobalState.len_blocked = not ok_len

    -- Oversized string.rep (>1 MiB) -> blocked immediately!
    local ok_rep = pcall(function()
        return string.rep("ABCD", 1000000)
    end)
    GlobalState.rep_blocked = not ok_rep

    -- Normal everyday patterns & plain find continue to work cleanly!
    local s, e = string.find("hello-harbor-123", "%d+")
    local replaced = ("foo bar"):gsub("bar", "baz")
    GlobalState.normal_ok = (s == 14 and e == 16 and replaced == "foo baz")
end)
"#,
    );

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();
    rt.dispatch_event(
        &ScriptEvent {
            name: "pat:test".to_owned(),
            source: Some(PlayerId(1)),
            args: vec![],
        },
        &host,
    )
    .unwrap();

    assert_eq!(
        host.get_state_bag(BagTarget::Global, "bt_blocked"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "len_blocked"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "rep_blocked"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "normal_ok"),
        Some(BagValue::Bool(true))
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mysql_transaction_reaches_the_bridge_whole_or_not_at_all() {
    use americasm_scripting::{DbBridge, DbRow, DbValue};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct TxDb {
        transactions: Mutex<Vec<Vec<(String, Vec<DbValue>, bool)>>>,
        single_calls: Mutex<usize>,
    }

    impl DbBridge for TxDb {
        fn query(&self, _: &str, _: &str, _: &[DbValue]) -> Result<Vec<DbRow>, String> {
            *self.single_calls.lock().unwrap() += 1;
            Ok(Vec::new())
        }

        fn execute(&self, _: &str, _: &str, _: &[DbValue]) -> Result<u64, String> {
            *self.single_calls.lock().unwrap() += 1;
            Ok(1)
        }

        fn execute_transaction(
            &self,
            _: &str,
            steps: Vec<(String, Vec<DbValue>, bool)>,
        ) -> Result<Vec<(u64, i64)>, String> {
            let fail = steps.iter().any(|(sql, _, _)| sql.contains("broken"));
            let n = steps.len();
            self.transactions.lock().unwrap().push(steps);
            if fail {
                Err("constraint failed (rolled back)".to_owned())
            } else {
                Ok(vec![(1, 0); n])
            }
        }
    }

    let db = Arc::new(TxDb::default());
    let (dir, bundle) = make_resource(
        "lua_mysql_tx_test",
        "bank-mod",
        r#"
RegisterNetEvent("tx:run", function()
    GlobalState.tx_ok = MySqlTransaction({
        { "UPDATE users SET money = money - ? WHERE id = ?", { 50, 1 } },
        { "UPDATE `users` SET money = money + ? WHERE id = ?", { 50, 2 } },
    }) == true
    -- An untranslatable statement stops the whole list before anything reaches the database.
    local ok_bad = pcall(MySqlTransaction, {
        { "UPDATE users SET money = 0 WHERE id = ?", { 1 } },
        { "GRANT ALL ON users TO bob", nil },
    })
    GlobalState.tx_bad_refused = not ok_bad
    -- A database failure is raised to the script, not reported as success.
    local ok_fail = pcall(MySqlTransaction, {
        { "UPDATE users SET money = 1 WHERE id = ?", { 1 } },
        { "UPDATE broken SET money = 1 WHERE id = ?", { 2 } },
    })
    GlobalState.tx_fail_raised = not ok_fail
end)
"#,
    );
    let host = InMemoryHostApi::new();
    host.set_db_bridge(Some(db.clone()));
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        // These tests check queue and database behaviour, not timing: a slow CI machine
        // must not trip the 2 ms default watchdog.
        LuaSandboxConfig {
            hard_budget_us: 200_000,
            ..LuaSandboxConfig::default()
        },
    );
    rt.load_resource(&bundle, &host).unwrap();
    rt.dispatch_event(
        &ScriptEvent {
            name: "tx:run".to_owned(),
            source: Some(PlayerId(1)),
            args: vec![],
        },
        &host,
    )
    .unwrap();
    for key in ["tx_ok", "tx_bad_refused", "tx_fail_raised"] {
        assert_eq!(
            host.get_state_bag(BagTarget::Global, key),
            Some(BagValue::Bool(true)),
            "{key}"
        );
    }
    let txs = db.transactions.lock().unwrap();
    // The good and the failing list each reached the bridge once, whole; the bad one never did.
    assert_eq!(txs.len(), 2);
    assert_eq!(txs[0].len(), 2);
    assert!(
        txs[0]
            .iter()
            .all(|(sql, _, query)| sql.contains("res_mysql__users") && !query)
    );
    assert_eq!(*db.single_calls.lock().unwrap(), 0);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mysql_modify_and_change_column_reach_the_bridge_as_column_changes() {
    use americasm_scripting::{ColumnChange, DbBridge, DbRow, DbValue};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct ColDb {
        changes: Mutex<Vec<(String, ColumnChange)>>,
        other_calls: Mutex<usize>,
    }

    impl DbBridge for ColDb {
        fn query(&self, _: &str, _: &str, _: &[DbValue]) -> Result<Vec<DbRow>, String> {
            *self.other_calls.lock().unwrap() += 1;
            Ok(Vec::new())
        }

        fn execute(&self, _: &str, _: &str, _: &[DbValue]) -> Result<u64, String> {
            *self.other_calls.lock().unwrap() += 1;
            Ok(1)
        }

        fn change_column(&self, resource: &str, change: &ColumnChange) -> Result<(), String> {
            self.changes
                .lock()
                .unwrap()
                .push((resource.to_owned(), change.clone()));
            if change.column == "broken" {
                return Err("NOT NULL constraint failed, nothing changed".to_owned());
            }
            Ok(())
        }
    }

    let db = Arc::new(ColDb::default());
    let (dir, bundle) = make_resource(
        "lua_mysql_modify_test",
        "garage-mod",
        r#"
RegisterNetEvent("col:run", function()
    local res = MySqlExecute("ALTER TABLE `users` CHANGE `note` `memo` TEXT NOT NULL DEFAULT ''")
    GlobalState.col_changed = type(res) == "table" and res.affectedRows == 0
    local ok_fail = pcall(MySqlExecute, "ALTER TABLE users MODIFY broken INT NOT NULL")
    GlobalState.col_fail_raised = not ok_fail
    -- Inside a transaction the change is refused before anything runs.
    local ok_tx = pcall(MySqlTransaction, { { "ALTER TABLE users MODIFY money BIGINT", nil } })
    GlobalState.col_tx_refused = not ok_tx
end)
"#,
    );
    let host = InMemoryHostApi::new();
    host.set_db_bridge(Some(db.clone()));
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        LuaSandboxConfig {
            hard_budget_us: 200_000,
            ..LuaSandboxConfig::default()
        },
    );
    rt.load_resource(&bundle, &host).unwrap();
    rt.dispatch_event(
        &ScriptEvent {
            name: "col:run".to_owned(),
            source: Some(PlayerId(1)),
            args: vec![],
        },
        &host,
    )
    .unwrap();
    for key in ["col_changed", "col_fail_raised", "col_tx_refused"] {
        assert_eq!(
            host.get_state_bag(BagTarget::Global, key),
            Some(BagValue::Bool(true)),
            "{key}"
        );
    }
    let changes = db.changes.lock().unwrap();
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].0, "mysql");
    assert_eq!(
        changes[0].1,
        ColumnChange {
            table: "res_mysql__users".to_owned(),
            column: "note".to_owned(),
            new_name: "memo".to_owned(),
            column_type: "TEXT".to_owned(),
            constraints: "NOT NULL DEFAULT ''".to_owned(),
        }
    );
    assert_eq!(*db.other_calls.lock().unwrap(), 0);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn server_lua_db_query_and_execute_parameterized_and_client_gated() {
    use americasm_scripting::{DbBridge, DbRow, DbValue};
    use std::sync::{Arc, Mutex};

    struct MockDb {
        executed: Mutex<Vec<(String, String, Vec<DbValue>)>>,
    }

    impl DbBridge for MockDb {
        fn query(
            &self,
            resource: &str,
            sql: &str,
            params: &[DbValue],
        ) -> Result<Vec<DbRow>, String> {
            self.executed.lock().unwrap().push((
                resource.to_owned(),
                sql.to_owned(),
                params.to_vec(),
            ));
            Ok(vec![vec![
                ("id".to_owned(), DbValue::Int(7)),
                ("name".to_owned(), DbValue::Text("Medkit".to_owned())),
            ]])
        }

        fn execute(&self, resource: &str, sql: &str, params: &[DbValue]) -> Result<u64, String> {
            self.executed.lock().unwrap().push((
                resource.to_owned(),
                sql.to_owned(),
                params.to_vec(),
            ));
            Ok(1)
        }
    }

    let mock_db = Arc::new(MockDb {
        executed: Mutex::new(Vec::new()),
    });

    let (dir, bundle) = make_resource(
        "lua_db_test",
        "shop-mod",
        r#"
RegisterNetEvent("db:run", function()
    local created = DbExecute("CREATE TABLE IF NOT EXISTS res_shop_mod_items (id INTEGER, name TEXT)", {})
    local inserted = DbExecute("INSERT INTO res_shop_mod_items (id, name) VALUES (?, ?)", { 7, "Medkit" })
    local rows = DbQuery("SELECT id, name FROM res_shop_mod_items WHERE id = ?", { 7 })
    GlobalState.db_ok = (created == 1 and inserted == 1 and #rows == 1 and rows[1].id == 7 and rows[1].name == "Medkit")

    -- Core table & cross-resource attempts MUST fail before touching the DB bridge!
    local ok_core = pcall(function() return DbQuery("SELECT * FROM characters", {}) end)
    local ok_other = pcall(function() return DbExecute("DELETE FROM res_other_mod_items WHERE id = ?", { 1 }) end)
    local ok_map = pcall(function() return DbQuery("SELECT * FROM res_shop_mod_items WHERE id = ?", { id = 7 }) end)
    GlobalState.db_isolated = (not ok_core and not ok_other and not ok_map)
end)
"#,
    );

    let host = InMemoryHostApi::new();
    host.set_db_bridge(Some(mock_db.clone()));
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();
    rt.dispatch_event(
        &ScriptEvent {
            name: "db:run".to_owned(),
            source: Some(PlayerId(1)),
            args: vec![],
        },
        &host,
    )
    .unwrap();

    assert_eq!(
        host.get_state_bag(BagTarget::Global, "db_ok"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "db_isolated"),
        Some(BagValue::Bool(true))
    );
    // Exactly 3 valid calls reached the bridge; all 3 invalid calls were blocked beforehand!
    assert_eq!(mock_db.executed.lock().unwrap().len(), 3);

    // Client-side Lua VM MUST NOT expose `DbQuery` or `DbExecute` at all!
    let (cdir, _cbundle) = make_resource(
        "lua_db_client_test",
        "client-mod",
        r#"
RegisterNetEvent("db:check_client", function()
    GlobalState.client_no_db = (DbQuery == nil and DbExecute == nil)
end)
"#,
    );
    // Write as client_scripts manifest so client VM loads it.
    let cmanifest = "[resource]\nname = \"client-mod\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client.lua\"]\n";
    fs::write(cdir.join("resource.toml"), cmanifest).unwrap();
    fs::write(
        cdir.join("client.lua"),
        "RegisterNetEvent(\"db:check_client\", function() GlobalState.client_no_db = (DbQuery == nil and DbExecute == nil) end)\n",
    )
    .unwrap();
    let cbundle = americasm_resources::ResourceBundle::load_from_dir(&cdir).unwrap();
    let chost = InMemoryHostApi::new();
    let mut crt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    crt.load_resource(&cbundle, &chost).unwrap();
    crt.dispatch_event(
        &ScriptEvent {
            name: "db:check_client".to_owned(),
            source: Some(PlayerId::SERVER),
            args: vec![],
        },
        &chost,
    )
    .unwrap();
    assert_eq!(
        chost.get_state_bag(BagTarget::Global, "client_no_db"),
        Some(BagValue::Bool(true))
    );

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&cdir);
}

#[test]
fn cancel_event_and_http_bridge_server_only_gating() {
    use americasm_scripting::HttpBridge;
    use std::sync::{Arc, Mutex};

    struct MockHttp {
        calls: Mutex<Vec<(String, String, String, String)>>,
    }

    impl HttpBridge for MockHttp {
        fn perform_request(
            &self,
            resource: &str,
            url: &str,
            method: &str,
            body: &str,
            _headers: &[(String, String)],
        ) -> Result<String, String> {
            if url.contains("127.0.0.1") {
                return Err("SSRF blocked: loopback".to_owned());
            }
            self.calls.lock().unwrap().push((
                resource.to_owned(),
                url.to_owned(),
                method.to_owned(),
                body.to_owned(),
            ));
            Ok("queued".to_owned())
        }
    }

    let mock_http = Arc::new(MockHttp {
        calls: Mutex::new(Vec::new()),
    });

    let (dir, bundle) = make_resource(
        "cancel_and_http",
        "ac-guard",
        r#"
AddEventHandler("OnEntityCreating", function(src, kind, model, x, y, z)
    GlobalState.was_before = WasEventCanceled()
    if model == 999 then
        CancelEvent()
    end
    GlobalState.was_after = WasEventCanceled()
end)

AddEventHandler("test:webhook", function()
    local ok1, msg1 = PerformHttpRequest("https://hooks.example.com/ac", "POST", '{"hit":1}', { ["X-Test"] = "ok" })
    local ok2, msg2 = PerformHttpRequest("http://127.0.0.1:8080/secret", "POST", "x")
    GlobalState.wh_ok = ok1
    GlobalState.wh_msg = msg1
    GlobalState.wh_ssrf_blocked = (not ok2 and string.find(msg2, "SSRF") ~= nil)
end)
"#,
    );

    let host = InMemoryHostApi::new();
    host.set_http_bridge(Some(mock_http.clone()));
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();

    // Non-blacklisted model is NOT canceled.
    let canceled_ok = rt
        .dispatch_event_cancellable(
            &ScriptEvent {
                name: "OnEntityCreating".to_owned(),
                source: None,
                args: vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("vehicle".to_owned()),
                    ScriptValue::Int(100),
                    ScriptValue::Float(0.0),
                    ScriptValue::Float(0.0),
                    ScriptValue::Float(0.0),
                ],
            },
            &host,
        )
        .unwrap();
    assert!(!canceled_ok);
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "was_after"),
        Some(BagValue::Bool(false))
    );

    // Blacklisted model 999 IS canceled!
    let canceled_bad = rt
        .dispatch_event_cancellable(
            &ScriptEvent {
                name: "OnEntityCreating".to_owned(),
                source: None,
                args: vec![
                    ScriptValue::Int(1),
                    ScriptValue::Str("vehicle".to_owned()),
                    ScriptValue::Int(999),
                    ScriptValue::Float(0.0),
                    ScriptValue::Float(0.0),
                    ScriptValue::Float(0.0),
                ],
            },
            &host,
        )
        .unwrap();
    assert!(canceled_bad);
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "was_before"),
        Some(BagValue::Bool(false))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "was_after"),
        Some(BagValue::Bool(true))
    );

    // Server webhook call passes allowlisted URL & rejects SSRF URL.
    rt.dispatch_event(
        &ScriptEvent {
            name: "test:webhook".to_owned(),
            source: None,
            args: vec![],
        },
        &host,
    )
    .unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "wh_ok"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "wh_ssrf_blocked"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(mock_http.calls.lock().unwrap().len(), 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn server_lua_economy_natives_bounds_and_client_gating() {
    use americasm_scripting::EconomyBridge;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    struct MockEcon {
        balances: Mutex<HashMap<(PlayerId, String), i64>>,
    }

    impl EconomyBridge for MockEcon {
        fn get_money(&self, player_id: PlayerId, account: &str) -> Result<i64, String> {
            Ok(*self
                .balances
                .lock()
                .unwrap()
                .get(&(player_id, account.to_owned()))
                .unwrap_or(&0))
        }

        fn set_money(
            &self,
            player_id: PlayerId,
            account: &str,
            amount: i64,
        ) -> Result<i64, String> {
            self.balances
                .lock()
                .unwrap()
                .insert((player_id, account.to_owned()), amount);
            Ok(amount)
        }

        fn add_money(&self, player_id: PlayerId, account: &str, delta: i64) -> Result<i64, String> {
            let mut g = self.balances.lock().unwrap();
            let e = g.entry((player_id, account.to_owned())).or_insert(0);
            *e += delta;
            Ok(*e)
        }

        fn remove_money(
            &self,
            player_id: PlayerId,
            account: &str,
            delta: i64,
        ) -> Result<i64, String> {
            let mut g = self.balances.lock().unwrap();
            let e = g.entry((player_id, account.to_owned())).or_insert(0);
            if *e < delta {
                return Err("insufficient funds".to_owned());
            }
            *e -= delta;
            Ok(*e)
        }

        fn transfer_money(
            &self,
            from: PlayerId,
            to: PlayerId,
            account: &str,
            amount: i64,
        ) -> Result<(i64, i64), String> {
            if from == to {
                return Err("self transfer".to_owned());
            }
            let mut g = self.balances.lock().unwrap();
            let fb = *g.get(&(from, account.to_owned())).unwrap_or(&0);
            if fb < amount {
                return Err("insufficient funds".to_owned());
            }
            let tb = *g.get(&(to, account.to_owned())).unwrap_or(&0);
            g.insert((from, account.to_owned()), fb - amount);
            g.insert((to, account.to_owned()), tb + amount);
            Ok((fb - amount, tb + amount))
        }
    }

    let econ = Arc::new(MockEcon {
        balances: Mutex::new(HashMap::new()),
    });

    let (dir, bundle) = make_resource(
        "lua_econ_natives",
        "econ-test",
        r#"
AddEventHandler("econ:run", function()
    local ok1, b1 = SetPlayerMoney(1, "cash", 1000)
    local ok2, b2 = AddPlayerMoney(1, "cash", 250)
    local ok3, b3 = RemovePlayerMoney(1, "cash", 50)
    local ok4, b4 = SetPlayerMoney(1, "crypto_1", 500)
    local ok5, fb, tb = TransferPlayerMoney(1, 2, "crypto_1", 200)
    GlobalState.econ_happy = (
        ok1 and b1 == 1000
        and ok2 and b2 == 1250
        and ok3 and b3 == 1200
        and GetPlayerMoney(1, "cash") == 1200
        and ok4 and b4 == 500
        and ok5 and fb == 300 and tb == 200
        and GetPlayerMoney(2, "crypto_1") == 200
    )

    -- Strict rejection of NaN, inf, fractional floats, negatives, invalid player IDs & bad account names!
    local nan = 0 / 0
    local inf = math.huge
    local bad_nan = AddPlayerMoney(1, "cash", nan)
    local bad_inf = SetPlayerMoney(1, "cash", inf)
    local bad_frac = AddPlayerMoney(1, "cash", 12.5)
    local bad_neg = RemovePlayerMoney(1, "cash", -10)
    local bad_acct = SetPlayerMoney(1, "BAD-ACCT!", 100)
    local bad_pid = SetPlayerMoney(0, "cash", 100)
    local bad_zero_xfer = TransferPlayerMoney(1, 2, "cash", 0)
    GlobalState.econ_rejected = (
        not bad_nan and not bad_inf and not bad_frac and not bad_neg
        and not bad_acct and not bad_pid and not bad_zero_xfer
    )
end)
"#,
    );

    let host = InMemoryHostApi::new();
    host.set_economy_bridge(Some(econ));
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();
    rt.dispatch_event(
        &ScriptEvent {
            name: "econ:run".to_owned(),
            source: None,
            args: vec![],
        },
        &host,
    )
    .unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "econ_happy"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "econ_rejected"),
        Some(BagValue::Bool(true))
    );

    // Client-side Lua VM MUST NOT expose any of the 5 server economy natives!
    let (cdir, _) = make_resource("lua_econ_client", "econ-client", "");
    fs::write(
        cdir.join("resource.toml"),
        "[resource]\nname = \"econ-client\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client.lua\"]\n",
    )
    .unwrap();
    fs::write(
        cdir.join("client.lua"),
        "RegisterNetEvent(\"econ:client\", function() GlobalState.client_no_econ = (GetPlayerMoney == nil and SetPlayerMoney == nil and AddPlayerMoney == nil and RemovePlayerMoney == nil and TransferPlayerMoney == nil) end)\n",
    )
    .unwrap();
    let cbundle = americasm_resources::ResourceBundle::load_from_dir(&cdir).unwrap();
    let chost = InMemoryHostApi::new();
    let mut crt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    crt.load_resource(&cbundle, &chost).unwrap();
    crt.dispatch_event(
        &ScriptEvent {
            name: "econ:client".to_owned(),
            source: Some(PlayerId::SERVER),
            args: vec![],
        },
        &chost,
    )
    .unwrap();
    assert_eq!(
        chost.get_state_bag(BagTarget::Global, "client_no_econ"),
        Some(BagValue::Bool(true))
    );

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&cdir);
}

#[test]
fn create_thread_wait_and_citizen_aliases_deterministic_ordering() {
    let (dir, bundle) = make_resource(
        "create_thread_ordering",
        "sched-order",
        r#"
local log = {}
local function record(tag)
    log[#log + 1] = tag
    GlobalState.seq = table.concat(log, ",")
end

-- Wait() outside a thread MUST fail cleanly!
local main_wait_ok = pcall(function() Wait(10) end)
GlobalState.main_wait_rejected = (not main_wait_ok)

CreateThread(function()
    record("A0")
    Wait(50)
    record("A50")
    Wait(100)
    record("A150")
end)

Citizen.CreateThread(function()
    record("B0")
    Citizen.Wait(100)
    record("B100")
end)
"#,
    );

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "main_wait_rejected"),
        Some(BagValue::Bool(true))
    );
    // Nothing has run yet until the first tick.
    assert_eq!(host.get_state_bag(BagTarget::Global, "seq"), None);

    // Tick 1 (now = 25ms): both A and B start in FIFO order -> A0, B0.
    rt.tick(25, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "seq"),
        Some(BagValue::Str("A0,B0".to_owned()))
    );

    // Tick 2 (now = 50ms): A wakes at 25+50=75ms, B wakes at 25+100=125ms -> neither due yet.
    rt.tick(25, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "seq"),
        Some(BagValue::Str("A0,B0".to_owned()))
    );

    // Tick 3 (now = 75ms): A wakes -> A50 (next wake at 75+100=175ms).
    rt.tick(25, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "seq"),
        Some(BagValue::Str("A0,B0,A50".to_owned()))
    );

    // Tick 4 (now = 125ms): B wakes -> B100 (finishes).
    rt.tick(50, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "seq"),
        Some(BagValue::Str("A0,B0,A50,B100".to_owned()))
    );

    // Tick 5 (now = 175ms): A wakes -> A150 (finishes).
    rt.tick(50, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "seq"),
        Some(BagValue::Str("A0,B0,A50,B100,A150".to_owned()))
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn set_timeout_and_citizen_set_timeout_firing_and_nested_wait() {
    let (dir, bundle) = make_resource(
        "set_timeout",
        "timeout-test",
        r#"
local out = {}
local function push(tag)
    out[#out + 1] = tag
    GlobalState.timers = table.concat(out, ",")
end

SetTimeout(50, function()
    push("T50_start")
    Wait(40)
    push("T50_after40")
end)

Citizen.SetTimeout(100, function()
    push("T100")
end)
"#,
    );

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    rt.load_resource(&bundle, &host).unwrap();

    // 40ms elapsed: nothing fired yet.
    rt.tick(40, &host).unwrap();
    assert_eq!(host.get_state_bag(BagTarget::Global, "timers"), None);

    // 50ms elapsed: T50 fires and yields for 40ms (wake at 90ms).
    rt.tick(10, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "timers"),
        Some(BagValue::Str("T50_start".to_owned()))
    );

    // 90ms elapsed: T50 resumes and finishes; T100 still waiting.
    rt.tick(40, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "timers"),
        Some(BagValue::Str("T50_start,T50_after40".to_owned()))
    );

    // 100ms elapsed: T100 fires and finishes.
    rt.tick(10, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "timers"),
        Some(BagValue::Str("T50_start,T50_after40,T100".to_owned()))
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wait_zero_anti_spin_runs_exactly_once_per_tick() {
    let (dir, bundle) = make_resource(
        "wait_zero_antispin",
        "antispin-test",
        r#"
local iters = 0
CreateThread(function()
    while true do
        iters = iters + 1
        GlobalState.spin_iters = iters
        Wait(0)
    end
end)
"#,
    );

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();

    for expected in 1..=5 {
        rt.tick(16, &host).unwrap();
        assert_eq!(
            host.get_state_bag(BagTarget::Global, "spin_iters"),
            Some(BagValue::Int(expected))
        );
    }
    // Even with dt_ms = 0, Wait(0) resumes AT MOST ONCE per tick() call!
    rt.tick(0, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "spin_iters"),
        Some(BagValue::Int(6))
    );
    rt.tick(0, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "spin_iters"),
        Some(BagValue::Int(7))
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn runaway_create_thread_watchdog_aborts_and_quarantines_isolating_siblings() {
    let (dir_good, bundle_good) = make_resource(
        "sched_good",
        "aaa-good",
        r#"
local n = 0
CreateThread(function()
    while true do
        n = n + 1
        GlobalState.good_ticks = n
        Wait(0)
    end
end)
"#,
    );
    let (dir_bad, bundle_bad) = make_resource(
        "sched_bad",
        "zzz-rogue-thread",
        r#"
CreateThread(function()
    -- Attempt to hide an infinite loop inside pcall inside a CreateThread coroutine!
    pcall(function()
        while true do
        end
    end)
    GlobalState.rogue_escaped = true
end)
"#,
    );

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    rt.load_resource(&bundle_good, &host).unwrap();
    rt.load_resource(&bundle_bad, &host).unwrap();

    let err = rt
        .tick(16, &host)
        .expect_err("rogue thread must trip watchdog");
    assert!(
        matches!(err, ScriptError::WatchdogTimeout { ref resource, .. } if resource == "zzz-rogue-thread"),
        "unexpected error: {err:?}"
    );
    assert!(rt.is_quarantined("zzz-rogue-thread"));
    assert!(!rt.is_quarantined("aaa-good"));
    assert_eq!(host.get_state_bag(BagTarget::Global, "rogue_escaped"), None);
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "good_ticks"),
        Some(BagValue::Int(1))
    );

    // Subsequent ticks succeed and healthy sibling keeps advancing while rogue stays quarantined!
    rt.tick(16, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "good_ticks"),
        Some(BagValue::Int(2))
    );

    let _ = fs::remove_dir_all(&dir_good);
    let _ = fs::remove_dir_all(&dir_bad);
}

#[test]
fn max_threads_per_vm_cap_enforced_and_reclaimed_on_finish() {
    let script = format!(
        r#"
local done = 0
for i = 1, {MAX_THREADS_PER_VM} do
    CreateThread(function()
        Wait(50)
        done = done + 1
        GlobalState.threads_done = done
    end)
end

local ok_ct, err_ct = pcall(function()
    CreateThread(function() end)
end)
local ok_to, err_to = pcall(function()
    SetTimeout(10, function() end)
end)
GlobalState.cap_ct_blocked = (not ok_ct and string.find(tostring(err_ct), "maximum active threads") ~= nil)
GlobalState.cap_to_blocked = (not ok_to and string.find(tostring(err_to), "maximum active threads") ~= nil)

AddEventHandler("spawn:after_reclaim", function()
    CreateThread(function()
        GlobalState.reclaimed_ok = true
    end)
end)
"#
    );
    let (dir, bundle) = make_resource("thread_cap", "cap-test", &script);

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "cap_ct_blocked"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "cap_to_blocked"),
        Some(BagValue::Bool(true))
    );

    // Tick 1 (now = 10ms): all 64 start and yield for 50ms (wake at 60ms).
    rt.tick(10, &host).unwrap();
    assert_eq!(host.get_state_bag(BagTarget::Global, "threads_done"), None);

    // Tick 2 (now = 60ms): all 64 wake, finish, and are reclaimed from the Lua registry!
    rt.tick(50, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "threads_done"),
        Some(BagValue::Int(MAX_THREADS_PER_VM as i64))
    );

    // Now spawning a fresh thread succeeds cleanly (0 leaked slots!).
    rt.dispatch_event(
        &ScriptEvent {
            name: "spawn:after_reclaim".to_owned(),
            source: None,
            args: vec![],
        },
        &host,
    )
    .unwrap();
    rt.tick(16, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "reclaimed_ok"),
        Some(BagValue::Bool(true))
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn convars_lua_roundtrip_bounds_and_client_write_rejection() {
    let (dir, bundle) = make_resource(
        "convars_server",
        "convar-srv",
        r#"
-- Read host-seeded ConVars and defaults
GlobalState.seeded_name = GetConvar("sv_hostname", "fallback")
GlobalState.seeded_max = GetConvarInt("sv_maxclients", 32)
GlobalState.missing_str = GetConvar("sv_unset", "default_val")
GlobalState.missing_int = GetConvarInt("sv_unset_int", 99)

-- Write server-only and replicated ConVars + verify same-tick visibility
SetConvar("sv_secret_token", "only-server")
SetConvarReplicated("sv_rp_mode", "hardcore")
SetConvarReplicated("sv_tax_pct", 15)
GlobalState.same_tick_mode = GetConvar("sv_rp_mode", "")
GlobalState.same_tick_tax = GetConvarInt("sv_tax_pct", 0)

-- Bounds enforcement: >64B key and >512B value MUST error cleanly!
local long_key_ok = pcall(function() SetConvar(string.rep("k", 129), "1") end)
local long_val_ok = pcall(function() SetConvar("sv_ok", string.rep("v", 4097)) end)
GlobalState.bounds_enforced = (not long_key_ok and not long_val_ok)
"#,
    );

    let host = InMemoryHostApi::new();
    host.set_convar_value("sv_hostname", "AmericasM RP", true)
        .unwrap();
    host.set_convar_value("sv_maxclients", "64", true).unwrap();

    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();

    assert_eq!(
        host.get_state_bag(BagTarget::Global, "seeded_name"),
        Some(BagValue::Str("AmericasM RP".to_owned()))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "seeded_max"),
        Some(BagValue::Int(64))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "missing_str"),
        Some(BagValue::Str("default_val".to_owned()))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "missing_int"),
        Some(BagValue::Int(99))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "same_tick_mode"),
        Some(BagValue::Str("hardcore".to_owned()))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "same_tick_tax"),
        Some(BagValue::Int(15))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "bounds_enforced"),
        Some(BagValue::Bool(true))
    );

    // Flushed back into host ConvarStore with correct replication flags!
    assert_eq!(
        host.get_convar_value("sv_secret_token"),
        Some("only-server".to_owned())
    );
    let rep = host.replicated_convars();
    assert!(rep.contains(&("sv_rp_mode".to_owned(), "hardcore".to_owned())));
    assert!(rep.contains(&("sv_tax_pct".to_owned(), "15".to_owned())));
    assert!(!rep.iter().any(|(k, _)| k == "sv_secret_token"));

    // Client-side Lua VM can read replicated ConVars, and MUST NOT expose SetConvar / SetConvarReplicated!
    let (cdir, _) = make_resource("convars_client", "convar-cli", "");
    fs::write(
        cdir.join("resource.toml"),
        "[resource]\nname = \"convar-cli\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client.lua\"]\n",
    )
    .unwrap();
    fs::write(
        cdir.join("client.lua"),
        r#"
GlobalState.client_write_blocked = (SetConvar == nil and SetConvarReplicated == nil)
GlobalState.client_rp_mode = GetConvar("sv_rp_mode", "none")
GlobalState.client_tax = GetConvarInt("sv_tax_pct", -1)
"#,
    )
    .unwrap();
    let cbundle = ResourceBundle::load_from_dir(&cdir).unwrap();
    let chost = InMemoryHostApi::new();
    for (k, v) in rep {
        chost.set_convar_value(&k, &v, true).unwrap();
    }
    let mut crt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    crt.load_resource(&cbundle, &chost).unwrap();
    assert_eq!(
        chost.get_state_bag(BagTarget::Global, "client_write_blocked"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        chost.get_state_bag(BagTarget::Global, "client_rp_mode"),
        Some(BagValue::Str("hardcore".to_owned()))
    );
    assert_eq!(
        chost.get_state_bag(BagTarget::Global, "client_tax"),
        Some(BagValue::Int(15))
    );

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&cdir);
}

#[test]
fn wave_d2_state_bag_tables_node_budget_and_string_rep_gsub_guards() {
    let (dir, bundle) = make_resource(
        "wave_d2_tables_strings",
        "d2-safety",
        r#"
-- 1. P1-05: Lua tables round-trip losslessly through GlobalState / GetStateBag!
GlobalState.cfg = { a = 42, nested = { "x", "y" } }
local readback = GlobalState.cfg
GlobalState.table_rt_ok = (
    type(readback) == "table"
    and readback.a == 42
    and type(readback.nested) == "table"
    and readback.nested[1] == "x"
    and readback.nested[2] == "y"
)

-- 2. P1-05: 50,000-entry table passed to TriggerServerEvent MUST error immediately (node cap)!
local huge = {}
for i = 1, 50000 do
    huge[i] = i
end
local ok_huge, err_huge = pcall(function()
    TriggerServerEvent("evt:huge", huge)
end)
GlobalState.huge_blocked = (not ok_huge and string.find(tostring(err_huge), "conversion node limit") ~= nil)

-- 3. P1-05: Numeric string.rep coercion bypass MUST be rejected!
local ok_rep, err_rep = pcall(function()
    return string.rep(12345678, 500000)
end)
GlobalState.num_rep_blocked = (not ok_rep and string.find(tostring(err_rep), "exceeds sandbox limit") ~= nil)

-- 4. P2-07: string.gsub replacement amplification MUST be rejected before allocation!
local ok_gsub, err_gsub = pcall(function()
    return string.gsub(string.rep("a", 4096), "a", string.rep("b", 4096))
end)
GlobalState.gsub_blocked = (not ok_gsub and string.find(tostring(err_gsub), "exceeds sandbox limit") ~= nil)
"#,
    );

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    rt.load_resource(&bundle, &host).unwrap();

    assert_eq!(
        host.get_state_bag(BagTarget::Global, "table_rt_ok"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "huge_blocked"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "num_rep_blocked"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "gsub_blocked"),
        Some(BagValue::Bool(true))
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wave_d2_sync_host_cache_prunes_deleted_bags_and_preserves_private_bags() {
    let (dir, bundle) = make_resource(
        "wave_d2_bag_sync",
        "d2-bags",
        r#"
SetStateBag("global", "srv_private", "secret_val", false)
SetStateBag("global", "pub_key", "v1", true)

AddEventHandler("bags:check", function()
    GlobalState.seen_private = GetStateBag("global", "srv_private")
    GlobalState.seen_pub_nil = (GetStateBag("global", "pub_key") == nil)
    GlobalState.seen_new_pub = GetStateBag("global", "pub_v2")
end)

AddEventHandler("bags:delete_self", function()
    SetStateBag("global", "srv_private", nil, false)
    GlobalState.private_after_del_nil = (GetStateBag("global", "srv_private") == nil)
end)
"#,
    );

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();

    // 1. Full store sync (`host.sync_state_bags_from`) + `sync_host_cache` (the exact server/client
    //    tick pattern): `pub_key` deleted in `StateBagStore` MUST be pruned from Lua cache, while
    //    `srv_private` (`replicated == false`) MUST survive!
    let mut store = americasm_proto::StateBagStore::new();
    store.apply_authoritative(
        BagTarget::Global,
        "srv_private",
        BagValue::Str("secret_val".to_owned()),
        false,
    );
    store.apply_authoritative(
        BagTarget::Global,
        "pub_v2",
        BagValue::Str("fresh".to_owned()),
        true,
    );
    host.sync_state_bags_from(&store);
    rt.sync_host_cache(
        std::collections::HashMap::new(),
        store
            .replicated_snapshot()
            .into_iter()
            .map(|d| (d.target, d.key, d.value)),
    );
    rt.dispatch_event(
        &ScriptEvent {
            name: "bags:check".to_owned(),
            source: None,
            args: vec![],
        },
        &host,
    )
    .unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "seen_private"),
        Some(BagValue::Str("secret_val".to_owned()))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "seen_pub_nil"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "seen_new_pub"),
        Some(BagValue::Str("fresh".to_owned()))
    );

    // 2. `replace_host_cache` ALSO prunes deleted replicated keys while preserving private bags!
    rt.replace_host_cache(
        std::collections::HashMap::new(),
        vec![(
            BagTarget::Global,
            "pub_v2".to_owned(),
            BagValue::Str("replaced".to_owned()),
        )],
    );

    // 3. Setting a bag to nil deletes it immediately from both Lua cache and host!
    rt.dispatch_event(
        &ScriptEvent {
            name: "bags:delete_self".to_owned(),
            source: None,
            args: vec![],
        },
        &host,
    )
    .unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "private_after_del_nil"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(host.get_state_bag(BagTarget::Global, "srv_private"), None);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wave_d2_blip_id_parity_cancel_event_preservation_and_export_watchdog() {
    // 1. P1-13 (Blip ID parity): Host already has 2 blips (IDs 1 & 2); Lua creates blip -> removes it ->
    //    exact host blip is removed while host's 2 pre-existing blips stay untouched!
    let (bdir, bbundle) = make_resource(
        "wave_d2_blips",
        "d2-blips",
        r#"
local my_id = 0
AddEventHandler("blip:add", function()
    my_id = AddBlipForCoord(10.0, 20.0, 30.0, "LuaShop")
    GlobalState.lua_blip_id = my_id
end)
AddEventHandler("blip:remove", function()
    GlobalState.removed_ok = RemoveBlip(my_id)
end)
"#,
    );
    let bhost = InMemoryHostApi::new();
    let pre1 = bhost
        .add_blip_for_coord("host-core", [1.0, 2.0, 3.0], "Host1")
        .unwrap();
    let pre2 = bhost
        .add_blip_for_coord("host-core", [4.0, 5.0, 6.0], "Host2")
        .unwrap();
    assert_eq!((pre1, pre2), (1, 2));

    let mut brt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    brt.load_resource(&bbundle, &bhost).unwrap();
    brt.dispatch_event(
        &ScriptEvent {
            name: "blip:add".to_owned(),
            source: None,
            args: vec![],
        },
        &bhost,
    )
    .unwrap();
    assert_eq!(
        bhost.get_state_bag(BagTarget::Global, "lua_blip_id"),
        Some(BagValue::Int(3))
    );
    assert_eq!(bhost.blips().len(), 3);

    brt.dispatch_event(
        &ScriptEvent {
            name: "blip:remove".to_owned(),
            source: None,
            args: vec![],
        },
        &bhost,
    )
    .unwrap();
    assert_eq!(
        bhost.get_state_bag(BagTarget::Global, "removed_ok"),
        Some(BagValue::Bool(true))
    );
    let remaining_ids: Vec<u32> = bhost.blips().into_iter().map(|b| b.id).collect();
    assert_eq!(remaining_ids, vec![1, 2]);

    // 2. P1-13 (CancelEvent preservation): Resource A errors, Resource B calls CancelEvent() ->
    //    dispatch_event_cancellable MUST return Ok(true) and NEVER un-cancel!
    let (edir_a, ebundle_a) = make_resource(
        "wave_d2_err_a",
        "aaa-err",
        r#"
AddEventHandler("OnEntityCreating", function()
    error("boom from sibling A")
end)
"#,
    );
    let (edir_b, ebundle_b) = make_resource(
        "wave_d2_cancel_b",
        "zzz-cancel",
        r#"
AddEventHandler("OnEntityCreating", function()
    CancelEvent()
end)
"#,
    );
    let ehost = InMemoryHostApi::new();
    let mut ert = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    ert.load_resource(&ebundle_a, &ehost).unwrap();
    ert.load_resource(&ebundle_b, &ehost).unwrap();
    let ev = ScriptEvent {
        name: "OnEntityCreating".to_owned(),
        source: None,
        args: vec![],
    };
    assert!(ert.dispatch_event_cancellable(&ev, &ehost).unwrap());
    let (canceled, errs) = ert
        .dispatch_event_cancellable_detailed(&ev, &ehost)
        .unwrap();
    assert!(canceled);
    assert_eq!(errs.len(), 1);
    assert!(matches!(errs[0], ScriptError::Runtime { ref resource, .. } if resource == "aaa-err"));

    // 3. P1-13 (Cross-resource export watchdog): tight export call loop MUST trip caller's watchdog
    //    within hard_budget_us and quarantine caller while leaving callee healthy!
    let (xdir_callee, xbundle_callee) = make_resource(
        "wave_d2_export_callee",
        "aaa-callee",
        r#"
exports("noop", function(x) return x end)
"#,
    );
    let (xdir_caller, xbundle_caller) = make_resource(
        "wave_d2_export_caller",
        "zzz-caller",
        r#"
OnTick(function()
    local i = 0
    while true do
        i = i + 1
        exports["aaa-callee"]:noop(i)
    end
end)
"#,
    );
    let xhost = InMemoryHostApi::new();
    let mut xrt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    xrt.load_resource(&xbundle_callee, &xhost).unwrap();
    xrt.load_resource(&xbundle_caller, &xhost).unwrap();

    let started = std::time::Instant::now();
    let tick_err = xrt
        .tick(16, &xhost)
        .expect_err("tight cross-resource export loop must trip caller watchdog");
    let elapsed_ms = started.elapsed().as_millis();
    assert!(
        matches!(tick_err, ScriptError::WatchdogTimeout { ref resource, .. } if resource == "zzz-caller"),
        "unexpected error: {tick_err:?}"
    );
    assert!(
        elapsed_ms < 250,
        "caller export watchdog took too long ({elapsed_ms} ms)"
    );
    assert!(xrt.is_quarantined("zzz-caller"));
    assert!(!xrt.is_quarantined("aaa-callee"));

    let _ = fs::remove_dir_all(&bdir);
    let _ = fs::remove_dir_all(&edir_a);
    let _ = fs::remove_dir_all(&edir_b);
    let _ = fs::remove_dir_all(&xdir_callee);
    let _ = fs::remove_dir_all(&xdir_caller);
}

#[test]
fn sec04_sandbox_rejects_gc_close_string_dump_hex_rep_gsub_fn_table_and_pattern_redos() {
    let (dir, bundle) = make_resource(
        "sec04_sandbox",
        "sec04-sbx",
        r#"
-- 1. __gc and __close metamethods rejected; string.dump stripped; string metatable frozen!
local ok_gc = pcall(function()
    setmetatable({}, { __gc = function() while true do end end })
end)
local ok_close = pcall(function()
    setmetatable({}, { __close = function() end })
end)
GlobalState.gc_blocked = (not ok_gc)
GlobalState.close_blocked = (not ok_close)
GlobalState.dump_stripped = (string.dump == nil)
GlobalState.str_mt_frozen = (getmetatable("") == "protected")

-- 2. string.rep rejects hex/numeric string coercion (`"0x200000"`)!
local ok_hex_rep = pcall(function()
    return string.rep("a", "0x200000")
end)
GlobalState.hex_rep_blocked = (not ok_hex_rep)

-- 3. string.gsub caps function & table replacement cumulative output!
local big_chunk = string.rep("x", 4096)
local ok_gsub_fn = pcall(function()
    return string.gsub(string.rep("a", 500), "a", function() return big_chunk end)
end)
local ok_gsub_tbl = pcall(function()
    return string.gsub(string.rep("a", 500), "a", { a = big_chunk })
end)
GlobalState.gsub_fn_blocked = (not ok_gsub_fn)
GlobalState.gsub_tbl_blocked = (not ok_gsub_tbl)

-- 4. Pattern ReDoS guards: haystack > 4096, > 1 wildcard quantifier, consecutive quantifiers, > 4 captures!
local ok_big_hay = pcall(function()
    return string.find(string.rep("a", 5000), "a+")
end)
local ok_multi_wild = pcall(function()
    return string.match("hello world test", ".*world.*")
end)
local ok_adj_q = pcall(function()
    return string.match("aaaaabbbbb", "a+b+")
end)
local ok_many_q = pcall(function()
    return string.match("a:b:c:d", "%w+:%w+:%w+:%w+")
end)
local ok_many_cap = pcall(function()
    return string.match("abcde", "(a)(b)(c)(d)(e)")
end)
-- Plain find on > 4096 bytes remains allowed!
local ok_plain_big = (string.find(string.rep("a", 5000) .. "Z", "Z", 1, true) == 5001)

GlobalState.pattern_guards_ok = (
    not ok_big_hay
    and not ok_multi_wild
    and not ok_adj_q
    and not ok_many_q
    and not ok_many_cap
    and ok_plain_big
)
"#,
    );

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();

    for key in [
        "gc_blocked",
        "close_blocked",
        "dump_stripped",
        "str_mt_frozen",
        "hex_rep_blocked",
        "gsub_fn_blocked",
        "gsub_tbl_blocked",
        "pattern_guards_ok",
    ] {
        assert_eq!(
            host.get_state_bag(BagTarget::Global, key),
            Some(BagValue::Bool(true)),
            "expected {key} == true"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sec04_shared_tick_budget_caps_64_threads_and_handler_registration_caps() {
    // 1. 32 busy threads share ONE cumulative 2.0 ms tick deadline (no 32x multiplier!).
    let (dir, bundle) = make_resource(
        "sec04_shared_budget",
        "sec04-multi",
        r#"
for i = 1, 32 do
    CreateThread(function()
        local acc = 0
        for j = 1, 2000000 do
            acc = acc + j
        end
        GlobalState["t_" .. tostring(i)] = acc
    end)
end
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    rt.load_resource(&bundle, &host).unwrap();

    let started = std::time::Instant::now();
    let err = rt
        .tick(16, &host)
        .expect_err("32 busy threads must trip shared cumulative tick deadline");
    let elapsed_ms = started.elapsed().as_millis();
    assert!(
        matches!(err, ScriptError::WatchdogTimeout { ref resource, .. } if resource == "sec04-multi"),
        "unexpected error: {err:?}"
    );
    assert!(
        elapsed_ms < 250,
        "shared tick budget took too long ({elapsed_ms} ms)"
    );
    assert!(rt.is_quarantined("sec04-multi"));

    // 2. OnTick (8) and AddEventHandler (128) caps enforced!
    let (cdir, cbundle) = make_resource(
        "sec04_caps",
        "sec04-caps",
        r#"
for i = 1, 8 do
    OnTick(function() end)
end
local ok_9th_tick = pcall(function() OnTick(function() end) end)
GlobalState.tick_cap_ok = (not ok_9th_tick)

for i = 1, 128 do
    AddEventHandler("ev:" .. tostring(i), function() end)
end
local ok_129th_ev = pcall(function() AddEventHandler("ev:overflow", function() end) end)
GlobalState.ev_cap_ok = (not ok_129th_ev)
"#,
    );
    let chost = InMemoryHostApi::new();
    let mut crt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    crt.load_resource(&cbundle, &chost).unwrap();
    assert_eq!(
        chost.get_state_bag(BagTarget::Global, "tick_cap_ok"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        chost.get_state_bag(BagTarget::Global, "ev_cap_ok"),
        Some(BagValue::Bool(true))
    );

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&cdir);
}

#[test]
fn player_identifiers_read_as_in_fivem() {
    let (dir, bundle) = make_resource(
        "fivem_ids",
        "fivem-ids",
        r#"
AddEventHandler("check:ids", function()
    local ids = GetPlayerIdentifiers("1")
    GlobalState.all = table.concat(ids, ",")
    GlobalState.count = GetNumPlayerIdentifiers(1)
    GlobalState.first = GetPlayerIdentifier(1)
    GlobalState.zero_idx = GetPlayerIdentifier(1, 0)
    GlobalState.second = GetPlayerIdentifier(1, 1)
    GlobalState.third = GetPlayerIdentifier(1, "2")
    GlobalState.past_end = (GetPlayerIdentifier(1, 3) == nil)
    GlobalState.negative = (GetPlayerIdentifier(1, -1) == nil)
    GlobalState.frac_idx = (GetPlayerIdentifier(1, 1.5) == nil)
    GlobalState.zero_pid = (GetPlayerIdentifier(0, 0) == nil)
    GlobalState.discord = GetPlayerIdentifierByType(1, "Discord")
    GlobalState.discord_colon = GetPlayerIdentifierByType(1, "discord:")
    GlobalState.ip = GetPlayerIdentifierByType(1.0, "ip")
    GlobalState.license = GetPlayerIdentifierByType(1, "license")
    GlobalState.license2 = GetPlayerIdentifierByType(1, "license2")
    GlobalState.empty_type = (GetPlayerIdentifierByType(1, "") == nil)
    GlobalState.colon_only_type = (GetPlayerIdentifierByType(1, ":::") == nil)
    GlobalState.steam_nil = (GetPlayerIdentifierByType(1, "steam") == nil)
    GlobalState.unknown_count = GetNumPlayerIdentifiers(999)
    GlobalState.unknown_nil = (GetPlayerIdentifierByType(999, "ip") == nil)
    GlobalState.bad_nil = (GetPlayerIdentifier("x") == nil)
end)
"#,
    );
    let host = InMemoryHostApi::new();
    host.set_player_identifier(PlayerId(1), "cta:00ff".to_owned());
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();
    rt.sync_player_federated_identities(
        [(
            PlayerId(1),
            vec!["discord:42".to_owned(), "ip:127.0.0.1".to_owned()],
        )]
        .into_iter()
        .collect(),
    );
    rt.dispatch_event(
        &ScriptEvent {
            name: "check:ids".to_owned(),
            source: None,
            args: vec![],
        },
        &host,
    )
    .unwrap();
    let get = |k: &str| host.get_state_bag(BagTarget::Global, k);
    let text = |v: &str| Some(BagValue::Str(v.to_owned()));
    assert_eq!(get("all"), text("cta:00ff,discord:42,ip:127.0.0.1"));
    assert_eq!(get("count"), Some(BagValue::Int(3)));
    assert_eq!(get("first"), text("cta:00ff"));
    assert_eq!(get("zero_idx"), text("cta:00ff"));
    assert_eq!(get("second"), text("discord:42"));
    assert_eq!(get("third"), text("ip:127.0.0.1"));
    assert_eq!(get("discord"), text("discord:42"));
    assert_eq!(get("discord_colon"), text("discord:42"));
    assert_eq!(get("ip"), text("ip:127.0.0.1"));
    assert_eq!(get("license"), text("license:00ff"));
    assert_eq!(get("license2"), text("license2:00ff"));
    assert_eq!(get("unknown_count"), Some(BagValue::Int(0)));
    for k in [
        "past_end",
        "negative",
        "frac_idx",
        "zero_pid",
        "empty_type",
        "colon_only_type",
        "steam_nil",
        "unknown_nil",
        "bad_nil",
    ] {
        assert_eq!(get(k), Some(BagValue::Bool(true)), "{k}");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn player_identifier_natives_are_server_only_and_compat_endpoint_honors_ip_opt_in() {
    // 1. Client side must NOT expose any player identifier native.
    let cdir = std::env::temp_dir().join(format!(
        "cta_lua_test_client_id_gate_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(cdir.join("client")).unwrap();
    fs::write(
        cdir.join("resource.toml"),
        "[resource]\nname = \"client-id-gate\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client/main.lua\"]\n",
    )
    .unwrap();
    fs::write(
        cdir.join("client/main.lua"),
        r#"
AddEventHandler("check:client_gate", function()
    GlobalState.id_nil = (GetPlayerIdentifier == nil)
    GlobalState.ids_nil = (GetPlayerIdentifiers == nil)
    GlobalState.num_nil = (GetNumPlayerIdentifiers == nil)
    GlobalState.by_type_nil = (GetPlayerIdentifierByType == nil)
end)
"#,
    )
    .unwrap();
    let cbundle = ResourceBundle::load_from_dir(&cdir).unwrap();
    let chost = InMemoryHostApi::new();
    let mut crt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    crt.load_resource(&cbundle, &chost).unwrap();
    crt.dispatch_event(
        &ScriptEvent {
            name: "check:client_gate".to_owned(),
            source: None,
            args: vec![],
        },
        &chost,
    )
    .unwrap();
    for k in ["id_nil", "ids_nil", "num_nil", "by_type_nil"] {
        assert_eq!(
            chost.get_state_bag(BagTarget::Global, k),
            Some(BagValue::Bool(true)),
            "client Lua must not expose server-only player identifier native ({k})"
        );
    }
    let _ = fs::remove_dir_all(&cdir);

    // 2. Compat `GetPlayerEndpoint` returns nil when `ip:` is absent and strips `ip:` when opted in.
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let compat_dir = repo_root.join("resources/americasm-compat-fivem");
    let sdir = std::env::temp_dir().join(format!(
        "cta_lua_test_endpoint_probe_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(sdir.join("server")).unwrap();
    fs::write(
        sdir.join("resource.toml"),
        "[resource]\nname = \"endpoint-probe\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/shared_compat.lua\", \"server/server_compat.lua\", \"server/install.lua\", \"server/main.lua\"]\n",
    )
    .unwrap();
    fs::copy(
        compat_dir.join("shared/compat.lua"),
        sdir.join("server/shared_compat.lua"),
    )
    .unwrap();
    fs::copy(
        compat_dir.join("server/compat.lua"),
        sdir.join("server/server_compat.lua"),
    )
    .unwrap();
    fs::copy(
        compat_dir.join("server/install.lua"),
        sdir.join("server/install.lua"),
    )
    .unwrap();
    fs::write(
        sdir.join("server/main.lua"),
        r#"
AddEventHandler("check:ep", function()
    GlobalState.ep_off = (GetPlayerEndpoint(1) == nil)
    GlobalState.ep_v4 = GetPlayerEndpoint("2")
    GlobalState.ep_v6 = GetPlayerEndpoint(3)
end)
"#,
    )
    .unwrap();
    let probe_bundle = ResourceBundle::load_from_dir(&sdir).unwrap();
    let shost = InMemoryHostApi::new();
    shost.set_player_identifier(PlayerId(1), "cta:aaaa".to_owned());
    shost.set_player_identifier(PlayerId(2), "cta:bbbb".to_owned());
    shost.set_player_identifier(PlayerId(3), "cta:cccc".to_owned());
    let mut srt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    srt.load_resource(&probe_bundle, &shost).unwrap();
    srt.sync_player_federated_identities(
        [
            (PlayerId(1), vec!["discord:1".to_owned()]),
            (PlayerId(2), vec!["ip:127.0.0.1".to_owned()]),
            (PlayerId(3), vec!["ip:2001:db8::1".to_owned()]),
        ]
        .into_iter()
        .collect(),
    );
    srt.dispatch_event(
        &ScriptEvent {
            name: "check:ep".to_owned(),
            source: None,
            args: vec![],
        },
        &shost,
    )
    .unwrap();
    assert_eq!(
        shost.get_state_bag(BagTarget::Global, "ep_off"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        shost.get_state_bag(BagTarget::Global, "ep_v4"),
        Some(BagValue::Str("127.0.0.1".to_owned()))
    );
    assert_eq!(
        shost.get_state_bag(BagTarget::Global, "ep_v6"),
        Some(BagValue::Str("2001:db8::1".to_owned()))
    );
    let _ = fs::remove_dir_all(&sdir);
}

#[test]
fn sec05_sec07_sec25_player_identifier_restricted_commands_and_client_gating() {
    let (dir, bundle) = make_resource(
        "sec05_07_25",
        "sec-auth",
        r#"
local admin_runs = 0
RegisterCommand("secret_admin", function(src, args, raw)
    admin_runs = admin_runs + 1
    GlobalState.admin_runs = admin_runs
end, true)

RegisterCommand("public_cmd", function(src, args, raw)
    GlobalState.public_ran = true
end, false)

AddEventHandler("check:ids", function()
    GlobalState.id1 = GetPlayerIdentifier(1)
    GlobalState.id999_nil = (GetPlayerIdentifier(999) == nil)
end)

RegisterNetEvent("playerConnecting", function(name, setKick, deferrals)
    GlobalState.net_connecting_had_deferrals = (type(deferrals) == "table")
end)
"#,
    );

    let host = InMemoryHostApi::new();
    host.set_player_identifier(
        PlayerId(1),
        "cta:0123456789abcdef0123456789abcdef".to_owned(),
    );
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();

    // SEC-05: GetPlayerIdentifier returns bound cta_id and nil for unknown.
    rt.dispatch_event(
        &ScriptEvent {
            name: "check:ids".to_owned(),
            source: None,
            args: vec![],
        },
        &host,
    )
    .unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "id1"),
        Some(BagValue::Str(
            "cta:0123456789abcdef0123456789abcdef".to_owned()
        ))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "id999_nil"),
        Some(BagValue::Bool(true))
    );

    // SEC-07: Non-admin rejected with PermissionDenied; SERVER and is_admin=true succeed!
    let denied = rt
        .dispatch_command_checked(
            PlayerId(2),
            false,
            "secret_admin",
            &[],
            "/secret_admin",
            &host,
        )
        .expect_err("non-admin must be denied restricted command");
    assert!(matches!(denied, ScriptError::PermissionDenied(_)));
    assert_eq!(host.get_state_bag(BagTarget::Global, "admin_runs"), None);

    // Default fail-closed `dispatch_command` also denies non-SERVER players!
    let denied2 = rt
        .dispatch_command(PlayerId(2), "secret_admin", &[], "/secret_admin", &host)
        .expect_err("default dispatch_command must fail closed for non-SERVER");
    assert!(matches!(denied2, ScriptError::PermissionDenied(_)));

    assert!(
        rt.dispatch_command_checked(
            PlayerId(2),
            true,
            "secret_admin",
            &[],
            "/secret_admin",
            &host
        )
        .unwrap()
    );
    assert!(
        rt.dispatch_command(
            PlayerId::SERVER,
            "secret_admin",
            &[],
            "/secret_admin",
            &host
        )
        .unwrap()
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "admin_runs"),
        Some(BagValue::Int(2))
    );
    assert!(
        rt.dispatch_command(PlayerId(2), "public_cmd", &[], "/public_cmd", &host)
            .unwrap()
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "public_ran"),
        Some(BagValue::Bool(true))
    );

    // SEC-25: Network-originated `playerConnecting` (`source: Some(PlayerId(2))`) MUST NOT get deferrals!
    rt.dispatch_event(
        &ScriptEvent {
            name: "playerConnecting".to_owned(),
            source: Some(PlayerId(2)),
            args: vec![
                ScriptValue::Str("Spoofer".to_owned()),
                ScriptValue::Str("cta:deadbeef".to_owned()),
                ScriptValue::Int(42),
            ],
        },
        &host,
    )
    .unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "net_connecting_had_deferrals"),
        Some(BagValue::Bool(false))
    );

    // SEC-25 + SEC-05: Client VM MUST NOT expose SetPlayerRoutingBucket, SetEntityRoutingBucket, or GetPlayerIdentifier!
    let (cdir, _) = make_resource("sec25_client", "sec25-cli", "");
    fs::write(
        cdir.join("resource.toml"),
        "[resource]\nname = \"sec25-cli\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client.lua\"]\n",
    )
    .unwrap();
    fs::write(
        cdir.join("client.lua"),
        r#"
GlobalState.client_gated = (
    SetPlayerRoutingBucket == nil
    and SetEntityRoutingBucket == nil
    and GetPlayerIdentifier == nil
)
"#,
    )
    .unwrap();
    let cbundle = ResourceBundle::load_from_dir(&cdir).unwrap();
    let chost = InMemoryHostApi::new();
    let mut crt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    crt.load_resource(&cbundle, &chost).unwrap();
    assert_eq!(
        chost.get_state_bag(BagTarget::Global, "client_gated"),
        Some(BagValue::Bool(true))
    );

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&cdir);
}

#[test]
fn exports_carry_functions_reject_coroutines_and_enforce_recursion_depth() {
    let (dir_a, bundle_a) = make_resource(
        "v2_exp_a",
        "exp-a",
        r#"
exports("Accept", function(x) return x end)
exports("Recurse", function(n)
    if n <= 0 then return 0 end
    return exports["exp-a"]:Recurse(n - 1) + 1
end)
"#,
    );
    let (dir_b, bundle_b) = make_resource(
        "v2_exp_b",
        "exp-b",
        r#"
-- Functions cross resources as references (FiveM behaviour) and come back callable.
local ok_fn, back = pcall(function()
    return exports["exp-a"]:Accept(function() return 1 end)
end)
GlobalState.fn_rejected = ok_fn and type(back) == "function" and back() == 1

local ok_thr, err_thr = pcall(function()
    local co = coroutine.create(function() end)
    exports["exp-a"]:Accept(co)
end)
GlobalState.thr_rejected = (not ok_thr) and (string.find(tostring(err_thr), "coroutine thread", 1, true) ~= nil)

-- Depth <= 8 succeeds, depth > 8 fails with MAX_EXPORT_CALL_DEPTH!
local ok_shallow, val_shallow = pcall(function()
    return exports["exp-a"]:Recurse(3)
end)
GlobalState.shallow_ok = ok_shallow and (val_shallow == 3)

local ok_deep, err_deep = pcall(function()
    return exports["exp-a"]:Recurse(12)
end)
GlobalState.deep_rejected = (not ok_deep) and (string.find(tostring(err_deep), "export call depth", 1, true) ~= nil)
"#,
    );

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle_a, &host).unwrap();
    rt.load_resource(&bundle_b, &host).unwrap();

    assert_eq!(
        host.get_state_bag(BagTarget::Global, "fn_rejected"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "thr_rejected"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "shallow_ok"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "deep_rejected"),
        Some(BagValue::Bool(true))
    );

    let _ = fs::remove_dir_all(&dir_a);
    let _ = fs::remove_dir_all(&dir_b);
}

#[test]
fn v2_capabilities_fail_closed_while_v1_remains_permissive() {
    let dir = std::env::temp_dir().join(format!(
        "americasm_lua_v2_caps_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let v2_dir = dir.join("v2-strict");
    fs::create_dir_all(v2_dir.join("server")).unwrap();
    fs::write(
        v2_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "v2-strict"
version = "1.0.0"

[capabilities]
db = false
http = false
routing_buckets = false
ace_mutate = false

[scripts]
server = ["server/main.lua"]
"#,
    )
    .unwrap();
    fs::write(
        v2_dir.join("server/main.lua"),
        r#"
GlobalState.res_name = GetCurrentResourceName()
local ok_db, e_db = pcall(function() DbQuery("SELECT 1 FROM res_v2_strict__t", {}) end)
local ok_http, e_http = pcall(function() PerformHttpRequest("https://example.com", "POST", "{}") end)
local ok_bucket, e_bucket = pcall(function() SetPlayerRoutingBucket(1, 5) end)
local ok_ace, e_ace = pcall(function() AddAce("group.mod", "command.kick", true) end)
GlobalState.db_denied = (not ok_db) and (string.find(tostring(e_db), "permission denied", 1, true) ~= nil)
GlobalState.http_denied = (not ok_http) and (string.find(tostring(e_http), "permission denied", 1, true) ~= nil)
GlobalState.bucket_denied = (not ok_bucket) and (string.find(tostring(e_bucket), "permission denied", 1, true) ~= nil)
GlobalState.ace_denied = (not ok_ace) and (string.find(tostring(e_ace), "permission denied", 1, true) ~= nil)
"#,
    )
    .unwrap();

    let bundle = ResourceBundle::load_from_dir(&v2_dir).unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();

    assert_eq!(
        host.get_state_bag(BagTarget::Global, "res_name"),
        Some(BagValue::Str("v2-strict".to_owned()))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "db_denied"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "http_denied"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "bucket_denied"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "ace_denied"),
        Some(BagValue::Bool(true))
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rpc_callback_roundtrip_timeout_and_zero_leak() {
    use americasm_scripting::{EVENT_RPC_REQUEST, EVENT_RPC_RESPONSE};

    let (sdir, sbundle) = make_resource(
        "v2_rpc_srv",
        "rpc-srv",
        r#"
RegisterServerCallback("coffee:price", function(src, item)
    if item == "espresso" then
        return { ok = true, price = 12, buyer = src }
    end
    return { ok = false, err = "unknown" }
end)
RegisterServerCallback("coffee:boom", function()
    error("simulated failure")
end)
local ok_sys, _ = pcall(function()
    RegisterNetEvent("__am:rpc:req", function() end)
end)
GlobalState.sys_event_blocked = (not ok_sys)
"#,
    );

    let cdir = std::env::temp_dir().join(format!(
        "americasm_lua_v2_rpc_cli_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&cdir).unwrap();
    fs::write(
        cdir.join("resource.toml"),
        "[resource]\napi_version = 2\nname = \"rpc-cli\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client.lua\"]\n",
    )
    .unwrap();
    fs::write(
        cdir.join("client.lua"),
        r#"
CreateThread(function()
    local ok, res = AwaitServerCallback("coffee:price", 5000, "espresso")
    GlobalState.await_ok = ok
    GlobalState.await_price = res and res.price or -1
    GlobalState.await_buyer = res and res.buyer or -1

    local ok2, err2 = AwaitServerCallback("coffee:boom", 5000)
    GlobalState.boom_ok = ok2
    GlobalState.boom_has_err = (string.find(tostring(err2), "simulated failure", 1, true) ~= nil)

    local ok3, err3 = AwaitServerCallback("coffee:never_replied", 200)
    GlobalState.timeout_ok = ok3
    GlobalState.timeout_err = tostring(err3)
end)

TriggerServerCallback("coffee:price", function(ok, res)
    GlobalState.cb_ok = ok
    GlobalState.cb_price = res and res.price or -1
end, "espresso")

local ok_sys, _ = pcall(function()
    RegisterNetEvent("__am:rpc:res", function() end)
end)
GlobalState.cli_sys_blocked = (not ok_sys)
"#,
    )
    .unwrap();
    let cbundle = ResourceBundle::load_from_dir(&cdir).unwrap();

    let shost = InMemoryHostApi::new();
    let mut srt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    srt.load_resource(&sbundle, &shost).unwrap();
    assert_eq!(
        shost.get_state_bag(BagTarget::Global, "sys_event_blocked"),
        Some(BagValue::Bool(true))
    );

    let chost = InMemoryHostApi::new();
    let mut crt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    crt.load_resource(&cbundle, &chost).unwrap();
    assert_eq!(
        chost.get_state_bag(BagTarget::Global, "cli_sys_blocked"),
        Some(BagValue::Bool(true))
    );

    let bridge_once = |crt: &mut LuaScriptRuntime,
                       chost: &InMemoryHostApi,
                       srt: &mut LuaScriptRuntime,
                       shost: &InMemoryHostApi| {
        for ev in chost.drain_outbound_events() {
            if let OutboundEvent::Server { name, args, .. } = ev
                && name == EVENT_RPC_REQUEST
                && args.len() >= 3
                && let (
                    ScriptValue::Int(req_id),
                    ScriptValue::Str(cb_name),
                    ScriptValue::Array(cb_args),
                ) = (&args[0], &args[1], &args[2])
            {
                if cb_name == "coffee:never_replied" {
                    continue;
                }
                let (ok, payload) = srt
                    .dispatch_server_callback(
                        PlayerId(9),
                        *req_id as u32,
                        cb_name,
                        cb_args.clone(),
                        shost,
                    )
                    .unwrap();
                crt.dispatch_event(
                    &ScriptEvent {
                        name: EVENT_RPC_RESPONSE.to_owned(),
                        source: Some(PlayerId::SERVER),
                        args: vec![ScriptValue::Int(*req_id), ScriptValue::Bool(ok), payload],
                    },
                    chost,
                )
                .unwrap();
            }
        }
    };

    crt.tick(50, &chost).unwrap();
    bridge_once(&mut crt, &chost, &mut srt, &shost);
    bridge_once(&mut crt, &chost, &mut srt, &shost);
    bridge_once(&mut crt, &chost, &mut srt, &shost);
    assert_eq!(crt.pending_rpc_count(), 1);

    crt.tick(250, &chost).unwrap();
    assert_eq!(crt.pending_rpc_count(), 0);

    assert_eq!(
        chost.get_state_bag(BagTarget::Global, "await_ok"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        chost.get_state_bag(BagTarget::Global, "await_price"),
        Some(BagValue::Int(12))
    );
    assert_eq!(
        chost.get_state_bag(BagTarget::Global, "await_buyer"),
        Some(BagValue::Int(9))
    );
    assert_eq!(
        chost.get_state_bag(BagTarget::Global, "boom_ok"),
        Some(BagValue::Bool(false))
    );
    assert_eq!(
        chost.get_state_bag(BagTarget::Global, "boom_has_err"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        chost.get_state_bag(BagTarget::Global, "timeout_ok"),
        Some(BagValue::Bool(false))
    );
    assert_eq!(
        chost.get_state_bag(BagTarget::Global, "timeout_err"),
        Some(BagValue::Str("timeout".to_owned()))
    );
    assert_eq!(
        chost.get_state_bag(BagTarget::Global, "cb_ok"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        chost.get_state_bag(BagTarget::Global, "cb_price"),
        Some(BagValue::Int(12))
    );

    let _ = fs::remove_dir_all(&sdir);
    let _ = fs::remove_dir_all(&cdir);
}

#[test]
fn v2_ace_command_auth_state_bag_watchers_and_zero_leak_quarantine() {
    let root = std::env::temp_dir().join(format!(
        "americasm_lua_v2_life_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let perm_dir = root.join("v2-perms");
    fs::create_dir_all(perm_dir.join("server")).unwrap();
    fs::write(
        perm_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "v2-perms"
version = "1.0.0"

[capabilities]
ace_mutate = true

[scripts]
server = ["server/main.lua"]
"#,
    )
    .unwrap();
    fs::write(
        perm_dir.join("server/main.lua"),
        r#"
AddPrincipal("identifier.cta:mod111", "group.mod")
AddAce("group.mod", "command.kick", true)
AddAce("group.mod", "command.ban", false)

RegisterCommand("kick", function(src, args)
    GlobalState.kicked_by = src
end, true)

RegisterCommand("ban", function(src, args)
    GlobalState.banned_by = src
end, true)

RegisterServerCallback("perms:check", function(src, obj)
    return IsPlayerAceAllowed(src, obj)
end)

local watchHits = 0
local cookie = AddStateBagChangeHandler("weather", "global", function(bag, key, val, _, rep)
    watchHits = watchHits + 1
    GlobalState.last_weather_watch = tostring(bag) .. ":" .. tostring(key) .. "=" .. tostring(val)
    GlobalState.watch_hits = watchHits
end)
GlobalState.watcher_cookie = cookie

RegisterCommand("spin", function()
    while true do end
end, false)
"#,
    )
    .unwrap();

    let bundle = ResourceBundle::load_from_dir(&perm_dir).unwrap();
    let host = InMemoryHostApi::new();
    host.set_player_identifier(PlayerId(5), "cta:mod111".to_owned());

    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        LuaSandboxConfig {
            hard_budget_us: 50_000, // only `/spin` is meant to trip it; `/kick` must always run
            ..LuaSandboxConfig::default()
        },
    );
    rt.load_resource(&bundle, &host).unwrap();

    assert!(
        rt.dispatch_command_checked(PlayerId(5), false, "kick", &[], "/kick", &host)
            .unwrap()
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "kicked_by"),
        Some(BagValue::Int(5))
    );

    let deny_err = rt
        .dispatch_command_checked(PlayerId(5), false, "ban", &[], "/ban", &host)
        .expect_err("explicitly denied command.ban must fail");
    assert!(matches!(deny_err, ScriptError::PermissionDenied(_)));

    rt.sync_host_cache(
        std::collections::HashMap::new(),
        vec![(
            BagTarget::Global,
            "weather".to_owned(),
            BagValue::Str("RAIN".to_owned()),
        )],
    );
    rt.tick(50, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "last_weather_watch"),
        Some(BagValue::Str("global:weather=RAIN".to_owned()))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "watch_hits"),
        Some(BagValue::Int(1))
    );

    host.acquire_nui_focus("v2-perms");
    assert!(host.owned_handle_count("v2-perms") >= 6);
    assert_eq!(host.nui_focus_owner().as_deref(), Some("v2-perms"));

    for strike in 1..=3 {
        let spin_err = rt
            .dispatch_command_checked(PlayerId(5), false, "spin", &[], "/spin", &host)
            .expect_err("runaway loop must trip watchdog");
        assert!(matches!(spin_err, ScriptError::WatchdogTimeout { .. }));
        if strike < 3 {
            assert!(!rt.is_quarantined("v2-perms"));
        }
    }
    assert!(rt.is_quarantined("v2-perms"));
    assert_eq!(host.owned_handle_count("v2-perms"), 0);
    assert_eq!(host.nui_focus_owner(), None);
    assert!(!host.is_player_ace_allowed(PlayerId(5), "command.kick"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn is_nui_focused_tracks_pending_grants_handback_and_emergency_release() {
    let (dir, _) = make_resource(
        "focus_guard",
        "focus-guard",
        r#"
assert(not IsNuiFocused())
SetNuiFocus(true, true)
assert(IsNuiFocused())
RegisterNUICallback("probe", function(data, cb)
    if data.release then SetNuiFocus(false, false) end
    cb({ focused = IsNuiFocused() })
end)
"#,
    );
    fs::write(
        dir.join("resource.toml"),
        r#"[resource]
name = "focus-guard"
version = "1.0.0"
api_version = 2
[capabilities]
nui = true
[scripts]
client = ["server/main.lua"]
"#,
    )
    .unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();
    host.acquire_nui_focus("selector");
    host.acquire_nui_focus("focus-guard");
    let mut probe = |payload| {
        let (ok, reply) = rt
            .dispatch_nui_callback(Some("focus-guard"), "probe", payload, &host)
            .unwrap();
        assert!(ok, "{reply}");
        reply
    };
    assert_eq!(probe(r#"{"release":true}"#), r#"{"focused":true}"#);
    assert_eq!(host.nui_focus_owner().as_deref(), Some("selector"));
    host.release_nui_focus("selector");
    assert_eq!(probe("{}"), r#"{"focused":false}"#);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn v2_1_client_lua_nui_bridge_capability_gating_ownership_and_watchdog() {
    let root = std::env::temp_dir().join(format!(
        "americasm_lua_v2_1_nui_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));

    // 1. Resource WITHOUT capabilities.nui = true MUST fail closed on all 4 NUI natives.
    let denied_dir = root.join("nui-denied");
    fs::create_dir_all(denied_dir.join("client")).unwrap();
    fs::write(
        denied_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "nui-denied"
version = "2.0.0"

[capabilities]
nui = false

[scripts]
client = ["client/main.lua"]
"#,
    )
    .unwrap();
    fs::write(
        denied_dir.join("client/main.lua"),
        r#"
local ok1 = pcall(SendNUIMessage, { action = "blocked" })
local ok2 = pcall(SetNuiFocus, true, true)
local ok3 = pcall(SetNuiFocusKeepInput, true)
local ok4 = pcall(RegisterNUICallback, "ui:nope", function() end)
GlobalState.nui_denied_all = (not ok1) and (not ok2) and (not ok3) and (not ok4)
"#,
    )
    .unwrap();

    // 2. Resource WITH capabilities.nui = true succeeds and tracks Focus Lease + NUI Callbacks.
    let ok_dir = root.join("nui-ok");
    fs::create_dir_all(ok_dir.join("client")).unwrap();
    fs::write(
        ok_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "nui-ok"
version = "2.0.0"

[capabilities]
nui = true

[scripts]
client = ["client/main.lua"]
"#,
    )
    .unwrap();
    fs::write(
        ok_dir.join("client/main.lua"),
        r#"
SendNUIMessage({ action = "hud:init", cash = 500 })
SetNuiFocus(true, true)
SetNuiFocusKeepInput(true)
RegisterNUICallback("ui:echo", function(data, cb)
    GlobalState.last_nui_echo = tostring(data.msg or "")
    cb({ ok = true, echoed = data.msg, count = (data.n or 0) + 1 })
end)
RegisterNUICallback("ui:spin", function()
    while true do end
end)
"#,
    )
    .unwrap();

    let denied_bundle = ResourceBundle::load_from_dir(&denied_dir).unwrap();
    let ok_bundle = ResourceBundle::load_from_dir(&ok_dir).unwrap();

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Client,
        LuaSandboxConfig {
            hard_budget_us: 50_000, // only `ui:spin` is meant to trip it; `ui:echo` must always run
            warn_budget_us: 25_000,
            ..LuaSandboxConfig::default()
        },
    );
    rt.load_resource(&denied_bundle, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "nui_denied_all"),
        Some(BagValue::Bool(true))
    );

    rt.load_resource(&ok_bundle, &host).unwrap();
    let msgs = host.drain_nui_messages();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].resource, "nui-ok");
    assert!(msgs[0].payload_json.contains("\"hud:init\""));
    assert!(msgs[0].payload_json.contains("500"));

    let focus_ops = host.drain_nui_focus_updates();
    assert_eq!(focus_ops.len(), 1);
    assert!(focus_ops[0].has_focus && focus_ops[0].has_cursor);
    assert_eq!(host.nui_focus_owner().as_deref(), Some("nui-ok"));

    let ki_ops = host.drain_nui_keep_input_updates();
    assert_eq!(ki_ops.len(), 1);
    assert!(ki_ops[0].keep_input);
    assert_eq!(
        host.registered_nui_callbacks()
            .get("ui:echo")
            .map(String::as_str),
        Some("nui-ok")
    );

    // Dispatch legitimate NUI callback -> round-trips JSON reply cleanly.
    let (ok, reply_json) = rt
        .dispatch_nui_callback(Some("nui-ok"), "ui:echo", r#"{"msg":"hello","n":7}"#, &host)
        .unwrap();
    assert!(ok, "expected ok callback reply, got: {reply_json}");
    assert!(reply_json.contains("\"echoed\":\"hello\""));
    assert!(reply_json.contains("\"count\":8"));
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "last_nui_echo"),
        Some(BagValue::Str("hello".to_owned()))
    );

    // Runaway NUI callback MUST abort inside the client watchdog on every call, survive
    // strikes 1-2, then quarantine VM and auto-release focus on strike 3 within 60 s!
    for strike in 1..=3 {
        let (spin_ok, spin_reply) = rt
            .dispatch_nui_callback(Some("nui-ok"), "ui:spin", r#"{}"#, &host)
            .unwrap();
        assert!(!spin_ok);
        assert!(spin_reply.contains("watchdog_timeout"));
        if strike < 3 {
            assert!(!rt.is_quarantined("nui-ok"));
        }
    }
    assert!(rt.is_quarantined("nui-ok"));
    assert_eq!(host.owned_handle_count("nui-ok"), 0);
    assert_eq!(host.nui_focus_owner(), None);
    assert!(host.registered_nui_callbacks().is_empty());
    let release_ops = host.drain_nui_focus_updates();
    assert!(
        release_ops
            .iter()
            .any(|u| u.resource == "nui-ok" && !u.has_focus && !u.has_cursor),
        "quarantining focus owner must emit forced SetNuiFocus(false, false)"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn server_vehicle_spawn_and_delete_report_a_full_queue() {
    let root = std::env::temp_dir().join(format!(
        "americasm_lua_full_queue_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&root);
    let dir = root.join("full-queue");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("resource.toml"),
        r#"[resource]
name = "full-queue"
version = "2.0.0"
api_version = 2

[capabilities]
entity_spawn = true

[scripts]
server = ["server.lua"]
"#,
    )
    .unwrap();
    fs::write(
        dir.join("server.lua"),
        r#"
local accepted = 0
for i = 1, 600 do
    if DeleteServerVehicle(i) then accepted = accepted + 1 end
end
GlobalState.accepted = accepted
GlobalState.spawn_when_full = SpawnServerVehicle(0x412894d2, 1.0, 2.0, 3.0, 0.0)
"#,
    )
    .unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        // These tests check queue and database behaviour, not timing: a slow CI machine
        // must not trip the 2 ms default watchdog.
        LuaSandboxConfig {
            hard_budget_us: 200_000,
            ..LuaSandboxConfig::default()
        },
    );
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    host.register_resource_capabilities(
        "full-queue",
        bundle.manifest.resource.api_version,
        bundle.manifest.capabilities,
    );
    rt.load_resource(&bundle, &host).unwrap();
    // Every delete past the queue bound used to answer true while being dropped.
    let Some(BagValue::Int(accepted)) = host.get_state_bag(BagTarget::Global, "accepted") else {
        panic!("accepted not set");
    };
    assert!(accepted < 600, "{accepted}");
    assert_eq!(host.drain_world_ops().len() as i64, accepted);
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "spawn_when_full"),
        Some(BagValue::Int(0))
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn v2_2_server_combat_vehicle_door_natives_and_ephemeral_disposal() {
    use americasm_proto::NetEntityId;
    use americasm_scripting::ServerWorldOp;

    let root = std::env::temp_dir().join(format!(
        "americasm_lua_v2_2_srv_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&root);
    // 1. V2 resource WITHOUT `entity_spawn` capability MUST be denied `SpawnServerVehicle`.
    let denied_dir = root.join("no-spawn-cap");
    fs::create_dir_all(&denied_dir).unwrap();
    fs::write(
        denied_dir.join("resource.toml"),
        r#"[resource]
name = "no-spawn-cap"
version = "2.0.0"
api_version = 2

[scripts]
server = ["server.lua"]
"#,
    )
    .unwrap();
    fs::write(
        denied_dir.join("server.lua"),
        r#"
local ok, err = pcall(function()
    SpawnServerVehicle(0x412894d2, 0.0, 0.0, 10.0, 0.0)
end)
GlobalState.spawn_denied = (not ok)
"#,
    )
    .unwrap();

    // 2. V2 resource WITH `entity_spawn = true` exercises all 7 V2.2 server Lua natives.
    let ok_dir = root.join("v22-combat-veh");
    fs::create_dir_all(&ok_dir).unwrap();
    fs::write(
        ok_dir.join("resource.toml"),
        r#"[resource]
name = "v22-combat-veh"
version = "2.0.0"
api_version = 2

[capabilities]
entity_spawn = true

[scripts]
server = ["server.lua"]
"#,
    )
    .unwrap();
    fs::write(
        ok_dir.join("server.lua"),
        r#"
assert(RevivePlayer(2, 95.0) == true)
assert(SetPlayerHealth(2, 80.0) == true)
assert(GivePlayerWeapon(1, 0x1b06d571, 120) == true)
assert(RemovePlayerWeapon(1, 0x1b06d571) == true)

local ephId = SpawnServerVehicle(0x412894d2, 10.0, 20.0, 30.0, 1.5, {
    plate = "EPH01",
    color_primary = 0x5B8E1C,
    locked = true,
    persist = false,
})
local persId = SpawnServerVehicle(0x412894d2, 40.0, 50.0, 60.0, 0.5, {
    plate = "PERS02",
    color_secondary = 0x171A21,
    body_health = 850.0,
    engine_health = 900.0,
    owner_identity = "cta:deadbeef",
    persist = true,
})
local tempId = SpawnServerVehicle(0x412894d2, 1.0, 2.0, 3.0, 0.0)
assert(DeleteServerVehicle(tempId) == true)
assert(SetDoorState(0xdeadbeef, true, 0.25) == true)
assert(SetVehicleDirt(persId, 99.0) == true)
assert(SetVehicleDirt(0, 5.0) == false)

GlobalState.eph_id = ephId
GlobalState.pers_id = persId
GlobalState.temp_id = tempId
"#,
    )
    .unwrap();

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());

    let denied_bundle = ResourceBundle::load_from_dir(&denied_dir).unwrap();
    host.register_resource_capabilities(
        "no-spawn-cap",
        denied_bundle.manifest.resource.api_version,
        denied_bundle.manifest.capabilities,
    );
    rt.load_resource(&denied_bundle, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "spawn_denied"),
        Some(BagValue::Bool(true))
    );

    let ok_bundle = ResourceBundle::load_from_dir(&ok_dir).unwrap();
    host.register_resource_capabilities(
        "v22-combat-veh",
        ok_bundle.manifest.resource.api_version,
        ok_bundle.manifest.capabilities,
    );
    rt.load_resource(&ok_bundle, &host).unwrap();

    let eph_id = match host.get_state_bag(BagTarget::Global, "eph_id") {
        Some(BagValue::Int(i)) => NetEntityId(i as u32),
        other => panic!("expected eph_id int, got {other:?}"),
    };
    let pers_id = match host.get_state_bag(BagTarget::Global, "pers_id") {
        Some(BagValue::Int(i)) => NetEntityId(i as u32),
        other => panic!("expected pers_id int, got {other:?}"),
    };
    let temp_id = match host.get_state_bag(BagTarget::Global, "temp_id") {
        Some(BagValue::Int(i)) => NetEntityId(i as u32),
        other => panic!("expected temp_id int, got {other:?}"),
    };
    assert_ne!(eph_id, pers_id);
    assert_ne!(pers_id, temp_id);

    let ops = host.drain_world_ops();
    assert!(ops.iter().any(|op| matches!(
        op,
        ServerWorldOp::RevivePlayer { target_id, health } if *target_id == PlayerId(2) && (*health - 95.0).abs() < 1e-3
    )));
    assert!(ops.iter().any(|op| matches!(
        op,
        ServerWorldOp::SetPlayerHealth { target_id, health } if *target_id == PlayerId(2) && (*health - 80.0).abs() < 1e-3
    )));
    assert!(ops.iter().any(|op| matches!(
        op,
        ServerWorldOp::GivePlayerWeapon { target_id, weapon_hash: 0x1b06_d571, ammo: 120 } if *target_id == PlayerId(1)
    )));
    assert!(ops.iter().any(|op| matches!(
        op,
        ServerWorldOp::RemovePlayerWeapon { target_id, weapon_hash: 0x1b06_d571 } if *target_id == PlayerId(1)
    )));
    assert!(ops.iter().any(|op| matches!(
        op,
        ServerWorldOp::DeleteServerVehicle { net_id } if *net_id == temp_id
    )));
    assert!(ops.iter().any(|op| matches!(
        op,
        ServerWorldOp::SetDoorState { door_hash: 0xdead_beef, locked: true, open_ratio } if (*open_ratio - 0.25).abs() < 1e-3
    )));

    assert!(ops.iter().any(|op| matches!(
        op,
        ServerWorldOp::SetVehicleDirt { net_id, level } if *net_id == pers_id && *level == 15.0
    )));

    // Only `eph_id` remains owned by `v22-combat-veh` (`temp_id` deleted, `pers_id` has persist=true).
    assert_eq!(host.owned_handle_count("v22-combat-veh"), 1);

    // Unloading resource MUST emit `DeleteServerVehicle(eph_id)` and NOT delete `pers_id`!
    rt.unload_resource_with_host("v22-combat-veh", &host)
        .unwrap();
    let dispose_ops = host.drain_world_ops();
    assert_eq!(
        dispose_ops,
        vec![ServerWorldOp::DeleteServerVehicle { net_id: eph_id }]
    );
    assert_eq!(host.owned_handle_count("v22-combat-veh"), 0);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn v2_3_client_world_natives_ownership_caps_and_control_focus_gating() {
    use americasm_proto::ShopKind;
    use americasm_scripting::{ClientWorldOp, LocalPlayerSnapshot, MAX_MARKERS_PER_RESOURCE};
    use std::collections::BTreeSet;

    let root = std::env::temp_dir().join(format!(
        "americasm_lua_v23_client_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let res_dir = root.join("v23-client");
    fs::create_dir_all(res_dir.join("client")).unwrap();
    fs::write(
        res_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "v23-client"
version = "1.0.0"

[scripts]
client = ["client/main.lua"]
"#,
    )
    .unwrap();
    fs::write(
        res_dir.join("client/main.lua"),
        r#"
local b = AddBlipForCoord(100.0, 200.0, 30.0, "Garage", 0x11223344, 2)
GlobalState.blip_id = b

local m1 = RegisterWorldMarker({ x = 10.0, y = 20.0, z = 5.0, kind = 0, radius = 2.0, drawDist = 35.0 })
local m2 = RegisterWorldMarker({ x = 15.0, y = 25.0, z = 5.0, kind = 1, drawDist = 25.0 })
GlobalState.m1 = m1
GlobalState.m2 = m2
GlobalState.m2_removed = RemoveWorldMarker(m2)

-- Fill up to MAX_MARKERS_PER_RESOURCE (128) and verify 129th returns 0.
local last_ok = 0
for i = 2, 128 do
    last_ok = RegisterWorldMarker({ x = i * 1.0, y = 0.0, z = 1.0 })
end
GlobalState.marker_128 = last_ok
GlobalState.marker_over_cap = RegisterWorldMarker({ x = 999.0, y = 0.0, z = 1.0 })

local t1 = RegisterWorldText(10.0, 20.0, 6.2, "[E] Open Garage", 12.0)
local t2 = RegisterWorldText(12.0, 20.0, 6.2, "Temp", 10.0)
GlobalState.t1 = t1
GlobalState.t2_removed = RemoveWorldText(t2)

GlobalState.emote_ok = PlayEmote("amb@world_human_cheering", "base", 1)
GlobalState.stop_ok = StopEmote()
GlobalState.shop_ok = SubmitShopAppearance("midtown_clothing_1", "clothing", {
    top_drawable = 7,
    top_texture = 2,
    shoes_drawable = 3,
})

local e_hits = 0
OnTick(function()
    if IsControlJustPressed("E") then
        e_hits = e_hits + 1
        GlobalState.e_hits = e_hits
    end
end)
"#,
    )
    .unwrap();

    let bundle = ResourceBundle::load_from_dir(&res_dir).unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    rt.sync_local_player_snapshot(LocalPlayerSnapshot {
        player_id: PlayerId(1),
        pos: [10.0, 20.0, 5.0],
        ..LocalPlayerSnapshot::default()
    });
    rt.load_resource(&bundle, &host).unwrap();

    assert_eq!(host.blips().len(), 1);
    assert_eq!(host.blips()[0].sprite, 0x1122_3344);
    assert_eq!(host.blips()[0].color, 2);
    assert_eq!(host.world_markers().len(), MAX_MARKERS_PER_RESOURCE);
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "marker_over_cap"),
        Some(BagValue::Int(0))
    );
    assert_eq!(host.world_texts().len(), 1);
    assert_eq!(host.world_texts()[0].text, "[E] Open Garage");

    let ops = host.drain_client_world_ops();
    assert_eq!(ops.len(), 3);
    assert!(matches!(ops[0], ClientWorldOp::PlayEmote { flags: 1, .. }));
    assert!(matches!(ops[1], ClientWorldOp::StopEmote));
    assert!(matches!(
        &ops[2],
        ClientWorldOp::SubmitShopAppearance(req)
            if req.shop_id == "midtown_clothing_1"
                && req.kind == ShopKind::Clothing
                && req.top_drawable == Some(7)
                && req.top_texture == Some(2)
                && req.shoes_drawable == Some(3)
    ));

    // Focus gating for `IsControlJustPressed`:
    // 1. Pressed + NOT suppressed -> increments e_hits to 1.
    let mut pressed = BTreeSet::new();
    pressed.insert("E".to_owned());
    rt.sync_control_input_state(pressed.clone(), false);
    rt.tick(50, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "e_hits"),
        Some(BagValue::Int(1))
    );
    // 2. Pressed + SUPPRESSED (chat / F8 / focused NUI open) -> must NOT fire!
    rt.sync_control_input_state(pressed, true);
    rt.tick(50, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "e_hits"),
        Some(BagValue::Int(1))
    );

    // Deterministic ownership cleanup on unload disposes ALL blips, markers, and world texts!
    rt.unload_resource_with_host("v23-client", &host).unwrap();
    assert!(host.blips().is_empty());
    assert!(host.world_markers().is_empty());
    assert!(host.world_texts().is_empty());
    assert_eq!(host.owned_handle_count("v23-client"), 0);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn v2_3_server_world_prop_natives_capability_and_ephemeral_disposal() {
    use americasm_proto::NetEntityId;
    use americasm_scripting::ServerWorldOp;

    let root = std::env::temp_dir().join(format!(
        "americasm_lua_v23_props_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));

    // 1. api_version = 2 resource WITHOUT `entity_spawn` capability is REJECTED.
    let denied_dir = root.join("v23-prop-denied");
    fs::create_dir_all(denied_dir.join("server")).unwrap();
    fs::write(
        denied_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "v23-prop-denied"
version = "1.0.0"

[scripts]
server = ["server/main.lua"]
"#,
    )
    .unwrap();
    fs::write(
        denied_dir.join("server/main.lua"),
        r#"SpawnWorldProp("prop_roadcone02a", 1.0, 2.0, 3.0, 0.0)"#,
    )
    .unwrap();
    let denied_bundle = ResourceBundle::load_from_dir(&denied_dir).unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    host.register_resource_capabilities("v23-prop-denied", 2, denied_bundle.manifest.capabilities);
    assert!(
        rt.load_resource(&denied_bundle, &host).is_err(),
        "SpawnWorldProp must require entity_spawn capability for api_version >= 2"
    );

    // 2. Authorized resource spawns ephemeral & persistent props; unload auto-disposes ONLY ephemeral!
    let ok_dir = root.join("v23-prop-ok");
    fs::create_dir_all(ok_dir.join("server")).unwrap();
    fs::write(
        ok_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "v23-prop-ok"
version = "1.0.0"

[capabilities]
entity_spawn = true

[scripts]
server = ["server/main.lua"]
"#,
    )
    .unwrap();
    fs::write(
        ok_dir.join("server/main.lua"),
        r#"
GlobalState.eph_prop = SpawnWorldProp("prop_roadcone02a", 10.0, 20.0, 5.0, 0.5, { frozen = true, meta_json = "cone" })
GlobalState.pers_prop = SpawnWorldProp(0x55667788, 30.0, 40.0, 5.0, 1.0, { persist = true, routing_bucket = 2 })
GlobalState.temp_prop = SpawnWorldProp(0x11223344, 50.0, 60.0, 5.0, 0.0)
GlobalState.del_ok = DeleteWorldProp(GlobalState.temp_prop)
"#,
    )
    .unwrap();
    let ok_bundle = ResourceBundle::load_from_dir(&ok_dir).unwrap();
    host.register_resource_capabilities("v23-prop-ok", 2, ok_bundle.manifest.capabilities);
    rt.load_resource(&ok_bundle, &host).unwrap();

    let eph_id = match host.get_state_bag(BagTarget::Global, "eph_prop") {
        Some(BagValue::Int(i)) => NetEntityId(i as u32),
        other => panic!("expected eph_prop int, got {other:?}"),
    };
    let pers_id = match host.get_state_bag(BagTarget::Global, "pers_prop") {
        Some(BagValue::Int(i)) => NetEntityId(i as u32),
        other => panic!("expected pers_prop int, got {other:?}"),
    };
    let ops = host.drain_world_ops();
    assert!(ops.iter().any(|op| matches!(
        op,
        ServerWorldOp::SpawnWorldProp { net_id, opts, .. } if *net_id == pers_id && opts.persist && opts.routing_bucket == 2
    )));
    assert_eq!(host.owned_handle_count("v23-prop-ok"), 1);

    rt.unload_resource_with_host("v23-prop-ok", &host).unwrap();
    let dispose_ops = host.drain_world_ops();
    assert_eq!(
        dispose_ops,
        vec![ServerWorldOp::DeleteWorldProp { net_id: eph_id }]
    );
    assert_eq!(host.owned_handle_count("v23-prop-ok"), 0);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn v2_3_americasm_lib_target_zones_markers_wired_to_natives() {
    use americasm_scripting::LocalPlayerSnapshot;
    use std::collections::BTreeSet;
    use std::path::Path;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let lib_bundle =
        ResourceBundle::load_from_dir(&repo_root.join("resources").join("americasm-lib"))
            .expect("load real americasm-lib");

    let root = std::env::temp_dir().join(format!(
        "americasm_lua_v23_lib_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let app_dir = root.join("v23-lib-user");
    fs::create_dir_all(app_dir.join("client")).unwrap();
    fs::write(
        app_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "v23-lib-user"
version = "1.0.0"
dependencies = ["americasm-lib"]

[imports]
shared = ["@americasm-lib/init.lua"]

[scripts]
client = ["client/main.lua"]
"#,
    )
    .unwrap();
    fs::write(
        app_dir.join("client/main.lua"),
        r#"
local m = lib.markers.add({ x = 10.0, y = 20.0, z = 5.0, kind = "chevron", radius = 1.2, text = "[E] Garage" })
GlobalState.m_native = m.nativeHandle
GlobalState.m_text = m.textHandle

local zoneHits = 0
local z = lib.zones.sphere({
    coords = { x = 10.0, y = 20.0, z = 5.0 },
    radius = 3.0,
    onInteract = function()
        zoneHits = zoneHits + 1
        GlobalState.zone_hits = zoneHits
    end,
})

local targetHits = 0
local tid = lib.target.addSphereZone({
    coords = { x = 10.0, y = 20.0, z = 5.0 },
    radius = 2.5,
    distance = 3.5,
    label = "Garage Terminal",
    options = {
        {
            name = "open_garage",
            label = "Open Garage",
            onSelect = function()
                targetHits = targetHits + 1
                GlobalState.target_hits = targetHits
            end,
        },
    },
})
GlobalState.target_id = tid

-- A zone whose point is at a wall draws its ring where players stand.
lib.target.addSphereZone({
    coords = { x = 40.0, y = 40.0, z = 5.0 },
    radius = 4.0,
    label = "Shop",
    drawMarker = true,
    markerCoords = { x = 41.5, y = 38.0 },
    markerRadius = 0.9,
    options = {},
})
"#,
    )
    .unwrap();

    let mut bundles = std::collections::BTreeMap::new();
    bundles.insert("americasm-lib".to_owned(), lib_bundle);
    let mut app_bundle = ResourceBundle::load_from_dir(&app_dir).unwrap();
    app_bundle.resolve_imports_from(&bundles).unwrap();

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    let lp = LocalPlayerSnapshot {
        player_id: PlayerId(1),
        pos: [10.0, 20.0, 5.0],
        ..LocalPlayerSnapshot::default()
    };
    host.set_local_player_snapshot(lp.clone());
    rt.sync_local_player_snapshot(lp);
    rt.load_resource(&app_bundle, &host).unwrap();

    assert_eq!(host.world_markers().len(), 2);
    assert_eq!(host.world_markers()[0].kind, 1); // "chevron" -> 1
    let shop_ring = &host.world_markers()[1];
    assert_eq!(shop_ring.kind, 0);
    assert_eq!(shop_ring.pos, [41.5, 38.0, 4.0], "zone z kept, 1 m lower");
    assert_eq!(shop_ring.scale, [0.9, 0.9, 1.0]);
    assert_eq!(host.world_texts().len(), 1);
    assert_eq!(host.world_texts()[0].text, "[E] Garage");

    // Press E inside zone & target -> fires BOTH `zone.onInteract` and `lib.target` quick-select!
    let mut e_set = BTreeSet::new();
    e_set.insert("E".to_owned());
    rt.sync_control_input_state(e_set, false);
    rt.tick(50, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "zone_hits"),
        Some(BagValue::Int(1))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "target_hits"),
        Some(BagValue::Int(1))
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn v2_4_spawn_server_ped_capability_and_auto_disposal() {
    use americasm_proto::NetEntityId;
    use americasm_scripting::ServerWorldOp;
    let root = std::env::temp_dir().join(format!(
        "americasm_lua_v24_ped_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));

    // 1. api_version = 2 resource WITHOUT `entity_spawn` capability MUST be denied!
    let denied_dir = root.join("v24-ped-denied");
    fs::create_dir_all(denied_dir.join("server")).unwrap();
    fs::write(
        denied_dir.join("resource.toml"),
        "[resource]\napi_version = 2\nname = \"v24-ped-denied\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\"]\n",
    )
    .unwrap();
    fs::write(
        denied_dir.join("server/main.lua"),
        r#"SpawnServerPed("s_m_y_cop_01", 10.0, 20.0, 5.0, 0.0)"#,
    )
    .unwrap();
    let denied_bundle = ResourceBundle::load_from_dir(&denied_dir).unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    host.register_resource_capabilities("v24-ped-denied", 2, denied_bundle.manifest.capabilities);
    assert!(
        rt.load_resource(&denied_bundle, &host).is_err(),
        "SpawnServerPed must require entity_spawn capability for api_version >= 2"
    );

    // 2. api_version = 2 resource WITH `entity_spawn = true` spawns, deletes, and auto-disposes on stop!
    let ok_dir = root.join("v24-ped-ok");
    fs::create_dir_all(ok_dir.join("server")).unwrap();
    fs::write(
        ok_dir.join("resource.toml"),
        "[resource]\napi_version = 2\nname = \"v24-ped-ok\"\nversion = \"1.0.0\"\n[capabilities]\nentity_spawn = true\n[scripts]\nserver = [\"server/main.lua\"]\n",
    )
    .unwrap();
    fs::write(
        ok_dir.join("server/main.lua"),
        r#"
GlobalState.guard_ped = SpawnServerPed("s_m_y_cop_01", 12.0, 34.0, 5.0, 1.5, {
    routing_bucket = 3,
    frozen = true,
    invincible = true,
    scenario = "WORLD_HUMAN_GUARD_STAND",
    meta_json = "pd_desk"
})
GlobalState.temp_ped = SpawnServerPed(0x12345678, 20.0, 30.0, 5.0, 0.0)
GlobalState.del_ped_ok = DeleteServerPed(GlobalState.temp_ped)
"#,
    )
    .unwrap();
    let ok_bundle = ResourceBundle::load_from_dir(&ok_dir).unwrap();
    host.register_resource_capabilities("v24-ped-ok", 2, ok_bundle.manifest.capabilities);
    rt.load_resource(&ok_bundle, &host).unwrap();

    let guard_id = match host.get_state_bag(BagTarget::Global, "guard_ped") {
        Some(BagValue::Int(i)) => NetEntityId(i as u32),
        other => panic!("expected guard_ped int, got {other:?}"),
    };
    let ops = host.drain_world_ops();
    assert!(ops.iter().any(|op| matches!(
        op,
        ServerWorldOp::SpawnServerPed { net_id, opts, .. }
            if *net_id == guard_id
                && opts.routing_bucket == 3
                && opts.frozen
                && opts.invincible
                && opts.scenario == "WORLD_HUMAN_GUARD_STAND"
    )));
    assert_eq!(host.owned_handle_count("v24-ped-ok"), 1);

    rt.unload_resource_with_host("v24-ped-ok", &host).unwrap();
    let dispose_ops = host.drain_world_ops();
    assert_eq!(
        dispose_ops,
        vec![ServerWorldOp::DeleteServerPed { net_id: guard_id }]
    );
    assert_eq!(host.owned_handle_count("v24-ped-ok"), 0);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn v2_qa_drop_player_ban_player_and_consecutive_watchdog_strikes() {
    use americasm_scripting::ServerWorldOp;

    let root = std::env::temp_dir().join(format!(
        "americasm_lua_qa_fixes_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let admin_dir = root.join("qa-admin-ops");
    fs::create_dir_all(admin_dir.join("server")).unwrap();
    fs::write(
        admin_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "qa-admin-ops"
version = "1.0.0"

[scripts]
server = ["server/main.lua"]
"#,
    )
    .unwrap();
    fs::write(
        admin_dir.join("server/main.lua"),
        r#"
assert(DropPlayer(7, "Rule violation") == true)
assert(BanPlayer(9, "Cheating") == true)
assert(DropPlayer(0, "invalid") == false)
"#,
    )
    .unwrap();

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    let bundle = ResourceBundle::load_from_dir(&admin_dir).unwrap();
    rt.load_resource(&bundle, &host).unwrap();
    let ops = host.drain_world_ops();
    assert!(ops.iter().any(|op| matches!(
        op,
        ServerWorldOp::DropPlayer { target_id, reason }
            if *target_id == PlayerId(7) && reason == "Rule violation"
    )));
    assert!(ops.iter().any(|op| matches!(
        op,
        ServerWorldOp::BanPlayer { target_id, reason }
            if *target_id == PlayerId(9) && reason == "Cheating"
    )));

    // Watchdog consecutive-strike quarantine test:
    // Use a very small soft budget (1 us) so a tiny finite loop finishes cleanly (no Lua hook abort)
    // while exceeding `hard_budget_us`. Ticks 1 & 2 MUST NOT quarantine; tick 3 MUST quarantine!
    let spike_dir = root.join("qa-spike");
    fs::create_dir_all(spike_dir.join("server")).unwrap();
    fs::write(
        spike_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "qa-spike"
version = "1.0.0"

[scripts]
server = ["server/main.lua"]
"#,
    )
    .unwrap();
    fs::write(
        spike_dir.join("server/main.lua"),
        r#"
local total = 0
OnTick(function()
    -- Short finite loop (~10-40 us): completes cleanly without hitting the 10k-instruction hook!
    for i = 1, 200 do
        total = total + i
    end
end)
"#,
    )
    .unwrap();
    let spike_cfg = LuaSandboxConfig {
        hard_budget_us: 1,
        ..LuaSandboxConfig::default()
    };
    let mut spike_rt = LuaScriptRuntime::new(ScriptSide::Server, spike_cfg);
    let spike_bundle = ResourceBundle::load_from_dir(&spike_dir).unwrap();
    spike_rt.load_resource(&spike_bundle, &host).unwrap();

    // Strike 1: warning only, NOT quarantined.
    assert!(spike_rt.tick(33, &host).is_ok());
    assert!(
        !spike_rt.is_quarantined("qa-spike"),
        "single transient spike must not quarantine"
    );
    // Strike 2: warning only, NOT quarantined.
    assert!(spike_rt.tick(33, &host).is_ok());
    assert!(
        !spike_rt.is_quarantined("qa-spike"),
        "2nd strike must not quarantine yet"
    );
    // Strike 3: consecutive strikes reached -> quarantined!
    let err3 = spike_rt.tick(33, &host);
    assert!(matches!(err3, Err(ScriptError::WatchdogTimeout { .. })));
    assert!(
        spike_rt.is_quarantined("qa-spike"),
        "3rd consecutive strike must quarantine"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn v2_qa_permissions_setgroup_escalation_block_and_jobs_select_auth_block() {
    let repo_resources = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("resources");

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    let mut loaded_bundles: std::collections::BTreeMap<String, ResourceBundle> =
        std::collections::BTreeMap::new();

    for res_name in [
        "americasm-lib",
        "americasm-permissions",
        "americasm-jobs-starter",
    ] {
        let mut bundle = ResourceBundle::load_from_dir(&repo_resources.join(res_name)).unwrap();
        bundle.resolve_imports_from(&loaded_bundles).unwrap();
        host.register_resource_capabilities(
            res_name,
            bundle.manifest.resource.api_version,
            bundle.manifest.capabilities,
        );
        rt.load_resource(&bundle, &host).unwrap();
        loaded_bundles.insert(res_name.to_owned(), bundle);
        rt.dispatch_event(
            &ScriptEvent {
                name: "onResourceStart".to_owned(),
                source: None,
                args: vec![ScriptValue::Str(res_name.to_owned())],
            },
            &host,
        )
        .unwrap();
    }

    // 1. Console (src = 0) assigns player #1 = owner, player #2 = admin, player #3 = user.
    rt.dispatch_command_checked(
        PlayerId::NONE,
        true,
        "setgroup",
        &["1".into(), "owner".into()],
        "/setgroup 1 owner",
        &host,
    )
    .unwrap();
    rt.dispatch_command_checked(
        PlayerId::NONE,
        true,
        "setgroup",
        &["2".into(), "admin".into()],
        "/setgroup 2 admin",
        &host,
    )
    .unwrap();
    rt.dispatch_command_checked(
        PlayerId::NONE,
        true,
        "setgroup",
        &["3".into(), "user".into()],
        "/setgroup 3 user",
        &host,
    )
    .unwrap();

    // Admin (#2) MUST NOT be able to promote self to owner or demote owner (#1).
    rt.dispatch_command_checked(
        PlayerId(2),
        true,
        "setgroup",
        &["2".into(), "owner".into()],
        "/setgroup 2 owner",
        &host,
    )
    .unwrap();
    rt.dispatch_command_checked(
        PlayerId(2),
        true,
        "setgroup",
        &["1".into(), "user".into()],
        "/setgroup 1 user",
        &host,
    )
    .unwrap();
    assert_eq!(
        rt.call_export(
            "americasm-permissions",
            "GetGroup",
            vec![ScriptValue::Int(2)],
            &host
        )
        .unwrap(),
        ScriptValue::Str("admin".to_owned()),
        "admin must never self-escalate to owner"
    );
    assert_eq!(
        rt.call_export(
            "americasm-permissions",
            "GetGroup",
            vec![ScriptValue::Int(1)],
            &host
        )
        .unwrap(),
        ScriptValue::Str("owner".to_owned()),
        "admin must never demote owner"
    );
    // Admin (#2) CAN promote user (#3) to mod (rank 80 > 10 and 80 > 50).
    rt.dispatch_command_checked(
        PlayerId(2),
        true,
        "setgroup",
        &["3".into(), "mod".into()],
        "/setgroup 3 mod",
        &host,
    )
    .unwrap();
    assert_eq!(
        rt.call_export(
            "americasm-permissions",
            "GetGroup",
            vec![ScriptValue::Int(3)],
            &host
        )
        .unwrap(),
        ScriptValue::Str("mod".to_owned())
    );

    // 2. Jobs select RPC auth: unprivileged user (#4) can self-select "delivery", NOT "police".
    let (rpc_ok_police, police_res) = rt
        .dispatch_server_callback(
            PlayerId(4),
            101,
            "americasm:jobs:select",
            vec![ScriptValue::Str("police".to_owned())],
            &host,
        )
        .unwrap();
    assert!(rpc_ok_police);
    assert!(
        format!("{police_res:?}").contains("\"ok\": Bool(false)"),
        "unprivileged police selection must return ok=false: {police_res:?}"
    );
    let job_after_police = rt
        .call_export(
            "americasm-jobs-starter",
            "GetPlayerJob",
            vec![ScriptValue::Int(4)],
            &host,
        )
        .unwrap();
    assert!(
        !format!("{job_after_police:?}").contains("\"police\""),
        "unprivileged player must not self-assign police via americasm:jobs:select: {job_after_police:?}"
    );

    let (rpc_ok_delivery, delivery_res) = rt
        .dispatch_server_callback(
            PlayerId(4),
            102,
            "americasm:jobs:select",
            vec![ScriptValue::Str("delivery".to_owned())],
            &host,
        )
        .unwrap();
    assert!(rpc_ok_delivery);
    assert!(
        format!("{delivery_res:?}").contains("\"ok\": Bool(true)"),
        "public delivery selection must return ok=true: {delivery_res:?}"
    );
    let job_after_delivery = rt
        .call_export(
            "americasm-jobs-starter",
            "GetPlayerJob",
            vec![ScriptValue::Int(4)],
            &host,
        )
        .unwrap();
    assert!(
        format!("{job_after_delivery:?}").contains("\"delivery\""),
        "public self-selection of delivery must succeed: {job_after_delivery:?}"
    );
}

#[test]
fn get_invoking_resource_tracks_nested_cross_resource_exports_and_restores_on_error() {
    let (dir_c, bundle_c) = make_resource(
        "inv_c",
        "inv-c",
        r#"
GlobalState.inv_top = tostring(GetInvokingResource())
exports("who", function() return tostring(GetInvokingResource()) end)
exports("boom", function() error("boom") end)
"#,
    );
    let (dir_b, bundle_b) = make_resource(
        "inv_b",
        "inv-b",
        r#"
exports("relay", function()
    local inner = exports["inv-c"]:who()
    return inner .. "|" .. tostring(GetInvokingResource())
end)
exports("tryBoom", function()
    pcall(function() return exports["inv-c"]:boom() end)
    return tostring(GetInvokingResource())
end)
"#,
    );
    let (dir_a, bundle_a) = make_resource(
        "inv_a",
        "inv-a",
        r#"
exports("start", function() return exports["inv-b"]:relay() end)
exports("startBoom", function() return exports["inv-b"]:tryBoom() end)
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    for b in [&bundle_c, &bundle_b, &bundle_a] {
        rt.load_resource(b, &host).unwrap();
    }
    let s = |v: &str| ScriptValue::Str(v.to_owned());
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "inv_top"),
        Some(BagValue::Str("nil".to_owned()))
    );
    // Host-initiated export: no invoking resource.
    assert_eq!(
        rt.call_export("inv-c", "who", vec![], &host).unwrap(),
        s("nil")
    );
    // a -> b -> c: c sees b, b still sees a after the nested call returns.
    assert_eq!(
        rt.call_export("inv-a", "start", vec![], &host).unwrap(),
        s("inv-b|inv-a")
    );
    // A failing nested export must not leave a stale caller behind.
    assert_eq!(
        rt.call_export("inv-a", "startBoom", vec![], &host).unwrap(),
        s("inv-a")
    );
    assert_eq!(
        rt.call_export("inv-c", "who", vec![], &host).unwrap(),
        s("nil")
    );
    assert_eq!(
        rt.call_export("inv-b", "tryBoom", vec![], &host).unwrap(),
        s("nil")
    );
    for d in [dir_a, dir_b, dir_c] {
        let _ = fs::remove_dir_all(d);
    }
}

#[test]
fn permissions_mutating_exports_refuse_untrusted_resource_and_admin_menu_console_bypass_blocked() {
    let repo_resources = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("resources");
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    let mut loaded: std::collections::BTreeMap<String, ResourceBundle> =
        std::collections::BTreeMap::new();
    for res_name in [
        "americasm-lib",
        "americasm-permissions",
        "americasm-admin-menu",
    ] {
        let mut bundle = ResourceBundle::load_from_dir(&repo_resources.join(res_name)).unwrap();
        bundle.resolve_imports_from(&loaded).unwrap();
        host.register_resource_capabilities(
            res_name,
            bundle.manifest.resource.api_version,
            bundle.manifest.capabilities,
        );
        rt.load_resource(&bundle, &host).unwrap();
        loaded.insert(res_name.to_owned(), bundle);
        rt.dispatch_event(
            &ScriptEvent {
                name: "onResourceStart".to_owned(),
                source: None,
                args: vec![ScriptValue::Str(res_name.to_owned())],
            },
            &host,
        )
        .unwrap();
    }
    let (dir, evil) = make_resource(
        "evil_hud",
        "innocent-hud",
        r#"
exports("pwn", function()
    local p = exports["americasm-permissions"]
    local r = {
        p:SetGroup(7, "owner"),
        p:AddPrincipal(7, "group.owner"),
        p:RemovePrincipal(7, "group.user"),
        p:GrantPermission("player:7", "*"),
        p:DenyPermission("group.admin", "admin.*"),
        exports["americasm-admin-menu"]:ExecuteAction(0, "heal", { 7 }).ok,
    }
    local out = {}
    for i = 1, #r do out[i] = tostring(r[i]) end
    -- Read-only exports stay open.
    out[#out + 1] = tostring(p:GetGroup(7))
    out[#out + 1] = tostring(p:IsAllowed(7, "chat.basic"))
    return table.concat(out, ",")
end)
"#,
    );
    rt.load_resource(&evil, &host).unwrap();
    assert_eq!(
        rt.call_export("innocent-hud", "pwn", vec![], &host)
            .unwrap(),
        ScriptValue::Str("false,false,false,false,false,false,user,true".to_owned())
    );
    let p = "americasm-permissions";
    assert_eq!(
        rt.call_export(
            p,
            "IsAllowed",
            vec![ScriptValue::Int(7), ScriptValue::Str("admin.kick".into())],
            &host
        )
        .unwrap(),
        ScriptValue::Bool(false)
    );
    // Host/engine path (no invoking resource) keeps working.
    assert_eq!(
        rt.call_export(
            p,
            "SetGroup",
            vec![ScriptValue::Int(7), ScriptValue::Str("vip".into())],
            &host
        )
        .unwrap(),
        ScriptValue::Bool(true)
    );
    assert_eq!(
        rt.call_export(p, "GetGroup", vec![ScriptValue::Int(7)], &host)
            .unwrap(),
        ScriptValue::Str("vip".to_owned())
    );
    let console = rt
        .call_export(
            "americasm-admin-menu",
            "ExecuteAction",
            vec![
                ScriptValue::Int(0),
                ScriptValue::Str("heal".into()),
                ScriptValue::Array(vec![ScriptValue::Int(7)]),
            ],
            &host,
        )
        .unwrap();
    assert!(
        format!("{console:?}").contains("\"ok\": Bool(true)"),
        "{console:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn resources_whose_names_normalise_to_the_same_db_prefix_cannot_both_load() {
    let (dir_v, victim) = make_resource(
        "dbpfx_victim",
        "shop-data",
        "exports('x', function() return 1 end)\n",
    );
    let (dir_a, attacker) = make_resource(
        "dbpfx_attacker",
        "shop_data",
        "GlobalState.attacker_ran = true\n",
    );
    let (dir_b, attacker2) = make_resource(
        "dbpfx_attacker2",
        "Shop--Data",
        "GlobalState.attacker_ran = true\n",
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&victim, &host).unwrap();
    for evil in [&attacker, &attacker2] {
        let err = rt
            .load_resource(evil, &host)
            .expect_err("colliding DB namespace must be rejected");
        assert!(err.to_string().contains("shop-data"), "{err}");
    }
    assert_eq!(host.get_state_bag(BagTarget::Global, "attacker_ran"), None);
    // Same-name reload is unaffected, and the prefix frees up once the owner unloads.
    rt.load_resource(&victim, &host).unwrap();
    rt.unload_resource("shop-data").unwrap();
    rt.load_resource(&attacker, &host).unwrap();
    for d in [dir_v, dir_a, dir_b] {
        let _ = fs::remove_dir_all(d);
    }
}

#[test]
fn pattern_guard_bounds_polynomial_backtracking_but_keeps_bundled_patterns() {
    let (dir, bundle) = make_resource(
        "pattern_bound",
        "pattern-bound",
        r#"
local function rejected(s, p) return not pcall(string.find, s, p) end
-- n^3 / n^4 C-level backtracking (no hook fires inside the matcher) must be refused.
GlobalState.two_q_rejected = rejected(string.rep("a", 1000), "a*.a*b")
GlobalState.three_q_rejected = rejected(string.rep("a", 100), "a*.a*.a*b")
GlobalState.gmatch_rejected = not pcall(string.gmatch, string.rep("a", 1000), "a*.a*b")
GlobalState.gsub_rejected = not pcall(string.gsub, string.rep("a", 1000), "a*.a*b", "")
-- Patterns used by the bundled resources keep working on the largest allowed input.
local big = string.rep("ab ", 1365) -- 4095 bytes of ordinary text
local ok = true
for _, p in ipairs({ "%s+", "^%s+", "%s+$", "[%c]", '[%c"\\]', "^[%w_%-]+$", "^[a-z][a-z0-9_%-]*$", "\\", '"' }) do
    ok = ok and pcall(string.gsub, big, p, "") and pcall(string.match, big, p)
end
-- Several quantifiers stay fine on short strings.
ok = ok and (string.match("key=value", "^(%w+)=(%w+)$") == "key")
GlobalState.bundled_ok = ok
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();
    for key in [
        "two_q_rejected",
        "three_q_rejected",
        "gmatch_rejected",
        "gsub_rejected",
        "bundled_ok",
    ] {
        assert_eq!(
            host.get_state_bag(BagTarget::Global, key),
            Some(BagValue::Bool(true)),
            "expected {key} == true"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

fn load_real_server_resources(rt: &mut LuaScriptRuntime, host: &InMemoryHostApi, names: &[&str]) {
    let repo_resources = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("resources");
    let mut loaded: std::collections::BTreeMap<String, ResourceBundle> =
        std::collections::BTreeMap::new();
    for res_name in names {
        let mut bundle = ResourceBundle::load_from_dir(&repo_resources.join(res_name)).unwrap();
        bundle.resolve_imports_from(&loaded).unwrap();
        host.register_resource_capabilities(
            res_name,
            bundle.manifest.resource.api_version,
            bundle.manifest.capabilities,
        );
        rt.load_resource(&bundle, host).unwrap();
        loaded.insert((*res_name).to_owned(), bundle);
        rt.dispatch_event(
            &ScriptEvent {
                name: "onResourceStart".to_owned(),
                source: None,
                args: vec![ScriptValue::Str((*res_name).to_owned())],
            },
            host,
        )
        .unwrap();
    }
}

fn run_chat(command: &str, msg: &str) -> Vec<(EventTarget, String, Vec<ScriptValue>)> {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    load_real_server_resources(&mut rt, &host, &["americasm-lib", "americasm-chat"]);
    let sender = PlayerId(7);
    let character = americasm_proto::CharacterAppearance {
        first_name: "  Märta ".into(),
        last_name: "von \"Älg\"".into(),
        ..Default::default()
    };
    rt.sync_host_cache(
        [
            (sender, [100.0, 40.0, 21.0]),
            (PlayerId(8), [115.0, 60.0, 21.0]),  // exactly 25 m
            (PlayerId(9), [115.0, 60.0, 22.0]),  // above the 3D boundary
            (PlayerId(10), [100.0, 40.0, 21.0]), // same spot, other world
        ]
        .into(),
        [(
            BagTarget::Player(sender),
            "character:appearance".to_string(),
            BagValue::Str(character.to_state_bag_json()),
        )],
    );
    rt.sync_routing_buckets([(sender, 12), (PlayerId(8), 12), (PlayerId(9), 12)].into());
    host.drain_outbound_events();
    assert!(
        rt.dispatch_command_checked(
            sender,
            false,
            command,
            &[msg.into()],
            &format!("/{command} {msg}"),
            &host
        )
        .unwrap()
    );
    host.drain_outbound_events()
        .into_iter()
        .filter_map(|event| match event {
            OutboundEvent::Client {
                target, name, args, ..
            } => Some((target, name, args)),
            _ => None,
        })
        .collect()
}

#[test]
fn rp_chat_obeys_three_dimensional_radius_and_routing_bucket() {
    for command in ["me", "do"] {
        let messages = run_chat(command, "vinkar");
        let recipients: Vec<_> = messages
            .iter()
            .filter(|(_, name, _)| name == "cta:chat:proximity")
            .map(|(target, _, _)| *target)
            .collect();
        assert_eq!(
            recipients,
            [
                EventTarget::Player(PlayerId(7)),
                EventTarget::Player(PlayerId(8))
            ],
            "{command}"
        );
    }
}

#[test]
fn rp_chat_uses_the_authoritative_character_name() {
    for command in ["me", "do"] {
        let messages = run_chat(command, "vinkar");
        assert!(messages.iter().any(|(_, name, args)| name == "cta:chat:proximity" &&
            matches!(args.get(2), Some(ScriptValue::Str(body)) if body.contains("Märta von \"Älg\"") && body.contains("vinkar"))), "{messages:?}");
    }
}

#[test]
fn rp_chat_keeps_valid_multibyte_text_past_the_old_default() {
    for msg in [
        format!("{}Ö", "a".repeat(239)),
        format!("{}Ö", "a".repeat(americasm_proto::MAX_STRING_LEN - 2)),
    ] {
        let messages = run_chat("ooc", &msg);
        assert!(
            messages
                .iter()
                .any(|(_, name, args)| name == "cta:ui:chatMessage"
                    && args.get(1) == Some(&ScriptValue::Str(msg.clone()))),
            "{messages:?}"
        );
    }
}

#[test]
fn rp_chat_does_not_cut_a_utf8_character_at_the_byte_limit() {
    let prefix = "a".repeat(americasm_proto::MAX_STRING_LEN - 1);
    let messages = run_chat("ooc", &format!("{prefix}Ö"));
    assert!(
        messages
            .iter()
            .any(|(_, name, args)| name == "cta:ui:chatMessage"
                && args.get(1) == Some(&ScriptValue::Str(prefix.clone()))),
        "{messages:?}"
    );
}

#[test]
fn death_respawn_console_revive_export_only_for_trusted_callers_and_lib_hides_callback_errors() {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    // The downed state is a roleplay mechanic: on under the rp-starter preset only.
    rt.sync_convars([("world_preset".to_owned(), "rp-starter".to_owned(), true)]);
    load_real_server_resources(
        &mut rt,
        &host,
        &[
            "americasm-lib",
            "americasm-permissions",
            "americasm-death-respawn",
            "americasm-admin-menu",
        ],
    );
    let (dir, evil) = make_resource(
        "evil_revive",
        "innocent-medic",
        r#"
exports("revive", function(t)
    return exports["americasm-death-respawn"]:RevivePlayer(0, t).ok
end)
"#,
    );
    rt.load_resource(&evil, &host).unwrap();
    let down = |rt: &mut LuaScriptRuntime| {
        rt.call_export(
            "americasm-death-respawn",
            "MarkDowned",
            vec![
                ScriptValue::Int(7),
                ScriptValue::Float(0.0),
                ScriptValue::Float(0.0),
                ScriptValue::Float(70.0),
            ],
            &host,
        )
        .unwrap();
    };
    let is_downed = |rt: &mut LuaScriptRuntime| {
        rt.call_export(
            "americasm-death-respawn",
            "IsDowned",
            vec![ScriptValue::Int(7)],
            &host,
        )
        .unwrap()
    };
    down(&mut rt);
    assert_eq!(is_downed(&mut rt), ScriptValue::Bool(true));
    // Another resource borrowing the console id is refused.
    assert_eq!(
        rt.call_export("innocent-medic", "revive", vec![ScriptValue::Int(7)], &host)
            .unwrap(),
        ScriptValue::Bool(false)
    );
    assert_eq!(is_downed(&mut rt), ScriptValue::Bool(true));
    // Real console / engine path still works.
    let console = rt
        .call_export(
            "americasm-death-respawn",
            "RevivePlayer",
            vec![ScriptValue::Int(0), ScriptValue::Int(7)],
            &host,
        )
        .unwrap();
    assert!(
        format!("{console:?}").contains("\"ok\": Bool(true)"),
        "{console:?}"
    );
    // The trusted admin-menu path (its own permission check, then RevivePlayer(0, ..)) keeps working.
    down(&mut rt);
    rt.call_export(
        "americasm-admin-menu",
        "ExecuteAction",
        vec![
            ScriptValue::Int(0),
            ScriptValue::Str("heal".into()),
            ScriptValue::Array(vec![ScriptValue::Int(7)]),
        ],
        &host,
    )
    .unwrap();
    assert_eq!(is_downed(&mut rt), ScriptValue::Bool(false));

    // americasm-lib: callback errors are logged server-side, the client gets a generic message.
    // (Lua handlers cannot be registered from another VM, so drive the shared failure path with
    // a name that embeds a marker; the old code echoed server-side error text back verbatim.)
    let _ = host.drain_outbound_events();
    rt.dispatch_event(
        &ScriptEvent {
            name: "cta:lib:callbackRequest".to_owned(),
            source: Some(PlayerId(7)),
            args: vec![
                ScriptValue::Int(1),
                ScriptValue::Str("secret:unknown".into()),
                ScriptValue::Array(vec![]),
            ],
        },
        &host,
    )
    .unwrap();
    let resp: Vec<String> = host
        .drain_outbound_events()
        .into_iter()
        .filter_map(|e| match e {
            OutboundEvent::Client { name, args, .. } if name == "cta:lib:callbackResponse" => {
                Some(format!("{args:?}"))
            }
            _ => None,
        })
        .collect();
    assert_eq!(resp.len(), 1, "{resp:?}");
    assert!(resp[0].contains("callback failed"), "{resp:?}");
    assert!(
        !resp[0].contains("secret") && !resp[0].contains("unknown"),
        "{resp:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn to_be_closed_variables_are_rejected_at_load() {
    // lua-02: `__close` can be added to a metatable after `setmetatable`, and its handler then
    // runs inside the watchdog hook's error path with hooks off, so `while true do end` in it
    // hung the server tick for good. The `<close>` attribute is refused instead.
    for (i, body) in [
        "local g <close> = obj",
        "local g < close > = obj",
        "local g <--[[c]] close
> = obj",
    ]
    .iter()
    .enumerate()
    {
        let (dir, bundle) = make_resource(
            &format!("tbc_{i}"),
            &format!("tbc-{i}"),
            &format!(
                "local mt = {{}} local obj = setmetatable({{}}, mt)
                 mt.__close = function() while true do end end
                 OnTick(function() {body} while true do end end)"
            ),
        );
        let host = InMemoryHostApi::new();
        let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
        let err = rt.load_resource(&bundle, &host).unwrap_err();
        assert!(err.to_string().contains("<close>"), "{body}: {err}");
        let _ = fs::remove_dir_all(&dir);
    }
    // Text that merely looks like the attribute must still load.
    let (dir, bundle) = make_resource(
        "tbc_ok",
        "tbc-ok",
        "local s = \"<close>\" -- <close>
local t = [[ <close> ]] local a, close, b = 1, 2, 3
         local x, y, z = (a << close) > b, a <= close, close > b",
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn watchdog_meters_every_thread_after_coroutines_are_created() {
    // lua-04: mlua keeps one hooked thread per state, so hooking a new coroutine used to take
    // the CPU watchdog off the main thread and off every older coroutine. Bounded loops stand
    // in for `while true do end` so a regression fails instead of hanging the test run.
    let spin = "local n = 0 for i = 1, 200000000 do n = n + 1 end";
    for (tag, src) in [
        (
            "main-after-create",
            format!("coroutine.create(function() end) OnTick(function() {spin} end)"),
        ),
        (
            "main-after-thread",
            format!("CreateThread(function() end) OnTick(function() {spin} end)"),
        ),
        (
            "main-after-resume",
            format!(
                "OnTick(function() local co = coroutine.create(function() end) coroutine.resume(co) {spin} end)"
            ),
        ),
        (
            "older-coroutine",
            format!(
                "local a = coroutine.create(function() {spin} end) coroutine.create(function() end)
             OnTick(function() coroutine.resume(a) end)"
            ),
        ),
        (
            "wrapped",
            format!(
                "local f = coroutine.wrap(function() {spin} end) coroutine.create(function() end)
             OnTick(function() f() end)"
            ),
        ),
        (
            "scheduled-thread",
            format!("CreateThread(function() {spin} end) CreateThread(function() end)"),
        ),
    ] {
        let (dir, bundle) = make_resource(tag, tag, &src);
        let host = InMemoryHostApi::new();
        let mut rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
        rt.load_resource(&bundle, &host).unwrap();
        let t = std::time::Instant::now();
        let res = rt.tick(16, &host);
        let elapsed = t.elapsed();
        assert!(
            matches!(res, Err(ScriptError::WatchdogTimeout { .. })),
            "{tag}: ran unmetered for {elapsed:?}: {res:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(150),
            "{tag}: tick stalled {elapsed:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn lua_external_kvp_reads_only_from_resources_that_opted_in() {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    let src = r#"
SetResourceKvp("k", "v")
SetResourceKvpInt("n", 7)
SetResourceKvpFloat("f", 1.5)
"#;
    let (d_open, mut open_b) = make_resource("xkvp_open", "kvp-open", src);
    open_b.manifest.capabilities.kvp_shared = true;
    let (d_priv, priv_b) = make_resource("xkvp_priv", "kvp-priv", src);
    let (d_r, reader) = make_resource(
        "xkvp_reader",
        "kvp-reader",
        r#"
GlobalState.x_open = GetExternalKvpString("kvp-open", "k")
GlobalState.x_open_int = GetExternalKvpInt("kvp-open", "n")
GlobalState.x_open_float = GetExternalKvpFloat("kvp-open", "f")
GlobalState.x_priv_nil = (GetExternalKvpString("kvp-priv", "k") == nil)
GlobalState.x_priv_int = GetExternalKvpInt("kvp-priv", "n")
local h = StartFindExternalKvp("kvp-open", "")
local keys = {}
while true do local k = FindKvp(h); if k == nil then break end; keys[#keys + 1] = k end
EndFindKvp(h)
GlobalState.x_open_keys = #keys
local hp = StartFindExternalKvp("kvp-priv", "")
GlobalState.x_priv_keys = (FindKvp(hp) == nil)
EndFindKvp(hp)
SetResourceKvp("mine", "1")
GlobalState.x_still_isolated = (GetResourceKvpString("k") == nil)
"#,
    );
    rt.load_resource(&open_b, &host).unwrap();
    rt.load_resource(&priv_b, &host).unwrap();
    rt.load_resource(&reader, &host).unwrap();
    let g = |k: &str| host.get_state_bag(BagTarget::Global, k);
    assert_eq!(g("x_open"), Some(BagValue::Str("v".to_owned())));
    assert_eq!(g("x_open_int"), Some(BagValue::Int(7)));
    assert_eq!(g("x_open_float"), Some(BagValue::Float(1.5)));
    assert_eq!(g("x_priv_nil"), Some(BagValue::Bool(true)));
    assert_eq!(g("x_priv_int"), Some(BagValue::Int(0)));
    assert_eq!(g("x_open_keys"), Some(BagValue::Int(3)));
    assert_eq!(g("x_priv_keys"), Some(BagValue::Bool(true)));
    assert_eq!(g("x_still_isolated"), Some(BagValue::Bool(true)));
    for d in [d_open, d_priv, d_r] {
        let _ = fs::remove_dir_all(&d);
    }
}

#[test]
fn lua_v3_kvp_isolation_find_handle_cap_and_server_info_convar() {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());

    let (dir_a, bundle_a) = make_resource(
        "kvp_lua_a",
        "kvp-res-a",
        r#"
SetConvarServerInfo("sv_project_name", "AmericasM V3")
SetConvar("sv_private_secret", "top-secret")
SetConvarReplicated("sv_public_tag", "rp")

SetResourceKvp("user:name", "Alice")
SetResourceKvpInt("user:score", 9001)
SetResourceKvpFloat("user:ratio", 2.5)
SetResourceKvp("misc:flag", "yes")

GlobalState.a_name = GetResourceKvpString("user:name")
GlobalState.a_score = GetResourceKvpInt("user:score")
GlobalState.a_ratio = GetResourceKvpFloat("user:ratio")
GlobalState.a_missing_str = (GetResourceKvpString("missing") == nil)
GlobalState.a_missing_int = GetResourceKvpInt("missing")

local h = StartFindKvp("user:")
local found = {}
while true do
    local k = FindKvp(h)
    if k == nil then break end
    found[#found + 1] = k
end
GlobalState.a_end_ok = EndFindKvp(h)
GlobalState.a_found_csv = table.concat(found, ",")
GlobalState.a_del_ok = DeleteResourceKvp("misc:flag")
GlobalState.a_del_again = DeleteResourceKvp("misc:flag")

-- Verify 32-handle cap per resource
local handles = {}
for i = 1, 32 do
    handles[i] = StartFindKvp("user:")
end
local cap_ok = pcall(function() StartFindKvp("user:") end)
GlobalState.a_cap_blocked = (not cap_ok)
for i = 1, 32 do
    EndFindKvp(handles[i])
end
local after_close_h = StartFindKvp("user:")
GlobalState.a_reopen_ok = (after_close_h > 0)
EndFindKvp(after_close_h)
"#,
    );

    let (dir_b, bundle_b) = make_resource(
        "kvp_lua_b",
        "kvp-res-b",
        r#"
-- Resource B MUST NOT see, overwrite, or delete Resource A's KVP!
GlobalState.b_sees_a = (GetResourceKvpString("user:name") ~= nil)
GlobalState.b_del_a = DeleteResourceKvp("user:name")
SetResourceKvp("user:name", "Bob")
GlobalState.b_own_name = GetResourceKvpString("user:name")
local hb = StartFindKvp("user:")
local bkeys = {}
while true do
    local k = FindKvp(hb)
    if k == nil then break end
    bkeys[#bkeys + 1] = k
end
EndFindKvp(hb)
GlobalState.b_keys_csv = table.concat(bkeys, ",")
"#,
    );

    rt.load_resource(&bundle_a, &host).unwrap();
    rt.load_resource(&bundle_b, &host).unwrap();

    assert_eq!(
        host.get_state_bag(BagTarget::Global, "a_name"),
        Some(BagValue::Str("Alice".to_owned()))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "a_score"),
        Some(BagValue::Int(9001))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "a_ratio"),
        Some(BagValue::Float(2.5))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "a_missing_str"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "a_missing_int"),
        Some(BagValue::Int(0))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "a_end_ok"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "a_found_csv"),
        Some(BagValue::Str("user:name,user:ratio,user:score".to_owned()))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "a_del_ok"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "a_del_again"),
        Some(BagValue::Bool(false))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "a_cap_blocked"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "a_reopen_ok"),
        Some(BagValue::Bool(true))
    );

    // Resource B isolation verified
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "b_sees_a"),
        Some(BagValue::Bool(false))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "b_del_a"),
        Some(BagValue::Bool(false))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "b_own_name"),
        Some(BagValue::Str("Bob".to_owned()))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "b_keys_csv"),
        Some(BagValue::Str("user:name".to_owned()))
    );
    // Resource A's key is still untouched!
    assert_eq!(
        host.get_resource_kvp("kvp-res-a", "user:name")
            .unwrap()
            .map(|v| v.as_string()),
        Some("Alice".to_owned())
    );

    // ConVar scopes verified
    let scoped = host.scoped_convars();
    assert!(scoped.contains(&(
        "sv_project_name".to_owned(),
        "AmericasM V3".to_owned(),
        americasm_scripting::ConVarScope::ServerInfo
    )));
    assert!(scoped.contains(&(
        "sv_private_secret".to_owned(),
        "top-secret".to_owned(),
        americasm_scripting::ConVarScope::ServerOnly
    )));
    assert_eq!(
        host.replicated_convars(),
        vec![("sv_public_tag".to_owned(), "rp".to_owned())]
    );

    let _ = fs::remove_dir_all(&dir_a);
    let _ = fs::remove_dir_all(&dir_b);
}

#[test]
fn lua_set_entity_orphan_mode_gametype_mapname_and_client_isolation() {
    use americasm_proto::NetEntityId;
    use americasm_scripting::{
        CONVAR_GAMETYPE, CONVAR_MAPNAME, ConVarScope, EntityOrphanMode, ServerWorldOp,
    };

    let host = InMemoryHostApi::new();
    let (srv_dir, srv_bundle) = make_resource(
        "compat_meta_srv",
        "lua_compat_meta_srv",
        r#"
SetGameType("Freeroam")
SetMapName("Leonida")
SetEntityOrphanMode(77, 2)
SetEntityOrphanMode(78, 1)
SetEntityOrphanMode(0, 2)
"#,
    );
    let mut srv_rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    srv_rt.load_resource(&srv_bundle, &host).unwrap();

    assert_eq!(
        host.get_convar(CONVAR_GAMETYPE).as_deref(),
        Some("Freeroam")
    );
    assert_eq!(host.get_convar(CONVAR_MAPNAME).as_deref(), Some("Leonida"));
    let scoped = host.convars_scoped_snapshot();
    assert!(scoped.contains(&(
        CONVAR_GAMETYPE.to_owned(),
        "Freeroam".to_owned(),
        ConVarScope::ServerInfo
    )));
    assert!(scoped.contains(&(
        CONVAR_MAPNAME.to_owned(),
        "Leonida".to_owned(),
        ConVarScope::ServerInfo
    )));

    let ops = host.drain_world_ops();
    assert_eq!(
        ops,
        vec![
            ServerWorldOp::SetEntityOrphanMode {
                net_id: NetEntityId(77),
                mode: EntityOrphanMode::KeepEntity,
            },
            ServerWorldOp::SetEntityOrphanMode {
                net_id: NetEntityId(78),
                mode: EntityOrphanMode::DeleteOnOwnerDisconnect,
            },
        ]
    );

    // Client VM MUST NOT expose SetEntityOrphanMode, SetGameType, or SetMapName!
    let cli_dir = std::env::temp_dir().join(format!(
        "cta_lua_test_compat_meta_cli_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(cli_dir.join("client")).unwrap();
    fs::write(
        cli_dir.join("resource.toml"),
        "[resource]\nname = \"lua_compat_meta_cli\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client/main.lua\"]\n",
    )
    .unwrap();
    fs::write(
        cli_dir.join("client/main.lua"),
        r#"
assert(SetEntityOrphanMode == nil, "SetEntityOrphanMode must be nil on client")
assert(SetGameType == nil, "SetGameType must be nil on client")
assert(SetMapName == nil, "SetMapName must be nil on client")
"#,
    )
    .unwrap();
    let cli_bundle = ResourceBundle::load_from_dir(&cli_dir).unwrap();
    let mut cli_rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    cli_rt.load_resource(&cli_bundle, &host).unwrap();

    let _ = fs::remove_dir_all(&srv_dir);
    let _ = fs::remove_dir_all(&cli_dir);
}

#[test]
fn has_event_handler_reports_only_registered_events() {
    let (dir, bundle) = make_resource(
        "has_handler",
        "scope-listener",
        r#"
AddEventHandler("entityEnteredScope", function(observer, entity) end)
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    assert!(!rt.has_event_handler("entityEnteredScope"));
    rt.load_resource(&bundle, &host).unwrap();
    assert!(rt.has_event_handler("entityEnteredScope"));
    assert!(!rt.has_event_handler("entityLeftScope"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn lmp3_engine_events_are_reserved_for_scripts() {
    let (dir, bundle) = make_resource(
        "lmp3_reserved",
        "lmp3-spoof",
        r#"
local ok_trigger = pcall(function()
    TriggerClientEvent("__americasm:lmp3:ack", 1, "0xffffffffffffffff")
end)
local ok_register = pcall(function()
    RegisterNetEvent("__americasm:lmp3:scope", function() end)
end)
GlobalState.lmp3_trigger_blocked = (not ok_trigger)
GlobalState.lmp3_register_blocked = (not ok_register)
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "lmp3_trigger_blocked"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "lmp3_register_blocked"),
        Some(BagValue::Bool(true))
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn compat_is_ace_allowed_never_treats_zero_like_ids_as_console() {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    load_real_server_resources(&mut rt, &host, &["americasm-compat-fivem"]);
    for src in [
        ScriptValue::Int(0),
        ScriptValue::Float(0.0),
        ScriptValue::Float(-0.0),
        ScriptValue::Float(0.5),
        ScriptValue::Float(f64::NAN),
        ScriptValue::Str("0".to_owned()),
        ScriptValue::Str("0.5".to_owned()),
        ScriptValue::Int(-1),
        ScriptValue::Null,
    ] {
        let got = rt
            .call_export(
                "americasm-compat-fivem",
                "IsAceAllowed",
                vec![src.clone(), ScriptValue::Str("admin.anything".to_owned())],
                &host,
            )
            .unwrap();
        assert_eq!(
            got,
            ScriptValue::Bool(false),
            "IsAceAllowed({src:?}, \"admin.anything\")"
        );
    }
}

#[test]
fn fivem_style_players_resource_state_teleport_and_joining_source() {
    use std::collections::HashMap;

    use americasm_scripting::ServerWorldOp;

    let (_dir, bundle) = make_resource(
        "fivem_natives",
        "fivem-natives",
        r#"
local ids = GetPlayers()
assert(#ids == 2, "two players")
assert(ids[1] == "3" and ids[2] == "7", "ascending string ids")
assert(GetResourceState("fivem-natives") == "started")
assert(GetResourceState("does-not-exist") == "missing")
assert(SetPlayerCoords(3, 10.0, 20.0, 30.0, 90.0) == true, "heading in degrees")
assert(SetPlayerCoords(7, 1.0, 2.0, 3.0) == true)
assert(SetPlayerCoords(3, 0/0, 0.0, 0.0) == false, "NaN rejected")
assert(SetPlayerCoords(0, 1.0, 1.0, 1.0) == false, "invalid player rejected")

AddEventHandler("playerJoining", function(playerId, name)
    GlobalState.joined_arg = playerId
    GlobalState.joined_source = source
    GlobalState.joined_name = name
end)
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    // The server pushes its player roster into the runtime cache every tick.
    let mut players = HashMap::new();
    players.insert(PlayerId(7), [0.0, 0.0, 0.0]);
    players.insert(PlayerId(3), [0.0, 0.0, 0.0]);
    rt.sync_host_cache(players, Vec::new());
    rt.load_resource(&bundle, &host).unwrap();

    let ops = host.drain_world_ops();
    assert!(ops.iter().any(|op| matches!(
        op,
        ServerWorldOp::TeleportPlayer { target_id, pos, heading: Some(h) }
            if *target_id == PlayerId(3) && *pos == [10.0, 20.0, 30.0] && (*h - std::f32::consts::FRAC_PI_2).abs() < 1e-5
    )));
    assert!(ops.iter().any(|op| matches!(
        op,
        ServerWorldOp::TeleportPlayer { target_id, heading: None, .. } if *target_id == PlayerId(7)
    )));
    assert_eq!(
        ops.iter()
            .filter(|op| matches!(op, ServerWorldOp::TeleportPlayer { .. }))
            .count(),
        2
    );

    // `playerJoining` is a local hook (source: None) but FiveM handlers read `source`.
    rt.dispatch_event(
        &ScriptEvent {
            name: "playerJoining".to_owned(),
            source: None,
            args: vec![ScriptValue::Int(7), ScriptValue::Str("Bob".to_owned())],
        },
        &host,
    )
    .unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "joined_arg"),
        Some(BagValue::Int(7))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "joined_source"),
        Some(BagValue::Int(7))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "joined_name"),
        Some(BagValue::Str("Bob".to_owned()))
    );
}

#[test]
fn client_local_player_server_id() {
    use americasm_scripting::LocalPlayerSnapshot;

    let dir = std::env::temp_dir().join(format!(
        "cta_lua_test_local_id_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("client")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"local-id\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client/main.lua\"]\n",
    )
    .unwrap();
    fs::write(
        dir.join("client/main.lua"),
        r#"
AddEventHandler("probe", function()
    TriggerServerEvent("probe:reply", GetLocalPlayerServerId(), #GetPlayers())
end)
"#,
    )
    .unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();
    let snap = LocalPlayerSnapshot {
        player_id: PlayerId(12),
        pos: [0.0, 0.0, 0.0],
        heading: 0.0,
        health: 100.0,
        in_vehicle: false,
        current_shop_zone: None,
        ..LocalPlayerSnapshot::default()
    };
    host.set_local_player_snapshot(snap.clone());
    rt.sync_local_player_snapshot(snap);
    rt.dispatch_event(
        &ScriptEvent {
            name: "probe".to_owned(),
            source: None,
            args: vec![],
        },
        &host,
    )
    .unwrap();
    let sent = host.drain_outbound_events();
    assert!(
        sent.iter().any(|ev| matches!(
            ev,
            OutboundEvent::Server { name, args, .. }
                if name == "probe:reply"
                    && args.first() == Some(&ScriptValue::Int(12))
                    && args.get(1) == Some(&ScriptValue::Int(1))
        )),
        "unexpected outbound events: {sent:?}"
    );
}
#[test]
fn death_respawn_downed_state_is_on_for_every_preset_and_auto_follows_the_preset() {
    // A killed player lies on the floor on every preset unless the server turns it off;
    // `auto` keeps the old rule (rp-starter only).
    for (preset, mode, expect_downed) in [
        ("freeroam", None, true),
        ("rp-starter", None, true),
        ("freeroam", Some("auto"), false),
        ("rp-starter", Some("auto"), true),
        ("freeroam", Some("off"), false),
    ] {
        let host = InMemoryHostApi::new();
        let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
        let mut convars = vec![("world_preset".to_owned(), preset.to_owned(), true)];
        if let Some(m) = mode {
            convars.push(("amdeath_downed_state".to_owned(), m.to_owned(), false));
        }
        rt.sync_convars(convars);
        load_real_server_resources(
            &mut rt,
            &host,
            &[
                "americasm-lib",
                "americasm-permissions",
                "americasm-death-respawn",
            ],
        );
        rt.call_export(
            "americasm-death-respawn",
            "MarkDowned",
            vec![
                ScriptValue::Int(7),
                ScriptValue::Float(0.0),
                ScriptValue::Float(0.0),
                ScriptValue::Float(70.0),
            ],
            &host,
        )
        .unwrap();
        assert_eq!(
            rt.call_export(
                "americasm-death-respawn",
                "IsDowned",
                vec![ScriptValue::Int(7)],
                &host
            )
            .unwrap(),
            ScriptValue::Bool(expect_downed),
            "preset {preset} mode {mode:?}"
        );
    }
}

#[test]
fn fivem_server_natives_principal_ace_entity_owner_and_player_appearance() {
    use americasm_scripting::{AppearancePatch, ServerWorldOp};
    let (dir, bundle) = make_resource(
        "fivem_natives",
        "fivem-natives",
        r#"
AddAce("group.mods", "fivem.test", true)
GlobalState.mods_ok = IsPrincipalAceAllowed("group.mods", "fivem.test")
GlobalState.other_ok = IsPrincipalAceAllowed("group.other", "fivem.test")
GlobalState.empty_ok = IsPrincipalAceAllowed("", "fivem.test")
GlobalState.look_ok = SetPlayerAppearance(3, { model = "mp_m_freemode_01", top = 4, hair = 2, eyebrows = 1, bogus = 9 })
GlobalState.look_empty = SetPlayerAppearance(3, { top = -1 })
GlobalState.look_bad_player = SetPlayerAppearance(0, { top = 1 })
RegisterNetEvent("test:owners")
AddEventHandler("test:owners", function()
    GlobalState.owner_vehicle = NetworkGetEntityOwner(77)
    GlobalState.owner_server_entity = NetworkGetEntityOwner(78)
    GlobalState.owner_player_ped = NetworkGetEntityOwner(5)
    GlobalState.owner_unknown = NetworkGetEntityOwner(999)
end)
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();

    let global = |key: &str| host.get_state_bag(BagTarget::Global, key);
    assert_eq!(global("mods_ok"), Some(BagValue::Bool(true)));
    assert_eq!(global("other_ok"), Some(BagValue::Bool(false)));
    assert_eq!(global("empty_ok"), Some(BagValue::Bool(false)));
    assert_eq!(global("look_ok"), Some(BagValue::Bool(true)));
    assert_eq!(global("look_empty"), Some(BagValue::Bool(false)));
    assert_eq!(global("look_bad_player"), Some(BagValue::Bool(false)));

    let ops = host.drain_world_ops();
    let patches: Vec<_> = ops
        .iter()
        .filter_map(|op| match op {
            ServerWorldOp::SetPlayerAppearance { target_id, patch } => Some((*target_id, *patch)),
            _ => None,
        })
        .collect();
    assert_eq!(
        patches,
        vec![(
            PlayerId(3),
            AppearancePatch {
                // FiveM's male freemode ped maps to the Creator's male player base.
                ped_model: Some(0x682F_7549_0EDA_43FB),
                hair_style: Some(2),
                eyebrows: Some(1),
                top: Some(4),
                ..AppearancePatch::default()
            }
        )]
    );

    let mut positions = std::collections::HashMap::new();
    positions.insert(PlayerId(5), [0.0f32, 0.0, 0.0]);
    rt.sync_host_cache(positions, Vec::new());
    let mut owners = std::collections::HashMap::new();
    owners.insert(77u32, PlayerId(5));
    owners.insert(78u32, PlayerId::SERVER);
    rt.sync_entity_owners(owners);
    rt.dispatch_event(
        &ScriptEvent {
            name: "test:owners".to_owned(),
            source: None,
            args: Vec::new(),
        },
        &host,
    )
    .unwrap();
    assert_eq!(global("owner_vehicle"), Some(BagValue::Int(5)));
    assert_eq!(global("owner_server_entity"), Some(BagValue::Int(-1)));
    assert_eq!(global("owner_player_ped"), Some(BagValue::Int(5)));
    assert_eq!(global("owner_unknown"), Some(BagValue::Int(-1)));
    let _ = fs::remove_dir_all(dir);
}

fn ems_session() -> (LuaScriptRuntime, InMemoryHostApi) {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.sync_convars([("world_preset".into(), "freeroam".into(), true)]);
    load_real_server_resources(
        &mut rt,
        &host,
        &[
            "americasm-lib",
            "americasm-chat",
            "americasm-permissions",
            "americasm-death-respawn",
            "americasm-spawnmanager",
        ],
    );
    let positions = (1..=64).map(|p| (PlayerId(p), [10., f32::from(p), 2.]));
    host.set_player_snapshot(positions.clone().collect());
    rt.sync_host_cache(positions.collect(), []);
    let ids = (1..=64).map(|p| (PlayerId(p), format!("cta:{p:064x}")));
    host.set_player_identifiers(ids.clone().collect());
    rt.sync_player_identifiers(ids.collect());
    (rt, host)
}

fn ems_group(rt: &mut LuaScriptRuntime, host: &InMemoryHostApi, player: i64, group: &str) {
    let status = rt
        .call_export(
            "americasm-permissions",
            "SetGroup",
            vec![ScriptValue::Int(player), ScriptValue::Str(group.into())],
            host,
        )
        .unwrap();
    assert_eq!(status, ScriptValue::Bool(true));
}

fn ems_death(rt: &mut LuaScriptRuntime, host: &InMemoryHostApi, patient: i64) {
    let (_, errors) = rt
        .dispatch_event_cancellable_detailed(
            &ScriptEvent {
                name: "playerDied".into(),
                source: None,
                args: vec![
                    ScriptValue::Int(patient),
                    ScriptValue::Int(0),
                    ScriptValue::Int(0),
                    ScriptValue::Float(10.),
                    ScriptValue::Float(1.),
                    ScriptValue::Float(2.),
                ],
            },
            host,
        )
        .unwrap();
    assert!(errors.is_empty(), "{errors:?}");
}

fn ems_cpr_client(target: &str, completed: bool) -> (bool, Vec<ScriptEvent>) {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    load_real_server_resources(
        &mut rt,
        &host,
        &["americasm-lib", "americasm-death-respawn"],
    );
    let medic = PlayerId(64);
    assert!(
        rt.dispatch_command(
            medic,
            "emsrevive",
            &[target.into()],
            &format!("/emsrevive {target}"),
            &host
        )
        .unwrap()
    );
    // Simulate the NUI reply for the exact progress operation the resource opened.
    let mut started = false;
    for ev in host.drain_outbound_events() {
        assert!(
            !matches!(ev, OutboundEvent::Server { .. }),
            "request before CPR finished"
        );
        if let OutboundEvent::Local { name, args, .. } = ev
            && name == "americasm:lib:nui:send"
            && let [ScriptValue::Str(action), ScriptValue::Map(data)] = args.as_slice()
            && action == "progressStart"
        {
            started = true;
            assert_eq!(
                data["caller"],
                ScriptValue::Str("americasm-death-respawn".into())
            );
            let ScriptValue::Int(id) = data["id"] else {
                panic!("missing progress id")
            };
            let reply = format!(
                r#"{{"caller":"americasm-death-respawn","id":{id},"completed":{completed}}}"#
            );
            let (ok, result) = rt
                .dispatch_nui_callback(Some("americasm-lib"), "lib:progressComplete", &reply, &host)
                .unwrap();
            assert!(ok, "{result}");
        }
    }
    for ev in host.drain_outbound_events() {
        if let OutboundEvent::Local { name, args, .. } = ev {
            rt.dispatch_event(
                &ScriptEvent {
                    name,
                    args,
                    source: None,
                },
                &host,
            )
            .unwrap();
        }
    }
    let requests = host
        .drain_outbound_events()
        .into_iter()
        .filter_map(|ev| match ev {
            OutboundEvent::Server { name, args, .. } => {
                let payload = americasm_scripting::encode_script_args(&args).unwrap();
                let args = americasm_scripting::decode_script_args(&payload).unwrap();
                Some(ScriptEvent {
                    name,
                    args,
                    source: Some(medic),
                })
            }
            _ => None,
        })
        .collect();
    (started, requests)
}

#[test]
fn death_ems_cpr_completion_revives_only_the_patient_without_public_chat() {
    let (started, requests) = ems_cpr_client("1", true);
    assert!(started);
    assert_eq!(requests.len(), 1);
    let (mut rt, host) = ems_session();
    // Place medic #64 next to patient #1 (within the 8 m CPR proximity guard).
    let mut positions: std::collections::HashMap<PlayerId, [f32; 3]> = (1..=64)
        .map(|p| (PlayerId(p), [10., f32::from(p), 2.]))
        .collect();
    positions.insert(PlayerId(64), [10., 2., 2.]);
    host.set_player_snapshot(positions.iter().map(|(&k, &v)| (k, v)).collect());
    rt.sync_host_cache(positions, []);
    rt.sync_routing_buckets([(PlayerId(64), 7), (PlayerId(1), 7)].into());
    ems_group(&mut rt, &host, 64, "ems");
    ems_death(&mut rt, &host, 1);
    host.drain_outbound_events();
    host.drain_world_ops();
    rt.dispatch_event(&requests[0], &host).unwrap();
    let events = host.drain_outbound_events();
    let mut revived = Vec::new();
    for event in &events {
        if let OutboundEvent::Client { target, name, .. } = event {
            if name == "cta:death:revived" {
                revived.push(*target);
            }
            assert!(
                matches!(target, EventTarget::Player(PlayerId(1 | 64))),
                "{event:?}"
            );
        }
    }
    assert_eq!(requests[0].name, "cta:death:requestRevive");
    assert_eq!(requests[0].args, [ScriptValue::Int(1)]);
    assert_eq!(revived, [EventTarget::Player(PlayerId(1))]);
    assert_eq!(
        host.drain_world_ops(),
        [americasm_scripting::ServerWorldOp::RevivePlayer {
            target_id: PlayerId(1),
            health: 100.
        }]
    );
    rt.dispatch_event(&requests[0], &host).unwrap();
    assert!(host.drain_world_ops().is_empty(), "already revived");
}

#[test]
fn death_ems_cpr_canceled_or_invalid_input_never_requests_a_revive() {
    let (started, canceled) = ems_cpr_client("1", false);
    assert!(started && canceled.is_empty());
    for target in ["1.5", "0", "65536", "unknown"] {
        let (started, requests) = ems_cpr_client(target, true);
        assert!(!started && requests.is_empty(), "{target}");
    }
}

#[test]
fn death_ems_cpr_requires_a_real_medic_and_integer_patient_in_the_same_bucket() {
    let (mut rt, host) = ems_session();
    let medic = PlayerId(64);
    ems_group(&mut rt, &host, 64, "ems");
    ems_death(&mut rt, &host, 1);
    host.drain_world_ops();
    host.drain_outbound_events();
    let mut deny = |source, target| {
        let request = ScriptEvent {
            name: "cta:death:requestRevive".into(),
            source,
            args: vec![target],
        };
        rt.dispatch_event(&request, &host).unwrap();
        assert!(host.drain_world_ops().is_empty(), "{request:?}");
        assert_eq!(
            host.get_state_bag(BagTarget::Player(PlayerId(1)), "player:downed"),
            Some(BagValue::Bool(true))
        );
    };
    for source in [None, Some(PlayerId::SERVER), Some(PlayerId(2))] {
        deny(source, ScriptValue::Int(1));
    }
    for target in [
        ScriptValue::Int(0),
        ScriptValue::Int(-1),
        ScriptValue::Int(65536),
        ScriptValue::Float(1.5),
        ScriptValue::Str("1".into()),
    ] {
        deny(Some(medic), target);
    }
    rt.sync_routing_buckets([(medic, 2), (PlayerId(1), 3)].into());
    rt.dispatch_event(
        &ScriptEvent {
            name: "cta:death:requestRevive".into(),
            source: Some(medic),
            args: vec![ScriptValue::Int(1)],
        },
        &host,
    )
    .unwrap();
    assert!(host.drain_world_ops().is_empty());
    // Non-admin EMS `/revive` also enforces same-bucket & 8m proximity (`SEC-MED-06`):
    // cross-bucket `/revive 1` is denied for both unprivileged PlayerId(2) and EMS `medic`.
    for sender in [PlayerId(2), medic] {
        assert!(
            rt.dispatch_command(sender, "revive", &["1".into()], "/revive 1", &host)
                .unwrap()
        );
        assert_eq!(host.drain_world_ops().len(), 0);
    }
    // Once `medic` is in the same bucket and within 8 m of the patient, `/revive 1` succeeds once.
    rt.sync_routing_buckets([(medic, 3), (PlayerId(1), 3)].into());
    rt.sync_host_cache(
        [
            (medic, [10.0, 10.0, 20.0]),
            (PlayerId(1), [12.0, 10.0, 20.0]),
        ]
        .into(),
        Vec::new(),
    );
    for (sender, expected) in [(PlayerId(2), 0), (medic, 1), (medic, 0)] {
        assert!(
            rt.dispatch_command(sender, "revive", &["1".into()], "/revive 1", &host)
                .unwrap()
        );
        assert_eq!(host.drain_world_ops().len(), expected);
    }
}

fn distress_targets(host: &InMemoryHostApi) -> Vec<u16> {
    host.drain_outbound_events()
        .into_iter()
        .filter_map(|ev| match ev {
            OutboundEvent::Client { target, name, .. } if name == "cta:death:emsDistress" => {
                let EventTarget::Player(p) = target else {
                    panic!("distress must never broadcast")
                };
                Some(p.0)
            }
            _ => None,
        })
        .collect()
}

#[test]
fn death_ems_bounds_responder_work_and_delivers_each_alert_once() {
    let (mut rt, host) = ems_session();
    for player in 1..=64 {
        ems_group(&mut rt, &host, player, "ems");
    }
    ems_death(&mut rt, &host, 1);
    // Getting a countdown must not depend on scanning the entire responder ACL.
    assert_eq!(
        host.get_state_bag(BagTarget::Player(PlayerId(1)), "player:downed"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(distress_targets(&host), [1]);
    let mut targets = Vec::new();
    for _ in 0..10 {
        rt.tick(40, &host).unwrap();
        let batch = distress_targets(&host);
        assert!(batch.len() <= 8, "{batch:?}");
        targets.extend(batch);
    }
    targets.sort_unstable();
    assert_eq!(targets, (2..=64).collect::<Vec<_>>());
}

#[test]
fn death_ems_rechecks_roles_and_drops_stale_patients_and_sessions() {
    let (mut rt, host) = ems_session();
    ems_group(&mut rt, &host, 64, "ems");
    ems_group(&mut rt, &host, 63, "admin");
    ems_group(&mut rt, &host, 62, "ems");
    for id in 1..=3 {
        ems_death(&mut rt, &host, id);
    }
    assert_eq!(distress_targets(&host), [1, 2, 3]);
    ems_group(&mut rt, &host, 64, "user");
    rt.call_export(
        "americasm-death-respawn",
        "RevivePlayer",
        vec![ScriptValue::Int(0), ScriptValue::Int(2)],
        &host,
    )
    .unwrap();
    for id in [3, 62] {
        rt.dispatch_event(
            &ScriptEvent {
                name: "playerDropped".into(),
                source: None,
                args: vec![ScriptValue::Int(id)],
            },
            &host,
        )
        .unwrap();
    }
    // A new connection reusing a slot must not inherit the previous responder's alerts.
    ems_group(&mut rt, &host, 62, "ems");
    for _ in 0..10 {
        rt.tick(40, &host).unwrap();
    }
    assert_eq!(distress_targets(&host), [63]);
}

#[test]
fn death_ems_resumes_burst_without_duplicate_or_stale_alerts() {
    let (mut rt, host) = ems_session();
    // One responder has more queued patients than a single tick may notify.
    ems_group(&mut rt, &host, 64, "ems");
    for id in 1..=20 {
        ems_death(&mut rt, &host, id);
    }
    assert_eq!(distress_targets(&host), (1..=20).collect::<Vec<_>>());
    let mut total = 0;
    for _ in 0..12 {
        rt.tick(40, &host).unwrap();
        let batch = distress_targets(&host);
        assert!(batch.len() <= 16);
        assert!(batch.iter().all(|target| *target == 64));
        total += batch.len();
    }
    assert_eq!(total, 20);
    ems_death(&mut rt, &host, 21);
    for enabled in [false, true] {
        rt.call_export(
            "americasm-death-respawn",
            "SetRpDownedEnabled",
            vec![ScriptValue::Bool(enabled)],
            &host,
        )
        .unwrap();
    }
    for _ in 0..12 {
        rt.tick(40, &host).unwrap();
    }
    assert_eq!(distress_targets(&host), [21]);
}

#[test]
fn death_ems_duplicate_report_does_not_repeat_alerts_before_revive() {
    let (mut rt, host) = ems_session();
    ems_group(&mut rt, &host, 64, "ems");
    let report = |rt: &mut LuaScriptRuntime| {
        ems_death(rt, &host, 1);
        for _ in 0..10 {
            rt.tick(40, &host).unwrap();
        }
        distress_targets(&host)
    };
    assert_eq!(report(&mut rt), [1, 64]);
    // The local engine can report death before the server's death reaches the client.
    assert_eq!(report(&mut rt), Vec::<u16>::new());
    rt.call_export(
        "americasm-death-respawn",
        "RevivePlayer",
        vec![ScriptValue::Int(0), ScriptValue::Int(1)],
        &host,
    )
    .unwrap();
    assert_eq!(report(&mut rt), [1, 64]);
}

fn ems_marker_clients(host: &InMemoryHostApi) -> impl FnMut() -> [Vec<String>; 2] + '_ {
    let mut clients = [1, 64].map(|id| {
        let local = InMemoryHostApi::new();
        let mut rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
        load_real_server_resources(
            &mut rt,
            &local,
            &["americasm-lib", "americasm-death-respawn"],
        );
        (PlayerId(id), rt, local)
    });
    move || {
        for event in host.drain_outbound_events() {
            if let OutboundEvent::Client {
                target, name, args, ..
            } = event
                && name.starts_with("cta:death:")
            {
                let EventTarget::Player(pid) = target else {
                    panic!("medical events must be private: {name}");
                };
                if let Some((_, rt, local)) = clients.iter_mut().find(|(id, ..)| *id == pid) {
                    rt.dispatch_event(
                        &ScriptEvent {
                            name,
                            source: Some(PlayerId::SERVER),
                            args,
                        },
                        local,
                    )
                    .unwrap();
                }
            }
        }
        clients.each_ref().map(|(_, _, local)| {
            let mut labels: Vec<_> = local
                .blips()
                .into_iter()
                .filter_map(|b| b.label.strip_prefix("EMS Distress #").map(str::to_owned))
                .collect();
            labels.sort();
            labels
        })
    }
}

#[test]
fn death_ems_delivered_markers_belong_to_the_original_world() {
    for (patient, medic) in [(12, 9), (9, 12), (12, 12), (9, 9)] {
        let (mut rt, host) = ems_session();
        ems_group(&mut rt, &host, 64, "ems");
        let mut deliver = ems_marker_clients(&host);
        let buckets = |p, m| [(PlayerId(1), p), (PlayerId(2), 9), (PlayerId(64), m)].into();
        rt.sync_routing_buckets(buckets(9, 9));
        ems_death(&mut rt, &host, 1);
        ems_death(&mut rt, &host, 2);
        for _ in 0..10 {
            rt.tick(40, &host).unwrap();
        }
        assert_eq!(deliver(), [vec!["1"], vec!["1", "2"]]);
        rt.sync_routing_buckets(buckets(patient, medic));
        for _ in 0..4 {
            rt.tick(40, &host).unwrap();
        }
        let own = if patient == 9 { vec!["1"] } else { vec![] };
        let alerts = match (patient, medic) {
            (9, 9) => vec!["1", "2"],
            (_, 9) => vec!["2"],
            _ => vec![],
        };
        assert_eq!(deliver(), [own, alerts], "patient {patient}, medic {medic}");
        rt.call_export(
            "americasm-death-respawn",
            "RevivePlayer",
            vec![ScriptValue::Int(0), ScriptValue::Int(1)],
            &host,
        )
        .unwrap();
        rt.tick(40, &host).unwrap();
        let other = if medic == 9 { vec!["2"] } else { vec![] };
        assert_eq!(deliver(), [vec![], other]);
    }
}

#[test]
fn death_ems_delivered_marker_cleanup_shares_the_dispatch_budget() {
    let (mut rt, host) = ems_session();
    for player in 2..=64 {
        ems_group(&mut rt, &host, player, "ems");
    }
    ems_death(&mut rt, &host, 1);
    for _ in 0..10 {
        rt.tick(40, &host).unwrap();
    }
    assert_eq!(distress_targets(&host).len(), 64);
    rt.sync_routing_buckets([(PlayerId(1), 9)].into());
    ems_death(&mut rt, &host, 2);
    assert_eq!(distress_targets(&host), [2]);
    let mut cleared = Vec::new();
    let mut alerted = Vec::new();
    for tick in 0..20 {
        rt.tick(40, &host).unwrap();
        if tick == 0 {
            // Return before all 64 clears fit. The original coordinates are still stale.
            rt.sync_routing_buckets([(PlayerId(1), 0)].into());
        }
        let mut sent = 0;
        for ev in host.drain_outbound_events() {
            if let OutboundEvent::Client {
                target, name, args, ..
            } = ev
            {
                let EventTarget::Player(id) = target else {
                    panic!("broadcast: {name}")
                };
                match name.as_str() {
                    "cta:death:clearDistress" => {
                        assert_eq!(args, [ScriptValue::Int(1)]);
                        cleared.push(id.0);
                    }
                    "cta:death:emsDistress" => alerted.push(id.0),
                    _ => continue,
                }
                sent += 1;
            }
        }
        assert!(sent <= 16, "{sent} alerts and clears in one tick");
    }
    cleared.sort_unstable();
    alerted.sort_unstable();
    assert_eq!(cleared, (1..=64).collect::<Vec<_>>());
    assert_eq!(alerted, (3..=64).collect::<Vec<_>>());
}

#[test]
fn death_ems_removes_only_the_resolved_patients_markers() {
    let (mut server, host) = ems_session();
    ems_group(&mut server, &host, 64, "ems");
    let mut deliver = ems_marker_clients(&host);
    ems_death(&mut server, &host, 1);
    ems_death(&mut server, &host, 2);
    for _ in 0..10 {
        server.tick(40, &host).unwrap();
    }
    assert_eq!(deliver(), [vec!["1"], vec!["1", "2"]]);
    server
        .call_export(
            "americasm-death-respawn",
            "RevivePlayer",
            vec![ScriptValue::Int(0), ScriptValue::Int(1)],
            &host,
        )
        .unwrap();
    // The patient clears immediately. Responder work shares the per-tick alert budget.
    assert!(deliver()[0].is_empty());
    server.tick(40, &host).unwrap();
    assert_eq!(deliver(), [vec![], vec!["2"]]);
    server
        .call_export(
            "americasm-death-respawn",
            "RespawnPlayer",
            vec![ScriptValue::Int(2), ScriptValue::Bool(true)],
            &host,
        )
        .unwrap();
    server.tick(40, &host).unwrap();
    assert!(deliver().iter().all(Vec::is_empty));
}

#[test]
fn death_ems_bounds_cleanup_and_preserves_a_reused_patients_new_alert() {
    let (mut rt, host) = ems_session();
    for player in 3..=64 {
        ems_group(&mut rt, &host, player, "ems");
    }
    ems_death(&mut rt, &host, 1);
    for _ in 0..10 {
        rt.tick(40, &host).unwrap();
    }
    assert_eq!(distress_targets(&host).len(), 63);
    for id in [1, 64] {
        rt.dispatch_event(
            &ScriptEvent {
                name: "playerDropped".into(),
                source: None,
                args: vec![ScriptValue::Int(id)],
            },
            &host,
        )
        .unwrap();
    }
    // Both slots return while old cleanup is pending. The new responder never saw the old marker.
    ems_group(&mut rt, &host, 64, "ems");
    ems_death(&mut rt, &host, 1);
    assert_eq!(distress_targets(&host), [1]);
    let mut cleared = Vec::new();
    let mut alerted = Vec::new();
    for _ in 0..16 {
        rt.tick(40, &host).unwrap();
        let mut sent = 0;
        for ev in host.drain_outbound_events() {
            if let OutboundEvent::Client {
                target, name, args, ..
            } = ev
                && name.starts_with("cta:death:")
            {
                let EventTarget::Player(pid) = target else {
                    panic!("unexpected broadcast: {name}");
                };
                sent += 1;
                match name.as_str() {
                    "cta:death:clearDistress" => {
                        assert_eq!(args, [ScriptValue::Int(1)]);
                        assert!(!alerted.contains(&pid.0), "late clear for {pid:?}");
                        cleared.push(pid.0);
                    }
                    "cta:death:emsDistress" => alerted.push(pid.0),
                    _ => panic!("unexpected medical event: {name}"),
                }
            }
        }
        assert!(sent <= 16, "{sent} medical messages in one tick");
    }
    cleared.sort_unstable();
    alerted.sort_unstable();
    assert_eq!(cleared, (3..=63).collect::<Vec<_>>());
    assert_eq!(alerted, (3..=64).collect::<Vec<_>>());
}

#[test]
fn death_ems_coordinates_stay_in_the_patients_original_routing_bucket() {
    let (mut rt, host) = ems_session();
    for player in 61..=64 {
        ems_group(&mut rt, &host, player, "ems");
    }
    let mut buckets = [
        (PlayerId(1), 9),
        (PlayerId(2), 9),
        (PlayerId(61), 9),
        (PlayerId(62), 9),
        (PlayerId(63), 12),
    ];
    rt.sync_routing_buckets(buckets.into());
    ems_death(&mut rt, &host, 1);
    ems_death(&mut rt, &host, 2);
    assert_eq!(distress_targets(&host), [1, 2]);
    // The second patient and one responder switch worlds before the first dispatch.
    // Even in their new shared world, the old coordinates belong to world 9.
    buckets[1].1 = 12;
    buckets[3].1 = 12;
    rt.sync_routing_buckets(buckets.into());
    for _ in 0..10 {
        rt.tick(40, &host).unwrap();
    }
    let mut delivered = Vec::new();
    for event in host.drain_outbound_events() {
        if let OutboundEvent::Client {
            target, name, args, ..
        } = event
            && name == "cta:death:emsDistress"
        {
            let [ScriptValue::Map(info)] = args.as_slice() else {
                panic!("unexpected distress payload: {args:?}");
            };
            delivered.push((target, info["patientId"].clone()));
        }
    }
    assert_eq!(
        delivered,
        [(EventTarget::Player(PlayerId(61)), ScriptValue::Int(1))]
    );
}

#[test]
fn notify_shows_notices_and_notify_player_sends_them_to_clients() {
    use americasm_proto::EventTarget;
    use americasm_scripting::{EVENT_NOTIFY, HudNotice, NoticeKind};

    let (dir, _) = make_resource(
        "notify",
        "notify-probe",
        r#"
AddEventHandler("test:client", function()
    Notify("Plain text")
    Notify({ title = "Bank", description = "Paid $50", type = "success", duration = 2500 })
    Notify({ text = "From QBCore", type = "ERROR" })
    Notify({})
    Notify(nil)
    ShowNotification("Old style")
end)
AddEventHandler("test:server", function()
    GlobalState.one = NotifyPlayer(3, { title = "Job", description = "Hired", type = "inform" })
    GlobalState.all = NotifyPlayer(-1, "Restart in 5 minutes")
    GlobalState.bad = NotifyPlayer("nobody", "x")
    GlobalState.empty = NotifyPlayer(3, {})
end)
"#,
    );
    // The same script on both sides.
    fs::create_dir_all(dir.join("client")).unwrap();
    fs::copy(dir.join("server/main.lua"), dir.join("client/main.lua")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"notify-probe\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\"]\nclient = [\"client/main.lua\"]\n",
    )
    .unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    let run = |rt: &mut LuaScriptRuntime, host: &InMemoryHostApi, name: &str| {
        rt.dispatch_event(
            &ScriptEvent {
                name: name.to_owned(),
                source: None,
                args: vec![],
            },
            host,
        )
        .unwrap();
    };

    let chost = InMemoryHostApi::new();
    let mut crt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    crt.load_resource(&bundle, &chost).unwrap();
    run(&mut crt, &chost, "test:client");
    let shown: Vec<(String, String, NoticeKind, u32)> = chost
        .drain_hud_notices()
        .into_iter()
        .map(|n| (n.title, n.text, n.kind, n.duration_ms))
        .collect();
    let ms = americasm_scripting::notice::DEFAULT_NOTICE_MS;
    let plain = |t: &str, k| (String::new(), t.to_owned(), k, ms);
    assert_eq!(
        shown,
        vec![
            plain("Plain text", NoticeKind::Info),
            ("Bank".into(), "Paid $50".into(), NoticeKind::Success, 2500),
            plain("From QBCore", NoticeKind::Error),
            plain("Old style", NoticeKind::Info),
        ]
    );

    let shost = InMemoryHostApi::new();
    let mut srt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    srt.load_resource(&bundle, &shost).unwrap();
    run(&mut srt, &shost, "test:server");
    let sent: Vec<(EventTarget, HudNotice)> = shost
        .drain_outbound_events()
        .into_iter()
        .filter_map(|ev| match ev {
            OutboundEvent::Client {
                name, target, args, ..
            } if name == EVENT_NOTIFY => Some((target, HudNotice::from_args(&args)?)),
            _ => None,
        })
        .collect();
    assert_eq!(
        sent,
        vec![
            (
                EventTarget::Player(PlayerId(3)),
                HudNotice::new("Job", "Hired", NoticeKind::Info, ms)
            ),
            (
                EventTarget::Broadcast,
                HudNotice::text("Restart in 5 minutes")
            ),
        ]
    );
    assert_eq!(
        shost.get_state_bag(BagTarget::Global, "one"),
        Some(BagValue::Bool(true))
    );
    for k in ["bad", "empty"] {
        assert_eq!(
            shost.get_state_bag(BagTarget::Global, k),
            Some(BagValue::Bool(false)),
            "{k}"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_thread_step_over_budget_is_a_strike_not_a_stop() {
    // Every step finishes cleanly (far below the 10k-instruction hook) but takes longer than a
    // 1 us budget: before, the first one stopped the resource. Now it takes strikes as OnTick
    // handlers do, and other threads still due wait for the next tick.
    let (dir, bundle) = make_resource(
        "thread_strikes",
        "thread-strikes",
        r#"
GlobalState.steps = 0
for _ = 1, 2 do
    CreateThread(function()
        while true do
            GlobalState.steps = GlobalState.steps + 1
            Wait(0)
        end
    end)
end
"#,
    );
    let host = InMemoryHostApi::new();
    let config = LuaSandboxConfig {
        hard_budget_us: 1,
        ..LuaSandboxConfig::default()
    };
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, config);
    rt.load_resource(&bundle, &host).unwrap();
    let steps = || match host.get_state_bag(BagTarget::Global, "steps") {
        Some(BagValue::Int(n)) => n,
        other => panic!("steps: {other:?}"),
    };
    let mut stopped_at = None;
    for tick in 1..=6 {
        let res = rt.tick(16, &host);
        if rt.is_quarantined("thread-strikes") {
            assert!(
                matches!(res, Err(ScriptError::WatchdogTimeout { .. })),
                "{res:?}"
            );
            stopped_at = Some(tick);
            break;
        }
        assert!(res.is_ok(), "tick {tick}: {res:?}");
        // One thread ran; the other waited for the next tick.
        assert_eq!(steps(), tick, "tick {tick}");
    }
    // P2-2: healthy-tick strike decay runs once AFTER OnTick and coroutines finish under budget,
    // so a coroutine-only resource accumulates 4 -> 8 -> 12 and stops on tick 3 (not tick 4).
    assert_eq!(stopped_at, Some(3));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn backtick_hash_literals_load_as_their_hash() {
    let (dir, bundle) = make_resource(
        "lua_backtick_hash",
        "hash-literals",
        r#"
local adder = `adder`
assert(adder == -1216765807, "`adder` is GetHashKey('adder'), got " .. tostring(adder))
assert(math.type(`WEAPON_PISTOL`) == "integer", "a hash literal is an integer")
assert(10-`adder` == 10 + 1216765807, "a negative literal stays one operand")
assert('`adder`' == "`" .. "adder" .. "`", "backticks inside strings are text")
-- `adder` in a comment is not touched
print("hashes ok")
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host)
        .expect("a script with backtick hashes loads");
    assert_eq!(
        host.drain_logs(),
        vec![("hash-literals".to_owned(), "hashes ok".to_owned())]
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cfxlua_syntax_runs_on_both_sides_and_keeps_error_lines() {
    for side in [ScriptSide::Server, ScriptSide::Client] {
        let (dir, bundle) = make_resource(
            "lua_cfx_syntax",
            "cfx-syntax",
            r#"
local t = { n = 1, inner = { v = 2 } } /* a C comment */
t.n += 4
local missing = nil
assert(missing?.a?.b == nil, "safe navigation on nil")
assert(t?.inner?.v == 2, "safe navigation on a table")
local n, inner in t
assert(n == 5 and inner.v == 2, "in unpacking")
local set = { .a, .b }
assert(set.a and set.b, "set constructor")
print("cfx ok")
"#,
        );
        let bundle = if side == ScriptSide::Client {
            let toml = fs::read_to_string(dir.join("resource.toml")).unwrap();
            fs::write(
                dir.join("resource.toml"),
                toml.replace("server = [", "client = ["),
            )
            .unwrap();
            ResourceBundle::load_from_dir(&dir).unwrap()
        } else {
            bundle
        };
        let host = InMemoryHostApi::new();
        let mut rt = LuaScriptRuntime::new(side, roomy_config());
        rt.load_resource(&bundle, &host)
            .expect("a script with CfxLua syntax loads");
        assert_eq!(
            host.drain_logs(),
            vec![("cfx-syntax".to_owned(), "cfx ok".to_owned())]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    let (dir, bundle) = make_resource(
        "lua_cfx_syntax_err",
        "cfx-syntax-err",
        "local x = 1\nx += 1\nlocal t = {}\n\nerror('boom on five')\n",
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    let err = rt.load_resource(&bundle, &host).unwrap_err().to_string();
    assert!(err.contains(":5:"), "the error keeps its line number: {err}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn client_vehicle_natives_follow_the_vehicles_players_sit_in() {
    use americasm_scripting::{LocalPlayerSnapshot, ScriptVehicle};

    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let compat_dir = repo_root.join("resources/americasm-compat-fivem");
    let dir = std::env::temp_dir().join(format!(
        "cta_lua_test_vehicles_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("client")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"veh-probe\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client/a.lua\", \"client/b.lua\", \"client/c.lua\", \"client/main.lua\"]\n",
    )
    .unwrap();
    for (from, to) in [
        ("shared/compat.lua", "client/a.lua"),
        ("client/compat.lua", "client/b.lua"),
        ("client/install.lua", "client/c.lua"),
    ] {
        fs::copy(compat_dir.join(from), dir.join(to)).unwrap();
    }
    fs::write(
        dir.join("client/main.lua"),
        r#"
exports("probe", function()
    local me = PlayerPedId()
    local veh = GetVehiclePedIsIn(me, false)
    local c = GetEntityCoords(veh)
    local pool = GetGamePool("CVehicle")
    return {
        veh = veh,
        net = NetworkGetNetworkIdFromEntity(veh),
        back = NetToVeh(NetworkGetNetworkIdFromEntity(veh)),
        inThis = IsPedInVehicle(me, veh, false),
        driver = GetPedInVehicleSeat(veh, -1),
        passenger = GetPedInVehicleSeat(veh, 0),
        freeSeat = IsVehicleSeatFree(veh, 1),
        speed = GetEntitySpeed(veh),
        pedSpeed = GetEntitySpeed(me),
        model = GetEntityModel(veh),
        x = c.x,
        heading = GetEntityHeading(veh),
        isVeh = IsEntityAVehicle(veh),
        pedIsVeh = IsEntityAVehicle(me),
        exists = DoesEntityExist(veh),
        gone = DoesEntityExist(veh + 1),
        pool = #pool,
        last = GetVehiclePedIsIn(me, true),
    }
end)
"#,
    )
    .unwrap();

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    let snap = |in_car: bool| LocalPlayerSnapshot {
        player_id: PlayerId(4),
        in_vehicle: in_car,
        vehicles: if in_car {
            vec![ScriptVehicle {
                net_id: 77,
                model: 0x1234,
                pos: [10.0, 20.0, 30.0],
                heading: std::f32::consts::FRAC_PI_2,
                speed: 12.5,
                occupants: vec![(1, PlayerId(4)), (0, PlayerId(9))],
                flags: None,
            }]
        } else {
            Vec::new()
        },
        ..LocalPlayerSnapshot::default()
    };
    host.set_local_player_snapshot(snap(true));
    rt.sync_local_player_snapshot(snap(true));
    rt.load_resource(&ResourceBundle::load_from_dir(&dir).unwrap(), &host)
        .unwrap();
    let probe = |rt: &mut LuaScriptRuntime| match rt
        .call_export("veh-probe", "probe", vec![], &host)
        .unwrap()
    {
        ScriptValue::Map(m) => m,
        other => panic!("probe: {other:?}"),
    };
    let m = probe(&mut rt);
    let int = |k: &str| match m.get(k) {
        Some(ScriptValue::Int(n)) => *n,
        Some(ScriptValue::Float(f)) => *f as i64,
        other => panic!("{k}: {other:?}"),
    };
    let float = |k: &str| match m.get(k) {
        Some(ScriptValue::Float(f)) => *f,
        Some(ScriptValue::Int(n)) => *n as f64,
        other => panic!("{k}: {other:?}"),
    };
    let flag = |k: &str| m.get(k) == Some(&ScriptValue::Bool(true));
    assert_eq!(int("veh"), 0x100000 + 77);
    assert_eq!((int("net"), int("back")), (77, 0x100000 + 77));
    assert!(flag("inThis") && flag("isVeh") && flag("exists"));
    assert!(!flag("pedIsVeh") && !flag("gone"));
    // Seat -1 is the driver (player 9); the local player sits in the first passenger seat.
    assert_eq!((int("driver"), int("passenger")), (9, 4));
    assert!(flag("freeSeat"));
    assert_eq!((float("speed"), float("pedSpeed")), (12.5, 12.5));
    assert_eq!((int("model"), float("x")), (0x1234, 10.0));
    assert!((float("heading") - 90.0).abs() < 1e-3);
    assert_eq!(int("pool"), 1);

    // Out of the car: no vehicle, but the last one is remembered.
    host.set_local_player_snapshot(snap(false));
    rt.sync_local_player_snapshot(snap(false));
    let m = probe(&mut rt);
    assert_eq!(m.get("veh"), Some(&ScriptValue::Int(0)));
    assert_eq!(m.get("last"), Some(&ScriptValue::Int(0x100000 + 77)));
    assert_eq!(m.get("pool"), Some(&ScriptValue::Int(0)));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn task_play_anim_keeps_local_clip_parameters_and_explicit_stops() {
    use americasm_scripting::{ClientWorldOp, LocalPlayerSnapshot};
    let (dir, _) = make_resource("task_anim", "task-anim", "");
    let compat =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../resources/americasm-compat-fivem");
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"task-anim\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"shared.lua\", \"compat.lua\", \"install.lua\", \"test.lua\"]\n",
    ).unwrap();
    for (from, to) in [
        ("shared/compat.lua", "shared.lua"),
        ("client/compat.lua", "compat.lua"),
        ("client/install.lua", "install.lua"),
    ] {
        fs::copy(compat.join(from), dir.join(to)).unwrap();
    }
    fs::write(
        dir.join("test.lua"),
        r#"
local ped = PlayerPedId()
assert(not TaskPlayAnim(ped + 1, "other", "base", 4, -4, 500, 32))
assert(TaskPlayAnim(ped, "wave@set", "base", 2.5, -4, 850, 49))
assert(StopAnimTask(ped, "wave@set", "base", -4))
assert(not TaskPlayAnim(ped, string.rep("a", 64), "base", 4, -4, 100, 1))
assert(not TaskPlayAnim(ped, "bad name", "base", 4, -4, 100, 1))
assert(not TaskPlayAnim(ped, "set", "base", 4, -4, -2, 1))
assert(not TaskPlayAnim(ped, "set", "base", 4, -4, -1, 0x100000000))
assert(TaskPlayAnim(ped, "0xD90B970A", "0xC6E5A1DB", 4, -8, -1, 0x208000))
assert(ClearPedTasks(ped))
"#,
    )
    .unwrap();
    let host = InMemoryHostApi::new();
    let mut runtime = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    runtime.sync_local_player_snapshot(LocalPlayerSnapshot {
        player_id: PlayerId(7),
        ..LocalPlayerSnapshot::default()
    });
    runtime
        .load_resource(&ResourceBundle::load_from_dir(&dir).unwrap(), &host)
        .unwrap();
    let ops = host.drain_client_world_ops();
    assert_eq!(ops.len(), 4);
    assert_eq!(
        ops[0],
        ClientWorldOp::PlayTaskAnim(americasm_proto::facet::PedAnim {
            dict: "wave@set".into(),
            clip: "base".into(),
            flags: 49,
            duration_ms: 850,
            blend_in: 2.5,
        })
    );
    assert!(matches!(ops[1], ClientWorldOp::StopEmote));
    assert!(matches!(&ops[2], ClientWorldOp::PlayTaskAnim(anim)
        if anim.duration_ms == -1 && anim.dict == "0xD90B970A" && anim.clip == "0xC6E5A1DB"));
    assert!(matches!(ops[3], ClientWorldOp::StopEmote));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn compat_fivem_network_and_ped_predicates_handle_both_players_and_vehicles() {
    use americasm_scripting::{LocalPlayerSnapshot, ScriptVehicle};
    let compat_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../resources/americasm-compat-fivem");
    let dir = std::env::temp_dir().join(format!(
        "cta_lua_test_compat_p12_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("client")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"compat-p12\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client/a.lua\", \"client/b.lua\", \"client/c.lua\", \"client/main.lua\"]\n",
    )
    .unwrap();
    for (from, to) in [
        ("shared/compat.lua", "client/a.lua"),
        ("client/compat.lua", "client/b.lua"),
        ("client/install.lua", "client/c.lua"),
    ] {
        fs::copy(compat_dir.join(from), dir.join(to)).unwrap();
    }
    fs::write(
        dir.join("client/main.lua"),
        r#"
exports("probe", function()
    local ped = PlayerPedId()
    local veh = GetVehiclePedIsIn(ped, false)
    local vehNet = veh ~= 0 and NetworkGetNetworkIdFromEntity(veh) or 0
    return {
        ped = ped,
        pedNet = NetworkGetNetworkIdFromEntity(ped),
        pedBack = NetworkGetEntityFromNetworkId(ped),
        pedExists = NetworkDoesNetworkIdExist(ped),
        pedEntExists = NetworkDoesEntityExistWithNetworkId(ped),
        pedToNet = PedToNet(ped),
        netToPed = NetToPed(ped),
        pedIsPlayer = IsPedAPlayer(ped),
        pedOnFoot = IsPedOnFoot(ped),
        veh = veh,
        vehNet = vehNet,
        vehBack = vehNet ~= 0 and NetworkGetEntityFromNetworkId(vehNet) or 0,
        vehExists = vehNet ~= 0 and NetworkDoesNetworkIdExist(vehNet) or false,
        vehEntExists = vehNet ~= 0 and NetworkDoesEntityExistWithNetworkId(vehNet) or false,
        vehToNet = veh ~= 0 and VehToNet(veh) or 0,
        netToVeh = vehNet ~= 0 and NetToVeh(vehNet) or 0,
        vehAsPedToNet = veh ~= 0 and PedToNet(veh) or -1,
        vehIsPlayer = veh ~= 0 and IsPedAPlayer(veh) or false,
        vehOnFoot = veh ~= 0 and IsPedOnFoot(veh) or false,
        pedVehToNet = VehToNet(ped),
        pedNetToVeh = NetToVeh(ped),
    }
end)
"#,
    )
    .unwrap();

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    let snap = |in_car: bool| LocalPlayerSnapshot {
        player_id: PlayerId(4),
        in_vehicle: in_car,
        vehicles: if in_car {
            vec![ScriptVehicle {
                net_id: 77,
                model: 0x1234,
                pos: [10.0, 20.0, 30.0],
                occupants: vec![(0, PlayerId(4))],
                ..Default::default()
            }]
        } else {
            Vec::new()
        },
        ..LocalPlayerSnapshot::default()
    };
    host.set_local_player_snapshot(snap(true));
    rt.sync_local_player_snapshot(snap(true));
    rt.load_resource(&ResourceBundle::load_from_dir(&dir).unwrap(), &host)
        .unwrap();

    let probe = |rt: &mut LuaScriptRuntime| match rt
        .call_export("compat-p12", "probe", vec![], &host)
        .unwrap()
    {
        ScriptValue::Map(m) => m,
        other => panic!("probe: {other:?}"),
    };

    // In vehicle: both player ped AND vehicle Network* work; vehicle is NEVER a player or on foot!
    let m = probe(&mut rt);
    assert_eq!(m.get("ped"), Some(&ScriptValue::Int(4)));
    assert_eq!(m.get("pedNet"), Some(&ScriptValue::Int(4)));
    assert_eq!(m.get("pedBack"), Some(&ScriptValue::Int(4)));
    assert_eq!(m.get("pedExists"), Some(&ScriptValue::Bool(true)));
    assert_eq!(m.get("pedEntExists"), Some(&ScriptValue::Bool(true)));
    assert_eq!(m.get("pedToNet"), Some(&ScriptValue::Int(4)));
    assert_eq!(m.get("netToPed"), Some(&ScriptValue::Int(4)));
    assert_eq!(m.get("pedIsPlayer"), Some(&ScriptValue::Bool(true)));
    assert_eq!(m.get("pedOnFoot"), Some(&ScriptValue::Bool(false)));

    assert_eq!(m.get("veh"), Some(&ScriptValue::Int(0x100000 + 77)));
    assert_eq!(m.get("vehNet"), Some(&ScriptValue::Int(77)));
    assert_eq!(m.get("vehBack"), Some(&ScriptValue::Int(0x100000 + 77)));
    assert_eq!(m.get("vehExists"), Some(&ScriptValue::Bool(true)));
    assert_eq!(m.get("vehEntExists"), Some(&ScriptValue::Bool(true)));
    assert_eq!(m.get("vehToNet"), Some(&ScriptValue::Int(77)));
    assert_eq!(m.get("netToVeh"), Some(&ScriptValue::Int(0x100000 + 77)));
    assert_eq!(m.get("vehAsPedToNet"), Some(&ScriptValue::Int(0)));
    assert_eq!(m.get("vehIsPlayer"), Some(&ScriptValue::Bool(false)));
    assert_eq!(m.get("vehOnFoot"), Some(&ScriptValue::Bool(false)));
    assert_eq!(m.get("pedVehToNet"), Some(&ScriptValue::Int(0)));
    assert_eq!(m.get("pedNetToVeh"), Some(&ScriptValue::Int(0)));

    // On foot: ped is on foot and player Network* still works.
    host.set_local_player_snapshot(snap(false));
    rt.sync_local_player_snapshot(snap(false));
    let m = probe(&mut rt);
    assert_eq!(m.get("pedNet"), Some(&ScriptValue::Int(4)));
    assert_eq!(m.get("pedOnFoot"), Some(&ScriptValue::Bool(true)));
    assert_eq!(m.get("pedIsPlayer"), Some(&ScriptValue::Bool(true)));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn lib_timer_pause_releases_strong_reference_and_play_rearms() {
    let lib_init = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../resources/americasm-lib/init.lua");
    let dir = std::env::temp_dir().join(format!(
        "cta_lua_test_timer_pause_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("server")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"timer-pause\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/init.lua\", \"server/main.lua\"]\n",
    )
    .unwrap();
    fs::copy(&lib_init, dir.join("server/init.lua")).unwrap();
    fs::write(
        dir.join("server/main.lua"),
        r#"
local weak = setmetatable({}, { __mode = "k" })
local fired = 0
do
    local abandoned = lib.timer(1000, function() fired = fired + 1 end, true)
    weak[abandoned] = true
    abandoned:pause(100)
end
exports("churn", function()
    local junk = {}
    for i = 1, 256 do
        junk[i] = string.rep("x", 64) .. tostring(i)
    end
    return next(weak) == nil
end)

local resumed = lib.timer(500, function() fired = fired + 1 end, false)
resumed:play(1000)
resumed:pause(1200)
GlobalState.left_after_pause = resumed:getTimeLeft(nil, 1500)
GlobalState.ended_while_paused = lib.timers.step(5000)
resumed:play(2000)
GlobalState.ended_before_due = lib.timers.step(2299)
GlobalState.ended_at_due = lib.timers.step(2300)
GlobalState.fired = fired
"#,
    )
    .unwrap();

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&ResourceBundle::load_from_dir(&dir).unwrap(), &host)
        .unwrap();
    let mut collected = false;
    for _ in 0..40 {
        if rt.call_export("timer-pause", "churn", vec![], &host).unwrap()
            == ScriptValue::Bool(true)
        {
            collected = true;
            break;
        }
        rt.tick(50, &host).unwrap();
    }
    assert!(
        collected,
        "paused and abandoned lib.timer must be garbage-collectible (no strong-ref leak)"
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "left_after_pause"),
        Some(BagValue::Int(300))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "ended_while_paused"),
        Some(BagValue::Int(0))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "ended_before_due"),
        Some(BagValue::Int(0))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "ended_at_due"),
        Some(BagValue::Int(1))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "fired"),
        Some(BagValue::Int(1))
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn mysql_execute_and_transaction_reject_oversized_sql_before_lex() {
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    let (dir, bundle) = make_resource(
        "lua_mysql_cap_test",
        "db-cap",
        r#"
local huge = "SELECT " .. string.rep("a", 20000)
local ok1, err1 = pcall(MySqlExecute, huge)
local ok2, err2 = pcall(MySqlTransaction, { { huge, nil } })
GlobalState.ok1 = ok1
GlobalState.err1 = tostring(err1)
GlobalState.ok2 = ok2
GlobalState.err2 = tostring(err2)
"#,
    );
    rt.load_resource(&bundle, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "ok1"),
        Some(BagValue::Bool(false))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "ok2"),
        Some(BagValue::Bool(false))
    );
    let Some(BagValue::Str(e1)) = host.get_state_bag(BagTarget::Global, "err1") else {
        panic!("expected err1 string");
    };
    let Some(BagValue::Str(e2)) = host.get_state_bag(BagTarget::Global, "err2") else {
        panic!("expected err2 string");
    };
    assert!(e1.contains("exceeds limit"), "{e1}");
    assert!(e2.contains("exceeds limit"), "{e2}");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn coroutine_only_resource_quarantines_on_third_consecutive_overrun() {
    // P2-2 regression: a resource with only CreateThread (no OnTick) must NOT decay -1
    // before its coroutine runs; 3 consecutive overrunning ticks (not 4) must quarantine it.
    let host = InMemoryHostApi::new();
    let cfg = LuaSandboxConfig {
        hard_budget_us: 1,
        ..LuaSandboxConfig::default()
    };
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, cfg);
    let (dir, bundle) = make_resource(
        "lua_coro_strikes_test",
        "coro-strikes",
        r#"
CreateThread(function()
    while true do
        GlobalState.steps = (GlobalState.steps or 0) + 1
        Wait(0)
    end
end)
"#,
    );
    rt.load_resource(&bundle, &host).unwrap();
    let mut quarantined_on_tick = None;
    for tick_num in 1..=6 {
        match rt.tick(50, &host) {
            Err(ScriptError::WatchdogTimeout { .. }) => {
                quarantined_on_tick = Some(tick_num);
                break;
            }
            Ok(()) => {}
            Err(other) => panic!("unexpected error on tick {tick_num}: {other}"),
        }
    }
    let _ = fs::remove_dir_all(dir);
    assert_eq!(
        quarantined_on_tick,
        Some(3),
        "expected quarantine on exact tick 3 (4 -> 8 -> 12; pre-coroutine decay would delay to tick 4)"
    );
}

#[test]
fn compat_fivem_pr107_additive_vehicle_helpers_work_on_pr101_handles() {
    use americasm_scripting::{LocalPlayerSnapshot, ScriptVehicle};
    let compat_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../resources/americasm-compat-fivem");
    let dir = std::env::temp_dir().join(format!(
        "cta_lua_test_compat_pr107_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("client")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"compat-pr107\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client/a.lua\", \"client/b.lua\", \"client/c.lua\", \"client/main.lua\"]\n",
    )
    .unwrap();
    for (from, to) in [
        ("shared/compat.lua", "client/a.lua"),
        ("client/compat.lua", "client/b.lua"),
        ("client/install.lua", "client/c.lua"),
    ] {
        fs::copy(compat_dir.join(from), dir.join(to)).unwrap();
    }
    fs::write(
        dir.join("client/main.lua"),
        r#"
exports("probe", function()
    local closest = GetClosestVehicle(12.0, 20.0, 3.0, 50.0, 0, 0)
    return {
        closest = closest,
        closestByVector = GetClosestVehicle(vector3(12.0, 20.0, 3.0), 50.0, 0, 70),
        nearByVector = IsAnyVehicleNearPoint(vector3(12.0, 20.0, 3.0), 5.0),
        nearYes = IsAnyVehicleNearPoint(12.0, 20.0, 3.0, 5.0),
        nearNo = IsAnyVehicleNearPoint(500.0, 500.0, 3.0, 5.0),
        isModel = IsVehicleModel(closest, 0x11223344),
        passengers = GetVehicleNumberOfPassengers(closest),
        typVeh = GetEntityType(closest),
        typPed = GetEntityType(7),
        poolPedLen = #GetGamePool("CPed"),
        ctrlVeh = NetworkHasControlOfEntity(closest),
        keyNonZero = (GetModelKey("mp_m_freemode_01") ~= 0),
        sitting = IsPedSittingInVehicle(7, closest),
        sittingAny = IsPedSittingInAnyVehicle(7),
    }
end)
"#,
    )
    .unwrap();

    let host = InMemoryHostApi::new();
    let positions = std::collections::BTreeMap::from([
        (PlayerId(7), [10.0, 20.0, 3.0]),
        (PlayerId(8), [11.0, 20.0, 3.0]),
    ]);
    host.set_player_snapshot(positions.clone());
    let snap = LocalPlayerSnapshot {
        player_id: PlayerId(7),
        pos: [10.0, 20.0, 3.0],
        in_vehicle: true,
        vehicles: vec![ScriptVehicle {
            net_id: 42,
            model: 0x1122_3344,
            pos: [10.0, 20.0, 3.0],
            heading: 0.0,
            speed: 5.0,
            occupants: vec![(0, PlayerId(7)), (1, PlayerId(8))],
            flags: None,
        }],
        ..LocalPlayerSnapshot::default()
    };
    host.set_local_player_snapshot(snap.clone());
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    rt.sync_host_cache(positions.into_iter().collect(), []);
    rt.sync_local_player_snapshot(snap);
    rt.load_resource(&ResourceBundle::load_from_dir(&dir).unwrap(), &host)
        .unwrap();
    let res = match rt
        .call_export("compat-pr107", "probe", vec![], &host)
        .unwrap()
    {
        ScriptValue::Map(m) => m,
        other => panic!("probe: {other:?}"),
    };
    let _ = fs::remove_dir_all(dir);

    assert_eq!(res.get("closest"), Some(&ScriptValue::Int(0x10_0000 + 42)));
    // FiveM scripts pass the coordinates as one vector.
    assert_eq!(
        res.get("closestByVector"),
        Some(&ScriptValue::Int(0x10_0000 + 42))
    );
    assert_eq!(res.get("nearByVector"), Some(&ScriptValue::Bool(true)));
    assert_eq!(res.get("nearYes"), Some(&ScriptValue::Bool(true)));
    assert_eq!(res.get("nearNo"), Some(&ScriptValue::Bool(false)));
    assert_eq!(res.get("isModel"), Some(&ScriptValue::Bool(true)));
    assert_eq!(res.get("passengers"), Some(&ScriptValue::Int(1)));
    assert_eq!(res.get("typVeh"), Some(&ScriptValue::Int(2)));
    assert_eq!(res.get("typPed"), Some(&ScriptValue::Int(1)));
    assert_eq!(res.get("poolPedLen"), Some(&ScriptValue::Int(2)));
    assert_eq!(res.get("ctrlVeh"), Some(&ScriptValue::Bool(true)));
    assert_eq!(res.get("keyNonZero"), Some(&ScriptValue::Bool(true)));
    assert_eq!(res.get("sitting"), Some(&ScriptValue::Bool(true)));
    assert_eq!(res.get("sittingAny"), Some(&ScriptValue::Bool(true)));
}

#[test]
fn p0_r3_1_host_metatables_are_protected_on_server_and_client() {
    for side in [ScriptSide::Server, ScriptSide::Client] {
        let host = InMemoryHostApi::new();
        let mut rt = LuaScriptRuntime::new(side, roomy_config());
        let dir = std::env::temp_dir().join(format!(
            "cta_p0_r3_1_{:?}_{}_{}",
            side,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let key = match side {
            ScriptSide::Server => "server",
            ScriptSide::Client => "client",
        };
        fs::write(
            dir.join("resource.toml"),
            format!("[resource]\nname = \"p0-r3-1\"\nversion = \"1.0.0\"\n[scripts]\n{key} = [\"main.lua\"]\n"),
        )
        .unwrap();
        fs::write(
            dir.join("main.lua"),
            r#"
assert(getmetatable(GlobalState) == "protected", "GlobalState metatable must be protected")
assert(getmetatable(exports) == "protected", "exports metatable must be protected")
assert(getmetatable(exports.anything) == "protected", "exports.<res> metatable must be protected")
assert(not pcall(setmetatable, GlobalState, {}), "GlobalState metatable must be immutable")
assert(not pcall(setmetatable, exports, {}), "exports metatable must be immutable")
assert(not pcall(setmetatable, exports.anything, {}), "exports.<res> metatable must be immutable")
assert(not pcall(function() getmetatable(GlobalState).__close = function() end end))
GlobalState.host_mts_sealed = true
"#,
        )
        .unwrap();
        let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
        rt.load_resource(&bundle, &host).unwrap();
        let _ = fs::remove_dir_all(dir);
        assert_eq!(
            host.get_state_bag(BagTarget::Global, "host_mts_sealed"),
            Some(BagValue::Bool(true))
        );
    }
}

#[test]
fn compat_fivem_named_natives_call_the_game_with_fivem_style_arguments() {
    use americasm_script_lua::{NativeArg, NativeResult};
    use americasm_scripting::{LocalPlayerSnapshot, ScriptVehicle};
    use std::sync::{Arc, Mutex};
    const PLAYER_PED_ID: u64 = 0x6471_F11F_F69D_8A77;
    const GET_VEHICLE_PED_IS_USING: u64 = 0xE5D1_5782_9F6B_52FE;
    const GET_GROUND_Z_AND_NORMAL: u64 = 0x9CE6_1954_D5D6_3565;
    const GET_FORCED_WEATHER: u64 = 0x0A2C_87B3_22A9_F541;
    const SET_PED_INTO_VEHICLE: u64 = 0x61E3_F9C2_08A4_F29D;
    const SMASH_VEHICLE_WINDOW: u64 = 0x6E20_D1C3_6CF3_23AE;
    const ADD_VEHICLE_CUSTOM_ITEM: u64 = 0xF8D9_720A_B963_3C40;
    const REMOVE_VEHICLE_CUSTOM_ITEM: u64 = 0xBAF4_5734_DD93_7C4E;
    const CUT_GAMEPLAY_CAM_TO_RELATIVE: u64 = 0x19A2_2EB7_9460_2C16;
    const GET_GAMEPLAY_CAM_RELATIVE_PITCH: u64 = 0x57FC_07D8_6655_2144;
    const IS_VEHICLE_TYRE_BURST: u64 = 0x0522_993D_5719_2214;
    const ADD_EXPLOSION: u64 = 0x6256_DACF_8290_A709;
    const GET_GAMEPLAY_CAM_COORD: u64 = 0xF467_A691_A6AC_DFDF;
    const GET_PETROL_CAPACITY_AND_LEVEL: u64 = 0x9D38_25FF_88C2_ACF0;
    const SET_PETROL_LEVEL_FRACTION: u64 = 0x27AF_2B2C_B362_AC7B;
    const SET_MIN_PETROL_LEVEL_FRACTION: u64 = 0x6B5A_E56C_DDA2_D72A;

    let compat_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../resources/americasm-compat-fivem");
    let dir = std::env::temp_dir().join(format!(
        "cta_lua_test_named_natives_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("client")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"named-natives\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client/a.lua\", \"client/b.lua\", \"client/c.lua\", \"client/d.lua\", \"client/main.lua\"]\n",
    )
    .unwrap();
    for (from, to) in [
        ("shared/compat.lua", "client/a.lua"),
        ("client/compat.lua", "client/b.lua"),
        ("client/natives_named.lua", "client/c.lua"),
        ("client/install.lua", "client/d.lua"),
    ] {
        fs::copy(compat_dir.join(from), dir.join(to)).unwrap();
    }
    fs::write(
        dir.join("client/main.lua"),
        r#"
exports("probe", function()
    local found, ground, normal = GetGroundZAndNormalFor_3dCoord(1.0, 2, 3.5)
    local w, h = GetForcedWeather()
    local sw, sh = GetActualScreenResolution()
    local aw, ah = GetActiveScreenResolution()
    local parked = Compat.VEHICLE_HANDLE_BASE + 88
    SetPedIntoVehicle(PlayerPedId(), parked, -1)
    SetPedIntoVehicle(9, parked, 0)
    SmashVehicleWindow(parked, 2)
    AddVehicleCustomItem(parked, 0x12345678)
    RemoveVehicleCustomItem(parked, 0x12345678)
    SetGameplayCamRelativeHeading(30)
    local camPitchDeg = GetGameplayCamRelativePitch()
    local burst = IsVehicleTyreBurst(GetVehiclePedIsIn(PlayerPedId(), false), 1, false)
    local strangerBurst = IsVehicleTyreBurst(999, 2, false)
    local nothing = AddExplosion(vector3(4.0, 5.0, 6.0), 2, 1, true, false, 0)
    local cam = GetGameplayCamCoord()
    local fuel = GetVehicleFuelLevel(parked)
    SetVehicleFuelLevel(parked, 40)
    SetVehicleFuelLevel(parked, 250)
    SetVehicleMinFuelLevel(parked, 100)
    local cap, level = GetVehiclePetrolCapacityAndLevel(parked)
    return {
        fuel = fuel, cap = cap, level = level,
        windowSize = sw == aw and sh == ah and sw > 0,
        camPitchDeg = camPitchDeg,
        found = found, groundZ = ground.z, normalZ = normal.z, w = w, h = h, burst = burst, strangerBurst = strangerBurst,
        nothingIsNil = nothing == nil, camZ = cam.z, camIsVector = type(cam) ~= "number",
        installed = Compat.NamedNativesInstalled,
        shimKept = GetEntityCoords == Compat.GetEntityCoordsVec,
    }
end)
"#,
    )
    .unwrap();

    let calls: Arc<Mutex<Vec<(u64, Vec<NativeArg>)>>> = Arc::default();
    let seen = Arc::clone(&calls);
    let rt_host: americasm_script_lua::NativeHost =
        Arc::new(move |hash, args: &[NativeArg], _want_str, _n| {
            seen.lock().unwrap().push((hash, args.to_vec()));
            let mut res = NativeResult::default();
            match hash {
                PLAYER_PED_ID => res.ret[..2].copy_from_slice(&[0x11, 0x22]),
                GET_VEHICLE_PED_IS_USING => res.ret[..2].copy_from_slice(&[0x33, 0x44]),
                GET_GROUND_Z_AND_NORMAL => {
                    res.ret[0] = 1;
                    res.outs = vec![
                        [0, u64::from(0.25f32.to_bits())],
                        [0, u64::from(0.75f32.to_bits())],
                    ];
                }
                GET_FORCED_WEATHER => res.outs = vec![[1920, 0], [1080, 0]],
                GET_GAMEPLAY_CAM_RELATIVE_PITCH => {
                    res.ret[0] = u64::from((-5.0f32).to_radians().to_bits());
                }
                IS_VEHICLE_TYRE_BURST => res.ret[0] = 1,
                GET_GAMEPLAY_CAM_COORD => {
                    res.ret[0] = u64::from(1.0f32.to_bits()) | (u64::from(2.0f32.to_bits()) << 32);
                    res.ret[1] = u64::from(9.5f32.to_bits());
                }
                // A 50 litre tank holding 12.5.
                GET_PETROL_CAPACITY_AND_LEVEL => {
                    res.outs = vec![
                        [u64::from(50.0f32.to_bits()), 0],
                        [u64::from(12.5f32.to_bits()), 0],
                    ];
                }
                _ => {}
            }
            Ok(res)
        });

    let host = InMemoryHostApi::new();
    let snap = LocalPlayerSnapshot {
        player_id: PlayerId(4),
        in_vehicle: true,
        vehicles: vec![ScriptVehicle {
            net_id: 77,
            model: 0x1234,
            pos: [0.0; 3],
            heading: 0.0,
            speed: 0.0,
            occupants: vec![(-1, PlayerId(4))],
            flags: None,
        }],
        ..LocalPlayerSnapshot::default()
    };
    host.set_local_player_snapshot(snap.clone());
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    rt.set_native_host(Some(rt_host), None, 1);
    rt.sync_local_player_snapshot(snap);
    // A parked car and another player's character the client shows.
    let mut handles = americasm_script_lua::EntityHandles::default();
    handles.vehicles.insert(88, [0x55, 0x66]);
    handles.peds.insert(9, [0x77, 0x88]);
    rt.set_entity_handles(handles);
    rt.load_resource(&ResourceBundle::load_from_dir(&dir).unwrap(), &host)
        .unwrap();
    rt.reset_native_tick_budget();
    let m = match rt
        .call_export("named-natives", "probe", vec![], &host)
        .unwrap()
    {
        ScriptValue::Map(m) => m,
        other => panic!("probe: {other:?}"),
    };
    let float = |k: &str| match m.get(k) {
        Some(ScriptValue::Float(f)) => *f,
        Some(ScriptValue::Int(n)) => *n as f64,
        other => panic!("{k}: {other:?}"),
    };
    let flag = |k: &str| m.get(k) == Some(&ScriptValue::Bool(true));
    // Out-parameters come back after the result, as FiveM returns them.
    assert!(flag("found"));
    assert_eq!((float("groundZ"), float("normalZ")), (0.25, 0.75));
    assert_eq!(
        (float("w"), float("h")),
        (1920.0, 1080.0),
        "a void native returns its outs"
    );
    assert!(flag("burst") && flag("strangerBurst"));
    assert!(
        flag("windowSize"),
        "the screen resolution is the game window's"
    );
    assert!(flag("nothingIsNil"), "a void native returns nothing");
    assert!(flag("camIsVector"));
    assert_eq!(float("camZ"), 9.5);
    assert!(
        float("installed") > 1500.0,
        "most named natives are installed"
    );
    assert!(flag("shimKept"), "hand-written shims keep their names");
    // Fuel is a percent of the whole tank for scripts; the raw native keeps the game's units.
    assert_eq!(float("fuel"), 25.0);
    assert_eq!((float("cap"), float("level")), (50.0, 12.5));

    let calls = calls.lock().unwrap();
    let args_of = |hash: u64| -> Vec<Vec<NativeArg>> {
        calls
            .iter()
            .filter(|(h, _)| *h == hash)
            .map(|(_, a)| a.clone())
            .collect()
    };
    // Three numbers become one vector; out-parameters are added by the wrapper.
    assert_eq!(
        args_of(GET_GROUND_Z_AND_NORMAL),
        vec![vec![
            NativeArg::Vector([1.0, 2.0, 3.5]),
            NativeArg::OutVector,
            NativeArg::OutVector
        ]]
    );
    assert_eq!(
        args_of(GET_FORCED_WEATHER),
        vec![vec![NativeArg::OutInt, NativeArg::OutInt]]
    );
    // Cars and characters the client shows become their game handles.
    assert_eq!(
        args_of(SET_PED_INTO_VEHICLE),
        vec![
            vec![
                NativeArg::Handle([0x11, 0x22]),
                NativeArg::Handle([0x55, 0x66]),
                NativeArg::Int(-1)
            ],
            vec![
                NativeArg::Handle([0x77, 0x88]),
                NativeArg::Handle([0x55, 0x66]),
                NativeArg::Int(0)
            ],
        ]
    );
    assert_eq!(
        args_of(SMASH_VEHICLE_WINDOW),
        vec![vec![NativeArg::Handle([0x55, 0x66]), NativeArg::Int(2)]]
    );
    let parked = NativeArg::Handle([0x55, 0x66]);
    assert_eq!(
        args_of(ADD_VEHICLE_CUSTOM_ITEM),
        vec![vec![
            parked.clone(),
            NativeArg::Int(0x1234_5678)
        ]]
    );
    assert_eq!(
        args_of(REMOVE_VEHICLE_CUSTOM_ITEM),
        vec![vec![
            parked.clone(),
            NativeArg::Int(0x1234_5678)
        ]]
    );
    assert_eq!(
        args_of(GET_PETROL_CAPACITY_AND_LEVEL)[0],
        vec![parked.clone(), NativeArg::OutFloat, NativeArg::OutFloat]
    );
    // The game rejects fractions above 1, so a percent over 100 fills the tank.
    assert_eq!(
        args_of(SET_PETROL_LEVEL_FRACTION),
        vec![
            vec![parked.clone(), NativeArg::Float(0.4)],
            vec![parked.clone(), NativeArg::Float(1.0)]
        ]
    );
    assert_eq!(
        args_of(SET_MIN_PETROL_LEVEL_FRACTION),
        vec![vec![parked, NativeArg::Float(1.0)]]
    );
    // The relative heading setter keeps the current pitch; the game takes radians.
    let cut = args_of(CUT_GAMEPLAY_CAM_TO_RELATIVE);
    let [NativeArg::Float(heading), NativeArg::Float(pitch)] = cut[0][..] else {
        panic!("cut args: {cut:?}");
    };
    assert!((heading - 30f32.to_radians()).abs() < 1e-5);
    assert!((pitch - (-5f32).to_radians()).abs() < 1e-5);
    // The getters answer in degrees, as scripts expect.
    assert!((float("camPitchDeg") + 5.0).abs() < 1e-3);
    // The local player's car number becomes the game's handle for it; a stranger's number is
    // passed as no entity.
    let tyre = args_of(IS_VEHICLE_TYRE_BURST);
    assert_eq!(
        tyre[0],
        vec![
            NativeArg::Handle([0x33, 0x44]),
            NativeArg::Int(1),
            NativeArg::Int(0)
        ]
    );
    assert_eq!(tyre[1][0], NativeArg::Handle([0, 0]));
    assert_eq!(
        args_of(GET_VEHICLE_PED_IS_USING)[0],
        vec![NativeArg::Handle([0x11, 0x22]), NativeArg::Int(0)]
    );
    // Integers given for float parameters are sent as floats.
    assert_eq!(
        args_of(ADD_EXPLOSION),
        vec![vec![
            NativeArg::Vector([4.0, 5.0, 6.0]),
            NativeArg::Int(2),
            NativeArg::Float(1.0),
            NativeArg::Int(1),
            NativeArg::Int(0),
            NativeArg::Float(0.0),
        ]]
    );
    drop(calls);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn compat_fivem_mumble_voice_targets_listening_and_talking() {
    use americasm_scripting::LocalPlayerSnapshot;
    let compat_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../resources/americasm-compat-fivem");
    let dir = std::env::temp_dir().join(format!(
        "cta_lua_test_mumble_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("client")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"voice-probe\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client/a.lua\", \"client/b.lua\", \"client/c.lua\", \"client/d.lua\", \"client/main.lua\"]\n",
    )
    .unwrap();
    for (from, to) in [
        ("shared/compat.lua", "client/a.lua"),
        ("client/compat.lua", "client/b.lua"),
        ("client/natives_named.lua", "client/c.lua"),
        ("client/install.lua", "client/d.lua"),
    ] {
        fs::copy(compat_dir.join(from), dir.join(to)).unwrap();
    }
    fs::write(
        dir.join("client/main.lua"),
        r#"
local radio = CreateAudioSubmix("Radio")
SetAudioSubmixEffectRadioFx(radio, 0)
local call = CreateAudioSubmix("Call")
exports("radioOn", function()
    MumbleSetVoiceTarget(1)
    MumbleClearVoiceTargetPlayers(1)
    MumbleAddVoiceTargetPlayerByServerId(1, 9)
    MumbleAddVoiceTargetPlayerByServerId(1, 12)
    MumbleAddVoiceTargetPlayerByServerId(1, 4) -- ourselves: ignored
    MumbleAddVoiceTargetChannel(1, 9)
    return true
end)
exports("radioOff", function()
    MumbleClearVoiceTargetPlayers(1)
    return true
end)
exports("listen", function()
    MumbleSetVolumeOverrideByServerId(9, 0.3)
    MumbleSetSubmixForServerId(9, radio)
    MumbleSetVolumeOverrideByServerId(12, 0.6)
    MumbleSetSubmixForServerId(12, call)
    MumbleSetVolumeOverrideByServerId(12, -1.0)
    return true
end)
exports("state", function()
    MumbleSetTalkerProximity(15.0)
    MumbleSetVoiceChannel(4)
    return {
        connected = MumbleIsConnected(),
        prox = MumbleGetTalkerProximity(),
        ownChannel = MumbleGetVoiceChannelFromServerId(4),
        meTalkingIsOne = MumbleIsPlayerTalking(4) == 1,
        meTalking = NetworkIsPlayerTalking(4),
        nineTalking = NetworkIsPlayerTalking(9),
        twelveTalking = MumbleIsPlayerTalking(12) and true or false,
        game = GetGameName(),
    }
end)
"#,
    )
    .unwrap();

    let host = InMemoryHostApi::new();
    let snap = LocalPlayerSnapshot {
        player_id: PlayerId(4),
        ..LocalPlayerSnapshot::default()
    };
    host.set_local_player_snapshot(snap.clone());
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    rt.sync_local_player_snapshot(snap);
    rt.load_resource(&ResourceBundle::load_from_dir(&dir).unwrap(), &host)
        .unwrap();
    let _ = host.drain_outbound_events();
    let call = |rt: &mut LuaScriptRuntime, name: &str| {
        rt.call_export("voice-probe", name, vec![], &host).unwrap()
    };
    let targets_sent = |host: &InMemoryHostApi| -> Vec<Vec<ScriptValue>> {
        host.drain_outbound_events()
            .into_iter()
            .filter_map(|e| match e {
                OutboundEvent::Server { name, args, .. } if name == "__americasm:voice:targets" => {
                    Some(args)
                }
                _ => None,
            })
            .collect()
    };

    // A radio press: one list after the script finishes, without ourselves; sent only on change.
    call(&mut rt, "radioOn");
    rt.tick(16, &host).unwrap();
    assert_eq!(
        targets_sent(&host),
        vec![vec![ScriptValue::Array(vec![
            ScriptValue::Int(9),
            ScriptValue::Int(12)
        ])]]
    );
    call(&mut rt, "radioOn");
    rt.tick(16, &host).unwrap();
    assert!(
        targets_sent(&host).is_empty(),
        "same list is not sent again"
    );
    call(&mut rt, "radioOff");
    rt.tick(16, &host).unwrap();
    let off = targets_sent(&host);
    assert_eq!(off.len(), 1);
    assert!(
        matches!(&off[0][..], [ScriptValue::Array(a)] if a.is_empty())
            || matches!(&off[0][..], [ScriptValue::Map(m)] if m.is_empty()),
        "{off:?}"
    );

    // Volume overrides become direct listening; the radio submix adds the radio filter.
    call(&mut rt, "listen");
    let listens: Vec<Vec<ScriptValue>> = host
        .drain_outbound_events()
        .into_iter()
        .filter_map(|e| match e {
            OutboundEvent::Local { name, args, .. } if name == "__americasm:voice:listen" => {
                Some(args)
            }
            _ => None,
        })
        .collect();
    let f = |v: f64| ScriptValue::Float(v);
    assert_eq!(
        listens,
        vec![
            vec![ScriptValue::Int(9), f(0.3), ScriptValue::Bool(false)],
            vec![ScriptValue::Int(9), f(0.3), ScriptValue::Bool(true)],
            vec![ScriptValue::Int(12), f(0.6), ScriptValue::Bool(false)],
            vec![ScriptValue::Int(12), f(0.6), ScriptValue::Bool(false)],
            vec![ScriptValue::Int(12), f(-1.0), ScriptValue::Bool(false)],
        ]
    );

    // Talking comes from the client's events.
    for (name, args) in [
        (
            "__americasm:voice:talking",
            vec![ScriptValue::Array(vec![ScriptValue::Int(9)])],
        ),
        ("cta:voice:txState", vec![ScriptValue::Bool(true)]),
    ] {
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
    let m = match call(&mut rt, "state") {
        ScriptValue::Map(m) => m,
        other => panic!("{other:?}"),
    };
    let flag = |k: &str| m.get(k) == Some(&ScriptValue::Bool(true));
    assert!(flag("connected"));
    assert_eq!(m.get("prox"), Some(&ScriptValue::Float(15.0)));
    assert_eq!(m.get("ownChannel"), Some(&ScriptValue::Int(4)));
    assert!(flag("meTalkingIsOne") && flag("meTalking") && flag("nineTalking"));
    assert!(!flag("twelveTalking"));
    assert_eq!(m.get("game"), Some(&ScriptValue::Str("gta6".into())));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn server_scripts_see_who_sits_in_which_car() {
    use americasm_scripting::ScriptVehicle;

    let dir = std::env::temp_dir().join(format!(
        "cta_lua_server_seats_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("server")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"seats\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\"]\n",
    )
    .unwrap();
    fs::write(
        dir.join("server/main.lua"),
        r#"
exports("probe", function()
    local car, seat = GetPlayerVehicle(3)
    local walkerCar = GetPlayerVehicle(5)
    local st = GetVehicleState(7)
    return {
        driving = IsPlayerInVehicle(3), walking = IsPlayerInVehicle(5),
        drivingById = IsPlayerInVehicle("3"), carById = (GetPlayerVehicle("3")),
        car = car, seat = seat, walkerCar = walkerCar,
        driver = st and st.occupants[0], known = #GetKnownVehicles(),
    }
end)
"#,
    )
    .unwrap();

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.sync_world_vehicles(vec![
        ScriptVehicle {
            net_id: 7,
            model: 0x1234,
            occupants: vec![(0, PlayerId(3))],
            ..ScriptVehicle::default()
        },
        ScriptVehicle {
            net_id: 8,
            ..ScriptVehicle::default()
        },
    ]);
    rt.load_resource(&ResourceBundle::load_from_dir(&dir).unwrap(), &host)
        .unwrap();
    let m = match rt.call_export("seats", "probe", vec![], &host).unwrap() {
        ScriptValue::Map(m) => m,
        other => panic!("probe: {other:?}"),
    };
    let get = |k: &str| m.get(k).cloned().unwrap_or(ScriptValue::Null);
    assert_eq!(get("driving"), ScriptValue::Bool(true));
    assert_eq!(get("walking"), ScriptValue::Bool(false));
    // FiveM-style scripts pass the ids GetPlayers gives them, which are strings.
    assert_eq!(get("drivingById"), ScriptValue::Bool(true));
    assert_eq!(get("carById"), ScriptValue::Int(7));
    assert_eq!((get("car"), get("seat")), (ScriptValue::Int(7), ScriptValue::Int(0)));
    assert_eq!(get("walkerCar"), ScriptValue::Int(0));
    assert_eq!(get("driver"), ScriptValue::Int(3));
    assert_eq!(get("known"), ScriptValue::Int(2));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn vehicle_state_reports_lights_indicators_engine_and_seatbelt() {
    use americasm_proto::vehicle_flags as f;
    use americasm_scripting::ScriptVehicle;

    let (dir, bundle) = make_resource(
        "dash_state",
        "dash",
        r#"
exports("probe", function()
    local a, b = GetVehicleState(7), GetVehicleState(8)
    return {
        lights = a.lights, left = a.indicators.left, right = a.indicators.right,
        engine = a.engine_on,
        bLights = b.lights == nil, bInd = b.indicators == nil, bEngine = b.engine_on == nil,
        gear = a.gear == nil,
        belt3 = GetPlayerSeatbelt(3), belt4 = GetPlayerSeatbelt(4),
    }
end)
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.sync_world_vehicles(vec![
        ScriptVehicle {
            net_id: 7,
            flags: Some(f::HEADLIGHTS | f::HIGHBEAMS | f::INDICATOR_RIGHT | f::ENGINE_ON),
            ..ScriptVehicle::default()
        },
        ScriptVehicle {
            net_id: 8,
            ..ScriptVehicle::default()
        },
    ]);
    rt.sync_host_cache(
        std::collections::HashMap::new(),
        [(
            BagTarget::Player(PlayerId(3)),
            "player:custom:seatbelt".to_owned(),
            BagValue::Bool(true),
        )],
    );
    rt.load_resource(&bundle, &host).unwrap();
    let m = match rt.call_export("dash", "probe", vec![], &host).unwrap() {
        ScriptValue::Map(m) => m,
        other => panic!("probe: {other:?}"),
    };
    let get = |k: &str| m.get(k).cloned().unwrap_or(ScriptValue::Null);
    assert_eq!(get("lights"), ScriptValue::Int(2));
    assert_eq!(get("left"), ScriptValue::Bool(false));
    assert_eq!(get("right"), ScriptValue::Bool(true));
    assert_eq!(get("engine"), ScriptValue::Bool(true));
    // A car known only from a player's report has none of them.
    for k in ["bLights", "bInd", "bEngine", "gear"] {
        assert_eq!(get(k), ScriptValue::Bool(true), "{k}");
    }
    assert_eq!(get("belt3"), ScriptValue::Bool(true));
    assert_eq!(get("belt4"), ScriptValue::Bool(false));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn get_story_switch_reads_the_servers_switches_by_name() {
    let (dir, bundle) = make_resource(
        "story_switch_read",
        "story-switch",
        r#"
AddEventHandler("story:check", function()
    GlobalState.wheel_off = GetStorySwitch("disable_native_weapon_wheel")
    GlobalState.phone_off = GetStorySwitch("disable_native_phone")
    GlobalState.unknown_nil = (GetStorySwitch("no_such_switch") == nil)
end)
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();

    let switches = americasm_proto::SpDisableSwitches {
        disable_native_weapon_wheel: true,
        ..americasm_proto::SpDisableSwitches::default()
    };
    rt.sync_host_cache(
        std::collections::HashMap::new(),
        [(
            BagTarget::Global,
            americasm_proto::STORY_SWITCHES_BAG_KEY.to_owned(),
            BagValue::Str(switches.to_bits()),
        )],
    );
    rt.dispatch_event(
        &ScriptEvent {
            name: "story:check".to_owned(),
            source: None,
            args: vec![],
        },
        &host,
    )
    .unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "wheel_off"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "phone_off"),
        Some(BagValue::Bool(false))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "unknown_nil"),
        Some(BagValue::Bool(true))
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn slow_300ms_db_write_and_cross_resource_export_complete_within_watchdog() {
    use americasm_scripting::{DbBridge, DbRow, DbValue, KvpBridge, KvpValue};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::Duration;

    struct SlowDb {
        delay: Duration,
        tx_count: AtomicUsize,
        exec_count: AtomicUsize,
    }

    impl DbBridge for SlowDb {
        fn query(&self, _: &str, _: &str, _: &[DbValue]) -> Result<Vec<DbRow>, String> {
            Ok(Vec::new())
        }

        fn execute(&self, _: &str, _: &str, _: &[DbValue]) -> Result<u64, String> {
            std::thread::sleep(self.delay);
            self.exec_count.fetch_add(1, Ordering::Relaxed);
            Ok(1)
        }

        fn execute_transaction(
            &self,
            _: &str,
            steps: Vec<(String, Vec<DbValue>, bool)>,
        ) -> Result<Vec<(u64, i64)>, String> {
            std::thread::sleep(self.delay);
            self.tx_count.fetch_add(1, Ordering::Relaxed);
            Ok(vec![(1, 0); steps.len()])
        }
    }

    struct SlowKvp {
        delay: Duration,
        writes: AtomicUsize,
    }

    impl KvpBridge for SlowKvp {
        fn get_kvp(&self, _: &str, _: &str) -> Result<Option<KvpValue>, ScriptError> {
            Ok(None)
        }

        fn set_kvp(&self, _: &str, _: &str, _: KvpValue) -> Result<(), ScriptError> {
            std::thread::sleep(self.delay);
            self.writes.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn delete_kvp(&self, _: &str, _: &str) -> Result<bool, ScriptError> {
            Ok(true)
        }

        fn list_kvp_keys(&self, _: &str, _: &str) -> Result<Vec<String>, ScriptError> {
            Ok(Vec::new())
        }
    }

    let db = Arc::new(SlowDb {
        delay: Duration::from_millis(300),
        tx_count: AtomicUsize::new(0),
        exec_count: AtomicUsize::new(0),
    });
    let kvp = Arc::new(SlowKvp {
        delay: Duration::from_millis(150),
        writes: AtomicUsize::new(0),
    });

    let (core_dir, core_bundle) = make_resource(
        "slow_db_watchdog_core",
        "asx-core-sim",
        r#"
exports("MoveMoney", function()
    local ok = MySqlTransaction({
        { "UPDATE asx_characters SET cash = cash - ? WHERE id = ?", { 50, 1 } },
        { "UPDATE asx_characters SET bank = bank + ? WHERE id = ?", { 50, 1 } },
    })
    if not ok then
        return "tx_failed"
    end
    return "committed"
end)
"#,
    );
    let (bank_dir, bank_bundle) = make_resource(
        "slow_db_watchdog_bank",
        "asx-bank-sim",
        r#"
RegisterServerCallback("bank:deposit", function(_src)
    local res = exports["asx-core-sim"]:MoveMoney()
    SetResourceKvp("last_tx", res)
    return res
end)

RegisterServerCallback("bank:write_then_spin", function(_src)
    MySqlExecute("UPDATE asx_characters SET bank = bank + ? WHERE id = ?", { 1, 1 })
    while true do end
end)
"#,
    );

    let host = InMemoryHostApi::new();
    host.set_db_bridge(Some(db.clone()));
    host.set_kvp_bridge(Some(kvp.clone()));

    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        LuaSandboxConfig {
            warn_budget_us: 2_000,
            hard_budget_us: 20_000,
            ..Default::default()
        },
    );
    rt.set_db_bridge(Some(db.clone()));
    rt.set_kvp_bridge(Some(kvp.clone()));
    rt.load_resource(&core_bundle, &host).unwrap();
    rt.load_resource(&bank_bundle, &host).unwrap();

    // 1. Slow 300 ms MySQL transaction across a cross-resource export + 150 ms KVP write
    //    must complete cleanly without tripping either VM's 20 ms CPU watchdog.
    let (ok, val) = rt
        .dispatch_server_callback(PlayerId(1), 1, "bank:deposit", vec![], &host)
        .unwrap();
    assert!(ok, "slow DB + export callback failed: {val:?}");
    assert_eq!(val, ScriptValue::Str("committed".to_owned()));
    assert_eq!(db.tx_count.load(Ordering::Relaxed), 1);
    assert_eq!(kvp.writes.load(Ordering::Relaxed), 1);
    assert!(!rt.is_quarantined("asx-core-sim"));
    assert!(!rt.is_quarantined("asx-bank-sim"));

    // 2. A busy loop right after a 300 ms slow DB write must STILL be caught promptly
    //    (no leftover I/O credit leaking into Lua CPU).
    let started = std::time::Instant::now();
    let (ok_spin, val_spin) = rt
        .dispatch_server_callback(PlayerId(1), 2, "bank:write_then_spin", vec![], &host)
        .unwrap();
    let total_ms = started.elapsed().as_millis();
    assert!(!ok_spin, "busy loop after slow DB write must be aborted");
    assert_eq!(
        val_spin,
        ScriptValue::Str("server callback watchdog timeout".to_owned())
    );
    assert_eq!(db.exec_count.load(Ordering::Relaxed), 1);
    // 300 ms DB write + 20 ms CPU watchdog: must not spin for seconds.
    assert!(
        total_ms < 550,
        "busy loop after slow DB write ran too long ({total_ms} ms)"
    );

    let _ = fs::remove_dir_all(&core_dir);
    let _ = fs::remove_dir_all(&bank_dir);
}

#[test]
fn pure_busy_loop_still_trips_watchdog_after_io_credit_fix() {
    let (dir, bundle) = make_resource(
        "pure_busy_loop_watchdog",
        "spin-mod",
        r#"
RegisterServerCallback("spin:now", function(_src)
    local x = 0
    while true do
        x = x + 1
    end
end)
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        LuaSandboxConfig {
            warn_budget_us: 500,
            hard_budget_us: 10_000,
            ..Default::default()
        },
    );
    rt.load_resource(&bundle, &host).unwrap();

    let started = std::time::Instant::now();
    let (ok, val) = rt
        .dispatch_server_callback(PlayerId(1), 1, "spin:now", vec![], &host)
        .unwrap();
    let elapsed_ms = started.elapsed().as_millis();
    assert!(!ok, "pure busy loop must be aborted by watchdog");
    assert_eq!(
        val,
        ScriptValue::Str("server callback watchdog timeout".to_owned())
    );
    assert!(
        elapsed_ms < 250,
        "pure busy loop took too long to abort ({elapsed_ms} ms)"
    );

    // Tight cross-resource loop calling a callee that burns a little CPU per call must still trip
    // the caller's watchdog once the per-arm export credit cap is exhausted. The callee stays far
    // below its own 2 ms budget so a loaded machine cannot trip the callee instead.
    let (callee_dir, callee_bundle) = make_resource(
        "slow_export_callee_wd",
        "slow-callee",
        r#"
exports("burn", function()
    local s = 0
    for i = 1, 2000 do
        s = s + i
    end
    return s
end)
"#,
    );
    let (caller_dir, caller_bundle) = make_resource(
        "slow_export_caller_wd",
        "loop-caller",
        r#"
RegisterServerCallback("loop:exports", function(_src)
    while true do
        exports["slow-callee"]:burn()
    end
end)
"#,
    );
    let mut rt2 = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    rt2.load_resource(&callee_bundle, &host).unwrap();
    rt2.load_resource(&caller_bundle, &host).unwrap();

    let started2 = std::time::Instant::now();
    let (ok2, val2) = rt2
        .dispatch_server_callback(PlayerId(1), 2, "loop:exports", vec![], &host)
        .unwrap();
    let elapsed2_ms = started2.elapsed().as_millis();
    assert!(!ok2, "infinite export loop must be aborted by watchdog");
    assert_eq!(
        val2,
        ScriptValue::Str("server callback watchdog timeout".to_owned())
    );
    assert!(
        elapsed2_ms < 250,
        "infinite export loop took too long to abort ({elapsed2_ms} ms)"
    );

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&callee_dir);
    let _ = fs::remove_dir_all(&caller_dir);
}

#[test]
fn perform_http_request_callback_form_gets_status_body_and_headers() {
    use americasm_scripting::{HttpBridge, HttpResponse};
    use std::sync::{Arc, Mutex};

    type Done = Box<dyn FnOnce(HttpResponse) + Send>;
    #[derive(Default)]
    struct MockFetch {
        pending: Mutex<Vec<(String, String, Vec<(String, String)>, Done)>>,
    }
    impl HttpBridge for MockFetch {
        fn perform_request(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &[(String, String)],
        ) -> Result<String, String> {
            Ok("queued".to_owned())
        }
        fn request(
            &self,
            _resource: &str,
            url: &str,
            method: &str,
            _body: &str,
            headers: &[(String, String)],
            done: Done,
        ) -> Result<(), String> {
            if url.contains("blocked") {
                return Err("SSRF blocked".to_owned());
            }
            self.pending.lock().unwrap().push((
                url.to_owned(),
                method.to_owned(),
                headers.to_vec(),
                done,
            ));
            Ok(())
        }
    }

    let mock = Arc::new(MockFetch::default());
    let (dir, bundle) = make_resource(
        "http_cb",
        "core-link",
        r#"
AddEventHandler("test:fetch", function()
    local id, err = PerformHttpRequest("http://127.0.0.1:3000/api", function(status, body, headers, errorData)
        GlobalState.cb_status = status
        GlobalState.cb_body = body
        GlobalState.cb_header = headers["X-Core"]
        GlobalState.cb_err = errorData or "none"
    end, "POST", '{"a":1}', { Authorization = "Bearer t" })
    GlobalState.req_id = id
    local id2, err2 = PerformHttpRequest("http://blocked/", function() end)
    GlobalState.blocked = (id2 == nil and err2 == "SSRF blocked")
    -- The old queued form still works and returns (ok, message).
    local ok, msg = PerformHttpRequest("https://hooks.example.com/x", "POST", "{}")
    GlobalState.legacy = ok and msg == "queued"
end)
"#,
    );
    let host = InMemoryHostApi::new();
    host.set_http_bridge(Some(mock.clone()));
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();
    rt.tick(25, &host).unwrap();
    rt.dispatch_event(
        &ScriptEvent {
            name: "test:fetch".to_owned(),
            source: None,
            args: vec![],
        },
        &host,
    )
    .unwrap();
    assert_eq!(host.get_state_bag(BagTarget::Global, "blocked"), Some(BagValue::Bool(true)));
    assert_eq!(host.get_state_bag(BagTarget::Global, "legacy"), Some(BagValue::Bool(true)));
    let (url, method, headers, done) = mock.pending.lock().unwrap().pop().unwrap();
    assert_eq!((url.as_str(), method.as_str()), ("http://127.0.0.1:3000/api", "POST"));
    assert_eq!(headers, vec![("Authorization".to_owned(), "Bearer t".to_owned())]);
    // Nothing runs until the answer arrives and the next tick delivers it.
    rt.tick(25, &host).unwrap();
    assert_eq!(host.get_state_bag(BagTarget::Global, "cb_status"), None);
    done(HttpResponse {
        status: 200,
        body: b"{\"ok\":true}".to_vec(),
        headers: vec![("X-Core".to_owned(), "1".to_owned())],
        error: None,
    });
    rt.tick(25, &host).unwrap();
    assert_eq!(host.get_state_bag(BagTarget::Global, "cb_status"), Some(BagValue::Int(200)));
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "cb_body"),
        Some(BagValue::Str("{\"ok\":true}".to_owned()))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "cb_header"),
        Some(BagValue::Str("1".to_owned()))
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "cb_err"),
        Some(BagValue::Str("none".to_owned()))
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn websocket_bindings_deliver_events_and_close_on_stop() {
    use americasm_scripting::{WebSocketBridge, WebSocketEvent};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct MockWs {
        log: Mutex<Vec<String>>,
        events: Mutex<Vec<(String, WebSocketEvent)>>,
    }
    impl WebSocketBridge for MockWs {
        fn connect(&self, resource: &str, url: &str, h: &[(String, String)]) -> Result<u64, String> {
            self.log.lock().unwrap().push(format!("connect {resource} {url} {}", h.len()));
            Ok(7)
        }
        fn send(&self, _: &str, id: u64, data: &[u8], binary: bool) -> Result<(), String> {
            self.log.lock().unwrap().push(format!(
                "send {id} {} {binary}",
                String::from_utf8_lossy(data)
            ));
            Ok(())
        }
        fn close(&self, _: &str, id: u64, code: u16, reason: &str) -> Result<(), String> {
            self.log.lock().unwrap().push(format!("close {id} {code} {reason}"));
            Ok(())
        }
        fn close_resource(&self, resource: &str) {
            self.log.lock().unwrap().push(format!("close_resource {resource}"));
        }
        fn drain_events(&self, max: usize) -> Vec<(String, WebSocketEvent)> {
            let mut e = self.events.lock().unwrap();
            let n = e.len().min(max);
            e.drain(..n).collect()
        }
    }

    let mock = Arc::new(MockWs::default());
    let (dir, bundle) = make_resource(
        "ws",
        "core-ws",
        r#"
local sock = WebSocketConnect("wss://core.example.com/live", { Authorization = "Bearer t" })
GlobalState.ws_id = sock
AddEventHandler("onWebSocketOpen", function(id)
    GlobalState.opened = id
    WebSocketSend(id, "hello")
end)
AddEventHandler("onWebSocketMessage", function(id, data, isBinary)
    GlobalState.msg = data
    GlobalState.bin = isBinary
    local ok, err = WebSocketSend(id, "\255\254", false)
    GlobalState.bad_text = (not ok) and err ~= nil
    WebSocketClose(id, 1000, "done")
end)
AddEventHandler("onWebSocketClose", function(id, code, reason)
    GlobalState.closed = code
    GlobalState.reason = reason
end)
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.set_websocket_bridge(Some(mock.clone()));
    rt.load_resource(&bundle, &host).unwrap();
    assert_eq!(host.get_state_bag(BagTarget::Global, "ws_id"), Some(BagValue::Int(7)));
    mock.events.lock().unwrap().extend([
        ("core-ws".to_owned(), WebSocketEvent::Open { id: 7 }),
        (
            "core-ws".to_owned(),
            WebSocketEvent::Message { id: 7, data: b"{\"x\":1}".to_vec(), binary: false },
        ),
        ("core-ws".to_owned(), WebSocketEvent::Close { id: 7, code: 1000, reason: "bye".to_owned() }),
        ("gone-resource".to_owned(), WebSocketEvent::Open { id: 9 }),
    ]);
    rt.tick(25, &host).unwrap();
    assert_eq!(host.get_state_bag(BagTarget::Global, "opened"), Some(BagValue::Int(7)));
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "msg"),
        Some(BagValue::Str("{\"x\":1}".to_owned()))
    );
    assert_eq!(host.get_state_bag(BagTarget::Global, "bin"), Some(BagValue::Bool(false)));
    assert_eq!(host.get_state_bag(BagTarget::Global, "bad_text"), Some(BagValue::Bool(true)));
    assert_eq!(host.get_state_bag(BagTarget::Global, "closed"), Some(BagValue::Int(1000)));
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "reason"),
        Some(BagValue::Str("bye".to_owned()))
    );
    rt.unload_resource_with_host("core-ws", &host).unwrap();
    let log = mock.log.lock().unwrap().clone();
    assert_eq!(
        log,
        vec![
            "connect core-ws wss://core.example.com/live 1",
            "send 7 hello false",
            "close 7 1000 done",
            "close_resource core-ws",
        ]
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn websocket_connect_is_refused_without_a_bridge() {
    let (dir, bundle) = make_resource(
        "ws_off",
        "core-ws-off",
        r#"
local id, err = WebSocketConnect("wss://core.example.com/")
GlobalState.ws_off = (id == nil and string.find(err, "disabled") ~= nil)
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();
    assert_eq!(host.get_state_bag(BagTarget::Global, "ws_off"), Some(BagValue::Bool(true)));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn client_discord_presence_natives_queue_presence_changes() {
    use americasm_scripting::{ClientWorldOp, DiscordPresenceOp as Op};

    let root = std::env::temp_dir().join(format!(
        "americasm_lua_discord_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let res_dir = root.join("discord-rpc");
    fs::create_dir_all(res_dir.join("client")).unwrap();
    fs::write(
        res_dir.join("resource.toml"),
        "[resource]\napi_version = 2\nname = \"discord-rpc\"\nversion = \"1.0.0\"\n\n[scripts]\nclient = [\"client/main.lua\"]\n",
    )
    .unwrap();
    fs::write(
        res_dir.join("client/main.lua"),
        r#"
GlobalState.app = SetDiscordAppId(1181000000000000001)
GlobalState.bad_app = SetDiscordAppId("YourApplicationIDHere")
SetRichPresence("Jake Miller" .. " [" .. 12 .. "]")
SetDiscordRichPresenceAsset('LargeIcon')
SetDiscordRichPresenceAssetText('Coastal Roleplay')
SetDiscordRichPresenceAssetSmall('badge')
SetDiscordRichPresenceAssetSmallText('Police')
SetDiscordRichPresenceAction(0, "Join", "other://connect/203.0.113.9:30120")
GlobalState.bad_button = SetDiscordRichPresenceAction(2, "Nope", "https://example.com")
"#,
    )
    .unwrap();

    let bundle = ResourceBundle::load_from_dir(&res_dir).unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    rt.load_resource(&bundle, &host).unwrap();

    assert_eq!(host.get_state_bag(BagTarget::Global, "app"), Some(BagValue::Bool(true)));
    assert_eq!(host.get_state_bag(BagTarget::Global, "bad_app"), Some(BagValue::Bool(false)));
    assert_eq!(host.get_state_bag(BagTarget::Global, "bad_button"), Some(BagValue::Bool(false)));
    let ops: Vec<Op> = host
        .drain_client_world_ops()
        .into_iter()
        .filter_map(|op| match op {
            ClientWorldOp::DiscordPresence(op) => Some(op),
            _ => None,
        })
        .collect();
    assert_eq!(
        ops,
        vec![
            Op::AppId("1181000000000000001".into()),
            Op::Text("Jake Miller [12]".into()),
            Op::LargeImage("LargeIcon".into()),
            Op::LargeText("Coastal Roleplay".into()),
            Op::SmallImage("badge".into()),
            Op::SmallText("Police".into()),
            Op::Button {
                index: 0,
                label: "Join".into(),
                url: "other://connect/203.0.113.9:30120".into(),
            },
        ]
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn runtime_errors_name_file_and_line_with_a_hint() {
    let (dir, bundle) = make_resource(
        "errhint",
        "err-hint",
        "local veh = nil\nlocal x = 1\nprint(veh.plate)\n",
    );
    let host = InMemoryHostApi::default();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    let err = rt.load_resource(&bundle, &host).unwrap_err().to_string();
    assert!(err.contains("err-hint/server/main.lua:3:"), "{err}");
    assert!(err.contains("Hint: a value used here is nil"), "{err}");
    let _ = fs::remove_dir_all(dir);
}

/// The client gearbox functions find a car by network ID or by native handle, answer nil for
/// anything else, and pass only whole gear numbers and bounded, non-zero ratios to the game.
#[test]
fn client_gearbox_functions_take_net_ids_and_handles_and_check_values() {
    use americasm_script_lua::{GearboxState, VehicleGearboxHost};
    use std::sync::{Arc, Mutex};

    const CAR: [u64; 2] = [0x55, 0x66];
    struct FakeGearbox(Mutex<Vec<String>>);
    impl VehicleGearboxHost for FakeGearbox {
        fn read(&self, v: [u64; 2]) -> Option<GearboxState> {
            (v == CAR).then(|| GearboxState {
                gear: 2,
                next_gear: 3,
                high_gear: 5,
                ratios: vec![-3.5, 3.3, 2.1, 1.4, 1.0, 0.8],
            })
        }
        fn set_gear(&self, v: [u64; 2], gear: u32) -> bool {
            self.0.lock().unwrap().push(format!("gear {gear}"));
            v == CAR
        }
        fn set_current_gear(&self, v: [u64; 2], gear: u32) -> bool {
            self.0.lock().unwrap().push(format!("current {gear}"));
            v == CAR
        }
        fn set_next_gear(&self, v: [u64; 2], gear: u32) -> bool {
            self.0.lock().unwrap().push(format!("next {gear}"));
            v == CAR
        }
        fn set_high_gear(&self, v: [u64; 2], gear: u32) -> bool {
            self.0.lock().unwrap().push(format!("high {gear}"));
            v == CAR
        }
        fn set_gear_ratio(&self, v: [u64; 2], gear: u32, ratio: f32) -> bool {
            self.0.lock().unwrap().push(format!("ratio {gear} {ratio}"));
            v == CAR
        }
    }

    let dir = std::env::temp_dir().join(format!(
        "cta_lua_test_gearbox_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("client")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"gearbox\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client/main.lua\"]\n",
    )
    .unwrap();
    fs::write(
        dir.join("client/main.lua"),
        r#"
exports("probe", function()
    local h = GetVehicleNativeHandle(88)
    return {
        byNet = GetVehicleGear(88), byHandle = GetVehicleGear(h), high = GetVehicleHighGear(88),
        reverse = GetVehicleGearRatio(h, 0), top = GetVehicleGearRatio(88, 5),
        pastTop = GetVehicleGearRatio(88, 6) == nil,
        unknownIsNil = GetVehicleGear(99) == nil, textIsNil = GetVehicleGear("88") == nil,
        setGear = SetVehicleGear(88, 3), fraction = SetVehicleGear(88, 1.5),
        negative = SetVehicleGear(88, -1), setHigh = SetVehicleHighGear(h, 4),
        setRatio = SetVehicleGearRatio(88, 1, 4), zero = SetVehicleGearRatio(88, 1, 0),
        huge = SetVehicleGearRatio(88, 1, 1000), other = SetVehicleGear(99, 1),
        nextGear = GetVehicleNextGear(88), dash = GetVehicleDashboardCurrentGear(h),
        setCurrent = SetVehicleCurrentGear(88, 4), setNext = SetVehicleNextGear(h, 5),
        nextFraction = SetVehicleNextGear(88, 0.5), noNext = GetVehicleNextGear(99) == nil,
    }
end)
"#,
    )
    .unwrap();

    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    let fake = Arc::new(FakeGearbox(Mutex::new(Vec::new())));
    rt.set_gearbox_host(Some(fake.clone()));
    let mut handles = americasm_script_lua::EntityHandles::default();
    handles.vehicles.insert(88, CAR);
    rt.set_entity_handles(handles);
    rt.load_resource(&ResourceBundle::load_from_dir(&dir).unwrap(), &host)
        .unwrap();
    let m = match rt.call_export("gearbox", "probe", vec![], &host).unwrap() {
        ScriptValue::Map(m) => m,
        other => panic!("probe: {other:?}"),
    };
    let num = |k: &str| match m.get(k) {
        Some(ScriptValue::Float(f)) => *f,
        Some(ScriptValue::Int(n)) => *n as f64,
        other => panic!("{k}: {other:?}"),
    };
    let flag = |k: &str| match m.get(k) {
        Some(ScriptValue::Bool(b)) => *b,
        other => panic!("{k}: {other:?}"),
    };
    assert_eq!((num("byNet"), num("byHandle"), num("high")), (2.0, 2.0, 5.0));
    assert_eq!((num("reverse"), num("top")), (-3.5, f64::from(0.8f32)));
    assert!(flag("pastTop") && flag("unknownIsNil") && flag("textIsNil"));
    assert!(flag("setGear") && flag("setHigh") && flag("setRatio"));
    assert!(!flag("fraction") && !flag("negative") && !flag("zero") && !flag("huge"));
    assert!(!flag("other"), "a car the client does not know");
    assert_eq!((num("nextGear"), num("dash")), (3.0, 2.0));
    assert!(flag("setCurrent") && flag("setNext") && !flag("nextFraction") && flag("noNext"));
    assert_eq!(
        *fake.0.lock().unwrap(),
        ["gear 3", "high 4", "ratio 1 4", "current 4", "next 5"],
        "only checked values reach the game"
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn player_language_is_the_client_system_tag_or_english() {
    let dir = std::env::temp_dir().join(format!(
        "cta_lua_test_language_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("lua")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"language\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"lua/client.lua\"]\nserver = [\"lua/server.lua\"]\n",
    )
    .unwrap();
    let script = r#"
exports("probe", function()
    if GetPlayerLanguage == nil then return "absent" end
    return GetPlayerLanguage()
end)
"#;
    fs::write(dir.join("lua/server.lua"), script).unwrap();
    fs::write(
        dir.join("lua/client.lua"),
        script,
    )
    .unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    let host = InMemoryHostApi::new();
    let probe = |rt: &mut LuaScriptRuntime| match rt
        .call_export("language", "probe", vec![], &host)
        .unwrap()
    {
        ScriptValue::Str(s) => s,
        other => panic!("probe: {other:?}"),
    };

    let mut client = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    client.load_resource(&bundle, &host).unwrap();
    assert_eq!(probe(&mut client), "en-US", "nothing read yet");
    client.set_player_language(Some("pl-PL"));
    assert_eq!(probe(&mut client), "pl-PL");
    client.set_player_language(Some("pt_br"));
    assert_eq!(probe(&mut client), "pt-BR", "normalized");
    client.set_player_language(Some("not a tag"));
    assert_eq!(probe(&mut client), "en-US", "a bad tag falls back");
    client.set_player_language(None);
    assert_eq!(probe(&mut client), "en-US");

    let mut server = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    server.set_player_language(Some("pl-PL"));
    server.load_resource(&bundle, &host).unwrap();
    assert_eq!(probe(&mut server), "absent", "client only");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn player_armour_reads_the_worn_pieces_and_sets_only_with_armor_worn() {
    let dir = std::env::temp_dir().join(format!(
        "cta_lua_test_armour_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("lua")).unwrap();
    fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"armour\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"lua/client.lua\"]\nserver = [\"lua/server.lua\"]\n",
    )
    .unwrap();
    fs::write(
        dir.join("lua/server.lua"),
        "exports('probe', function() return GetPlayerArmour == nil and SetPlayerArmour == nil end)\n",
    )
    .unwrap();
    fs::write(
        dir.join("lua/client.lua"),
        r#"
exports("get", function() return GetPlayerArmour() end)
exports("set", function(v) return SetPlayerArmour(v) end)
"#,
    )
    .unwrap();
    let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
    let host = InMemoryHostApi::new();

    let mut server = LuaScriptRuntime::new(ScriptSide::Server, roomy_config());
    server.load_resource(&bundle, &host).unwrap();
    assert_eq!(
        server
            .call_export("armour", "probe", vec![], &host)
            .unwrap(),
        ScriptValue::Bool(true),
        "client only"
    );

    let mut client = LuaScriptRuntime::new(ScriptSide::Client, roomy_config());
    client.load_resource(&bundle, &host).unwrap();
    let get =
        |rt: &mut LuaScriptRuntime| match rt.call_export("armour", "get", vec![], &host).unwrap() {
            ScriptValue::Float(n) => n,
            ScriptValue::Int(i) => i as f64,
            other => panic!("get: {other:?}"),
        };
    let set = |rt: &mut LuaScriptRuntime, v: f64| {
        rt.call_export("armour", "set", vec![ScriptValue::Float(v)], &host)
            .unwrap()
    };
    let _ = host.drain_client_world_ops();
    assert_eq!(get(&mut client), 0.0, "no armor worn");
    assert_eq!(
        set(&mut client, 50.0),
        ScriptValue::Bool(false),
        "nothing to fill"
    );
    assert!(host.drain_client_world_ops().is_empty());

    client.sync_local_armour(Some(40.0));
    assert_eq!(get(&mut client), 40.0);
    assert_eq!(set(&mut client, 250.0), ScriptValue::Bool(true));
    assert_eq!(get(&mut client), 100.0, "clamped and seen at once");
    let ops = host.drain_client_world_ops();
    assert!(
        matches!(ops.as_slice(), [americasm_scripting::ClientWorldOp::SetArmour { value }] if *value == 100.0),
        "{ops:?}"
    );
    let _ = fs::remove_dir_all(dir);
}
