#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use americasm_cli::validate_path;

fn unique_tmp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "americasm_profile_budget_{tag}_{}_{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn write_fixture(
    parent: &Path,
    name: &str,
    profile_section: &str,
    server_lua: &str,
    client_lua: &str,
) -> PathBuf {
    let dir = parent.join(name);
    fs::create_dir_all(dir.join("server")).expect("mkdir server");
    fs::create_dir_all(dir.join("client")).expect("mkdir client");
    let manifest = format!(
        "[resource]\r\napi_version = 2\r\nname = \"{name}\"\r\nversion = \"1.0.0\"\r\n\r\n[scripts]\r\nserver = [\"server/main.lua\"]\r\nclient = [\"client/main.lua\"]\r\n{profile_section}"
    );
    fs::write(dir.join("resource.toml"), manifest).expect("write manifest");
    fs::write(dir.join("server/main.lua"), server_lua).expect("write server lua");
    fs::write(dir.join("client/main.lua"), client_lua).expect("write client lua");
    dir
}

fn cli_bin() -> &'static str {
    env!("CARGO_BIN_EXE_americasm-cli")
}

// Budgets and fixture sizes are chosen so the verdict does not depend on how fast or how busy
// the machine is. Measured in a debug build: an event-only resource costs 6 us per tick on an idle
// machine and up to ~130 us while the CPU is shared with other busy processes. `PASS_BUDGET_MS`
// is 1 ms (8x the worst of that). `BUSY_ITERATIONS` costs ~8 ms per tick (8x the budget), and
// load only makes it slower, so it fails the gate on any machine.
const PASS_BUDGET_MS: &str = "1.0";
const BUSY_ITERATIONS: u32 = 100_000;

