//! `Wait(0)` loops under a per-tick Lua budget: a loop runs to its end, a one-off slow host call
//! does not stop it, and a resource that keeps overrunning is still quarantined.
//!
//! The budget is wall time, so the numbers are sized for a shared machine: the budget is 50 ms
//! (a healthy tick takes well under 1 ms), and a slow host call takes 150 ms, three times the
//! budget. A scheduling pause would have to be 50 ms long to fail a healthy tick.

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use americasm_proto::{BagTarget, BagValue};
use americasm_resources::ResourceBundle;
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_scripting::{InMemoryHostApi, ScriptHostApi, ScriptRuntime, ScriptSide};

const LOOP: &str = r#"
CreateThread(function()
    for i = 1, 200 do
        GetGroundZAt(10.0, 20.0)
        GlobalState.loops = i
        Wait(0)
    end
    GlobalState.done = true
end)
"#;

/// Runs [`LOOP`] for up to 220 ticks; the host's ground probe (`GetGroundZAt`) takes 150 ms, well
/// over the budget, on the calls `slow` picks. One run at a time: the budget is wall time, and
/// another test's spins would count against it.
fn run(slow: fn(usize) -> bool, tag: &str) -> (InMemoryHostApi, LuaScriptRuntime) {
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _turn = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = std::env::temp_dir().join(format!(
        "americasm_wait_loop_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let res_dir = dir.join("loop");
    fs::create_dir_all(res_dir.join("client")).unwrap();
    fs::write(
        res_dir.join("resource.toml"),
        "[resource]\nname = \"loop\"\nversion = \"1.0.0\"\n\n[scripts]\nclient = [\"client/main.lua\"]\n",
    )
    .unwrap();
    fs::write(res_dir.join("client/main.lua"), LOOP).unwrap();
    let bundle = ResourceBundle::load_from_dir(&res_dir).unwrap();
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Client,
        LuaSandboxConfig {
            warn_budget_us: 25_000,
            hard_budget_us: 50_000,
            ..LuaSandboxConfig::default()
        },
    );
    let calls = AtomicUsize::new(0);
    rt.set_ground_probe(Some(Arc::new(move |_, _| {
        if slow(calls.fetch_add(1, Ordering::Relaxed)) {
            let until = Instant::now() + Duration::from_millis(150);
            while Instant::now() < until {
                std::hint::spin_loop();
            }
        }
        Some(0.0)
    })));
    rt.load_resource(&bundle, &host).unwrap();
    for _ in 0..220 {
        let _ = rt.tick(50, &host);
        if rt.is_quarantined("loop") {
            break;
        }
    }
    let _ = fs::remove_dir_all(&dir);
    (host, rt)
}

#[test]
fn a_wait_0_loop_runs_200_ticks_to_its_end() {
    let (host, rt) = run(|_| false, "plain");
    assert!(!rt.is_quarantined("loop"));
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "done"),
        Some(BagValue::Bool(true))
    );
}

#[test]
fn one_slow_host_call_does_not_stop_the_loop() {
    // Two spikes far apart, as an OS preemption or a slow frame would cause.
    let (host, rt) = run(|n| n == 1 || n == 100, "spike");
    assert!(!rt.is_quarantined("loop"), "{:?}", rt.metrics("loop"));
    assert_eq!(
        host.get_state_bag(BagTarget::Global, "done"),
        Some(BagValue::Bool(true))
    );
}

#[test]
fn a_loop_that_keeps_overrunning_is_still_quarantined() {
    let (host, rt) = run(|_| true, "slow");
    assert!(rt.is_quarantined("loop"));
    let loops = match host.get_state_bag(BagTarget::Global, "loops") {
        Some(BagValue::Int(n)) => n,
        other => panic!("{other:?}"),
    };
    assert!(
        loops < 10,
        "quarantined after a few overrunning ticks, ran {loops}"
    );
}
