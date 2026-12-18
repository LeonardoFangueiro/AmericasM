//! The `F8` console's own commands: `cmdlist`, `help`, variables (`set`, `seta`, `cl_drawfps
//! true`), binds (`bind`, `unbind`, `rbind`), sequences (`a; wait 500; b`), developer mode and
//! the connection, streaming and NUI commands. See [`crate::dev_console`].

use std::time::Instant;

use super::{OverlayCommand, StandaloneOverlayUi};
use crate::command_palette::tokenize_command_line;
use crate::dev_console::binds::{SeqStep, split_sequence};
use crate::dev_console::vars::{self, VarKind, builtin_var, parse_bool};
use crate::dev_console::{self as dc, COMMANDS, find_command};

/// Devices `bind` accepts as its first word (only `keyboard` binds; the rest say why not).
const BIND_DEVICES: [&str; 4] = ["keyboard", "mouse", "pad", "gamepad"];

impl StandaloneOverlayUi {
    /// Runs a console line: one command, or a `;` sequence whose `wait <ms>` parks the rest.
    /// Returns the first command for the runtime; further ones go to `dev.outbox`.
    pub(super) fn run_console_line(&mut self, line: &str) -> Option<OverlayCommand> {
        let steps = split_sequence(line);
        if let [SeqStep::Run(only)] = steps.as_slice() {
            let only = only.clone();
            return self.run_console_single(&only);
        }
        if !steps.iter().any(|s| matches!(s, SeqStep::Run(_))) {
            self.push_console_log("USAGE: wait <ms> works inside a sequence: a; wait 500; b");
            return None;
        }
        let mut produced = Vec::new();
        self.run_console_steps(steps, Instant::now(), &mut produced);
        let mut produced = produced.into_iter();
        let first = produced.next();
        self.dev.outbox.extend(produced);
        first
    }

    fn run_console_steps(
        &mut self,
        steps: Vec<SeqStep>,
        now: Instant,
        produced: &mut Vec<OverlayCommand>,
    ) {
        let mut queue: std::collections::VecDeque<SeqStep> = steps.into();
        while let Some(step) = queue.pop_front() {
            match step {
                SeqStep::Run(cmd) => {
                    if let Some(c) = self.run_console_single(&cmd) {
                        produced.push(c);
                    }
                }
                SeqStep::Wait(d) => {
                    if !self.dev.scheduler.schedule(now + d, queue) {
                        self.push_console_log(
                            "WARNING: too many command sequences are waiting; the rest was dropped",
                        );
                    }
                    return;
                }
            }
        }
    }

    /// Runs the sequences whose `wait` is over and hands over what commands produced.
    pub fn tick_dev_console(&mut self, now: Instant) -> Vec<OverlayCommand> {
        if !self.dev.scheduler.is_empty() {
            for seq in self.dev.scheduler.take_due(now) {
                let mut produced = Vec::new();
                self.run_console_steps(seq.into(), now, &mut produced);
                self.dev.outbox.extend(produced);
            }
        }
        std::mem::take(&mut self.dev.outbox)
    }

    /// Runs what `vk` is bound to (in the world, no text field open). `None` when nothing is
    /// bound; extra commands go to `dev.outbox`.
    pub fn fire_console_binds(&mut self, vk: u32) -> Option<Option<OverlayCommand>> {
        if self.dev.binds.is_empty() {
            return None;
        }
        let dev = &self.dev;
        let commands = dev
            .binds
            .commands_for_vk(vk, |r| dev.is_resource_running(r));
        if commands.is_empty() {
            return None;
        }
        let mut first = None;
        for c in commands {
            if let Some(out) = self.run_console_line(&c) {
                if first.is_none() {
                    first = Some(out);
                } else {
                    self.dev.outbox.push(out);
                }
            }
        }
        Some(first)
    }

    /// Takes the runtime's numbers; applies server variable changes (developer mode included).
    pub fn apply_dev_stats(&mut self, stats: dc::DevStats) {
        let was_dev = self.dev.dev_mode();
        if self.dev.apply_stats(stats) {
            let now_dev = self.dev.dev_mode();
            if now_dev != was_dev {
                self.push_console_log(self.dev.dev_mode_reason());
            }
            self.apply_console_var_effects();
        }
    }

    /// Loads `<data-mp>\console.cfg` (`seta` values and binds).
    pub fn configure_console_storage(&mut self, data_mp_dir: &std::path::Path) {
        let probe = data_mp_dir.join(dc::CONSOLE_CFG_FILENAME);
        if crate::sp_isolation::guard_mp_write_path(&probe).is_err() {
            return;
        }
        let text = dc::read_config(data_mp_dir);
        for problem in self.dev.load_config(data_mp_dir, &text) {
            self.push_console_log(format!("WARNING: {problem}"));
        }
        self.apply_console_var_effects();
    }

