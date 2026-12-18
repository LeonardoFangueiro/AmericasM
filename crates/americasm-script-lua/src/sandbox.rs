//! Sandboxed Lua 5.4 VM creation, `LUA_MASKCOUNT` CPU watchdog, memory limit, and
//! generational/incremental GC configuration.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use mlua::{
    Function, HookTriggers, Lua, LuaOptions, MultiValue, StdLib, Table, Thread, Value, VmState,
};

/// Default per-resource Lua VM memory limit (16 MiB).
pub const DEFAULT_MEMORY_LIMIT_BYTES: usize = 16 * 1024 * 1024;

/// Default tick CPU warning threshold in microseconds (0.5 ms per `performance design guidelines` §3.3).
pub const DEFAULT_WARN_BUDGET_US: u64 = 500;

/// Default hard tick CPU watchdog abort threshold in microseconds (2.0 ms).
pub const DEFAULT_HARD_BUDGET_US: u64 = 2_000;

/// Default number of hard watchdog trips within [`DEFAULT_WATCHDOG_STRIKE_WINDOW_SECS`]
/// required before quarantining a resource on a single-call entry point.
pub const DEFAULT_WATCHDOG_STRIKE_LIMIT: usize = 3;

/// Default rolling window (in seconds) over which single-call watchdog strikes accumulate
/// before quarantining a resource.
pub const DEFAULT_WATCHDOG_STRIKE_WINDOW_SECS: u64 = 60;

/// Instruction count interval for `LUA_MASKCOUNT` watchdog checks.
pub const WATCHDOG_INSTRUCTION_INTERVAL: u32 = 10_000;

/// Maximum input byte length permitted in non-plain `string.find`/`match`/`gmatch`/`gsub`.
pub const MAX_STRING_PATTERN_INPUT_LEN: usize = 4_096;

/// Maximum input byte length permitted in plain (`plain = true`) `string.find`.
pub const MAX_STRING_PLAIN_INPUT_LEN: usize = 65_536;

/// Maximum Lua pattern byte length permitted when `plain != true`.
pub const MAX_STRING_PATTERN_LEN: usize = 128;

/// Maximum unescaped unbounded repetition quantifiers (`*`, `+`, `-`) allowed per Lua pattern
/// to prevent exponential C-level catastrophic backtracking bypassing `LUA_MASKCOUNT`.
pub const MAX_STRING_PATTERN_QUANTIFIERS: usize = 3;

/// Maximum total quantifiers (including optional `?`, which can still cause `2^N` backtracking
/// in patterns like `a?a?a?...`) allowed per Lua pattern.
pub const MAX_STRING_PATTERN_TOTAL_QUANTIFIERS: usize = 4;

/// Maximum wildcard repetition quantifiers (`.*`, `.+`, `.-`) allowed per Lua pattern.
pub const MAX_STRING_WILDCARD_QUANTIFIERS: usize = 1;

/// Upper bound on Lua matcher steps for one non-plain pattern call: `starts * (n+1)^k * 2^q`,
/// where `k` counts unbounded quantifiers, `%b` and back-references (each can scan/backtrack over
/// the whole input) and `q` counts `?`. The budget is one unbounded item over the largest
/// allowed input (`(4096+1)^2`), so `%s+$` on 4 KiB stays legal but `a*.a*b` is only allowed on
/// inputs below ~256 bytes. The C matcher never hits `LUA_MASKCOUNT`, so this is its only bound.
pub const MAX_STRING_PATTERN_STEPS: u64 =
    (MAX_STRING_PATTERN_INPUT_LEN as u64 + 1) * (MAX_STRING_PATTERN_INPUT_LEN as u64 + 1);

/// Maximum capture groups `(...)` allowed per Lua pattern.
pub const MAX_STRING_PATTERN_CAPTURES: usize = 4;

/// Maximum `os.date` format length.
pub const MAX_OS_DATE_FORMAT_LEN: usize = 256;

/// Maximum output byte length permitted by `string.rep` and `string.gsub`.
pub const MAX_STRING_REP_BYTES: usize = 1_048_576;

/// Maximum replacement string byte length permitted by `string.gsub`.
pub const MAX_STRING_GSUB_REPL_BYTES: usize = 4_096;

/// Per-resource Lua sandbox configuration.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LuaSandboxConfig {
    pub memory_limit_bytes: usize,
    pub warn_budget_us: u64,
    pub hard_budget_us: u64,
    pub gc_step_kb: i32,
}

impl Default for LuaSandboxConfig {
    fn default() -> Self {
        Self {
            memory_limit_bytes: DEFAULT_MEMORY_LIMIT_BYTES,
            warn_budget_us: DEFAULT_WARN_BUDGET_US,
            hard_budget_us: DEFAULT_HARD_BUDGET_US,
            gc_step_kb: 16,
        }
    }
}

thread_local! {
    /// Blocking host I/O time on this thread (monotonic), excluded from every armed watchdog.
    static NATIVE_IO_US: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn native_io_total_us() -> u64 {
    NATIVE_IO_US.with(std::cell::Cell::get)
}

/// Excludes a blocking host I/O call that began at `started` (e.g. a synchronous SQLite query,
/// write, transaction, or KVP operation) from every CPU watchdog armed on this thread, including
/// cross-resource export callers.
///
/// Zero Lua bytecode runs during the host call, and DB/KVP bridges enforce their own timeouts
/// while DB calls are capped per turn (`MAX_DB_CALLS_PER_TURN`), so the full blocked duration is
/// credited without capping below slow-disk commit latency.
pub(crate) fn credit_native_io(started: Instant) {
    credit_native_io_us(started.elapsed().as_micros() as u64);
}

/// Adds `us` microseconds of blocking host I/O to this thread's credit.
pub(crate) fn credit_native_io_us(us: u64) {
    NATIVE_IO_US.with(|c| c.set(c.get().saturating_add(us)));
}

/// RAII guard crediting blocking host I/O time on drop (including error or panic exits).
pub(crate) struct NativeIoGuard(Instant);

impl Drop for NativeIoGuard {
    fn drop(&mut self) {
        credit_native_io(self.0);
    }
}

/// Pauses CPU watchdog accounting on this thread until the returned guard drops.
pub(crate) fn pause_watchdog_for_io() -> NativeIoGuard {
    NativeIoGuard(Instant::now())
}

/// Credits the time since `started`, spent in trusted native code a resource called (its C#
/// assemblies), so the CPU watchdogs armed on this thread count Lua alone. Unlike native I/O it
/// is not capped: the watchdog cannot stop .NET code, only Lua.
pub fn credit_trusted_native(started: Instant) {
    let us = started.elapsed().as_micros() as u64;
    NATIVE_IO_US.with(|c| c.set(c.get().saturating_add(us)));
}

/// Lock-free atomic watchdog shared between the VM owner and the `LUA_MASKCOUNT` hook.
pub struct WatchdogState {
    epoch: Instant,
    /// Unit tests replace the elapsed-time source with a manual clock so budget arithmetic is
    /// exact and never depends on how busy the machine is. Compiled out of every other build.
    #[cfg(test)]
    test_clock: Option<std::sync::Arc<dyn Fn() -> u64 + Send + Sync>>,
    active: AtomicBool,
    start_us: AtomicU64,
    /// [`native_io_total_us`] when armed; I/O credited since then is not counted.
    io_at_arm_us: AtomicU64,
    /// Non-I/O time spent blocked inside cross-resource export calls during the current arm
    /// (callee runs under its own watchdog; capped per arm so an export loop still aborts).
    export_credit_us: AtomicU64,
    warn_us: AtomicU64,
    hard_us: AtomicU64,
    warned: AtomicBool,
    tripped: AtomicBool,
    last_elapsed_us: AtomicU64,
}

impl WatchdogState {
    pub fn new(warn_us: u64, hard_us: u64) -> Self {
        Self {
            epoch: Instant::now(),
            #[cfg(test)]
            test_clock: None,
            active: AtomicBool::new(false),
            start_us: AtomicU64::new(0),
            io_at_arm_us: AtomicU64::new(0),
            export_credit_us: AtomicU64::new(0),
            warn_us: AtomicU64::new(warn_us),
            hard_us: AtomicU64::new(hard_us),
            warned: AtomicBool::new(false),
            tripped: AtomicBool::new(false),
            last_elapsed_us: AtomicU64::new(0),
        }
    }

    /// A watchdog whose elapsed time is read from `clock` (microseconds, monotonic) instead of
    /// the wall clock.
    #[cfg(test)]
    pub(crate) fn with_test_clock(
        warn_us: u64,
        hard_us: u64,
        clock: std::sync::Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Self {
        let mut state = Self::new(warn_us, hard_us);
        state.test_clock = Some(clock);
        state
    }

    /// Microseconds since this watchdog was created (or the test clock's reading).
    fn now_us(&self) -> u64 {
        #[cfg(test)]
        if let Some(clock) = &self.test_clock {
            return clock();
        }
        self.epoch.elapsed().as_micros() as u64
    }

    pub fn arm(&self, hard_override_us: Option<u64>) -> WatchdogGuard<'_> {
        let prev_hard = self.hard_us.load(Ordering::Relaxed);
        if let Some(h) = hard_override_us {
            self.hard_us.store(h, Ordering::Relaxed);
        }
        let now_us = self.now_us();
        self.start_us.store(now_us, Ordering::Relaxed);
        self.io_at_arm_us
            .store(native_io_total_us(), Ordering::Relaxed);
        self.export_credit_us.store(0, Ordering::Relaxed);
        self.warned.store(false, Ordering::Relaxed);
        self.tripped.store(false, Ordering::Relaxed);
        self.last_elapsed_us.store(0, Ordering::Relaxed);
        self.active.store(true, Ordering::Release);
        WatchdogGuard {
            state: self,
            prev_hard,
        }
    }

    pub fn elapsed_us(&self) -> u64 {
        let now_us = self.now_us();
        let io_us = native_io_total_us().saturating_sub(self.io_at_arm_us.load(Ordering::Relaxed));
        let export_us = self.export_credit_us.load(Ordering::Relaxed);
        now_us
            .saturating_sub(self.start_us.load(Ordering::Relaxed))
            .saturating_sub(io_us)
            .saturating_sub(export_us)
    }

    /// Excludes non-I/O time spent waiting on a cross-resource export call from this caller's
    /// watchdog (the callee runs under its own watchdog). Subtracting only `wall - io_delta`
    /// prevents double-crediting DB/KVP I/O performed inside the callee, and capping per arm
    /// prevents a tight loop of slow export calls from stalling the tick.
    pub(crate) fn pause_for_export(&self) -> ExportWaitGuard<'_> {
        ExportWaitGuard {
            state: self,
            started_us: self.now_us(),
            io_at_start: native_io_total_us(),
        }
    }

    /// Whether a call is running under this watchdog right now.
    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn warned(&self) -> bool {
        self.warned.load(Ordering::Relaxed)
    }

    pub fn tripped(&self) -> bool {
        self.tripped.load(Ordering::Relaxed)
    }

    pub fn hard_us(&self) -> u64 {
        self.hard_us.load(Ordering::Relaxed)
    }

    pub fn last_elapsed_us(&self) -> u64 {
        self.last_elapsed_us.load(Ordering::Relaxed)
    }

    /// Explicitly checks the armed CPU budget from native Rust callbacks (such as cross-resource
    /// `exports` loops that could otherwise spin across FFI boundaries between `LUA_MASKCOUNT` ticks).
    pub(crate) fn check_budget(&self) -> mlua::Result<()> {
        if !self.active.load(Ordering::Acquire) {
            return Ok(());
        }
        if self.tripped.load(Ordering::Acquire) {
            return Err(mlua::Error::RuntimeError(
                "watchdog aborted runaway script".to_owned(),
            ));
        }
        let elapsed = self.elapsed_us();
        if elapsed >= self.warn_us.load(Ordering::Relaxed) {
            self.warned.store(true, Ordering::Relaxed);
        }
        let hard = self.hard_us.load(Ordering::Relaxed);
        if elapsed >= hard {
            self.tripped.store(true, Ordering::Release);
            self.last_elapsed_us.store(elapsed, Ordering::Relaxed);
            return Err(mlua::Error::RuntimeError(format!(
                "watchdog aborted runaway script ({elapsed} us > {hard} us)"
            )));
        }
        Ok(())
    }
}

