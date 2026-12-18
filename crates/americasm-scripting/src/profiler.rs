//! Script profiler, like FiveM's `profiler record`: for a few seconds every script call (tick
//! handlers, threads, events, callbacks) and every `ProfilerEnterScope` / `ProfilerExitScope`
//! pair of a script is recorded with its resource, start and duration. The recording is saved
//! as a Chrome trace (open it in <https://ui.perfetto.dev> or `chrome://tracing`), one row per
//! resource, and summarised per resource in the console.
//!
//! Recording is process-wide and cheap when off: [`is_recording`] is one atomic load.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Longest recording `profiler record` accepts.
pub const MAX_RECORD_SECS: u64 = 60;
/// Most events one recording keeps; later ones are counted and dropped (logged in the summary).
pub const MAX_EVENTS: usize = 1_000_000;

static RECORDING: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<State> = Mutex::new(State {
    active: None,
    last: None,
});

struct State {
    active: Option<Recording>,
    last: Option<Recording>,
}

/// One recorded span.
#[derive(Clone, Debug)]
pub struct Span {
    /// Resource that ran (the row in the trace).
    pub resource: String,
    /// What ran: `tick`, `thread`, `event:<name>`, or a script scope name.
    pub name: String,
    /// Microseconds since the recording started.
    pub start_us: u64,
    pub dur_us: u64,
}

/// A finished or running recording.
#[derive(Clone, Debug)]
pub struct Recording {
    started: Instant,
    until: Instant,
    pub spans: Vec<Span>,
    pub dropped: u64,
}

/// Per-resource totals of a recording, largest first.
#[derive(Clone, Debug, PartialEq)]
pub struct ResourceTotal {
    pub resource: String,
    pub total_us: u64,
    pub calls: u64,
    pub max_us: u64,
}

/// Starts a recording of `secs` seconds (1 to [`MAX_RECORD_SECS`]), replacing a running one.
pub fn start(secs: u64) -> Duration {
    let secs = secs.clamp(1, MAX_RECORD_SECS);
    let now = Instant::now();
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    st.active = Some(Recording {
        started: now,
        until: now + Duration::from_secs(secs),
        spans: Vec::new(),
        dropped: 0,
    });
    RECORDING.store(true, Ordering::Release);
    Duration::from_secs(secs)
}

/// Stops the running recording early and keeps it as the last one. Returns false when none ran.
pub fn stop() -> bool {
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    RECORDING.store(false, Ordering::Release);
    match st.active.take() {
        Some(r) => {
            st.last = Some(r);
            true
        }
        None => false,
    }
}

/// True while a recording runs. One atomic load; the time limit is checked in [`record`].
#[inline]
pub fn is_recording() -> bool {
    RECORDING.load(Ordering::Relaxed)
}

/// Seconds left of the running recording, if one runs.
pub fn remaining() -> Option<Duration> {
    let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    st.active
        .as_ref()
        .map(|r| r.until.saturating_duration_since(Instant::now()))
}

/// Records a span that ended now and lasted `dur_us`. Does nothing when not recording.
pub fn record(resource: &str, name: &str, dur_us: u64) {
    if !is_recording() {
        return;
    }
    let end = Instant::now();
    record_span(resource, name, end - Duration::from_micros(dur_us), dur_us);
}

/// Records a span that started at `start` and lasted `dur_us`.
pub fn record_span(resource: &str, name: &str, start: Instant, dur_us: u64) {
    if !is_recording() {
        return;
    }
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(rec) = st.active.as_mut() else {
        return;
    };
    if Instant::now() >= rec.until {
        RECORDING.store(false, Ordering::Release);
        st.last = st.active.take();
        return;
    }
    if rec.spans.len() >= MAX_EVENTS {
        rec.dropped += 1;
        return;
    }
    let start_us = start.saturating_duration_since(rec.started).as_micros() as u64;
    rec.spans.push(Span {
        resource: resource.to_owned(),
        name: name.to_owned(),
        start_us,
        dur_us,
    });
}