    /// Saves `console.cfg`. Written right here, like the palette's preferences: it is a small
    /// file, saved only on a typed command, and saves must not overtake each other.
    fn save_console_config(&mut self) {
        let Some((dir, text)) = self.dev.pending_save() else {
            return;
        };
        if let Err(e) = dc::write_config(&dir, &text) {
            self.push_console_log(format!("ERROR: console.cfg could not be saved: {e}"));
        }
    }

    /// Makes the overlays follow their variables and publishes the runtime flags.
    pub(super) fn apply_console_var_effects(&mut self) {
        let dev = self.dev.dev_mode();
        self.netgraph_open = self.dev.vars.get_bool(vars::VAR_NETGRAPH);
        let resmon = dev && self.dev.vars.get_bool(vars::VAR_RESMON);
        if resmon != self.resmon_hud_open {
            self.resmon_hud_open = resmon;
            self.resmon_state.visible = resmon;
            if !resmon {
                self.resmon_collector.clear();
                self.resmon_last_sample = None;
                self.resmon_last_entries_hash = 0;
            }
        }
        self.dev.sync_shared();
    }

    /// Sets a variable from the console, checking developer mode for developer overlays.
    fn set_console_var(&mut self, name: &str, value: &str, archive: bool) {
        let spec = builtin_var(name);
        let mut value = value.trim().to_owned();
        if let Some(spec) = spec {
            if spec.dev_only && parse_bool(&value) == Some(true) && !self.dev.dev_mode() {
                self.push_console_log(dc::access_denied(spec.name));
                return;
            }
            if spec.name == vars::VAR_NET_STATS_FILE {
                if matches!(
                    value.to_ascii_lowercase().as_str(),
                    "off" | "false" | "0" | "none"
                ) {
                    value.clear();
                }
                if !value.is_empty()
                    && let Err(e) = dc::netstats::validate_stats_file_name(&value)
                {
                    self.push_console_log(format!("WARNING: {e}"));
                    return;
                }
            }
        }
        match self.dev.vars.set(name, &value, archive) {
            Ok(stored) => {
                let shown = spec.map_or(name, |s| s.name);
                let saved = if archive { " (saved)" } else { "" };
                self.push_console_log(format!("{shown} = \"{stored}\"{saved}"));
                if spec.is_some_and(|s| s.name == vars::VAR_NET_STATS_FILE) {
                    if stored.is_empty() {
                        self.push_console_log("net_statsFile: stopped writing network stats");
                    } else {
                        self.push_console_log(format!(
                            "net_statsFile: writing network stats once a second to <data-mp>\\{stored}"
                        ));
                    }
                }
                self.apply_console_var_effects();
                if archive {
                    self.save_console_config();
                }
            }
            Err(e) => self.push_console_log(format!("WARNING: {}", e.message(name))),
        }
    }

    fn print_var(&mut self, name: &str) {
        let value = self.dev.vars.get(name).unwrap_or_default();
        let shown = builtin_var(name).map_or(name, |s| s.name).to_owned();
        let origin = if self.dev.vars.is_replicated(name) {
            " (set by the server, read-only)"
        } else if self.dev.vars.is_archived(name) {
            " (saved)"
        } else {
            ""
        };
        let help = builtin_var(name).map_or(String::new(), |s| format!(" - {}", s.help));
        self.push_console_log(format!("{shown} = \"{value}\"{origin}{help}"));
    }

    /// `<variable> [value]`: prints it, toggles a built-in on/off variable, or sets it.
    fn run_var_command(&mut self, name: &str, rest: &str) {
        if rest.is_empty() {
            if let Some(spec) = builtin_var(name)
                && spec.kind == VarKind::Bool
            {
                let next = !self.dev.vars.get_bool(name);
                self.set_console_var(name, &next.to_string(), false);
            } else {
                self.print_var(name);
            }
            return;
        }
        let tokens = tokenize_command_line(rest).tokens;
        let value = tokens.join(" ");
        self.set_console_var(name, &value, false);
    }