/// RAII guard disarming the watchdog even on panic or Lua error.
pub struct WatchdogGuard<'a> {
    state: &'a WatchdogState,
    prev_hard: u64,
}

impl Drop for WatchdogGuard<'_> {
    fn drop(&mut self) {
        let elapsed = self.state.elapsed_us();
        self.state.last_elapsed_us.store(elapsed, Ordering::Relaxed);
        if elapsed >= self.state.warn_us.load(Ordering::Relaxed) {
            self.state.warned.store(true, Ordering::Relaxed);
        }
        self.state.active.store(false, Ordering::Release);
        self.state.hard_us.store(self.prev_hard, Ordering::Relaxed);
    }
}

/// RAII guard crediting non-I/O cross-resource export wait time on drop without double-counting
/// blocking host I/O already credited via [`NATIVE_IO_US`].
pub(crate) struct ExportWaitGuard<'a> {
    state: &'a WatchdogState,
    started_us: u64,
    io_at_start: u64,
}

impl Drop for ExportWaitGuard<'_> {
    fn drop(&mut self) {
        let wall_us = self.state.now_us().saturating_sub(self.started_us);
        let io_delta_us = native_io_total_us().saturating_sub(self.io_at_start);
        let non_io_us = wall_us.saturating_sub(io_delta_us);
        let cap = self.state.hard_us().saturating_mul(10).max(20_000);
        let prev = self.state.export_credit_us.load(Ordering::Relaxed);
        let next = prev.saturating_add(non_io_us).min(cap);
        self.state.export_credit_us.store(next, Ordering::Relaxed);
    }
}

/// One recorded hard-watchdog abort inside a resource's rolling strike window.
#[derive(Clone, Debug)]
pub(crate) struct WatchdogStrike {
    pub(crate) at: Instant,
    pub(crate) entry_point: String,
    pub(crate) elapsed_us: u64,
    pub(crate) budget_us: u64,
}

/// Outcome of recording a single-call hard-watchdog trip in [`WatchdogStrikeWindow`].
#[derive(Clone, Debug)]
pub(crate) struct WatchdogStrikeOutcome {
    pub(crate) count: usize,
    pub(crate) limit: usize,
    pub(crate) window_secs: u64,
    /// `Some(history)` once `count >= limit` and the resource should be quarantined.
    pub(crate) quarantine_history: Option<String>,
}

/// Rolling-window strike tracker for single-call watchdog aborts.
///
/// A resource survives transient CPU-contention spikes and is only quarantined once it reaches
/// `limit` trips inside `window` (defaults: 3 strikes in 60 seconds).
#[derive(Clone, Debug)]
pub(crate) struct WatchdogStrikeWindow {
    strikes: VecDeque<WatchdogStrike>,
    limit: usize,
    window: Duration,
}

impl Default for WatchdogStrikeWindow {
    fn default() -> Self {
        Self::new(
            DEFAULT_WATCHDOG_STRIKE_LIMIT,
            Duration::from_secs(DEFAULT_WATCHDOG_STRIKE_WINDOW_SECS),
        )
    }
}

impl WatchdogStrikeWindow {
    pub(crate) fn new(limit: usize, window: Duration) -> Self {
        Self {
            strikes: VecDeque::with_capacity(limit),
            limit: limit.max(1),
            window,
        }
    }

    fn prune(&mut self, now: Instant) {
        while let Some(front) = self.strikes.front() {
            if now.saturating_duration_since(front.at) > self.window {
                self.strikes.pop_front();
            } else {
                break;
            }
        }
    }

    pub(crate) fn active_count(&self, now: Instant) -> usize {
        self.strikes
            .iter()
            .filter(|s| now.saturating_duration_since(s.at) <= self.window)
            .count()
    }

    pub(crate) fn record(
        &mut self,
        now: Instant,
        entry_point: impl Into<String>,
        elapsed_us: u64,
        budget_us: u64,
    ) -> WatchdogStrikeOutcome {
        self.prune(now);
        self.strikes.push_back(WatchdogStrike {
            at: now,
            entry_point: entry_point.into(),
            elapsed_us,
            budget_us,
        });
        let count = self.strikes.len();
        let quarantine_history = (count >= self.limit).then(|| self.format_history(now));
        WatchdogStrikeOutcome {
            count,
            limit: self.limit,
            window_secs: self.window.as_secs(),
            quarantine_history,
        }
    }

