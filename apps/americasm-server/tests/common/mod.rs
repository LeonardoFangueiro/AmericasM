//! Helpers shared by the `americasm-server` integration tests (`mod common;`).
//!
//! Every file under `tests/` is its own crate, so each one declares what it uses and the rest
//! is dead code there.
#![allow(dead_code)]

use americasm_script_lua::sandbox::LuaSandboxConfig;
use americasm_server::ServerConfig;

/// Lua hard budget for tests whose subject is not the watchdog: 100x the shipped default.
pub const ROOMY_LUA_HARD_BUDGET_US: u64 = 200_000;

/// The shipped sandbox limits with a roomy CPU watchdog.
///
/// `ServerConfig::default()` carries the production watchdog: 2 ms of wall clock per handler
/// call. In a debug build on a busy shared runner one preemption or GC pause longer than that
/// aborts a perfectly healthy `onResourceStart`, command or event handler, and the test then
/// fails on an assertion about the game behaviour it was written for. Tests that check what a
/// resource does (not how fast the sandbox cuts a runaway one) should set
/// `lua_sandbox: common::roomy_lua()`. Tests of the watchdog itself keep the default.
pub fn roomy_lua() -> LuaSandboxConfig {
    LuaSandboxConfig {
        hard_budget_us: ROOMY_LUA_HARD_BUDGET_US,
        ..ServerConfig::default().lua_sandbox
    }
}