/// The finished recording (or the running one, finished first if its time is up).
pub fn last() -> Option<Recording> {
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if st
        .active
        .as_ref()
        .is_some_and(|r| Instant::now() >= r.until)
    {
        RECORDING.store(false, Ordering::Release);
        st.last = st.active.take();
    }
    st.last.clone()
}

impl Recording {
    /// Length of the recording in seconds.
    pub fn duration(&self) -> Duration {
        self.until - self.started
    }

    /// Per-resource totals, the costliest resource first.
    pub fn totals(&self) -> Vec<ResourceTotal> {
        let mut by: HashMap<&str, ResourceTotal> = HashMap::new();
        for s in &self.spans {
            // Script scopes run inside a call that is already counted.
            if s.name.starts_with("scope:") {
                continue;
            }
            let t = by.entry(&s.resource).or_insert_with(|| ResourceTotal {
                resource: s.resource.clone(),
                total_us: 0,
                calls: 0,
                max_us: 0,
            });
            t.total_us += s.dur_us;
            t.calls += 1;
            t.max_us = t.max_us.max(s.dur_us);
        }
        let mut v: Vec<ResourceTotal> = by.into_values().collect();
        v.sort_by(|a, b| b.total_us.cmp(&a.total_us).then(a.resource.cmp(&b.resource)));
        v
    }

    /// A short table for the console.
    pub fn summary_text(&self) -> String {
        let secs = self.duration().as_secs_f64().max(0.001);
        let mut out = format!(
            "profiler: {} spans in {:.1} s{}\n{:<32} {:>10} {:>8} {:>10} {:>9}\n",
            self.spans.len(),
            secs,
            if self.dropped > 0 {
                format!(" ({} dropped over the {MAX_EVENTS} limit)", self.dropped)
            } else {
                String::new()
            },
            "resource",
            "total ms",
            "calls",
            "max ms",
            "ms/s",
        );
        for t in self.totals() {
            let _ = writeln!(
                out,
                "{:<32} {:>10.2} {:>8} {:>10.2} {:>9.3}",
                t.resource,
                t.total_us as f64 / 1000.0,
                t.calls,
                t.max_us as f64 / 1000.0,
                t.total_us as f64 / 1000.0 / secs,
            );
        }
        out
    }

