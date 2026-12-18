//! The server's loading screen: a resource's `[nui].loadscreen` page, shown over the game from
//! when the client has the server's resources until the player is in the world.
//!
//! The overlay's own loading screen covers resolving, connecting, signing in and downloading.
//! Once the resources are in, a server page (if one is running) takes over the world and spawn
//! part; without one the overlay's plain screen stays. The page gets the client's progress as
//! `message` events, again when it changes and once a second, in two shapes:
//!
//! ```js
//! window.addEventListener("message", (e) => {
//!   // { type: "americasm:loading", stage: "resources" | "world" | "spawn" | "done",
//!   //   text, fraction (0..1), elapsed (seconds since the page opened), done }
//!   // { eventName: "loadProgress", loadFraction } (the shape common loading screens read)
//! });
//! ```
//!
//! It closes once the player is in the world. With `loadscreen_manual_shutdown = true` it stays
//! until a client script calls `ShutdownLoadingScreenNui()`, at most [`MANUAL_LONGEST`] more.

use std::time::{Duration, Instant};

use americasm_resources::NuiLayer;

/// How long the page stays after the player is in the world, so it can fade out.
pub(crate) const LINGER: Duration = Duration::from_millis(1000);
/// How long a manual-shutdown page may stay after the player is in the world.
pub(crate) const MANUAL_LONGEST: Duration = Duration::from_secs(120);
/// The longest the page stays up at all, so a broken join never leaves it over the game.
pub(crate) const LONGEST: Duration = Duration::from_secs(600);
/// Progress is sent again at least this often, so a page that loaded late misses nothing.
const RESEND: Duration = Duration::from_secs(1);

/// Where the join is, as the loading page sees it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Stage {
    /// Downloading and starting resources; the share of bytes in (0..1) if known.
    Resources(Option<f32>),
    /// The world is streaming in.
    World,
    /// The player is being placed.
    Spawn,
    /// The player is in the world.
    Done,
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::Resources(_) => "resources",
            Self::World => "world",
            Self::Spawn => "spawn",
            Self::Done => "done",
        }
    }

    fn text(self) -> &'static str {
        match self {
            Self::Resources(_) => "Downloading server resources",
            Self::World => "Loading the world",
            Self::Spawn => "Spawning",
            Self::Done => "Ready",
        }
    }

    /// Overall progress. The world gives no figure, so it creeps from 0.6 towards 0.9.
    fn fraction(self, in_stage: Duration) -> f32 {
        match self {
            Self::Resources(f) => 0.1 + 0.4 * f.unwrap_or(0.0).clamp(0.0, 1.0),
            Self::World => 0.6 + 0.3 * (1.0 - (-in_stage.as_secs_f32() / 20.0).exp()),
            Self::Spawn => 0.95,
            Self::Done => 1.0,
        }
    }
}

/// One server loading page, from mounting to closing.
pub(crate) struct LoadScreen {
    pub(crate) resource: String,
    /// The resource's own `[nui].page`, mounted once the loading page closes: both use the
    /// resource's one frame.
    pub(crate) page_after: Option<(String, NuiLayer)>,
    manual: bool,
    shut: bool,
    opened_at: Instant,
    stage: Option<(&'static str, Instant)>,
    in_world_at: Option<Instant>,
    last_sent: Option<(String, Instant)>,
}

/// The NUI layer of the loading page (above the HUD, chat and modal pages).
pub(crate) const LAYER: NuiLayer = NuiLayer::Loading;

impl LoadScreen {
    pub(crate) fn new(
        resource: &str,
        manual: bool,
        page_after: Option<(String, NuiLayer)>,
        now: Instant,
    ) -> Self {
        Self {
            resource: resource.to_owned(),
            page_after,
            manual,
            shut: false,
            opened_at: now,
            stage: None,
            in_world_at: None,
            last_sent: None,
        }
    }

    /// A script called `ShutdownLoadingScreenNui()`. The page still waits for the player to
    /// be in the world: closing earlier would show the world streaming in.
    pub(crate) fn shutdown(&mut self) {
        self.shut = true;
    }

    /// `SetManualShutdownLoadingScreenNui`: whether the page waits for a script's
    /// [`Self::shutdown`] once the player is in the world (still at most `MANUAL_LONGEST`).
    pub(crate) fn set_manual(&mut self, manual: bool) {
        self.manual = manual;
    }

