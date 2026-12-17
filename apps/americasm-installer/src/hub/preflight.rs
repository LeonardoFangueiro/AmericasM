//! Non-blocking off-thread Preflight Readiness checks for the AmericasM 2.0 Launcher Home screen.
//!
//! Evaluates four clear player-facing checks without ever blocking the Play button:
//! 1. **Host Runtime** (detected host/fork such as LARP, VODKA, OceanDrive)
//! 2. **Game & Install** (installed module, game files folder link, and host runtime libraries)
//! 3. **Pipeline Cache** (stream/resource/shader cache readiness)
//! 4. **Updates** (installed version and automatic update preference)
//!
//! 100% safe Rust (`#![forbid(unsafe_code)]`), deterministic and fully unit-testable.

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread;

use crate::appdata::{NUI_CACHE_SUBDIR, RESOURCE_CACHE_SUBDIR, STREAM_CACHE_SUBDIR};
use crate::game_dir::{GameDirFile, discover_game_dir_in_system, inspect_game_dir_file};
use crate::host::{check_host_runtimes, detect_host};
use crate::{
    AppDataLayout, DATA_MP_SUBDIR, host_display_name, inspect_install,
    read_appdata_launcher_config, read_installed_version, read_launcher_config,
    resolve_active_appdata_for_target,
};

/// Visual tone for one preflight readiness pill.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreflightTone {
    /// Check passed cleanly (green emerald pill).
    Ready,
    /// Informational / neutral state such as first-run cache warm-up (cyan/slate pill).
    Info,
    /// Attention recommended — never blocks clicking Play (amber pill).
    Warn,
}

/// Which readiness subsystem a pill represents.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreflightKind {
    HostRuntime,
    InstallFiles,
    PipelineCache,
    Updates,
}

/// One pill displayed in the Home Preflight Readiness Strip.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreflightCheck {
    pub kind: PreflightKind,
    pub label: String,
    pub value: String,
    pub detail: String,
    pub tone: PreflightTone,
}

/// Aggregated preflight status computed off-thread for the active installation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreflightReport {
    pub checks: Vec<PreflightCheck>,
    pub host_name: Option<String>,
    pub game_dir: Option<PathBuf>,
    pub installed_version: Option<String>,
    pub auto_update_enabled: bool,
    pub is_checking: bool,
}

impl PreflightReport {
    /// Immediate lightweight placeholder shown for the first few milliseconds while the
    /// background preflight thread inspects disk state.
    pub fn checking() -> Self {
        Self {
            checks: vec![
                PreflightCheck {
                    kind: PreflightKind::HostRuntime,
                    label: "Host Runtime".to_owned(),
                    value: "Checking...".to_owned(),
                    detail: "Looking for your launcher folder.".to_owned(),
                    tone: PreflightTone::Info,
                },
                PreflightCheck {
                    kind: PreflightKind::InstallFiles,
                    label: "Game & Install".to_owned(),
                    value: "Checking...".to_owned(),
                    detail: "Checking installed AmericasM files.".to_owned(),
                    tone: PreflightTone::Info,
                },
                PreflightCheck {
                    kind: PreflightKind::PipelineCache,
                    label: "Pipeline Cache".to_owned(),
                    value: "Checking...".to_owned(),
                    detail: "Inspecting local streaming cache.".to_owned(),
                    tone: PreflightTone::Info,
                },
                PreflightCheck {
                    kind: PreflightKind::Updates,
                    label: "Updates".to_owned(),
                    value: "Checking...".to_owned(),
                    detail: "Reading update settings.".to_owned(),
                    tone: PreflightTone::Info,
                },
            ],
            host_name: None,
            game_dir: None,
            installed_version: None,
            auto_update_enabled: true,
            is_checking: true,
        }
    }

    /// Number of checks currently in `Warn` state.
    pub fn warning_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| c.tone == PreflightTone::Warn)
            .count()
    }

    /// Returns `true` when there are no warning checks and inspection has finished.
    pub fn all_ready(&self) -> bool {
        !self.is_checking && self.warning_count() == 0
    }

    /// Concise status badge text for the Hero card eyebrow.
    pub fn summary_badge(&self) -> String {
        if self.is_checking {
            "Checking readiness...".to_owned()
        } else {
            let warns = self.warning_count();
            if warns == 0 {
                "Ready to Play".to_owned()
            } else if warns == 1 {
                "1 Check Needs Attention".to_owned()
            } else {
                format!("{warns} Checks Need Attention")
            }
        }
    }

    /// Single source of truth for the sidebar bottom-left status card so it can never
    /// contradict the Home Preflight Readiness strip.
    ///
    /// Returns `(headline, subtitle, tone)`.
    pub fn sidebar_summary(&self, fallback_version: &str) -> (String, String, PreflightTone) {
        let ver = self
            .installed_version
            .as_deref()
            .unwrap_or(fallback_version);
        let subtitle = format!("v{ver} · Isolated MP");
        if self.is_checking {
            return ("Checking host...".to_owned(), subtitle, PreflightTone::Info);
        }
        let host_check = self
            .checks
            .iter()
            .find(|c| c.kind == PreflightKind::HostRuntime);
        let install_check = self
            .checks
            .iter()
            .find(|c| c.kind == PreflightKind::InstallFiles);

        let headline = match (&self.host_name, host_check) {
            (Some(name), Some(c)) if c.tone == PreflightTone::Ready => format!("Host: {name}"),
            (Some(name), _) => format!("Host: {name} (!)"),
            (None, Some(c)) => format!("Host: {}", c.value),
            (None, None) => "Setup needed".to_owned(),
        };
        let tone = if host_check.is_some_and(|c| c.tone == PreflightTone::Warn)
            || install_check.is_some_and(|c| c.tone == PreflightTone::Warn)
        {
            PreflightTone::Warn
        } else if self.all_ready() {
            PreflightTone::Ready
        } else {
            PreflightTone::Info
        };
        (headline, subtitle, tone)
    }
}

