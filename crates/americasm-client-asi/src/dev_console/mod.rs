//! The `F8` console's command registry, variables, key binds, developer mode, log levels and the
//! data its developer overlays draw.
//!
//! - Commands: [`COMMANDS`] names every built-in command with its usage, help and whether it
//!   needs developer mode; [`crate::overlay_ui`] runs them. Commands that client resources
//!   register (`RegisterCommand`) run through the same prompt and show in `cmdlist`.
//! - Variables: [`vars::VarStore`] (`set`, `seta`, server-replicated read-only values).
//! - Binds: [`binds::BindTable`] (`bind`, `unbind`, `rbind`), sequences with `;` and `wait`.
//! - Developer mode: on when the server replicates `sv_devMode true` (`setr sv_devMode true`) or
//!   the game was started with `AMERICASM_DEV_MODE=1`.
//! - `console.cfg` in the multiplayer data folder keeps `seta` values and binds.

pub mod binds;
pub mod netstats;
pub mod overlays;
pub mod story;
pub mod stream;
pub mod vars;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use binds::{BindTable, Scheduler, SeqStep};
use vars::VarStore;

/// Saved `seta` values and binds, inside the multiplayer data folder.
pub const CONSOLE_CFG_FILENAME: &str = "console.cfg";
/// Largest `console.cfg` read.
pub const MAX_CFG_BYTES: u64 = 64 * 1024;
/// Launch flag that turns developer mode on for this client.
pub const DEV_MODE_ENV: &str = "AMERICASM_DEV_MODE";

/// Severity of a console line.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum LogLevel {
    Info,
    Warning,
    Error,
}

impl LogLevel {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warning => "WARN",
            Self::Error => "ERROR",
        }
    }
}

/// A console line split into what the console shows: level, source and text.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LineStyle<'a> {
    pub level: LogLevel,
    /// The resource (or client part) the line came from, `""` for the console itself.
    pub source: &'a str,
    pub body: &'a str,
    /// The echo of what the player typed (`> cmd`).
    pub is_input: bool,
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

fn starts_ci(haystack: &str, needle: &str) -> bool {
    haystack.len() >= needle.len()
        && haystack.as_bytes()[..needle.len()].eq_ignore_ascii_case(needle.as_bytes())
}

/// Reads level and source from a console line. Lines from resources start with `[name]`; the
/// level comes from the word a line opens with (`ERROR`, `WARNING`, `USAGE:` ...).
pub fn classify_line(line: &str) -> LineStyle<'_> {
    if let Some(rest) = line.strip_prefix("> ") {
        return LineStyle {
            level: LogLevel::Info,
            source: "",
            body: rest,
            is_input: true,
        };
    }
    let (source, body) = match line.strip_prefix('[').and_then(|r| r.split_once(']')) {
        Some((src, rest))
            if !src.is_empty() && src.len() <= 64 && !src.contains(char::is_whitespace) =>
        {
            (src, rest.trim_start())
        }
        _ => ("", line),
    };
    // A resource says its level with the word it opens with (script errors start with `ERROR:`,
    // watchdog notices with `WARNING:`), so `print('payment failed')` stays what it is. The
    // client's own lines have no source and say it anywhere.
    let own = source.is_empty();
    let error = starts_ci(body, "error")
        || starts_ci(body, "stopped:")
        || own && (contains_ci(body, "error:") || contains_ci(body, " failed"));
    let warning = starts_ci(body, "warn")
        || own
            && (starts_ci(body, "usage:")
                || starts_ci(body, "unknown")
                || starts_ci(body, "access denied"))
        || source == "script" && contains_ci(body, "were dropped");
    let level = if error {
        LogLevel::Error
    } else if warning {
        LogLevel::Warning
    } else {
        LogLevel::Info
    };
    LineStyle {
        level,
        source,
        body,
        is_input: false,
    }
}