#[test]
fn busy_loop_fails_and_event_driven_passes_single_and_folder_json() {
    let root = unique_tmp_dir("busy_vs_event");

    let event_dir = write_fixture(
        &root,
        "fixture-event",
        "",
        "RegisterNetEvent('fixture:ping')\r\nAddEventHandler('fixture:ping', function(x) return x end)\r\n",
        "RegisterNetEvent('fixture:pong')\r\nAddEventHandler('fixture:pong', function(x) return x end)\r\n",
    );

    let busy_dir = write_fixture(
        &root,
        "fixture-busy",
        "",
        &format!(
            "local acc = 0\r\nOnTick(function(_dt)\r\n  for i = 1, {BUSY_ITERATIONS} do\r\n    acc = (acc + i) % 997\r\n  end\r\nend)\r\n"
        ),
        "",
    );

    // 1. Single event-driven resource passes with --profile --budget-ms 1.0 --json (default 600 ticks).
    let ok_out = Command::new(cli_bin())
        .args([
            "test",
            &event_dir.display().to_string(),
            "--profile",
            "--budget-ms",
            PASS_BUDGET_MS,
            "--json",
        ])
        .output()
        .expect("run cli event");
    let ok_stdout = String::from_utf8_lossy(&ok_out.stdout);
    let ok_stderr = String::from_utf8_lossy(&ok_out.stderr);
    assert!(
        ok_out.status.success(),
        "event-driven fixture must pass budget gate:\nstdout:\n{ok_stdout}\nstderr:\n{ok_stderr}"
    );
    assert!(
        ok_stdout.contains("\"passed\":true")
            && ok_stdout.contains("\"resource\":\"fixture-event\"")
            && ok_stdout.contains("\"ticks\":600")
            && ok_stdout.contains("\"mean_ms\":")
            && ok_stdout.contains("\"p99_ms\":"),
        "unexpected JSON for event-driven fixture:\n{ok_stdout}"
    );

    // 2. Single busy-loop resource fails with non-zero exit + JSON failure entry.
    let busy_out = Command::new(cli_bin())
        .args([
            "test",
            &busy_dir.display().to_string(),
            "--profile",
            "20",
            "--budget-ms",
            PASS_BUDGET_MS,
            "--json",
        ])
        .output()
        .expect("run cli busy");
    let busy_stdout = String::from_utf8_lossy(&busy_out.stdout);
    let busy_stderr = String::from_utf8_lossy(&busy_out.stderr);
    assert!(
        !busy_out.status.success(),
        "busy-loop fixture must fail budget gate:\nstdout:\n{busy_stdout}\nstderr:\n{busy_stderr}"
    );
    assert!(
        busy_stdout.contains("\"passed\":false")
            && busy_stdout.contains("\"resource\":\"fixture-busy\"")
            && busy_stdout.contains("\"ticks\":20"),
        "unexpected JSON for busy-loop fixture:\n{busy_stdout}"
    );

    // 3. Whole-folder run profiles both resources and exits non-zero because fixture-busy fails.
    let folder_out = Command::new(cli_bin())
        .args([
            "test",
            &root.display().to_string(),
            "--profile",
            "20",
            "--budget-ms",
            PASS_BUDGET_MS,
            "--json",
        ])
        .output()
        .expect("run cli folder");
    let folder_stdout = String::from_utf8_lossy(&folder_out.stdout);
    let folder_stderr = String::from_utf8_lossy(&folder_out.stderr);
    assert!(
        !folder_out.status.success(),
        "folder containing busy-loop fixture must fail budget gate:\nstdout:\n{folder_stdout}\nstderr:\n{folder_stderr}"
    );
    assert!(
        folder_stdout.contains("\"resource\":\"fixture-event\"")
            && folder_stdout.contains("\"resource\":\"fixture-busy\"")
            && folder_stdout.contains("\"total\":2")
            && folder_stdout.contains("\"passed_count\":1")
            && folder_stdout.contains("\"failed_count\":1")
            && folder_stdout.contains("\"passed\":false"),
        "unexpected JSON for folder run:\n{folder_stdout}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn per_resource_profile_override_works_and_passes_validate() {
    let root = unique_tmp_dir("override");

    let raised_dir = write_fixture(
        &root,
        "fixture-override-pass",
        "\r\n[profile]\r\nidle_budget_ms = 25.0\r\nreason = \"intentional test override\"\r\n",
        "local acc = 0\r\nOnTick(function(_dt)\r\n  for i = 1, 2000 do\r\n    acc = (acc + i) % 997\r\n  end\r\nend)\r\n",
        "",
    );

    // Ensure `americasm-cli validate` accepts the `[profile]` section without error.
    let val = validate_path(&raised_dir, None).expect("validate_path");
    assert!(
        val.is_ok(),
        "validate must accept [profile] section, got errors: {:?}",
        val.errors
    );

    // CLI budget is tight (0.02ms), but per-resource override (25.0ms) lets it pass.
    let out = Command::new(cli_bin())
        .args([
            "test",
            &raised_dir.display().to_string(),
            "--profile",
            "80",
            "--budget-ms",
            "0.02",
            "--json",
        ])
        .output()
        .expect("run cli override pass");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "resource with raised [profile] idle_budget_ms must pass:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("\"budget_override\":true")
            && stdout.contains("\"budget_ms\":25.0")
            && stdout.contains("\"passed\":true"),
        "expected override metadata in JSON:\n{stdout}"
    );

    // Conversely, a tighter per-resource override (0.005ms) fails even when CLI budget is loose (5.0ms).
    let tight_dir = write_fixture(
        &root,
        "fixture-override-fail",
        "\r\n[profile]\r\nidle_budget_ms = 0.005\r\n",
        "local acc = 0\r\nOnTick(function(_dt)\r\n  for i = 1, 2000 do\r\n    acc = (acc + i) % 997\r\n  end\r\nend)\r\n",
        "",
    );
    let tight_out = Command::new(cli_bin())
        .args([
            "test",
            &tight_dir.display().to_string(),
            "--profile",
            "80",
            "--budget-ms",
            "5.0",
            "--json",
        ])
        .output()
        .expect("run cli override fail");
    let tight_stdout = String::from_utf8_lossy(&tight_out.stdout);
    assert!(
        !tight_out.status.success(),
        "tighter per-resource override must fail gate:\n{tight_stdout}"
    );
    assert!(
        tight_stdout.contains("\"budget_override\":true")
            && tight_stdout.contains("\"passed\":false"),
        "expected override failure in JSON:\n{tight_stdout}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn one_shot_startup_thread_does_not_falsely_fail_idle_gate() {
    let root = unique_tmp_dir("startup_oneshot");

    let startup_dir = write_fixture(
        &root,
        "fixture-oneshot",
        "",
        // About 65 ms of startup work spread over eight ticks (a Wait(0) between 100k-iteration
        // steps). The warmup ticks absorb it; if they did not, the 20 sampled ticks would average
        // over 3 ms, three times the budget.
        "CreateThread(function()\r\n  local s = 0\r\n  for step = 1, 8 do\r\n    for i = 1, 100000 do\r\n      s = (s + i) % 997\r\n    end\r\n    Wait(0)\r\n  end\r\nend)\r\n",
        "",
    );

    let out = Command::new(cli_bin())
        .args([
            "test",
            &startup_dir.display().to_string(),
            "--profile",
            "20",
            "--budget-ms",
            PASS_BUDGET_MS,
            "--json",
        ])
        .output()
        .expect("run cli oneshot");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "one-shot startup thread must NOT falsely fail idle budget gate:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("\"resource\":\"fixture-oneshot\"") && stdout.contains("\"passed\":true"),
        "expected pass JSON for one-shot startup resource:\n{stdout}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn human_readable_table_prints_mean_p99_budget_and_status() {
    let root = unique_tmp_dir("human_table");
    write_fixture(
        &root,
        "fixture-clean",
        "",
        "RegisterNetEvent('fixture:clean')\r\n",
        "",
    );

    let out = Command::new(cli_bin())
        .args([
            "test",
            "--profile",
            "--budget-ms",
            PASS_BUDGET_MS,
            &root.display().to_string(),
        ])
        .output()
        .expect("run cli human");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "clean resource folder must pass:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("fixture-clean")
            && stdout.contains("PASS")
            && stdout.to_ascii_lowercase().contains("p99")
            && stdout.to_ascii_lowercase().contains("mean"),
        "human table missing expected columns:\n{stdout}"
    );

    let _ = fs::remove_dir_all(&root);
}
