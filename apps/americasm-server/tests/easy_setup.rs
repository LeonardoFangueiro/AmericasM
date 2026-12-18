//! Regression tests for T-002 easy server setup:
//! - first-run default `server.cfg` generation, load, validation, and join output
//! - plain-English startup errors with exact fix and non-zero exit (zero panic backtrace):
//!   port in use, bad TOML (file/line/col/key), unknown key suggestion, missing `resources/`,
//!   missing listed resource, unreachable database.

use std::fs;
use std::io::Write;
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use americasm_server::ServerConfig;

fn unique_tmp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("am_t002_{tag}_{}_{}", std::process::id(), nanos));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn server_bin() -> &'static str {
    env!("CARGO_BIN_EXE_americasm-server")
}

fn repo_resources_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources")
}

fn server_cmd(dir: &Path) -> Command {
    let mut cmd = Command::new(server_bin());
    cmd.current_dir(dir)
        .env_remove("AMERICASM_DATABASE_URL")
        .env_remove("LARP_DATABASE_URL")
        .env_remove("AMERICASM_RCON_PASSWORD")
        .env_remove("LARP_RCON_PASSWORD")
        .env_remove("AMERICASM_ADMIN_API_TOKEN")
        .env_remove("LARP_ADMIN_API_TOKEN")
        .env_remove("RUST_BACKTRACE");
    cmd
}

fn assert_no_panic_backtrace(stderr: &str) {
    assert!(
        !stderr.contains("panicked at")
            && !stderr.contains("stack backtrace:")
            && !stderr.contains("Caused by:"),
        "startup error must be plain English without raw panic/anyhow dump:\n{stderr}"
    );
}