/// Formats a line so [`classify_line`] reads back `level` and `source`.
pub fn format_line(level: LogLevel, source: &str, text: &str) -> String {
    let prefix = match level {
        LogLevel::Info => "",
        LogLevel::Warning => "WARNING: ",
        LogLevel::Error => "ERROR: ",
    };
    if source.is_empty() {
        format!("{prefix}{text}")
    } else {
        format!("[{source}] {prefix}{text}")
    }
}

/// One built-in console command.
#[derive(Copy, Clone, Debug)]
pub struct CommandSpec {
    pub name: &'static str,
    pub usage: &'static str,
    pub help: &'static str,
    /// Needs developer mode.
    pub dev_only: bool,
}

const fn cmd(
    name: &'static str,
    usage: &'static str,
    help: &'static str,
    dev_only: bool,
) -> CommandSpec {
    CommandSpec {
        name,
        usage,
        help,
        dev_only,
    }
}

/// Every built-in console command, in the order `cmdlist` shows them.
pub const COMMANDS: &[CommandSpec] = &[
    cmd("help", "help [command]", "Show how to use a command", false),
    cmd(
        "cmdlist",
        "cmdlist [filter]",
        "List commands, resource commands and variables",
        false,
    ),
    cmd("clear", "clear", "Empty the console", false),
    cmd(
        "profiler",
        "profiler record [seconds] | stop | status | view | save",
        "Record how long each resource's scripts take; save writes a trace for ui.perfetto.dev",
        false,
    ),
    cmd("openlog", "openlog", "Open the client log in the text editor", false),
    cmd(
        "connect",
        "connect <host>",
        "Join a server (host or host:port)",
        false,
    ),
    cmd(
        "disconnect",
        "disconnect",
        "Leave the server, back to the server list",
        false,
    ),
    cmd(
        "quit",
        "quit [reason]",
        "Leave the server and close the game",
        false,
    ),
    cmd(
        "storymode",
        "storymode",
        "Leave multiplayer and restart the game in story mode",
        false,
    ),
    cmd(
        "status",
        "status",
        "Connection, ping, player id and voice",
        false,
    ),
    cmd("say", "say <message>", "Send a chat message", false),
    cmd(
        "set",
        "set <name> <value>",
        "Set a variable for this session",
        false,
    ),
    cmd(
        "seta",
        "seta <name> <value>",
        "Set a variable and save it to console.cfg",
        false,
    ),
    cmd(
        "bind",
        "bind [keyboard <key> \"<command>\"]",
        "List binds, or run a command on a key",
        false,
    ),
    cmd(
        "unbind",
        "unbind keyboard <key>",
        "Remove the binds of a key",
        false,
    ),
    cmd(
        "rbind",
        "rbind <resource> keyboard <key> \"<command>\"",
        "Bind a key only while a resource runs",
        false,
    ),
    cmd(
        "binds",
        "binds",
        "List key mappings and console binds",
        false,
    ),
    cmd(
        "wait",
        "wait <ms>",
        "Pause a command sequence (a; wait 500; b)",
        false,
    ),
    cmd(
        "devmode",
        "devmode",
        "Say whether developer mode is on and why",
        false,
    ),
    cmd("strmem", "strmem", "List streamed assets by size", true),
    cmd(
        "strlist",
        "strlist [filter]",
        "List every mounted streaming entry",
        true,
    ),
    cmd(
        "nui_devtools",
        "nui_devtools [1|0|true|false]",
        "Open (1, the default) or close (0) the page browser's web dev tools",
        true,
    ),
    cmd(
        "nui_list",
        "nui_list",
        "List every resource page: state, load time, focus",
        false,
    ),
    cmd(
        "nui_stats",
        "nui_stats",
        "Page counters, browser processes and memory",
        false,
    ),
    cmd(
        "nui_reload",
        "nui_reload <resource>",
        "Reload a resource's page",
        true,
    ),
    cmd(
        "devhud",
        "devhud [on|off]",
        "Show position, heading and scope counts",
        false,
    ),
    cmd(
        "netdump",
        "netdump [start|stop]",
        "Record anonymised network frames",
        false,
    ),
    cmd(
        "capture",
        "capture",
        "Log every nearby player and car this client holds",
        false,
    ),
    cmd(
        "diag",
        "diag",
        "Export a redacted diagnostics report",
        false,
    ),
    cmd("photo", "photo", "Toggle photo mode", false),
    cmd(
        "gadget",
        "gadget <rod|binoculars|flashlight|off>",
        "Hold a gadget",
        false,
    ),
    cmd(
        "hudhide",
        "hudhide <wheel|off|id,id,...>",
        "Hide game HUD parts",
        false,
    ),
    cmd(
        "hudshow",
        "hudshow <part id|off>",
        "Keep one game HUD part shown",
        false,
    ),
    cmd(
        "streamproof",
        "streamproof [folder]",
        "Check custom content mounting",
        false,
    ),
    cmd(
        "streamreset",
        "streamreset",
        "Forget this server's saved game-file choice for the next join",
        false,
    ),
    cmd(
        "voice_vol",
        "voice_vol <player id> <0.0-2.0>",
        "Set a player's voice volume",
        false,
    ),
    cmd(
        "voice_mute",
        "voice_mute <player id>",
        "Mute or unmute a player's voice",
        false,
    ),
    cmd(
        "voice_vad",
        "voice_vad [on|off]",
        "Voice activity detection",
        false,
    ),
    cmd("voice_test", "voice_test", "Play a short test tone", false),
    cmd(
        "block",
        "block <id|name> [voice|text|both]",
        "Block a player",
        false,
    ),
    cmd(
        "unblock",
        "unblock <id|name|blk:...>",
        "Unblock a player",
        false,
    ),
    cmd(
        "blocks",
        "blocks [clear]",
        "List or clear blocked players",
        false,
    ),
];

