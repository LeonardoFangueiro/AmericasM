//! Graceful Server-Restart Holding Screen (`restart_hold.rs`).
//!
//! When an authoritative server announces an imminent restart, clients transition into a crisp
//! dark-glass holding screen rather than kicking players back to desktop or losing their queue
//! slot:
//! - Tracks the countdown timer, human-readable restart reason, and optional
//!   [`ReconnectPriorityToken`] preserving the player's priority reconnect slot.
//! - Emits [`RestartHoldAction::TriggerAutoReconnect`] cleanly when the countdown expires (unless
//!   cancelled by the player via `ESC`).
//! - Renders a responsive centered overlay card onto [`OverlayCanvas`] across 1080p, 1440p, and
//!   4K viewports with zero pixel writes when inactive.

use std::time::{Duration, Instant};

use crate::overlay_ui::{OverlayCanvas, OverlayFont, PixelRect};

/// Default fallback countdown duration when a server omits an explicit restart ETA.
pub const DEFAULT_RESTART_HOLD_DURATION: Duration = Duration::from_secs(15);

/// Maximum bounded restart countdown accepted from a server announcement (`10 minutes`).
pub const MAX_RESTART_HOLD_DURATION: Duration = Duration::from_secs(600);

// Dark-glass holding-screen palette (RGBA8, matching AmericasM industrial design).
pub const COL_HOLD_SCRIM: [u8; 4] = [8, 12, 18, 186];
pub const COL_HOLD_CARD_BG: [u8; 4] = [18, 27, 38, 244];
pub const COL_HOLD_CARD_HEADER: [u8; 4] = [24, 36, 50, 250];
pub const COL_HOLD_BORDER: [u8; 4] = [60, 80, 102, 255];
pub const COL_HOLD_ACCENT: [u8; 4] = [104, 168, 41, 255];
pub const COL_HOLD_BADGE_BG: [u8; 4] = [30, 52, 26, 255];
pub const COL_HOLD_TRACK: [u8; 4] = [34, 48, 64, 255];
pub const COL_HOLD_TEXT: [u8; 4] = [236, 242, 248, 255];
pub const COL_HOLD_MUTED: [u8; 4] = [152, 170, 190, 255];
pub const COL_HOLD_CANCELLED: [u8; 4] = [232, 168, 56, 255];

/// Time-limited priority reconnect token issued by a restarting server so returning players
/// bypass the public queue when the server comes back online.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReconnectPriorityToken {
    pub server_addr: String,
    pub token_hex: String,
    pub expires_at: Instant,
}

impl ReconnectPriorityToken {
    /// Returns `true` if this token is non-empty and still valid at `now`.
    pub fn is_valid_at(&self, now: Instant) -> bool {
        !self.server_addr.is_empty() && !self.token_hex.is_empty() && now < self.expires_at
    }
}

/// Active phase of the graceful restart holding screen.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum RestartHoldPhase {
    #[default]
    Inactive,
    Holding {
        server_name: String,
        server_addr: String,
        reason: String,
        total_duration: Duration,
        started_at: Instant,
        priority_token: Option<ReconnectPriorityToken>,
        cancelled: bool,
    },
    ReadyToReconnect {
        server_addr: String,
        priority_token: Option<ReconnectPriorityToken>,
    },
}

/// Action emitted by [`RestartHoldState::tick`] when an auto-reconnect transition fires.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RestartHoldAction {
    None,
    TriggerAutoReconnect {
        server_addr: String,
        priority_token: Option<ReconnectPriorityToken>,
    },
}

/// State machine driving the graceful server-restart holding screen.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RestartHoldState {
    phase: RestartHoldPhase,
}

