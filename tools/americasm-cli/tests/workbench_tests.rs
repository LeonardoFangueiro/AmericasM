//! End-to-end integration tests for F14 Visual NUI Workbench (`americasm-cli workbench`).

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use americasm_cli::{
    WORKBENCH_JS, WORKBENCH_SHELL_CSP, WorkbenchConfig, WorkbenchServerHandle,
    build_configured_session, run_workbench, run_workbench_until, workbench_frame_preview_csp,
};
use americasm_nui::security::VIRTUAL_HOST_ORIGIN;
use americasm_nui::workbench::{
    CallbackStatus, ConsoleLevel, LatencyConfig, MAX_CALLBACK_INSPECTOR_RECORDS,
    MAX_CONSOLE_ENTRIES, MAX_INPUT_HISTORY, MAX_MESSAGE_HISTORY, MockCallbackRule,
    SimulatedInputEvent, ViewportConfig, ViewportPreset, WorkbenchSession,
};
use americasm_nui::{NuiBackendMode, RpUiPolicyState};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempNuiResource {
    dir: PathBuf,
    name: String,
}

impl TempNuiResource {
    fn new(name: &str) -> Self {
        let id = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "americasm-cli-workbench-it-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("ui")).expect("create ui dir");
        fs::create_dir_all(dir.join("server")).expect("create server dir");

        let manifest = format!(
            r#"[resource]
api_version = 2
name = "{name}"
version = "1.0.0"

[capabilities]
nui = true

[scripts]
server = ["server/main.lua"]

[nui]
page = "ui/index.html"
layer = "modal"
cursor_allowed = true
files = ["ui/index.html", "ui/style.css", "ui/app.js"]
"#
        );
        let html = format!(
            r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>Workbench Test</title>
  <link rel="stylesheet" href="https://americasm-nui.local/{name}/ui/style.css">
</head>
<body>
  <main id="app">Workbench Fixture</main>
  <script src="https://americasm-nui.local/{name}/ui/app.js"></script>
</body>
</html>
"#
        );
        let css = "body { margin: 0; background: #1B222C; color: #F0F4F8; }\n";
        let js = "\"use strict\";\nconst ORIGIN = \"https://americasm-nui.local\";\nwindow.addEventListener(\"message\", function () {});\n";
        let server_lua = "-- secret server script\nlocal SECRET = 'do-not-expose'\n";

        fs::write(dir.join("resource.toml"), manifest).expect("write manifest");
        fs::write(dir.join("ui/index.html"), html).expect("write html");
        fs::write(dir.join("ui/style.css"), css).expect("write css");
        fs::write(dir.join("ui/app.js"), js).expect("write js");
        fs::write(dir.join("server/main.lua"), server_lua).expect("write server lua");

        Self {
            dir,
            name: name.to_owned(),
        }
    }
}

impl Drop for TempNuiResource {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn http_request(addr: SocketAddr, method: &str, path: &str, body: Option<&str>) -> (u16, String, String) {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
        .expect("connect to workbench server");
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let payload = body.unwrap_or("");
    let req = format!(
        "{method} {path} HTTP/1.1\r\n\
         Host: 127.0.0.1:{}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {payload}",
        addr.port(),
        payload.len()
    );
    stream.write_all(req.as_bytes()).expect("write request");
    stream.flush().expect("flush request");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, resp_body) = text
        .split_once("\r\n\r\n")
        .expect("valid HTTP response framing");
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .expect("HTTP status code");
    (status, head.to_owned(), resp_body.to_owned())
}