/// The built-in command `name` (case-insensitive).
pub fn find_command(name: &str) -> Option<&'static CommandSpec> {
    COMMANDS.iter().find(|c| c.name.eq_ignore_ascii_case(name))
}

/// What the console says when developer mode is off.
pub fn access_denied(name: &str) -> String {
    format!("Access denied: {name} needs developer mode")
}

/// Reads the developer mode launch flag.
pub fn local_dev_flag_from_env() -> bool {
    std::env::var(DEV_MODE_ENV)
        .ok()
        .and_then(|v| vars::parse_bool(&v))
        .unwrap_or(false)
}

/// One synced object for `netobjviewer`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NetObjectRow {
    pub kind: &'static str,
    pub id: u32,
    pub owner: u16,
    pub label: String,
    pub dist_m: f32,
}

/// Streaming state for `strdbg`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamDebug {
    pub vfs_entries: usize,
    pub vfs_bytes: u64,
    pub engine_mounts: usize,
    pub engine_registered: usize,
    pub engine_pending: bool,
}

/// What the runtime tells the console a few times a second.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DevStats {
    pub connected: bool,
    pub fps: u32,
    pub ping_ms: u32,
    pub loss_pct: f32,
    /// This process's share of all CPU cores; `None` where it cannot be read.
    pub cpu_pct: Option<f32>,
    pub net: netstats::NetRates,
    pub net_players: usize,
    pub net_vehicles: usize,
    pub net_npcs: usize,
    /// Nearest synced objects (filled only while `netobjviewer` is on).
    pub net_objects: Vec<NetObjectRow>,
    pub stream: StreamDebug,
    /// Client resources that run now (for `rbind`).
    pub running_resources: Vec<String>,
    /// Variables the server replicates (`setr`).
    pub replicated: Vec<(String, String)>,
    /// Where `net_statsFile` writes, while it writes.
    pub stats_file: Option<String>,
}

/// Flags the runtime reads to know what to collect.
pub const FLAG_NET_EVENT_LOG: u32 = 1 << 0;
pub const FLAG_NET_OBJECTS: u32 = 1 << 1;
pub const FLAG_STREAM_DEBUG: u32 = 1 << 2;
pub const FLAG_PERF: u32 = 1 << 3;

