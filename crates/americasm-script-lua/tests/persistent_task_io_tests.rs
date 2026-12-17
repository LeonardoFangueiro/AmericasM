//! Scheduling, acknowledging or cancelling a persistent task writes to the scheduler's SQLite
//! store. That time is I/O, like the other database natives, and must not count against the
//! script's CPU budget: on a slow disk a resource that schedules a task while loading went over
//! the 20 ms load budget and failed to start (`f12_and_f13_...` failed on the Windows CI runner).

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use americasm_proto::{BagTarget, BagValue};
use americasm_resources::ResourceBundle;
use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_script_lua::{LuaScriptRuntime, MAX_DB_CALLS_PER_TURN};
use americasm_scripting::{
    InMemoryHostApi, JobInspectionView, PersistentJob, PersistentScheduler, PersistentTaskBridge,
    ScheduleJobRequest, ScriptError, ScriptRuntime, ScriptSide, ScriptValue,
};

/// An in-memory scheduler whose writes take as long as a slow disk.
struct SlowStore {
    inner: Mutex<PersistentScheduler>,
    write_delay: Duration,
}

impl PersistentTaskBridge for SlowStore {
    fn now_utc_ms(&self) -> u64 {
        1_000
    }

    fn schedule_job(&self, req: ScheduleJobRequest) -> Result<PersistentJob, ScriptError> {
        std::thread::sleep(self.write_delay);
        self.inner.lock().unwrap().schedule_job(req, 1_000)
    }

    fn ack_job(
        &self,
        _owner_resource: &str,
        _dispatch_id: u64,
        _ok: bool,
        _error_msg: Option<&str>,
    ) -> Result<bool, ScriptError> {
        std::thread::sleep(self.write_delay);
        Ok(false)
    }

    fn cancel_job(
        &self,
        owner_resource: &str,
        job_name: &str,
        reason: &str,
    ) -> Result<bool, ScriptError> {
        std::thread::sleep(self.write_delay);
        self.inner
            .lock()
            .unwrap()
            .cancel_job(owner_resource, job_name, reason, 1_000)
    }

    fn get_job(
        &self,
        owner_resource: &str,
        job_name: &str,
    ) -> Result<Option<JobInspectionView>, ScriptError> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .get_job_view(owner_resource, job_name))
    }

    fn list_jobs(&self, owner_resource: &str) -> Result<Vec<JobInspectionView>, ScriptError> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .list_jobs_for_resource(owner_resource))
    }

    fn purge_resource_jobs(&self, _owner_resource: &str) -> usize {
        0
    }
}

