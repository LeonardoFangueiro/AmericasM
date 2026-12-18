//! Visual NUI Workbench CLI runner and local strict-CSP preview/inspector server (`F14`).
//!
//! Command: `americasm-cli workbench <resource> [options]`
//!
//! Serves a 100% English, Flat Industrial (Design #2, zero gradients, zero glow shadows)
//! browser workbench bound strictly to `127.0.0.1` alongside full `--once` headless/CI execution
//! and live WebView2 HWND attachment support via [`WorkbenchSession::attach_live_webview2`].

#![forbid(unsafe_code)]

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use americasm_nui::security::VIRTUAL_HOST_ORIGIN;
use americasm_nui::workbench::{
    ConsoleLevel, ControllerAxis, ControllerButton, LatencyConfig, MockCallbackRule, MouseButton,
    SimulatedInputEvent, ViewportConfig, ViewportPreset, WorkbenchSession,
    format_workbench_summary, json_extract_bool, json_extract_f32, json_extract_i32,
    json_extract_raw_container, json_extract_string, json_extract_u64,
};

/// Default loopback HTTP port for the Visual NUI Workbench UI.
pub const DEFAULT_WORKBENCH_PORT: u16 = 40180;

/// Default file-change polling interval in milliseconds.
pub const DEFAULT_WORKBENCH_POLL_MS: u64 = 100;

/// Maximum incoming HTTP request size accepted by the local workbench server (128 KiB).
const MAX_HTTP_REQUEST_BYTES: usize = 128 * 1024;

/// Strict CSP header for the Workbench shell (`/`). Zero inline scripts/styles, zero external hosts.
pub const WORKBENCH_SHELL_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; frame-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; object-src 'none';";

/// Builds the strict CSP header for previewed resource NUI frames (`/nui/<resource>/*`)
/// using the exact loopback origin `http://127.0.0.1:{port}`.
///
/// Mirrors `STRICT_NUI_FRAME_CSP` (`https://americasm-nui.local`): because
/// `sandbox allow-scripts allow-forms` assigns the iframe an opaque `null` origin,
/// `'self'` would match nothing in real browsers; listing the exact loopback origin
/// preserves opaque-origin sandboxing while allowing verified resource assets and
/// `/workbench-probe.js`.
pub fn workbench_frame_preview_csp(port: u16) -> String {
    let origin = format!("http://127.0.0.1:{port}");
    format!(
        "default-src 'none'; script-src {origin}; style-src {origin}; img-src {origin} data:; font-src {origin}; connect-src {origin}; base-uri 'none'; form-action 'none'; frame-ancestors {origin}; object-src 'none'; sandbox allow-scripts allow-forms;"
    )
}

/// Strict CSP header for previewed SVG NUI assets.
pub const WORKBENCH_SVG_PREVIEW_CSP: &str = "default-src 'none'; sandbox; script-src 'none'; style-src 'none'; object-src 'none'; frame-ancestors 'none';";

/// Configuration for `americasm-cli workbench <resource>`.
#[derive(Clone, Debug)]
pub struct WorkbenchConfig {
    pub resource_dir: PathBuf,
    pub port: u16,
    pub viewport: ViewportConfig,
    pub latency: LatencyConfig,
    pub mock_file: Option<PathBuf>,
    pub initial_messages: Vec<String>,
    pub poll_interval_ms: u64,
    pub watch: bool,
    pub once: bool,
    pub json: bool,
    pub strict_csp: bool,
    pub webview2_hwnd: Option<usize>,
    pub profile_dir: Option<PathBuf>,
}

impl WorkbenchConfig {
    pub fn for_resource(resource_dir: PathBuf) -> Self {
        Self {
            resource_dir,
            port: DEFAULT_WORKBENCH_PORT,
            viewport: ViewportConfig::default(),
            latency: LatencyConfig::default(),
            mock_file: None,
            initial_messages: Vec::new(),
            poll_interval_ms: DEFAULT_WORKBENCH_POLL_MS,
            watch: true,
            once: false,
            json: false,
            strict_csp: false,
            webview2_hwnd: None,
            profile_dir: None,
        }
    }
}

/// Summary returned by headless `--once` execution.
#[derive(Clone, Debug)]
pub struct WorkbenchRunReport {
    pub resource_name: String,
    pub nui_page: String,
    pub files_audited: usize,
    pub csp_error_count: usize,
    pub messages_sent: usize,
    pub mocks_loaded: usize,
    pub summary_text: String,
    pub snapshot_json: String,
}

/// Running local loopback HTTP workbench server + optional live-reload file watcher.
pub struct WorkbenchServerHandle {
    addr: SocketAddr,
    session: Arc<Mutex<WorkbenchSession>>,
    stop: Arc<AtomicBool>,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    server_thread: Option<JoinHandle<()>>,
    watcher_thread: Option<JoinHandle<()>>,
}

impl WorkbenchServerHandle {
    /// Starts the local `127.0.0.1` Workbench server (pass `port = 0` for an ephemeral OS port).
    pub fn start(config: &WorkbenchConfig) -> Result<Self, String> {
        let session = build_configured_session(config)?;
        Self::start_with_session(session, config.port, config.watch, config.poll_interval_ms)
    }

    /// Starts the local loopback server around an already-configured [`WorkbenchSession`].
    pub fn start_with_session(
        session: WorkbenchSession,
        port: u16,
        watch: bool,
        poll_interval_ms: u64,
    ) -> Result<Self, String> {
        Self::start_with_session_inner(
            session,
            port,
            watch,
            poll_interval_ms,
            None,
            |task| {
                thread::Builder::new()
                    .name("americasm-nui-workbench-watch".to_owned())
                    .spawn(task)
            },
        )
    }

    fn start_with_session_inner<F>(
        session: WorkbenchSession,
        port: u16,
        watch: bool,
        poll_interval_ms: u64,
        mut bound_addr_out: Option<&mut Option<SocketAddr>>,
        spawn_watcher: F,
    ) -> Result<Self, String>
    where
        F: FnOnce(Box<dyn FnOnce() + Send + 'static>) -> std::io::Result<JoinHandle<()>>,
    {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .map_err(|e| format!("failed to bind workbench server on 127.0.0.1:{port}: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("failed to read bound workbench address: {e}"))?;
        if let Some(slot) = bound_addr_out.take() {
            *slot = Some(addr);
        }
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("failed to configure nonblocking workbench socket: {e}"))?;

        let started_at = Instant::now();
        let session = Arc::new(Mutex::new(session));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));

        let srv_session = Arc::clone(&session);
        let srv_stop = Arc::clone(&stop);
        let server_thread = thread::Builder::new()
            .name("americasm-nui-workbench-http".to_owned())
            .spawn(move || {
                while !srv_stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            handle_http_connection(stream, addr, started_at, &srv_session);
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => {
                            thread::sleep(Duration::from_millis(25));
                        }
                    }
                }
            })
            .map_err(|e| format!("failed to spawn workbench HTTP thread: {e}"))?;

        let watcher_thread = if watch {
            let watch_session = Arc::clone(&session);
            let watch_stop = Arc::clone(&stop);
            let watch_signal = Arc::clone(&stop_signal);
            let poll = Duration::from_millis(poll_interval_ms.max(25));
            let task: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
                let (lock, cvar) = &*watch_signal;
                let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*stopped && !watch_stop.load(Ordering::Acquire) {
                    let (guard, _) = cvar
                        .wait_timeout(stopped, poll)
                        .unwrap_or_else(|e| e.into_inner());
                    stopped = guard;
                    if *stopped || watch_stop.load(Ordering::Acquire) {
                        break;
                    }
                    drop(stopped);
                    if let Ok(mut guard) = watch_session.lock() {
                        let now_ms = started_at.elapsed().as_millis() as u64;
                        let _ = guard.flush_due_replies_at(now_ms);
                        let _ = guard.pump_inbound_callbacks(16);
                        let _ = guard.poll_file_changes();
                    }
                    stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                }
            });
            match spawn_watcher(task) {
                Ok(handle) => Some(handle),
                Err(e) => {
                    // Clean up the already-spawned HTTP thread so the bound listener is released immediately.
                    stop.store(true, Ordering::Release);
                    {
                        let (lock, cvar) = &*stop_signal;
                        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                        *stopped = true;
                        cvar.notify_all();
                    }
                    let _ = server_thread.join();
                    return Err(format!("failed to spawn workbench watcher thread: {e}"));
                }
            }
        } else {
            None
        };

        Ok(Self {
            addr,
            session,
            stop,
            stop_signal,
            server_thread: Some(server_thread),
            watcher_thread,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.addr.port())
    }

    pub fn session(&self) -> &Arc<Mutex<WorkbenchSession>> {
        &self.session
    }

    /// Cleanly stops the HTTP server and file watcher threads, waking any sleeping poll immediately.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        {
            let (lock, cvar) = &*self.stop_signal;
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.server_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.watcher_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WorkbenchServerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Builds a [`WorkbenchSession`] configured from CLI options.
pub fn build_configured_session(config: &WorkbenchConfig) -> Result<WorkbenchSession, String> {
    let mut session = WorkbenchSession::open(&config.resource_dir).map_err(|e| e.to_string())?;
    session.set_viewport(config.viewport);
    session
        .set_latency_config(config.latency)
        .map_err(|e| e.to_string())?;

    if let Some(mock_path) = &config.mock_file {
        let raw = fs::read_to_string(mock_path).map_err(|e| {
            format!(
                "failed to read mock rules file '{}': {e}",
                mock_path.display()
            )
        })?;
        session
            .load_mocks_from_json(&raw)
            .map_err(|e| format!("invalid mock rules in '{}': {e}", mock_path.display()))?;
    }

    if let Some(hwnd) = config.webview2_hwnd {
        let profile = config.profile_dir.clone().unwrap_or_else(|| {
            std::env::temp_dir().join(format!("americasm-workbench-{}", session.resource_name()))
        });
        let _ = session.attach_live_webview2(hwnd, profile);
    }

    for msg in &config.initial_messages {
        session
            .send_nui_message(msg)
            .map_err(|e| format!("failed to send initial NUI message: {e}"))?;
    }

    Ok(session)
}

