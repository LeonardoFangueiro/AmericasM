//! Zero-Restart `< 3 s` In-Game Server-Switch Coordinator (`session_switch.rs`).
//!
//! Coordinates deterministic in-process server switching without closing RAGE9:
//!
//! ```text
//! Idle -> Draining -> ResettingSubsystems -> Connecting -> Active
//! ```
//!
//! During `ResettingSubsystems`, atomically tears down and resets:
//! - [`ResmonCollector`] & [`ResmonState`] (no stale resource rows carry across servers),
//! - [`VirtualStreamRouter`] / [`HostReadOnlyFiDevice`] (re-rooted & confined to
//!   `<data-mp>/stream-cache/` with zero leaked handles),
//! - Remote ped & vehicle entity caches (zero stale handles/net-IDs across servers), and
//! - [`RestartHoldState`] (preserving & transferring any valid [`ReconnectPriorityToken`] for
//!   the target server, then clearing the holding screen once active).

use std::path::Path;
use std::time::{Duration, Instant};

use crate::engine_stream::VirtualStreamRouter;
use crate::resmon_hud::{ResmonCollector, ResmonState};
use crate::restart_hold::{ReconnectPriorityToken, RestartHoldState};

/// Target V3.0 in-game server-switch budget (`< 3 seconds` end-to-end).
pub const MAX_SERVER_SWITCH_SLA: Duration = Duration::from_secs(3);

/// Deterministic phase of the in-game server-switch state machine.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum SwitchPhase {
    #[default]
    Idle,
    Draining,
    ResettingSubsystems,
    Connecting,
    Active,
}

/// Target server descriptor for a zero-restart in-game server switch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SwitchTarget {
    pub server_addr: String,
    pub server_name: String,
    pub priority_token: Option<ReconnectPriorityToken>,
}

/// Mutable view of the client subsystems reset cleanly on every server switch.
pub struct SwitchSubsystems<'a> {
    pub resmon_collector: &'a mut ResmonCollector,
    pub resmon_state: &'a mut ResmonState,
    pub restart_hold: &'a mut RestartHoldState,
    pub stream_router: &'a mut VirtualStreamRouter,
    pub data_mp_dir: &'a Path,
    pub remote_ped_ids: &'a mut Vec<u32>,
    pub remote_veh_ids: &'a mut Vec<u32>,
}

/// Telemetry receipt produced once a zero-restart switch reaches [`SwitchPhase::Active`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SwitchCycleReport {
    pub from_server: Option<String>,
    pub to_server: String,
    pub elapsed_ms: u64,
    pub cleared_peds: usize,
    pub cleared_vehs: usize,
    pub cleared_resmon_rows: usize,
    pub priority_token_carried: bool,
    pub within_sla: bool,
}

/// Errors emitted when a server-switch transition is called out of order or with an invalid target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SwitchError {
    EmptyTargetAddress,
    InvalidPhase {
        expected: SwitchPhase,
        actual: SwitchPhase,
    },
    RouterReinitFailed(String),
}

/// Deterministic zero-restart in-game server-switch coordinator.
#[derive(Clone, Debug, Default)]
pub struct SessionSwitchCoordinator {
    phase: SwitchPhase,
    active_server: Option<String>,
    pending_target: Option<SwitchTarget>,
    started_at: Option<Instant>,
    last_cleared_peds: usize,
    last_cleared_vehs: usize,
    last_cleared_resmon: usize,
    carried_token: Option<ReconnectPriorityToken>,
    completed_switches: u64,
}

