//! Real-browser stress run for the NUI host: one WebView2 browser, N resource pages as iframes.
//!
//! ```text
//! cargo run -p americasm-nui --example nui_stress --release -- [--out <file.json>] [--sizes 1,16,32]
//! ```
//!
//! For every page count N it starts a fresh child process (clean browser, clean profile),
//! which opens an off-screen, never-activated window, attaches the live WebView2 backend with an
//! in-memory asset resolver, mounts N generated pages and measures: time until every page has
//! loaded and called back, per-page load time, browser process memory and CPU, message round
//! trips (small and 60 KiB), callback strict mode across resources, focus lease fallback,
//! localStorage isolation and cleanup. Prints a table and writes JSON (default
//! `D:/am-scratch/nui-stress-results.json`).

#[cfg(not(windows))]
fn main() {
    println!("nui_stress needs Windows and the WebView2 runtime; nothing to do on this platform.");
}

#[cfg(windows)]
fn main() {
    std::process::exit(win::main());
}

#[cfg(windows)]
mod win {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fmt::Write as _;
    use std::io::{BufRead, BufReader};
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use americasm_nui::{
        AssetResolver, BrowserProcessStats, NUI_REFERRER_POLICY, NUI_X_CONTENT_TYPE_OPTIONS,
        NuiCallbackRequest, NuiCallbackRoute, NuiError, NuiFrameOptions, NuiLayer, NuiManager,
        STRICT_NUI_FRAME_CSP, ShellStats, VirtualAssetResponse, VirtualHostMapper,
        browser_process_id, browser_process_stats, last_shell_stats, mime_type_for_path,
    };
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow, MSG,
        PM_REMOVE, PeekMessageW, RegisterClassW, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage,
        UnregisterClassW, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
    };

    const DEFAULT_OUT: &str = "D:/am-scratch/nui-stress-results.json";
    const DEFAULT_SIZES: [usize; 6] = [1, 16, 17, 32, 50, 100];
    const STAGE_TIMEOUT: Duration = Duration::from_secs(60);
    const CHILD_TIMEOUT: Duration = Duration::from_secs(420);
    const SHELL_HOST: &str = "https://americasm-nui.local/";
    /// Where the page shim is served in this harness (the file itself is found at run time).
    const SHIM_PATH: &str = "page-shim/nui.js";
    /// 60 KiB of padding: the message stays under `MAX_NUI_MESSAGE_BYTES` (64 KiB).
    const LARGE_PAD: usize = 60 * 1024;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    pub fn main() -> i32 {
        let args: Vec<String> = std::env::args().collect();
        let arg = |name: &str| {
            args.iter()
                .position(|a| a == name)
                .and_then(|i| args.get(i + 1))
                .cloned()
        };
        if let Some(n) = arg("--single") {
            let Ok(n) = n.parse::<usize>() else {
                eprintln!("--single needs a page count");
                return 2;
            };
            let out = arg("--child-out").unwrap_or_else(|| format!("nui-stress-{n}.json"));
            return match run_single(n) {
                Ok(run) => {
                    if let Err(e) = std::fs::write(&out, run.json) {
                        eprintln!("cannot write {out}: {e}");
                        return 1;
                    }
                    println!("ROW\t{}", run.row);
                    if let Some(problems) = run.problems {
                        eprintln!("CHECKS FAILED (N={n}): {problems}");
                        return 1;
                    }
                    0
                }
                Err(e) => {
                    eprintln!("FAILED (N={n}): {e}");
                    1
                }
            };
        }
        let out = arg("--out").unwrap_or_else(|| DEFAULT_OUT.to_owned());
        let sizes: Vec<usize> = arg("--sizes")
            .map(|s| s.split(',').filter_map(|v| v.trim().parse().ok()).collect())
            .unwrap_or_else(|| DEFAULT_SIZES.to_vec());
        run_parent(&out, &sizes)
    }

    // ---------------------------------------------------------------- parent

    fn run_parent(out: &str, sizes: &[usize]) -> i32 {
        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("cannot find own exe: {e}");
                return 1;
            }
        };
        let machine = machine_info();
        println!("machine: {}", machine.summary);
        let mut rows = Vec::new();
        let mut runs = Vec::new();
        let mut failures = 0;
        for &n in sizes {
            // A run whose browser never got ready is tried again (a cold
            // start can trip the host's shell ready timeout); every attempt is recorded.
            let mut attempts = Vec::new();
            let mut done = None;
            for attempt in 1..=3 {
                let (ok, row, json) = run_child(&exe, n, attempt);
                attempts.push(ok || row.is_some());
                if row.is_some() {
                    done = Some((ok, row, json));
                    break;
                }
            }
            let failed_starts = attempts.iter().filter(|a| !**a).count();
            match done {
                Some((ok, Some(row), Some(json))) => {
                    if !ok {
                        failures += 1;
                    }
                    rows.push(row);
                    runs.push(json.replacen(
                        '{',
                        &format!("{{\"failed_browser_starts_before\":{failed_starts},"),
                        1,
                    ));
                }
                _ => {
                    failures += 1;
                    runs.push(format!(
                        r#"{{"pages":{n},"failed":true,"failed_browser_starts":{failed_starts}}}"#
                    ));
                }
            }
        }

        println!();
        println!("{}", table_header());
        for r in &rows {
            println!("{r}");
        }
        let json = format!(
            "{{\"machine\":{},\"runs\":[{}]}}\n",
            machine.json,
            runs.join(",")
        );
        match std::fs::write(out, json) {
            Ok(()) => println!("results: {out}"),
            Err(e) => {
                eprintln!("cannot write {out}: {e}");
                return 1;
            }
        }
        if failures > 0 {
            eprintln!("{failures} run(s) failed");
            1
        } else {
            0
        }
    }

    /// Runs one page count in a fresh process; returns (exit ok, table row, JSON).
    fn run_child(exe: &Path, n: usize, attempt: usize) -> (bool, Option<String>, Option<String>) {
        let child_out = std::env::temp_dir().join(format!(
            "nui-stress-{}-{n}-{attempt}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&child_out);
        println!("-- N={n}: attempt {attempt}");
        let mut child = match Command::new(exe)
            .arg("--single")
            .arg(n.to_string())
            .arg("--child-out")
            .arg(&child_out)
            .stdout(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                eprintln!("cannot start run N={n}: {e}");
                return (false, None, None);
            }
        };
        let stdout = child.stdout.take();
        let reader = std::thread::spawn(move || {
            let mut row = None;
            if let Some(s) = stdout {
                for line in BufReader::new(s).lines().map_while(Result::ok) {
                    if let Some(r) = line.strip_prefix("ROW\t") {
                        row = Some(r.to_owned());
                    } else {
                        println!("   {line}");
                    }
                }
            }
            row
        });
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) if started.elapsed() > CHILD_TIMEOUT => {
                    eprintln!("run N={n} exceeded {CHILD_TIMEOUT:?}; stopping it");
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(_) => break None,
            }
        };
        let row = reader.join().ok().flatten();
        let json = std::fs::read_to_string(&child_out).ok();
        let _ = std::fs::remove_file(&child_out);
        let ok = status.is_some_and(|st| st.success());
        (ok, row.filter(|_| json.is_some()), json)
    }

    fn table_header() -> String {
        format!(
            "{:>4} {:>8} {:>8} {:>8} {:>8} {:>5} {:>9} {:>9} {:>8} {:>8} {:>8} {:>8} {:>9} {:>7} {:>6} {:>6} {:>8}",
            "N",
            "shell_ms",
            "all_ms",
            "load_p50",
            "load_max",
            "procs",
            "ws_MiB",
            "priv_MiB",
            "cpu_ms",
            "rtt_p50",
            "rtt_max",
            "big_rtt",
            "gpu_MiB",
            "storage",
            "cross",
            "focus",
            "after_MiB"
        )
    }

    struct Machine {
        summary: String,
        json: String,
    }

    fn run_hidden(program: &str, args: &[&str]) -> String {
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    }

    fn reg_value(key: &str, value: &str) -> String {
        let out = run_hidden("reg", &["query", key, "/v", value]);
        out.lines()
            .find_map(|l| {
                let l = l.trim();
                l.strip_prefix(value).map(|rest| {
                    let rest = rest.trim_start();
                    // "<type>    <data>"
                    rest.split_once(char::is_whitespace)
                        .map_or("", |(_, d)| d.trim())
                        .to_owned()
                })
            })
            .unwrap_or_default()
    }

    fn machine_info() -> Machine {
        let cpu = reg_value(
            r"HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\0",
            "ProcessorNameString",
        );
        let nt = r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion";
        let build = reg_value(nt, "CurrentBuild");
        let ubr = reg_value(nt, "UBR");
        let ubr = u64::from_str_radix(ubr.trim_start_matches("0x"), 16)
            .map(|v| v.to_string())
            .unwrap_or(ubr);
        let product = reg_value(nt, "DisplayVersion");
        let ps = run_hidden(
            "powershell",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "'RAM=' + (Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory; \
                 Get-CimInstance Win32_VideoController | ForEach-Object { 'GPU=' + $_.Name }; \
                 'CORES=' + (Get-CimInstance Win32_Processor | Measure-Object -Property NumberOfLogicalProcessors -Sum).Sum",
            ],
        );
        let mut ram: u64 = 0;
        let mut gpus = Vec::new();
        let mut cores = String::new();
        for line in ps.lines() {
            let line = line.trim();
            if let Some(v) = line.strip_prefix("RAM=") {
                ram = v.trim().parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("GPU=") {
                gpus.push(v.trim().to_owned());
            } else if let Some(v) = line.strip_prefix("CORES=") {
                cores = v.trim().to_owned();
            }
        }
        let ram_gib = ram as f64 / (1024.0 * 1024.0 * 1024.0);
        let windows = format!("Windows {product} build {build}.{ubr}");
        let summary = format!(
            "{cpu} ({cores} logical), {ram_gib:.1} GiB RAM, {windows}, GPU: {}",
            gpus.join(" / ")
        );
        let gpus_json: Vec<String> = gpus.iter().map(|g| jstr(g)).collect();
        let json = format!(
            "{{\"cpu\":{},\"logical_cpus\":{},\"ram_bytes\":{ram},\"windows\":{},\"gpus\":[{}]}}",
            jstr(&cpu),
            if cores.is_empty() {
                "null".to_owned()
            } else {
                cores
            },
            jstr(&windows),
            gpus_json.join(",")
        );
        Machine { summary, json }
    }

    // ---------------------------------------------------------------- child

    struct RunOut {
        row: String,
        json: String,
        /// Set when a functional check failed (the measurements are still reported).
        problems: Option<String>,
    }

    fn res_name(i: usize) -> String {
        format!("res-{i}")
    }

    fn page_url(i: usize) -> String {
        format!("{SHELL_HOST}{}/index.html", res_name(i))
    }

    const PAGE_CSS: &str = "html,body{margin:0;background:transparent;color:#ddd;font:12px sans-serif}\n#s{position:absolute;left:4px;top:4px}\n";

    const PAGE_JS: &str = r#""use strict";