/// Runs the Visual NUI Workbench.
///
/// - When `config.once` is `true`, audits the resource, applies mocks/messages, and returns
///   immediately with a structured [`WorkbenchRunReport`] (ideal for CI and scripted checks).
/// - Otherwise starts the local loopback Workbench UI server and blocks until interrupted.
pub fn run_workbench(config: &WorkbenchConfig) -> Result<WorkbenchRunReport, String> {
    run_workbench_until(config, Arc::new(AtomicBool::new(false)))
}

/// Runs the Visual NUI Workbench until `cancel` becomes `true` (or immediately if `config.once`).
pub fn run_workbench_until(
    config: &WorkbenchConfig,
    cancel: Arc<AtomicBool>,
) -> Result<WorkbenchRunReport, String> {
    if config.once {
        let session = build_configured_session(config)?;
        let report = build_run_report(&session);
        if config.strict_csp && report.csp_error_count > 0 {
            return Err(format!(
                "strict CSP audit failed with {} violation(s) in '{}'",
                report.csp_error_count, report.resource_name
            ));
        }
        return Ok(report);
    }

    let mut handle = WorkbenchServerHandle::start(config)?;
    let summary = handle
        .session()
        .lock()
        .map(|s| format_workbench_summary(&s))
        .unwrap_or_default();
    print!("{summary}");
    println!("  Server   : {}", handle.url());
    println!(
        "  Reload   : {}",
        if config.watch {
            "auto-watch enabled"
        } else {
            "manual"
        }
    );
    if !config.initial_messages.is_empty() {
        println!(
            "  Startup  : {} initial --send message(s) queued",
            config.initial_messages.len()
        );
    }
    println!("Press Ctrl+C to stop the Visual NUI Workbench.");

    while !cancel.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(20));
    }

    handle.shutdown();
    let report = handle
        .session()
        .lock()
        .map(|s| build_run_report(&s))
        .map_err(|_| "workbench session lock poisoned".to_owned())?;
    Ok(report)
}

fn build_run_report(session: &WorkbenchSession) -> WorkbenchRunReport {
    WorkbenchRunReport {
        resource_name: session.resource_name().to_owned(),
        nui_page: session.nui_page().to_owned(),
        files_audited: session.last_audit().len(),
        csp_error_count: session.audit_error_count(),
        messages_sent: session.message_history().len(),
        mocks_loaded: session.mock_rules().len(),
        summary_text: format_workbench_summary(session),
        snapshot_json: session.state_snapshot_json(),
    }
}