#[cfg(not(test))]
static FLAGS: AtomicU32 = AtomicU32::new(0);
#[cfg(not(test))]
static STATS_FILE: Mutex<Option<String>> = Mutex::new(None);

// Tests get their own flags per thread, so parallel tests never see each other's console.
#[cfg(test)]
thread_local! {
    static FLAGS: AtomicU32 = const { AtomicU32::new(0) };
    static STATS_FILE: Mutex<Option<String>> = const { Mutex::new(None) };
}

#[cfg(not(test))]
fn with_shared<R>(f: impl FnOnce(&AtomicU32, &Mutex<Option<String>>) -> R) -> R {
    f(&FLAGS, &STATS_FILE)
}

#[cfg(test)]
fn with_shared<R>(f: impl FnOnce(&AtomicU32, &Mutex<Option<String>>) -> R) -> R {
    FLAGS.with(|flags| STATS_FILE.with(|file| f(flags, file)))
}

/// The `FLAG_*` bits the console has on.
pub fn flags() -> u32 {
    with_shared(|flags, _| flags.load(Ordering::Relaxed))
}

/// The `net_statsFile` name, while one is set.
pub fn stats_file() -> Option<String> {
    with_shared(|_, file| file.lock().ok().and_then(|g| g.clone()))
}

/// Parses a `console.cfg`: `seta` lines and binds. Returns `(seta, binds, problems)`.
pub fn parse_config(text: &str) -> ConfigFile {
    let mut out = ConfigFile::default();
    for (i, raw) in text.lines().enumerate().take(1024) {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("//") || line.starts_with('#') {
            continue;
        }
        let tokens = crate::command_palette::tokenize_command_line(line).tokens;
        let Some(verb) = tokens.first() else {
            continue;
        };
        match (verb.to_ascii_lowercase().as_str(), tokens.len()) {
            ("seta", 3) => out.seta.push((tokens[1].clone(), tokens[2].clone())),
            ("seta", 2) => out.seta.push((tokens[1].clone(), String::new())),
            ("bind", 4) => out.binds.push(ConfigBind {
                resource: None,
                device: tokens[1].clone(),
                key: tokens[2].clone(),
                command: tokens[3].clone(),
            }),
            ("rbind", 5) => out.binds.push(ConfigBind {
                resource: Some(tokens[1].clone()),
                device: tokens[2].clone(),
                key: tokens[3].clone(),
                command: tokens[4].clone(),
            }),
            _ => out
                .problems
                .push(format!("console.cfg line {}: ignored", i + 1)),
        }
    }
    out
}

/// What [`parse_config`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigFile {
    pub seta: Vec<(String, String)>,
    pub binds: Vec<ConfigBind>,
    pub problems: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigBind {
    pub resource: Option<String>,
    pub device: String,
    pub key: String,
    pub command: String,
}

/// Quotes a value for `console.cfg` (the reader is [`crate::command_palette::tokenize_command_line`]).
pub fn quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The text of `console.cfg` for these variables and binds.
pub fn config_text(vars: &VarStore, binds: &BindTable) -> String {
    let mut text =
        String::from("// AmericasM client console settings, written by seta, bind and rbind.\n");
    for (name, value) in vars.archived_entries() {
        text.push_str(&format!("seta {name} {}\n", quote(&value)));
    }
    for b in binds.list() {
        match &b.resource {
            Some(r) => text.push_str(&format!(
                "rbind {r} keyboard {} {}\n",
                b.key,
                quote(&b.command)
            )),
            None => text.push_str(&format!("bind keyboard {} {}\n", b.key, quote(&b.command))),
        }
    }
    text
}

/// Writes `text` to `<dir>/console.cfg` (temp file, then rename).
pub fn write_config(dir: &Path, text: &str) -> std::io::Result<()> {
    let path = crate::sp_isolation::guard_mp_write_path_io(&dir.join(CONSOLE_CFG_FILENAME))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = crate::sp_isolation::guard_mp_write_path_io(&path.with_extension("cfg.tmp"))?;
    std::fs::write(&tmp, text)?;
    // Replaces an existing file in one step.
    std::fs::rename(&tmp, &path)
}

