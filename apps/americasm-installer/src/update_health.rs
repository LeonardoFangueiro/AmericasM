//! Remembers when the update check last worked, so a player whose checks keep failing is told.
//!
//! A failed check falls back to the installed version (on purpose: offline play must work), but
//! then nothing says that updates, security fixes included, have not been checked for weeks. This
//! keeps two times in `<appdata>\update-check.txt`: the last successful check, and since when the
//! checks have been failing in a row. After [`STALE_AFTER_DAYS`] days of failures a notice is shown.

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};

use crate::AppDataLayout;

/// File name under the AmericasM app-data folder.
pub const UPDATE_CHECK_FILENAME: &str = "update-check.txt";

/// Days of failing checks after which the player is told.
pub const STALE_AFTER_DAYS: u64 = 7;

const DAY_SECS: u64 = 24 * 3600;

/// What is remembered about the update checks.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UpdateCheckRecord {
    /// Unix time of the last check that worked (0 = never recorded).
    pub last_success_unix: u64,
    /// Unix time of the first failure of the current run of failures (0 = not failing).
    pub failing_since_unix: u64,
}

impl UpdateCheckRecord {
    /// Parses the file text; anything unreadable counts as nothing recorded.
    pub fn parse(text: &str) -> Self {
        let mut rec = Self::default();
        for line in text.lines().take(16) {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim().parse::<u64>().unwrap_or(0);
            match key.trim() {
                "last-success" => rec.last_success_unix = value,
                "failing-since" => rec.failing_since_unix = value,
                _ => {}
            }
        }
        rec
    }

    pub fn to_text(self) -> String {
        format!(
            "last-success: {}\nfailing-since: {}\n",
            self.last_success_unix, self.failing_since_unix
        )
    }

    /// A check worked at `now`.
    pub fn with_success(self, now: u64) -> Self {
        Self {
            last_success_unix: now,
            failing_since_unix: 0,
        }
    }

    /// A check failed at `now`; the start of a run of failures is kept, unless it lies in the
    /// future (the clock was wrong then), which would keep the notice off until time caught up.
    pub fn with_failure(self, now: u64) -> Self {
        Self {
            failing_since_unix: if self.failing_since_unix == 0 || self.failing_since_unix > now {
                now
            } else {
                self.failing_since_unix
            },
            ..self
        }
    }

    /// The notice to show at `now`, once the checks have failed for [`STALE_AFTER_DAYS`] days.
    pub fn stale_notice(self, now: u64) -> Option<String> {
        if self.failing_since_unix == 0 || self.failing_since_unix > now {
            return None;
        }
        let failing_days = (now - self.failing_since_unix) / DAY_SECS;
        if failing_days < STALE_AFTER_DAYS {
            return None;
        }
        let last = if self.last_success_unix == 0 || self.last_success_unix > now {
            "No check has worked on this PC yet".to_owned()
        } else {
            format!(
                "The last check that worked was {} days ago",
                (now - self.last_success_unix) / DAY_SECS
            )
        };
        Some(format!(
            "Updates have not been checked for {failing_days} days. {last}. You may be missing \
             fixes: check your internet connection or firewall."
        ))
    }
}

/// `<appdata>\update-check.txt`.
pub fn update_check_path() -> Option<PathBuf> {
    AppDataLayout::resolve().map(|l| l.root.join(UPDATE_CHECK_FILENAME))
}

/// Reads the record at `path` (nothing recorded when it is missing or unreadable).
pub fn load(path: &Path) -> UpdateCheckRecord {
    fs::read_to_string(path)
        .map(|t| UpdateCheckRecord::parse(&t))
        .unwrap_or_default()
}

/// Records the outcome of a check made at `now`; best effort, never an error for the caller.
pub fn note_check_result(path: &Path, worked: bool, now: u64) {
    let rec = load(path);
    let next = if worked {
        rec.with_success(now)
    } else {
        rec.with_failure(now)
    };
    if next == rec && path.is_file() {
        return;
    }
    if crate::guard_installer_safe_output_path(path).is_ok() {
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let _ = crate::atomic_write(path, next.to_text().as_bytes());
    }
}

/// Whether a failed run of the updater still means the check itself worked: an update that was
/// downloaded fine but could not be installed is not a failure to check. An update stopped by an
/// unresolved interrupted update never reached the network, so it says nothing either way.
pub fn error_means_check_worked(err: &crate::InstallerError) -> bool {
    matches!(err, crate::InstallerError::UpdateApply(_))
}

/// Records the outcome of an updater run made at `now` (used by every caller of the updater, so a
/// check that worked in Setup clears a run of failures too).
pub fn note_update_outcome<T>(path: &Path, outcome: &Result<T, crate::InstallerError>, now: u64) {
    let worked = match outcome {
        Ok(_) => true,
        Err(err) => error_means_check_worked(err),
    };
    note_check_result(path, worked, now);
}