    fn print_cmdlist(&mut self, filter: &str) {
        let filter = filter.trim().to_ascii_lowercase();
        let matches = |name: &str| filter.is_empty() || name.to_ascii_lowercase().contains(&filter);
        let dev = self.dev.dev_mode();
        let mut out = Vec::new();
        // Developer commands and variables are left out without developer mode.
        let cmds: Vec<_> = COMMANDS
            .iter()
            .filter(|c| (dev || !c.dev_only) && matches(c.name))
            .collect();
        out.push(format!("COMMANDS ({}):", cmds.len()));
        for c in cmds {
            let tag = if c.dev_only { " [dev]" } else { "" };
            out.push(format!("  {:<44} {}{tag}", c.usage, c.help));
        }
        let res: Vec<_> = self
            .command_catalog
            .entries()
            .filter(|e| e.scope != crate::command_palette::CommandScope::Builtin)
            .filter(|e| matches(&e.name))
            .map(|e| {
                let side = match e.scope {
                    crate::command_palette::CommandScope::Server => "server",
                    _ => "client",
                };
                format!("  {:<44} {} ({side})", e.name, e.resource)
            })
            .collect();
        if !res.is_empty() {
            out.push(format!("RESOURCE COMMANDS ({}):", res.len()));
            out.extend(res);
        }
        let list: Vec<_> = self
            .dev
            .vars
            .list()
            .into_iter()
            .filter(|v| {
                (dev || !builtin_var(&v.name).is_some_and(|s| s.dev_only)) && matches(&v.name)
            })
            .collect();
        out.push(format!("VARIABLES ({}):", list.len()));
        for v in list {
            let dev_tag = builtin_var(&v.name).is_some_and(|s| s.dev_only);
            let tag = if dev_tag { " [dev]" } else { "" };
            let help = if v.help.is_empty() {
                String::new()
            } else {
                format!(" - {}", v.help)
            };
            out.push(format!(
                "  {:<22} = \"{}\" ({}){tag}{help}",
                v.name,
                v.value,
                v.origin.label()
            ));
        }
        out.push(format!(
            "Developer mode: {}",
            if dev { "ON" } else { "OFF" }
        ));
        for line in out {
            self.push_console_log(line);
        }
    }

    fn print_help(&mut self, topic: &str) {
        let topic = topic.trim();
        if topic.is_empty() {
            let dev = self.dev.dev_mode();
            let usages: Vec<String> = COMMANDS
                .iter()
                .filter(|c| dev || !c.dev_only)
                .map(|c| c.usage.to_ascii_uppercase())
                .collect();
            self.push_console_log(format!("COMMANDS: {}", usages.join(" | ")));
            self.push_console_log(
                "Type cmdlist for every command, resource command and variable; help <command> for one.",
            );
            self.push_console_log(
                "Join commands with ; and pause with wait <ms>. Any other line goes to resources and the server as /<LINE>.",
            );
            return;
        }
        if let Some(c) = find_command(topic) {
            let dev = if c.dev_only { " (developer mode)" } else { "" };
            self.push_console_log(format!("{} - {}{dev}", c.usage, c.help));
        } else if self.dev.vars.get(topic).is_some() {
            self.print_var(topic);
        } else {
            self.push_console_log(format!("UNKNOWN: no command or variable named '{topic}'"));
        }
    }

    fn print_console_binds(&mut self) {
        let lines: Vec<String> = self
            .dev
            .binds
            .list()
            .iter()
            .map(|b| match &b.resource {
                Some(r) => format!(
                    "  {:<8} \"{}\" (while {r} runs{})",
                    b.key,
                    b.command,
                    if self.dev.is_resource_running(r) {
                        ""
                    } else {
                        ", not running now"
                    }
                ),
                None => format!("  {:<8} \"{}\"", b.key, b.command),
            })
            .collect();
        if lines.is_empty() {
            self.push_console_log("CONSOLE BINDS: none (bind keyboard <key> \"<command>\")");
        } else {
            self.push_console_log(format!("CONSOLE BINDS ({}):", lines.len()));
            for l in lines {
                self.push_console_log(l);
            }
        }
    }

    fn run_bind(&mut self, rest: &str) -> Option<OverlayCommand> {
        let tokens = tokenize_command_line(rest).tokens;
        if tokens.is_empty() {
            self.print_console_binds();
            return None;
        }
        if !BIND_DEVICES
            .iter()
            .any(|d| d.eq_ignore_ascii_case(&tokens[0]))
        {
            // `bind <action> <key>`: remaps a key mapping (`binds` lists them).
            if tokens.len() == 2 {
                return Some(OverlayCommand::BindKey {
                    action: tokens[0].clone(),
                    key: tokens[1].clone(),
                });
            }
            self.push_console_log(
                "USAGE: bind keyboard <key> \"<command>\" | bind <action> <key> | bind",
            );
            return None;
        }
        if tokens.len() < 3 {
            self.push_console_log("USAGE: bind keyboard <key> \"<command>\"");
            return None;
        }
        let command = tokens[2..].join(" ");
        match self.dev.binds.bind(None, &tokens[0], &tokens[1], &command) {
            Ok(b) => {
                self.push_console_log(format!("bound {} to \"{}\"", b.key, b.command));
                self.save_console_config();
            }
            Err(e) => self.push_console_log(format!("WARNING: bind: {e}")),
        }
        None
    }

