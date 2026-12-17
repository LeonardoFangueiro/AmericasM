//! Anonymous bug reports: the player's one-time choice, finding new problems in the logs, and
//! sending them to the AmericasM developers.
//!
//! Flow (launcher):
//! 1. The first launcher start after this version asks once (big popup). The answer is kept in
//!    `<app_dir>/bug-reports.txt` and can be changed in Settings → Help.
//! 2. With reports on, every launcher start reads what the game logged since the last look
//!    (`americasm.log` lines newer than the saved time stamp, a newer `asi-crash.log`) and picks
//!    out crashes, script errors, refused natives and in-game page (NUI) errors.
//! 3. Found problems become one JSON report (schema `americasm.bugreport/1`) with every line
//!    anonymised (no IPs, tokens, player IDs, Windows user or PC name). It is saved in
//!    `<app_dir>/bug-reports/queue/` first and then sent over HTTPS; a report that can't be sent
//!    stays queued and goes out on a later start. At most [`MAX_QUEUED`] reports are kept.
//!
//! Nothing here touches singleplayer `data/`.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::crash_bundle::redact_sensitive_line;

/// Where reports are sent.
pub const BUG_REPORT_URL: &str = "https://americasm.tech/api/bug-report";
/// Hosts a report may be sent to.
pub const BUG_REPORT_HOSTS: &[&str] = &["americasm.tech"];
/// Settings file inside the launcher's app folder.
pub const SETTINGS_FILENAME: &str = "bug-reports.txt";
/// Schema name of the JSON report.
pub const SCHEMA: &str = "americasm.bugreport/1";
/// Reports kept on disk waiting to be sent.
pub const MAX_QUEUED: usize = 5;
/// Problems kept in one report.
pub const MAX_PROBLEMS: usize = 40;
/// Characters kept of one problem line (script errors carry their whole stack trace).
const MAX_PROBLEM_CHARS: usize = 4000;
/// Log lines kept as context: everything from two minutes before a problem until shortly after.
const MAX_CONTEXT_LINES: usize = 800;
/// Bytes kept of the context log.
const MAX_CONTEXT_BYTES: usize = 220 * 1024;
/// Context window before a problem.
const CONTEXT_BEFORE_MS: i64 = 120_000;
/// Context window after a problem.
const CONTEXT_AFTER_MS: i64 = 10_000;
/// Bytes read from the end of `americasm.log`.
const MAX_LOG_READ: u64 = 3 * 1024 * 1024;
/// Lines kept of a crash log.
const MAX_CRASH_LINES: usize = 200;
/// Largest report sent, in bytes.
pub const MAX_REPORT_BYTES: usize = 512 * 1024;

/// The player's answer to "send anonymous bug reports?".
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Consent {
    /// Not answered yet: the launcher shows the popup.
    Ask,
    Yes,
    No,
}

/// What the launcher remembers about bug reports.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BugReportSettings {
    pub consent: Consent,
    /// Time stamp (`2026-12-17T14:00:00.123Z`) of the newest log line already looked at.
    pub last_log_ts: String,
    /// Modified time (unix seconds) of the newest crash log already looked at.
    pub last_crash_mtime: u64,
}

impl Default for BugReportSettings {
    fn default() -> Self {
        Self {
            consent: Consent::Ask,
            last_log_ts: String::new(),
            last_crash_mtime: 0,
        }
    }
}

impl BugReportSettings {
    pub fn parse(text: &str) -> Self {
        let mut s = Self::default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let v = v.trim();
            match k.trim() {
                "consent" => {
                    s.consent = match v {
                        "yes" => Consent::Yes,
                        "no" => Consent::No,
                        _ => Consent::Ask,
                    }
                }
                "last_log_ts" if is_log_ts(v) => s.last_log_ts = v.to_owned(),
                "last_crash_mtime" => s.last_crash_mtime = v.parse().unwrap_or(0),
                _ => {}
            }
        }
        s
    }

    pub fn to_text(&self) -> String {
        let consent = match self.consent {
            Consent::Ask => "ask",
            Consent::Yes => "yes",
            Consent::No => "no",
        };
        format!(
            "# AmericasM anonymous bug reports (change it in the launcher: Settings > Help)\nconsent={consent}\nlast_log_ts={}\nlast_crash_mtime={}\n",
            self.last_log_ts, self.last_crash_mtime
        )
    }

    /// Reads the settings from `app_dir`; missing or unreadable means not answered yet.
    pub fn load(app_dir: &Path) -> Self {
        let path = app_dir.join(SETTINGS_FILENAME);
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() && m.len() < 4096 => {
                fs::read_to_string(&path).map_or_else(|_| Self::default(), |t| Self::parse(&t))
            }
            _ => Self::default(),
        }
    }

    pub fn save(&self, app_dir: &Path) -> std::io::Result<()> {
        fs::create_dir_all(app_dir)?;
        let path = app_dir.join(SETTINGS_FILENAME);
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(std::io::Error::other("bug-reports.txt is a link"));
        }
        let tmp = app_dir.join(format!("{SETTINGS_FILENAME}.tmp"));
        fs::write(&tmp, self.to_text())?;
        fs::rename(&tmp, &path)
    }

    /// Sets the answer. Turning reports on starts from now: problems logged before the player
    /// said yes are never sent.
    pub fn set_consent(&mut self, on: bool, now_ts: &str, crash_mtime_now: u64) {
        self.consent = if on { Consent::Yes } else { Consent::No };
        if on {
            self.last_log_ts = now_ts.to_owned();
            self.last_crash_mtime = self.last_crash_mtime.max(crash_mtime_now);
        }
    }
}