    /// The recording as Chrome trace JSON (Perfetto, `chrome://tracing`).
    pub fn to_chrome_trace(&self, process_name: &str) -> String {
        let mut tids: HashMap<&str, u32> = HashMap::new();
        for s in &self.spans {
            let next = tids.len() as u32 + 1;
            tids.entry(&s.resource).or_insert(next);
        }
        let mut out = String::with_capacity(64 + self.spans.len() * 96);
        out.push_str("{\"displayTimeUnit\":\"ms\",\"traceEvents\":[");
        let _ = write!(
            out,
            "{{\"ph\":\"M\",\"name\":\"process_name\",\"pid\":1,\"tid\":0,\"args\":{{\"name\":{}}}}}",
            json_str(process_name)
        );
        let mut rows: Vec<(&&str, &u32)> = tids.iter().collect();
        rows.sort_by_key(|(_, t)| **t);
        for (name, tid) in rows {
            let _ = write!(
                out,
                ",{{\"ph\":\"M\",\"name\":\"thread_name\",\"pid\":1,\"tid\":{tid},\"args\":{{\"name\":{}}}}}",
                json_str(name)
            );
        }
        for s in &self.spans {
            let _ = write!(
                out,
                ",{{\"ph\":\"X\",\"name\":{},\"cat\":\"script\",\"pid\":1,\"tid\":{},\"ts\":{},\"dur\":{}}}",
                json_str(&s.name),
                tids[s.resource.as_str()],
                s.start_us,
                s.dur_us.max(1)
            );
        }
        out.push_str("]}");
        out
    }
}

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Runs a `profiler ...` console command (`record [seconds]`, `stop`, `status`, `view`,
/// `save`). `save` writes the trace with `save_trace(json) -> Result<path, error>`. Returns
/// the lines to print.
pub fn console_command(
    args: &[&str],
    process_name: &str,
    save_trace: &dyn Fn(&str) -> Result<String, String>,
) -> String {
    match args.first().map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("record") => {
            let secs = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(5);
            let d = start(secs);
            format!(
                "profiler: recording {} s; then `profiler view` for the table, `profiler save` for a trace",
                d.as_secs()
            )
        }
        Some("stop") => {
            if stop() {
                "profiler: stopped".to_owned()
            } else {
                "profiler: not recording".to_owned()
            }
        }
        Some("view") => match last() {
            Some(r) if is_recording() => format!(
                "profiler: still recording ({} s left)\n{}",
                remaining().map_or(0, |d| d.as_secs()),
                r.summary_text()
            ),
            Some(r) => r.summary_text(),
            None if is_recording() => format!(
                "profiler: still recording ({} s left)",
                remaining().map_or(0, |d| d.as_secs())
            ),
            None => "profiler: nothing recorded yet; use `profiler record 5`".to_owned(),
        },
        Some("save") => match last() {
            Some(r) => match save_trace(&r.to_chrome_trace(process_name)) {
                Ok(path) => format!(
                    "profiler: saved {path} (open it in https://ui.perfetto.dev or chrome://tracing)"
                ),
                Err(e) => format!("profiler: could not save the trace: {e}"),
            },
            None => "profiler: nothing recorded yet; use `profiler record 5`".to_owned(),
        },
        Some("status") => match remaining() {
            Some(d) => format!("profiler: recording, {} s left", d.as_secs()),
            None => "profiler: idle".to_owned(),
        },
        _ => "usage: profiler record [seconds] | stop | status | view | save".to_owned(),
    }
}

#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_totals_and_writes_a_chrome_trace() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        record("off", "tick", 5);
        start(5);
        record("garage", "tick", 300);
        record("garage", "event:open", 700);
        record("hud", "thread", 100);
        record("hud", "scope:draw", 50);
        stop();
        let r = last().expect("a recording");
        assert_eq!(r.spans.len(), 4, "nothing before start");
        let t = r.totals();
        assert_eq!(t[0].resource, "garage");
        assert_eq!(t[0].total_us, 1000);
        assert_eq!(t[0].calls, 2);
        assert_eq!(t[1].total_us, 100, "scopes are not counted twice");
        let json = r.to_chrome_trace("server");
        let v: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        let events = v["traceEvents"].as_array().unwrap();
        assert!(events.iter().any(|e| e["name"] == "event:open" && e["dur"] == 700));
        assert!(events
            .iter()
            .any(|e| e["name"] == "thread_name" && e["args"]["name"] == "hud"));
        assert!(r.summary_text().contains("garage"));
        record("garage", "tick", 1);
        assert_eq!(last().unwrap().spans.len(), 4, "nothing after stop");
    }

    #[test]
    fn console_commands() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = std::cell::RefCell::new(String::new());
        let save = |j: &str| {
            *saved.borrow_mut() = j.to_owned();
            Ok("p.json".to_owned())
        };
        assert!(console_command(&["record", "2"], "client", &save).contains("recording 2 s"));
        assert!(console_command(&["status"], "client", &save).contains("recording"));
        record("r", "tick", 10);
        assert!(console_command(&["stop"], "client", &save).contains("stopped"));
        assert!(console_command(&["save"], "client", &save).contains("p.json"));
        assert!(saved.borrow().contains("traceEvents"));
        assert!(console_command(&["view"], "client", &save).contains("r "));
        assert!(console_command(&[], "client", &save).starts_with("usage"));
    }
}