fn make_resource(lua_src: &str) -> (PathBuf, ResourceBundle) {
    let dir = std::env::temp_dir().join(format!(
        "americasm_task_io_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let res_dir = dir.join("task-io");
    fs::create_dir_all(&res_dir).unwrap();
    fs::write(
        res_dir.join("resource.toml"),
        "[resource]\napi_version = 2\nname = \"task-io\"\nversion = \"1.0.0\"\n\n[scripts]\nserver = [\"main.lua\"]\n",
    )
    .unwrap();
    fs::write(res_dir.join("main.lua"), lua_src).unwrap();
    let bundle = ResourceBundle::load_from_dir(&res_dir).unwrap();
    (dir, bundle)
}

#[test]
fn slow_task_store_writes_do_not_count_as_script_cpu() {
    // Each write takes 60 ms: three times the default 20 ms load budget and thirty times the
    // 2 ms budget of an export call.
    let (dir, bundle) = make_resource(
        r#"
SchedulePersistentTask("io.boot_job", { kind = "one_time", run_at_utc_ms = 80000 }, "runJob", { ok = true })
exports("runJob", function(_) return true end)
exports("cancelBoot", function() return CancelPersistentTask("io.boot_job", "test") end)
exports("ackNothing", function() return AckPersistentTask(1, true) end)
"#,
    );
    let host = InMemoryHostApi::new();
    host.set_persistent_task_bridge(Some(Arc::new(SlowStore {
        inner: Mutex::new(PersistentScheduler::new()),
        write_delay: Duration::from_millis(60),
    })));
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    rt.load_resource(&bundle, &host)
        .expect("a slow task store write while loading must not trip the load budget");
    rt.call_export("task-io", "cancelBoot", vec![], &host)
        .expect("a slow cancel must not trip the export budget");
    rt.call_export("task-io", "ackNothing", vec![], &host)
        .expect("a slow ack must not trip the export budget");
    assert!(!rt.is_quarantined("task-io"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_loop_of_task_store_writes_is_capped_like_db_calls() {
    // The I/O credit is only safe because the calls are capped per turn: a loop of writes must
    // stop at the DB call budget instead of stalling the tick while the watchdog sees no CPU.
    let (dir, bundle) = make_resource(
        r#"
exports("runJob", function(_) return true end)
exports("loop", function(n)
    local ok = 0
    for i = 1, n do
        if pcall(SchedulePersistentTask, "io.loop_job", { kind = "one_time", run_at_utc_ms = 80000 }, "runJob", { i = i }) then
            ok = ok + 1
        end
    end
    return ok
end)
"#,
    );
    let host = InMemoryHostApi::new();
    host.set_persistent_task_bridge(Some(Arc::new(SlowStore {
        inner: Mutex::new(PersistentScheduler::new()),
        write_delay: Duration::from_millis(5),
    })));
    // A wide CPU budget: the refused calls still cost a little Lua and parsing each, and this
    // test is about the call cap, not the CPU watchdog.
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        LuaSandboxConfig {
            hard_budget_us: 200_000,
            ..LuaSandboxConfig::default()
        },
    );
    rt.load_resource(&bundle, &host).unwrap();
    let started = std::time::Instant::now();
    let done = rt
        .call_export("task-io", "loop", vec![ScriptValue::Int(200)], &host)
        .unwrap();
    assert_eq!(done, ScriptValue::Int(MAX_DB_CALLS_PER_TURN as i64));
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "200 writes of 5 ms must not all run in one call ({:?})",
        started.elapsed()
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_state_bag_listener_gets_a_fresh_task_write_budget() {
    // A resource spends the whole per-turn allowance, then a state-bag change arrives before
    // the next tick (which is where the allowance is normally refilled). The listener is a new
    // entry point and must be charged against its own turn, not the exhausted previous one.
    let (dir, bundle) = make_resource(
        r#"
local result = "unset"
AddStateBagChangeHandler("trigger", "global", function(_bag, _key, _val)
    result = { pcall(SchedulePersistentTask, "io.bag_job", { kind = "one_time", run_at_utc_ms = 80000 }, "runJob", { ok = true }) }
    result = result[1] and "ok" or tostring(result[2])
end)
exports("runJob", function(_) return true end)
exports("burn", function()
    for i = 1, 8 do
        SchedulePersistentTask("io.burn_" .. i, { kind = "one_time", run_at_utc_ms = 80000 }, "runJob", { i = i })
    end
    return true
end)
exports("result", function() return result end)
"#,
    );
    let host = InMemoryHostApi::new();
    host.set_persistent_task_bridge(Some(Arc::new(SlowStore {
        inner: Mutex::new(PersistentScheduler::new()),
        write_delay: Duration::from_millis(0),
    })));
    let mut rt = LuaScriptRuntime::new(
        ScriptSide::Server,
        LuaSandboxConfig {
            hard_budget_us: 200_000,
            ..LuaSandboxConfig::default()
        },
    );
    rt.load_resource(&bundle, &host).unwrap();
    rt.call_export("task-io", "burn", vec![], &host).unwrap();
    rt.sync_host_cache(
        HashMap::new(),
        vec![(
            BagTarget::Global,
            "trigger".to_owned(),
            BagValue::Str("go".to_owned()),
        )],
    );
    rt.dispatch_state_bag_changes(&host).unwrap();
    let got = rt.call_export("task-io", "result", vec![], &host).unwrap();
    assert_eq!(
        got,
        ScriptValue::Str("ok".to_owned()),
        "the listener's first task write must not be charged to the previous turn"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_db_call_error_names_the_limit_in_force() {
    // While the resource file loads the allowance is 64; in every later turn it is 8.
    let (dir, bundle) = make_resource(
        r#"
local load_msg = "none"
for i = 1, 70 do
    local ok, err = pcall(SchedulePersistentTask, "io.load_job", { kind = "one_time", run_at_utc_ms = 80000 }, "runJob", { i = i })
    if not ok then load_msg = tostring(err); break end
end
exports("runJob", function(_) return true end)
exports("loadMsg", function() return load_msg end)
exports("turnMsg", function()
    for i = 1, 20 do
        local ok, err = pcall(SchedulePersistentTask, "io.turn_job", { kind = "one_time", run_at_utc_ms = 80000 }, "runJob", { i = i })
        if not ok then return tostring(err) end
    end
    return "none"
end)
"#,
    );
    let host = InMemoryHostApi::new();
    host.set_persistent_task_bridge(Some(Arc::new(SlowStore {
        inner: Mutex::new(PersistentScheduler::new()),
        write_delay: Duration::ZERO,
    })));
    let mut rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
    rt.load_resource(&bundle, &host).unwrap();
    let text = |v: ScriptValue| match v {
        ScriptValue::Str(s) => s,
        other => panic!("expected a string, got {other:?}"),
    };
    let load_msg = text(rt.call_export("task-io", "loadMsg", vec![], &host).unwrap());
    assert!(
        load_msg.contains("maximum DB calls per tick (64) exceeded"),
        "{load_msg}"
    );
    let turn_msg = text(rt.call_export("task-io", "turnMsg", vec![], &host).unwrap());
    assert!(
        turn_msg.contains("maximum DB calls per tick (8) exceeded"),
        "{turn_msg}"
    );
    let _ = fs::remove_dir_all(&dir);
}