/// What kind of problem a line shows.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum ProblemKind {
    Crash,
    Script,
    Native,
    Nui,
}

impl ProblemKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Crash => "crash",
            Self::Script => "script",
            Self::Native => "native",
            Self::Nui => "nui",
        }
    }
}

/// One problem found in the logs, already anonymised.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Problem {
    pub kind: ProblemKind,
    pub ts: String,
    pub category: String,
    pub text: String,
    /// How often the same line came back.
    pub count: u32,
}

/// Result of one look at the logs.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Scan {
    pub problems: Vec<Problem>,
    /// Anonymised newest log lines since the last look (context for the developers).
    pub context: Vec<String>,
    /// Anonymised end of a new crash log.
    pub crash_log: Option<String>,
    /// AmericasM client version seen in the log (`3.5.0`).
    pub client_version: Option<String>,
    /// Time stamp of the newest line read (the next look starts after it).
    pub newest_ts: String,
    /// Short hash of the last server address joined (groups reports per server, never the address).
    pub server_hash: Option<String>,
    /// Resources loaded on the last server (`name@version`).
    pub resources: Vec<String>,
    pub newest_crash_mtime: u64,
}

/// `2026-12-17T14:00:00.123Z`.
pub fn is_log_ts(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 24
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && b[19] == b'.'
        && b[23] == b'Z'
        && b.iter()
            .enumerate()
            .all(|(i, c)| matches!(i, 4 | 7 | 10 | 13 | 16 | 19 | 23) || c.is_ascii_digit())
}

/// Milliseconds since 1970 for a log time stamp.
pub fn ts_ms(ts: &str) -> Option<i64> {
    if !is_log_ts(ts) {
        return None;
    }
    let n = |a: usize, b: usize| ts[a..b].parse::<i64>().ok();
    let (y, m, d) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
    let (hh, mm, ss, ms) = (n(11, 13)?, n(14, 16)?, n(17, 19)?, n(20, 23)?);
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400 + hh * 3600 + mm * 60 + ss) * 1000) + ms)
}

/// Short hash of a server address (`host:port`), lower-cased.
pub fn server_hash(endpoint: &str) -> String {
    blake3::hash(endpoint.trim().to_ascii_lowercase().as_bytes()).to_hex()[..16].to_owned()
}

fn value_of<'a>(detail: &'a str, key: &str) -> Option<&'a str> {
    detail
        .split(' ')
        .find_map(|w| w.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
        .filter(|v| !v.is_empty())
}

/// Splits `[ts] [v3.5.0 proto=7] [category] detail` into its parts.
pub fn split_log_line(line: &str) -> Option<(&str, &str, &str, &str)> {
    let rest = line.strip_prefix('[')?;
    let (ts, rest) = rest.split_once("] [")?;
    if !is_log_ts(ts) {
        return None;
    }
    let (ver, rest) = rest.split_once("] [")?;
    let (cat, detail) = rest.split_once(']')?;
    Some((ts, ver, cat, detail.trim_start()))
}

fn starts_ci(s: &str, p: &str) -> bool {
    s.get(..p.len()).is_some_and(|h| h.eq_ignore_ascii_case(p))
}

fn contains_ci(s: &str, p: &str) -> bool {
    s.to_ascii_lowercase().contains(p)
}

/// Which problem a log line (category + detail) shows, if any.
pub fn classify(category: &str, detail: &str) -> Option<ProblemKind> {
    let cat = category.to_ascii_lowercase();
    if detail.contains("[americasm-panic]")
        || contains_ci(detail, "[americasm-veh] unhandled")
        || contains_ci(detail, "ended unexpectedly")
        || cat == "panic"
        || cat == "crash"
    {
        return Some(ProblemKind::Crash);
    }
    if cat == "script" {
        // `[resource] ERROR: ...`, `[resource] SCRIPT ERROR: ...`, `[resource] stopped: ...`.
        let body = match detail.strip_prefix('[').and_then(|r| r.split_once(']')) {
            Some((_, b)) => b.trim_start(),
            None => detail,
        };
        if starts_ci(body, "error")
            || starts_ci(body, "script error")
            || starts_ci(body, "stopped:")
            || contains_ci(body, "stack traceback")
        {
            return Some(ProblemKind::Script);
        }
        return None;
    }
    if cat.starts_with("script")
        && (cat.ends_with("_err") || cat.ends_with("_error") || cat.contains("fail"))
    {
        return Some(ProblemKind::Script);
    }
    if cat.contains("native")
        && (cat.contains("refused")
            || cat.contains("unresolved")
            || cat.contains("fail")
            || cat.ends_with("_err")
            || cat.ends_with("_error"))
    {
        return Some(ProblemKind::Native);
    }
    if cat.starts_with("nui")
        && (cat.ends_with("_err")
            || cat.ends_with("_error")
            || cat.contains("refused")
            || cat.contains("fail"))
    {
        return Some(ProblemKind::Nui);
    }
    None
}

/// Removes everything that could point at the player: tokens and passwords, IP addresses,
/// Windows user and PC names, player IDs and long numeric account ids, e-mail addresses and
/// `name=` style values.
pub fn anonymise(line: &str, own_names: &[String]) -> String {
    let (mut s, _) = redact_sensitive_line(line);
    for n in own_names {
        if n.chars().count() >= 3 {
            s = replace_ci(&s, n, "<user>");
        }
    }
    s = redact_all_ipv4(&s);
    s = redact_words(&s);
    s
}