    pub(crate) fn format_history(&self, now: Instant) -> String {
        self.strikes
            .iter()
            .enumerate()
            .map(|(idx, strike)| {
                let age_ms = now.saturating_duration_since(strike.at).as_millis();
                format!(
                    "#{}:{} ({}us/{}us, -{}ms)",
                    idx + 1,
                    strike.entry_point,
                    strike.elapsed_us,
                    strike.budget_us,
                    age_ms
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Creates a strictly sandboxed Lua 5.4 VM with memory cap, `LUA_MASKCOUNT` watchdog,
/// and Lua 5.4 generational GC configured.
pub fn create_sandboxed_vm(
    config: LuaSandboxConfig,
) -> Result<(Lua, Arc<WatchdogState>), mlua::Error> {
    // Allow ONLY pure safe standard libraries — NEVER load OS, IO, PACKAGE, or DEBUG!
    // OS is loaded only so `os.date` and `os.difftime` can be kept below; the rest of the
    // library is dropped with the global before any script runs.
    let safe_libs = StdLib::COROUTINE
        | StdLib::TABLE
        | StdLib::STRING
        | StdLib::UTF8
        | StdLib::MATH
        | StdLib::OS;
    let lua = Lua::new_with(safe_libs, LuaOptions::default())?;

    // Explicitly strip any dangerous or non-deterministic globals (defense in depth).
    let globals = lua.globals();
    let stock_os: Table = globals.get("os")?;
    let stock_date: Function = stock_os.get("date")?;
    let stock_difftime: Function = stock_os.get("difftime")?;
    let stock_time: Function = stock_os.get("time")?;
    drop(stock_os);
    for forbidden in [
        "os",
        "io",
        "package",
        "debug",
        "dofile",
        "loadfile",
        "load",
        "require",
        "collectgarbage",
    ] {
        globals.set(forbidden, Value::Nil)?;
    }

    // Provide a tiny read-only `os` table exposing ONLY `os.time`, `os.clock`, `os.date` and `os.difftime`
    // (zero filesystem, process, or environment access!).
    let start_instant = Instant::now();
    let safe_os = lua.create_table()?;
    // The stock `os.time` also turns a date table into a timestamp (`os.time{year=..}`).
    safe_os.set("time", stock_time)?;
    safe_os.set(
        "clock",
        lua.create_function(move |_, ()| Ok(start_instant.elapsed().as_secs_f64()))?,
    )?;
    // `os.date` and `os.difftime` read only the clock. FiveM scripts use them a lot (log
    // stamps, daily resets), so they are kept, with the format capped so one call stays cheap.
    safe_os.set(
        "date",
        lua.create_function(move |_, args: MultiValue| {
            if let Some(Value::String(format)) = args.front()
                && format.as_bytes().len() > MAX_OS_DATE_FORMAT_LEN
            {
                return Err(mlua::Error::runtime(format!(
                    "os.date: format is longer than {MAX_OS_DATE_FORMAT_LEN} characters"
                )));
            }
            stock_date.call::<MultiValue>(args)
        })?,
    )?;
    safe_os.set("difftime", stock_difftime)?;
    globals.set("os", safe_os)?;

    // Configure Lua 5.4 generational GC (low pause latency per performance design guidelines §3.3).
    lua.gc_set_mode(mlua::state::GcMode::Generational(
        mlua::state::GcGenParams::default()
            .minor_multiplier(20)
            .minor_to_major(100),
    ));

    // Enforce hard per-VM memory cap.
    lua.set_memory_limit(config.memory_limit_bytes)?;

    // Install LUA_MASKCOUNT watchdog checking elapsed wall time every 10,000 instructions.
    let watchdog = Arc::new(WatchdogState::new(
        config.warn_budget_us,
        config.hard_budget_us,
    ));
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(WATCHDOG_INSTRUCTION_INTERVAL),
        make_watchdog_hook(watchdog.clone()),
    )?;

    // Harden `coroutine.create`, `coroutine.wrap`, `coroutine.resume`, `pcall`, `xpcall`,
    // `setmetatable`, `string` metatable, and `string.{find,match,gmatch,gsub,rep}` so scripts
    // can NEVER bypass/catch the watchdog or hang the host inside unguarded `__gc` finalizers!
    install_uncatchable_coroutine_and_pcall_guards(&lua, &watchdog)?;
    install_metatable_and_finalizer_guards(&lua, &watchdog)?;
    install_bounded_string_pattern_guards(&lua, &watchdog)?;

    Ok((lua, watchdog))
}

/// Attaches the uncatchable `LUA_MASKCOUNT` CPU watchdog hook to an individual Lua coroutine thread.
///
/// mlua keeps ONE hooked thread per Lua state: hooking a thread silently unhooks every other
/// one the next time its count hook fires. The hook therefore has to follow execution: hook a
/// coroutine right before it is resumed and re-hook the resumer (`hook_current_thread`) as
/// soon as control comes back. Never hook a thread that is not about to run.
pub(crate) fn attach_watchdog_hook(thread: &Thread, watchdog: &Arc<WatchdogState>) {
    // mlua 0.12 returns a Result here; it only fails on a finished or foreign thread.
    let _ = thread.set_hook(
        HookTriggers::new().every_nth_instruction(WATCHDOG_INSTRUCTION_INTERVAL),
        make_watchdog_hook(watchdog.clone()),
    );
}

/// Puts the watchdog hook back on the thread that is running now (the main thread when called
/// from host code, the calling coroutine when called from inside a Lua callback).
pub(crate) fn hook_current_thread(lua: &Lua, watchdog: &Arc<WatchdogState>) {
    let _ = lua.set_hook(
        HookTriggers::new().every_nth_instruction(WATCHDOG_INSTRUCTION_INTERVAL),
        make_watchdog_hook(watchdog.clone()),
    );
}

/// Skips a Lua 5.4 short string literal starting at `b[open]` (`"` or `'`).
/// Returns the index immediately past the closing quote, at an unescaped newline
/// (`\n` or `\r`), or `b.len()`.
///
/// Follows Lua 5.4's lexical rules (`llex.c`) so `\z` (which skips arbitrary
/// ASCII whitespace including `\r`, `\n`, `\v`, `\f`) and line continuations
/// (`\\\n`, `\\\r`, `\\\r\n`, `\\\n\r`) never terminate string scanning early.
pub(crate) fn skip_lua_short_string(b: &[u8], open: usize) -> usize {
    debug_assert!(matches!(b.get(open), Some(b'"' | b'\'')));
    let quote = b[open];
    let mut i = open + 1;
    while i < b.len() {
        let c = b[i];
        if c == quote {
            return i + 1;
        }
        if c == b'\n' || c == b'\r' {
            return i;
        }
        if c == b'\\' {
            i += 1;
            if i >= b.len() {
                return b.len();
            }
            match b[i] {
                b'z' => {
                    i += 1;
                    while i < b.len()
                        && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C)
                    {
                        i += 1;
                    }
                }
                b'\r' => {
                    i += 1;
                    if b.get(i) == Some(&b'\n') {
                        i += 1;
                    }
                }
                b'\n' => {
                    i += 1;
                    if b.get(i) == Some(&b'\r') {
                        i += 1;
                    }
                }
                _ => {
                    i += 1;
                }
            }
        } else {
            i += 1;
        }
    }
    b.len()
}

/// Rejects the `<close>` local attribute. A to-be-closed variable's `__close` handler runs
/// inside the watchdog hook's own error path, where Lua has hooks switched off, so a handler
/// that loops can never be interrupted. `setmetatable` already refuses `__close`, but the field
/// can be added to the metatable afterwards; refusing the syntax closes that for good (`load`
/// is stripped, so resource source files are the only way to compile code).
pub(crate) fn reject_to_be_closed_syntax(src: &str) -> Result<(), String> {
    #[derive(Clone, Copy, PartialEq)]
    enum Tok {
        Lt,
        Close,
        Other,
    }
    // Length of a long-bracket opener `[`, `=`*, `[` at `i`, as the number of `=` signs.
    fn long_open(b: &[u8], i: usize) -> Option<usize> {
        if b.get(i) != Some(&b'[') {
            return None;
        }
        let eqs = b[i + 1..].iter().take_while(|&&c| c == b'=').count();
        (b.get(i + 1 + eqs) == Some(&b'[')).then_some(eqs)
    }
    // Index just past the matching `]`, `=`*, `]`, or the end of input.
    fn long_end(b: &[u8], mut i: usize, eqs: usize) -> usize {
        while i < b.len() {
            if b[i] == b']'
                && b[i + 1..].iter().take_while(|&&c| c == b'=').count() == eqs
                && b.get(i + 1 + eqs) == Some(&b']')
            {
                return i + eqs + 2;
            }
            i += 1;
        }
        b.len()
    }
    let b = src.as_bytes();
    let (mut prev2, mut prev1) = (Tok::Other, Tok::Other);
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let tok = if matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C) {
            i += 1;
            continue;
        } else if c == b'-' && b.get(i + 1) == Some(&b'-') {
            i = match long_open(b, i + 2) {
                Some(eqs) => long_end(b, i + 4 + eqs, eqs),
                None => b[i..]
                    .iter()
                    .position(|&c| c == b'\n' || c == b'\r')
                    .map_or(b.len(), |n| i + n),
            };
            continue;
        } else if let Some(eqs) = long_open(b, i) {
            i = long_end(b, i + 2 + eqs, eqs);
            Tok::Other
        } else if c == b'"' || c == b'\'' {
            i = skip_lua_short_string(b, i);
            Tok::Other
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            if &b[start..i] == b"close" {
                Tok::Close
            } else {
                Tok::Other
            }
        } else if c == b'<' && !matches!(b.get(i + 1), Some(b'<' | b'=')) {
            i += 1;
            Tok::Lt
        } else if c == b'>' && prev2 == Tok::Lt && prev1 == Tok::Close {
            return Err(
                "to-be-closed variables (`<close>`) are forbidden by the Lua sandbox".to_owned(),
            );
        } else {
            // `<<` and `<=` are one token each, so skip both characters.
            i += if c == b'<' { 2 } else { 1 };
            Tok::Other
        };
        prev2 = prev1;
        prev1 = tok;
    }
    Ok(())
}

fn make_watchdog_hook(
    hook_wd: Arc<WatchdogState>,
) -> impl Fn(&Lua, &mlua::debug::Debug<'_>) -> mlua::Result<VmState> + Send + 'static {
    move |_lua, _debug| {
        if !hook_wd.active.load(Ordering::Acquire) {
            return Ok(VmState::Continue);
        }
        if hook_wd.tripped.load(Ordering::Acquire) {
            return Err(mlua::Error::RuntimeError(
                "watchdog aborted runaway script".to_owned(),
            ));
        }
        let elapsed = hook_wd.elapsed_us();
        if elapsed >= hook_wd.warn_us.load(Ordering::Relaxed) {
            hook_wd.warned.store(true, Ordering::Relaxed);
        }
        let hard = hook_wd.hard_us.load(Ordering::Relaxed);
        if elapsed >= hard {
            hook_wd.tripped.store(true, Ordering::Release);
            hook_wd.last_elapsed_us.store(elapsed, Ordering::Relaxed);
            return Err(mlua::Error::RuntimeError(format!(
                "watchdog aborted runaway script ({elapsed} us > {hard} us)"
            )));
        }
        Ok(VmState::Continue)
    }
}

fn check_watchdog_not_tripped(wd: &WatchdogState) -> mlua::Result<()> {
    if wd.tripped.load(Ordering::Acquire) {
        return Err(mlua::Error::RuntimeError(
            "watchdog aborted runaway script".to_owned(),
        ));
    }
    Ok(())
}

/// Wraps `coroutine.{create,wrap,resume}` and `pcall`/`xpcall` so:
/// 1. Every created coroutine inherits `LUA_MASKCOUNT` on its own `lua_State`.
/// 2. Neither `pcall`, `xpcall`, nor `coroutine.resume` can catch/swallow a watchdog abort!
fn install_uncatchable_coroutine_and_pcall_guards(
    lua: &Lua,
    watchdog: &Arc<WatchdogState>,
) -> mlua::Result<()> {
    let globals = lua.globals();

    // 1. Wrap `pcall`
    let orig_pcall: Function = globals.get("pcall")?;
    {
        let wd = watchdog.clone();
        globals.set(
            "pcall",
            lua.create_function(move |_, args: MultiValue| {
                check_watchdog_not_tripped(&wd)?;
                let res: MultiValue = orig_pcall.call(args)?;
                check_watchdog_not_tripped(&wd)?;
                Ok(res)
            })?,
        )?;
    }

    // 2. Wrap `xpcall` (also guards the error handler so a hostile `msgh` cannot spin after abort)
    let orig_xpcall: Function = globals.get("xpcall")?;
    {
        let wd = watchdog.clone();
        globals.set(
            "xpcall",
            lua.create_function(move |lua, mut args: MultiValue| {
                check_watchdog_not_tripped(&wd)?;
                let target = args.pop_front().ok_or_else(|| {
                    mlua::Error::RuntimeError("bad argument #1 to 'xpcall' (value expected)".into())
                })?;
                let msgh = args.pop_front().ok_or_else(|| {
                    mlua::Error::RuntimeError(
                        "bad argument #2 to 'xpcall' (function expected)".into(),
                    )
                })?;
                let msgh_fn = match msgh {
                    Value::Function(f) => f,
                    _ => {
                        return Err(mlua::Error::RuntimeError(
                            "bad argument #2 to 'xpcall' (function expected)".into(),
                        ));
                    }
                };
                let wd_msgh = wd.clone();
                let guarded_msgh = lua.create_function(move |_, err_val: Value| {
                    check_watchdog_not_tripped(&wd_msgh)?;
                    msgh_fn.call::<Value>(err_val)
                })?;
                let mut call_args = MultiValue::new();
                call_args.push_back(target);
                call_args.push_back(Value::Function(guarded_msgh));
                for rest in args {
                    call_args.push_back(rest);
                }
                let res: MultiValue = orig_xpcall.call(call_args)?;
                check_watchdog_not_tripped(&wd)?;
                Ok(res)
            })?,
        )?;
    }

    // 3. Wrap `coroutine.create`, `coroutine.resume`, and `coroutine.wrap`
    let coro_tbl: Table = globals.get("coroutine")?;
    let orig_create: Function = coro_tbl.get("create")?;
    let orig_resume: Function = coro_tbl.get("resume")?;

    {
        let wd = watchdog.clone();
        let orig_create_c = orig_create.clone();
        coro_tbl.set(
            "create",
            lua.create_function(move |_, func: Function| {
                check_watchdog_not_tripped(&wd)?;
                // Hooked when it is resumed, not here: see `attach_watchdog_hook`.
                orig_create_c.call::<Thread>(func)
            })?,
        )?;
    }

    {
        let wd = watchdog.clone();
        let orig_resume_c = orig_resume.clone();
        coro_tbl.set(
            "resume",
            lua.create_function(move |lua, args: MultiValue| {
                check_watchdog_not_tripped(&wd)?;
                if let Some(Value::Thread(target)) = args.front() {
                    attach_watchdog_hook(target, &wd);
                }
                let res = orig_resume_c.call::<MultiValue>(args);
                hook_current_thread(lua, &wd);
                let res = res?;
                check_watchdog_not_tripped(&wd)?;
                Ok(res)
            })?,
        )?;
    }

    {
        let wd = watchdog.clone();
        coro_tbl.set(
            "wrap",
            lua.create_function(move |lua, func: Function| {
                check_watchdog_not_tripped(&wd)?;
                let thread: Thread = orig_create.call(func)?;
                let wd_inner = wd.clone();
                let orig_resume_inner = orig_resume.clone();
                lua.create_function(move |lua, args: MultiValue| {
                    check_watchdog_not_tripped(&wd_inner)?;
                    let mut resume_args = MultiValue::new();
                    resume_args.push_back(Value::Thread(thread.clone()));
                    for a in args {
                        resume_args.push_back(a);
                    }
                    attach_watchdog_hook(&thread, &wd_inner);
                    let out = orig_resume_inner.call::<MultiValue>(resume_args);
                    hook_current_thread(lua, &wd_inner);
                    let mut out = out?;
                    check_watchdog_not_tripped(&wd_inner)?;
                    let ok = matches!(out.pop_front(), Some(Value::Boolean(true)));
                    if !ok {
                        let msg = match out.pop_front() {
                            Some(Value::String(s)) => s.to_string_lossy().to_string(),
                            Some(other) => format!("{other:?}"),
                            None => "coroutine error".to_owned(),
                        };
                        return Err(mlua::Error::RuntimeError(msg));
                    }
                    Ok(out)
                })
            })?,
        )?;
    }

    Ok(())
}

/// Blocks `__gc` / `__close` metamethod registration in `setmetatable`, prevents post-hoc
/// assignment of `__gc` / `__close` onto any table used as a metatable (closing Lua 5.4's
/// generic-`for` 4th control value `OP_TFORPREP` unwind bypass `P0-R2-1`), blocks `rawset` of
/// `__gc` / `__close`, and freezes the shared `string` metatable (`SEC-04`).
fn install_metatable_and_finalizer_guards(
    lua: &Lua,
    watchdog: &Arc<WatchdogState>,
) -> mlua::Result<()> {
    // 1. Freeze the shared string metatable so scripts cannot overwrite `getmetatable("").__index`
    //    or attach `__gc` / `__close` to strings.
    lua.load(
        r#"
        local mt = getmetatable("")
        if type(mt) == "table" then
            mt.__metatable = "protected"
        end
        "#,
    )
    .set_name("=@cta_freeze_string_mt")
    .set_mode(mlua::chunk::ChunkMode::Text)
    .exec()?;

    // 2. Private C-level metatable helpers (bypass `__metatable` ONLY for installing our internal
    //    guard metatable on tables that are themselves used as metatables; script-facing
    //    `setmetatable` and `getmetatable` preserve standard `__metatable` protection semantics).
    let c_setmt = lua.create_function(|_, (tbl, mt): (Table, Option<Table>)| {
        tbl.set_metatable(mt)?;
        Ok(())
    })?;
    let c_getmt = lua.create_function(|_, tbl: Table| Ok(tbl.metatable()))?;
    let c_raw_tostring =
        lua.create_function(|_, tbl: Table| Ok(format!("table: {:p}", tbl.to_pointer())))?;
    let wd = watchdog.clone();
    let check_wd = lua.create_function(move |_, ()| check_watchdog_not_tripped(&wd))?;

    // 3. Install tamper-proof `setmetatable`, `getmetatable`, and `rawset` wrappers inside a
    //    closed Lua chunk (no `debug` library exists in the sandbox, so upvalues are unreachable).
    let installer: Function = lua
        .load(
            r##"
            return function(c_setmt, c_getmt, c_raw_tostring, check_wd)
                local orig_getmt = getmetatable
                local orig_rawget = rawget
                local orig_rawset = rawset
                local orig_rawlen = rawlen
                local orig_next = next
                local orig_type = type
                local orig_error = error
                local orig_select = select

                local FORBIDDEN_MSG = "__gc and __close metamethods are forbidden by the Lua sandbox"

                -- Weak-keyed maps tracking every table ever used as a metatable (`guarded_mts`)
                -- and its script-visible metatable (`user_mt_of`), if any.
                local weak_k = { __mode = "k" }
                local guarded_mts = {}
                c_setmt(guarded_mts, weak_k)
                local user_mt_of = {}
                c_setmt(user_mt_of, weak_k)

                local function guard_newindex(self, k, v)
                    if k == "__close" or k == "__gc" then
                        orig_error(FORBIDDEN_MSG, 2)
                    end
                    local u = user_mt_of[self]
                    if u == nil then
                        orig_rawset(self, k, v)
                        return
                    end
                    local ni = orig_rawget(u, "__newindex")
                    if ni == nil then
                        orig_rawset(self, k, v)
                    elseif orig_type(ni) == "function" then
                        ni(self, k, v)
                    else
                        ni[k] = v
                    end
                end

                -- Shared zero-allocation guard for metatables with no user metatable of their own.
                local default_guard_mt = {
                    __newindex = guard_newindex,
                }

                -- Shared chained guard for metatables that also have a user parent metatable
                -- (e.g. Lua OOP class inheritance or self-metatables `setmetatable(t, t)`).
                local function make_chained_guard(mode)
                    local g = {
                        __newindex = guard_newindex,
                        __index = function(self, k)
                            local u = user_mt_of[self]
                            if u == nil then return nil end
                            local idx = orig_rawget(u, "__index")
                            if idx == nil then return nil end
                            if orig_type(idx) == "function" then
                                return idx(self, k)
                            end
                            return idx[k]
                        end,
                        __call = function(self, ...)
                            local u = user_mt_of[self]
                            local f = u ~= nil and orig_rawget(u, "__call") or nil
                            if f == nil then
                                orig_error("attempt to call a table value", 2)
                            end
                            return f(self, ...)
                        end,
                        __len = function(self)
                            local u = user_mt_of[self]
                            local f = u ~= nil and orig_rawget(u, "__len") or nil
                            if f ~= nil then
                                return f(self)
                            end
                            return orig_rawlen(self)
                        end,
                        __pairs = function(self)
                            local u = user_mt_of[self]
                            local f = u ~= nil and orig_rawget(u, "__pairs") or nil
                            if f ~= nil then
                                return f(self)
                            end
                            return orig_next, self, nil
                        end,
                        __tostring = function(self)
                            local u = user_mt_of[self]
                            local f = u ~= nil and orig_rawget(u, "__tostring") or nil
                            if f ~= nil then
                                return f(self)
                            end
                            return c_raw_tostring(self)
                        end,
                    }
                    if mode ~= nil then
                        g.__mode = mode
                    end
                    return g
                end

                local shared_chained_guard = make_chained_guard(nil)

                local function guard_for_parent(parent)
                    if parent == nil then
                        return default_guard_mt
                    end
                    local mode = orig_rawget(parent, "__mode")
                    if mode ~= nil then
                        return make_chained_guard(mode)
                    end
                    return shared_chained_guard
                end

                local function ensure_guarded(mt)
                    if guarded_mts[mt] then
                        return
                    end
                    local existing = c_getmt(mt)
                    if existing ~= nil and not guarded_mts[existing] then
                        ensure_guarded(existing)
                    end
                    -- Allocate guard and attach it BEFORE marking `guarded_mts[mt] = true` so a
                    -- mid-allocation OOM can never leave `mt` marked guarded without its guard!
                    local guard = existing ~= nil and guard_for_parent(existing) or default_guard_mt
                    user_mt_of[mt] = existing
                    c_setmt(mt, guard)
                    guarded_mts[mt] = true
                end

                rawset = function(tbl, k, v)
                    check_wd()
                    if (k == "__close" or k == "__gc") and v ~= nil then
                        orig_error(FORBIDDEN_MSG, 2)
                    end
                    return orig_rawset(tbl, k, v)
                end

                getmetatable = function(obj)
                    if orig_type(obj) == "table" and guarded_mts[obj] then
                        local u = user_mt_of[obj]
                        if u == nil then
                            return nil
                        end
                        local pm = orig_rawget(u, "__metatable")
                        if pm ~= nil then
                            return pm
                        end
                        if orig_type(u) == "table" and not guarded_mts[u] then
                            ensure_guarded(u)
                        end
                        return u
                    end
                    local m = orig_getmt(obj)
                    if orig_type(m) == "table" and not guarded_mts[m] then
                        ensure_guarded(m)
                    end
                    return m
                end

                setmetatable = function(tbl, mt, ...)
                    check_wd()
                    if orig_type(tbl) ~= "table" then
                        orig_error("bad argument #1 to 'setmetatable' (table expected)", 2)
                    end
                    if orig_select("#", mt, ...) == 0 then
                        orig_error("bad argument #2 to 'setmetatable' (nil or table expected)", 2)
                    end
                    if mt ~= nil and orig_type(mt) ~= "table" then
                        orig_error("bad argument #2 to 'setmetatable' (nil or table expected)", 2)
                    end

                    -- Preserve standard Lua `__metatable` immutability protection.
                    local cur_user_mt
                    if guarded_mts[tbl] then
                        cur_user_mt = user_mt_of[tbl]
                    else
                        cur_user_mt = c_getmt(tbl)
                    end
                    if cur_user_mt ~= nil and orig_rawget(cur_user_mt, "__metatable") ~= nil then
                        orig_error("cannot change a protected metatable", 2)
                    end

                    if mt ~= nil then
                        if orig_rawget(mt, "__gc") ~= nil or orig_rawget(mt, "__close") ~= nil then
                            orig_error(FORBIDDEN_MSG, 2)
                        end
                        ensure_guarded(mt)
                    end

                    if guarded_mts[tbl] then
                        local guard = guard_for_parent(mt)
                        user_mt_of[tbl] = mt
                        c_setmt(tbl, guard)
                    else
                        c_setmt(tbl, mt)
                    end
                    return tbl
                end
            end
            "##,
        )
        .set_name("=@cta_metatable_guards")
        .set_mode(mlua::chunk::ChunkMode::Text)
        .eval()?;

    installer.call::<()>((c_setmt, c_getmt, c_raw_tostring, check_wd))?;

    Ok(())
}

/// Validates haystack length, pattern length, capture count, wildcard quantifiers, and
/// adjacent/total repetition quantifiers to prevent exponential C-level Lua pattern backtracking
/// from starving the server tick without hitting `LUA_MASKCOUNT`.
fn validate_pattern_call(
    haystack_len: usize,
    pattern: &[u8],
    plain: bool,
    op_name: &str,
) -> mlua::Result<()> {
    if plain {
        if haystack_len > MAX_STRING_PLAIN_INPUT_LEN {
            return Err(mlua::Error::RuntimeError(format!(
                "{op_name} plain input length {haystack_len} exceeds sandbox limit {MAX_STRING_PLAIN_INPUT_LEN}"
            )));
        }
        if pattern.len() > MAX_STRING_PLAIN_INPUT_LEN {
            return Err(mlua::Error::RuntimeError(format!(
                "{op_name} plain needle length exceeds sandbox limit"
            )));
        }
        return Ok(());
    }
    if haystack_len > MAX_STRING_PATTERN_INPUT_LEN {
        return Err(mlua::Error::RuntimeError(format!(
            "{op_name} input length {haystack_len} exceeds sandbox limit {MAX_STRING_PATTERN_INPUT_LEN}"
        )));
    }
    if pattern.len() > MAX_STRING_PATTERN_LEN {
        return Err(mlua::Error::RuntimeError(format!(
            "{op_name} pattern length {} exceeds sandbox limit {MAX_STRING_PATTERN_LEN}",
            pattern.len()
        )));
    }

    let mut unbounded_quantifiers = 0usize;
    let mut total_quantifiers = 0usize;
    let mut wildcard_quantifiers = 0usize;
    let mut captures = 0usize;
    // `%bxy` and back-references `%1`..`%9` scan up to the whole input per attempt.
    let mut linear_items = 0u32;
    let mut in_char_class = false;
    let mut prev_was_quantified = false;
    let mut prev_was_optional = false;
    let mut prev_atom_can_quantify = false;
    let mut prev_atom_is_wildcard = false;
    let mut i = 0usize;

    while i < pattern.len() {
        let b = pattern[i];
        if in_char_class {
            if b == b'%' {
                i = i.saturating_add(2);
                continue;
            }
            if b == b']' {
                in_char_class = false;
                prev_atom_can_quantify = true;
                prev_atom_is_wildcard = false;
            }
            i += 1;
            continue;
        }

        if b == b'%' {
            // Escaped literal or character class (`%s`, `%d`, `%w`, etc.) — single pattern atom.
            if prev_was_quantified {
                if pattern
                    .get(i + 2)
                    .is_some_and(|&next| matches!(next, b'*' | b'+' | b'-'))
                {
                    return Err(mlua::Error::RuntimeError(format!(
                        "{op_name} pattern rejects consecutive repetition quantifiers"
                    )));
                }
                prev_was_quantified = false;
            }
            prev_was_optional = false;
            prev_atom_can_quantify = true;
            prev_atom_is_wildcard = false;
            match pattern.get(i + 1) {
                Some(b'b') => {
                    linear_items += 1;
                    prev_atom_can_quantify = false;
                    i = i.saturating_add(4);
                    continue;
                }
                Some(b'1'..=b'9') => {
                    linear_items += 1;
                    prev_atom_can_quantify = false;
                }
                _ => {}
            }
            i = i.saturating_add(2);
            continue;
        }
        if b == b'[' {
            in_char_class = true;
            prev_was_optional = false;
            prev_atom_can_quantify = false;
            prev_atom_is_wildcard = false;
            // Leading `^` or `]` right after `[` is part of the class definition.
            i += 1;
            if pattern.get(i) == Some(&b'^') {
                i += 1;
            }
            if pattern.get(i) == Some(&b']') {
                i += 1;
            }
            continue;
        }
        if b == b'(' {
            captures += 1;
            if captures > MAX_STRING_PATTERN_CAPTURES {
                return Err(mlua::Error::RuntimeError(format!(
                    "{op_name} pattern exceeds max capture limit ({MAX_STRING_PATTERN_CAPTURES})"
                )));
            }
            prev_was_optional = false;
            prev_atom_can_quantify = false;
            prev_atom_is_wildcard = false;
            i += 1;
            continue;
        }
        if b == b')' {
            prev_was_optional = false;
            prev_atom_can_quantify = false;
            prev_atom_is_wildcard = false;
            i += 1;
            continue;
        }
        if matches!(b, b'*' | b'+' | b'-') && prev_atom_can_quantify {
            if prev_was_quantified {
                return Err(mlua::Error::RuntimeError(format!(
                    "{op_name} pattern rejects consecutive repetition quantifiers"
                )));
            }
            unbounded_quantifiers += 1;
            total_quantifiers += 1;
            if unbounded_quantifiers > MAX_STRING_PATTERN_QUANTIFIERS
                || total_quantifiers > MAX_STRING_PATTERN_TOTAL_QUANTIFIERS
            {
                return Err(mlua::Error::RuntimeError(format!(
                    "{op_name} pattern exceeds max quantifier limit ({MAX_STRING_PATTERN_QUANTIFIERS})"
                )));
            }
            if prev_atom_is_wildcard {
                wildcard_quantifiers += 1;
                if wildcard_quantifiers > MAX_STRING_WILDCARD_QUANTIFIERS {
                    return Err(mlua::Error::RuntimeError(format!(
                        "{op_name} pattern exceeds max wildcard quantifier limit ({MAX_STRING_WILDCARD_QUANTIFIERS})"
                    )));
                }
            }
            prev_was_quantified = true;
            prev_was_optional = false;
            prev_atom_can_quantify = false;
            prev_atom_is_wildcard = false;
            i += 1;
            continue;
        }
        if b == b'?' && prev_atom_can_quantify {
            if prev_was_optional {
                return Err(mlua::Error::RuntimeError(format!(
                    "{op_name} pattern rejects consecutive optional quantifiers"
                )));
            }
            total_quantifiers += 1;
            if total_quantifiers > MAX_STRING_PATTERN_TOTAL_QUANTIFIERS {
                return Err(mlua::Error::RuntimeError(format!(
                    "{op_name} pattern exceeds max quantifier limit ({MAX_STRING_PATTERN_TOTAL_QUANTIFIERS})"
                )));
            }
            prev_was_optional = true;
            prev_atom_can_quantify = false;
            prev_atom_is_wildcard = false;
            i += 1;
            continue;
        }

        // Literal character or `.` wildcard atom.
        if prev_was_quantified
            && pattern
                .get(i + 1)
                .is_some_and(|&next| matches!(next, b'*' | b'+' | b'-'))
        {
            return Err(mlua::Error::RuntimeError(format!(
                "{op_name} pattern rejects consecutive repetition quantifiers"
            )));
        }
        if prev_was_optional && pattern.get(i + 1) == Some(&b'?') {
            return Err(mlua::Error::RuntimeError(format!(
                "{op_name} pattern rejects consecutive optional quantifiers"
            )));
        }
        prev_was_quantified = false;
        prev_was_optional = false;
        prev_atom_can_quantify = !matches!(b, b'^' | b'$');
        prev_atom_is_wildcard = b == b'.';
        i += 1;
    }

    // Worst-case backtracking bound (`gmatch` ignores `^`, so it always tries every start).
    let n = haystack_len as u64 + 1;
    let anchored = pattern.first() == Some(&b'^') && op_name != "string.gmatch";
    let heavy = (unbounded_quantifiers as u32).saturating_add(linear_items);
    let optional = (total_quantifiers - unbounded_quantifiers) as u32;
    let steps = n
        .saturating_pow(heavy)
        .saturating_mul(if anchored { 1 } else { n })
        .saturating_mul(1u64.checked_shl(optional).unwrap_or(u64::MAX));
    if steps > MAX_STRING_PATTERN_STEPS {
        return Err(mlua::Error::RuntimeError(format!(
            "{op_name} pattern is too expensive for a {haystack_len}-byte input (worst case {steps} steps > sandbox limit {MAX_STRING_PATTERN_STEPS}); shorten the input or simplify the pattern"
        )));
    }
    Ok(())
}

/// Wraps `string.{find,match,gmatch,gsub,rep}` in place (protecting both `string.find(s, p)`
/// and `s:find(p)` via the shared string metatable `__index`!) and strips `string.dump`.
fn install_bounded_string_pattern_guards(
    lua: &Lua,
    watchdog: &Arc<WatchdogState>,
) -> mlua::Result<()> {
    let string_tbl: Table = lua.globals().get("string")?;
    // Strip `string.dump` so bytecode dumping is unavailable inside the sandbox (`SEC-04`).
    string_tbl.set("dump", Value::Nil)?;

    // Guard `string.find(s, pattern [, init [, plain]])`
    {
        let orig: Function = string_tbl.get("find")?;
        let wd = watchdog.clone();
        string_tbl.set(
            "find",
            lua.create_function(move |_, args: MultiValue| {
                wd.check_budget()?;
                let mut iter = args.iter();
                let s_len = match iter.next() {
                    Some(Value::String(s)) => s.as_bytes().len(),
                    Some(Value::Integer(_)) | Some(Value::Number(_)) => 32,
                    _ => 0,
                };
                let pat_bytes = match iter.next() {
                    Some(Value::String(p)) => p.as_bytes().to_vec(),
                    _ => Vec::new(),
                };
                let _init = iter.next();
                let plain = matches!(iter.next(), Some(Value::Boolean(true)));
                validate_pattern_call(s_len, &pat_bytes, plain, "string.find")?;
                orig.call::<MultiValue>(args)
            })?,
        )?;
    }

    // Guard `string.match(s, pattern [, init])`
    {
        let orig: Function = string_tbl.get("match")?;
        let wd = watchdog.clone();
        string_tbl.set(
            "match",
            lua.create_function(move |_, args: MultiValue| {
                wd.check_budget()?;
                let mut iter = args.iter();
                let s_len = match iter.next() {
                    Some(Value::String(s)) => s.as_bytes().len(),
                    Some(Value::Integer(_)) | Some(Value::Number(_)) => 32,
                    _ => 0,
                };
                let pat_bytes = match iter.next() {
                    Some(Value::String(p)) => p.as_bytes().to_vec(),
                    _ => Vec::new(),
                };
                validate_pattern_call(s_len, &pat_bytes, false, "string.match")?;
                orig.call::<MultiValue>(args)
            })?,
        )?;
    }

    // Guard `string.gmatch(s, pattern [, init])`
    {
        let orig: Function = string_tbl.get("gmatch")?;
        let wd = watchdog.clone();
        string_tbl.set(
            "gmatch",
            lua.create_function(move |_, args: MultiValue| {
                wd.check_budget()?;
                let mut iter = args.iter();
                let s_len = match iter.next() {
                    Some(Value::String(s)) => s.as_bytes().len(),
                    Some(Value::Integer(_)) | Some(Value::Number(_)) => 32,
                    _ => 0,
                };
                let pat_bytes = match iter.next() {
                    Some(Value::String(p)) => p.as_bytes().to_vec(),
                    _ => Vec::new(),
                };
                validate_pattern_call(s_len, &pat_bytes, false, "string.gmatch")?;
                orig.call::<MultiValue>(args)
            })?,
        )?;
    }

    // Guard `string.gsub(s, pattern, repl [, n])` — bounds string, table, AND function replacements!
    {
        let orig: Function = string_tbl.get("gsub")?;
        let wd = watchdog.clone();
        string_tbl.set(
            "gsub",
            lua.create_function(move |lua, mut args: MultiValue| {
                wd.check_budget()?;
                let Some(s_val) = args.pop_front() else {
                    return orig.call::<MultiValue>(args);
                };
                let Some(pat_val) = args.pop_front() else {
                    let mut fwd = MultiValue::new();
                    fwd.push_back(s_val);
                    return orig.call::<MultiValue>(fwd);
                };
                let Some(repl_val) = args.pop_front() else {
                    let mut fwd = MultiValue::new();
                    fwd.push_back(s_val);
                    fwd.push_back(pat_val);
                    return orig.call::<MultiValue>(fwd);
                };

                let s_len = match &s_val {
                    Value::String(s) => s.as_bytes().len(),
                    Value::Integer(i) => i.to_string().len(),
                    Value::Number(_) => 32,
                    _ => 0,
                };
                let pat_bytes = match &pat_val {
                    Value::String(p) => p.as_bytes().to_vec(),
                    _ => Vec::new(),
                };
                validate_pattern_call(s_len, &pat_bytes, false, "string.gsub")?;

                let guarded_repl = match repl_val {
                    Value::String(_) | Value::Integer(_) | Value::Number(_) => {
                        let rlen = match &repl_val {
                            Value::String(r) => r.as_bytes().len(),
                            Value::Integer(i) => i.to_string().len(),
                            Value::Number(_) => 32,
                            _ => 0,
                        };
                        if rlen > MAX_STRING_GSUB_REPL_BYTES {
                            return Err(mlua::Error::RuntimeError(format!(
                                "string.gsub replacement length {rlen} exceeds sandbox limit {MAX_STRING_GSUB_REPL_BYTES}"
                            )));
                        }
                        let max_growth = s_len.saturating_add(1).saturating_mul(rlen);
                        if max_growth > MAX_STRING_REP_BYTES {
                            return Err(mlua::Error::RuntimeError(format!(
                                "string.gsub potential output size {max_growth} exceeds sandbox limit {MAX_STRING_REP_BYTES}"
                            )));
                        }
                        repl_val
                    }
                    Value::Function(cb) => {
                        let acc = Arc::new(AtomicUsize::new(s_len));
                        let wd_cb = wd.clone();
                        Value::Function(lua.create_function(move |_, cb_args: MultiValue| {
                            wd_cb.check_budget()?;
                            let out: Value = cb.call(cb_args)?;
                            wd_cb.check_budget()?;
                            let add = match &out {
                                Value::String(s) => s.as_bytes().len(),
                                Value::Integer(i) => i.to_string().len(),
                                Value::Number(_) => 32,
                                _ => 0,
                            };
                            let total = acc.fetch_add(add, Ordering::Relaxed).saturating_add(add);
                            if total > MAX_STRING_REP_BYTES {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "string.gsub callback output size {total} exceeds sandbox limit {MAX_STRING_REP_BYTES}"
                                )));
                            }
                            Ok(out)
                        })?)
                    }
                    Value::Table(tbl) => {
                        let acc = Arc::new(AtomicUsize::new(s_len));
                        let wd_tbl = wd.clone();
                        Value::Function(lua.create_function(move |_, cb_args: MultiValue| {
                            wd_tbl.check_budget()?;
                            let key = cb_args.front().cloned().unwrap_or(Value::Nil);
                            let out: Value = tbl.get(key)?;
                            let add = match &out {
                                Value::String(s) => s.as_bytes().len(),
                                Value::Integer(i) => i.to_string().len(),
                                Value::Number(_) => 32,
                                _ => 0,
                            };
                            let total = acc.fetch_add(add, Ordering::Relaxed).saturating_add(add);
                            if total > MAX_STRING_REP_BYTES {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "string.gsub table output size {total} exceeds sandbox limit {MAX_STRING_REP_BYTES}"
                                )));
                            }
                            Ok(out)
                        })?)
                    }
                    other => other,
                };