    /// The messages to send now (`None` when nothing changed and the last send is recent).
    pub(crate) fn messages(&mut self, stage: Stage, now: Instant) -> Option<[String; 2]> {
        let name = stage.name();
        let since = match self.stage {
            Some((n, at)) if n == name => at,
            _ => {
                self.stage = Some((name, now));
                now
            }
        };
        let fraction = stage.fraction(now.saturating_duration_since(since));
        let state = format!("{name}:{:.2}", fraction);
        if let Some((last, at)) = &self.last_sent
            && *last == state
            && now.saturating_duration_since(*at) < RESEND
        {
            return None;
        }
        self.last_sent = Some((state, now));
        let elapsed = now.saturating_duration_since(self.opened_at).as_secs_f32();
        let done = stage == Stage::Done;
        Some([
            format!(
                "{{\"type\":\"americasm:loading\",\"stage\":\"{name}\",\"text\":\"{}\",\"fraction\":{fraction:.3},\"elapsed\":{elapsed:.1},\"done\":{done}}}",
                stage.text()
            ),
            format!("{{\"eventName\":\"loadProgress\",\"loadFraction\":{fraction:.3}}}"),
        ])
    }

    /// Whether the page should close now.
    pub(crate) fn should_close(&mut self, in_world: bool, now: Instant) -> bool {
        if now.saturating_duration_since(self.opened_at) >= LONGEST {
            return true;
        }
        if !in_world {
            return false;
        }
        let since = *self.in_world_at.get_or_insert(now);
        let in_world_for = now.saturating_duration_since(since);
        if self.manual && !self.shut {
            return in_world_for >= MANUAL_LONGEST;
        }
        in_world_for >= LINGER
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_is_sent_on_change_and_once_a_second() {
        let t0 = Instant::now();
        let mut ls = LoadScreen::new("load", false, None, t0);
        let [first, compat] = ls.messages(Stage::Resources(Some(0.5)), t0).unwrap();
        assert!(first.contains("\"stage\":\"resources\""), "{first}");
        assert!(first.contains("\"fraction\":0.300"), "{first}");
        assert_eq!(compat, "{\"eventName\":\"loadProgress\",\"loadFraction\":0.300}");
        assert!(ls.messages(Stage::Resources(Some(0.5)), t0 + Duration::from_millis(200)).is_none());
        assert!(ls.messages(Stage::Resources(Some(0.5)), t0 + Duration::from_millis(1100)).is_some());
        assert!(ls.messages(Stage::Resources(Some(0.9)), t0 + Duration::from_millis(1200)).is_some());
        let [world, _] = ls.messages(Stage::World, t0 + Duration::from_secs(2)).unwrap();
        assert!(world.contains("\"fraction\":0.600") && world.contains("\"done\":false"), "{world}");
        // The world creeps forward while it streams, without reaching the spawn's share.
        let [later, _] = ls.messages(Stage::World, t0 + Duration::from_secs(60)).unwrap();
        assert!(later.contains("\"fraction\":0.88"), "{later}");
        let [done, _] = ls.messages(Stage::Done, t0 + Duration::from_secs(61)).unwrap();
        assert!(done.contains("\"done\":true") && done.contains("\"fraction\":1.000"), "{done}");
    }

    #[test]
    fn page_closes_after_the_player_is_in_the_world() {
        let t0 = Instant::now();
        let mut ls = LoadScreen::new("load", false, None, t0);
        assert!(!ls.should_close(false, t0 + Duration::from_secs(30)));
        assert!(!ls.should_close(true, t0 + Duration::from_secs(31)));
        assert!(ls.should_close(true, t0 + Duration::from_secs(31) + LINGER));
    }

    #[test]
    fn manual_page_waits_for_the_script_but_not_forever() {
        let t0 = Instant::now();
        let mut ls = LoadScreen::new("load", true, None, t0);
        // A shutdown before the player is in the world waits for it.
        ls.shutdown();
        assert!(!ls.should_close(false, t0 + Duration::from_secs(5)));
        assert!(!ls.should_close(true, t0 + Duration::from_secs(6)));
        assert!(ls.should_close(true, t0 + Duration::from_secs(6) + LINGER));

        let mut never = LoadScreen::new("load", true, None, t0);
        assert!(!never.should_close(true, t0 + Duration::from_secs(10)));
        assert!(!never.should_close(true, t0 + Duration::from_secs(60)));
        assert!(never.should_close(true, t0 + Duration::from_secs(10) + MANUAL_LONGEST));
    }

    #[test]
    fn a_script_can_switch_manual_shutdown_on_and_off() {
        let t0 = Instant::now();
        let mut ls = LoadScreen::new("load", false, None, t0);
        ls.set_manual(true);
        assert!(!ls.should_close(true, t0 + Duration::from_secs(1)));
        assert!(!ls.should_close(true, t0 + Duration::from_secs(1) + LINGER));
        ls.set_manual(false);
        assert!(ls.should_close(true, t0 + Duration::from_secs(1) + LINGER));
    }

    #[test]
    fn a_join_that_never_finishes_does_not_leave_the_page_up() {
        let t0 = Instant::now();
        let mut ls = LoadScreen::new("load", true, None, t0);
        assert!(!ls.should_close(false, t0 + LONGEST - Duration::from_secs(1)));
        assert!(ls.should_close(false, t0 + LONGEST));
    }
}