fn replace_ci(s: &str, needle: &str, with: &str) -> String {
    let lower = s.to_lowercase();
    let n = needle.to_lowercase();
    if n.is_empty() || lower.len() != s.len() {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while let Some(pos) = lower[i..].find(&n) {
        out.push_str(&s[i..i + pos]);
        out.push_str(with);
        i += pos + n.len();
    }
    out.push_str(&s[i..]);
    out
}

/// Every dotted IPv4 address except loopback and 0.0.0.0 becomes `[IP]`.
fn redact_all_ipv4(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        let boundary = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'.');
        if boundary && b[i].is_ascii_digit() {
            let mut j = i;
            while j < b.len() && (b[j].is_ascii_digit() || b[j] == b'.') {
                j += 1;
            }
            let cand = s[i..j].trim_end_matches('.');
            let end = i + cand.len();
            let parts: Vec<&str> = cand.split('.').collect();
            let is_ip = parts.len() == 4
                && parts.iter().all(|p| {
                    !p.is_empty() && p.len() <= 3 && p.parse::<u16>().is_ok_and(|v| v <= 255)
                });
            let after_ok = end >= b.len() || !b[end].is_ascii_alphanumeric();
            if is_ip && after_ok {
                if cand.starts_with("127.") || cand == "0.0.0.0" {
                    out.push_str(cand);
                } else {
                    out.push_str("[IP]");
                }
                i = end;
                continue;
            }
            out.push_str(&s[i..j]);
            i = j;
            continue;
        }
        let ch = s[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Keys whose value names or identifies the player.
const IDENTITY_KEYS: [&str; 23] = [
    "name",
    "player",
    "player_name",
    "display_name",
    "character",
    "char",
    "identity",
    "identity_id",
    "license",
    "steam",
    "discord",
    "user",
    "username",
    "email",
    "nick",
    "nickname",
    // Server addresses (the report carries a hash of the address instead).
    "endpoint",
    "addr",
    "address",
    "host",
    "server_addr",
    "asset_http",
    "target",
];

/// Word-level pass: `key=value` identity values, long hex ids, long digit ids, e-mails.
fn redact_words(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for (i, word) in s.split(' ').enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&redact_word(word));
    }
    out
}

fn redact_word(word: &str) -> String {
    if let Some((k, v)) = word.split_once('=') {
        let key = k.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
        if !v.is_empty() && IDENTITY_KEYS.iter().any(|ik| key.eq_ignore_ascii_case(ik)) {
            return format!("{k}=[REDACTED]");
        }
        return format!("{k}={}", redact_word(v));
    }
    let core = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '@' && c != '.');
    let is_email = core.split_once('@').is_some_and(|(user, dom)| {
        !user.is_empty()
            && dom.contains('.')
            && dom
                .rsplit('.')
                .next()
                .is_some_and(|tld| tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic()))
    });
    if is_email {
        return word.replace(core, "[EMAIL]");
    }
    let hex_run = longest_run(word, |c| c.is_ascii_hexdigit());
    if hex_run >= 32 {
        return redact_runs(word, 32, |c| c.is_ascii_hexdigit(), "[ID]");
    }
    if longest_run(word, |c| c.is_ascii_digit()) >= 15 {
        return redact_runs(word, 15, |c| c.is_ascii_digit(), "[ID]");
    }
    word.to_owned()
}

fn longest_run(s: &str, f: impl Fn(char) -> bool) -> usize {
    let (mut best, mut cur) = (0, 0);
    for c in s.chars() {
        if f(c) {
            cur += 1;
            best = best.max(cur);
        } else {
            cur = 0;
        }
    }
    best
}

fn redact_runs(s: &str, min: usize, f: impl Fn(char) -> bool, with: &str) -> String {
    let mut out = String::new();
    let mut run = String::new();
    for c in s.chars() {
        if f(c) {
            run.push(c);
        } else {
            out.push_str(if run.chars().count() >= min {
                with
            } else {
                &run
            });
            run.clear();
            out.push(c);
        }
    }
    out.push_str(if run.chars().count() >= min {
        with
    } else {
        &run
    });
    out
}

/// Names that identify this PC: the Windows user name and the computer name.
pub fn own_names() -> Vec<String> {
    ["USERNAME", "USER", "COMPUTERNAME"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|v| v.trim().to_owned())
        .filter(|v| v.chars().count() >= 3)
        .collect()
}

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut t: String = s.chars().take(max).collect();
    t.push('…');
    t
}

/// Same line except for numbers (so `took 12ms` and `took 13ms` count as one problem).
fn shape(s: &str) -> String {
    s.chars().filter(|c| !c.is_ascii_digit()).collect()
}

