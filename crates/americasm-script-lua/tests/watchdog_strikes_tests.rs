//! Regression tests for the rolling 60 s 3-strike watchdog window (`T-006`).
//!
//! Per-call hard watchdog aborts stay enforced on every single call so a runaway loop can never
//! hang the host, while quarantine requires 3 strikes inside a rolling 60 s window so a single
//! CPU-contention hiccup cannot permanently kill a live resource.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use americasm_proto::{BagTarget, BagValue, PlayerId};
use americasm_resources::ResourceBundle;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_script_lua::{
    DEFAULT_WATCHDOG_STRIKE_LIMIT, DEFAULT_WATCHDOG_STRIKE_WINDOW_SECS, LuaScriptRuntime,
};
use americasm_scripting::{
    InMemoryHostApi, ScriptError, ScriptEvent, ScriptHostApi, ScriptRuntime, ScriptSide,
    ScriptValue,
};

fn make_temp_resource(
    tag: &str,
    name: &str,
    side: ScriptSide,
    lua_src: &str,
) -> (PathBuf, ResourceBundle) {
    let dir = std::env::temp_dir().join(format!(
        "americasm_t006_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let res_dir = dir.join(name);
    let (sub, key) = match side {
        ScriptSide::Server => ("server", "server"),
        ScriptSide::Client => ("client", "client"),
    };
    fs::create_dir_all(res_dir.join(sub)).unwrap();
    fs::write(
        res_dir.join("resource.toml"),
        format!(
            "[resource]\napi_version = 2\nname = \"{name}\"\nversion = \"1.0.0\"\n\n[capabilities]\nnui = true\n\n[scripts]\n{key} = [\"{sub}/main.lua\"]\n"
        ),
    )
    .unwrap();
    fs::write(res_dir.join(format!("{sub}/main.lua")), lua_src).unwrap();
    let bundle = ResourceBundle::load_from_dir(&res_dir).unwrap();
    (dir, bundle)
}

#[test]
fn single_server_callback_watchdog_trip_does_not_quarantine_and_next_call_succeeds() {
    let (dir, bundle) = make_temp_resource(
        "cb_single_trip",
        "cb-single-trip",
        ScriptSide::Server,
        r#"
RegisterServerCallback("asx:chars", function(src, spin)
    if spin then
        while true do end
    end
    return { ok = true, src = src }
end)
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        LuaSandboxConfig {
            hard_budget_us: 50_000,
            warn_budget_us: 25_000,
            ..LuaSandboxConfig::default()
        },
    );
    rt.load_resource(&bundle, &host).unwrap();

    // First call trips the hard watchdog: call MUST be aborted cleanly, NOT quarantined.
    let (ok1, val1) = rt
        .dispatch_server_callback(
            PlayerId(1),
            1,
            "asx:chars",
            vec![ScriptValue::Bool(true)],
            &host,
        )
        .unwrap();
    assert!(!ok1, "runaway callback must abort");
    assert_eq!(
        val1,
        ScriptValue::Str("server callback watchdog timeout".to_owned())
    );
    assert!(
        !rt.is_quarantined("cb-single-trip"),
        "a single watchdog trip must NOT quarantine the resource"
    );
    assert_eq!(rt.watchdog_strike_count("cb-single-trip"), 1);

    // Next call MUST still succeed cleanly on the same live resource!
    let (ok2, val2) = rt
        .dispatch_server_callback(
            PlayerId(1),
            2,
            "asx:chars",
            vec![ScriptValue::Bool(false)],
            &host,
        )
        .unwrap();
    assert!(ok2, "next callback call must succeed, got: {val2:?}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn infinite_loop_aborts_at_hard_budget_on_every_call_and_quarantines_on_third_strike() {
    let (dir, bundle) = make_temp_resource(
        "loop_abort_3_strikes",
        "loop-abort-3",
        ScriptSide::Server,
        r#"
local healthy_calls = 0
RegisterNetEvent("test:work", function(spin)
    if spin then
        while true do end
    end
    healthy_calls = healthy_calls + 1
    GlobalState.healthy_calls = healthy_calls
end)
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        LuaSandboxConfig {
            hard_budget_us: 50_000,
            warn_budget_us: 25_000,
            ..LuaSandboxConfig::default()
        },
    );
    rt.load_resource(&bundle, &host).unwrap();

    let spin_ev = ScriptEvent {
        name: "test:work".to_owned(),
        source: Some(PlayerId(7)),
        args: vec![ScriptValue::Bool(true)],
    };
    let ok_ev = ScriptEvent {
        name: "test:work".to_owned(),
        source: Some(PlayerId(7)),
        args: vec![ScriptValue::Bool(false)],
    };

    // Strikes 1 and 2: each infinite loop aborts quickly at hard budget, resource stays alive.
    for strike in 1..=2 {
        let started = Instant::now();
        let err = rt
            .dispatch_event(&spin_ev, &host)
            .expect_err("infinite loop must abort on every call");
        let elapsed = started.elapsed();
        assert!(
            matches!(err, ScriptError::WatchdogTimeout { .. }),
            "strike {strike}: unexpected error {err:?}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "strike {strike}: infinite loop hung for {elapsed:?}"
        );
        assert!(
            !rt.is_quarantined("loop-abort-3"),
            "strike {strike} must NOT quarantine yet"
        );
        assert_eq!(rt.watchdog_strike_count("loop-abort-3"), strike as usize);
        // Healthy call immediately after strike still runs!
        rt.dispatch_event(&ok_ev, &host).unwrap();
        assert_eq!(
            host.get_state_bag(BagTarget::Global, "healthy_calls"),
            Some(BagValue::Int(strike))
        );
    }

    // Strike 3 within 60 s: still aborts quickly AND quarantines the resource.
    let started = Instant::now();
    let err3 = rt
        .dispatch_event(&spin_ev, &host)
        .expect_err("3rd infinite loop must still abort");
    assert!(matches!(err3, ScriptError::WatchdogTimeout { .. }));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(
        rt.is_quarantined("loop-abort-3"),
        "3rd strike within 60 s MUST quarantine the resource"
    );

    // After quarantine, subsequent calls do not run the dead resource.
    rt.dispatch_event(&ok_ev, &host).unwrap();
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "healthy_calls"),
        Some(BagValue::Int(2))
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn two_trips_then_quiet_window_over_60s_does_not_quarantine_and_rolling_window_slides() {
    assert_eq!(DEFAULT_WATCHDOG_STRIKE_LIMIT, 3);
    assert_eq!(DEFAULT_WATCHDOG_STRIKE_WINDOW_SECS, 60);

    let (dir, bundle) = make_temp_resource(
        "rolling_clock",
        "rolling-clock",
        ScriptSide::Server,
        r#"
RegisterServerCallback("work:op", function(_src, spin)
    if spin then
        while true do end
    end
    return "ok"
end)
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        LuaSandboxConfig {
            hard_budget_us: 50_000,
            warn_budget_us: 25_000,
            ..LuaSandboxConfig::default()
        },
    );

    let base = Instant::now();
    let offset_secs = Arc::new(AtomicU64::new(0));
    let clock_offset = Arc::clone(&offset_secs);
    rt.set_watchdog_clock(Arc::new(move || {
        base + Duration::from_secs(clock_offset.load(Ordering::Relaxed))
    }));
    rt.load_resource(&bundle, &host).unwrap();

    // Trip #1 at t = 0s -> 1/3 strikes, NOT quarantined.
    let (ok, _) = rt
        .dispatch_server_callback(PlayerId(1), 1, "work:op", vec![ScriptValue::Bool(true)], &host)
        .unwrap();
    assert!(!ok);
    assert!(!rt.is_quarantined("rolling-clock"));
    assert_eq!(rt.watchdog_strike_count("rolling-clock"), 1);

    // Trip #2 at t = 30s -> 2/3 strikes, NOT quarantined.
    offset_secs.store(30, Ordering::Relaxed);
    let (ok, _) = rt
        .dispatch_server_callback(PlayerId(1), 2, "work:op", vec![ScriptValue::Bool(true)], &host)
        .unwrap();
    assert!(!ok);
    assert!(!rt.is_quarantined("rolling-clock"));
    assert_eq!(rt.watchdog_strike_count("rolling-clock"), 2);

    // Quiet window > 60s after Trip #2 (t = 91s): both earlier strikes expired.
    offset_secs.store(91, Ordering::Relaxed);
    assert_eq!(rt.watchdog_strike_count("rolling-clock"), 0);

    // Trip #3 at t = 91s -> pruned to 1/3, NOT quarantined!
    let (ok, _) = rt
        .dispatch_server_callback(PlayerId(1), 3, "work:op", vec![ScriptValue::Bool(true)], &host)
        .unwrap();
    assert!(!ok);
    assert!(
        !rt.is_quarantined("rolling-clock"),
        "2 trips followed by >60s quiet window must not quarantine on next trip"
    );
    assert_eq!(rt.watchdog_strike_count("rolling-clock"), 1);

    // Healthy call works cleanly.
    let (ok, val) = rt
        .dispatch_server_callback(
            PlayerId(1),
            4,
            "work:op",
            vec![ScriptValue::Bool(false)],
            &host,
        )
        .unwrap();
    assert!(ok);
    assert_eq!(val, ScriptValue::Str("ok".to_owned()));

    // Sliding window check: t = 141s (50s after t = 91s) -> 2/3.
    offset_secs.store(141, Ordering::Relaxed);
    let (ok, _) = rt
        .dispatch_server_callback(PlayerId(1), 5, "work:op", vec![ScriptValue::Bool(true)], &host)
        .unwrap();
    assert!(!ok);
    assert!(!rt.is_quarantined("rolling-clock"));
    assert_eq!(rt.watchdog_strike_count("rolling-clock"), 2);

    // At t = 156s: strike at t = 91s is 65s old (pruned), strike at t = 141s is 15s old (kept).
    // New trip at t = 156s brings active count to 2/3, still NOT quarantined.
    offset_secs.store(156, Ordering::Relaxed);
    let (ok, _) = rt
        .dispatch_server_callback(PlayerId(1), 6, "work:op", vec![ScriptValue::Bool(true)], &host)
        .unwrap();
    assert!(!ok);
    assert!(!rt.is_quarantined("rolling-clock"));
    assert_eq!(rt.watchdog_strike_count("rolling-clock"), 2);

    // At t = 161s: strikes at 141s, 156s, and 161s are all inside 60s -> 3/3 QUARANTINED!
    offset_secs.store(161, Ordering::Relaxed);
    let (ok, _) = rt
        .dispatch_server_callback(PlayerId(1), 7, "work:op", vec![ScriptValue::Bool(true)], &host)
        .unwrap();
    assert!(!ok);
    assert!(
        rt.is_quarantined("rolling-clock"),
        "3 strikes within rolling 60 s window must quarantine"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn exports_commands_state_bags_and_nui_callbacks_all_use_rolling_3_strike_window() {
    // 1. Server resource combining export + command + state bag watcher:
    //    strikes accumulate across entry points within 60 s and do NOT kill on trip 1 or 2.
    let (srv_dir, srv_bundle) = make_temp_resource(
        "multi_entry_srv",
        "multi-entry-srv",
        ScriptSide::Server,
        r#"
exports("compute", function(spin)
    if spin then
        while true do end
    end
    return 42
end)

RegisterCommand("slowcmd", function(_src, args)
    if args[1] == "spin" then
        while true do end
    end
    GlobalState.cmd_ok = true
end, false)

AddStateBagChangeHandler("trigger", "global", function(_bag, _key, val)
    if val == "spin" then
        while true do end
    end
    GlobalState.bag_ok = true
end)
"#,
    );
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        LuaSandboxConfig {
            hard_budget_us: 50_000,
            warn_budget_us: 25_000,
            ..LuaSandboxConfig::default()
        },
    );
    rt.load_resource(&srv_bundle, &host).unwrap();

    // Strike 1 via export -> aborted, NOT quarantined, next export succeeds.
    let err1 = rt
        .call_export(
            "multi-entry-srv",
            "compute",
            vec![ScriptValue::Bool(true)],
            &host,
        )
        .expect_err("slow export must abort");
    assert!(matches!(err1, ScriptError::WatchdogTimeout { .. }));
    assert!(!rt.is_quarantined("multi-entry-srv"));
    assert_eq!(rt.watchdog_strike_count("multi-entry-srv"), 1);
    let ok_val = rt
        .call_export(
            "multi-entry-srv",
            "compute",
            vec![ScriptValue::Bool(false)],
            &host,
        )
        .unwrap();
    assert_eq!(ok_val, ScriptValue::Int(42));

    // Strike 2 via command -> aborted, NOT quarantined, next command succeeds.
    let err2 = rt
        .dispatch_command_checked(
            PlayerId(1),
            false,
            "slowcmd",
            &["spin".to_owned()],
            "/slowcmd spin",
            &host,
        )
        .expect_err("slow command must abort");
    assert!(matches!(err2, ScriptError::WatchdogTimeout { .. }));
    assert!(!rt.is_quarantined("multi-entry-srv"));
    assert_eq!(rt.watchdog_strike_count("multi-entry-srv"), 2);
    assert!(
        rt.dispatch_command_checked(PlayerId(1), false, "slowcmd", &[], "/slowcmd", &host)
            .unwrap()
    );
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "cmd_ok"),
        Some(BagValue::Bool(true))
    );

    // Strike 3 via state-bag watcher -> aborted AND quarantined!
    rt.sync_host_cache(
        HashMap::new(),
        vec![(
            BagTarget::Global,
            "trigger".to_owned(),
            BagValue::Str("spin".to_owned()),
        )],
    );
    let err3 = rt
        .dispatch_state_bag_changes(&host)
        .expect_err("slow state-bag watcher must abort");
    assert!(matches!(err3, ScriptError::WatchdogTimeout { .. }));
    assert!(
        rt.is_quarantined("multi-entry-srv"),
        "3rd strike across export + command + state-bag watcher must quarantine"
    );

    // 2. Client NUI callback + RPC callback waiter: single trip does NOT kill resource.
    let (cli_dir, cli_bundle) = make_temp_resource(
        "multi_entry_cli",
        "multi-entry-cli",
        ScriptSide::Client,
        r#"
RegisterNUICallback("ui:work", function(data, cb)
    if data.spin then
        while true do end
    end
    cb({ ok = true })
end)
"#,
    );
    let cli_host = InMemoryHostApi::new();
    let mut cli_rt = LuaScriptRuntime::new(
        ScriptSide::Client,
        LuaSandboxConfig {
            hard_budget_us: 50_000,
            warn_budget_us: 25_000,
            ..LuaSandboxConfig::default()
        },
    );
    cli_rt.load_resource(&cli_bundle, &cli_host).unwrap();

    // Strike 1 on NUI callback -> aborts, NOT quarantined, next NUI callback succeeds.
    let (ok1, reply1) = cli_rt
        .dispatch_nui_callback(Some("multi-entry-cli"), "ui:work", r#"{"spin":true}"#, &cli_host)
        .unwrap();
    assert!(!ok1);
    assert!(reply1.contains("watchdog_timeout"));
    assert!(!cli_rt.is_quarantined("multi-entry-cli"));

    let (ok_good, reply_good) = cli_rt
        .dispatch_nui_callback(Some("multi-entry-cli"), "ui:work", r#"{"spin":false}"#, &cli_host)
        .unwrap();
    assert!(ok_good, "NUI callback must still work after 1 trip: {reply_good}");

    // Strikes 2 & 3 quarantine the client resource.
    let (ok2, _) = cli_rt
        .dispatch_nui_callback(Some("multi-entry-cli"), "ui:work", r#"{"spin":true}"#, &cli_host)
        .unwrap();
    assert!(!ok2);
    assert!(!cli_rt.is_quarantined("multi-entry-cli"));

    let (ok3, _) = cli_rt
        .dispatch_nui_callback(Some("multi-entry-cli"), "ui:work", r#"{"spin":true}"#, &cli_host)
        .unwrap();
    assert!(!ok3);
    assert!(cli_rt.is_quarantined("multi-entry-cli"));

    let _ = fs::remove_dir_all(&srv_dir);
    let _ = fs::remove_dir_all(&cli_dir);
}