(function () {
  var res = GetParentResourceName();
  var key = "nui-stress:" + res;
  var storageOk = false;
  var foreign = 0;
  try {
    localStorage.setItem(key, res);
    for (var i = 0; i < localStorage.length; i++) {
      var k = localStorage.key(i);
      if (k !== key && k.indexOf("nui-stress:") === 0) {
        foreign++;
      }
    }
    if (res !== "res-0" && localStorage.getItem("nui-stress:res-0") !== null) {
      foreign++;
    }
    storageOk = localStorage.getItem(key) === res && foreign === 0;
  } catch (_e) {
    storageOk = false;
  }
  function post(cb, body) {
    return fetch("https://" + res + "/" + cb, { method: "POST", body: JSON.stringify(body) });
  }
  var s = document.getElementById("s");
  if (s) {
    s.textContent = res;
  }
  post("ready", { res: res, t: performance.now(), storageOk: storageOk, foreign: foreign });
  window.addEventListener("message", function (e) {
    var d = e.data;
    if (typeof d === "string") {
      try {
        d = JSON.parse(d);
      } catch (_e) {
        return;
      }
    }
    if (!d || typeof d !== "object") {
      return;
    }
    if (d.op === "ping") {
      post("pong", { seq: d.seq, pad: d.pad || "", padLen: (d.pad || "").length });
    } else if (d.op === "cross") {
      fetch("https://" + d.target + "/whoami", { method: "POST", body: "{}" }).then(function (r) {
        return r.text().then(function (text) {
          return r.json().then(
            function () { return false; },
            function (err) { return err && err.name === "SyntaxError"; }
          ).then(function (jsonRejected) {
            post("crossResult", {
              target: d.target,
              status: r.status,
              ok: r.ok,
              textLen: text.length,
              jsonRejected: jsonRejected,
            });
          });
        });
      }, function (err) {
        post("crossResult", { target: d.target, status: -1, error: String(err) });
      });
    }
  });
})();
"#;

    fn page_html(res: &str) -> String {
        format!(
            "<!doctype html>\n<html><head><meta charset=\"utf-8\"><title>{res}</title>\n\
             <link rel=\"stylesheet\" href=\"style.css\">\n\
             <script src=\"{SHELL_HOST}{SHIM_PATH}\"></script>\n\
             <script src=\"app.js\"></script>\n\
             </head><body><div id=\"s\"></div></body></html>\n"
        )
    }

    /// The compat resource's page shim: the one `.js` file in `resources/americasm-compat-*/nui/`.
    fn find_page_shim() -> Result<PathBuf, String> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources");
        let dirs = std::fs::read_dir(&root).map_err(|e| format!("{}: {e}", root.display()))?;
        for dir in dirs.flatten() {
            let name = dir.file_name().to_string_lossy().into_owned();
            if !name.starts_with("americasm-compat-") {
                continue;
            }
            let Ok(files) = std::fs::read_dir(dir.path().join("nui")) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                let is_shim = path.extension().is_some_and(|e| e == "js")
                    && !path.to_string_lossy().ends_with(".test.cjs");
                if is_shim {
                    return Ok(path);
                }
            }
        }
        Err(format!("no page shim under {}", root.display()))
    }

    fn asset(rel: &str, body: Vec<u8>) -> VirtualAssetResponse {
        VirtualAssetResponse {
            content_type: mime_type_for_path(rel),
            csp_header: STRICT_NUI_FRAME_CSP,
            x_content_type_options: NUI_X_CONTENT_TYPE_OPTIONS,
            referrer_policy: NUI_REFERRER_POLICY,
            blake3_hex: blake3::hash(&body).to_hex().to_string(),
            body,
        }
    }

    /// When the browser asked for the shell page, for the report of a failed start.
    type ShellRequests = Arc<Mutex<Vec<(Instant, String)>>>;

    fn make_resolver(
        shim: Arc<Vec<u8>>,
        requests: Arc<AtomicU64>,
        shell_requests: ShellRequests,
    ) -> AssetResolver {
        Arc::new(move |url: &str| {
            requests.fetch_add(1, Ordering::Relaxed);
            if let Some(shell) = VirtualHostMapper::resolve_host_shell(url) {
                if let Ok(mut log) = shell_requests.lock() {
                    log.push((Instant::now(), url.replace(SHELL_HOST, "")));
                }
                return Ok(shell);
            }
            let clean = url.split(['?', '#']).next().unwrap_or("");
            let Some(rel) = clean.strip_prefix(SHELL_HOST) else {
                return Err(NuiError::AssetNotFound(url.to_owned()));
            };
            if rel == SHIM_PATH {
                return Ok(asset(rel, shim.as_ref().clone()));
            }
            let (res, file) = rel.split_once('/').unwrap_or((rel, ""));
            let valid_res = res
                .strip_prefix("res-")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            if !valid_res {
                return Err(NuiError::AssetNotFound(url.to_owned()));
            }
            match file {
                "index.html" => Ok(asset(rel, page_html(res).into_bytes())),
                "app.js" => Ok(asset(rel, PAGE_JS.as_bytes().to_vec())),
                "style.css" => Ok(asset(rel, PAGE_CSS.as_bytes().to_vec())),
                _ => Err(NuiError::AssetNotFound(url.to_owned())),
            }
        })
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, w, l) }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// An off-screen top-level window that is shown without ever being activated.
    struct OffscreenWindow {
        hwnd: HWND,
        class: Vec<u16>,
    }

    impl OffscreenWindow {
        fn create() -> Result<Self, String> {
            let class = wide(&format!("AmericasmNuiStress{}", std::process::id()));
            let title = wide("nui stress (off-screen)");
            unsafe {
                let hinst = GetModuleHandleW(std::ptr::null());
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(wndproc),
                    hInstance: hinst,
                    lpszClassName: class.as_ptr(),
                    ..std::mem::zeroed()
                };
                if RegisterClassW(&wc) == 0 {
                    return Err("RegisterClassW failed".to_owned());
                }
                let hwnd = CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    class.as_ptr(),
                    title.as_ptr(),
                    WS_POPUP,
                    -32000,
                    -32000,
                    1280,
                    720,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    hinst,
                    std::ptr::null(),
                );
                if hwnd.is_null() {
                    UnregisterClassW(class.as_ptr(), hinst);
                    return Err("CreateWindowExW failed".to_owned());
                }
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                Ok(Self { hwnd, class })
            }
        }
    }

    impl Drop for OffscreenWindow {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
                let hinst = GetModuleHandleW(std::ptr::null());
                let _ = UnregisterClassW(self.class.as_ptr(), hinst);
            }
            pump_messages();
        }
    }

    fn pump_messages() {
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    /// What the pages reported back.
    #[derive(Default)]
    struct Observed {
        loaded_ms: BTreeMap<String, u64>,
        slow: BTreeSet<String>,
        ready_at: BTreeMap<String, Duration>,
        storage_ok: BTreeMap<String, bool>,
        pongs: BTreeMap<u64, (Instant, usize)>,
        cross: BTreeMap<String, (i64, bool, i64)>,
        refused: u64,
        dispatched_cross: u64,
        callbacks: u64,
        bad_callbacks: Vec<String>,
    }

    struct Ctx {
        mgr: NuiManager,
        obs: Observed,
        mount_at: Instant,
        names: BTreeSet<String>,
    }

    fn json_u64(raw: &str, field: &str) -> Option<u64> {
        let pat = format!("\"{field}\":");
        let at = raw.find(&pat)? + pat.len();
        let digits: String = raw[at..].chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    }

    fn json_i64(raw: &str, field: &str) -> Option<i64> {
        let pat = format!("\"{field}\":");
        let at = raw.find(&pat)? + pat.len();
        let digits: String = raw[at..]
            .chars()
            .enumerate()
            .take_while(|(i, c)| c.is_ascii_digit() || (*i == 0 && *c == '-'))
            .map(|(_, c)| c)
            .collect();
        digits.parse().ok()
    }

    fn json_str(raw: &str, field: &str) -> Option<String> {
        let pat = format!("\"{field}\":\"");
        let at = raw.find(&pat)? + pat.len();
        let end = raw[at..].find('"')?;
        Some(raw[at..at + end].to_owned())
    }

    impl Ctx {
        /// One loop turn: window messages, page load reports and callbacks.
        fn tick(&mut self) {
            pump_messages();
            for st in self.mgr.poll_frame_status() {
                match st.event.as_str() {
                    "loaded" => {
                        self.obs
                            .loaded_ms
                            .entry(st.resource.clone())
                            .or_insert(st.ms);
                    }
                    "slow" => {
                        self.obs.slow.insert(st.resource.clone());
                    }
                    _ => {}
                }
            }
            let reqs = self.mgr.drain_inbound_callbacks(64);
            for req in reqs {
                self.handle(req);
            }
            std::thread::sleep(Duration::from_millis(1));
        }

        fn handle(&mut self, req: NuiCallbackRequest) {
            self.obs.callbacks += 1;
            let names = self.names.clone();
            // The client's routing: a URL host is lower case; map it to the real resource name.
            let route = self.mgr.route_callback(&req, |host| {
                names.iter().find(|n| n.eq_ignore_ascii_case(host)).cloned()
            });
            let target = match route {
                NuiCallbackRoute::Refused { status, .. } => {
                    self.obs.refused += 1;
                    self.mgr.refuse_callback(&req.resource, req.req_id, status);
                    return;
                }
                NuiCallbackRoute::Dispatch { resource } => resource,
            };
            let raw = req.payload_json.as_str();
            let reply = match req.callback.as_str() {
                "ready" => {
                    self.obs
                        .ready_at
                        .entry(req.resource.clone())
                        .or_insert_with(|| self.mount_at.elapsed());
                    self.obs
                        .storage_ok
                        .insert(req.resource.clone(), raw.contains("\"storageOk\":true"));
                    "{}".to_owned()
                }
                "pong" => {
                    if let Some(seq) = json_u64(raw, "seq") {
                        let pad = json_u64(raw, "padLen").unwrap_or(0) as usize;
                        let echoed = raw.bytes().filter(|b| *b == b'x').count();
                        let len = if echoed >= pad { pad } else { usize::MAX };
                        self.obs.pongs.insert(seq, (Instant::now(), len));
                    }
                    "{}".to_owned()
                }
                "crossResult" => {
                    let tgt = json_str(raw, "target").unwrap_or_default();
                    let status = json_i64(raw, "status").unwrap_or(-2);
                    let rejected = raw.contains("\"jsonRejected\":true");
                    let text_len = json_i64(raw, "textLen").unwrap_or(-1);
                    self.obs.cross.insert(
                        format!("{}->{tgt}", req.resource),
                        (status, rejected, text_len),
                    );
                    "{}".to_owned()
                }
                "whoami" => {
                    if target != req.resource {
                        self.obs.dispatched_cross += 1;
                    }
                    format!("{{\"who\":{}}}", jstr(&target))
                }
                other => {
                    self.obs.bad_callbacks.push(other.to_owned());
                    "{}".to_owned()
                }
            };
            if let Err(e) = self
                .mgr
                .reply_to_callback(&req.resource, req.req_id, true, &reply)
            {
                self.obs.bad_callbacks.push(format!("reply failed: {e}"));
            }
        }

        fn wait_until(
            &mut self,
            stage: &str,
            mut done: impl FnMut(&mut Self) -> bool,
        ) -> Result<Duration, String> {
            let start = Instant::now();
            loop {
                self.tick();
                if done(self) {
                    return Ok(start.elapsed());
                }
                if start.elapsed() > STAGE_TIMEOUT {
                    return Err(format!("stage '{stage}' timed out after {STAGE_TIMEOUT:?}"));
                }
            }
        }

        fn settle(&mut self, d: Duration) {
            let start = Instant::now();
            while start.elapsed() < d {
                self.tick();
            }
        }

        /// Fresh shell counters (asks the shell and waits until `pred` holds or 5 s pass).
        fn shell_stats(&mut self, pred: impl Fn(&ShellStats) -> bool) -> Option<ShellStats> {
            let start = Instant::now();
            let mut last_req = None::<Instant>;
            while start.elapsed() < Duration::from_secs(5) {
                if last_req.is_none_or(|t| t.elapsed() > Duration::from_millis(200)) {
                    self.mgr.request_shell_stats();
                    last_req = Some(Instant::now());
                }
                self.tick();
                if let Some(s) = last_shell_stats()
                    && pred(&s)
                {
                    return Some(s);
                }
            }
            last_shell_stats()
        }
    }

    fn process_alive(pid: u32) -> bool {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        const STILL_ACTIVE: u32 = 259;
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return false;
            }
            let mut code = 0u32;
            let alive = GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE;
            let _ = CloseHandle(h);
            alive
        }
    }

    /// Process ids of `root` and every process it started.
    fn process_tree(root: u32) -> Vec<u32> {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        };
        let mut pairs = Vec::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap.is_null() || snap == INVALID_HANDLE_VALUE {
                return vec![root];
            }
            let mut e: PROCESSENTRY32W = std::mem::zeroed();
            e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(snap, &mut e) != 0 {
                loop {
                    pairs.push((e.th32ProcessID, e.th32ParentProcessID));
                    if Process32NextW(snap, &mut e) == 0 {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);
        }
        let mut tree = vec![root];
        let mut i = 0;
        while i < tree.len() {
            let p = tree[i];
            for (pid, ppid) in &pairs {
                if *ppid == p && *pid != p && !tree.contains(pid) {
                    tree.push(*pid);
                }
            }
            i += 1;
        }
        tree
    }

    /// Dedicated and shared GPU memory of the browser's processes, from the "GPU Process
    /// Memory" performance counters (read through WMI, names are not localized).
    fn gpu_memory(tree: &[u32]) -> Option<(u64, u64)> {
        let out = run_hidden(
            "powershell",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Get-CimInstance Win32_PerfRawData_GPUPerformanceCounters_GPUProcessMemory | \
                 ForEach-Object { $_.Name + '|' + $_.DedicatedUsage + '|' + $_.SharedUsage }",
            ],
        );
        let mut seen = false;
        let (mut ded, mut shared) = (0u64, 0u64);
        for line in out.lines() {
            let mut parts = line.trim().split('|');
            let (Some(name), Some(d), Some(s)) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            let Some(pid) = name
                .strip_prefix("pid_")
                .and_then(|r| r.split('_').next())
                .and_then(|p| p.parse::<u32>().ok())
            else {
                continue;
            };
            if tree.contains(&pid) {
                seen = true;
                ded += d.trim().parse::<u64>().unwrap_or(0);
                shared += s.trim().parse::<u64>().unwrap_or(0);
            }
        }
        seen.then_some((ded, shared))
    }

    fn mib(b: u64) -> f64 {
        b as f64 / (1024.0 * 1024.0)
    }

    fn pct(sorted: &[f64], p: f64) -> f64 {
        if sorted.is_empty() {
            return 0.0;
        }
        let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
        sorted[idx.min(sorted.len() - 1)]
    }

    fn jstr(s: &str) -> String {
        let mut o = String::with_capacity(s.len() + 2);
        o.push('"');
        for c in s.chars() {
            match c {
                '"' => o.push_str("\\\""),
                '\\' => o.push_str("\\\\"),
                c if (c as u32) < 0x20 => {
                    let _ = write!(o, "\\u{:04x}", c as u32);
                }
                c => o.push(c),
            }
        }
        o.push('"');
        o
    }

    fn proc_json(s: Option<BrowserProcessStats>) -> String {
        match s {
            Some(s) => format!(
                "{{\"processes\":{},\"working_set\":{},\"private_bytes\":{},\"cpu_ms\":{}}}",
                s.processes, s.working_set, s.private_bytes, s.cpu_ms
            ),
            None => "null".to_owned(),
        }
    }

    fn shell_json(s: Option<ShellStats>) -> String {
        match s {
            Some(s) => format!(
                "{{\"frames\":{},\"loaded\":{},\"loading\":{},\"waiting\":{},\"queued_messages\":{},\"dropped_messages\":{},\"pending_replies\":{},\"duis\":{},\"generation\":{}}}",
                s.frames,
                s.loaded,
                s.loading,
                s.waiting,
                s.queued_messages,
                s.dropped_messages,
                s.pending_replies,
                s.duis,
                s.generation
            ),
            None => "null".to_owned(),
        }
    }

    fn remove_dir_retry(dir: &Path) -> bool {
        for _ in 0..50 {
            if !dir.exists() || std::fs::remove_dir_all(dir).is_ok() {
                return true;
            }
            pump_messages();
            std::thread::sleep(Duration::from_millis(200));
        }
        !dir.exists()
    }

    fn run_single(n: usize) -> Result<RunOut, String> {
        if n == 0 {
            return Err("page count must be at least 1".to_owned());
        }
        let shim_path = find_page_shim()?;
        let shim = Arc::new(
            std::fs::read(&shim_path)
                .map_err(|e| format!("cannot read {}: {e}", shim_path.display()))?,
        );
        let profile = PathBuf::from(format!(
            "D:/am-scratch/nui-stress-profile-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&profile);
        std::fs::create_dir_all(&profile)
            .map_err(|e| format!("cannot create {}: {e}", profile.display()))?;
        let window = OffscreenWindow::create()?;
        let requests = Arc::new(AtomicU64::new(0));
        let shell_requests = ShellRequests::default();
        let resolver = make_resolver(shim, Arc::clone(&requests), Arc::clone(&shell_requests));
        let result = run_with_window(
            n,
            &window,
            profile.clone(),
            resolver,
            &requests,
            &shell_requests,
        );
        drop(window);
        let removed = remove_dir_retry(&profile);
        let mut out = result?;
        if !removed {
            eprintln!(
                "warning: profile dir {} could not be removed",
                profile.display()
            );
        }
        out.json = out
            .json
            .replacen('{', &format!("{{\"profile_removed\":{removed},"), 1);
        Ok(out)
    }

    fn run_with_window(
        n: usize,
        window: &OffscreenWindow,
        profile: PathBuf,
        resolver: AssetResolver,
        requests: &AtomicU64,
        shell_requests: &ShellRequests,
    ) -> Result<RunOut, String> {
        let fg_start = unsafe { GetForegroundWindow() };
        let attach_at = Instant::now();
        let mgr = NuiManager::attach_live_webview2(window.hwnd as usize, profile, resolver);
        let detail = mgr.last_attach_detail().to_owned();
        if mgr.backend_mode() != americasm_nui::NuiBackendMode::WebView2DirectComposition {
            return Err(format!("WebView2 backend not attached: {detail}"));
        }
        let names: BTreeSet<String> = (0..n).map(res_name).collect();
        let mut cx = Ctx {
            mgr,
            obs: Observed::default(),
            mount_at: Instant::now(),
            names: names.clone(),
        };

        // Shell ready: its first counters report arrives.
        let mut browser_ms = None;
        let mut asked = None::<Instant>;
        cx.wait_until("shell ready", |cx| {
            if browser_ms.is_none() && browser_process_id() != 0 {
                browser_ms = Some(attach_at.elapsed().as_millis());
            }
            if last_shell_stats().is_some() {
                return true;
            }
            if asked.is_none_or(|t| t.elapsed() > Duration::from_millis(50)) {
                cx.mgr.request_shell_stats();
                asked = Some(Instant::now());
            }
            false
        })
        .map_err(|e| {
            let log: Vec<String> = shell_requests
                .lock()
                .map(|l| {
                    l.iter()
                        .map(|(t, u)| format!("{} ms {u}", t.duration_since(attach_at).as_millis()))
                        .collect()
                })
                .unwrap_or_default();
            format!(
                "{e}; webview created after {browser_ms:?} ms, shell requests {log:?}, {}",
                cx.mgr.last_attach_detail()
            )
        })?;
        let shell_ms = attach_at.elapsed().as_millis() as u64;
        cx.settle(Duration::from_millis(500));
        let pid = browser_process_id();
        let idle = browser_process_stats(pid);

        // Mount N pages (res-2 has strict mode off: another page may call it).
        cx.mount_at = Instant::now();
        for i in 0..n {
            let name = res_name(i);
            cx.mgr.set_frame_options(
                &name,
                NuiFrameOptions {
                    callback_strict_mode: i != 2,
                    ..NuiFrameOptions::default()
                },
            );
            cx.mgr
                .mount_frame(&name, &page_url(i), NuiLayer::Hud)
                .map_err(|e| format!("mount {name}: {e}"))?;
        }
        let all_loaded = cx.wait_until("all pages loaded and ready", |cx| {
            cx.obs.loaded_ms.len() >= n && cx.obs.ready_at.len() >= n
        });
        if let Err(e) = all_loaded {
            return Err(format!(
                "{e}: loaded {}/{n}, ready {}/{n}, slow {:?}",
                cx.obs.loaded_ms.len(),
                cx.obs.ready_at.len(),
                cx.obs.slow
            ));
        }
        let all_ms = cx.mount_at.elapsed().as_millis() as u64;
        let last_loaded_report_ms = cx
            .obs
            .ready_at
            .values()
            .max()
            .map_or(0, |d| d.as_millis() as u64);
        cx.settle(Duration::from_millis(1500));
        let loaded_proc = browser_process_stats(pid);
        let shell_loaded = cx.shell_stats(|s| s.loaded as usize >= n);
        let tree = process_tree(pid);
        let gpu = gpu_memory(&tree);

        // Round trip: one ping per page, answered by a `pong` callback.
        let mut sent: BTreeMap<u64, Instant> = BTreeMap::new();
        let rtt_start = Instant::now();
        for i in 0..n {
            let seq = i as u64;
            sent.insert(seq, Instant::now());
            cx.mgr
                .send_nui_message_to(&res_name(i), &format!("{{\"op\":\"ping\",\"seq\":{seq}}}"))
                .map_err(|e| format!("ping: {e}"))?;
        }
        cx.wait_until("ping round trip", |cx| {
            (0..n as u64).all(|s| cx.obs.pongs.contains_key(&s))
        })?;
        let rtt_all_ms = rtt_start.elapsed().as_secs_f64() * 1000.0;
        let mut rtts: Vec<f64> = (0..n as u64)
            .filter_map(|s| {
                let (at, _) = cx.obs.pongs.get(&s)?;
                Some(at.duration_since(sent[&s]).as_secs_f64() * 1000.0)
            })
            .collect();
        rtts.sort_by(f64::total_cmp);

        // Large payload: 60 KiB each way, one page at a time.
        let pad = "x".repeat(LARGE_PAD);
        let mut big_rtts = Vec::new();
        let mut big_ok = true;
        for i in 0..n.min(8) {
            let seq = 1_000_000 + i as u64;
            let msg = format!("{{\"op\":\"ping\",\"seq\":{seq},\"pad\":\"{pad}\"}}");
            let t = Instant::now();
            cx.mgr
                .send_nui_message_to(&res_name(i), &msg)
                .map_err(|e| format!("large ping ({} bytes): {e}", msg.len()))?;
            cx.wait_until("large payload round trip", |cx| {
                cx.obs.pongs.contains_key(&seq)
            })?;
            let (at, len) = cx.obs.pongs[&seq];
            big_ok &= len == LARGE_PAD;
            big_rtts.push(at.duration_since(t).as_secs_f64() * 1000.0);
        }
        big_rtts.sort_by(f64::total_cmp);

        // Strict mode across resources: (caller, target, expected status).
        let mut cross_cases: Vec<(String, String, i64)> = Vec::new();
        if n >= 2 {
            cross_cases.push((res_name(1), res_name(0), 403));
        }
        if n >= 4 {
            cross_cases.push((res_name(3), res_name(2), 200));
        }
        cross_cases.push((res_name(0), "res-missing".to_owned(), 404));
        for (from, to, _) in &cross_cases {
            cx.mgr
                .send_nui_message_to(
                    from,
                    &format!("{{\"op\":\"cross\",\"target\":{}}}", jstr(to)),
                )
                .map_err(|e| format!("cross: {e}"))?;
        }
        let keys: Vec<String> = cross_cases
            .iter()
            .map(|(f, t, _)| format!("{f}->{t}"))
            .collect();
        cx.wait_until("cross-resource calls", |cx| {
            keys.iter().all(|k| cx.obs.cross.contains_key(k))
        })?;
        let mut cross_ok = true;
        let mut cross_json = Vec::new();
        for ((from, to, want), key) in cross_cases.iter().zip(&keys) {
            let (status, rejected, text_len) = cx.obs.cross[key];
            // A refused call has an empty body (json() rejects); an allowed one has a JSON body.
            let pass = status == *want
                && if *want >= 400 {
                    rejected && text_len == 0
                } else {
                    !rejected && text_len > 0
                };
            cross_ok &= pass;
            cross_json.push(format!(
                "{{\"from\":{},\"to\":{},\"expected\":{want},\"status\":{status},\"empty_body\":{},\"pass\":{pass}}}",
                jstr(from),
                jstr(to),
                rejected && text_len == 0
            ));
        }

        // Focus leases: the newest owns input; releasing it hands focus back to the one below.
        let mut focus_steps = Vec::new();
        let focus_ok = if n >= 2 {
            let (a, b) = (res_name(0), res_name(1));
            cx.mgr.set_nui_focus_for(&a, true, true);
            cx.settle(Duration::from_millis(100));
            focus_steps.push(cx.mgr.focus_owner().map(str::to_owned));
            cx.mgr.set_nui_focus_for(&b, true, false);
            cx.settle(Duration::from_millis(100));
            focus_steps.push(cx.mgr.focus_owner().map(str::to_owned));
            let stack = cx.mgr.focus_stack();
            cx.mgr.set_nui_focus_for(&b, false, false);
            cx.settle(Duration::from_millis(100));
            focus_steps.push(cx.mgr.focus_owner().map(str::to_owned));
            cx.mgr.set_nui_focus_for(&a, false, false);
            cx.settle(Duration::from_millis(100));
            focus_steps.push(cx.mgr.focus_owner().map(str::to_owned));
            focus_steps == vec![Some(a.clone()), Some(b.clone()), Some(a.clone()), None]
                && stack == vec![a, b]
                && cx.mgr.focus_stack().is_empty()
        } else {
            true
        };
        let fg_end = unsafe { GetForegroundWindow() };
        let foreground_unchanged = fg_start == fg_end;
        let end_proc = browser_process_stats(pid);

        // Counters before cleanup (stopping a resource drops its counters).
        let stats = cx.mgr.stats();
        // Cleanup: every resource stops; the shell drops its frames.
        let storage_ok = (0..n).all(|i| cx.obs.storage_ok.get(&res_name(i)) == Some(&true));
        let storage_bad: Vec<String> = cx
            .obs
            .storage_ok
            .iter()
            .filter(|(_, ok)| !**ok)
            .map(|(k, _)| k.clone())
            .collect();
        for i in 0..n {
            cx.mgr.unregister_resource(&res_name(i));
        }
        let shell_after = cx.shell_stats(|s| s.frames == 0);
        cx.settle(Duration::from_secs(3));
        let after_proc = browser_process_stats(pid);
        let mounted_after = cx.mgr.mounted_frame_count();
        let cleanup_ok = mounted_after == 0 && shell_after.is_some_and(|s| s.frames == 0);

        let obs = std::mem::take(&mut cx.obs);
        let dropped_at = Instant::now();
        drop(cx);
        let drop_ms = dropped_at.elapsed().as_millis() as u64;
        // The browser process ends with the manager; its helper processes follow.
        let exit_wait = Instant::now();
        while process_alive(pid) && exit_wait.elapsed() < Duration::from_secs(15) {
            pump_messages();
            std::thread::sleep(Duration::from_millis(50));
        }
        let browser_exited = !process_alive(pid);
        let browser_exit_ms = exit_wait.elapsed().as_millis() as u64;
        std::thread::sleep(Duration::from_secs(2));
        let leftover = process_tree(pid)
            .iter()
            .filter(|p| process_alive(**p))
            .count();

        let mut loads: Vec<f64> = obs.loaded_ms.values().map(|v| *v as f64).collect();
        loads.sort_by(f64::total_cmp);
        let mut ready: Vec<f64> = obs
            .ready_at
            .values()
            .map(|d| d.as_secs_f64() * 1000.0)
            .collect();
        ready.sort_by(f64::total_cmp);

        let ws = loaded_proc.map_or(0, |s| s.working_set);
        let pb = loaded_proc.map_or(0, |s| s.private_bytes);
        let cpu = match (idle, end_proc) {
            (Some(a), Some(b)) => b.cpu_ms.saturating_sub(a.cpu_ms),
            _ => 0,
        };
        let row = format!(
            "{:>4} {:>8} {:>8} {:>8.0} {:>8.0} {:>5} {:>9.1} {:>9.1} {:>8} {:>8.1} {:>8.1} {:>8.1} {:>9} {:>7} {:>6} {:>6} {:>8.1}",
            n,
            shell_ms,
            all_ms,
            pct(&loads, 0.5),
            pct(&loads, 1.0),
            loaded_proc.map_or(0, |s| s.processes),
            mib(ws),
            mib(pb),
            cpu,
            pct(&rtts, 0.5),
            pct(&rtts, 1.0),
            pct(&big_rtts, 1.0),
            gpu.map_or("n/a".to_owned(), |(d, _)| format!("{:.1}", mib(d))),
            if storage_ok { "ok" } else { "FAIL" },
            if cross_ok { "ok" } else { "FAIL" },
            if focus_ok && foreground_unchanged {
                "ok"
            } else {
                "FAIL"
            },
            mib(after_proc.map_or(0, |s| s.working_set)),
        );

        let per_frame: Vec<String> = (0..n)
            .map(|i| {
                let r = res_name(i);
                format!(
                    "{{\"resource\":{},\"load_ms\":{},\"ready_ms\":{},\"storage_ok\":{},\"slow\":{}}}",
                    jstr(&r),
                    obs.loaded_ms.get(&r).map_or("null".to_owned(), u64::to_string),
                    obs.ready_at
                        .get(&r)
                        .map_or("null".to_owned(), |d| format!("{:.1}", d.as_secs_f64() * 1000.0)),
                    obs.storage_ok.get(&r).copied().unwrap_or(false),
                    obs.slow.contains(&r)
                )
            })
            .collect();
        let focus_json: Vec<String> = focus_steps
            .iter()
            .map(|o| o.as_deref().map_or("null".to_owned(), jstr))
            .collect();
        let fixed = |v: f64, digits: usize| format!("{v:.digits$}");
        let json = format!(
            concat!(
                "{{\"pages\":{n},\"webview2\":{detail},\"asset_requests\":{req},",
                "\"shell_ready_ms\":{shell_ms},\"all_loaded_and_ready_ms\":{all_ms},",
                "\"last_ready_callback_ms\":{last_ready},",
                "\"load_ms\":{{\"p50\":{l50},\"p95\":{l95},\"max\":{lmax}}},",
                "\"ready_ms\":{{\"p50\":{r50},\"p95\":{r95},\"max\":{rmax}}},",
                "\"slow_pages\":{slow},",
                "\"process_idle_shell\":{idle},\"process_loaded\":{loaded},",
                "\"process_end\":{endp},\"process_after_cleanup\":{after},",
                "\"cpu_ms_mount_to_end\":{cpu},",
                "\"gpu_memory\":{gpu},",
                "\"shell_loaded\":{shell_loaded},\"shell_after_cleanup\":{shell_after},",
                "\"rtt_ms\":{{\"count\":{rc},\"p50\":{t50},\"p95\":{t95},\"max\":{tmax},\"all_ms\":{tall:.1}}},",
                "\"large_rtt_ms\":{{\"bytes\":{big},\"count\":{bc},\"p50\":{b50},\"max\":{bmax},\"echo_ok\":{big_ok}}},",
                "\"cross\":[{cross}],\"cross_ok\":{cross_ok},",
                "\"refused_callbacks\":{refused},\"dispatched_cross_callbacks\":{disp},",
                "\"focus\":{{\"owners\":[{focus}],\"ok\":{focus_ok},\"foreground_unchanged\":{fgu}}},",
                "\"storage_isolation_ok\":{storage_ok},\"storage_failed\":[{sbad}],",
                "\"cleanup\":{{\"mounted_after\":{mounted_after},\"ok\":{cleanup_ok},\"manager_drop_ms\":{drop_ms},\"browser_exited\":{exited},\"browser_exit_ms\":{exit_ms},\"processes_left_2s_later\":{leftover}}},",
                "\"manager_stats\":{{\"callbacks_received\":{cr},\"callbacks_refused\":{cf},\"messages_sent\":{ms},\"avg_load_ms\":{avg},\"max_load_ms\":{maxl},\"crashes\":{crashes}}},",
                "\"callbacks_seen\":{cbs},\"unexpected\":[{bad}],",
                "\"frames\":[{frames}]}}"
            ),
            n = n,
            detail = jstr(&detail),
            req = requests.load(Ordering::Relaxed),
            shell_ms = shell_ms,
            all_ms = all_ms,
            last_ready = last_loaded_report_ms,
            l50 = pct(&loads, 0.5),
            l95 = pct(&loads, 0.95),
            lmax = pct(&loads, 1.0),
            r50 = fixed(pct(&ready, 0.5), 1),
            r95 = fixed(pct(&ready, 0.95), 1),
            rmax = fixed(pct(&ready, 1.0), 1),
            slow = obs.slow.len(),
            idle = proc_json(idle),
            loaded = proc_json(loaded_proc),
            endp = proc_json(end_proc),
            after = proc_json(after_proc),
            cpu = cpu,
            gpu = gpu.map_or(
                "{\"available\":false,\"note\":\"GPU process memory counters not readable\"}"
                    .to_owned(),
                |(d, s)| format!(
                    "{{\"available\":true,\"source\":\"GPU Process Memory counters, browser process tree\",\"dedicated_bytes\":{d},\"shared_bytes\":{s}}}"
                )
            ),
            shell_loaded = shell_json(shell_loaded),
            shell_after = shell_json(shell_after),
            rc = rtts.len(),
            t50 = fixed(pct(&rtts, 0.5), 2),
            t95 = fixed(pct(&rtts, 0.95), 2),
            tmax = fixed(pct(&rtts, 1.0), 2),
            tall = rtt_all_ms,
            big = LARGE_PAD,
            bc = big_rtts.len(),
            b50 = fixed(pct(&big_rtts, 0.5), 2),
            bmax = fixed(pct(&big_rtts, 1.0), 2),
            big_ok = big_ok,
            cross = cross_json.join(","),
            cross_ok = cross_ok,
            refused = obs.refused,
            disp = obs.dispatched_cross,
            focus = focus_json.join(","),
            focus_ok = focus_ok,
            fgu = foreground_unchanged,
            storage_ok = storage_ok,
            sbad = storage_bad.iter().map(|s| jstr(s)).collect::<Vec<_>>().join(","),
            mounted_after = mounted_after,
            cleanup_ok = cleanup_ok,
            drop_ms = drop_ms,
            exited = browser_exited,
            exit_ms = browser_exit_ms,
            leftover = leftover,
            cr = stats.callbacks_received,
            cf = stats.callbacks_refused,
            ms = stats.messages_sent,
            avg = stats.avg_load_ms.map_or("null".to_owned(), |v| v.to_string()),
            maxl = stats.max_load_ms.map_or("null".to_owned(), |v| v.to_string()),
            crashes = stats.crashes,
            cbs = obs.callbacks,
            bad = obs.bad_callbacks.iter().map(|s| jstr(s)).collect::<Vec<_>>().join(","),
            frames = per_frame.join(","),
        );
        println!(
            "N={n}: shell {shell_ms} ms, all loaded+ready {all_ms} ms, rtt p50 {:.2} ms, storage {}, cross {}, focus {}, fg unchanged {}, cleanup {}, browser exited {} after {} ms, processes left {}",
            pct(&rtts, 0.5),
            storage_ok,
            cross_ok,
            focus_ok,
            foreground_unchanged,
            cleanup_ok,
            browser_exited,
            browser_exit_ms,
            leftover
        );
        let problems = (!(storage_ok && cross_ok && focus_ok && big_ok && cleanup_ok)).then(|| {
            format!(
                "storage {storage_ok} {storage_bad:?}, cross {cross_ok} {:?}, focus {focus_ok} {focus_steps:?}, large {big_ok}, cleanup {cleanup_ok}",
                obs.cross
            )
        });
        Ok(RunOut {
            row,
            json,
            problems,
        })
    }
}