fn read_tail(path: &Path, max: u64) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut f = fs::File::open(path).ok()?;
    let len = meta.len();
    if len > max {
        f.seek(SeekFrom::Start(len - max)).ok()?;
    }
    let mut buf = Vec::new();
    f.take(max).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn mtime_secs(path: &Path) -> Option<u64> {
    let m = fs::symlink_metadata(path).ok()?;
    if !m.is_file() {
        return None;
    }
    m.modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// Looks at the game's logs for problems newer than `settings`.
///
/// `log_files` are `americasm.log` copies to read (missing ones are skipped); `crash_logs` are
/// `asi-crash.log` candidates.
pub fn scan(
    settings: &BugReportSettings,
    log_files: &[PathBuf],
    crash_logs: &[PathBuf],
    own: &[String],
) -> Scan {
    let mut out = Scan {
        newest_ts: settings.last_log_ts.clone(),
        newest_crash_mtime: settings.last_crash_mtime,
        ..Scan::default()
    };
    // Read the one log with the newest line (the AppData copy and the install copy are the same
    // lines when both exist).
    let mut best: Option<String> = None;
    let mut best_ts = String::new();
    for p in log_files {
        if let Some(text) = read_tail(p, MAX_LOG_READ) {
            let last = text
                .lines()
                .rev()
                .find_map(|l| split_log_line(l).map(|(ts, ..)| ts.to_owned()))
                .unwrap_or_default();
            if best.is_none() || last > best_ts {
                best_ts = last;
                best = Some(text);
            }
        }
    }
    let mut context: Vec<(Option<i64>, String)> = Vec::new();
    let mut problem_times: Vec<i64> = Vec::new();
    if let Some(text) = best {
        for line in text.lines() {
            let Some((ts, ver, cat, detail)) = split_log_line(line) else {
                continue;
            };
            if ts <= settings.last_log_ts.as_str() {
                continue;
            }
            if ts > out.newest_ts.as_str() {
                out.newest_ts = ts.to_owned();
            }
            if let Some(v) = ver.strip_prefix('v').and_then(|v| v.split(' ').next()) {
                out.client_version = Some(v.to_owned());
            }
            match cat {
                "connect_started" => {
                    if let Some(ep) = value_of(detail, "endpoint") {
                        out.server_hash = Some(server_hash(ep));
                        out.resources.clear();
                    }
                }
                "resource_loaded" => {
                    if let (Some(r), Some(v)) =
                        (value_of(detail, "resource"), value_of(detail, "version"))
                    {
                        let item = anonymise(&format!("{r}@{v}"), own);
                        out.resources.retain(|x| x != &item);
                        if out.resources.len() < 300 {
                            out.resources.push(item);
                        }
                    }
                }
                _ => {}
            }
            let clean = anonymise(line, own);
            context.push((ts_ms(ts), clean));
            if let Some(kind) = classify(cat, detail) {
                if let Some(t) = ts_ms(ts) {
                    problem_times.push(t);
                }
                let text = clip_chars(&anonymise(detail, own), MAX_PROBLEM_CHARS);
                let key = shape(&text);
                if let Some(p) = out
                    .problems
                    .iter_mut()
                    .find(|p| p.kind == kind && p.category == cat && shape(&p.text) == key)
                {
                    p.count = p.count.saturating_add(1);
                } else if out.problems.len() < MAX_PROBLEMS {
                    out.problems.push(Problem {
                        kind,
                        ts: ts.to_owned(),
                        category: cat.to_owned(),
                        text,
                        count: 1,
                    });
                }
            }
        }
    }
    // Keep the lines from two minutes before each problem until shortly after it.
    let mut context: Vec<String> = if problem_times.is_empty() {
        context.into_iter().map(|(_, l)| l).collect()
    } else {
        context
            .into_iter()
            .filter(|(t, _)| {
                t.is_none_or(|t| {
                    problem_times
                        .iter()
                        .any(|p| t >= p - CONTEXT_BEFORE_MS && t <= p + CONTEXT_AFTER_MS)
                })
            })
            .map(|(_, l)| l)
            .collect()
    };
    if context.len() > MAX_CONTEXT_LINES {
        context.drain(..context.len() - MAX_CONTEXT_LINES);
    }
    let mut bytes: usize = context.iter().map(|l| l.len() + 1).sum();
    while bytes > MAX_CONTEXT_BYTES && !context.is_empty() {
        bytes -= context.remove(0).len() + 1;
    }
    out.context = context;

    for p in crash_logs {
        let Some(mt) = mtime_secs(p) else { continue };
        if mt <= settings.last_crash_mtime {
            continue;
        }
        out.newest_crash_mtime = out.newest_crash_mtime.max(mt);
        if out.crash_log.is_some() {
            continue;
        }
        if let Some(text) = read_tail(p, 256 * 1024) {
            let lines: Vec<&str> = text.lines().collect();
            let start = lines.len().saturating_sub(MAX_CRASH_LINES);
            let clean: Vec<String> = lines[start..].iter().map(|l| anonymise(l, own)).collect();
            let first = clean
                .iter()
                .rev()
                .find(|l| l.contains("[americasm-panic]") || contains_ci(l, "[americasm-veh]"))
                .cloned()
                .unwrap_or_else(|| "The game crashed (see crash log).".to_owned());
            out.problems.insert(
                0,
                Problem {
                    kind: ProblemKind::Crash,
                    ts: String::new(),
                    category: "asi-crash.log".to_owned(),
                    text: clip_chars(&first, MAX_PROBLEM_CHARS),
                    count: 1,
                },
            );
            out.problems.truncate(MAX_PROBLEMS);
            out.crash_log = Some(clean.join("\n"));
        }
    }
    out
}

/// PC facts that help reproduce a bug and identify no one: Windows build, memory, CPU threads,
/// graphics card and driver version.
pub fn system_info() -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = Vec::new();
    if let Ok(n) = std::thread::available_parallelism() {
        v.push(("cpu_threads".to_owned(), n.get().to_string()));
    }
    #[cfg(windows)]
    win_info::collect(&mut v);
    v.into_iter()
        .map(|(k, val)| (k, anonymise(&clip_chars(&val, 120), &own_names())))
        .collect()
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod win_info {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn reg_str(key: HKEY, sub: &str, name: &str) -> Option<String> {
        let (sub_w, name_w) = (wide(sub), wide(name));
        let mut buf = [0u16; 512];
        let mut len = (buf.len() * 2) as u32;
        // SAFETY: buffers are valid and sized; RegGetValueW writes at most `len` bytes.
        let rc = unsafe {
            RegGetValueW(
                key,
                sub_w.as_ptr(),
                name_w.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &raw mut len,
            )
        };
        if rc != 0 {
            return None;
        }
        let n = (len as usize / 2).min(buf.len());
        let s = String::from_utf16_lossy(&buf[..n]);
        let s = s.trim_end_matches('\0').trim().to_owned();
        (!s.is_empty()).then_some(s)
    }

    fn reg_dword(key: HKEY, sub: &str, name: &str) -> Option<u32> {
        let (sub_w, name_w) = (wide(sub), wide(name));
        let mut val: u32 = 0;
        let mut len = 4u32;
        // SAFETY: `val` is a valid 4-byte buffer.
        let rc = unsafe {
            RegGetValueW(
                key,
                sub_w.as_ptr(),
                name_w.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&raw mut val).cast(),
                &raw mut len,
            )
        };
        (rc == 0).then_some(val)
    }

    pub fn collect(v: &mut Vec<(String, String)>) {
        const NT: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
        let product = reg_str(HKEY_LOCAL_MACHINE, NT, "ProductName").unwrap_or_default();
        let display = reg_str(HKEY_LOCAL_MACHINE, NT, "DisplayVersion").unwrap_or_default();
        let build = reg_str(HKEY_LOCAL_MACHINE, NT, "CurrentBuild").unwrap_or_default();
        let ubr = reg_dword(HKEY_LOCAL_MACHINE, NT, "UBR");
        if !build.is_empty() {
            // Windows 11 still says "Windows 10" in ProductName; the build number tells.
            let name = if build.parse::<u32>().is_ok_and(|b| b >= 22_000) {
                product.replace("Windows 10", "Windows 11")
            } else {
                product
            };
            let ubr = ubr.map(|u| format!(".{u}")).unwrap_or_default();
            v.push((
                "windows".to_owned(),
                format!("{name} {display} build {build}{ubr}")
                    .trim()
                    .to_owned(),
            ));
        }
        let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        // SAFETY: `m` is a valid MEMORYSTATUSEX with dwLength set.
        if unsafe { GlobalMemoryStatusEx(&raw mut m) } != 0 {
            let gb = |b: u64| format!("{:.1} GB", b as f64 / 1_073_741_824.0);
            v.push(("ram_total".to_owned(), gb(m.ullTotalPhys)));
            v.push(("ram_free".to_owned(), gb(m.ullAvailPhys)));
        }
        const GPU: &str =
            r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";
        let mut n = 0;
        for i in 0..8 {
            let sub = format!("{GPU}\\{i:04}");
            let Some(desc) = reg_str(HKEY_LOCAL_MACHINE, &sub, "DriverDesc") else {
                continue;
            };
            let drv = reg_str(HKEY_LOCAL_MACHINE, &sub, "DriverVersion").unwrap_or_default();
            let key = if n == 0 {
                "gpu".to_owned()
            } else {
                format!("gpu{}", n + 1)
            };
            v.push((key, format!("{desc} (driver {drv})")));
            n += 1;
            if n >= 3 {
                break;
            }
        }
    }
}