fn handle_http_connection(
    mut stream: TcpStream,
    bound_addr: SocketAddr,
    started_at: Instant,
    session: &Arc<Mutex<WorkbenchSession>>,
) {
    // BSD sockets (macOS) hand the listener's non-blocking mode to the accepted socket, Linux
    // does not. Without this a request that had not fully arrived read as WouldBlock and was
    // answered 400 (and the early close reset the client's connection).
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let Some((method, target, body)) = read_http_request(&mut stream) else {
        write_http_response(
            &mut stream,
            400,
            "Bad Request",
            "application/json; charset=utf-8",
            WORKBENCH_SHELL_CSP,
            br#"{"error":"malformed HTTP request"}"#,
        );
        return;
    };

    let path_only = target.split('?').next().unwrap_or(&target);
    let now_ms = started_at.elapsed().as_millis() as u64;

    if method == "GET" && path_only == "/" {
        write_http_response(
            &mut stream,
            200,
            "OK",
            "text/html; charset=utf-8",
            WORKBENCH_SHELL_CSP,
            WORKBENCH_HTML.as_bytes(),
        );
        return;
    }
    if method == "GET" && path_only == "/workbench.css" {
        write_http_response(
            &mut stream,
            200,
            "OK",
            "text/css; charset=utf-8",
            WORKBENCH_SHELL_CSP,
            WORKBENCH_CSS.as_bytes(),
        );
        return;
    }
    if method == "GET" && path_only == "/workbench.js" {
        write_http_response(
            &mut stream,
            200,
            "OK",
            "application/javascript; charset=utf-8",
            WORKBENCH_SHELL_CSP,
            WORKBENCH_JS.as_bytes(),
        );
        return;
    }
    if method == "GET" && path_only == "/workbench-probe.js" {
        write_http_response(
            &mut stream,
            200,
            "OK",
            "application/javascript; charset=utf-8",
            WORKBENCH_SHELL_CSP,
            WORKBENCH_PROBE_JS.as_bytes(),
        );
        return;
    }

    if method == "GET" && let Some(rel_after_nui) = path_only.strip_prefix("/nui/") {
        serve_preview_nui_asset(&mut stream, bound_addr, rel_after_nui, session);
        return;
    }

    let Ok(mut guard) = session.lock() else {
        write_http_response(
            &mut stream,
            500,
            "Internal Server Error",
            "application/json; charset=utf-8",
            WORKBENCH_SHELL_CSP,
            br#"{"error":"workbench session lock poisoned"}"#,
        );
        return;
    };
    let _ = guard.flush_due_replies_at(now_ms);
    let _ = guard.pump_inbound_callbacks(16);

    match (method.as_str(), path_only) {
        ("GET", "/api/state") => {
            let json = guard.state_snapshot_json();
            write_json_ok(&mut stream, &json);
        }
        ("POST", "/api/viewport") => {
            let preset_res = if let Some(preset_str) = json_extract_string(&body, "preset") {
                ViewportPreset::parse(&preset_str)
            } else if let (Some(w), Some(h)) = (
                json_extract_u64(&body, "width"),
                json_extract_u64(&body, "height"),
            ) {
                ViewportPreset::custom(w as u32, h as u32)
            } else {
                Ok(guard.viewport().preset)
            };
            let dpi = json_extract_f32(&body, "dpiScale").unwrap_or(guard.viewport().dpi_scale);
            match preset_res.and_then(|p| ViewportConfig::new(p, dpi)) {
                Ok(cfg) => {
                    guard.set_viewport(cfg);
                    write_json_ok(&mut stream, &cfg.to_json());
                }
                Err(err) => write_json_err(&mut stream, 400, &err),
            }
        }
        ("POST", "/api/focus") => {
            if json_extract_bool(&body, "emergencyRelease").unwrap_or(false) {
                guard.emergency_release_focus();
            } else {
                let cur = guard.nui_manager().focus();
                let has_focus = json_extract_bool(&body, "hasFocus").unwrap_or(cur.has_focus);
                let has_cursor = json_extract_bool(&body, "hasCursor").unwrap_or(cur.has_cursor);
                let keep_input = json_extract_bool(&body, "keepInput").unwrap_or(cur.keep_input);
                let _ = guard.set_focus(has_focus, has_cursor, keep_input);
            }
            let json = guard.state_snapshot_json();
            write_json_ok(&mut stream, &json);
        }
        ("POST", "/api/input") => match parse_simulated_input_json(&body) {
            Ok(ev) => {
                let rec = guard.simulate_input(ev);
                write_json_ok(&mut stream, &rec.to_json());
            }
            Err(err) => write_json_err(&mut stream, 400, &err),
        },
        ("POST", "/api/message") => {
            let payload = json_extract_raw_container(&body, "payload")
                .or_else(|| json_extract_string(&body, "payloadJson"))
                .unwrap_or_else(|| body.clone());
            match guard.send_nui_message(&payload) {
                Ok(rec) => write_json_ok(&mut stream, &rec.to_json()),
                Err(err) => write_json_err(&mut stream, 400, &err.to_string()),
            }
        }
        ("POST", "/api/latency") => {
            let cur = guard.latency_config();
            let cfg = LatencyConfig {
                default_latency_ms: json_extract_u64(&body, "defaultLatencyMs")
                    .unwrap_or(cur.default_latency_ms),
                default_timeout_ms: json_extract_u64(&body, "defaultTimeoutMs")
                    .unwrap_or(cur.default_timeout_ms),
                jitter_ms: json_extract_u64(&body, "jitterMs").unwrap_or(cur.jitter_ms),
            };
            match guard.set_latency_config(cfg) {
                Ok(()) => write_json_ok(&mut stream, &cfg.to_json()),
                Err(err) => write_json_err(&mut stream, 400, &err.to_string()),
            }
        }
        ("GET", "/api/mocks") => {
            let list = format!(
                "[{}]",
                guard
                    .mock_rules()
                    .values()
                    .map(MockCallbackRule::to_json)
                    .collect::<Vec<_>>()
                    .join(",")
            );
            write_json_ok(&mut stream, &list);
        }
        ("POST", "/api/mocks") => {
            let Some(callback) = json_extract_string(&body, "callback") else {
                write_json_err(&mut stream, 400, "missing 'callback' string field");
                return;
            };
            let response_json = json_extract_string(&body, "responseJson")
                .or_else(|| json_extract_raw_container(&body, "response"))
                .unwrap_or_else(|| "{}".to_owned());
            let rule = MockCallbackRule {
                callback,
                response_json,
                ok: json_extract_bool(&body, "ok").unwrap_or(true),
                latency_ms: json_extract_u64(&body, "latencyMs"),
                force_timeout: json_extract_bool(&body, "forceTimeout").unwrap_or(false),
                description: json_extract_string(&body, "description").unwrap_or_default(),
            };
            match guard.upsert_mock(rule.clone()) {
                Ok(()) => write_json_ok(&mut stream, &rule.to_json()),
                Err(err) => write_json_err(&mut stream, 400, &err.to_string()),
            }
        }
        ("DELETE", path) if path.starts_with("/api/mocks/") => {
            let name = percent_decode(path.trim_start_matches("/api/mocks/"));
            let removed = guard.remove_mock(&name);
            write_json_ok(&mut stream, &format!(r#"{{"removed":{removed}}}"#));
        }
        ("POST", "/api/callback") => {
            let Some(callback) = json_extract_string(&body, "callback") else {
                write_json_err(&mut stream, 400, "missing 'callback' string field");
                return;
            };
            let req_id = json_extract_u64(&body, "reqId").unwrap_or(0);
            let payload_json = json_extract_raw_container(&body, "payload")
                .or_else(|| json_extract_string(&body, "payloadJson"))
                .unwrap_or_else(|| "{}".to_owned());
            let origin = json_extract_string(&body, "origin")
                .unwrap_or_else(|| VIRTUAL_HOST_ORIGIN.to_owned());
            match guard.dispatch_callback(&origin, &callback, req_id, &payload_json) {
                Ok(rec) => write_json_ok(&mut stream, &rec.to_json()),
                Err(err) => write_json_err(&mut stream, 403, &err.to_string()),
            }
        }
        ("GET", "/api/callbacks") => {
            let list = format!(
                "[{}]",
                guard
                    .callback_records()
                    .iter()
                    .map(|r| r.to_json())
                    .collect::<Vec<_>>()
                    .join(",")
            );
            write_json_ok(&mut stream, &list);
        }
        ("DELETE", "/api/callbacks") => {
            guard.clear_callback_log();
            write_json_ok(&mut stream, r#"{"cleared":true}"#);
        }
        ("GET", "/api/console") => {
            let list = format!(
                "[{}]",
                guard
                    .console_entries()
                    .iter()
                    .map(|e| e.to_json())
                    .collect::<Vec<_>>()
                    .join(",")
            );
            write_json_ok(&mut stream, &list);
        }
        ("POST", "/api/console") => {
            let level = json_extract_string(&body, "level")
                .map(|s| ConsoleLevel::parse(&s))
                .unwrap_or(ConsoleLevel::Log);
            let source = json_extract_string(&body, "source").unwrap_or_else(|| "nui".to_owned());
            let message = json_extract_string(&body, "message").unwrap_or_default();
            let file = json_extract_string(&body, "file");
            let line = json_extract_u64(&body, "line").map(|v| v as u32);
            let entry = guard.record_console(level, source, message, file, line);
            write_json_ok(&mut stream, &entry.to_json());
        }
        ("DELETE", "/api/console") => {
            guard.clear_console();
            write_json_ok(&mut stream, r#"{"cleared":true}"#);
        }
        ("POST", "/api/reload") => match guard.reload_from_disk() {
            Ok(report) => write_json_ok(&mut stream, &report.to_json()),
            Err(err) => write_json_err(&mut stream, 500, &err.to_string()),
        },
        _ => write_json_err(&mut stream, 404, "endpoint not found"),
    }
}

fn serve_preview_nui_asset(
    stream: &mut TcpStream,
    bound_addr: SocketAddr,
    rel_after_nui: &str,
    session: &Arc<Mutex<WorkbenchSession>>,
) {
    let virtual_url = format!("{VIRTUAL_HOST_ORIGIN}/{rel_after_nui}");
    let resolved = {
        let Ok(guard) = session.lock() else {
            write_json_err(stream, 500, "workbench lock poisoned");
            return;
        };
        guard.resolve_asset(&virtual_url)
    };

    match resolved {
        Ok(asset) => {
            let lower = rel_after_nui.to_ascii_lowercase();
            let is_svg = lower.ends_with(".svg");
            let csp = if is_svg {
                WORKBENCH_SVG_PREVIEW_CSP.to_owned()
            } else {
                workbench_frame_preview_csp(bound_addr.port())
            };
            let body = adapt_preview_asset_for_loopback(
                &lower,
                &asset.body,
                bound_addr.port(),
            );
            write_http_response(stream, 200, "OK", asset.content_type, &csp, &body);
        }
        Err(err) => {
            if let Ok(mut guard) = session.lock() {
                guard.record_console(
                    ConsoleLevel::CspViolation,
                    "virtual-host",
                    format!("Blocked asset '{rel_after_nui}': {err}"),
                    Some(rel_after_nui.to_owned()),
                    None,
                );
            }
            let status = match err {
                americasm_nui::NuiError::AssetNotFound(_) => (404, "Not Found"),
                _ => (403, "Forbidden"),
            };
            let msg = format!("NUI sandbox blocked asset: {err}\n");
            write_http_response(
                stream,
                status.0,
                status.1,
                "text/plain; charset=utf-8",
                WORKBENCH_SHELL_CSP,
                msg.as_bytes(),
            );
        }
    }
}

/// Adapts an already-verified (BLAKE3 + strict CSP audited) virtual-host asset for local
/// loopback HTTP preview without ever allowing external URLs or inline scripts.
fn adapt_preview_asset_for_loopback(rel_lower: &str, raw: &[u8], port: u16) -> Vec<u8> {
    let is_html = rel_lower.ends_with(".html") || rel_lower.ends_with(".htm");
    let is_css = rel_lower.ends_with(".css");
    let is_js = rel_lower.ends_with(".js") || rel_lower.ends_with(".mjs");
    if !(is_html || is_css || is_js) {
        return raw.to_vec();
    }
    let Ok(text) = std::str::from_utf8(raw) else {
        return raw.to_vec();
    };
    let loopback_origin = format!("http://127.0.0.1:{port}");
    let mut adapted = text
        .replace("https://americasm-nui.local/", "/nui/")
        .replace(VIRTUAL_HOST_ORIGIN, &loopback_origin);
    if is_html {
        let probe_tag = r#"<script src="/workbench-probe.js"></script>"#;
        if let Some(pos) = adapted.to_ascii_lowercase().find("</head>") {
            adapted.insert_str(pos, probe_tag);
        } else {
            adapted.insert_str(0, probe_tag);
        }
    }
    adapted.into_bytes()
}

fn parse_simulated_input_json(body: &str) -> Result<SimulatedInputEvent, String> {
    let kind = json_extract_string(body, "kind")
        .ok_or_else(|| "missing 'kind' field in input event".to_owned())?;
    match kind.to_ascii_lowercase().as_str() {
        "key" => {
            let key = json_extract_string(body, "key")
                .ok_or_else(|| "missing 'key' field".to_owned())?;
            let code = json_extract_string(body, "code").unwrap_or_else(|| key.clone());
            Ok(SimulatedInputEvent::Key {
                key,
                code,
                pressed: json_extract_bool(body, "pressed").unwrap_or(true),
                repeat: json_extract_bool(body, "repeat").unwrap_or(false),
                shift: json_extract_bool(body, "shift").unwrap_or(false),
                ctrl: json_extract_bool(body, "ctrl").unwrap_or(false),
                alt: json_extract_bool(body, "alt").unwrap_or(false),
            })
        }
        "mouse_move" => Ok(SimulatedInputEvent::MouseMove {
            x: json_extract_i32(body, "x").unwrap_or(0),
            y: json_extract_i32(body, "y").unwrap_or(0),
        }),
        "mouse_button" => {
            let btn = json_extract_string(body, "button").unwrap_or_else(|| "left".to_owned());
            Ok(SimulatedInputEvent::MouseButton {
                button: MouseButton::parse(&btn)?,
                pressed: json_extract_bool(body, "pressed").unwrap_or(true),
                x: json_extract_i32(body, "x").unwrap_or(0),
                y: json_extract_i32(body, "y").unwrap_or(0),
            })
        }
        "mouse_wheel" => Ok(SimulatedInputEvent::MouseWheel {
            delta_x: json_extract_f32(body, "deltaX").unwrap_or(0.0),
            delta_y: json_extract_f32(body, "deltaY").unwrap_or(-120.0),
        }),
        "controller_button" => {
            let btn = json_extract_string(body, "button").unwrap_or_else(|| "a".to_owned());
            Ok(SimulatedInputEvent::ControllerButton {
                button: ControllerButton::parse(&btn)?,
                pressed: json_extract_bool(body, "pressed").unwrap_or(true),
            })
        }
        "controller_axis" => {
            let axis = json_extract_string(body, "axis").unwrap_or_else(|| "left_x".to_owned());
            let val = json_extract_f32(body, "value").unwrap_or(0.0);
            if !val.is_finite() {
                return Err("controller axis value must be finite".to_owned());
            }
            Ok(SimulatedInputEvent::ControllerAxis {
                axis: ControllerAxis::parse(&axis)?,
                value: val.clamp(-1.0, 1.0),
            })
        }
        other => Err(format!("unknown simulated input kind '{other}'")),
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<(String, String, String)> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_length: usize = 0;

    loop {
        let n = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(_) => return None,
        };
        if buf.len().saturating_add(n) > MAX_HTTP_REQUEST_BYTES {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);

        if header_end.is_none()
            && let Some(pos) = find_header_end(&buf)
        {
            header_end = Some(pos);
            let head_str = std::str::from_utf8(&buf[..pos]).ok()?;
            for line in head_str.lines().skip(1) {
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_length = v.trim().parse::<usize>().ok()?;
                    if pos.saturating_add(content_length) > MAX_HTTP_REQUEST_BYTES {
                        return None;
                    }
                }
            }
        }
        if let Some(end) = header_end
            && buf.len() >= end.saturating_add(content_length)
        {
            break;
        }
    }

    let end = header_end?;
    let head_str = std::str::from_utf8(&buf[..end]).ok()?;
    let request_line = head_str.lines().next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let body_end = (end + content_length).min(buf.len());
    let body = String::from_utf8_lossy(&buf[end..body_end]).into_owned();
    Some((method, target, body))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
}

fn write_json_ok(stream: &mut TcpStream, json: &str) {
    write_http_response(
        stream,
        200,
        "OK",
        "application/json; charset=utf-8",
        WORKBENCH_SHELL_CSP,
        json.as_bytes(),
    );
}

fn write_json_err(stream: &mut TcpStream, status: u16, msg: &str) {
    let reason = match status {
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Internal Server Error",
    };
    let escaped = msg
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    let body = format!(r#"{{"error":"{escaped}"}}"#);
    write_http_response(
        stream,
        status,
        reason,
        "application/json; charset=utf-8",
        WORKBENCH_SHELL_CSP,
        body.as_bytes(),
    );
}

fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    csp: &str,
    body: &[u8],
) {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Content-Security-Policy: {csp}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
    finish_response(stream);
}

/// Ends the response without a reset: closing a socket that still has unread bytes makes the OS
/// drop what the client has not read yet. Says "done", then reads the rest until the client closes,
/// for a bounded time and size.
fn finish_response(stream: &mut TcpStream) {
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    let mut rest = [0u8; 4096];
    for _ in 0..16 {
        match stream.read(&mut rest) {
            Ok(n) if n > 0 => {}
            _ => break,
        }
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Embedded Flat Industrial Workbench HTML shell (100% English, strict CSP, zero inline scripts/styles).
pub const WORKBENCH_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>AmericasM Visual NUI Workbench</title>
  <link rel="stylesheet" href="/workbench.css">
</head>
<body>
  <header class="topbar">
    <div class="topbar-brand">
      <span class="brand-mark">AM</span>
      <div>
        <div class="topbar-title">Visual NUI Workbench</div>
        <div id="wb-resource-meta" class="topbar-meta">Loading resource...</div>
      </div>
    </div>
    <div class="topbar-controls">
      <div class="control-group" role="group" aria-label="Viewport Presets">
        <button type="button" class="btn btn-preset" data-preset="720p">720p</button>
        <button type="button" class="btn btn-preset" data-preset="1080p">1080p</button>
        <button type="button" class="btn btn-preset" data-preset="1440p">1440p</button>
        <button type="button" class="btn btn-preset" data-preset="4k">4K</button>
        <button type="button" class="btn btn-preset" data-preset="21:9">21:9</button>
        <button type="button" class="btn btn-preset" data-preset="32:9">32:9</button>
      </div>
      <label class="inline-field" for="wb-dpi">
        <span class="micro-label">DPI</span>
        <select id="wb-dpi" class="input-select">
          <option value="1.0">100%</option>
          <option value="1.25">125%</option>
          <option value="1.5">150%</option>
          <option value="2.0">200%</option>
        </select>
      </label>
      <span id="wb-csp-badge" class="status-badge status-ok">CSP PASS</span>
      <span id="wb-reload-badge" class="status-badge">Rev 0</span>
      <button id="wb-btn-reload" type="button" class="btn btn-primary">Reload</button>
    </div>
  </header>

  <main class="workspace">
    <aside class="sidebar">
      <section class="panel">
        <div class="panel-head">
          <span class="micro-label">FOCUS &amp; INPUT ROUTING</span>
          <button id="wb-btn-shift-esc" type="button" class="btn btn-danger btn-xs">Shift+Esc</button>
        </div>
        <div class="toggle-grid">
          <label class="check-row"><input id="wb-focus" type="checkbox"> <span>NUI Focus</span></label>
          <label class="check-row"><input id="wb-cursor" type="checkbox"> <span>NUI Cursor</span></label>
          <label class="check-row"><input id="wb-keep-input" type="checkbox"> <span>Keep Game Input</span></label>
        </div>
        <div id="wb-routing-summary" class="well mono">Keyboard: Game | Mouse: Game</div>
        <div class="input-sim-row">
          <input id="wb-sim-key" class="input-text mono" type="text" value="Enter" aria-label="Key name">
          <button id="wb-btn-sim-key" type="button" class="btn btn-xs">Send Key</button>
          <button id="wb-btn-sim-click" type="button" class="btn btn-xs">Mouse Click</button>
          <button id="wb-btn-sim-pad" type="button" class="btn btn-xs">Pad A</button>
        </div>
      </section>

      <section class="panel">
        <div class="panel-head">
          <span class="micro-label">SEND NUI MESSAGE</span>
          <button id="wb-btn-send-msg" type="button" class="btn btn-primary btn-xs">Send</button>
        </div>
        <textarea id="wb-msg-json" class="textarea mono" rows="4" aria-label="SendNUIMessage JSON">{"action":"open","title":"Workbench Preview"}</textarea>
        <div id="wb-msg-status" class="helper-text">Ready</div>
      </section>

      <section class="panel">
        <div class="panel-head">
          <span class="micro-label">LATENCY &amp; TIMEOUT</span>
          <button id="wb-btn-apply-latency" type="button" class="btn btn-xs">Apply</button>
        </div>
        <div class="latency-grid">
          <label class="stack-field">
            <span class="micro-label">LATENCY (MS)</span>
            <input id="wb-lat-ms" class="input-text mono" type="number" min="0" max="30000" value="0">
          </label>
          <label class="stack-field">
            <span class="micro-label">TIMEOUT (MS)</span>
            <input id="wb-timeout-ms" class="input-text mono" type="number" min="1" max="60000" value="5000">
          </label>
          <label class="stack-field">
            <span class="micro-label">JITTER (MS)</span>
            <input id="wb-jitter-ms" class="input-text mono" type="number" min="0" max="30000" value="0">
          </label>
        </div>
      </section>

      <section class="panel">
        <div class="panel-head">
          <span class="micro-label">MOCK CALLBACKS</span>
          <button id="wb-btn-save-mock" type="button" class="btn btn-xs">Save Mock</button>
        </div>
        <div class="mock-form">
          <input id="wb-mock-name" class="input-text mono" type="text" placeholder="callback name (e.g. ui:close)" aria-label="Callback name">
          <textarea id="wb-mock-resp" class="textarea mono" rows="2" aria-label="Mock response JSON">{"ok":true}</textarea>
          <div class="mock-flags">
            <label class="check-row"><input id="wb-mock-ok" type="checkbox" checked> <span>OK</span></label>
            <label class="check-row"><input id="wb-mock-timeout" type="checkbox"> <span>Force Timeout</span></label>
            <input id="wb-mock-lat" class="input-text mono input-narrow" type="number" min="0" max="30000" placeholder="ms" aria-label="Override latency ms">
          </div>
        </div>
        <div id="wb-mock-list" class="list-well"></div>
      </section>
    </aside>

    <section class="stage-column">
      <div class="stage-bar">
        <span id="wb-viewport-readout" class="mono">1920x1080 physical | 1920x1080 logical (100% DPI)</span>
        <span id="wb-frame-url" class="mono muted">https://americasm-nui.local/</span>
      </div>
      <div class="stage-canvas">
        <div id="wb-frame-shell" class="frame-shell">
          <iframe id="wb-preview-frame" class="preview-frame" title="Resource NUI Preview" referrerpolicy="no-referrer" allow="" sandbox="allow-scripts allow-forms"></iframe>
        </div>
      </div>

      <section class="inspector-dock">
        <div class="inspector-tabs">
          <button id="wb-tab-callbacks" type="button" class="tab-btn active">Callback Inspector</button>
          <button id="wb-tab-console" type="button" class="tab-btn">Console &amp; Errors</button>
          <button id="wb-tab-audit" type="button" class="tab-btn">CSP Asset Audit</button>
          <div class="tab-spacer"></div>
          <button id="wb-btn-clear-inspector" type="button" class="btn btn-xs">Clear</button>
        </div>
        <div id="wb-pane-callbacks" class="inspector-pane">
          <table class="data-table mono">
            <thead>
              <tr>
                <th>#</th>
                <th>CALLBACK</th>
                <th>STATUS</th>
                <th>LATENCY</th>
                <th>REQUEST</th>
                <th>RESPONSE</th>
              </tr>
            </thead>
            <tbody id="wb-callbacks-body"></tbody>
          </table>
        </div>
        <div id="wb-pane-console" class="inspector-pane hidden">
          <div id="wb-console-list" class="console-list mono"></div>
        </div>
        <div id="wb-pane-audit" class="inspector-pane hidden">
          <table class="data-table mono">
            <thead>
              <tr>
                <th>ASSET</th>
                <th>TYPE</th>
                <th>SIZE</th>
                <th>STATUS</th>
              </tr>
            </thead>
            <tbody id="wb-audit-body"></tbody>
          </table>
        </div>
      </section>
    </section>
  </main>

  <script src="/workbench.js"></script>
</body>
</html>
"#;

/// Embedded Flat Industrial CSS obeying DESIGN.md strictly (solid fills, 1px borders, zero glow).
pub const WORKBENCH_CSS: &str = r#"/* AmericasM Visual NUI Workbench - Design #2 Flat Industrial */
:root {
  --bg-topbar: #171A21;
  --bg-sidebar: #161C24;
  --bg-canvas: #1B222C;
  --bg-surface: #232C39;
  --bg-surface-hover: #2A3545;
  --bg-inset: #11161E;
  --border: #2E3A4B;
  --border-subtle: #232C3A;
  --text-primary: #F0F4F8;
  --text-secondary: #9AB0C4;
  --text-muted: #6B7E91;
  --accent-play: #4C7A17;
  --accent-play-hover: #3F6513;
  --accent-play-active: #375811;
  --accent-blue: #4CA3E8;
  --status-ok: #38B261;
  --status-warn: #E0A326;
  --status-danger: #D94444;
}

* {
  box-sizing: border-box;
}

html,
body {
  margin: 0;
  padding: 0;
  height: 100%;
  background: var(--bg-canvas);
  color: var(--text-primary);
  font-family: "Segoe UI", system-ui, -apple-system, BlinkMacSystemFont, sans-serif;
  font-size: 13px;
}

body {
  display: flex;
  flex-direction: column;
  overflow: hidden;
}

.mono {
  font-family: ui-monospace, "Cascadia Code", Consolas, monospace;
  font-variant-numeric: tabular-nums;
}

.muted {
  color: var(--text-muted);
}

.hidden {
  display: none;
}

.micro-label {
  font-size: 11px;
  font-weight: 700;
  letter-spacing: 0.06em;
  text-transform: uppercase;
  color: var(--text-secondary);
}

.topbar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 10px 14px;
  background: var(--bg-topbar);
  border-bottom: 1px solid var(--border);
}

.topbar-brand {
  display: flex;
  align-items: center;
  gap: 10px;
}

.brand-mark {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 28px;
  height: 28px;
  border-radius: 4px;
  background: var(--accent-play);
  color: var(--text-primary);
  font-weight: 700;
  font-size: 12px;
}

.topbar-title {
  font-weight: 700;
  letter-spacing: -0.015em;
  font-size: 14px;
}

.topbar-meta {
  font-size: 11px;
  color: var(--text-secondary);
}

.topbar-controls {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}

.control-group {
  display: inline-flex;
  gap: 4px;
}

.inline-field {
  display: inline-flex;
  align-items: center;
  gap: 6px;
}

.btn {
  border: 1px solid var(--border);
  border-radius: 4px;
  background: var(--bg-surface);
  color: var(--text-primary);
  padding: 5px 9px;
  font-size: 12px;
  font-weight: 600;
  cursor: pointer;
}

.btn:hover {
  background: var(--bg-surface-hover);
}

.btn.active {
  border-color: var(--accent-blue);
  color: var(--accent-blue);
}

.btn-primary {
  background: var(--accent-play);
  border-color: var(--accent-play);
  color: var(--text-primary);
}

.btn-primary:hover {
  background: var(--accent-play-hover);
}

.btn-primary:active {
  background: var(--accent-play-active);
}

.btn-danger {
  background: var(--status-danger);
  border-color: var(--status-danger);
  color: var(--text-primary);
}

.btn-xs {
  padding: 3px 8px;
  font-size: 11px;
}

.status-badge {
  display: inline-flex;
  align-items: center;
  padding: 3px 8px;
  border-radius: 4px;
  border: 1px solid var(--border);
  background: var(--bg-inset);
  color: var(--text-secondary);
  font-size: 11px;
  font-weight: 700;
}

.status-ok {
  border-color: var(--status-ok);
  color: var(--status-ok);
}

.status-warn {
  border-color: var(--status-warn);
  color: var(--status-warn);
}

.status-danger {
  border-color: var(--status-danger);
  color: var(--status-danger);
}

.workspace {
  flex: 1;
  min-height: 0;
  display: grid;
  grid-template-columns: 340px 1fr;
}

.sidebar {
  background: var(--bg-sidebar);
  border-right: 1px solid var(--border);
  padding: 10px;
  overflow-y: auto;
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.panel {
  background: var(--bg-surface);
  border: 1px solid var(--border);
  border-radius: 6px;
  padding: 10px;
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.panel-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
}

.toggle-grid {
  display: flex;
  flex-wrap: wrap;
  gap: 10px;
}

.check-row {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  color: var(--text-primary);
  font-size: 12px;
}

.well {
  background: var(--bg-inset);
  border: 1px solid var(--border-subtle);
  border-radius: 4px;
  padding: 6px 8px;
  font-size: 11px;
  color: var(--text-secondary);
}

.input-sim-row {
  display: flex;
  gap: 4px;
  flex-wrap: wrap;
}

.input-text,
.input-select,
.textarea {
  background: var(--bg-inset);
  border: 1px solid var(--border);
  border-radius: 4px;
  color: var(--text-primary);
  padding: 5px 7px;
  font-size: 12px;
}

.input-text:focus,
.input-select:focus,
.textarea:focus {
  outline: 1px solid var(--accent-blue);
  border-color: var(--accent-blue);
}

.textarea {
  width: 100%;
  resize: vertical;
}

.input-narrow {
  width: 68px;
}

.helper-text {
  font-size: 11px;
  color: var(--text-muted);
}

.latency-grid {
  display: grid;
  grid-template-columns: repeat(3, 1fr);
  gap: 6px;
}

.stack-field {
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.mock-form {
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.mock-flags {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 6px;
}

.list-well {
  display: flex;
  flex-direction: column;
  gap: 4px;
  max-height: 150px;
  overflow-y: auto;
}

.mock-item {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 6px;
  background: var(--bg-inset);
  border: 1px solid var(--border-subtle);
  border-radius: 4px;
  padding: 5px 7px;
  font-size: 11px;
}

.stage-column {
  min-width: 0;
  min-height: 0;
  display: flex;
  flex-direction: column;
}

.stage-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 6px 12px;
  background: var(--bg-topbar);
  border-bottom: 1px solid var(--border);
  font-size: 11px;
}

.stage-canvas {
  flex: 1;
  min-height: 0;
  background: var(--bg-inset);
  display: flex;
  align-items: center;
  justify-content: center;
  overflow: auto;
  padding: 12px;
}

.frame-shell {
  background: var(--bg-canvas);
  border: 1px solid var(--border);
  overflow: hidden;
  position: relative;
}

.preview-frame {
  border: 0;
  display: block;
  transform-origin: top left;
  background: transparent;
}

.inspector-dock {
  height: 230px;
  background: var(--bg-sidebar);
  border-top: 1px solid var(--border);
  display: flex;
  flex-direction: column;
}

.inspector-tabs {
  display: flex;
  align-items: center;
  gap: 2px;
  padding: 0 10px;
  background: var(--bg-topbar);
  border-bottom: 1px solid var(--border);
}

.tab-btn {
  background: transparent;
  border: 0;
  border-bottom: 2px solid transparent;
  color: var(--text-secondary);
  padding: 8px 10px;
  font-size: 12px;
  font-weight: 600;
  cursor: pointer;
}

.tab-btn.active {
  color: var(--text-primary);
  border-bottom-color: var(--accent-blue);
}

.tab-spacer {
  flex: 1;
}

.inspector-pane {
  flex: 1;
  min-height: 0;
  overflow: auto;
  padding: 6px 10px;
}

.data-table {
  width: 100%;
  border-collapse: collapse;
  font-size: 11px;
}

.data-table th,
.data-table td {
  text-align: left;
  padding: 4px 6px;
  border-bottom: 1px solid var(--border-subtle);
  vertical-align: top;
}

.data-table th {
  color: var(--text-secondary);
  font-size: 10px;
  letter-spacing: 0.06em;
}

.console-list {
  display: flex;
  flex-direction: column;
  gap: 4px;
  font-size: 11px;
}

.console-row {
  padding: 4px 6px;
  background: var(--bg-inset);
  border-left: 3px solid var(--border);
  border-radius: 2px;
}

.console-row.level-warn {
  border-left-color: var(--status-warn);
}

.console-row.level-error,
.console-row.level-csp_violation,
.console-row.level-network_blocked {
  border-left-color: var(--status-danger);
}

.console-row.level-info {
  border-left-color: var(--accent-blue);
}
"#;

/// Embedded strict-CSP Workbench UI controller (zero inline handlers, textContent only, 100% English).
pub const WORKBENCH_JS: &str = r#""use strict";

(function () {
  let lastState = null;
  let loadedFrameKey = "";
  let activeTab = "callbacks";
  let deliveredMessageSeq = 0;
  let previewFrameReady = false;
  let msgInputDirty = false;

  function deliverPendingMessages(messages) {
    if (!previewFrameReady || !Array.isArray(messages) || messages.length === 0) {
      return;
    }
    const frame = byId("wb-preview-frame");
    if (!frame || !frame.contentWindow) {
      return;
    }
    let deliveredCount = 0;
    for (let i = 0; i < messages.length; i += 1) {
      const rec = messages[i];
      const seq = Number(rec && rec.seq ? rec.seq : 0);
      if (seq <= deliveredMessageSeq) {
        continue;
      }
      let parsed = null;
      try {
        parsed = rec.payloadJson ? JSON.parse(rec.payloadJson) : null;
      } catch (_err) {
        parsed = null;
      }
      if (parsed !== null) {
        frame.contentWindow.postMessage(parsed, "*");
        deliveredCount += 1;
      }
      deliveredMessageSeq = seq;
    }
    if (deliveredCount > 0) {
      const status = byId("wb-msg-status");
      if (status) {
        status.textContent =
          deliveredCount === 1
            ? "Delivered SendNUIMessage (#" + String(deliveredMessageSeq) + ")"
            : "Delivered " + String(deliveredCount) + " SendNUIMessage(s) (#" + String(deliveredMessageSeq) + ")";
      }
    }
  }

  function byId(id) {
    return document.getElementById(id);
  }

  function apiJson(method, url, body) {
    const opts = {
      method: method,
      headers: { "Content-Type": "application/json" },
    };
    if (body !== undefined) {
      opts.body = typeof body === "string" ? body : JSON.stringify(body);
    }
    return window.fetch(url, opts).then(function (resp) {
      return resp.json().then(function (data) {
        if (!resp.ok) {
          throw new Error(data && data.error ? data.error : "HTTP " + resp.status);
        }
        return data;
      });
    });
  }

  function applyViewportFrame(viewport) {
    const shell = byId("wb-frame-shell");
    const frame = byId("wb-preview-frame");
    const canvas = document.querySelector(".stage-canvas");
    if (!shell || !frame || !canvas || !viewport) {
      return;
    }
    const lw = Math.max(320, Number(viewport.logicalWidth || 1920));
    const lh = Math.max(240, Number(viewport.logicalHeight || 1080));
    const availW = Math.max(240, canvas.clientWidth - 28);
    const availH = Math.max(180, canvas.clientHeight - 28);
    const fitScale = Math.min(1, availW / lw, availH / lh);

    shell.style.width = Math.round(lw * fitScale) + "px";
    shell.style.height = Math.round(lh * fitScale) + "px";
    frame.style.width = lw + "px";
    frame.style.height = lh + "px";
    frame.style.transform = "scale(" + fitScale.toFixed(4) + ")";
  }

  function renderMocks(mocks) {
    const container = byId("wb-mock-list");
    if (!container) {
      return;
    }
    container.replaceChildren();
    if (!Array.isArray(mocks) || mocks.length === 0) {
      const empty = document.createElement("div");
      empty.className = "helper-text";
      empty.textContent = "No mock callbacks configured.";
      container.appendChild(empty);
      return;
    }
    mocks.forEach(function (rule) {
      const row = document.createElement("div");
      row.className = "mock-item mono";
      const label = document.createElement("span");
      const tag = rule.forceTimeout ? "TIMEOUT" : rule.ok ? "OK" : "ERR";
      label.textContent = rule.callback + " [" + tag + "]";
      const del = document.createElement("button");
      del.type = "button";
      del.className = "btn btn-xs";
      del.textContent = "Delete";
      del.addEventListener("click", function () {
        apiJson("DELETE", "/api/mocks/" + encodeURIComponent(rule.callback))
          .then(refreshState)
          .catch(reportUiError);
      });
      row.appendChild(label);
      row.appendChild(del);
      container.appendChild(row);
    });
  }

  function renderCallbacks(records) {
    const tbody = byId("wb-callbacks-body");
    if (!tbody) {
      return;
    }
    tbody.replaceChildren();
    const list = Array.isArray(records) ? records.slice().reverse() : [];
    list.forEach(function (rec) {
      const tr = document.createElement("tr");
      const cells = [
        String(rec.seq),
        String(rec.callback),
        String(rec.status),
        String(rec.simulatedLatencyMs) + "ms",
        String(rec.requestJson || ""),
        String(rec.responseJson || "(pending)"),
      ];
      cells.forEach(function (val) {
        const td = document.createElement("td");
        td.textContent = val;
        tr.appendChild(td);
      });
      tbody.appendChild(tr);
    });
  }

  function renderConsole(entries) {
    const list = byId("wb-console-list");
    if (!list) {
      return;
    }
    list.replaceChildren();
    const items = Array.isArray(entries) ? entries.slice().reverse() : [];
    items.forEach(function (entry) {
      const row = document.createElement("div");
      row.className = "console-row level-" + String(entry.level || "log");
      const loc = entry.file ? " (" + entry.file + (entry.line ? ":" + entry.line : "") + ")" : "";
      row.textContent =
        "[" +
        String(entry.level || "log").toUpperCase() +
        "][" +
        String(entry.source || "nui") +
        "] " +
        String(entry.message || "") +
        loc;
      list.appendChild(row);
    });
  }

  function renderAudit(entries) {
    const tbody = byId("wb-audit-body");
    if (!tbody) {
      return;
    }
    tbody.replaceChildren();
    (Array.isArray(entries) ? entries : []).forEach(function (item) {
      const tr = document.createElement("tr");
      const cells = [
        String(item.relPath),
        String(item.contentType),
        String(item.sizeBytes) + " B",
        item.auditError ? "FAIL: " + item.auditError : "PASS",
      ];
      cells.forEach(function (val) {
        const td = document.createElement("td");
        td.textContent = val;
        tr.appendChild(td);
      });
      tbody.appendChild(tr);
    });
  }

  function renderState(state) {
    lastState = state;
    const meta = byId("wb-resource-meta");
    if (meta) {
      meta.textContent = state.resource + " (" + state.page + ") | layer=" + state.layer;
    }
    const urlEl = byId("wb-frame-url");
    if (urlEl) {
      urlEl.textContent = state.pageUrl;
    }
    const readout = byId("wb-viewport-readout");
    if (readout && state.viewport) {
      readout.textContent =
        state.viewport.physicalWidth +
        "x" +
        state.viewport.physicalHeight +
        " physical | " +
        state.viewport.logicalWidth +
        "x" +
        state.viewport.logicalHeight +
        " logical (" +
        Math.round(Number(state.viewport.dpiScale || 1) * 100) +
        "% DPI)";
    }
    const cspBadge = byId("wb-csp-badge");
    if (cspBadge) {
      const errs = Number(state.auditErrorCount || 0);
      cspBadge.textContent = errs === 0 ? "CSP PASS" : "CSP FAIL (" + errs + ")";
      cspBadge.className = "status-badge " + (errs === 0 ? "status-ok" : "status-danger");
    }
    const revBadge = byId("wb-reload-badge");
    if (revBadge) {
      revBadge.textContent = "Rev " + String(state.frameRev || 0);
    }

    document.querySelectorAll(".btn-preset").forEach(function (btn) {
      const isMatch = state.viewport && btn.dataset.preset === state.viewport.preset;
      btn.classList.toggle("active", Boolean(isMatch));
    });

    const dpiEl = byId("wb-dpi");
    if (dpiEl && state.viewport && document.activeElement !== dpiEl) {
      const targetVal = Number(state.viewport.dpiScale || 1).toFixed(2);
      let matched = false;
      for (let i = 0; i < dpiEl.options.length; i += 1) {
        if (Number(dpiEl.options[i].value).toFixed(2) === targetVal) {
          dpiEl.selectedIndex = i;
          matched = true;
          break;
        }
      }
      if (!matched) {
        const opt = document.createElement("option");
        opt.value = targetVal;
        opt.textContent = Math.round(Number(targetVal) * 100) + "%";
        dpiEl.appendChild(opt);
        dpiEl.value = targetVal;
      }
    }

    if (state.latency) {
      const latFields = [
        ["wb-lat-ms", state.latency.defaultLatencyMs],
        ["wb-timeout-ms", state.latency.defaultTimeoutMs],
        ["wb-jitter-ms", state.latency.jitterMs],
      ];
      latFields.forEach(function (pair) {
        const el = byId(pair[0]);
        if (el && document.activeElement !== el && pair[1] !== undefined) {
          el.value = String(pair[1]);
        }
      });
    }

    if (state.focus) {
      const fFocus = byId("wb-focus");
      const fCursor = byId("wb-cursor");
      const fKeep = byId("wb-keep-input");
      if (fFocus) fFocus.checked = Boolean(state.focus.hasFocus);
      if (fCursor) fCursor.checked = Boolean(state.focus.hasCursor);
      if (fKeep) fKeep.checked = Boolean(state.focus.keepInput);
      const routing = byId("wb-routing-summary");
      if (routing) {
        const kb = state.focus.keyboardToNui ? "NUI" : "Game";
        const ms = state.focus.mouseToNui ? "NUI" : "Game";
        const pass = state.focus.passToGame ? "Pass" : "Blocked";
        const lock =
          Number(state.focus.lockoutRemainingMs || 0) > 0
            ? " | Lockout " + state.focus.lockoutRemainingMs + "ms"
            : "";
        routing.textContent = "Keyboard: " + kb + " | Mouse: " + ms + " | Game: " + pass + lock;
      }
    }

    applyViewportFrame(state.viewport);
    renderMocks(state.mocks);
    renderCallbacks(state.callbacks);
    renderConsole(state.console);
    renderAudit(state.audit);

    const frame = byId("wb-preview-frame");
    const targetRev = Number(state.frameRev || 0);
    const frameKey = String(state.resource) + "/" + String(state.page) + ":" + String(targetRev);
    if (frame && loadedFrameKey !== frameKey) {
      loadedFrameKey = frameKey;
      previewFrameReady = false;
      frame.src = "/nui/" + state.resource + "/" + state.page + "?rev=" + String(targetRev);
    }

    if (Array.isArray(state.messages) && state.messages.length > 0) {
      const msgBox = byId("wb-msg-json");
      if (msgBox && !msgInputDirty && document.activeElement !== msgBox) {
        const latest = state.messages[state.messages.length - 1];
        if (latest && typeof latest.payloadJson === "string") {
          msgBox.value = latest.payloadJson;
        }
      }
      if (previewFrameReady) {
        deliverPendingMessages(state.messages);
      }
    }
  }

  function refreshState() {
    return apiJson("GET", "/api/state").then(renderState);
  }

  function reportUiError(err) {
    const status = byId("wb-msg-status");
    if (status) {
      status.textContent = "Error: " + String(err && err.message ? err.message : err);
    }
  }

  function selectTab(tab) {
    activeTab = tab;
    ["callbacks", "console", "audit"].forEach(function (name) {
      const btn = byId("wb-tab-" + name);
      const pane = byId("wb-pane-" + name);
      if (btn) btn.classList.toggle("active", name === tab);
      if (pane) pane.classList.toggle("hidden", name !== tab);
    });
  }

  function wireControls() {
    document.querySelectorAll(".btn-preset").forEach(function (btn) {
      btn.addEventListener("click", function () {
        const dpiEl = byId("wb-dpi");
        const dpi = dpiEl ? Number(dpiEl.value) : 1.0;
        apiJson("POST", "/api/viewport", { preset: btn.dataset.preset, dpiScale: dpi })
          .then(refreshState)
          .catch(reportUiError);
      });
    });

    const dpiEl = byId("wb-dpi");
    if (dpiEl) {
      dpiEl.addEventListener("change", function () {
        const preset = lastState && lastState.viewport ? lastState.viewport.preset : "1080p";
        apiJson("POST", "/api/viewport", { preset: preset, dpiScale: Number(dpiEl.value) })
          .then(refreshState)
          .catch(reportUiError);
      });
    }

    const reloadBtn = byId("wb-btn-reload");
    if (reloadBtn) {
      reloadBtn.addEventListener("click", function () {
        apiJson("POST", "/api/reload", {}).then(refreshState).catch(reportUiError);
      });
    }

    ["wb-focus", "wb-cursor", "wb-keep-input"].forEach(function (id) {
      const el = byId(id);
      if (el) {
        el.addEventListener("change", function () {
          apiJson("POST", "/api/focus", {
            hasFocus: Boolean(byId("wb-focus").checked),
            hasCursor: Boolean(byId("wb-cursor").checked),
            keepInput: Boolean(byId("wb-keep-input").checked),
          })
            .then(renderState)
            .catch(reportUiError);
        });
      }
    });

    const escBtn = byId("wb-btn-shift-esc");
    if (escBtn) {
      escBtn.addEventListener("click", function () {
        apiJson("POST", "/api/focus", { emergencyRelease: true })
          .then(renderState)
          .catch(reportUiError);
      });
    }

    function sendInputEvent(ev) {
      apiJson("POST", "/api/input", ev)
        .then(function (rec) {
          const frame = byId("wb-preview-frame");
          if (
            frame &&
            frame.contentWindow &&
            (rec.route === "nui_only" || rec.route === "nui_and_game")
          ) {
            frame.contentWindow.postMessage({ __wbInput: true, event: ev }, "*");
          }
          return refreshState();
        })
        .catch(reportUiError);
    }

    const simKeyBtn = byId("wb-btn-sim-key");
    if (simKeyBtn) {
      simKeyBtn.addEventListener("click", function () {
        const key = (byId("wb-sim-key").value || "Enter").trim();
        sendInputEvent({ kind: "key", key: key, code: key, pressed: true });
      });
    }
    const simClickBtn = byId("wb-btn-sim-click");
    if (simClickBtn) {
      simClickBtn.addEventListener("click", function () {
        sendInputEvent({ kind: "mouse_button", button: "left", pressed: true, x: 320, y: 240 });
      });
    }
    const simPadBtn = byId("wb-btn-sim-pad");
    if (simPadBtn) {
      simPadBtn.addEventListener("click", function () {
        sendInputEvent({ kind: "controller_button", button: "a", pressed: true });
      });
    }

    const frameEl = byId("wb-preview-frame");
    if (frameEl) {
      frameEl.addEventListener("load", function () {
        previewFrameReady = true;
        if (lastState && Array.isArray(lastState.messages)) {
          deliverPendingMessages(lastState.messages);
        }
      });
    }

    const msgBoxEl = byId("wb-msg-json");
    if (msgBoxEl) {
      msgBoxEl.addEventListener("input", function () {
        msgInputDirty = true;
      });
    }

    const sendMsgBtn = byId("wb-btn-send-msg");
    if (sendMsgBtn) {
      sendMsgBtn.addEventListener("click", function () {
        msgInputDirty = true;
        const raw = byId("wb-msg-json").value.trim();
        let parsed = null;
        try {
          parsed = JSON.parse(raw);
        } catch (err) {
          reportUiError(err);
          return;
        }
        apiJson("POST", "/api/message", { payload: parsed })
          .then(function (rec) {
            const seq = Number(rec && rec.seq ? rec.seq : 0);
            if (seq > deliveredMessageSeq) {
              deliveredMessageSeq = seq;
            }
            const frame = byId("wb-preview-frame");
            if (frame && frame.contentWindow) {
              frame.contentWindow.postMessage(parsed, "*");
            }
            byId("wb-msg-status").textContent = "Delivered SendNUIMessage";
            return refreshState();
          })
          .catch(reportUiError);
      });
    }

    const latBtn = byId("wb-btn-apply-latency");
    if (latBtn) {
      latBtn.addEventListener("click", function () {
        apiJson("POST", "/api/latency", {
          defaultLatencyMs: Number(byId("wb-lat-ms").value || 0),
          defaultTimeoutMs: Number(byId("wb-timeout-ms").value || 5000),
          jitterMs: Number(byId("wb-jitter-ms").value || 0),
        })
          .then(refreshState)
          .catch(reportUiError);
      });
    }

    const mockBtn = byId("wb-btn-save-mock");
    if (mockBtn) {
      mockBtn.addEventListener("click", function () {
        const name = byId("wb-mock-name").value.trim();
        const respRaw = byId("wb-mock-resp").value.trim() || "{}";
        const latVal = byId("wb-mock-lat").value.trim();
        const body = {
          callback: name,
          responseJson: respRaw,
          ok: Boolean(byId("wb-mock-ok").checked),
          forceTimeout: Boolean(byId("wb-mock-timeout").checked),
        };
        if (latVal !== "") {
          body.latencyMs = Number(latVal);
        }
        apiJson("POST", "/api/mocks", body).then(refreshState).catch(reportUiError);
      });
    }

    byId("wb-tab-callbacks").addEventListener("click", function () {
      selectTab("callbacks");
    });
    byId("wb-tab-console").addEventListener("click", function () {
      selectTab("console");
    });
    byId("wb-tab-audit").addEventListener("click", function () {
      selectTab("audit");
    });
    byId("wb-btn-clear-inspector").addEventListener("click", function () {
      const endpoint = activeTab === "console" ? "/api/console" : "/api/callbacks";
      apiJson("DELETE", endpoint).then(refreshState).catch(reportUiError);
    });
  }

  window.addEventListener("message", function (event) {
    const frame = byId("wb-preview-frame");
    if (!frame || event.source !== frame.contentWindow || event.origin !== "null") {
      return;
    }
    let msg = event.data;
    if (typeof msg === "string") {
      try {
        msg = JSON.parse(msg);
      } catch (_err) {
        return;
      }
    }
    if (!msg || typeof msg !== "object") {
      return;
    }
    if (msg.__wbConsole === true) {
      apiJson("POST", "/api/console", {
        level: String(msg.level || "log"),
        source: String(msg.source || "nui-frame"),
        message: String(msg.message || ""),
        file: msg.file ? String(msg.file) : undefined,
        line: typeof msg.line === "number" ? msg.line : undefined,
      })
        .then(refreshState)
        .catch(reportUiError);
      return;
    }
    if (typeof msg.callback === "string") {
      const reqId = Number(msg.reqId || 0);
      apiJson("POST", "/api/callback", {
        callback: msg.callback,
        reqId: reqId,
        payload: msg.payload !== undefined ? msg.payload : {},
      })
        .then(function (rec) {
          if (rec.status !== "pending") {
            let parsed = null;
            try {
              parsed = rec.responseJson ? JSON.parse(rec.responseJson) : null;
            } catch (_err) {
              parsed = null;
            }
            frame.contentWindow.postMessage(
              {
                __nuiReply: true,
                reqId: reqId,
                ok: rec.status === "completed",
                data: parsed,
              },
              "*"
            );
          } else {
            const rawLat = Number(rec.simulatedLatencyMs || 50);
            const rawTimeout = Number(rec.timeoutMs || 5000);
            const waitMs = Math.max(10, Math.min(30000, Math.min(rawLat, rawTimeout)));
            let attempts = 0;
            function pollReply() {
              attempts += 1;
              apiJson("GET", "/api/callbacks")
                .then(function (all) {
                  const found = all.find(function (r) {
                    return r.seq === rec.seq;
                  });
                  if (found && found.status === "pending" && attempts < 10) {
                    window.setTimeout(pollReply, 40);
                    return null;
                  }
                  let parsed = null;
                  if (found && found.responseJson) {
                    try {
                      parsed = JSON.parse(found.responseJson);
                    } catch (_err) {
                      parsed = null;
                    }
                  }
                  frame.contentWindow.postMessage(
                    {
                      __nuiReply: true,
                      reqId: reqId,
                      ok: Boolean(found && found.status === "completed"),
                      data: parsed,
                    },
                    "*"
                  );
                  return refreshState();
                })
                .catch(reportUiError);
            }
            window.setTimeout(pollReply, waitMs + 15);
          }
          return refreshState();
        })
        .catch(function (err) {
          frame.contentWindow.postMessage(
            { __nuiReply: true, reqId: reqId, ok: false, data: { error: String(err.message || err) } },
            "*"
          );
          refreshState();
        });
    }
  });

  window.addEventListener("resize", function () {
    if (lastState && lastState.viewport) {
      applyViewportFrame(lastState.viewport);
    }
  });

  wireControls();
  refreshState().catch(reportUiError);
  window.setInterval(function () {
    refreshState().catch(function () {});
  }, 800);
})();
"#;

/// Strict-CSP external probe script loaded inside previewed NUI frames in local HTTP mode
/// to capture console logs, uncaught exceptions, CSP violations, and simulated input events.
pub const WORKBENCH_PROBE_JS: &str = r#""use strict";

(function () {
  function reportConsole(level, message, file, line) {
    if (window.parent && window.parent !== window) {
      window.parent.postMessage(
        {
          __wbConsole: true,
          level: level,
          source: "nui-frame",
          message: String(message || ""),
          file: file ? String(file) : "",
          line: typeof line === "number" ? line : 0,
        },
        "*"
      );
    }
  }

  ["log", "info", "warn", "error"].forEach(function (level) {
    const orig = console[level];
    if (typeof orig !== "function") {
      return;
    }
    console[level] = function () {
      const parts = [];
      for (let i = 0; i < arguments.length; i += 1) {
        const arg = arguments[i];
        if (typeof arg === "object" && arg !== null) {
          try {
            parts.push(JSON.stringify(arg));
          } catch (_e) {
            parts.push(String(arg));
          }
        } else {
          parts.push(String(arg));
        }
      }
      reportConsole(level, parts.join(" "));
      return orig.apply(console, arguments);
    };
  });

  window.addEventListener("error", function (event) {
    reportConsole(
      "error",
      event.message || "Uncaught script error",
      event.filename || "",
      event.lineno || 0
    );
  });

  window.addEventListener("unhandledrejection", function (event) {
    reportConsole("error", "Unhandled rejection: " + String(event.reason || "unknown"));
  });

  document.addEventListener("securitypolicyviolation", function (event) {
    reportConsole(
      "csp_violation",
      "Blocked " +
        String(event.violatedDirective || "directive") +
        " -> " +
        String(event.blockedURI || "inline"),
      event.sourceFile || "",
      event.lineNumber || 0
    );
  });

  window.addEventListener("message", function (event) {
    const data = event.data;
    if (!data || typeof data !== "object" || data.__wbInput !== true || !data.event) {
      return;
    }
    const ev = data.event;
    if (ev.kind === "key") {
      const type = ev.pressed === false ? "keyup" : "keydown";
      window.dispatchEvent(
        new KeyboardEvent(type, {
          key: String(ev.key || ""),
          code: String(ev.code || ev.key || ""),
          shiftKey: Boolean(ev.shift),
          ctrlKey: Boolean(ev.ctrl),
          altKey: Boolean(ev.alt),
          bubbles: true,
        })
      );
    } else if (ev.kind === "mouse_button") {
      const type = ev.pressed === false ? "mouseup" : "mousedown";
      const target = document.elementFromPoint(Number(ev.x || 0), Number(ev.y || 0)) || document.body;
      if (target) {
        target.dispatchEvent(
          new MouseEvent(type, {
            clientX: Number(ev.x || 0),
            clientY: Number(ev.y || 0),
            bubbles: true,
          })
        );
      }
    } else if (ev.kind === "controller_button" || ev.kind === "controller_axis") {
      window.dispatchEvent(new CustomEvent("americasm:controller", { detail: ev }));
    }
  });
})();
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_nui::security::audit_nui_asset_csp;

    #[test]
    fn embedded_workbench_ui_passes_strict_csp_and_flat_industrial_design() {
        audit_nui_asset_csp("workbench.html", WORKBENCH_HTML).expect("workbench.html CSP");
        audit_nui_asset_csp("workbench.css", WORKBENCH_CSS).expect("workbench.css CSP");
        audit_nui_asset_csp("workbench.js", WORKBENCH_JS).expect("workbench.js CSP");
        audit_nui_asset_csp("workbench-probe.js", WORKBENCH_PROBE_JS)
            .expect("workbench-probe.js CSP");

        let css_findings = crate::validate::lint_flat_industrial_css(WORKBENCH_CSS);
        assert!(css_findings.is_empty(), "CSS lint failed: {css_findings:?}");

        let lower_css = WORKBENCH_CSS.to_ascii_lowercase();
        assert!(!lower_css.contains("gradient"), "CSS must have zero gradients");
        assert!(
            !lower_css.contains("box-shadow"),
            "CSS must have zero box-shadow glows"
        );
        assert!(
            !WORKBENCH_JS.contains("innerHTML") && !WORKBENCH_PROBE_JS.contains("innerHTML"),
            "JS must never use innerHTML"
        );
    }

    #[test]
    fn frame_preview_csp_uses_exact_loopback_origin_not_self_and_js_bridge_parity_holds() {
        let csp = workbench_frame_preview_csp(40180);
        assert!(csp.contains("script-src http://127.0.0.1:40180;"));
        assert!(csp.contains("style-src http://127.0.0.1:40180;"));
        assert!(csp.contains("img-src http://127.0.0.1:40180 data:;"));
        assert!(csp.contains("font-src http://127.0.0.1:40180;"));
        assert!(csp.contains("connect-src http://127.0.0.1:40180;"));
        assert!(csp.contains("frame-ancestors http://127.0.0.1:40180;"));
        assert!(csp.contains("sandbox allow-scripts allow-forms;"));
        assert!(
            !csp.contains("'self'"),
            "sandboxed opaque-origin preview CSP must never use 'self'"
        );

        // Verify WORKBENCH_JS enforces opaque null origin, parses JSON strings, bounds poll by
        // min(latency, timeout), and syncs #wb-dpi + latency inputs from state.
        assert!(WORKBENCH_JS.contains(r#"event.origin !== "null""#));
        assert!(WORKBENCH_JS.contains(r#"typeof msg === "string""#));
        assert!(WORKBENCH_JS.contains("Math.min(rawLat, rawTimeout)"));
        assert!(WORKBENCH_JS.contains("state.viewport.dpiScale"));
        assert!(WORKBENCH_JS.contains("state.latency.defaultLatencyMs"));
        assert!(WORKBENCH_JS.contains("state.latency.defaultTimeoutMs"));
        assert!(WORKBENCH_JS.contains("state.latency.jitterMs"));
        assert!(WORKBENCH_JS.contains("deliverPendingMessages"));
        assert!(WORKBENCH_JS.contains(r#"frameEl.addEventListener("load""#));
    }

    #[test]
    fn watcher_spawn_failure_cleans_up_http_listener_immediately() {
        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let session = WorkbenchSession::open(&repo_root.join("resources/americasm-lib"))
            .expect("open americasm-lib workbench session");
        let mut bound_addr = None;
        let err = WorkbenchServerHandle::start_with_session_inner(
            session,
            0,
            true,
            100,
            Some(&mut bound_addr),
            |_task| Err(std::io::Error::other("injected watcher spawn failure")),
        )
        .err()
        .expect("start_with_session_inner must fail when watcher spawn fails");
        assert!(
            err.contains("injected watcher spawn failure"),
            "unexpected error: {err}"
        );
        let addr = bound_addr.expect("listener must have bound before watcher spawn");
        // If the HTTP thread were leaked, re-binding the exact loopback port would fail.
        let rebound = TcpListener::bind(addr).expect(
            "bound loopback listener must be released immediately after watcher spawn failure",
        );
        drop(rebound);
    }

    #[test]
    fn shutdown_cancels_long_poll_interval_immediately() {
        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let session = WorkbenchSession::open(&repo_root.join("resources/americasm-lib"))
            .expect("open americasm-lib workbench session");
        let mut handle = WorkbenchServerHandle::start_with_session(session, 0, true, 60_000)
            .expect("start workbench with 60s poll interval");
        let addr = handle.addr();
        // Give the watcher thread time to enter wait_timeout(60s).
        thread::sleep(Duration::from_millis(40));
        let started = Instant::now();
        handle.shutdown();
        let elapsed = started.elapsed();
        // Waking the poll thread takes microseconds; not waking it takes the full 60 s. 20 s sits
        // far from both, so a stalled runner cannot fail this and the bug cannot pass it.
        assert!(
            elapsed < Duration::from_secs(20),
            "shutdown must wake sleeping poll thread immediately instead of waiting 60s (took {elapsed:?})"
        );
        let rebound = TcpListener::bind(addr).expect("port must be free immediately after shutdown");
        drop(rebound);
    }

    /// An accepted socket that is still non-blocking (what BSD and macOS hand over) must not turn
    /// a request that arrives in pieces into a 400 and a reset connection.
    #[test]
    fn a_request_that_arrives_in_pieces_is_read_whole_from_a_nonblocking_socket() {
        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let session = WorkbenchSession::open(&repo_root.join("resources/americasm-lib"))
            .expect("open americasm-lib workbench session");
        let session = Arc::new(Mutex::new(session));
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let addr = listener.local_addr().expect("addr");
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(addr).expect("connect");
            stream
                .write_all(b"GET /workbench.css HTTP/1.1\r\nHost: 127.0.0.1\r\n")
                .expect("write head");
            stream.flush().expect("flush");
            // The rest of the request is late; a read that does not wait for it sees half a head.
            thread::sleep(Duration::from_millis(300));
            stream
                .write_all(b"Connection: close\r\n\r\n")
                .expect("write tail");
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).expect("read response");
            String::from_utf8_lossy(&raw).into_owned()
        });
        let (stream, _) = listener.accept().expect("accept");
        stream
            .set_nonblocking(true)
            .expect("non-blocking, as BSD accept leaves it");
        handle_http_connection(stream, addr, Instant::now(), &session);
        let response = client.join().expect("client thread");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    }
}