/// Reads `<dir>/console.cfg` (empty when missing or larger than [`MAX_CFG_BYTES`]).
pub fn read_config(dir: &Path) -> String {
    let path = dir.join(CONSOLE_CFG_FILENAME);
    match std::fs::metadata(&path) {
        Ok(m) if m.is_file() && m.len() <= MAX_CFG_BYTES => {
            std::fs::read_to_string(&path).unwrap_or_default()
        }
        _ => String::new(),
    }
}

/// The console's own state beside the overlay: variables, binds, waiting sequences and the
/// latest runtime numbers.
#[derive(Debug)]
pub struct DevConsole {
    pub vars: VarStore,
    pub binds: BindTable,
    pub scheduler: Scheduler,
    pub stats: DevStats,
    /// Commands a sequence, a bind or a finished `wait` produced, for the runtime.
    pub outbox: Vec<crate::overlay_ui::OverlayCommand>,
    stats_revision: u64,
    local_dev_flag: bool,
    storage_dir: Option<PathBuf>,
}

impl Default for DevConsole {
    fn default() -> Self {
        Self::new(false)
    }
}

impl DevConsole {
    pub fn new(local_dev_flag: bool) -> Self {
        Self {
            vars: VarStore::new(),
            binds: BindTable::new(),
            scheduler: Scheduler::new(),
            stats: DevStats::default(),
            outbox: Vec::new(),
            stats_revision: 0,
            local_dev_flag,
            storage_dir: None,
        }
    }

    /// Developer mode: the server replicates `sv_devMode true`, or the launch flag is set.
    pub fn dev_mode(&self) -> bool {
        self.local_dev_flag || self.vars.get_bool(vars::VAR_DEV_MODE)
    }

    /// Why developer mode is on or off, for `devmode`.
    pub fn dev_mode_reason(&self) -> String {
        let server = self.vars.get_bool(vars::VAR_DEV_MODE);
        match (server, self.local_dev_flag) {
            (true, true) => "developer mode is ON (server sv_devMode and AMERICASM_DEV_MODE)".to_owned(),
            (true, false) => "developer mode is ON (the server sets sv_devMode true)".to_owned(),
            (false, true) => "developer mode is ON (AMERICASM_DEV_MODE launch flag)".to_owned(),
            (false, false) => "developer mode is OFF: the server can turn it on with `setr sv_devMode true`, or start the game with AMERICASM_DEV_MODE=1".to_owned(),
        }
    }

    pub fn set_local_dev_flag(&mut self, on: bool) {
        self.local_dev_flag = on;
    }

    /// `Err(message)` when `spec` needs developer mode and it is off.
    pub fn check_access(&self, spec: &CommandSpec) -> Result<(), String> {
        if spec.dev_only && !self.dev_mode() {
            Err(access_denied(spec.name))
        } else {
            Ok(())
        }
    }

    pub fn is_resource_running(&self, resource: &str) -> bool {
        self.stats
            .running_resources
            .iter()
            .any(|r| r.eq_ignore_ascii_case(resource))
    }

    /// Takes new runtime numbers. Returns `true` when the server's variables changed.
    pub fn apply_stats(&mut self, stats: DevStats) -> bool {
        let replicated_changed = stats.replicated != self.stats.replicated;
        if replicated_changed {
            self.vars.sync_replicated(&stats.replicated);
        }
        if stats != self.stats {
            self.stats = stats;
            self.stats_revision = self.stats_revision.wrapping_add(1);
        }
        replicated_changed
    }

