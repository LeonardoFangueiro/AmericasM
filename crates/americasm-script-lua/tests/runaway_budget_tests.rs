//! A resource step that runs longer than 15 ms but stays inside a widened hard budget is not a
//! runaway. Embedders widen the budget for debug builds and shared CI runners, where the OS can
//! take the CPU away for 15-25 ms in the middle of a short step; such a step used to quarantine
//! the resource anyway (the `r09_failed_migration_...` harness test failed at random on CI).

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use americasm_proto::PlayerId;
use americasm_resources::ResourceBundle;
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_scripting::{InMemoryHostApi, ScriptEvent, ScriptRuntime, ScriptSide, ScriptValue};

const NAME: &str = "slow-step";

fn make_resource(tag: &str) -> (PathBuf, ResourceBundle) {
    let dir = std::env::temp_dir().join(format!(
        "americasm_runaway_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let res_dir = dir.join(NAME);
    fs::create_dir_all(res_dir.join("server")).unwrap();
    fs::write(
        res_dir.join("resource.toml"),
        format!(
            "[resource]\napi_version = 2\nname = \"{NAME}\"\nversion = \"1.0.0\"\n\n[scripts]\nserver = [\"server/main.lua\"]\n"
        ),
    )
    .unwrap();
    fs::write(
        res_dir.join("server/main.lua"),
        r#"
local function spin(n)
    local x = 0
    for i = 1, n do
        x = x + i
    end
    return x
end

local threadSpin = nil

-- Runs `n` iterations inside the event handler (used to size `n` from the test).
RegisterNetEvent("test:spin", function(n)
    spin(n)
end)
RegisterNetEvent("test:arm", function(n)
    threadSpin = n
end)

CreateThread(function()
    while true do
        if threadSpin then
            local n = threadSpin
            threadSpin = nil
            spin(n)
        end
        Wait(0)
    end
end)
"#,
    )
    .unwrap();
    let bundle = ResourceBundle::load_from_dir(&res_dir).unwrap();
    (dir, bundle)
}

fn event(name: &str, args: Vec<ScriptValue>) -> ScriptEvent {
    ScriptEvent {
        name: name.to_owned(),
        source: Some(PlayerId(1)),
        args,
    }
}

/// Runs the spin `SAMPLES` times and returns the shortest wall-clock time. A scheduler pause
/// can only add time to a sample, never remove it, so the minimum is the closest we get to the
/// real cost of `n` iterations on a shared runner.
fn spin_time(rt: &mut LuaScriptRuntime, host: &InMemoryHostApi, n: i64) -> Duration {
    const SAMPLES: usize = 5;
    (0..SAMPLES)
        .map(|_| {
            let started = Instant::now();
            rt.dispatch_event(&event("test:spin", vec![ScriptValue::Int(n)]), host)
                .unwrap();
            started.elapsed()
        })
        .min()
        .unwrap()
}

/// Finds a loop length whose run takes at least `target` (and well under the 250 ms budget).
/// Sizing uses the minimum of several samples, so one descheduled calibration run cannot pick a
/// loop that is really shorter than `target`.
fn size_spin(rt: &mut LuaScriptRuntime, host: &InMemoryHostApi, target: Duration) -> i64 {
    let mut n: i64 = 50_000;
    loop {
        let took = spin_time(rt, host, n);
        if took >= target || n >= 400_000_000 {
            assert!(took < Duration::from_millis(150), "spin sized at {took:?}");
            return n;
        }
        let scale = (target.as_secs_f64() / took.as_secs_f64().max(1e-4)).clamp(1.2, 4.0);
        n = ((n as f64) * scale) as i64;
    }
}

#[test]
fn a_thread_step_over_15_ms_inside_a_wide_budget_is_not_a_runaway() {
    let (dir, bundle) = make_resource("thread");
    let host = InMemoryHostApi::new();
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        LuaSandboxConfig {
            hard_budget_us: 250_000,
            ..LuaSandboxConfig::default()
        },
    );
    rt.load_resource(&bundle, &host).unwrap();
    rt.tick(50, &host).unwrap();

    let n = size_spin(&mut rt, &host, Duration::from_millis(30));
    rt.dispatch_event(&event("test:arm", vec![ScriptValue::Int(n)]), &host)
        .unwrap();
    let started = Instant::now();
    let res = rt.tick(50, &host);
    let took = started.elapsed();
    assert!(
        took >= Duration::from_millis(15),
        "the step must run over 15 ms for this test to mean anything (took {took:?})"
    );
    res.unwrap_or_else(|e| panic!("a {took:?} step inside a 250 ms budget was stopped: {e:?}"));
    assert!(!rt.is_quarantined(NAME));

    // The thread is still alive: it runs the next armed step too.
    rt.dispatch_event(&event("test:arm", vec![ScriptValue::Int(1)]), &host)
        .unwrap();
    rt.tick(50, &host).unwrap();
    assert!(!rt.is_quarantined(NAME));
    let _ = fs::remove_dir_all(&dir);
}