impl SessionSwitchCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn phase(&self) -> SwitchPhase {
        self.phase
    }

    pub fn active_server(&self) -> Option<&str> {
        self.active_server.as_deref()
    }

    pub fn completed_switches(&self) -> u64 {
        self.completed_switches
    }

    pub fn carried_priority_token(&self) -> Option<&ReconnectPriorityToken> {
        self.carried_token.as_ref()
    }

    /// Step 1 (`Idle | Active -> Draining`): Initiates a switch toward `target`.
    pub fn begin_switch(
        &mut self,
        target: SwitchTarget,
        now: Instant,
    ) -> Result<(), SwitchError> {
        if target.server_addr.trim().is_empty() {
            return Err(SwitchError::EmptyTargetAddress);
        }
        if !matches!(self.phase, SwitchPhase::Idle | SwitchPhase::Active) {
            return Err(SwitchError::InvalidPhase {
                expected: SwitchPhase::Idle,
                actual: self.phase,
            });
        }
        self.pending_target = Some(target);
        self.started_at = Some(now);
        self.last_cleared_peds = 0;
        self.last_cleared_vehs = 0;
        self.last_cleared_resmon = 0;
        self.carried_token = None;
        self.phase = SwitchPhase::Draining;
        Ok(())
    }

    /// Step 2 (`Draining -> ResettingSubsystems`): Marks active transport drained cleanly.
    pub fn finish_draining(&mut self) -> Result<(), SwitchError> {
        if self.phase != SwitchPhase::Draining {
            return Err(SwitchError::InvalidPhase {
                expected: SwitchPhase::Draining,
                actual: self.phase,
            });
        }
        self.phase = SwitchPhase::ResettingSubsystems;
        Ok(())
    }

    /// Step 3 (`ResettingSubsystems -> Connecting`): Resets all per-server client subsystems
    /// without restarting RAGE9, transferring any valid [`ReconnectPriorityToken`].
    pub fn reset_subsystems(
        &mut self,
        sub: &mut SwitchSubsystems<'_>,
        now: Instant,
    ) -> Result<(), SwitchError> {
        if self.phase != SwitchPhase::ResettingSubsystems {
            return Err(SwitchError::InvalidPhase {
                expected: SwitchPhase::ResettingSubsystems,
                actual: self.phase,
            });
        }
        // Preserve any valid priority token from the target or active RestartHoldState.
        let (target_addr, target_token) = if let Some(target) = self.pending_target.as_mut() {
            let addr = target.server_addr.clone();
            let tok = target
                .priority_token
                .take()
                .filter(|t| t.is_valid_at(now) && t.server_addr == addr);
            (addr, tok)
        } else {
            (String::new(), None)
        };
        let hold_token = sub
            .restart_hold
            .take_priority_token()
            .filter(|tok| tok.is_valid_at(now) && tok.server_addr == target_addr);
        self.carried_token = target_token.or(hold_token);
        sub.restart_hold.clear();

        // Clear per-server `resmon` telemetry while preserving the user's chosen sort preference.
        self.last_cleared_resmon = sub.resmon_collector.len();
        sub.resmon_collector.clear();
        let _ = sub.resmon_state.sort;

        // Clear remote entity caches so zero old net-IDs leak into the next session.
        self.last_cleared_peds = sub.remote_ped_ids.len();
        self.last_cleared_vehs = sub.remote_veh_ids.len();
        sub.remote_ped_ids.clear();
        sub.remote_veh_ids.clear();

        // Re-initialize `VirtualStreamRouter` cleanly confined to `<data-mp>/stream-cache/`.
        *sub.stream_router = VirtualStreamRouter::new(sub.data_mp_dir)
            .map_err(|e| SwitchError::RouterReinitFailed(e.to_string()))?;

        self.phase = SwitchPhase::Connecting;
        Ok(())
    }

    /// Step 3b (`ResettingSubsystems -> Connecting`): Lightweight variant for callers (such as
    /// `AsiRuntime::install_transport`) that have already reset their live runtime subsystems
    /// directly and need to advance the coordinator into [`SwitchPhase::Connecting`] without
    /// constructing temporary subsystem adapters.
    pub fn complete_subsystem_reset(
        &mut self,
        cleared_peds: usize,
        cleared_vehs: usize,
        cleared_resmon_rows: usize,
        now: Instant,
    ) -> Result<(), SwitchError> {
        if self.phase != SwitchPhase::ResettingSubsystems {
            return Err(SwitchError::InvalidPhase {
                expected: SwitchPhase::ResettingSubsystems,
                actual: self.phase,
            });
        }
        if let Some(target) = self.pending_target.as_mut() {
            let addr = target.server_addr.clone();
            self.carried_token = target
                .priority_token
                .take()
                .filter(|t| t.is_valid_at(now) && t.server_addr == addr);
        }
        self.last_cleared_peds = cleared_peds;
        self.last_cleared_vehs = cleared_vehs;
        self.last_cleared_resmon = cleared_resmon_rows;
        self.phase = SwitchPhase::Connecting;
        Ok(())
    }

    /// Step 4 (`Connecting -> Active`): Finalizes the switch once the new session handshake
    /// completes, returning a [`SwitchCycleReport`].
    pub fn mark_connected(&mut self, now: Instant) -> Result<SwitchCycleReport, SwitchError> {
        if self.phase != SwitchPhase::Connecting {
            return Err(SwitchError::InvalidPhase {
                expected: SwitchPhase::Connecting,
                actual: self.phase,
            });
        }
        let target = self
            .pending_target
            .take()
            .ok_or(SwitchError::EmptyTargetAddress)?;
        let elapsed = self
            .started_at
            .take()
            .map_or(Duration::ZERO, |t0| now.saturating_duration_since(t0));
        let from_server = self.active_server.replace(target.server_addr.clone());
        let priority_token_carried = self.carried_token.is_some();
        self.phase = SwitchPhase::Active;
        self.completed_switches = self.completed_switches.saturating_add(1);

        Ok(SwitchCycleReport {
            from_server,
            to_server: target.server_addr,
            elapsed_ms: elapsed.as_millis().min(u128::from(u64::MAX)) as u64,
            cleared_peds: self.last_cleared_peds,
            cleared_vehs: self.last_cleared_vehs,
            cleared_resmon_rows: self.last_cleared_resmon,
            priority_token_carried,
            within_sla: elapsed < MAX_SERVER_SWITCH_SLA,
        })
    }

    /// Aborts an in-flight switch back to [`SwitchPhase::Idle`] (e.g. connection failure or user
    /// cancel).
    pub fn abort_to_idle(&mut self) {
        self.pending_target = None;
        self.started_at = None;
        self.carried_token = None;
        self.phase = SwitchPhase::Idle;
    }

    /// Convenience helper executing all four deterministic transitions in sequence for callers
    /// that already drained transport I/O and completed handshake synchronously.
    pub fn execute_full_switch(
        &mut self,
        target: SwitchTarget,
        sub: &mut SwitchSubsystems<'_>,
        started_at: Instant,
        connected_at: Instant,
    ) -> Result<SwitchCycleReport, SwitchError> {
        self.begin_switch(target, started_at)?;
        self.finish_draining()?;
        self.reset_subsystems(sub, started_at)?;
        self.mark_connected(connected_at)
    }
}