    /// Publishes the flags and the CSV name the runtime reads.
    pub fn sync_shared(&self) {
        let dev = self.dev_mode();
        let mut f = 0;
        if dev && self.vars.get_bool(vars::VAR_NET_EVENT_LOG) {
            f |= FLAG_NET_EVENT_LOG;
        }
        if dev && self.vars.get_bool(vars::VAR_NET_OBJ_VIEWER) {
            f |= FLAG_NET_OBJECTS;
        }
        if dev && self.vars.get_bool(vars::VAR_STR_DBG) {
            f |= FLAG_STREAM_DEBUG;
        }
        if self.vars.get_bool(vars::VAR_DRAW_PERF) {
            f |= FLAG_PERF;
        }
        let file = self
            .vars
            .get(vars::VAR_NET_STATS_FILE)
            .filter(|n| !n.trim().is_empty());
        with_shared(|flags, shared_file| {
            flags.store(f, Ordering::Relaxed);
            if let Ok(mut g) = shared_file.lock()
                && *g != file
            {
                *g = file;
            }
        });
    }

    /// Which overlays are on (developer ones only in developer mode).
    pub fn overlay_flags(&self) -> OverlayFlags {
        let dev = self.dev_mode();
        OverlayFlags {
            fps: self.vars.get_bool(vars::VAR_DRAW_FPS),
            perf: self.vars.get_bool(vars::VAR_DRAW_PERF),
            net_objects: dev && self.vars.get_bool(vars::VAR_NET_OBJ_VIEWER),
            stream: dev && self.vars.get_bool(vars::VAR_STR_DBG),
        }
    }

    /// Changes when anything the console's own overlays draw changes; `0` with none on.
    pub fn render_key(&self) -> u64 {
        let f = self.overlay_flags();
        if !(f.fps || f.perf || f.net_objects || f.stream) {
            return 0;
        }
        let bits = u64::from(f.fps)
            | (u64::from(f.perf) << 1)
            | (u64::from(f.net_objects) << 2)
            | (u64::from(f.stream) << 3);
        (self.stats_revision << 4) | bits
    }

    pub fn storage_dir(&self) -> Option<&Path> {
        self.storage_dir.as_deref()
    }

    /// Loads `console.cfg` from `dir` and keeps `dir` for saving. Returns problems to show.
    pub fn load_config(&mut self, dir: &Path, text: &str) -> Vec<String> {
        self.storage_dir = Some(dir.to_path_buf());
        let cfg = parse_config(text);
        let mut problems = cfg.problems;
        for (name, value) in cfg.seta {
            if let Err(e) = self.vars.set(&name, &value, true) {
                problems.push(format!("console.cfg: {}", e.message(&name)));
            }
        }
        for b in cfg.binds {
            if let Err(e) = self
                .binds
                .bind(b.resource.as_deref(), &b.device, &b.key, &b.command)
            {
                problems.push(format!("console.cfg: {e}"));
            }
        }
        problems
    }

    /// The text to save, when a storage folder is known.
    pub fn pending_save(&self) -> Option<(PathBuf, String)> {
        self.storage_dir
            .clone()
            .map(|d| (d, config_text(&self.vars, &self.binds)))
    }