/// JSON string with quotes.
pub fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// UTC time stamp in the log's format.
pub fn utc_ts(t: SystemTime) -> String {
    let ms = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis()) as i64;
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        sod / 3600,
        (sod / 60) % 60,
        sod % 60
    )
}

/// A random-looking report id (not tied to the player or PC).
pub fn new_report_id() -> String {
    let mut h = blake3::Hasher::new();
    h.update(
        &SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
            .to_le_bytes(),
    );
    h.update(&std::process::id().to_le_bytes());
    let stack = 0u8;
    h.update(&(std::ptr::addr_of!(stack) as usize).to_le_bytes());
    h.finalize().to_hex()[..16].to_owned()
}

/// Builds the JSON report for `scan`, or `None` when there's nothing to report.
pub fn build_report(
    scan: &Scan,
    report_id: &str,
    launcher_version: &str,
    now: &str,
) -> Option<String> {
    if scan.problems.is_empty() {
        return None;
    }
    let mut kinds: Vec<ProblemKind> = scan.problems.iter().map(|p| p.kind).collect();
    kinds.sort();
    kinds.dedup();
    let mut j = String::new();
    j.push('{');
    j.push_str(&format!("\"schema\":{},", json_str(SCHEMA)));
    j.push_str(&format!("\"report_id\":{},", json_str(report_id)));
    j.push_str(&format!("\"created_utc\":{},", json_str(now)));
    j.push_str(&format!(
        "\"launcher_version\":{},",
        json_str(launcher_version)
    ));
    j.push_str(&format!(
        "\"client_version\":{},",
        json_str(scan.client_version.as_deref().unwrap_or(""))
    ));
    j.push_str(&format!("\"os\":{},", json_str(std::env::consts::OS)));
    j.push_str(&format!(
        "\"server_hash\":{},",
        json_str(scan.server_hash.as_deref().unwrap_or(""))
    ));
    j.push_str(&format!(
        "\"resources\":[{}],",
        scan.resources
            .iter()
            .map(|r| json_str(r))
            .collect::<Vec<_>>()
            .join(",")
    ));
    j.push_str("\"system\":{");
    for (i, (k, v)) in system_info().iter().enumerate() {
        if i > 0 {
            j.push(',');
        }
        j.push_str(&format!("{}:{}", json_str(k), json_str(v)));
    }
    j.push_str("},");
    j.push_str("\"trigger\":\"auto\",");
    j.push_str(&format!(
        "\"kinds\":[{}],",
        kinds
            .iter()
            .map(|k| json_str(k.as_str()))
            .collect::<Vec<_>>()
            .join(",")
    ));
    j.push_str("\"problems\":[");
    for (i, p) in scan.problems.iter().enumerate() {
        if i > 0 {
            j.push(',');
        }
        j.push_str(&format!(
            "{{\"kind\":{},\"ts\":{},\"category\":{},\"text\":{},\"count\":{}}}",
            json_str(p.kind.as_str()),
            json_str(&p.ts),
            json_str(&p.category),
            json_str(&p.text),
            p.count
        ));
    }
    j.push_str("],");
    j.push_str(&format!(
        "\"log_tail\":{},",
        json_str(&scan.context.join("\n"))
    ));
    match &scan.crash_log {
        Some(c) => j.push_str(&format!("\"crash_log\":{}", json_str(c))),
        None => j.push_str("\"crash_log\":null"),
    }
    j.push('}');
    if j.len() > MAX_REPORT_BYTES {
        // Too big: drop the context, then the crash log tail, then problems. A report that is
        // still too big with nothing left to drop is not sent.
        let mut smaller = scan.clone();
        if !smaller.context.is_empty() {
            let keep = smaller.context.len() / 2;
            smaller.context.drain(..smaller.context.len() - keep);
        } else if smaller.crash_log.is_some() {
            smaller.crash_log = None;
        } else if !smaller.problems.is_empty() {
            smaller.problems.truncate(smaller.problems.len() / 2);
        } else {
            return None;
        }
        return build_report(&smaller, report_id, launcher_version, now);
    }
    Some(j)
}