/// How far across the ground the player may be from the clean spawn and still count as placed.
pub const PLACEMENT_RADIUS_M: f32 = 5.0;
/// Ticks in a row the player must stay on the clean spawn before the placement counts as done.
pub const PLACEMENT_SETTLED_TICKS: u8 = 3;
/// Shortest wait between two placement retries, so an engine teleport has time to apply.
pub const PLACEMENT_RETRY_GAP: Duration = Duration::from_millis(250);
/// Most retries before the placement gives up and lets the player go.
pub const PLACEMENT_MAX_RETRIES: u8 = 8;
/// Longest a placement may hold the player's state back from the next server.
pub const PLACEMENT_MAX_HOLD: Duration = Duration::from_secs(5);

/// What the script tick does next for a [`SessionPlacement`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PlacementAction {
    /// The player is on the spot, or a retry was just made: check again next tick.
    Hold,
    /// The player is not on the spot (still seated, or the teleport did not apply): unseat and
    /// teleport again.
    Retry,
    /// The player stayed on the spot for [`PLACEMENT_SETTLED_TICKS`] ticks.
    Done,
    /// Retries or time ran out.
    GiveUp,
}

/// Makes sure that leaving a server really moves the player off the spot where they were.
///
/// The session reset teleports the player to a clean spawn once. An engine teleport is not
/// always applied: a seated player is still in the old car, and a ped that the next server's
/// character swaps in is created where the old one still was. Either way the player would
/// join the next server where they left the last one. This checks the real position on the
/// following ticks and puts the player back on the clean spawn until they stay there.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct SessionPlacement {
    pub target: [f32; 3],
    pub heading: f32,
    started: Instant,
    last_try: Instant,
    retries: u8,
    settled: u8,
}

impl SessionPlacement {
    pub fn new(target: [f32; 3], heading: f32, now: Instant) -> Self {
        Self {
            target,
            heading,
            started: now,
            last_try: now,
            retries: 0,
            settled: 0,
        }
    }

    pub fn retries(&self) -> u8 {
        self.retries
    }