                let mut fwd = MultiValue::new();
                fwd.push_back(s_val);
                fwd.push_back(pat_val);
                fwd.push_back(guarded_repl);
                for rest in args {
                    fwd.push_back(rest);
                }
                let res = orig.call::<MultiValue>(fwd)?;
                check_watchdog_not_tripped(&wd)?;
                Ok(res)
            })?,
        )?;
    }

    // Guard `string.rep(s, n [, sep])` — reject string coercion on `n` (e.g. `"0x200000"`)!
    {
        let orig: Function = string_tbl.get("rep")?;
        let wd = watchdog.clone();
        string_tbl.set(
            "rep",
            lua.create_function(move |_, args: MultiValue| {
                check_watchdog_not_tripped(&wd)?;
                let mut iter = args.iter();
                let s_len = match iter.next() {
                    Some(Value::String(s)) => s.as_bytes().len(),
                    Some(Value::Integer(i)) => i.to_string().len(),
                    Some(Value::Number(_)) => 32,
                    _ => 0,
                };
                let n = match iter.next() {
                    Some(Value::Integer(i)) => {
                        if *i <= 0 {
                            0
                        } else {
                            *i as usize
                        }
                    }
                    Some(Value::Number(f)) => {
                        if !f.is_finite() {
                            return Err(mlua::Error::RuntimeError(
                                "string.rep count must be a finite number".to_owned(),
                            ));
                        }
                        if *f <= 0.0 {
                            0
                        } else if *f > (MAX_STRING_REP_BYTES as f64) {
                            MAX_STRING_REP_BYTES.saturating_add(1)
                        } else {
                            *f as usize
                        }
                    }
                    _ => {
                        return Err(mlua::Error::RuntimeError(
                            "string.rep count must be an integer or finite number (string coercion is forbidden)".to_owned(),
                        ));
                    }
                };
                let sep_len = match iter.next() {
                    Some(Value::String(sep)) => sep.as_bytes().len(),
                    Some(Value::Integer(i)) => i.to_string().len(),
                    Some(Value::Number(_)) => 32,
                    _ => 0,
                };
                let total = s_len
                    .saturating_mul(n)
                    .saturating_add(sep_len.saturating_mul(n.saturating_sub(1)));
                if total > MAX_STRING_REP_BYTES {
                    return Err(mlua::Error::RuntimeError(format!(
                        "string.rep output size {total} exceeds sandbox limit {MAX_STRING_REP_BYTES}"
                    )));
                }
                orig.call::<MultiValue>(args)
            })?,
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod io_credit_tests {
    use super::*;

    /// A manual clock: time only moves when the test says so, so the credit arithmetic below is
    /// exact whatever the machine is doing.
    struct ManualClock(std::sync::atomic::AtomicU64);

    impl ManualClock {
        fn watchdog(warn_us: u64, hard_us: u64) -> (std::sync::Arc<Self>, WatchdogState) {
            let clock = std::sync::Arc::new(Self(std::sync::atomic::AtomicU64::new(0)));
            let reader = std::sync::Arc::clone(&clock);
            let wd = WatchdogState::with_test_clock(
                warn_us,
                hard_us,
                std::sync::Arc::new(move || reader.0.load(Ordering::Relaxed)),
            );
            (clock, wd)
        }

        fn advance_us(&self, us: u64) {
            self.0.fetch_add(us, Ordering::Relaxed);
        }
    }

    #[test]
    fn blocking_db_time_does_not_count_against_the_cpu_watchdog() {
        let (clock, wd) = ManualClock::watchdog(500, 2_000);
        let _guard = wd.arm(None);
        // A 5 ms synchronous database write (slow disk) inside a 2 ms budget.
        clock.advance_us(5_000);
        credit_native_io_us(5_000);
        assert_eq!(wd.elapsed_us(), 0, "the whole write is credited");
        assert!(wd.check_budget().is_ok(), "I/O time tripped the watchdog");
        // Uncredited time still counts: 1.9 ms is under the budget, 2 ms is the budget.
        clock.advance_us(1_900);
        assert!(wd.check_budget().is_ok());
        clock.advance_us(100);
        assert!(
            wd.check_budget().is_err(),
            "CPU time must still trip the watchdog"
        );
    }

    #[test]
    fn slow_db_and_export_wait_do_not_double_credit_or_hide_cpu_spin() {
        let (clock, wd) = ManualClock::watchdog(10_000, 50_000);
        let _guard = wd.arm(None);
        {
            let _export = wd.pause_for_export();
            // A 700 ms DB commit inside a cross-resource export. It is longer than the export
            // credit cap (500 ms), so a cap on the I/O credit (like the old 100 ms one) cannot
            // hide behind the export credit and leaves time against the budget.
            clock.advance_us(700_000);
            credit_native_io_us(700_000);
            // Plus 60 ms of callee work inside the export: over the 50 ms budget, so the check
            // below only passes if the export's non-I/O wait is credited (cap: 500 ms).
            clock.advance_us(60_000);
        }
        assert_eq!(
            wd.elapsed_us(),
            0,
            "the I/O is credited once and the callee's 60 ms as export wait"
        );
        assert!(
            wd.check_budget().is_ok(),
            "slow DB inside export tripped caller watchdog ({} us)",
            wd.elapsed_us()
        );
        // After the export returns, uncredited CPU time must still trip the 50 ms budget
        // (proving the 700 ms DB I/O was not double-subtracted).
        clock.advance_us(49_999);
        assert!(wd.check_budget().is_ok());
        clock.advance_us(1);
        assert!(
            wd.check_budget().is_err(),
            "CPU spin after slow export must still trip the watchdog ({} us)",
            wd.elapsed_us()
        );
    }

    #[test]
    fn export_wait_credit_is_capped_so_an_export_loop_still_trips() {
        let (clock, wd) = ManualClock::watchdog(10_000, 50_000);
        let _guard = wd.arm(None);
        // Ten export calls of 100 ms each (1 s of waiting, no I/O): the credit stops at ten times
        // the hard budget (500 ms), so the rest counts against the caller.
        for _ in 0..10 {
            let _export = wd.pause_for_export();
            clock.advance_us(100_000);
        }
        assert_eq!(wd.elapsed_us(), 500_000);
        assert!(wd.check_budget().is_err());
    }

    #[test]
    fn reject_to_be_closed_blocks_z_crlf_cr_and_vtab_escapes() {
        let attacks = [
            // `\z` skips newline inside double- and single-quoted strings
            "local s = \"x\\z\n\"; local x <close> = t -- \"",
            "local s = 'x\\z\r\n  '; local x <close> = t -- '",
            // Windows CRLF and LFCR line continuations inside short strings
            "local s = \"x\\\r\n\"; local x <close> = t -- \"",
            "local s = 'x\\\n\r'; local x <close> = t -- '",
            "local s = \"x\\\n\"; local x <close> = t -- \"",
            "local s = \"x\\\r\"; local x <close> = t -- \"",
            // CR-only single-line comment ending
            "-- comment\rlocal x <close> = t",
            // Vertical tab (0x0B) is Lua 5.4 whitespace between `<` and `close`
            "local x <\x0Bclose> = t",
            "local x <close\x0B> = t",
        ];
        for src in attacks {
            assert!(
                reject_to_be_closed_syntax(src).is_err(),
                "expected <close> escape to be rejected: {src:?}"
            );
        }

        // Legitimate strings containing "<close>" across \z or CRLF continuations remain allowed.
        let benign = [
            "local s = \"prefix\\z\n <close> suffix\"",
            "local s = \"prefix\\\r\n <close> suffix\"",
            "local s = 'prefix\\\n\r <close> suffix'",
            "local s = \"escaped \\\\z\" -- <close>",
        ];
        for src in benign {
            assert!(
                reject_to_be_closed_syntax(src).is_ok(),
                "legitimate string should be allowed: {src:?}"
            );
        }
    }

    #[test]
    fn p0_r2_1_metatable_guard_blocks_post_hoc_close_and_generic_for_bypass() {
        let cfg = LuaSandboxConfig {
            hard_budget_us: 25_000,
            warn_budget_us: 10_000,
            ..LuaSandboxConfig::default()
        };
        let (lua, wd) = create_sandboxed_vm(cfg).expect("create sandboxed vm");

        // 1. All post-hoc __close / __gc mutation attempts must fail cleanly.
        let attacks = [
            // Direct & dynamic assignment onto a metatable after setmetatable
            r#"local mt = {}; setmetatable({}, mt); mt.__close = function() end"#,
            r#"local mt = {}; setmetatable({}, mt); mt["__" .. "close"] = function() end"#,
            r#"local mt = {}; setmetatable({}, mt); mt["__" .. "gc"] = function() end"#,
            // rawset bypass
            r#"local mt = {}; setmetatable({}, mt); rawset(mt, "__close", function() end)"#,
            r#"rawset({}, "__gc", function() end)"#,
            // Trying to strip or replace the guard metatable on `mt`
            r#"local mt = {}; setmetatable({}, mt); setmetatable(mt, nil); mt.__close = function() end"#,
            r#"local mt = {}; setmetatable({}, mt); setmetatable(mt, {}); mt.__close = function() end"#,
            // Pre-existing protected metatable on `mt` BEFORE `setmetatable({}, mt)`
            r#"local lock = { __metatable = "locked" }; local mt = setmetatable({}, lock); setmetatable({}, mt); mt.__close = function() end"#,
            // Self-metatable `setmetatable(t, t)`
            r#"local t = {}; setmetatable(t, t); t.__close = function() end"#,
        ];
        for (idx, code) in attacks.iter().enumerate() {
            let res = lua.load(*code).exec();
            assert!(
                res.is_err(),
                "attack #{idx} unexpectedly succeeded: {code}"
            );
        }

        // 2. Generic-for 4th control value cannot acquire `__close`, so Lua 5.4 rejects the
        //    non-closable 4th value immediately instead of executing an unguarded `__close`
        //    during watchdog unwind.
        let _guard = wd.arm(Some(25_000));
        let started = Instant::now();
        let res = lua
            .load(
                r#"
                local mt = {}
                local t = setmetatable({}, mt)
                local ok_set = pcall(function() mt["__" .. "close"] = function() while true do end end end)
                assert(not ok_set, "post-hoc __close must be rejected")
                local function make_iter()
                    return function() return 1 end, nil, nil, t
                end
                for _ in make_iter() do
                    while true do end
                end
                "#,
            )
            .exec();
        let elapsed_ms = started.elapsed().as_millis();
        let err_msg = res
            .expect_err("generic-for with non-closable 4th value must fail cleanly")
            .to_string();
        assert!(
            err_msg.contains("non-closable"),
            "expected Lua 5.4 non-closable rejection, got: {err_msg}"
        );
        assert!(
            elapsed_ms < 500,
            "generic-for unwind must not hang in __close (elapsed={elapsed_ms}ms)"
        );

        // 3. Legitimate Lua OOP inheritance & getmetatable transparency must remain intact.
        drop(_guard);
        let ok: bool = lua
            .load(
                r#"
                local Animal = { kind = "animal" }
                Animal.__index = Animal
                local Dog = setmetatable({ legs = 4 }, { __index = Animal })
                Dog.__index = Dog
                local d = setmetatable({ name = "Rex" }, Dog)
                assert(d.name == "Rex")
                assert(d.legs == 4)
                assert(d.kind == "animal")
                assert(getmetatable(d) == Dog)
                assert(getmetatable(Animal) == nil)
                local locked = setmetatable({}, { __metatable = "sealed" })
                assert(getmetatable(locked) == "sealed")
                local ok_change = pcall(setmetatable, locked, {})
                assert(not ok_change)
                -- Self-metatable OOP pattern still works for normal fields & __index
                local Proto = {}
                Proto.__index = Proto
                setmetatable(Proto, Proto)
                Proto.hello = "world"
                local inst = setmetatable({}, Proto)
                assert(inst.hello == "world")
                assert(type(tostring(Proto)) == "string")
                return true
                "#,
            )
            .eval()
            .expect("legitimate Lua OOP patterns must succeed");
        assert!(ok);

        // 4. P0-R3-1 defense-in-depth: even if host Rust attaches a raw metatable without
        //    `__metatable = "protected"`, `getmetatable` must auto-guard it so `__close`
        //    cannot be injected onto it.
        let raw_host_tbl = lua.create_table().unwrap();
        let raw_host_mt = lua.create_table().unwrap();
        raw_host_tbl.set_metatable(Some(raw_host_mt)).unwrap();
        lua.globals().set("__raw_host_tbl", raw_host_tbl).unwrap();
        let blocked: bool = lua
            .load(
                r#"
                local mt = getmetatable(__raw_host_tbl)
                assert(type(mt) == "table")
                local ok_close = pcall(function() mt.__close = function() end end)
                local ok_gc = pcall(function() mt.__gc = function() end end)
                return (not ok_close) and (not ok_gc)
                "#,
            )
            .eval()
            .expect("getmetatable defense-in-depth must block __close/__gc");
        assert!(blocked);
    }

    #[test]
    fn watchdog_strike_window_rolls_over_60s() {
        let t0 = Instant::now();
        let mut win = WatchdogStrikeWindow::default();
        assert_eq!(win.active_count(t0), 0);

        let o1 = win.record(t0, "server_callback:a", 2_500, 2_000);
        assert_eq!(o1.count, 1);
        assert_eq!(o1.limit, DEFAULT_WATCHDOG_STRIKE_LIMIT);
        assert!(o1.quarantine_history.is_none());

        let o2 = win.record(t0 + Duration::from_secs(50), "net_event:b", 2_600, 2_000);
        assert_eq!(o2.count, 2);
        assert!(o2.quarantine_history.is_none());

        // At t+65s, strike #1 (at t0) is 65s old and pruned; strike #2 (at t+50s) remains.
        let o3 = win.record(t0 + Duration::from_secs(65), "export:c", 2_700, 2_000);
        assert_eq!(o3.count, 2);
        assert!(o3.quarantine_history.is_none());

        // At t+70s, strikes at t+50s, t+65s, and t+70s are all inside 60s -> quarantine!
        let o4 = win.record(t0 + Duration::from_secs(70), "nui_callback:d", 2_800, 2_000);
        assert_eq!(o4.count, 3);
        let hist = o4
            .quarantine_history
            .expect("3rd strike within 60s must trigger quarantine");
        assert!(hist.contains("net_event:b"), "{hist}");
        assert!(hist.contains("export:c"), "{hist}");
        assert!(hist.contains("nui_callback:d"), "{hist}");

        // After >60s quiet window from the latest strike, active_count drops to 0.
        assert_eq!(win.active_count(t0 + Duration::from_secs(131)), 0);
    }
}