/// The stale-updates notice for the record at `path`, if one is due at `now`.
pub fn notice_at(path: &Path, now: u64) -> Option<String> {
    load(path).stale_notice(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: u64 = DAY_SECS;
    const T0: u64 = 1_800_000_000;

    #[test]
    fn a_notice_appears_only_after_a_week_of_failures() {
        let ok = UpdateCheckRecord::default().with_success(T0);
        assert_eq!(ok.stale_notice(T0 + 30 * D), None, "no failures, no notice");

        let failing = ok.with_failure(T0 + 2 * D);
        assert_eq!(failing.stale_notice(T0 + 2 * D), None);
        assert_eq!(failing.stale_notice(T0 + 2 * D + 6 * D), None);
        let notice = failing
            .stale_notice(T0 + 2 * D + 7 * D)
            .expect("a week of failures");
        assert!(notice.contains("7 days"), "{notice}");
        assert!(
            notice.contains("9 days ago"),
            "last success is named: {notice}"
        );

        // Never recorded a success: says so.
        let never = UpdateCheckRecord::default().with_failure(T0);
        assert!(
            never
                .stale_notice(T0 + 8 * D)
                .unwrap()
                .contains("No check has worked")
        );
    }

    #[test]
    fn a_run_of_failures_keeps_its_start_and_one_success_clears_it() {
        let rec = UpdateCheckRecord::default()
            .with_failure(T0)
            .with_failure(T0 + 3 * D)
            .with_failure(T0 + 9 * D);
        assert_eq!(rec.failing_since_unix, T0);
        assert!(rec.stale_notice(T0 + 9 * D).is_some());
        let healed = rec.with_success(T0 + 10 * D);
        assert_eq!(healed.failing_since_unix, 0);
        assert_eq!(healed.stale_notice(T0 + 40 * D), None);
    }

    #[test]
    fn a_setup_run_that_checked_fine_clears_the_failures() {
        use crate::InstallerError;
        let dir = std::env::temp_dir().join(format!("americasm-uh-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(UPDATE_CHECK_FILENAME);

        note_check_result(&path, false, T0);
        let offline: Result<(), InstallerError> = Err(InstallerError::Manifest("offline".into()));
        note_update_outcome(&path, &offline, T0 + 8 * D);
        assert!(notice_at(&path, T0 + 8 * D).is_some(), "still failing");

        // Installing failed after a good check: the check worked.
        let apply: Result<(), InstallerError> = Err(InstallerError::UpdateApply("busy".into()));
        note_update_outcome(&path, &apply, T0 + 9 * D);
        assert_eq!(notice_at(&path, T0 + 9 * D), None);

        note_check_result(&path, false, T0 + 10 * D);
        let ok: Result<Option<()>, InstallerError> = Ok(None);
        note_update_outcome(&path, &ok, T0 + 20 * D);
        assert_eq!(load(&path).failing_since_unix, 0);
        assert_eq!(load(&path).last_success_unix, T0 + 20 * D);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_record_round_trips_and_junk_reads_as_nothing() {
        let rec = UpdateCheckRecord {
            last_success_unix: 5,
            failing_since_unix: 9,
        };
        assert_eq!(UpdateCheckRecord::parse(&rec.to_text()), rec);
        assert_eq!(
            UpdateCheckRecord::parse("garbage\n\u{0}\nfailing-since: x"),
            UpdateCheckRecord::default()
        );
        // A clock set back does not produce a notice or a negative age.
        let future = UpdateCheckRecord {
            last_success_unix: 0,
            failing_since_unix: T0 + 100 * D,
        };
        assert_eq!(future.stale_notice(T0), None);
    }

    #[test]
    fn a_blocked_update_before_any_network_is_not_a_working_check() {
        // A damaged journal makes the updater stop before it contacts anything.
        let dir = std::env::temp_dir().join(format!("americasm-uh-jr-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(crate::UPDATE_JOURNAL_FILENAME), b"not a journal\n").unwrap();
        let err = crate::updater::perform_signed_github_update(&dir, &"0".repeat(64), None, false)
            .expect_err("the journal blocks the update");
        assert!(err.to_string().contains("interrupted update"), "{err}");
        assert!(!error_means_check_worked(&err), "{err:?}");

        let path = dir.join(UPDATE_CHECK_FILENAME);
        note_check_result(&path, false, T0);
        let outcome: Result<Option<()>, crate::InstallerError> = Err(err);
        note_update_outcome(&path, &outcome, T0 + 8 * D);
        assert!(
            notice_at(&path, T0 + 8 * D).is_some(),
            "a stuck journal must not hide a week of failures"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failing_since_in_the_future_is_replaced_by_the_current_time() {
        // The clock was wrong when the first failure was stored.
        let rec = UpdateCheckRecord {
            last_success_unix: T0,
            failing_since_unix: T0 + 400 * D,
        };
        let next = rec.with_failure(T0 + 10 * D);
        assert_eq!(next.failing_since_unix, T0 + 10 * D);
        assert_eq!(next.last_success_unix, T0);
        assert!(next.stale_notice(T0 + 10 * D + 7 * D).is_some());
        // A start in the past is still kept.
        let past = UpdateCheckRecord {
            last_success_unix: T0,
            failing_since_unix: T0 + 2 * D,
        };
        assert_eq!(
            past.with_failure(T0 + 10 * D).failing_since_unix,
            T0 + 2 * D
        );
    }
}