impl RestartHoldState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enters the holding screen for an announced server restart.
    pub fn enter_hold(
        &mut self,
        server_name: impl Into<String>,
        server_addr: impl Into<String>,
        reason: impl Into<String>,
        countdown: Duration,
        priority_token: Option<ReconnectPriorityToken>,
        now: Instant,
    ) {
        let clamped = if countdown.is_zero() {
            DEFAULT_RESTART_HOLD_DURATION
        } else {
            countdown.min(MAX_RESTART_HOLD_DURATION)
        };
        let reason_str = reason.into();
        let reason_clean = if reason_str.trim().is_empty() {
            "Scheduled server restart".to_owned()
        } else {
            reason_str
        };
        self.phase = RestartHoldPhase::Holding {
            server_name: server_name.into(),
            server_addr: server_addr.into(),
            reason: reason_clean,
            total_duration: clamped,
            started_at: now,
            priority_token,
            cancelled: false,
        };
    }

    /// Returns `true` whenever the holding screen overlay should be rendered.
    pub fn is_active(&self) -> bool {
        !matches!(self.phase, RestartHoldPhase::Inactive)
    }

    /// Returns the current phase.
    pub fn phase(&self) -> &RestartHoldPhase {
        &self.phase
    }

    /// Returns the currently preserved priority token, if any.
    pub fn priority_token(&self) -> Option<&ReconnectPriorityToken> {
        match &self.phase {
            RestartHoldPhase::Holding { priority_token, .. }
            | RestartHoldPhase::ReadyToReconnect { priority_token, .. } => priority_token.as_ref(),
            RestartHoldPhase::Inactive => None,
        }
    }

    /// Consumes and returns the preserved [`ReconnectPriorityToken`] when handing off to a
    /// reconnect / server-switch flow.
    pub fn take_priority_token(&mut self) -> Option<ReconnectPriorityToken> {
        match &mut self.phase {
            RestartHoldPhase::Holding { priority_token, .. }
            | RestartHoldPhase::ReadyToReconnect { priority_token, .. } => priority_token.take(),
            RestartHoldPhase::Inactive => None,
        }
    }

    /// Remaining countdown duration at `now` (`Duration::ZERO` once expired or inactive).
    pub fn remaining(&self, now: Instant) -> Duration {
        match &self.phase {
            RestartHoldPhase::Holding {
                total_duration,
                started_at,
                ..
            } => {
                let elapsed = now.saturating_duration_since(*started_at);
                total_duration.saturating_sub(elapsed)
            }
            RestartHoldPhase::Inactive | RestartHoldPhase::ReadyToReconnect { .. } => Duration::ZERO,
        }
    }

    /// Completion progress in `0.0..=1.0` for the countdown bar.
    pub fn progress_fraction(&self, now: Instant) -> f32 {
        match &self.phase {
            RestartHoldPhase::Holding {
                total_duration,
                started_at,
                ..
            } => {
                let total_ms = total_duration.as_millis().max(1) as f32;
                let elapsed_ms = now.saturating_duration_since(*started_at).as_millis() as f32;
                (elapsed_ms / total_ms).clamp(0.0, 1.0)
            }
            RestartHoldPhase::ReadyToReconnect { .. } => 1.0,
            RestartHoldPhase::Inactive => 0.0,
        }
    }

    /// Cancels automatic reconnection (e.g. player pressed `ESC`) while keeping any valid
    /// priority token available if the user reconnects manually before expiry.
    pub fn cancel_auto_reconnect(&mut self) -> bool {
        if let RestartHoldPhase::Holding { cancelled, .. } = &mut self.phase {
            let was_armed = !*cancelled;
            *cancelled = true;
            return was_armed;
        }
        false
    }

    /// Clears the holding screen completely back to [`RestartHoldPhase::Inactive`].
    pub fn clear(&mut self) {
        self.phase = RestartHoldPhase::Inactive;
    }

    /// Advances the countdown at `now`, emitting [`RestartHoldAction::TriggerAutoReconnect`]
    /// exactly once when the timer reaches zero and auto-reconnect was not cancelled.
    pub fn tick(&mut self, now: Instant) -> RestartHoldAction {
        let should_fire = match &self.phase {
            RestartHoldPhase::Holding {
                total_duration,
                started_at,
                cancelled,
                ..
            } => !*cancelled && now.saturating_duration_since(*started_at) >= *total_duration,
            RestartHoldPhase::Inactive | RestartHoldPhase::ReadyToReconnect { .. } => false,
        };
        if !should_fire {
            return RestartHoldAction::None;
        }

        let prev = std::mem::take(&mut self.phase);
        if let RestartHoldPhase::Holding {
            server_addr,
            priority_token,
            ..
        } = prev
        {
            let valid_token = priority_token.filter(|tok| tok.is_valid_at(now));
            self.phase = RestartHoldPhase::ReadyToReconnect {
                server_addr: server_addr.clone(),
                priority_token: valid_token.clone(),
            };
            RestartHoldAction::TriggerAutoReconnect {
                server_addr,
                priority_token: valid_token,
            }
        } else {
            RestartHoldAction::None
        }
    }

    /// Compact integer summary for UI fingerprint invalidation (remaining whole seconds + flags).
    pub fn fingerprint_key(&self, now: Instant) -> (u8, u64, bool, bool) {
        match &self.phase {
            RestartHoldPhase::Inactive => (0, 0, false, false),
            RestartHoldPhase::Holding {
                priority_token,
                cancelled,
                ..
            } => (
                1,
                self.remaining(now).as_secs(),
                priority_token.as_ref().is_some_and(|t| t.is_valid_at(now)),
                *cancelled,
            ),
            RestartHoldPhase::ReadyToReconnect { priority_token, .. } => (
                2,
                0,
                priority_token.as_ref().is_some_and(|t| t.is_valid_at(now)),
                false,
            ),
        }
    }
}