/// Evaluates all four preflight checks synchronously for `target_dir` and optional `appdata`.
/// Pure filesystem read-only inspection (never writes to disk and never touches singleplayer `data\`).
pub fn evaluate_preflight(
    target_dir: Option<&Path>,
    appdata: Option<&AppDataLayout>,
) -> PreflightReport {
    let Some(dir) = target_dir.filter(|d| d.is_dir()) else {
        return PreflightReport {
            checks: vec![
                PreflightCheck {
                    kind: PreflightKind::HostRuntime,
                    label: "Host Runtime".to_owned(),
                    value: "Not selected".to_owned(),
                    detail: "Pick your launcher folder (VODKA, larp, ...) in Settings.".to_owned(),
                    tone: PreflightTone::Warn,
                },
                PreflightCheck {
                    kind: PreflightKind::InstallFiles,
                    label: "Game & Install".to_owned(),
                    value: "Setup needed".to_owned(),
                    detail: "Run AmericasM Setup to install.".to_owned(),
                    tone: PreflightTone::Warn,
                },
                PreflightCheck {
                    kind: PreflightKind::PipelineCache,
                    label: "Pipeline Cache".to_owned(),
                    value: "First-run warm-up".to_owned(),
                    detail: "Cache builds automatically when you play.".to_owned(),
                    tone: PreflightTone::Info,
                },
                PreflightCheck {
                    kind: PreflightKind::Updates,
                    label: "Updates".to_owned(),
                    value: "Ready to install".to_owned(),
                    detail: "Open Settings to install the latest release.".to_owned(),
                    tone: PreflightTone::Info,
                },
            ],
            host_name: None,
            game_dir: None,
            installed_version: None,
            auto_update_enabled: true,
            is_checking: false,
        };
    };

    // 1. Host / Fork Detection
    let detected_host = detect_host(dir);
    let host_name = detected_host
        .as_ref()
        .map(|h| host_display_name(&h.name).to_owned());
    let host_runtime_ok = detected_host
        .as_ref()
        .map(|h| check_host_runtimes(h).is_ok())
        .unwrap_or(false);

    let host_check = match (&detected_host, &host_name) {
        (Some(_), Some(display)) if host_runtime_ok => PreflightCheck {
            kind: PreflightKind::HostRuntime,
            label: "Host Runtime".to_owned(),
            value: display.clone(),
            detail: format!("{display} found and ready to start."),
            tone: PreflightTone::Ready,
        },
        (Some(_), Some(display)) => PreflightCheck {
            kind: PreflightKind::HostRuntime,
            label: "Host Runtime".to_owned(),
            value: format!("{display} · Runtime"),
            detail: format!("{display} found, but required graphics runtime files are missing."),
            tone: PreflightTone::Warn,
        },
        _ => PreflightCheck {
            kind: PreflightKind::HostRuntime,
            label: "Host Runtime".to_owned(),
            value: "Not detected".to_owned(),
            detail: "Choose your launcher folder (VODKA, larp, ...) in Settings.".to_owned(),
            tone: PreflightTone::Warn,
        },
    };

    // 2. Game Files & AmericasM Install Health
    let install_status = inspect_install(dir, None).ok();
    let installed = install_status.as_ref().is_some_and(|s| s.installed);
    let installed_version = install_status
        .as_ref()
        .and_then(|s| s.version.clone())
        .or_else(|| installed.then(|| read_installed_version(dir)));
    let game_dir_state = inspect_game_dir_file(dir);
    let game_dir = match &game_dir_state {
        GameDirFile::Valid(p) => Some(p.clone()),
        GameDirFile::Missing => discover_game_dir_in_system(dir),
        GameDirFile::Invalid => None,
    };

    let files_check = match (installed, &game_dir_state) {
        (true, GameDirFile::Valid(_)) => PreflightCheck {
            kind: PreflightKind::InstallFiles,
            label: "Game & Install".to_owned(),
            value: "Verified".to_owned(),
            detail: "Game files folder and AmericasM files are in place.".to_owned(),
            tone: PreflightTone::Ready,
        },
        (true, GameDirFile::Missing) => PreflightCheck {
            kind: PreflightKind::InstallFiles,
            label: "Game & Install".to_owned(),
            value: "Installed".to_owned(),
            detail: "AmericasM is installed; the game files folder is linked on first launch."
                .to_owned(),
            tone: PreflightTone::Ready,
        },
        (true, GameDirFile::Invalid) => PreflightCheck {
            kind: PreflightKind::InstallFiles,
            label: "Game & Install".to_owned(),
            value: "Check game path".to_owned(),
            detail: "Saved game files folder looks outdated. Check it in Settings.".to_owned(),
            tone: PreflightTone::Warn,
        },
        (false, _) => PreflightCheck {
            kind: PreflightKind::InstallFiles,
            label: "Game & Install".to_owned(),
            value: "Not installed".to_owned(),
            detail: "Open Settings and choose Install / Repair to set up AmericasM.".to_owned(),
            tone: PreflightTone::Warn,
        },
    };

    // 3. Pipeline & Streaming Cache Readiness
    let cache_entries = count_warmed_cache_entries(dir, appdata);
    let cache_check = if cache_entries > 0 {
        PreflightCheck {
            kind: PreflightKind::PipelineCache,
            label: "Pipeline Cache".to_owned(),
            value: "Cache ready".to_owned(),
            detail: "Shader cache is ready, so loading is faster.".to_owned(),
            tone: PreflightTone::Ready,
        }
    } else {
        PreflightCheck {
            kind: PreflightKind::PipelineCache,
            label: "Pipeline Cache".to_owned(),
            value: "First-run warm-up".to_owned(),
            detail: "Builds automatically during your first multiplayer session.".to_owned(),
            tone: PreflightTone::Info,
        }
    };

    // 4. Update Preference & Version Status
    let auto_update_enabled = appdata
        .filter(|l| l.launcher_config_json_path().is_file())
        .and_then(|l| read_appdata_launcher_config(l).ok())
        .map(|c| c.auto_update_on_launch)
        .or_else(|| {
            read_launcher_config(dir)
                .ok()
                .map(|c| c.auto_update_on_launch)
        })
        .unwrap_or(true);

    let updates_check = match (&installed_version, auto_update_enabled) {
        (Some(ver), true) => PreflightCheck {
            kind: PreflightKind::Updates,
            label: "Updates".to_owned(),
            value: format!("v{ver} · Auto"),
            detail: "Checks for updates every time you start.".to_owned(),
            tone: PreflightTone::Ready,
        },
        (Some(ver), false) => PreflightCheck {
            kind: PreflightKind::Updates,
            label: "Updates".to_owned(),
            value: format!("v{ver} · Manual"),
            detail: "Auto-update is paused. Use Settings to update anytime.".to_owned(),
            tone: PreflightTone::Info,
        },
        (None, _) => PreflightCheck {
            kind: PreflightKind::Updates,
            label: "Updates".to_owned(),
            value: "Install needed".to_owned(),
            detail: "Run Install / Repair in Settings to fetch the latest release.".to_owned(),
            tone: PreflightTone::Warn,
        },
    };

    PreflightReport {
        checks: vec![host_check, files_check, cache_check, updates_check],
        host_name,
        game_dir,
        installed_version,
        auto_update_enabled,
        is_checking: false,
    }
}