    fn run_unbind(&mut self, rest: &str) {
        let tokens = tokenize_command_line(rest).tokens;
        if tokens.len() != 2 {
            self.push_console_log("USAGE: unbind keyboard <key>");
            return;
        }
        match self.dev.binds.unbind(&tokens[0], &tokens[1]) {
            Ok(0) => {
                self.push_console_log(format!("{} was not bound", tokens[1].to_ascii_uppercase()))
            }
            Ok(n) => {
                self.push_console_log(format!(
                    "removed {n} bind(s) from {}",
                    tokens[1].to_ascii_uppercase()
                ));
                self.save_console_config();
            }
            Err(e) => self.push_console_log(format!("WARNING: unbind: {e}")),
        }
    }

    fn run_rbind(&mut self, rest: &str) {
        let tokens = tokenize_command_line(rest).tokens;
        if tokens.len() < 4 {
            self.push_console_log("USAGE: rbind <resource> keyboard <key> \"<command>\"");
            return;
        }
        let command = tokens[3..].join(" ");
        match self
            .dev
            .binds
            .bind(Some(&tokens[0]), &tokens[1], &tokens[2], &command)
        {
            Ok(b) => {
                self.push_console_log(format!(
                    "bound {} to \"{}\" while {} runs",
                    b.key,
                    b.command,
                    b.resource.as_deref().unwrap_or_default()
                ));
                self.save_console_config();
            }
            Err(e) => self.push_console_log(format!("WARNING: rbind: {e}")),
        }
    }

    fn run_set(&mut self, rest: &str, archive: bool) {
        let tokens = tokenize_command_line(rest).tokens;
        let verb = if archive { "seta" } else { "set" };
        match tokens.as_slice() {
            [] => self.push_console_log(format!("USAGE: {verb} <name> <value>")),
            [name] => {
                if self.dev.vars.get(name).is_some() {
                    self.print_var(name);
                } else {
                    self.push_console_log(format!("UNKNOWN: no variable named '{name}'"));
                }
            }
            [name, value @ ..] => {
                let value = value.join(" ");
                self.set_console_var(name, &value, archive);
            }
        }
    }

    fn run_resmon(&mut self, rest: &str) {
        let arg = rest.trim();
        if arg.is_empty() || parse_bool(arg).is_some() {
            self.run_var_command(vars::VAR_RESMON, arg);
            if self.resmon_hud_open {
                self.push_console_log(
                    "Resource monitor: click a column title to sort, drag the title bar to move it",
                );
            }
            return;
        }
        self.resmon_state.visible = self.resmon_hud_open;
        if let Some(outcome) = self.resmon_state.apply_command(&format!("resmon {arg}")) {
            if outcome.reset_collector {
                self.resmon_collector.clear();
                self.resmon_last_sample = None;
                self.resmon_last_entries_hash = 0;
            }
            self.resmon_state.visible = self.resmon_hud_open;
            self.push_console_log(outcome.message);
        }
    }