/// Formats the display server-identity and reason lines for the restart holding screen,
/// applying Streamer-Mode redaction whenever `streamer` is provided and active.
pub fn format_restart_hold_display_lines(
    state: &RestartHoldState,
    streamer: Option<&crate::streamer_mode::StreamerModeController>,
) -> Option<(String, String)> {
    match state.phase() {
        RestartHoldPhase::Holding {
            server_name,
            server_addr,
            reason,
            ..
        } => {
            let addr_disp = streamer.map_or(std::borrow::Cow::Borrowed(server_addr.as_str()), |s| {
                s.redact_server_endpoint(server_addr)
            });
            let name_disp = streamer.map_or(std::borrow::Cow::Borrowed(server_name.as_str()), |s| {
                s.redact_server_name(server_name, server_addr)
            });
            let reason_disp = streamer.map_or(std::borrow::Cow::Borrowed(reason.as_str()), |s| {
                s.redact_freeform_text(reason)
            });
            let label = if server_name.is_empty() {
                addr_disp.into_owned()
            } else {
                format!("{name_disp}  ({addr_disp})")
            };
            Some((label, reason_disp.into_owned()))
        }
        RestartHoldPhase::ReadyToReconnect { server_addr, .. } => {
            let addr_disp = streamer.map_or(std::borrow::Cow::Borrowed(server_addr.as_str()), |s| {
                s.redact_server_endpoint(server_addr)
            });
            Some((
                addr_disp.into_owned(),
                "The server should be back by now. Reconnecting...".to_owned(),
            ))
        }
        RestartHoldPhase::Inactive => None,
    }
}

/// Renders the dark-glass centered server-restart holding screen onto `canvas`.
///
/// Returns `None` immediately (zero pixels touched) when `state` is inactive or the canvas is
/// smaller than `360x240`.
pub fn draw_restart_hold_screen(
    canvas: &mut OverlayCanvas,
    state: &RestartHoldState,
    now: Instant,
) -> Option<PixelRect> {
    draw_restart_hold_screen_with_privacy(canvas, state, None, now)
}