/// Folder holding reports waiting to be sent.
pub fn queue_dir(app_dir: &Path) -> PathBuf {
    app_dir.join("bug-reports").join("queue")
}

/// Saves a report in the queue, keeping at most [`MAX_QUEUED`] (oldest dropped).
pub fn enqueue(app_dir: &Path, report_id: &str, json: &str) -> std::io::Result<PathBuf> {
    let dir = queue_dir(app_dir);
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{report_id}.json"));
    let tmp = dir.join(format!("{report_id}.json.tmp"));
    fs::write(&tmp, json)?;
    fs::rename(&tmp, &path)?;
    let mut all = queued(app_dir);
    while all.len() > MAX_QUEUED {
        let _ = fs::remove_file(all.remove(0));
    }
    Ok(path)
}

/// Queued reports, oldest first.
pub fn queued(app_dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(queue_dir(app_dir)) else {
        return Vec::new();
    };
    let mut v: Vec<(SystemTime, PathBuf)> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .filter_map(|p| {
            let m = fs::symlink_metadata(&p).ok()?;
            (m.is_file() && m.len() as usize <= MAX_REPORT_BYTES)
                .then(|| (m.modified().unwrap_or(UNIX_EPOCH), p))
        })
        .collect();
    v.sort();
    v.into_iter().map(|(_, p)| p).collect()
}

/// Deletes every queued report (used when the player turns reports off).
pub fn clear_queue(app_dir: &Path) {
    for p in queued(app_dir) {
        let _ = fs::remove_file(p);
    }
}

/// What one background run did.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RunOutcome {
    /// Problems found in this run.
    pub found: usize,
    pub sent: usize,
    pub still_queued: usize,
    pub error: Option<String>,
}

/// Looks for new problems, queues a report and sends every queued one. Call on a worker thread
/// and only when the player said yes.
pub fn run_once(
    app_dir: &Path,
    log_files: &[PathBuf],
    crash_logs: &[PathBuf],
    send: &dyn Fn(&str) -> Result<(), String>,
) -> RunOutcome {
    let mut out = RunOutcome::default();
    let mut settings = BugReportSettings::load(app_dir);
    if settings.consent != Consent::Yes {
        return out;
    }
    let s = scan(&settings, log_files, crash_logs, &own_names());
    out.found = s.problems.len();
    let id = new_report_id();
    if let Some(json) = build_report(
        &s,
        &id,
        env!("CARGO_PKG_VERSION"),
        &utc_ts(SystemTime::now()),
    ) && let Err(e) = enqueue(app_dir, &id, &json)
    {
        out.error = Some(format!("couldn't save the report: {e}"));
    }
    settings.last_log_ts = s.newest_ts;
    settings.last_crash_mtime = s.newest_crash_mtime;
    // Another window may have changed the answer meanwhile: keep that answer.
    settings.consent = BugReportSettings::load(app_dir).consent;
    let _ = settings.save(app_dir);
    if settings.consent != Consent::Yes {
        clear_queue(app_dir);
        return out;
    }
    for p in queued(app_dir) {
        let Ok(json) = fs::read_to_string(&p) else {
            let _ = fs::remove_file(&p);
            continue;
        };
        match send(&json) {
            Ok(()) => {
                let _ = fs::remove_file(&p);
                out.sent += 1;
            }
            Err(e) => {
                out.error = Some(e);
                break;
            }
        }
    }
    out.still_queued = queued(app_dir).len();
    out
}