/// Counts non-empty cache files across multiplayer cache folders (capped quickly so preflight
/// finishes in < 5 ms even on large caches).
fn count_warmed_cache_entries(target_dir: &Path, appdata: Option<&AppDataLayout>) -> usize {
    let mut dirs = Vec::with_capacity(8);
    if let Some(layout) = appdata {
        dirs.push(layout.data_mp_dir.join(STREAM_CACHE_SUBDIR));
        dirs.push(layout.data_mp_dir.join(RESOURCE_CACHE_SUBDIR));
        dirs.push(layout.data_mp_dir.join(NUI_CACHE_SUBDIR));
        dirs.push(layout.data_mp_dir.join("cache"));
    }
    let mp = target_dir.join(DATA_MP_SUBDIR);
    dirs.push(mp.join(STREAM_CACHE_SUBDIR));
    dirs.push(mp.join(RESOURCE_CACHE_SUBDIR));
    dirs.push(mp.join(NUI_CACHE_SUBDIR));
    dirs.push(target_dir.join("cache"));

    let mut found = 0usize;
    for dir in dirs {
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read_dir.flatten().take(16) {
            if entry
                .file_type()
                .is_ok_and(|ft| ft.is_file() || ft.is_dir())
            {
                found += 1;
                if found >= 8 {
                    return found;
                }
            }
        }
    }
    found
}

/// Runs [`evaluate_preflight`] on a background thread and invokes `notify` when ready.
pub fn start_preflight_check(
    target_dir: Option<PathBuf>,
    notify: impl Fn() + Send + Sync + 'static,
) -> std::io::Result<Receiver<PreflightReport>> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("launcher-preflight".into())
        .spawn(move || {
            let appdata = target_dir
                .as_deref()
                .and_then(|d| resolve_active_appdata_for_target(d, false));
            let report = evaluate_preflight(target_dir.as_deref(), appdata.as_ref());
            if tx.send(report).is_ok() {
                notify();
            }
        })?;
    Ok(rx)
}