/// Privacy-aware variant of [`draw_restart_hold_screen`] that redacts server endpoints,
/// hostnames, and invite links whenever Streamer Mode is active.
pub fn draw_restart_hold_screen_with_privacy(
    canvas: &mut OverlayCanvas,
    state: &RestartHoldState,
    streamer: Option<&crate::streamer_mode::StreamerModeController>,
    now: Instant,
) -> Option<PixelRect> {
    if !state.is_active() || canvas.width < 360 || canvas.height < 240 {
        return None;
    }

    let cw = canvas.width as i32;
    let ch = canvas.height as i32;

    // Responsive card sizing scaled cleanly across 1080p, 1440p, and 4K.
    let scale = (ch as f32 / 1080.0).clamp(0.85, 2.0);
    let card_w = ((560.0 * scale).round() as i32).min(cw - 48);
    let card_h = ((260.0 * scale).round() as i32).min(ch - 48);
    let x0 = (cw - card_w) / 2;
    let y0 = (ch - card_h) / 2;
    let pad = (22.0 * scale).round() as i32;
    let header_h = (50.0 * scale).round() as i32;

    // Full-viewport translucent dark-glass scrim + centered card + crisp AmericasM green stripe.
    canvas.fill_rect(0, 0, cw, ch, COL_HOLD_SCRIM);
    canvas.fill_rect(x0, y0, card_w, card_h, COL_HOLD_CARD_BG);
    canvas.fill_rect(x0, y0, card_w, header_h, COL_HOLD_CARD_HEADER);
    canvas.fill_rect(x0, y0, card_w, (4.0 * scale).round().max(3.0) as i32, COL_HOLD_ACCENT);
    canvas.stroke_rect(x0, y0, card_w, card_h, 1, COL_HOLD_BORDER);

    let title_px = (18.0 * scale).round().clamp(14.0, 34.0) as u16;
    let body_px = (14.0 * scale).round().clamp(11.0, 26.0) as u16;
    let small_px = (12.0 * scale).round().clamp(10.0, 22.0) as u16;

    let (server_line, reason_line) = format_restart_hold_display_lines(state, streamer)?;
    let (title, status_line, has_valid_token, cancelled, progress) =
        match state.phase() {
            RestartHoldPhase::Holding {
                priority_token,
                cancelled,
                ..
            } => {
                let rem_secs = state.remaining(now).as_secs();
                let status = if *cancelled {
                    "Auto-reconnect cancelled. Use F8 or the server browser to rejoin".to_owned()
                } else {
                    format!("Reconnecting automatically in {rem_secs}s...")
                };
                (
                    "SERVER RESTARTING",
                    status,
                    priority_token.as_ref().is_some_and(|t| t.is_valid_at(now)),
                    *cancelled,
                    state.progress_fraction(now),
                )
            }
            RestartHoldPhase::ReadyToReconnect {
                priority_token, ..
            } => (
                "RECONNECTING TO SERVER",
                "Connecting now...".to_owned(),
                priority_token.as_ref().is_some_and(|t| t.is_valid_at(now)),
                false,
                1.0,
            ),
            RestartHoldPhase::Inactive => return None,
        };

    // Header title.
    canvas.draw_text_clipped(
        x0 + pad,
        y0 + (15.0 * scale).round() as i32,
        card_w - pad * 2,
        title,
        OverlayFont::Outfit,
        title_px,
        700,
        COL_HOLD_TEXT,
    );

    // Server name & restart reason.
    let body_y = y0 + header_h + (16.0 * scale).round() as i32;
    canvas.draw_text_clipped(
        x0 + pad,
        body_y,
        card_w - pad * 2,
        &server_line,
        OverlayFont::SegoeUi,
        body_px,
        600,
        COL_HOLD_TEXT,
    );
    canvas.draw_text_clipped(
        x0 + pad,
        body_y + (26.0 * scale).round() as i32,
        card_w - pad * 2,
        &reason_line,
        OverlayFont::SegoeUi,
        small_px,
        400,
        COL_HOLD_MUTED,
    );

    // Optional priority-queue badge.
    let bar_y = body_y + (64.0 * scale).round() as i32;
    if has_valid_token {
        let badge_h = (22.0 * scale).round() as i32;
        let badge_w = ((210.0 * scale).round() as i32).min(card_w - pad * 2);
        let badge_y = body_y + (48.0 * scale).round() as i32;
        canvas.fill_rect(x0 + pad, badge_y, badge_w, badge_h, COL_HOLD_BADGE_BG);
        canvas.stroke_rect(x0 + pad, badge_y, badge_w, badge_h, 1, COL_HOLD_ACCENT);
        canvas.draw_text_clipped(
            x0 + pad + 8,
            badge_y + (4.0 * scale).round() as i32,
            badge_w - 16,
            "PRIORITY QUEUE RESERVED",
            OverlayFont::Consolas,
            small_px.saturating_sub(1).max(10),
            700,
            COL_HOLD_ACCENT,
        );
    }

    // Countdown progress bar.
    let progress_y = if has_valid_token {
        bar_y + (22.0 * scale).round() as i32
    } else {
        bar_y
    };
    let bar_w = card_w - pad * 2;
    let bar_h = (10.0 * scale).round().max(8.0) as i32;
    canvas.fill_rect(x0 + pad, progress_y, bar_w, bar_h, COL_HOLD_TRACK);
    let fill_w = ((bar_w as f32) * progress).round().clamp(0.0, bar_w as f32) as i32;
    if fill_w > 0 {
        let fill_col = if cancelled {
            COL_HOLD_CANCELLED
        } else {
            COL_HOLD_ACCENT
        };
        canvas.fill_rect(x0 + pad, progress_y, fill_w, bar_h, fill_col);
    }

    // Status line + cancel hint.
    let status_y = progress_y + bar_h + (14.0 * scale).round() as i32;
    canvas.draw_text_clipped(
        x0 + pad,
        status_y,
        bar_w,
        &status_line,
        OverlayFont::Consolas,
        small_px,
        600,
        if cancelled {
            COL_HOLD_CANCELLED
        } else {
            COL_HOLD_TEXT
        },
    );
    if !cancelled && matches!(state.phase(), RestartHoldPhase::Holding { .. }) {
        canvas.draw_text_clipped(
            x0 + pad,
            y0 + card_h - (26.0 * scale).round() as i32,
            bar_w,
            "Press ESC to cancel auto-reconnect",
            OverlayFont::SegoeUi,
            small_px.saturating_sub(1).max(10),
            400,
            COL_HOLD_MUTED,
        );
    }

    PixelRect::new(
        x0 as u32,
        y0 as u32,
        (x0 + card_w) as u32,
        (y0 + card_h) as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_hold_countdown_preserves_priority_token_and_triggers_auto_reconnect() {
        let t0 = Instant::now();
        let token = ReconnectPriorityToken {
            server_addr: "127.0.0.1:30120".to_owned(),
            token_hex: "a1b2c3d4e5f6".to_owned(),
            expires_at: t0 + Duration::from_secs(120),
        };
        let mut hold = RestartHoldState::new();
        assert!(!hold.is_active());

        hold.enter_hold(
            "Vice City RP",
            "127.0.0.1:30120",
            "Daily vehicle physics update",
            Duration::from_secs(10),
            Some(token.clone()),
            t0,
        );
        assert!(hold.is_active());
        assert_eq!(hold.remaining(t0 + Duration::from_secs(4)), Duration::from_secs(6));
        assert!((hold.progress_fraction(t0 + Duration::from_secs(5)) - 0.5).abs() < 0.01);
        assert_eq!(hold.tick(t0 + Duration::from_secs(9)), RestartHoldAction::None);

        // Reaching 10s triggers auto-reconnect exactly once with priority token intact.
        let action = hold.tick(t0 + Duration::from_secs(10));
        assert_eq!(
            action,
            RestartHoldAction::TriggerAutoReconnect {
                server_addr: "127.0.0.1:30120".to_owned(),
                priority_token: Some(token),
            }
        );
        // Subsequent ticks do not re-fire.
        assert_eq!(
            hold.tick(t0 + Duration::from_secs(11)),
            RestartHoldAction::None
        );
    }

    #[test]
    fn restart_hold_cancel_prevents_auto_reconnect() {
        let t0 = Instant::now();
        let mut hold = RestartHoldState::new();
        hold.enter_hold(
            "Test Server",
            "10.0.0.5:30120",
            "Maintenance",
            Duration::from_secs(5),
            None,
            t0,
        );
        assert!(hold.cancel_auto_reconnect());
        assert!(!hold.cancel_auto_reconnect());
        assert_eq!(
            hold.tick(t0 + Duration::from_secs(10)),
            RestartHoldAction::None
        );
        hold.clear();
        assert!(!hold.is_active());
    }

    #[test]
    fn draw_restart_hold_screen_skips_when_inactive_and_scales_across_1080p_1440p_4k() {
        let t0 = Instant::now();
        let mut idle_canvas = OverlayCanvas::new(1920, 1080);
        let idle = RestartHoldState::new();
        assert_eq!(draw_restart_hold_screen(&mut idle_canvas, &idle, t0), None);
        assert!(idle_canvas.pixels.iter().all(|&b| b == 0));

        let mut active = RestartHoldState::new();
        active.enter_hold(
            "AmericasM Official RP",
            "play.americasm.net:30120",
            "Hotfix rollout",
            Duration::from_secs(20),
            Some(ReconnectPriorityToken {
                server_addr: "play.americasm.net:30120".to_owned(),
                token_hex: "deadbeef01234567".to_owned(),
                expires_at: t0 + Duration::from_secs(180),
            }),
            t0,
        );

        let mut prev_w = 0u32;
        for (w, h) in [(1920u32, 1080u32), (2560, 1440), (3840, 2160)] {
            let mut canvas = OverlayCanvas::new(w, h);
            let rect = draw_restart_hold_screen(&mut canvas, &active, t0 + Duration::from_secs(5))
                .expect("active hold screen must return card rect");
            assert!(rect.x1 <= w && rect.y1 <= h);
            assert!(
                rect.width() > prev_w,
                "card width should scale upward with resolution ({w}x{h})"
            );
            prev_w = rect.width();

            // Verify brand green accent stripe / priority badge pixels rendered.
            assert!(
                canvas.pixels.chunks_exact(4).any(|px| px == COL_HOLD_ACCENT),
                "missing AmericasM green accent pixels at {w}x{h}"
            );
        }
    }

    #[test]
    fn streamer_mode_redacts_server_endpoint_and_reason_on_restart_hold() {
        let t0 = Instant::now();
        let mut hold = RestartHoldState::new();
        hold.enter_hold(
            "Secret Dev Node",
            "198.51.100.42:30120",
            "Maintenance — join discord.gg/secretinvite or 198.51.100.42:30120",
            Duration::from_secs(15),
            None,
            t0,
        );

        let mut sm = crate::streamer_mode::StreamerModeController::default();
        sm.set_enabled(true);

        let (server_line, reason_line) =
            format_restart_hold_display_lines(&hold, Some(&sm)).expect("display lines");
        assert!(
            !server_line.contains("198.51.100.42"),
            "Streamer Mode leaked raw IP in server line: {server_line}"
        );
        assert!(
            !reason_line.contains("198.51.100.42") && !reason_line.contains("secretinvite"),
            "Streamer Mode leaked IP/invite in reason line: {reason_line}"
        );

        let mut canvas = OverlayCanvas::new(1280, 720);
        assert!(draw_restart_hold_screen_with_privacy(&mut canvas, &hold, Some(&sm), t0).is_some());
    }
}