/// Sends one report to [`BUG_REPORT_URL`].
pub fn send_report(json: &str) -> Result<(), String> {
    crate::winhttp::https_post_json(
        BUG_REPORT_URL,
        BUG_REPORT_HOSTS,
        json.as_bytes(),
        Duration::from_secs(20),
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// The newest crash log's modified time (so turning reports on doesn't send an old crash).
pub fn newest_mtime(paths: &[PathBuf]) -> u64 {
    paths
        .iter()
        .filter_map(|p| mtime_secs(p))
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("am-bugrep-{name}-{}", new_report_id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn settings_round_trip_and_default_is_ask() {
        assert_eq!(BugReportSettings::parse("").consent, Consent::Ask);
        let mut s = BugReportSettings::default();
        s.set_consent(true, "2026-12-17T14:00:00.000Z", 5);
        let back = BugReportSettings::parse(&s.to_text());
        assert_eq!(back, s);
        assert_eq!(back.consent, Consent::Yes);
        s.set_consent(false, "x", 0);
        assert_eq!(BugReportSettings::parse(&s.to_text()).consent, Consent::No);
    }

    #[test]
    fn classifies_script_native_nui_and_crash_lines() {
        assert_eq!(
            classify(
                "script",
                "[shop] SCRIPT ERROR: @shop/client.lua:12: attempt to index a nil value"
            ),
            Some(ProblemKind::Script)
        );
        assert_eq!(
            classify("script", "[shop] ERROR: boom"),
            Some(ProblemKind::Script)
        );
        assert_eq!(
            classify("script", "[shop] stopped: watchdog"),
            Some(ProblemKind::Script)
        );
        assert_eq!(classify("script", "[shop] payment error happened"), None);
        assert_eq!(classify("script", "[shop] hello"), None);
        assert_eq!(
            classify("native_call_refused", "0x1234"),
            Some(ProblemKind::Native)
        );
        assert_eq!(
            classify("native_notify_unresolved", "a,b"),
            Some(ProblemKind::Native)
        );
        assert_eq!(classify("native_notify", "route=x"), None);
        assert_eq!(
            classify("nui_mount_err", "resource=x"),
            Some(ProblemKind::Nui)
        );
        assert_eq!(
            classify("nui_asset_refused", "url=x"),
            Some(ProblemKind::Nui)
        );
        assert_eq!(classify("nui_attach", "ok"), None);
        assert_eq!(
            classify(
                "boot",
                "[americasm-panic] sha=abc thread=main at x.rs:1:2: oops"
            ),
            Some(ProblemKind::Crash)
        );
        assert_eq!(classify("connect_error", "endpoint=x err=y"), None);
    }

    #[test]
    fn anonymises_ips_ids_users_and_names() {
        let own = vec!["LucasPC".to_owned(), "lucas".to_owned()];
        let line = r"C:\Users\Lucas\AppData endpoint=192.168.1.20:30120 peer=8.8.8.8 name=Bob token=abc key=7f3a9c2e7f3a9c2e7f3a9c2e7f3a9c2e7f3a host LucasPC discord=123456789012345678 mail a.b@c.se ok 127.0.0.1";
        let out = anonymise(line, &own);
        for bad in [
            "Lucas",
            "lucas",
            "192.168",
            "8.8.8.8",
            "Bob",
            "abc",
            "7f3a9c2e7f3a9c2e7f3a",
            "123456789012345678",
            "a.b@c.se",
        ] {
            assert!(!out.contains(bad), "{bad} left in {out}");
        }
        assert!(out.contains("127.0.0.1"));
        assert!(out.contains("ok"));
        // Versions and plain numbers stay.
        assert_eq!(anonymise("v3.5.0 took 12ms", &[]), "v3.5.0 took 12ms");
    }

    #[test]
    fn scan_finds_only_new_problems_and_dedupes() {
        let d = tmp("scan");
        let log = d.join("americasm.log");
        fs::write(
            &log,
            "[2026-12-17T10:00:00.000Z] [v3.5.0 proto=7] [script] [old] ERROR: before consent\n\
             [2026-12-17T12:00:00.000Z] [v3.5.0 proto=7] [world_ready] ok\n\
             [2026-12-17T12:00:01.000Z] [v3.5.0 proto=7] [script] [shop] ERROR: nil at line 12\n\
             [2026-12-17T12:00:02.000Z] [v3.5.0 proto=7] [script] [shop] ERROR: nil at line 13\n\
             [2026-12-17T12:00:03.000Z] [v3.5.0 proto=7] [nui_mount_err] resource=hud url=x err=404\n\
             [2026-12-17T12:00:04.000Z] [v3.5.0 proto=7] [native_call_refused] 0xDEAD by peer 8.8.4.4\n",
        )
        .unwrap();
        let st = BugReportSettings {
            consent: Consent::Yes,
            last_log_ts: "2026-12-17T11:00:00.000Z".to_owned(),
            last_crash_mtime: 0,
        };
        let s = scan(&st, std::slice::from_ref(&log), &[], &[]);
        assert_eq!(s.problems.len(), 3, "{:?}", s.problems);
        assert_eq!(s.problems[0].count, 2);
        assert_eq!(s.problems[0].kind, ProblemKind::Script);
        assert_eq!(s.client_version.as_deref(), Some("3.5.0"));
        assert_eq!(s.newest_ts, "2026-12-17T12:00:04.000Z");
        assert!(!s.context.iter().any(|l| l.contains("before consent")));
        assert!(!s.context.iter().any(|l| l.contains("8.8.4.4")));
        let json = build_report(&s, "abc", "3.5.0", "2026-12-17T12:01:00.000Z").unwrap();
        assert!(json.starts_with("{\"schema\":\"americasm.bugreport/1\""));
        assert!(json.contains("\"kinds\":[\"script\",\"native\",\"nui\"]"));
        // Nothing new the second time.
        let st2 = BugReportSettings {
            last_log_ts: s.newest_ts.clone(),
            ..st
        };
        assert!(scan(&st2, &[log], &[], &[]).problems.is_empty());
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn new_crash_log_is_a_crash_problem_once() {
        let d = tmp("crash");
        let c = d.join("asi-crash.log");
        fs::write(
            &c,
            "[americasm-veh] unhandled process terminating exception=0xC0000005\n",
        )
        .unwrap();
        let st = BugReportSettings {
            consent: Consent::Yes,
            ..BugReportSettings::default()
        };
        let s = scan(&st, &[], std::slice::from_ref(&c), &[]);
        assert_eq!(s.problems[0].kind, ProblemKind::Crash);
        assert!(s.crash_log.is_some());
        let st2 = BugReportSettings {
            last_crash_mtime: s.newest_crash_mtime,
            ..st
        };
        assert!(scan(&st2, &[], &[c], &[]).problems.is_empty());
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn run_once_queues_sends_and_respects_consent() {
        let d = tmp("run");
        let app = d.join("app");
        let log = d.join("americasm.log");
        fs::write(
            &log,
            "[2026-12-17T12:00:01.000Z] [v3.5.0 proto=7] [script] [shop] ERROR: boom\n",
        )
        .unwrap();
        // No answer yet: nothing happens.
        let r = run_once(&app, std::slice::from_ref(&log), &[], &|_| Ok(()));
        assert_eq!(r, RunOutcome::default());
        let mut s = BugReportSettings::default();
        s.set_consent(true, "2026-12-17T11:00:00.000Z", 0);
        s.save(&app).unwrap();
        // Send fails: report stays queued.
        let r = run_once(&app, std::slice::from_ref(&log), &[], &|_| Err("offline".into()));
        assert_eq!((r.found, r.sent, r.still_queued), (1, 0, 1));
        // Next start sends it; the line isn't reported twice.
        let sent = std::cell::RefCell::new(Vec::new());
        let r = run_once(&app, &[log], &[], &|j| {
            sent.borrow_mut().push(j.to_owned());
            Ok(())
        });
        assert_eq!((r.found, r.sent, r.still_queued), (0, 1, 0));
        assert!(sent.borrow()[0].contains("ERROR: boom"));
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn deeper_context_server_hash_and_resources() {
        let d = tmp("deep");
        let log = d.join("americasm.log");
        let mut text = String::new();
        // An old line (10 min before), a connect, resources, then an error.
        text.push_str("[2026-12-17T11:50:00.000Z] [v3.5.0 proto=7] [boot] far away\n");
        text.push_str("[2026-12-17T11:58:30.000Z] [v3.5.0 proto=7] [connect_started] endpoint=play.example.com:30120 nick=Lucas\n");
        text.push_str("[2026-12-17T11:58:40.000Z] [v3.5.0 proto=7] [resource_loaded] resource=shop version=1.2.0\n");
        text.push_str("[2026-12-17T11:59:00.000Z] [v3.5.0 proto=7] [nui_js_error] [shop] {\"kind\":\"error\",\"msg\":\"x is undefined\"}\n");
        fs::write(&log, text).unwrap();
        let st = BugReportSettings {
            consent: Consent::Yes,
            last_log_ts: "2026-12-17T11:00:00.000Z".to_owned(),
            last_crash_mtime: 0,
        };
        let s = scan(&st, &[log], &[], &[]);
        assert_eq!(s.problems.len(), 1);
        assert_eq!(s.problems[0].kind, ProblemKind::Nui);
        assert_eq!(
            s.server_hash.as_deref(),
            Some(server_hash("play.example.com:30120").as_str())
        );
        assert_eq!(s.resources, vec!["shop@1.2.0".to_owned()]);
        assert!(!s.context.iter().any(|l| l.contains("far away")));
        assert!(s.context.iter().any(|l| l.contains("connect_started")));
        assert!(!s.context.iter().any(|l| l.contains("Lucas")));
        let json = build_report(&s, "id1", "3.5.0", "now").unwrap();
        assert!(json.contains("\"resources\":[\"shop@1.2.0\"]"));
        assert!(json.contains("\"system\":{\"cpu_threads\""));
        assert!(!json.contains("play.example.com"));
        assert_eq!(ts_ms("1970-01-01T00:00:01.500Z"), Some(1500));
        assert_eq!(
            ts_ms("2026-12-17T00:00:00.000Z").map(|m| m / 86_400_000),
            Some(20_804)
        );
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn utc_ts_matches_log_format() {
        let t = UNIX_EPOCH + Duration::from_millis(1_797_516_000_123);
        let s = utc_ts(t);
        assert!(is_log_ts(&s), "{s}");
        assert_eq!(&s[..4], "2026");
    }
}