    /// The console's own commands and variables. `None` when `line` is none of them.
    pub(super) fn run_dev_console_command(&mut self, line: &str) -> Option<Option<OverlayCommand>> {
        let (verb, rest) = match line.split_once(char::is_whitespace) {
            Some((v, r)) => (v, r.trim()),
            None => (line, ""),
        };
        let lower = verb.to_ascii_lowercase();
        if let Some(spec) = find_command(&lower)
            && let Err(denied) = self.dev.check_access(spec)
        {
            self.push_console_log(denied);
            return Some(None);
        }
        if lower == vars::VAR_RESMON && !self.dev.dev_mode() {
            // Turning it off is always allowed.
            if parse_bool(rest) != Some(false) {
                self.push_console_log(dc::access_denied(vars::VAR_RESMON));
                return Some(None);
            }
        }
        let out = match lower.as_str() {
            "help" => {
                self.print_help(rest);
                None
            }
            "cmdlist" => {
                self.print_cmdlist(rest);
                None
            }
            "set" => {
                self.run_set(rest, false);
                None
            }
            "seta" => {
                self.run_set(rest, true);
                None
            }
            "bind" => self.run_bind(rest),
            "unbind" => {
                self.run_unbind(rest);
                None
            }
            "rbind" => {
                self.run_rbind(rest);
                None
            }
            "binds" => {
                self.print_console_binds();
                Some(OverlayCommand::ListKeybinds)
            }
            "wait" => {
                self.push_console_log("USAGE: wait <ms> works inside a sequence: a; wait 500; b");
                None
            }
            "devmode" => {
                self.push_console_log(self.dev.dev_mode_reason());
                None
            }
            "quit" | "exit" => {
                self.push_console_log("SHUTTING DOWN CLIENT...");
                let reason: String = rest.chars().filter(|c| !c.is_control()).take(120).collect();
                Some(if reason.is_empty() {
                    OverlayCommand::Quit
                } else {
                    OverlayCommand::QuitWithReason(reason)
                })
            }
            "storymode" => {
                self.push_console_log(
                    "LEAVING MULTIPLAYER: the game closes and starts again in story mode...",
                );
                Some(OverlayCommand::StoryMode)
            }
            "openlog" => Some(OverlayCommand::OpenLog),
            "strmem" => Some(OverlayCommand::StreamingReport {
                by_size: true,
                filter: rest.to_owned(),
            }),
            "strlist" => Some(OverlayCommand::StreamingReport {
                by_size: false,
                filter: rest.to_owned(),
            }),
            "nui_devtools" => {
                let arg = rest.trim();
                let open = if arg.is_empty() { Some(true) } else { parse_bool(arg) };
                match open {
                    Some(true) => {
                        self.push_console_log("opening the page browser's dev tools...");
                        Some(OverlayCommand::NuiDevTools(true))
                    }
                    Some(false) => {
                        self.push_console_log("closing the page browser's dev tools...");
                        Some(OverlayCommand::NuiDevTools(false))
                    }
                    None => {
                        self.push_console_log("USAGE: nui_devtools [1|0|true|false]");
                        None
                    }
                }
            }
            "nui_list" => Some(OverlayCommand::NuiList),
            "nui_stats" => Some(OverlayCommand::NuiStats),
            "nui_reload" => {
                let res = rest.trim();
                if res.is_empty() || res.contains(char::is_whitespace) {
                    self.push_console_log("USAGE: nui_reload <resource>");
                    None
                } else {
                    Some(OverlayCommand::NuiReload(res.to_owned()))
                }
            }
            "resmon" => {
                self.run_resmon(rest);
                None
            }
            "profiler" => {
                let args: Vec<&str> = rest.split_whitespace().collect();
                let out = americasm_scripting::profiler::console_command(
                    &args,
                    "client scripts",
                    &save_client_profile,
                );
                for line in out.lines() {
                    self.push_console_log(line.to_owned());
                }
                None
            }
            _ if builtin_var(&lower).is_some() => {
                self.run_var_command(verb, rest);
                None
            }
            _ => return None,
        };
        Some(out)
    }

    /// Draws the console's own overlays that are on.
    pub(super) fn render_dev_console_overlays(&self, canvas: &mut super::OverlayCanvas, fps: u32) {
        use crate::dev_console::overlays;
        let flags = self.dev.overlay_flags();
        let mut below = 16;
        if flags.fps
            && let Some(r) = overlays::draw_fps(canvas, fps)
        {
            below = r.y + r.h + 6;
        }
        if flags.perf {
            let mut stats = self.dev.stats.clone();
            stats.fps = fps;
            let _ = overlays::draw_perf(canvas, &stats, below);
        }
        if flags.net_objects {
            let _ = overlays::draw_net_objects(canvas, &self.dev.stats);
        }
        if flags.stream {
            let _ = overlays::draw_stream_debug(canvas, &self.dev.stats);
        }
    }

    /// A variable a server replicated, typed as a command (`ui_brand`): prints it.
    pub(super) fn run_known_var(&mut self, verb: &str, rest: &str) -> bool {
        if self.dev.vars.get(verb).is_none() || builtin_var(verb).is_some() {
            return false;
        }
        if rest.is_empty() {
            self.print_var(verb);
        } else {
            self.set_console_var(verb, rest, false);
        }
        true
    }
}