/// Runs `cmd` expecting it to exit on its own within `timeout`. If it stays alive (for example,
/// when a config/resource error was silently ignored), kills it and returns `None`.
fn run_expect_quick_exit(mut cmd: Command, timeout: Duration) -> Option<std::process::Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if child.try_wait().unwrap().is_some() {
            return Some(child.wait_with_output().unwrap());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

#[test]
fn first_run_generates_default_server_cfg_prints_join_info_and_keeps_running() {
    let dir = unique_tmp_dir("first_run");
    let res_dir = repo_resources_dir();
    let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);

    let mut child = server_cmd(&dir)
        .args([
            "--resources-dir",
            &res_dir.display().to_string(),
            "--bind",
            &format!("127.0.0.1:{port}"),
            "--asset-http-bind",
            "off",
            "--web-panel-bind",
            "off",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Read the child's output while it runs, so the test can wait for the server to say that
    // its resources are loaded instead of guessing how long a debug build on a busy machine
    // needs. (Both pipes are drained on threads: a full pipe would stall the child.)
    let (loaded_tx, loaded_rx) = std::sync::mpsc::channel::<()>();
    let child_stdout = child.stdout.take().unwrap();
    let stdout_reader = std::thread::spawn(move || {
        use std::io::BufRead;
        let mut text = String::new();
        let mut loaded_sent = false;
        for line in std::io::BufReader::new(child_stdout)
            .lines()
            .map_while(Result::ok)
        {
            if !loaded_sent && line.contains("Resources Loaded") {
                loaded_sent = true;
                let _ = loaded_tx.send(());
            }
            text.push_str(&line);
            text.push('\n');
        }
        text
    });
    let mut child_stderr = child.stderr.take().unwrap();
    let stderr_reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut text = String::new();
        let _ = child_stderr.read_to_string(&mut text);
        text
    });

    // The server prints its boot banner (with the resource count) once it has started its
    // resources. If it never does, go on after the cap: the assertions below then fail with the
    // output that was printed.
    let _ = loaded_rx.recv_timeout(Duration::from_secs(120));
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "quit");
    }
    let status = child.wait().unwrap();
    let stdout = stdout_reader.join().unwrap();
    let stderr = stderr_reader.join().unwrap();

    assert!(
        status.success(),
        "first run should start cleanly and exit 0 on quit.\nSTDOUT:\n{stdout}\nSTDERR:\n{stderr}"
    );

    let cfg_path = dir.join("server.cfg");
    assert!(cfg_path.exists(), "first run must create server.cfg");
    assert!(!dir.join("server.toml").exists(), "first run writes server.cfg only");
    let cfg_text = fs::read_to_string(&cfg_path).unwrap();
    assert!(
        cfg_text.contains("sv_hostname \"AmericasM 3.0 Official Server\""),
        "default server.cfg must use 'AmericasM 3.0 Official Server':\n{cfg_text}"
    );
    assert!(
        cfg_text.contains("ensure americasm-map-markers"),
        "default server.cfg must ensure americasm-map-markers:\n{cfg_text}"
    );
    assert!(cfg_text.contains("\n# "), "the generated file explains itself");

    // Reload generated config cleanly, with the default resources.
    let loaded = ServerConfig::load_checked(&cfg_path).expect("generated server.cfg must load");
    assert_eq!(loaded.name, "AmericasM 3.0 Official Server");
    assert!(loaded.ensured_resources.contains(&"americasm-lib".to_owned()));
    assert!(
        stdout.contains("Resources Loaded : ") && !stdout.contains("Resources Loaded : 0 running"),
        "the default resources start:\n{stdout}"
    );
    assert!(stderr.contains("server.cfg") || stdout.contains("server.cfg"), "logs which file is used");

    assert!(
        stdout.contains(&format!("127.0.0.1:{port}")),
        "stdout must print join address and listening port:\n{stdout}"
    );
    assert!(
        stdout.to_ascii_lowercase().contains("listening"),
        "stdout must report listening state:\n{stdout}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn startup_error_port_in_use_names_port_and_setting_without_backtrace() {
    let dir = unique_tmp_dir("port_in_use");
    fs::create_dir(dir.join("resources")).unwrap();
    let occupied = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = occupied.local_addr().unwrap().port();
    fs::write(
        dir.join("server.toml"),
        format!(
            "[server]\nname = \"Port Test\"\nbind = \"127.0.0.1:{port}\"\nasset_http_bind = \"off\"\n[resources]\nenabled_resources = []\n[admin]\nweb_panel_bind = \"off\"\n"
        ),
    )
    .unwrap();

    let output = run_expect_quick_exit(server_cmd(&dir), Duration::from_secs(4))
        .expect("startup error must exit immediately instead of running");
    drop(occupied);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "port in use must exit non-zero");
    assert_no_panic_backtrace(&stderr);
    assert!(
        stderr.contains(&port.to_string()),
        "error must name the busy port {port}:\n{stderr}"
    );
    assert!(
        stderr.contains("bind"),
        "error must suggest the 'bind' setting:\n{stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn startup_error_bad_toml_reports_file_line_column_and_key() {
    let dir = unique_tmp_dir("bad_toml");
    fs::create_dir(dir.join("resources")).unwrap();
    fs::write(
        dir.join("server.toml"),
        "[server]\nname = \"Bad Toml Test\"\nmax_players = not_a_number\n",
    )
    .unwrap();

    let mut cmd = server_cmd(&dir);
    cmd.args(["--bind", "127.0.0.1:0", "--asset-http-bind", "off", "--web-panel-bind", "off"]);
    let output = run_expect_quick_exit(cmd, Duration::from_secs(4))
        .expect("startup error must exit immediately instead of running");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "bad TOML must exit non-zero");
    assert_no_panic_backtrace(&stderr);
    assert!(
        stderr.contains("server.toml")
            && stderr.contains("line 3")
            && stderr.contains("column")
            && stderr.contains("max_players"),
        "bad TOML error must include file, line 3, column, and key:\n{stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn startup_error_unknown_key_suggests_closest_valid_key() {
    let dir = unique_tmp_dir("unknown_key");
    fs::create_dir(dir.join("resources")).unwrap();
    fs::write(
        dir.join("server.toml"),
        "[server]\nname = \"Typo Test\"\nmax_playres = 32\n",
    )
    .unwrap();

    let mut cmd = server_cmd(&dir);
    cmd.args(["--bind", "127.0.0.1:0", "--asset-http-bind", "off", "--web-panel-bind", "off"]);
    let output = run_expect_quick_exit(cmd, Duration::from_secs(4))
        .expect("startup error must exit immediately instead of running");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "unknown key must exit non-zero");
    assert_no_panic_backtrace(&stderr);
    assert!(
        stderr.contains("server.toml")
            && stderr.contains("line 3")
            && stderr.contains("max_playres")
            && stderr.contains("max_players"),
        "unknown key error must report file, line, typo key, and closest valid key:\n{stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn startup_public_ip_hint_respects_existing_privacy_setting() {
    let dir = unique_tmp_dir("privacy_hint");
    let hint = "server IP is public in the server list; set sv_privacy = true to hide it";
    for (visibility, setting, expected) in [
        ("private", "sv_privacy = false", 0),
        ("public", "sv_privacy = false", 1),
        ("public-whitelisted", "sv_privacy = false", 1),
        ("public", "sv_privacy = true", 0),
        ("public", "", 0),
    ] {
        let config = format!(
            "[visibility]\nvisibility = \"{visibility}\"\n{setting}\n[resources]\nresources_dir = \"missing\"\nenabled_resources = [\"americasm-lib\"]\n"
        );
        let path = dir.join("server.toml");
        fs::write(&path, &config).unwrap();
        let mut cmd = server_cmd(&dir);
        cmd.env("RUST_LOG", "warn");
        let output = run_expect_quick_exit(cmd, Duration::from_secs(5)).unwrap();
        let log = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        assert!(log.contains("missing"), "{log}");
        assert_eq!(log.matches(hint).count(), expected, "{log}");
        assert_eq!(fs::read_to_string(path).unwrap(), config);
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn startup_error_missing_resources_folder_explains_fix() {
    let dir = unique_tmp_dir("missing_resources_dir");
    fs::write(
        dir.join("server.toml"),
        "[server]\nname = \"No Res Folder\"\nbind = \"127.0.0.1:0\"\nasset_http_bind = \"off\"\n[resources]\nresources_dir = \"resources\"\nenabled_resources = [\"americasm-lib\"]\n[admin]\nweb_panel_bind = \"off\"\n",
    )
    .unwrap();

    let output = run_expect_quick_exit(server_cmd(&dir), Duration::from_secs(4))
        .expect("startup error must exit immediately instead of running");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "missing resources/ folder must exit non-zero"
    );
    assert_no_panic_backtrace(&stderr);
    assert!(
        stderr.contains("resources") && stderr.contains("resources_dir"),
        "error must explain missing resources folder and resources_dir fix:\n{stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn startup_error_missing_listed_resource_names_resource_and_fix() {
    let dir = unique_tmp_dir("missing_listed_res");
    fs::create_dir(dir.join("resources")).unwrap();
    fs::write(
        dir.join("server.toml"),
        "[server]\nname = \"Missing Resource\"\nbind = \"127.0.0.1:0\"\nasset_http_bind = \"off\"\n[resources]\nresources_dir = \"resources\"\nenabled_resources = [\"does-not-exist\"]\n[admin]\nweb_panel_bind = \"off\"\n",
    )
    .unwrap();

    let output = run_expect_quick_exit(server_cmd(&dir), Duration::from_secs(4))
        .expect("startup error must exit immediately instead of running");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "missing listed resource must exit non-zero"
    );
    assert_no_panic_backtrace(&stderr);
    assert!(
        stderr.contains("does-not-exist") && stderr.contains("enabled_resources"),
        "error must name the missing resource and enabled_resources fix:\n{stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn startup_error_unreachable_database_names_setting_to_check() {
    let dir = unique_tmp_dir("unreachable_db");
    fs::create_dir(dir.join("resources")).unwrap();
    fs::write(
        dir.join("server.toml"),
        "[server]\nname = \"DB Test\"\nbind = \"127.0.0.1:0\"\nasset_http_bind = \"off\"\ndatabase_url = \"postgres://user:supersecret@127.0.0.1:1/americasm\"\n[resources]\nenabled_resources = []\n[admin]\nweb_panel_bind = \"off\"\n",
    )
    .unwrap();

    let output = run_expect_quick_exit(server_cmd(&dir), Duration::from_secs(4))
        .expect("startup error must exit immediately instead of running");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "unreachable database must exit non-zero"
    );
    assert_no_panic_backtrace(&stderr);
    assert!(
        stderr.contains("database_url"),
        "error must tell the owner to check database_url:\n{stderr}"
    );
    assert!(
        !stderr.contains("supersecret"),
        "error must never leak database password:\n{stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}