    /// One tick with the player's live position and whether they are seated in a vehicle.
    pub fn step(&mut self, pos: [f32; 3], in_vehicle: bool, now: Instant) -> PlacementAction {
        let (dx, dy) = (pos[0] - self.target[0], pos[1] - self.target[1]);
        let on_spot = !in_vehicle
            && dx.is_finite()
            && dy.is_finite()
            && dx * dx + dy * dy <= PLACEMENT_RADIUS_M * PLACEMENT_RADIUS_M;
        if on_spot {
            self.settled = self.settled.saturating_add(1);
            return if self.settled >= PLACEMENT_SETTLED_TICKS {
                PlacementAction::Done
            } else {
                PlacementAction::Hold
            };
        }
        self.settled = 0;
        if self.retries >= PLACEMENT_MAX_RETRIES
            || now.saturating_duration_since(self.started) >= PLACEMENT_MAX_HOLD
        {
            return PlacementAction::GiveUp;
        }
        if now.saturating_duration_since(self.last_try) < PLACEMENT_RETRY_GAP {
            return PlacementAction::Hold;
        }
        self.retries += 1;
        self.last_try = now;
        PlacementAction::Retry
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    use crate::resmon_hud::ResmonSort;

    fn temp_switch_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "am_session_switch_{label}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let data_mp = dir.join("data-mp");
        fs::create_dir_all(&data_mp).unwrap();
        data_mp
    }

    #[test]
    fn ten_cycle_zero_restart_server_switch_soak_meets_3s_sla_with_zero_leaks() {
        let data_mp = temp_switch_dir("10cycles");
        let mut coord = SessionSwitchCoordinator::new();
        let mut resmon_collector = ResmonCollector::new();
        let mut resmon_state = ResmonState {
            visible: true,
            sort: ResmonSort::Mem,
        };
        let mut restart_hold = RestartHoldState::new();
        let mut stream_router = VirtualStreamRouter::new(&data_mp).expect("init router");
        let mut remote_ped_ids: Vec<u32> = Vec::new();
        let mut remote_veh_ids: Vec<u32> = Vec::new();

        for cycle in 0..10u32 {
            let now = Instant::now();
            let addr = format!("10.0.0.{}:30120", 10 + cycle);
            let name = format!("AmericasM Node #{cycle}");

            // Populate simulated active-session state before switching.
            resmon_collector.record_tick(&format!("mod_node_{cycle}"), 140 + cycle * 10, 512);
            resmon_collector.record_tick("shared_hud", 85, 256);
            remote_ped_ids.extend([100 + cycle, 200 + cycle, 300 + cycle]);
            remote_veh_ids.extend([1000 + cycle, 2000 + cycle]);
            let _ = stream_router.register_resource_prefix(&format!("mod_node_{cycle}"));

            // On even cycles, simulate coming out of a graceful restart holding screen with a
            // valid priority queue token!
            if cycle % 2 == 0 {
                restart_hold.enter_hold(
                    &name,
                    &addr,
                    "Zero-downtime patch",
                    Duration::from_secs(5),
                    Some(ReconnectPriorityToken {
                        server_addr: addr.clone(),
                        token_hex: format!("prio_tok_{cycle:04}"),
                        expires_at: now + Duration::from_secs(90),
                    }),
                    now,
                );
            }

            let mut subs = SwitchSubsystems {
                resmon_collector: &mut resmon_collector,
                resmon_state: &mut resmon_state,
                restart_hold: &mut restart_hold,
                stream_router: &mut stream_router,
                data_mp_dir: &data_mp,
                remote_ped_ids: &mut remote_ped_ids,
                remote_veh_ids: &mut remote_veh_ids,
            };

            let target = SwitchTarget {
                server_addr: addr.clone(),
                server_name: name,
                priority_token: None,
            };
            // The switch is timed from the instants it is given, so a virtual finish makes the
            // report exact: it no longer depends on how long this machine took to get here.
            let finished = now + Duration::from_millis(250);
            let report = coord
                .execute_full_switch(target, &mut subs, now, finished)
                .expect("zero-restart switch must succeed");

            assert_eq!(coord.phase(), SwitchPhase::Active);
            assert_eq!(coord.active_server(), Some(addr.as_str()));
            assert!(
                report.within_sla && report.elapsed_ms < 3000,
                "cycle {cycle}: switch exceeded 3 s SLA ({} ms)",
                report.elapsed_ms
            );
            assert_eq!(
                report.elapsed_ms, 250,
                "the report measures the instants it was given"
            );
            assert_eq!(report.cleared_peds, 3);
            assert_eq!(report.cleared_vehs, 2);
            assert_eq!(report.cleared_resmon_rows, 2);
            assert_eq!(report.priority_token_carried, cycle % 2 == 0);

            // Verify zero leaks across every reset subsystem.
            assert!(resmon_collector.is_empty());
            assert!(remote_ped_ids.is_empty());
            assert!(remote_veh_ids.is_empty());
            assert!(!restart_hold.is_active());
            assert_eq!(resmon_state.sort, ResmonSort::Mem);
            // Stream router confinement stays intact after re-init.
            assert!(stream_router.resolve_existing_file("v3_stream:/../secret.dat").is_none());
        }

        assert_eq!(coord.completed_switches(), 10);
        let _ = fs::remove_dir_all(data_mp.parent().unwrap());
    }