    /// Runs `steps` until the first `wait`, which parks the rest; `run` runs one command.
    pub fn run_steps(
        &mut self,
        steps: Vec<SeqStep>,
        now: Instant,
        mut run: impl FnMut(&mut Self, &str),
    ) -> Result<(), String> {
        let mut queue: VecDeque<SeqStep> = steps.into();
        while let Some(step) = queue.pop_front() {
            match step {
                SeqStep::Run(c) => run(self, &c),
                SeqStep::Wait(d) => {
                    if !self.scheduler.schedule(now + d, queue) {
                        return Err("too many command sequences are waiting".to_owned());
                    }
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

/// The console's own overlays that are on.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct OverlayFlags {
    pub fps: bool,
    pub perf: bool,
    pub net_objects: bool,
    pub stream: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_reads_source_and_level() {
        let s = classify_line("[shop] ERROR: attempt to index a nil value");
        assert_eq!((s.level, s.source), (LogLevel::Error, "shop"));
        assert_eq!(s.body, "ERROR: attempt to index a nil value");
        let s = classify_line("[shop] hello world");
        assert_eq!((s.level, s.source), (LogLevel::Info, "shop"));
        let s = classify_line("[script] 3 event(s) to the server were dropped: too much");
        assert_eq!(s.level, LogLevel::Warning);
        let s = classify_line("USAGE: SAY <MESSAGE>");
        assert_eq!((s.level, s.source), (LogLevel::Warning, ""));
        let s = classify_line("Access denied: strmem needs developer mode");
        assert_eq!(s.level, LogLevel::Warning);
        let s = classify_line("> netgraph true");
        assert!(s.is_input);
        assert_eq!(s.body, "netgraph true");
        // Ordinary output that mentions a failure is not an error.
        for line in [
            "[shop] payment failed, try again",
            "[net] IN  shop:error:show (3 B)",
            "[stream] resource=a registered=2 failed=0",
        ] {
            assert_eq!(classify_line(line).level, LogLevel::Info, "{line}");
        }
        let s = classify_line("[not a source with spaces] x");
        assert_eq!(s.source, "");
        let s = classify_line("CONNECT ERROR: bad port");
        assert_eq!(s.level, LogLevel::Error);
    }

    #[test]
    fn format_line_round_trips_through_classify() {
        for level in [LogLevel::Info, LogLevel::Warning, LogLevel::Error] {
            let line = format_line(level, "myres", "something happened");
            let s = classify_line(&line);
            assert_eq!((s.level, s.source), (level, "myres"), "{line}");
        }
        assert_eq!(format_line(LogLevel::Info, "", "plain"), "plain");
    }

    #[test]
    fn registry_finds_commands_and_marks_developer_ones() {
        assert!(find_command("CMDLIST").is_some());
        assert!(find_command("strmem").unwrap().dev_only);
        assert!(!find_command("connect").unwrap().dev_only);
        assert!(find_command("nope").is_none());
        let mut names: Vec<&str> = COMMANDS.iter().map(|c| c.name).collect();
        let n = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), n, "command names are unique");
        // No command shadows a built-in variable.
        for v in vars::BUILTIN_VARS {
            assert!(find_command(v.name).is_none(), "{}", v.name);
        }
    }

    #[test]
    fn developer_mode_gates_commands_from_server_or_flag() {
        let mut c = DevConsole::new(false);
        let spec = find_command("strmem").unwrap();
        assert_eq!(
            c.check_access(spec),
            Err("Access denied: strmem needs developer mode".to_owned())
        );
        assert!(c.check_access(find_command("status").unwrap()).is_ok());
        // The server turns it on.
        let stats = DevStats {
            replicated: vec![("sv_devMode".to_owned(), "true".to_owned())],
            ..DevStats::default()
        };
        assert!(c.apply_stats(stats));
        assert!(c.dev_mode());
        assert!(c.check_access(spec).is_ok());
        assert!(c.dev_mode_reason().contains("server"));
        // Disconnect: off again.
        assert!(c.apply_stats(DevStats::default()));
        assert!(!c.dev_mode());
        // The launch flag.
        c.set_local_dev_flag(true);
        assert!(c.check_access(spec).is_ok());
        assert!(c.dev_mode_reason().contains("AMERICASM_DEV_MODE"));
    }

    #[test]
    fn config_round_trips_seta_and_binds() {
        let mut c = DevConsole::new(false);
        c.vars.set("cl_drawfps", "true", true).unwrap();
        c.vars.set("session_only", "x", false).unwrap();
        c.vars
            .set("with_quote", r#"say "hi" \ there"#, true)
            .unwrap();
        c.binds
            .bind(
                None,
                "keyboard",
                "F5",
                r#"netgraph true; wait 500; say "ok""#,
            )
            .unwrap();
        c.binds
            .bind(Some("shop"), "keyboard", "G", "/shop")
            .unwrap();
        let text = config_text(&c.vars, &c.binds);
        assert!(!text.contains("session_only"));

        let mut d = DevConsole::new(false);
        let dir = std::env::temp_dir();
        let problems = d.load_config(&dir, &text);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(d.vars.get_bool("cl_drawfps"));
        assert!(d.vars.is_archived("cl_drawfps"));
        assert_eq!(
            d.vars.get("with_quote").as_deref(),
            Some(r#"say "hi" \ there"#)
        );
        assert_eq!(d.binds.list(), c.binds.list());
        assert_eq!(d.storage_dir(), Some(dir.as_path()));
    }

    #[test]
    fn config_reports_lines_it_cannot_use() {
        let mut c = DevConsole::new(false);
        let problems = c.load_config(
            Path::new("."),
            "// comment\nseta cl_drawfps maybe\nbind mouse MOUSE4 \"x\"\nexec other.cfg\n\n",
        );
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(!c.vars.get_bool("cl_drawfps"));
        assert!(c.binds.is_empty());
    }

    #[test]
    fn config_file_is_written_and_read_back() {
        let dir = std::env::temp_dir().join(format!(
            "americasm_console_cfg_{}_{}",
            std::process::id(),
            line!()
        ));
        let data_mp = dir.join("data-mp");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(read_config(&data_mp), "");
        write_config(&data_mp, "seta a \"1\"\n").unwrap();
        write_config(&data_mp, "seta a \"2\"\n").unwrap();
        assert_eq!(read_config(&data_mp), "seta a \"2\"\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_steps_parks_the_rest_of_a_sequence_at_a_wait() {
        let mut c = DevConsole::new(false);
        let mut ran = Vec::new();
        let t0 = Instant::now();
        let steps = binds::split_sequence("a; b; wait 100; c; wait 50; d");
        c.run_steps(steps, t0, |_, cmd| ran.push(cmd.to_owned()))
            .unwrap();
        assert_eq!(ran, vec!["a", "b"]);
        assert!(c.scheduler.take_due(t0).is_empty());
        let due = c
            .scheduler
            .take_due(t0 + std::time::Duration::from_millis(100));
        assert_eq!(due.len(), 1);
        c.run_steps(due[0].clone().into(), t0, |_, cmd| ran.push(cmd.to_owned()))
            .unwrap();
        assert_eq!(ran, vec!["a", "b", "c"]);
        assert_eq!(c.scheduler.len(), 1);
    }

    #[test]
    fn shared_flags_follow_variables_and_developer_mode() {
        let mut c = DevConsole::new(false);
        c.vars.set("netEventLog", "true", false).unwrap();
        c.vars.set("cl_drawperf", "true", false).unwrap();
        c.vars.set("net_statsFile", "net.csv", false).unwrap();
        c.sync_shared();
        assert_eq!(flags() & FLAG_NET_EVENT_LOG, 0, "needs developer mode");
        assert_ne!(flags() & FLAG_PERF, 0);
        assert_eq!(stats_file().as_deref(), Some("net.csv"));
        c.set_local_dev_flag(true);
        c.sync_shared();
        assert_ne!(flags() & FLAG_NET_EVENT_LOG, 0);
        c.vars.set("net_statsFile", "", false).unwrap();
        c.vars.set("netEventLog", "false", false).unwrap();
        c.vars.set("cl_drawperf", "false", false).unwrap();
        c.sync_shared();
        assert_eq!(flags(), 0);
        assert_eq!(stats_file(), None);
    }

    #[test]
    fn render_key_is_zero_without_overlays_and_moves_with_stats() {
        let mut c = DevConsole::new(false);
        assert_eq!(c.render_key(), 0);
        c.vars.set("cl_drawfps", "true", false).unwrap();
        let k1 = c.render_key();
        assert_ne!(k1, 0);
        c.apply_stats(DevStats {
            fps: 60,
            ..DevStats::default()
        });
        assert_ne!(c.render_key(), k1);
        // Developer overlays stay off without developer mode.
        c.vars.set("netobjviewer", "true", false).unwrap();
        assert!(!c.overlay_flags().net_objects);
    }
}