#[test]
fn real_americasm_lib_resource_passes_once_strict_csp_audit() {
    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("tools")
        .parent()
        .expect("workspace root")
        .to_path_buf();
    let lib_dir = workspace_root.join("resources").join("americasm-lib");
    assert!(
        lib_dir.join("resource.toml").is_file(),
        "expected bundled americasm-lib at {}",
        lib_dir.display()
    );

    let mut cfg = WorkbenchConfig::for_resource(lib_dir);
    cfg.once = true;
    cfg.strict_csp = true;
    cfg.viewport = ViewportConfig::new(ViewportPreset::Ultrawide21x9, 1.25).expect("viewport");
    cfg.initial_messages
        .push(r#"{"action":"notify","title":"Hello","description":"Workbench test"}"#.to_owned());

    let report = run_workbench(&cfg).expect("americasm-lib strict CSP workbench run");
    assert_eq!(report.resource_name, "americasm-lib");
    assert_eq!(report.nui_page, "ui/index.html");
    // index.html, style.css, app.js, theme.js and the three Inter font files.
    assert_eq!(report.files_audited, 7);
    assert_eq!(report.csp_error_count, 0);
    assert_eq!(report.messages_sent, 1);
    assert!(report.snapshot_json.contains(r#""preset":"21:9""#));
    assert!(report.snapshot_json.contains(r#""dpiScale":1.25"#));
}

#[test]
fn http_server_enforces_strict_csp_and_blocks_server_scripts_and_traversal() {
    let fixture = TempNuiResource::new("americasm-wb-csp");
    let mut cfg = WorkbenchConfig::for_resource(fixture.dir.clone());
    cfg.port = 0;
    cfg.watch = false;

    let mut server = WorkbenchServerHandle::start(&cfg).expect("start workbench server");
    let addr = server.addr();

    // 1. Workbench shell serves Flat Industrial UI with strict CSP headers.
    let (status, head, body) = http_request(addr, "GET", "/", None);
    assert_eq!(status, 200);
    assert!(head.contains(WORKBENCH_SHELL_CSP));
    assert!(head.contains("X-Content-Type-Options: nosniff"));
    assert!(head.contains("Referrer-Policy: no-referrer"));
    assert!(body.contains("AmericasM Visual NUI Workbench"));
    assert!(!body.contains("unsafe-inline"));

    let (css_status, _, css_body) = http_request(addr, "GET", "/workbench.css", None);
    assert_eq!(css_status, 200);
    assert!(!css_body.to_ascii_lowercase().contains("gradient"));
    assert!(!css_body.to_ascii_lowercase().contains("box-shadow"));

    // 2. Previewed NUI page gets strict sandboxed frame CSP using exact http://127.0.0.1:{port}
    //    origin (never 'self', which would fail under opaque-origin sandbox) + external probe script.
    let expected_frame_csp = workbench_frame_preview_csp(addr.port());
    let nui_path = format!("/nui/{}/ui/index.html", fixture.name);
    let (nui_status, nui_head, nui_body) = http_request(addr, "GET", &nui_path, None);
    assert_eq!(nui_status, 200);
    assert!(nui_head.contains(&expected_frame_csp));
    assert!(
        !nui_head.contains("'self'"),
        "sandboxed opaque-origin preview CSP must use exact loopback origin, not 'self': {nui_head}"
    );
    assert!(nui_body.contains(r#"<script src="/workbench-probe.js"></script>"#));
    assert!(nui_body.contains(&format!("/nui/{}/ui/style.css", fixture.name)));

    // 3. Server scripts & path traversal MUST never be served (exact parity with live NUI).
    let (srv_status, _, _) = http_request(
        addr,
        "GET",
        &format!("/nui/{}/server/main.lua", fixture.name),
        None,
    );
    assert_eq!(srv_status, 404);

    let (trav_status, _, _) = http_request(
        addr,
        "GET",
        &format!("/nui/{}/../resource.toml", fixture.name),
        None,
    );
    assert_eq!(trav_status, 403);

    server.shutdown();
}

#[test]
fn http_api_covers_viewports_focus_input_mocks_latency_timeout_and_console() {
    let fixture = TempNuiResource::new("americasm-wb-api");
    let mut cfg = WorkbenchConfig::for_resource(fixture.dir.clone());
    cfg.port = 0;
    cfg.watch = false;

    let mut server = WorkbenchServerHandle::start(&cfg).expect("start workbench server");
    let addr = server.addr();

    // 1. Viewport & DPI presets.
    for preset in ["720p", "1080p", "1440p", "4k", "21:9", "32:9", "1600x900"] {
        let (st, _, body) = http_request(
            addr,
            "POST",
            "/api/viewport",
            Some(&format!(r#"{{"preset":"{preset}","dpiScale":1.5}}"#)),
        );
        assert_eq!(st, 200, "preset {preset}: {body}");
        assert!(body.contains(&format!(r#""preset":"{preset}""#)));
    }
    let (bad_dpi, _, _) = http_request(
        addr,
        "POST",
        "/api/viewport",
        Some(r#"{"preset":"1080p","dpiScale":0.1}"#),
    );
    assert_eq!(bad_dpi, 400);

    // 2. Focus, input simulation, and Shift+Esc emergency focus release.
    let (st, _, _) = http_request(
        addr,
        "POST",
        "/api/focus",
        Some(r#"{"hasFocus":true,"hasCursor":true,"keepInput":false}"#),
    );
    assert_eq!(st, 200);

    let (st, _, body) = http_request(
        addr,
        "POST",
        "/api/input",
        Some(r#"{"kind":"mouse_button","button":"left","pressed":true,"x":500,"y":300}"#),
    );
    assert_eq!(st, 200);
    assert!(body.contains(r#""route":"nui_only""#));

    let (st, _, body) = http_request(
        addr,
        "POST",
        "/api/input",
        Some(r#"{"kind":"controller_axis","axis":"left_x","value":0.75}"#),
    );
    assert_eq!(st, 200);
    assert!(body.contains(r#""route":"nui_only""#));

    let (st, _, body) = http_request(
        addr,
        "POST",
        "/api/input",
        Some(r#"{"kind":"key","key":"Escape","code":"Escape","pressed":true,"shift":true}"#),
    );
    assert_eq!(st, 200);
    assert!(body.contains(r#""route":"emergency_focus_release""#));
    assert!(body.contains(r#""hasFocusAfter":false"#));

    // 3. SendNUIMessage valid & XSS rejection.
    let (st, _, _) = http_request(
        addr,
        "POST",
        "/api/message",
        Some(r#"{"payload":{"action":"show","items":[1,2,3]}}"#),
    );
    assert_eq!(st, 200);

    let (xss_st, _, _) = http_request(
        addr,
        "POST",
        "/api/message",
        Some(r#"{"payload":{"html":"<script>alert(1)</script>"}}"#),
    );
    assert_eq!(xss_st, 400);

    // 4. Latency config, mock callbacks, forced timeout, and untrusted origin rejection.
    let (st, _, _) = http_request(
        addr,
        "POST",
        "/api/latency",
        Some(r#"{"defaultLatencyMs":0,"defaultTimeoutMs":400,"jitterMs":0}"#),
    );
    assert_eq!(st, 200);

    let (st, _, _) = http_request(
        addr,
        "POST",
        "/api/mocks",
        Some(r#"{"callback":"ui:save","response":{"saved":true},"ok":true}"#),
    );
    assert_eq!(st, 200);

    let (st, _, _) = http_request(
        addr,
        "POST",
        "/api/mocks",
        Some(r#"{"callback":"ui:hang","response":{},"ok":true,"forceTimeout":true,"latencyMs":40}"#),
    );
    assert_eq!(st, 200);

    let (st, _, body) = http_request(
        addr,
        "POST",
        "/api/callback",
        Some(r#"{"callback":"ui:save","reqId":1,"payload":{"name":"Player"}}"#),
    );
    assert_eq!(st, 200);
    assert!(body.contains(r#""status":"completed""#));
    assert!(body.contains(r#"\"saved\":true"#));

    let (bad_origin, _, _) = http_request(
        addr,
        "POST",
        "/api/callback",
        Some(r#"{"origin":"https://evil.example","callback":"ui:save","reqId":2,"payload":{}}"#),
    );
    assert_eq!(bad_origin, 403);

    // Forced timeout schedules at min(timeoutMs, latencyMs)=40ms and settles to timed_out.
    let (st, _, body) = http_request(
        addr,
        "POST",
        "/api/callback",
        Some(r#"{"callback":"ui:hang","reqId":3,"payload":{}}"#),
    );
    assert_eq!(st, 200);
    assert!(body.contains(r#""status":"pending""#));
    thread::sleep(Duration::from_millis(80));
    let (st, _, state_body) = http_request(addr, "GET", "/api/state", None);
    assert_eq!(st, 200);
    assert!(state_body.contains(r#""status":"timed_out""#));

    // Delete mock and verify unmocked status.
    let (st, _, body) = http_request(addr, "DELETE", "/api/mocks/ui%3Asave", None);
    assert_eq!(st, 200);
    assert!(body.contains(r#""removed":true"#));
    let (st, _, body) = http_request(
        addr,
        "POST",
        "/api/callback",
        Some(r#"{"callback":"ui:save","reqId":4,"payload":{}}"#),
    );
    assert_eq!(st, 200);
    assert!(body.contains(r#""status":"unmocked""#));

    // 5. Console & error capture ingestion and clearing.
    let (st, _, _) = http_request(
        addr,
        "POST",
        "/api/console",
        Some(r#"{"level":"error","source":"nui-frame","message":"TypeError: x is null","file":"ui/app.js","line":42}"#),
    );
    assert_eq!(st, 200);
    let (st, _, console_body) = http_request(addr, "GET", "/api/console", None);
    assert_eq!(st, 200);
    assert!(console_body.contains("TypeError: x is null"));
    let (st, _, _) = http_request(addr, "DELETE", "/api/console", None);
    assert_eq!(st, 200);
    let (st, _, cleared) = http_request(addr, "GET", "/api/console", None);
    assert_eq!(st, 200);
    assert_eq!(cleared, "[]");

    server.shutdown();
}

#[test]
fn live_file_watcher_auto_reloads_and_catches_csp_regression() {
    let fixture = TempNuiResource::new("americasm-wb-watch");
    let mut cfg = WorkbenchConfig::for_resource(fixture.dir.clone());
    cfg.port = 0;
    cfg.watch = true;
    cfg.poll_interval_ms = 30;

    let mut server = WorkbenchServerHandle::start(&cfg).expect("start watcher server");
    let addr = server.addr();

    // Edit CSS with a valid flat industrial color change.
    fs::write(
        fixture.dir.join("ui/style.css"),
        "body { margin: 0; background: #232C39; color: #F0F4F8; }\n",
    )
    .expect("update css");

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut reloaded = false;
    while Instant::now() < deadline {
        let (_, _, state) = http_request(addr, "GET", "/api/state", None);
        if state.contains(r#""reloadCount":1"#) {
            reloaded = true;
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    assert!(reloaded, "auto-watcher should reload edited NUI asset within 3s");

    let (st, _, css_body) = http_request(
        addr,
        "GET",
        &format!("/nui/{}/ui/style.css", fixture.name),
        None,
    );
    assert_eq!(st, 200);
    assert!(css_body.contains("#232C39"));

    // Introduce a Design #2 / CSP violation (CSS gradient on first-party americasm-* resource).
    fs::write(
        fixture.dir.join("ui/style.css"),
        "body { background: linear-gradient(90deg, #111, #222); }\n",
    )
    .expect("write invalid gradient css");

    let (st, _, reload_json) = http_request(addr, "POST", "/api/reload", Some("{}"));
    assert_eq!(st, 200);
    assert!(reload_json.contains("CSS gradient"));

    // Live-parity asset endpoint MUST block the violating asset with 403 Forbidden.
    let (blocked_st, _, blocked_body) = http_request(
        addr,
        "GET",
        &format!("/nui/{}/ui/style.css", fixture.name),
        None,
    );
    assert_eq!(blocked_st, 403);
    assert!(blocked_body.contains("gradient"));

    server.shutdown();
}

#[test]
fn mock_file_loading_rp_policy_parity_webview2_fallback_and_ring_bounds() {
    let fixture = TempNuiResource::new("americasm-wb-bounds");
    let mock_path = fixture.dir.join("mocks.json");
    fs::write(
        &mock_path,
        r#"[{"callback":"ui:ping","response":{"pong":true},"latencyMs":0}]"#,
    )
    .expect("write mock file");

    let mut cfg = WorkbenchConfig::for_resource(fixture.dir.clone());
    cfg.mock_file = Some(mock_path);
    cfg.webview2_hwnd = Some(0); // invalid HWND triggers clean HeadlessFallback
    cfg.latency = LatencyConfig {
        default_latency_ms: 0,
        default_timeout_ms: 2_000,
        jitter_ms: 0,
    };

    let mut session = build_configured_session(&cfg).expect("build configured session");
    assert_eq!(
        session.nui_manager().backend_mode(),
        NuiBackendMode::HeadlessFallback
    );

    // Mock loaded from file works immediately.
    let rec = session
        .dispatch_callback(VIRTUAL_HOST_ORIGIN, "ui:ping", 1, r#"{}"#)
        .expect("dispatch mock");
    assert_eq!(rec.status, CallbackStatus::Completed);

    // RP-policy guard parity: character:create denied once character_locked = true, even with a mock!
    session
        .upsert_mock(MockCallbackRule::ok("character:create", r#"{"bypass":true}"#))
        .expect("register mock for character:create");
    session.nui_manager_mut().set_rp_policy(RpUiPolicyState {
        character_locked: true,
        active_shop_zone: None,
    });
    assert!(
        session
            .dispatch_callback(VIRTUAL_HOST_ORIGIN, "character:create", 2, r#"{}"#)
            .is_err()
    );

    // Verify all workbench history buffers stay strictly bounded under heavy traffic.
    for i in 0..(MAX_CONSOLE_ENTRIES + 50) {
        session.record_console(ConsoleLevel::Log, "stress", format!("msg {i}"), None, None);
    }
    assert_eq!(session.console_entries().len(), MAX_CONSOLE_ENTRIES);

    for i in 0..(MAX_MESSAGE_HISTORY + 30) {
        session
            .send_nui_message(&format!(r#"{{"seq":{i}}}"#))
            .expect("send message");
    }
    assert_eq!(session.message_history().len(), MAX_MESSAGE_HISTORY);

    for _ in 0..(MAX_INPUT_HISTORY + 30) {
        session.simulate_input(SimulatedInputEvent::MouseMove { x: 10, y: 20 });
    }
    assert_eq!(session.input_history().len(), MAX_INPUT_HISTORY);

    session
        .upsert_mock(MockCallbackRule::ok("ui:fast", r#"{"ok":true}"#))
        .expect("add fast mock");
    for i in 0..(MAX_CALLBACK_INSPECTOR_RECORDS + 30) {
        let _ = session
            .dispatch_callback(VIRTUAL_HOST_ORIGIN, "ui:fast", i as u64, r#"{}"#)
            .expect("fast callback");
    }
    assert_eq!(
        session.callback_records().len(),
        MAX_CALLBACK_INSPECTOR_RECORDS
    );

    // Sanity check direct open helper.
    let direct = WorkbenchSession::open(&fixture.dir).expect("direct open");
    assert_eq!(direct.resource_name(), "americasm-wb-bounds");
}

#[test]
fn cli_send_option_queues_initial_messages_and_live_ui_replays_them_to_iframe() {
    use std::process::Command;

    let fixture = TempNuiResource::new("americasm-wb-send");
    let msg1 = r#"{"action":"notify","title":"Preview","description":"First"}"#;
    let msg2 = r#"{"action":"open","tab":"inventory"}"#;

    // 1. CLI binary `--send` (multiple flags) in `--once --json` mode.
    let bin = env!("CARGO_BIN_EXE_americasm-cli");
    let out = Command::new(bin)
        .args([
            "workbench",
            fixture.dir.to_str().unwrap(),
            "--once",
            "--strict-csp",
            "--json",
            "--send",
            msg1,
            "--send",
            msg2,
        ])
        .output()
        .expect("run americasm-cli workbench --send");
    assert!(
        out.status.success(),
        "cli --send failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(r#""seq":1"#));
    assert!(stdout.contains(r#""seq":2"#));
    assert!(stdout.contains("Preview"));
    assert!(stdout.contains("inventory"));

    // 2. Live HTTP server exposes initial `--send` messages in `/api/state` and `/workbench.js`.
    let mut cfg = WorkbenchConfig::for_resource(fixture.dir.clone());
    cfg.port = 0;
    cfg.watch = false;
    cfg.initial_messages = vec![msg1.to_owned(), msg2.to_owned()];

    let mut handle = WorkbenchServerHandle::start(&cfg).expect("start workbench with --send");
    let (status, _head, state_body) = http_request(handle.addr(), "GET", "/api/state", None);
    assert_eq!(status, 200);
    assert!(state_body.contains(r#""seq":1"#));
    assert!(state_body.contains(r#""seq":2"#));
    assert!(state_body.contains("Preview"));
    assert!(state_body.contains("inventory"));
    handle.shutdown();

    // 3. If Node.js is present, execute WORKBENCH_JS against a minimal DOM + iframe spy
    //    to verify `--send` messages are delivered to `frame.contentWindow.postMessage` on load
    //    and never double-delivered on subsequent state refreshes.
    if let Ok(check) = Command::new("node").arg("--version").output()
        && check.status.success()
    {
        let script = r#"
const assert = require("node:assert/strict");
const wbJs = process.env.WB_JS;
const initialState = JSON.parse(process.env.WB_STATE);
const elements = new Map();
const posted = [];
function makeEl(id) {
  const listeners = new Map();
  return {
    id,
    value: "",
    textContent: "",
    className: "",
    checked: false,
    src: "",
    options: [],
    selectedIndex: 0,
    style: {},
    dataset: {},
    clientWidth: 1280,
    clientHeight: 720,
    classList: { toggle() {} },
    replaceChildren() {},
    appendChild() {},
    contentWindow: {
      postMessage(data, origin) { posted.push({ data, origin }); }
    },
    addEventListener(ev, fn) {
      if (!listeners.has(ev)) listeners.set(ev, []);
      listeners.get(ev).push(fn);
    },
    emit(ev) {
      for (const fn of (listeners.get(ev) || [])) fn();
    }
  };
}
for (const id of [
  "wb-preview-frame", "wb-frame-shell", "wb-msg-json", "wb-msg-status",
  "wb-btn-send-msg", "wb-resource-meta", "wb-frame-url", "wb-viewport-readout",
  "wb-csp-badge", "wb-reload-badge", "wb-dpi", "wb-lat-ms", "wb-timeout-ms",
  "wb-jitter-ms", "wb-focus", "wb-cursor", "wb-keep-input", "wb-routing-summary",
  "wb-mock-list", "wb-callbacks-body", "wb-console-list", "wb-audit-body",
  "wb-tab-callbacks", "wb-tab-console", "wb-tab-audit", "wb-btn-clear-inspector"
]) {
  elements.set(id, makeEl(id));
}
global.document = {
  activeElement: null,
  getElementById(id) { return elements.get(id) || null; },
  querySelector() { return makeEl("stage-canvas"); },
  querySelectorAll() { return []; },
  createElement(tag) { return makeEl(tag); },
};
let intervalCb = null;
global.window = {
  fetch(url) {
    assert.equal(url, "/api/state");
    return Promise.resolve({ ok: true, status: 200, json: () => Promise.resolve(initialState) });
  },
  addEventListener() {},
  setInterval(fn) { intervalCb = fn; return 1; },
  setTimeout(fn) { return 1; },
};
(new Function(wbJs))();
setImmediate(async () => {
  await Promise.resolve();
  await Promise.resolve();
  // Before iframe load completes, nothing is dropped prematurely.
  assert.equal(posted.length, 0);
  // Iframe fires load -> both `--send` startup payloads are delivered in order.
  elements.get("wb-preview-frame").emit("load");
  assert.equal(posted.length, 2);
  assert.equal(posted[0].data.action, "notify");
  assert.equal(posted[0].data.title, "Preview");
  assert.equal(posted[1].data.action, "open");
  assert.equal(posted[1].data.tab, "inventory");
  // Triggering another state poll does NOT double-deliver already delivered messages.
  intervalCb();
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(posted.length, 2);
});
"#;
        let run = Command::new("node")
            .args(["-e", script])
            .env("WB_JS", WORKBENCH_JS)
            .env("WB_STATE", &state_body)
            .output()
            .expect("run node workbench.js --send replay test");
        assert!(
            run.status.success(),
            "node workbench.js --send replay failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
    }
}

#[test]
fn run_workbench_until_cancels_promptly_during_long_poll_interval() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let fixture = TempNuiResource::new("americasm-wb-cancel");
    let mut cfg = WorkbenchConfig::for_resource(fixture.dir.clone());
    cfg.port = 0;
    cfg.watch = true;
    cfg.poll_interval_ms = 60_000; // 60s poll interval must be interrupted immediately on cancel.
    cfg.once = false;

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_trigger = Arc::clone(&cancel);
    let worker = thread::spawn(move || run_workbench_until(&cfg, cancel));

    thread::sleep(Duration::from_millis(80));
    let cancel_started = Instant::now();
    cancel_trigger.store(true, Ordering::Release);

    let report = worker
        .join()
        .expect("workbench thread must not panic")
        .expect("run_workbench_until must exit cleanly on cancellation");
    let elapsed = cancel_started.elapsed();
    // Waking the poll thread takes microseconds; not waking it takes the full 60 s. 20 s sits far
    // from both, so a stalled runner cannot fail this and the bug cannot pass it.
    assert!(
        elapsed < Duration::from_secs(20),
        "cancellation during 60s poll must finish promptly, took {elapsed:?}"
    );
    assert_eq!(report.resource_name, "americasm-wb-cancel");
}