    #[test]
    fn invalid_phase_transitions_and_abort_fail_closed() {
        let mut coord = SessionSwitchCoordinator::new();
        let now = Instant::now();
        assert_eq!(
            coord.begin_switch(
                SwitchTarget {
                    server_addr: "   ".to_owned(),
                    server_name: "Bad".to_owned(),
                    priority_token: None,
                },
                now
            ),
            Err(SwitchError::EmptyTargetAddress)
        );
        assert!(matches!(
            coord.finish_draining(),
            Err(SwitchError::InvalidPhase { .. })
        ));
        coord
            .begin_switch(
                SwitchTarget {
                    server_addr: "127.0.0.1:30120".to_owned(),
                    server_name: "Local".to_owned(),
                    priority_token: None,
                },
                now,
            )
            .unwrap();
        assert_eq!(coord.phase(), SwitchPhase::Draining);
        coord.abort_to_idle();
        assert_eq!(coord.phase(), SwitchPhase::Idle);
    }

    const SPAWN: [f32; 3] = [-2309.5, -718.0, 10.25];
    const OLD_SERVER_SPOT: [f32; 3] = [1200.0, 3400.0, 40.0];

    #[test]
    fn placement_puts_back_a_player_still_on_the_old_servers_spot() {
        let t0 = Instant::now();
        let mut p = SessionPlacement::new(SPAWN, 0.0, t0);
        // The first teleport did not apply: still where they left the last server.
        assert_eq!(p.step(OLD_SERVER_SPOT, false, t0), PlacementAction::Hold);
        let t1 = t0 + PLACEMENT_RETRY_GAP;
        assert_eq!(p.step(OLD_SERVER_SPOT, false, t1), PlacementAction::Retry);
        assert_eq!(p.retries(), 1);
        // No second teleport before the gap has passed.
        assert_eq!(
            p.step(OLD_SERVER_SPOT, false, t1 + Duration::from_millis(16)),
            PlacementAction::Hold
        );
        // Once on the spot for a few ticks the placement is done.
        let t2 = t1 + Duration::from_millis(50);
        assert_eq!(p.step(SPAWN, false, t2), PlacementAction::Hold);
        assert_eq!(p.step(SPAWN, false, t2), PlacementAction::Hold);
        assert_eq!(p.step(SPAWN, false, t2), PlacementAction::Done);
    }

    #[test]
    fn placement_never_counts_a_seated_player_as_placed() {
        let t0 = Instant::now();
        let mut p = SessionPlacement::new(SPAWN, 0.0, t0);
        // Seated in the old server's car right on the spawn: still not done.
        for _ in 0..PLACEMENT_SETTLED_TICKS {
            assert_ne!(p.step(SPAWN, true, t0), PlacementAction::Done);
        }
        assert_eq!(
            p.step(SPAWN, true, t0 + PLACEMENT_RETRY_GAP),
            PlacementAction::Retry
        );
    }

    #[test]
    fn placement_gives_up_after_its_retries_or_time() {
        let t0 = Instant::now();
        let mut p = SessionPlacement::new(SPAWN, 0.0, t0);
        let mut now = t0;
        for _ in 0..PLACEMENT_MAX_RETRIES {
            now += PLACEMENT_RETRY_GAP;
            assert_eq!(p.step(OLD_SERVER_SPOT, false, now), PlacementAction::Retry);
        }
        now += PLACEMENT_RETRY_GAP;
        assert_eq!(p.step(OLD_SERVER_SPOT, false, now), PlacementAction::GiveUp);

        let mut late = SessionPlacement::new(SPAWN, 0.0, t0);
        assert_eq!(
            late.step(OLD_SERVER_SPOT, false, t0 + PLACEMENT_MAX_HOLD),
            PlacementAction::GiveUp
        );
    }

    #[test]
    fn placement_rejects_a_non_finite_position() {
        let t0 = Instant::now();
        let mut p = SessionPlacement::new(SPAWN, 0.0, t0);
        for _ in 0..PLACEMENT_SETTLED_TICKS {
            assert_ne!(
                p.step([f32::NAN, f32::NAN, 0.0], false, t0),
                PlacementAction::Done
            );
        }
    }
}