/// Writes a `profiler save` trace to `%LOCALAPPDATA%\AmericasM\profiles` (or the
/// `AMERICASM_APPDATA_DIR` override) and returns its path.
fn save_client_profile(json: &str) -> Result<String, String> {
    let root = std::env::var_os("AMERICASM_APPDATA_DIR")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA").map(|d| std::path::PathBuf::from(d).join("AmericasM"))
        })
        .ok_or_else(|| "no local app data folder".to_owned())?;
    let dir = root.join("profiles");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let path = dir.join(format!("client-profile-{stamp}.json"));
    std::fs::write(&path, json).map_err(|e| e.to_string())?;
    Ok(path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dev_console::{DevStats, FLAG_NET_EVENT_LOG, flags};
    use std::time::Duration;

    fn ui() -> StandaloneOverlayUi {
        let mut ui = StandaloneOverlayUi::new("https://example.invalid");
        ui.dev.set_local_dev_flag(false);
        ui
    }

    fn last_lines(ui: &StandaloneOverlayUi, n: usize) -> Vec<String> {
        let len = ui.console_logs.len();
        ui.console_logs[len.saturating_sub(n)..].to_vec()
    }

    fn has_line(ui: &StandaloneOverlayUi, needle: &str) -> bool {
        ui.console_logs.iter().any(|l| l.contains(needle))
    }

    #[test]
    fn cmdlist_lists_commands_resource_commands_and_variables() {
        let mut ui = ui();
        let generation = ui.command_catalog.begin_resource_start("shop");
        ui.command_catalog
            .register_command(
                crate::command_palette::CommandEntry::new("shop", "buy", generation)
                    .with_scope(crate::command_palette::CommandScope::Client),
            )
            .unwrap();
        ui.execute_console_command("seta my_saved 1");
        ui.execute_console_command("cmdlist");
        assert!(has_line(&ui, "COMMANDS ("));
        assert!(has_line(&ui, "connect <host>"));
        // Without developer mode its commands and variables are left out.
        assert!(!has_line(&ui, "strmem") && !has_line(&ui, "[dev"));
        assert!(!has_line(&ui, "resmon") && !has_line(&ui, "netEventLog"));
        assert!(has_line(&ui, "RESOURCE COMMANDS (1):"));
        assert!(
            ui.console_logs
                .iter()
                .any(|l| l.contains("buy") && l.contains("shop"))
        );
        assert!(has_line(&ui, "VARIABLES ("));
        assert!(
            ui.console_logs
                .iter()
                .any(|l| l.contains("cl_drawfps") && l.contains("(default)"))
        );
        assert!(
            ui.console_logs
                .iter()
                .any(|l| l.contains("my_saved") && l.contains("(seta)"))
        );
        assert!(has_line(&ui, "Developer mode: OFF"));
        // Filtered.
        ui.console_logs.clear();
        ui.execute_console_command("cmdlist bind");
        assert!(has_line(&ui, "rbind"));
        assert!(!has_line(&ui, "connect <host>"));
    }

    #[test]
    fn cmdlist_and_help_show_developer_entries_only_in_developer_mode() {
        let mut ui = ui();
        ui.execute_console_command("help");
        assert!(!has_line(&ui, "STRMEM") && !has_line(&ui, "NUI_DEVTOOLS"));
        assert!(has_line(&ui, "DEVMODE"));
        ui.apply_dev_stats(DevStats {
            replicated: vec![("sv_devMode".to_owned(), "true".to_owned())],
            ..DevStats::default()
        });
        ui.console_logs.clear();
        ui.execute_console_command("help");
        assert!(has_line(&ui, "STRMEM") && has_line(&ui, "NUI_DEVTOOLS"));
        ui.execute_console_command("cmdlist");
        assert!(
            ui.console_logs
                .iter()
                .any(|l| l.contains("strmem") && l.contains("[dev]"))
        );
        assert!(
            ui.console_logs
                .iter()
                .any(|l| l.contains("resmon") && l.contains("[dev]"))
        );
        assert!(has_line(&ui, "Developer mode: ON"));
    }

    #[test]
    fn developer_commands_say_access_denied_until_developer_mode() {
        let mut ui = ui();
        for (cmd, name) in [
            ("strmem", "strmem"),
            ("strlist", "strlist"),
            ("nui_devtools", "nui_devtools"),
            ("nui_devtools 0", "nui_devtools"),
            ("nui_reload bank-ui", "nui_reload"),
            ("netobjviewer true", "netobjviewer"),
            ("netEventLog true", "netEventLog"),
            ("strdbg true", "strdbg"),
            ("resmon true", "resmon"),
            ("seta resmon true", "resmon"),
        ] {
            assert_eq!(ui.execute_console_command(cmd), None, "{cmd}");
            assert_eq!(
                ui.console_logs.last().map(String::as_str),
                Some(format!("Access denied: {name} needs developer mode").as_str()),
                "{cmd}"
            );
        }
        assert!(!ui.resmon_hud_open);
        assert_eq!(flags() & FLAG_NET_EVENT_LOG, 0);

        // The server turns developer mode on.
        ui.apply_dev_stats(DevStats {
            replicated: vec![("sv_devMode".to_owned(), "true".to_owned())],
            ..DevStats::default()
        });
        assert!(has_line(&ui, "developer mode is ON"));
        assert_eq!(
            ui.execute_console_command("strmem"),
            Some(OverlayCommand::StreamingReport {
                by_size: true,
                filter: String::new()
            })
        );
        assert_eq!(
            ui.execute_console_command("nui_devtools"),
            Some(OverlayCommand::NuiDevTools(true))
        );
        for (arg, open) in [("1", true), ("true", true), ("0", false), ("false", false)] {
            assert_eq!(
                ui.execute_console_command(&format!("nui_devtools {arg}")),
                Some(OverlayCommand::NuiDevTools(open)),
                "nui_devtools {arg}"
            );
        }
        assert_eq!(ui.execute_console_command("nui_devtools maybe"), None);
        assert_eq!(
            ui.execute_console_command("nui_reload bank-ui"),
            Some(OverlayCommand::NuiReload("bank-ui".to_owned()))
        );
        assert_eq!(ui.execute_console_command("nui_reload"), None);
        ui.execute_console_command("netEventLog true");
        assert_ne!(flags() & FLAG_NET_EVENT_LOG, 0);
        ui.execute_console_command("resmon true");
        assert!(ui.resmon_hud_open);

        // The server turns it off again: developer overlays close.
        ui.apply_dev_stats(DevStats::default());
        assert!(!ui.resmon_hud_open);
        assert_eq!(flags() & FLAG_NET_EVENT_LOG, 0);
        assert!(has_line(&ui, "developer mode is OFF"));
    }

    #[test]
    fn variables_set_seta_toggle_and_respect_server_values() {
        let mut ui = ui();
        ui.execute_console_command("cl_drawfps true");
        assert!(ui.dev.vars.get_bool("cl_drawfps"));
        ui.execute_console_command("cl_drawfps");
        assert!(!ui.dev.vars.get_bool("cl_drawfps"), "no value toggles");
        ui.execute_console_command("netgraph 1");
        assert!(ui.netgraph_open);
        ui.execute_console_command("set netgraph false");
        assert!(!ui.netgraph_open);
        ui.execute_console_command("cl_drawperf maybe");
        assert!(has_line(&ui, "expects true or false"));
        ui.execute_console_command("set my_var \"two words\"");
        assert_eq!(ui.dev.vars.get("my_var").as_deref(), Some("two words"));
        ui.execute_console_command("set sv_devMode true");
        assert!(has_line(&ui, "sv_ variables can only be set by the server"));
        ui.apply_dev_stats(DevStats {
            replicated: vec![("ui_brand".to_owned(), "#C0392B".to_owned())],
            ..DevStats::default()
        });
        ui.execute_console_command("set ui_brand #000000");
        assert!(has_line(&ui, "read-only"));
        ui.console_logs.clear();
        ui.execute_console_command("ui_brand");
        assert_eq!(
            last_lines(&ui, 1),
            vec!["ui_brand = \"#C0392B\" (set by the server, read-only)".to_owned()]
        );
    }

    #[test]
    fn net_stats_file_takes_only_plain_csv_names() {
        let mut ui = ui();
        ui.execute_console_command("net_statsFile ../x.csv");
        assert!(has_line(&ui, "not a valid file name"));
        assert_eq!(crate::dev_console::stats_file(), None);
        ui.execute_console_command("net_statsFile run1.csv");
        assert_eq!(
            crate::dev_console::stats_file().as_deref(),
            Some("run1.csv")
        );
        ui.execute_console_command("net_statsFile off");
        assert_eq!(crate::dev_console::stats_file(), None);
        assert!(has_line(&ui, "stopped writing"));
    }

    #[test]
    fn binds_are_listed_saved_and_fired_with_sequences_and_waits() {
        let dir = std::env::temp_dir().join(format!(
            "americasm_console_binds_{}_{}",
            std::process::id(),
            line!()
        ));
        let data_mp = dir.join("data-mp");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&data_mp).unwrap();
        let mut ui = ui();
        ui.configure_console_storage(&data_mp);
        assert_eq!(
            ui.execute_console_command(r#"bind keyboard F5 "netgraph true; wait 100; say hi""#),
            None
        );
        assert!(has_line(
            &ui,
            "bound F5 to \"netgraph true; wait 100; say hi\""
        ));
        ui.execute_console_command(r#"rbind shop keyboard G "/shop""#);
        ui.console_logs.clear();
        ui.execute_console_command("bind");
        assert!(has_line(&ui, "CONSOLE BINDS (2):"));
        assert!(has_line(&ui, "not running now"));

        // F5: first part now, the chat line after the wait.
        assert_eq!(ui.fire_console_binds(0x74), Some(None));
        assert!(ui.netgraph_open);
        assert!(ui.tick_dev_console(Instant::now()).is_empty());
        let later = ui.tick_dev_console(Instant::now() + Duration::from_millis(150));
        assert_eq!(later, vec![OverlayCommand::SendChat("hi".to_owned())]);

        // G runs only while `shop` runs.
        assert_eq!(ui.fire_console_binds(u32::from(b'G')), None);
        ui.apply_dev_stats(DevStats {
            running_resources: vec!["shop".to_owned()],
            ..DevStats::default()
        });
        assert_eq!(
            ui.fire_console_binds(u32::from(b'G')),
            Some(Some(OverlayCommand::SendChat("/shop".to_owned())))
        );
        assert_eq!(ui.fire_console_binds(u32::from(b'H')), None);

        // Saved to console.cfg at once and loaded by the next console.
        let path = data_mp.join(crate::dev_console::CONSOLE_CFG_FILENAME);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("bind keyboard F5"), "{text}");
        let mut next = self::ui();
        next.configure_console_storage(&data_mp);
        assert_eq!(next.dev.binds.list().len(), 2);

        ui.execute_console_command("unbind keyboard F5");
        assert!(has_line(&ui, "removed 1 bind(s) from F5"));
        ui.execute_console_command("bind mouse MOUSE4 \"x\"");
        assert!(has_line(&ui, "only keyboard keys can"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_bind_action_key_still_remaps_key_mappings() {
        let mut ui = ui();
        assert_eq!(
            ui.execute_console_command("bind chat Y"),
            Some(OverlayCommand::BindKey {
                action: "chat".to_owned(),
                key: "Y".to_owned()
            })
        );
        assert_eq!(
            ui.execute_console_command("binds"),
            Some(OverlayCommand::ListKeybinds)
        );
    }

    #[test]
    fn typed_sequences_run_in_order_and_queue_extra_commands() {
        let mut ui = ui();
        let first = ui.execute_console_command("say one; say two; wait 50; say three");
        assert_eq!(first, Some(OverlayCommand::SendChat("one".to_owned())));
        assert_eq!(
            ui.tick_dev_console(Instant::now()),
            vec![OverlayCommand::SendChat("two".to_owned())]
        );
        assert_eq!(
            ui.tick_dev_console(Instant::now() + Duration::from_millis(60)),
            vec![OverlayCommand::SendChat("three".to_owned())]
        );
        assert_eq!(
            ui.console_history.last().map(String::as_str),
            Some("say one; say two; wait 50; say three")
        );
        ui.execute_console_command("wait 10");
        assert!(has_line(&ui, "works inside a sequence"));
    }

    #[test]
    fn connection_commands_reuse_the_existing_paths() {
        let mut ui = ui();
        assert_eq!(
            ui.execute_console_command("quit"),
            Some(OverlayCommand::Quit)
        );
        assert_eq!(
            ui.execute_console_command("quit going to bed"),
            Some(OverlayCommand::QuitWithReason("going to bed".to_owned()))
        );
        assert_eq!(
            ui.execute_console_command("storymode"),
            Some(OverlayCommand::StoryMode)
        );
        assert_eq!(
            ui.execute_console_command("disconnect"),
            Some(OverlayCommand::Disconnect)
        );
        assert!(matches!(
            ui.execute_console_command("connect 127.0.0.1:30120"),
            Some(OverlayCommand::Connect { .. })
        ));
    }

    #[test]
    fn help_explains_one_command_or_variable() {
        let mut ui = ui();
        ui.execute_console_command("help rbind");
        assert!(has_line(&ui, "rbind <resource> keyboard <key>"));
        ui.execute_console_command("help strmem");
        assert!(has_line(&ui, "(developer mode)"));
        ui.execute_console_command("help cl_drawperf");
        assert!(has_line(&ui, "cl_drawperf = \"false\""));
        ui.execute_console_command("help nothing_here");
        assert!(has_line(
            &ui,
            "UNKNOWN: no command or variable named 'nothing_here'"
        ));
        ui.execute_console_command("devmode");
        assert!(has_line(&ui, "developer mode is OFF"));
    }

    #[test]
    fn unknown_lines_still_go_to_resources() {
        let mut ui = ui();
        assert_eq!(
            ui.execute_console_command("myrescmd 1 2"),
            Some(OverlayCommand::SendChat("/myrescmd 1 2".to_owned()))
        );
    }

    #[test]
    fn overlay_variables_draw_repaint_on_new_numbers_and_clear_when_off() {
        let mut ui = ui();
        ui.enter_world();
        ui.dev.set_local_dev_flag(true);
        let hud = super::super::InWorldHudSnapshot {
            fps: 60,
            ..Default::default()
        };
        let drawn = |ui: &mut StandaloneOverlayUi| {
            let mut c = super::super::OverlayCanvas::new(1280, 720);
            ui.render(&mut c, &hud);
            c.pixels.chunks_exact(4).filter(|p| p[3] != 0).count()
        };
        let bare = drawn(&mut ui);
        for var in [
            "cl_drawfps",
            "cl_drawperf",
            "netgraph",
            "netobjviewer",
            "strdbg",
        ] {
            let off = ui.compute_ui_fingerprint(1280, 720, &hud);
            ui.execute_console_command(&format!("{var} true"));
            assert!(drawn(&mut ui) > bare, "{var} draws");
            let on = ui.compute_ui_fingerprint(1280, 720, &hud);
            assert_ne!(on, off, "{var} repaints when switched on");
            let mut stats = ui.dev.stats.clone();
            stats.net.in_packets += 10.0;
            ui.apply_dev_stats(stats);
            assert_ne!(
                ui.compute_ui_fingerprint(1280, 720, &hud),
                on,
                "{var} repaints on new numbers"
            );
            ui.execute_console_command(&format!("{var} false"));
            assert_eq!(drawn(&mut ui), bare, "{var} leaves nothing behind");
        }
    }
}

