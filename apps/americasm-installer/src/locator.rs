//! Zero-CLI installation locator, remembered path persistence, native Windows Folder Picker,
//! built-in pinned release public key, and `Play-AmericasM.cmd` launcher generator.
//!
//! 100% safe Rust (`#![forbid(unsafe_code)]` compatible) — never modifies singleplayer `data/`.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use americasm_proto::decode_ed25519_pubkey_hex;

use crate::{
    DATA_MP_SUBDIR, ENABLED_MARKER_FILENAME, InstallerError, MODS_SUBDIR, VERSION_FILENAME,
    atomic_write, ensure_outside_sp_data, is_symlink_or_reparse_point, validate_target_dir,
};

/// Official AmericasM Ed25519 release signing public key (64 lowercase hex characters),
/// compiled into `AmericasM-Setup.exe` so double-clicking requires zero CLI flags.
///
/// Build pipelines may inject a rotated release signing key at compile time via
/// `AMERICASM_RELEASE_PUBKEY_HEX`, and users/self-hosters may override at runtime via `--pubkey`.
pub const OFFICIAL_RELEASE_PUBKEY_HEX: &str = match option_env!("AMERICASM_RELEASE_PUBKEY_HEX") {
    Some(v) => v,
    // The public key that signs the published releases (it is public, so it lives in the
    // source): every build, CI included, then verifies real releases without extra setup.
    // Before, the default was a placeholder, and a build made without the variable rejected
    // every signed release.
    // New key for the 1.0.0 fresh start (2026-12-11): the key behind 017f1a59... was lost.
    None => "dbcc7b2b3a2d5cda645c04c7f73132f406e714e7910f0a7185c89ea4bbc7ffea",
};

/// Subdirectory under `%LOCALAPPDATA%` where `AmericasM-Setup.exe` remembers the chosen folder.
pub const SAVED_PATH_DIR: &str = "AmericasM";
/// Persisted install directory file (`%LOCALAPPDATA%\AmericasM\install_path.txt`).
pub const SAVED_PATH_FILENAME: &str = "install_path.txt";
/// Generated one-click launcher script written into `<target>/Play-AmericasM.cmd`.
pub const LAUNCHER_CMD_FILENAME: &str = "Play-AmericasM.cmd";
/// Maximum bytes read from `install_path.txt` (prevents unbounded reads).
const MAX_SAVED_PATH_BYTES: u64 = 1024;
/// Maximum immediate subdirectories inspected per root during bounded shallow auto-detection.
const MAX_SUBDIRS_PER_ROOT: usize = 256;

/// System directories skipped during bounded shallow drive-root auto-detection.
const IGNORED_ROOT_DIRS: &[&str] = &[
    "$recycle.bin",
    "system volume information",
    "windows",
    "programdata",
    "perflogs",
    "recovery",
    "msocache",
    "users",
    "documents and settings",
    "intel",
    "amd",
    "nvidia",
    "onedrivetemp",
];

/// Utility/non-game executables ignored when checking whether a directory holds a host runtime.
const IGNORED_EXES: &[&str] = &[
    "americasm-setup.exe",
    "americasm-diag.exe",
    "americasm-masterlist.exe",
    "americasm-webpanel.exe",
    "americasm-server.exe",
    "unins000.exe",
];

/// Resolves the Ed25519 release signing public key: uses `cli_override` when supplied,
/// otherwise falls back cleanly to [`OFFICIAL_RELEASE_PUBKEY_HEX`].
pub fn resolve_release_pubkey(cli_override: Option<&str>) -> Result<String, InstallerError> {
    let raw = cli_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(OFFICIAL_RELEASE_PUBKEY_HEX)
        .trim();
    if decode_ed25519_pubkey_hex(raw).is_none() {
        return Err(InstallerError::InvalidPublicKeyHex);
    }
    Ok(raw.to_ascii_lowercase())
}

/// Returns the default persistence file `%LOCALAPPDATA%\AmericasM\install_path.txt`
/// (falling back to `%APPDATA%` or `$HOME/.local/share` on non-Windows hosts).
pub fn default_saved_path_file() -> Option<PathBuf> {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let trimmed = local_app_data.trim();
        if !trimmed.is_empty() {
            return Some(
                PathBuf::from(trimmed)
                    .join(SAVED_PATH_DIR)
                    .join(SAVED_PATH_FILENAME),
            );
        }
    }
    if let Ok(app_data) = std::env::var("APPDATA") {
        let trimmed = app_data.trim();
        if !trimmed.is_empty() {
            return Some(
                PathBuf::from(trimmed)
                    .join(SAVED_PATH_DIR)
                    .join(SAVED_PATH_FILENAME),
            );
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return Some(
                PathBuf::from(trimmed)
                    .join(".local")
                    .join("share")
                    .join(SAVED_PATH_DIR)
                    .join(SAVED_PATH_FILENAME),
            );
        }
    }
    None
}

/// Reads the remembered game/build directory from `state_file`, returning `Some(path)` ONLY
/// if the saved path is still an existing non-symlink directory.
pub fn load_saved_install_path(state_file: &Path) -> Option<PathBuf> {
    let meta = fs::symlink_metadata(state_file).ok()?;
    if is_symlink_or_reparse_point(&meta) || !meta.is_file() {
        return None;
    }
    let f = File::open(state_file).ok()?;
    let mut buf = Vec::new();
    f.take(MAX_SAVED_PATH_BYTES).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8(buf).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    validate_target_dir(&path).ok()?;
    Some(path)
}

/// Persists `install_dir` atomically to `state_file` (creating parent directory if needed).
pub fn save_install_path(state_file: &Path, install_dir: &Path) -> Result<(), InstallerError> {
    validate_target_dir(install_dir)?;
    if let Some(parent) = state_file.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let content = format!("{}\n", install_dir.display());
    atomic_write(state_file, content.as_bytes())?;
    Ok(())
}

/// Returns `true` if `dir` looks like a valid game / host emulator build folder (contains
/// `mods/`, `mods-optional/`, `bin/<host>.exe`, existing AmericasM markers, or a host `.exe`
/// alongside `data/`). Strictly non-recursive and symlink-safe.
pub fn is_likely_host_runtime_dir(dir: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    if is_symlink_or_reparse_point(&meta) || !meta.is_dir() {
        return false;
    }

    // 1. Existing AmericasM marker or version file -> immediate positive.
    if dir.join(ENABLED_MARKER_FILENAME).is_file()
        || dir.join(VERSION_FILENAME).is_file()
        || dir.join(DATA_MP_SUBDIR).is_dir()
    {
        return true;
    }

    // 2. Standard `mods/` or `mods-optional/` directory alongside `bin/` or `data/`.
    let has_mods = dir.join(MODS_SUBDIR).is_dir() || dir.join("mods-optional").is_dir();
    let has_bin = dir.join("bin").is_dir();
    let has_data = dir.join("data").is_dir();
    if has_mods && (has_bin || has_data || dir_has_host_exe(dir)) {
        return true;
    }

    // 3. `bin/` folder containing a known host program, or any program when the folder also has
    //    the game path file (`game-dir.txt`). A `bin/` of programs alone is not enough: plenty
    //    of unrelated tools (build agents, SDKs) are laid out that way.
    if has_bin
        && (dir_has_known_host_exe(&dir.join("bin"))
            || (dir.join("game-dir.txt").is_file() && dir_has_host_exe(&dir.join("bin"))))
    {
        return true;
    }

    // 4. Host `.exe` alongside `data/` (single-folder emulator build layout). Same rule as 3: a
    //    known host program, or any program plus `game-dir.txt`. Any program next to a `data`
    //    folder alone also matches ordinary tools (screen recorders, launchers). A known host
    //    program at the root with `game-dir.txt` counts without `data/` too (VODKA's zip puts
    //    `vodka.exe` at the root).
    if has_data
        && (dir_has_known_host_exe(dir)
            || (dir.join("game-dir.txt").is_file() && dir_has_host_exe(dir)))
    {
        return true;
    }
    // A flat, renamed package may not create data/ or mods/ until first run.
    // Keep an unrelated program next to a text file out of Setup's suggestions.
    dir.join("game-dir.txt").is_file()
        && (dir_has_known_host_exe(dir) || crate::host::detect_by_content(dir).is_some())
}

/// `true` when `dir` holds a program named like one of the built-in host profiles (`host.rs`).
fn dir_has_known_host_exe(dir: &Path) -> bool {
    crate::host::builtin_specs()
        .iter()
        .flat_map(|spec| spec.exe_names.iter())
        .any(|name| dir.join(name).is_file())
}

/// `true` when `dir` (not a symlink/junction) holds any known supported host runner executable
/// either at `<dir>\<exe>` or `<dir>\bin\<exe>` (O(1) `is_file()` checks, zero binary reads).
fn dir_has_any_known_runner(dir: &Path, known_exes: &[String]) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    if is_symlink_or_reparse_point(&meta) || !meta.is_dir() {
        return false;
    }
    let bin = dir.join("bin");
    let has_bin = bin.is_dir();
    known_exes
        .iter()
        .any(|exe| dir.join(exe).is_file() || (has_bin && bin.join(exe).is_file()))
}

fn collect_known_runner_names(local_appdata: Option<&Path>) -> (Vec<String>, Vec<String>) {
    let specs = crate::host::known_host_specs(local_appdata);
    let mut exes = Vec::new();
    let mut folders = Vec::new();
    let push_unique_ci = |list: &mut Vec<String>, val: &str| {
        if !val.is_empty() && !list.iter().any(|x| x.eq_ignore_ascii_case(val)) {
            list.push(val.to_owned());
        }
    };
    for spec in &specs {
        push_unique_ci(&mut folders, &spec.name);
        for exe in &spec.exe_names {
            push_unique_ci(&mut exes, exe);
            let stem = exe.trim_end_matches(".exe");
            push_unique_ci(&mut folders, stem);
        }
    }
    for common in [
        "VODKA",
        "larp",
        "Hyperport",
        "OceanDrive",
        "Victory",
        "Ravana",
    ] {
        push_unique_ci(&mut folders, common);
    }
    (exes, folders)
}

/// Orders detected folders so the one most likely to be the player's game comes first: a host
/// folder Setup was started from (`preferred`), then an existing AmericasM install, then a
/// configured host (program + `game-dir.txt`), then the rest. The order within each group is
/// kept.
pub fn rank_install_candidates(mut found: Vec<PathBuf>, preferred: &[PathBuf]) -> Vec<PathBuf> {
    let local_appdata = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let (known_exes, _) = collect_known_runner_names(local_appdata.as_deref());
    let score = |dir: &Path| -> u8 {
        let installed = dir.join(MODS_SUBDIR).join(crate::ASI_FILENAME).is_file()
            || dir.join(VERSION_FILENAME).is_file();
        let configured = dir.join("game-dir.txt").is_file();
        let known_host = dir_has_any_known_runner(dir, &known_exes);
        let base = match (installed, configured, known_host) {
            (true, _, _) => 3,
            (false, true, true) => 2,
            (false, _, true) | (false, true, false) => 1,
            _ => 0,
        };
        if base > 0 && preferred.iter().any(|p| p == dir) {
            4
        } else {
            base
        }
    };
    found.sort_by_key(|dir| std::cmp::Reverse(score(dir)));
    found
}

/// Environment roots inspected by [`discover_install_candidates`]. Separated from process env so
/// auto-detection of every supported runner is deterministically unit-testable without depending
/// on the host PC layout.
#[derive(Clone, Debug, Default)]
pub struct AutoDetectEnv {
    pub exe_dir: Option<PathBuf>,
    pub cwd: Option<PathBuf>,
    pub user_profile: Option<PathBuf>,
    pub local_app_data: Option<PathBuf>,
    pub app_data: Option<PathBuf>,
    pub program_files: Vec<PathBuf>,
    pub drive_roots: Vec<PathBuf>,
    pub extra_hints: Vec<PathBuf>,
}

impl AutoDetectEnv {
    pub fn from_system() -> Self {
        let env_dir = |name: &str| {
            std::env::var_os(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        let cwd = std::env::current_dir().ok();
        let user_profile = env_dir("USERPROFILE");
        let local_app_data = env_dir("LOCALAPPDATA");
        let app_data = env_dir("APPDATA");
        let mut program_files = Vec::new();
        for key in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(d) = env_dir(key)
                && d.is_dir()
                && !program_files.contains(&d)
            {
                program_files.push(d);
            }
        }
        let mut drive_roots = Vec::new();
        #[cfg(windows)]
        {
            for letter in b'C'..=b'Z' {
                let root = PathBuf::from(format!("{}:\\", letter as char));
                if root.is_dir() {
                    drive_roots.push(root);
                }
            }
        }
        let mut extra_hints = Vec::new();
        if let Some(saved) = default_saved_path_file()
            .as_deref()
            .and_then(load_saved_install_path)
        {
            extra_hints.push(saved);
        }
        if let Some(layout) = crate::AppDataLayout::resolve()
            && let Ok(cfg) = crate::read_appdata_launcher_config(&layout)
            && let Some(dir) = cfg.target_runtime_dir
            && dir.is_dir()
        {
            extra_hints.push(dir);
        }
        Self {
            exe_dir,
            cwd,
            user_profile,
            local_app_data,
            app_data,
            program_files,
            drive_roots,
            extra_hints,
        }
    }
}

/// Reads optional VODKA roaming config path hints (`%APPDATA%\app.skuza.vodka\launcher-config.json`)
/// without ever scanning large files.
fn vodka_config_dir_hints(app_data: Option<&Path>) -> Vec<PathBuf> {
    let Some(roaming) = app_data else {
        return Vec::new();
    };
    let cfg_path = roaming
        .join(crate::game_dir::VODKA_APP_IDENTIFIER)
        .join(crate::game_dir::VODKA_CONFIG_FILENAME);
    let Some(text) = crate::game_dir::read_text(&cfg_path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for field in ["installDir", "vodkaDir", "runtimeDir", "dataDir"] {
        if let Some(raw) = crate::game_dir::parse_vodka_field(&text, "paths", field) {
            let p = PathBuf::from(raw.trim());
            if p.is_absolute() && p.is_dir() {
                if let Some(parent) = p.parent()
                    && parent.is_dir()
                {
                    out.push(parent.to_path_buf());
                }
                out.push(p);
            }
        }
    }
    out
}

fn dir_has_host_exe(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.take(MAX_SUBDIRS_PER_ROOT).flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".exe")
            && !IGNORED_EXES.contains(&lower.as_str())
            && lower != crate::game_dir::GAME_EXE_FILENAME
            && path.is_file()
        {
            return true;
        }
    }
    false
}

/// Performs a bounded shallow scan (each root + at most 1 immediate subdirectory level, capped at
/// [`MAX_SUBDIRS_PER_ROOT`] entries per root) returning candidate host runtime directories.
/// Designed to finish in `< 100 ms` across all mounted drives without ever recursing deeply.
pub fn scan_shallow_candidates(roots: &[PathBuf]) -> Vec<PathBuf> {
    let (known_exes, _) = collect_known_runner_names(None);
    scan_shallow_candidates_with(roots, &[], &known_exes)
}

fn scan_shallow_candidates_with(
    roots: &[PathBuf],
    direct_dirs: &[PathBuf],
    known_exes: &[String],
) -> Vec<PathBuf> {
    let mut results = Vec::new();
    let mut seen = HashSet::new();

    let mut push_unique = |p: PathBuf| {
        let key = p
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_ascii_lowercase();
        if seen.insert(key) {
            results.push(p);
        }
    };

    let matches_dir = |p: &Path| dir_has_any_known_runner(p, known_exes) || is_likely_host_runtime_dir(p);

    for dir in direct_dirs {
        if matches_dir(dir) {
            push_unique(dir.clone());
        }
    }

    for root in roots {
        if matches_dir(root) {
            push_unique(root.clone());
        }
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.take(MAX_SUBDIRS_PER_ROOT).flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if IGNORED_ROOT_DIRS.contains(&name.to_ascii_lowercase().as_str()) {
                continue;
            }
            if matches_dir(&path) {
                push_unique(path);
            }
        }
    }
    results
}

/// Resolves actual on-disk folder casing (stripping Windows `\\?\` verbatim prefix) so
/// case-insensitive probes like `base.join("vodka")` display the real directory name (`VODKA`).
fn real_display_dir(path: &Path) -> PathBuf {
    let Ok(canon) = fs::canonicalize(path) else {
        return path.to_path_buf();
    };
    #[cfg(windows)]
    {
        let s = canon.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{stripped}"));
        }
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    canon
}

/// Discovers and ranks candidate host runtime folders across all supported AmericasM runners
/// (`vodka.exe`, `larp.exe`, `victory.exe`, `hyperport.exe`, `ravana.exe`, signed/profile forks,
/// and existing installs) from the locations described by `env`.
pub fn discover_install_candidates(env: &AutoDetectEnv) -> Vec<PathBuf> {
    let (known_exes, known_folders) = collect_known_runner_names(env.local_app_data.as_deref());
    let mut roots = Vec::new();
    let mut direct_dirs = Vec::new();
    let mut preferred = Vec::new();

    let push_dir = |list: &mut Vec<PathBuf>, p: PathBuf| {
        if p.is_dir() && !list.contains(&p) {
            list.push(p);
        }
    };
    let push_probed_dir = |list: &mut Vec<PathBuf>, p: PathBuf| {
        if p.is_dir() {
            let real = real_display_dir(&p);
            if !list.contains(&real) {
                list.push(real);
            }
        }
    };

    if let Some(dir) = &env.exe_dir {
        push_dir(&mut roots, dir.clone());
        preferred.push(dir.clone());
        if let Some(parent) = dir.parent() {
            push_dir(&mut roots, parent.to_path_buf());
            // Setup copied into `<game>\bin\` belongs to `<game>`.
            if dir
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("bin"))
            {
                preferred.push(parent.to_path_buf());
            }
        }
    }
    if let Some(cwd) = &env.cwd {
        preferred.push(cwd.clone());
        push_dir(&mut roots, cwd.clone());
    }

    // Explicit hints first (saved `install_path.txt`, `launcher_config.json`, VODKA roaming config).
    for hint in &env.extra_hints {
        push_probed_dir(&mut direct_dirs, hint.clone());
    }
    for hint in vodka_config_dir_hints(env.app_data.as_deref()) {
        push_probed_dir(&mut direct_dirs, hint);
    }

    // Standard Windows runner install bases: probe known runner subfolder names directly in O(1)
    // FIRST so large directories (`%LOCALAPPDATA%` with 100+ apps) never truncate `VODKA`, etc.,
    // then also include the base for bounded shallow scanning.
    let mut app_bases: Vec<PathBuf> = Vec::new();
    if let Some(la) = &env.local_app_data {
        push_dir(&mut app_bases, la.clone());
        push_dir(&mut app_bases, la.join("Programs"));
    }
    if let Some(ad) = &env.app_data {
        push_dir(&mut app_bases, ad.clone());
    }
    for pf in &env.program_files {
        push_dir(&mut app_bases, pf.clone());
    }
    for base in &app_bases {
        for folder in &known_folders {
            let direct = base.join(folder);
            if direct.is_dir() {
                push_probed_dir(&mut direct_dirs, direct);
            }
        }
        push_dir(&mut roots, base.clone());
    }

    if let Some(home) = &env.user_profile {
        for sub in [
            "Downloads",
            "Desktop",
            "Documents",
            "Games",
            "OneDrive\\Desktop",
        ] {
            let dir = home.join(sub);
            if dir.is_dir() {
                for folder in &known_folders {
                    let direct = dir.join(folder);
                    if direct.is_dir() {
                        push_probed_dir(&mut direct_dirs, direct);
                    }
                }
                push_dir(&mut roots, dir);
            }
        }
    }

    for root in &env.drive_roots {
        if root.is_dir() {
            let games = root.join("Games");
            if games.is_dir() {
                for folder in &known_folders {
                    let direct = games.join(folder);
                    if direct.is_dir() {
                        push_probed_dir(&mut direct_dirs, direct);
                    }
                }
                push_dir(&mut roots, games);
            }
            for folder in &known_folders {
                let direct = root.join(folder);
                if direct.is_dir() {
                    push_probed_dir(&mut direct_dirs, direct);
                }
            }
            push_dir(&mut roots, root.clone());
        }
    }

    rank_install_candidates(
        scan_shallow_candidates_with(&roots, &direct_dirs, &known_exes),
        &preferred,
    )
}

/// Auto-scans current executable directory, parent directory, current working directory, standard
/// Windows app folders (`%LOCALAPPDATA%`, `%APPDATA%`, `%PROGRAMFILES%`), user folders, and
/// top-level folders on mounted drive roots (`C:\`..`Z:\`) for every supported AmericasM runner.
pub fn auto_detect_install_dirs() -> Vec<PathBuf> {
    discover_install_candidates(&AutoDetectEnv::from_system())
}

/// Opens a native Windows Folder Picker dialog (`System.Windows.Forms.FolderBrowserDialog`)
/// titled `"Select your game / build folder for AmericasM"` using zero `unsafe` code.
/// Returns `None` if the user cancels or if unavailable on non-Windows platforms.
#[cfg(windows)]
pub fn pick_folder_dialog(initial_dir: Option<&Path>) -> Option<PathBuf> {
    use std::process::Command;

    let script = concat!(
        "Add-Type -AssemblyName System.Windows.Forms; ",
        "$d = New-Object System.Windows.Forms.FolderBrowserDialog; ",
        "$d.Description = 'Select your game / build folder for AmericasM'; ",
        "$d.UseDescriptionForTitle = $true; ",
        "$d.ShowNewFolderButton = $false; ",
        "if ($env:CTA_PICKER_INIT -and (Test-Path -LiteralPath $env:CTA_PICKER_INIT)) { ",
        "  $d.SelectedPath = $env:CTA_PICKER_INIT ",
        "}; ",
        "if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { ",
        "  [Console]::Out.Write($d.SelectedPath) ",
        "}"
    );

    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-Sta",
        "-WindowStyle",
        "Hidden",
        "-Command",
        script,
    ]);
    if let Some(init) = initial_dir {
        cmd.env("CTA_PICKER_INIT", init);
    }
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let chosen = String::from_utf8(output.stdout).ok()?;
    let trimmed = chosen.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    path.is_dir().then_some(path)
}

#[cfg(not(windows))]
pub fn pick_folder_dialog(_initial_dir: Option<&Path>) -> Option<PathBuf> {
    None
}

/// Generated isolated MP PowerShell launcher written into `<target>/bin/launch-americasm.ps1`
/// so upstream host forks never fall back to singleplayer `bin/launch.ps1` (`LARP_DATA_DIR = data`).
pub const LAUNCHER_PS1_FILENAME: &str = "launch-americasm.ps1";

/// Writes a clean one-click launcher `<target>/Play-AmericasM.cmd` (and isolated
/// `<target>/bin/launch-americasm.ps1` when `bin/` exists) that delegates to the silent GUI
/// launcher `AmericasM-Setup.exe --launch --target "<target>"` (with zero console flash when
/// present) or launches the host runtime with `LARP_MP=0`, `AMERICASM_MP=1`, `CTA_MP=1`, and
/// **`LARP_DATA_DIR = <target>\data-mp`** without ever modifying or loading singleplayer
/// `<target>/data/`.
pub fn write_launcher_script(target_dir: &Path) -> Result<PathBuf, InstallerError> {
    validate_target_dir(target_dir)?;
    let launcher_path = target_dir.join(LAUNCHER_CMD_FILENAME);
    ensure_outside_sp_data(target_dir, &launcher_path)?;

    let bin_dir = target_dir.join("bin");
    if bin_dir.is_dir() {
        let ps1_path = bin_dir.join(LAUNCHER_PS1_FILENAME);
        ensure_outside_sp_data(target_dir, &ps1_path)?;
        let ps1 = concat!(
            "# AmericasM Isolated Multiplayer Launcher (leaves singleplayer data\\ 100% untouched).\r\n",
            "param([switch]$Intro, [switch]$SeriesS)\r\n",
            "$ErrorActionPreference = 'Stop'\r\n",
            "$bin = $PSScriptRoot\r\n",
            "$here = Split-Path -Parent $bin\r\n",
            "\r\n",
            "$gameFile = Join-Path $here 'game-dir.txt'\r\n",
            "if (-not (Test-Path -LiteralPath $gameFile -PathType Leaf)) { throw \"Create $gameFile and enter the folder containing game_scarlett_master.exe on the first line.\" }\r\n",
            "$gameDir = Get-Content -LiteralPath $gameFile -TotalCount 1\r\n",
            "if ([string]::IsNullOrWhiteSpace($gameDir)) { throw \"Enter the folder containing game_scarlett_master.exe on the first line of $gameFile.\" }\r\n",
            "$title = Join-Path $gameDir.Trim() 'game_scarlett_master.exe'\r\n",
            "if (-not (Test-Path -LiteralPath $title -PathType Leaf)) { throw \"Game not found at $title. Correct the folder on the first line of $gameFile.\" }\r\n",
            "\r\n",
            "$ini = Join-Path $here 'options.ini'\r\n",
            "$opt = @{ frame_rate = '60'; stream_budget = 'default' }\r\n",
            "if (Test-Path $ini) {\r\n",
            "    foreach ($line in Get-Content $ini) {\r\n",
            "        $t = ($line -replace '[;#].*$', '').Trim()\r\n",
            "        if (-not $t) { continue }\r\n",
            "        $k, $v = $t -split '=', 2 | ForEach-Object { $_.Trim().ToLowerInvariant() }\r\n",
            "        if ($null -ne $v -and $opt.ContainsKey($k)) { $opt[$k] = $v }\r\n",
            "    }\r\n",
            "}\r\n",
            "if ($opt['frame_rate'] -notin '30', '40', '60') { $opt['frame_rate'] = '60' }\r\n",
            "if ($opt['stream_budget'] -notmatch '^(default|[1-9][0-9]{0,6})$') { $opt['stream_budget'] = 'default' }\r\n",
            "\r\n",
            "Get-ChildItem env:LARP_* -ErrorAction SilentlyContinue | ForEach-Object { Remove-Item \"env:$($_.Name)\" }\r\n",
            "# Set only for a larp build with its own multiplayer; here it would switch AmericasM off.\r\n",
            "Remove-Item env:CTA_MP_HOST_UI_ACTIVE -ErrorAction SilentlyContinue\r\n",
            "$env:LARP_CACHE_DIR = Join-Path $here 'cache'\r\n",
            "$env:LARP_DATA_DIR = Join-Path $here 'data-mp'\r\n",
            "$env:AMERICASM_DATA_DIR = $env:LARP_DATA_DIR\r\n",
            "$env:LARP_FRAME_RATE = $opt['frame_rate']\r\n",
            "$env:LARP_DLSS_PATH = Join-Path $bin 'dlss'\r\n",
            "$env:LARP_FSR_PATH = Join-Path $bin 'fsr'\r\n",
            "$env:LARP_DS_TRIGGERS = '1'\r\n",
            "$env:LARP_PROMPTS = 'auto'\r\n",
            "$env:LARP_LMB_MELEE = '1'\r\n",
            "$env:AMERICASM_MP = '1'\r\n",
            "$env:CTA_MP = '1'\r\n",
            "$env:LARP_MP = '0'\r\n",
            "\r\n",
            "$logs = Join-Path $here 'logs'\r\n",
            "New-Item -ItemType Directory -Force $env:LARP_CACHE_DIR, $env:LARP_DATA_DIR, $logs | Out-Null\r\n",
            "$spSettings = Join-Path $here 'data\\7952987A\\settings.ini'\r\n",
            "$mpSettings = Join-Path $env:LARP_DATA_DIR '7952987A\\settings.ini'\r\n",
            "if ((-not (Test-Path $mpSettings)) -and (Test-Path $spSettings)) {\r\n",
            "    New-Item -ItemType Directory -Force (Split-Path -Parent $mpSettings) | Out-Null\r\n",
            "    Copy-Item -Path $spSettings -Destination $mpSettings -Force -ErrorAction SilentlyContinue\r\n",
            "}\r\n",
            "$log = Join-Path $logs 'americasm-play.log'\r\n",
            "Set-Location $here\r\n",
            "$args_ = @('run', \"`\"$title`\"\", '--execute')\r\n",
            "Write-Host \"[AmericasM] Isolated MP data: $($env:LARP_DATA_DIR) (SP data\\ untouched)\"\r\n",
            "$hostExe = 'larp.exe', 'vodka.exe', 'victory.exe' | ForEach-Object { Join-Path $bin $_ } | Where-Object { Test-Path $_ } | Select-Object -First 1\r\n",
            "if (-not $hostExe) { throw \"no host runtime (larp.exe, vodka.exe or victory.exe) in $bin\" }\r\n",
            "# VODKA refuses a cache inside its own folder.\r\n",
            "if ((Split-Path -Leaf $hostExe) -eq 'vodka.exe' -and $env:LOCALAPPDATA) {\r\n",
            "    $env:LARP_CACHE_DIR = Join-Path $env:LOCALAPPDATA 'AmericasM\\data-mp\\host-cache\\vodka'\r\n",
            "    New-Item -ItemType Directory -Force $env:LARP_CACHE_DIR | Out-Null\r\n",
            "    # Up to 3.1.1 the cache was in the game folder: move it over once so it is not built again.\r\n",
            "    $oldCache = Join-Path $here 'cache'\r\n",
            "    if ((Test-Path $oldCache) -and -not (Get-ChildItem -Force $env:LARP_CACHE_DIR | Select-Object -First 1)) {\r\n",
            "        Get-ChildItem -Force $oldCache | ForEach-Object { Move-Item -LiteralPath $_.FullName -Destination $env:LARP_CACHE_DIR -ErrorAction SilentlyContinue }\r\n",
            "    }\r\n",
            "}\r\n",
            "# Hosts that take --console pick Series X or Series S from it (Series X unless -SeriesS).\r\n",
            "$hostText = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($hostExe))\r\n",
            "if ($hostText.Contains('--console series-s') -or ($hostText.Contains('console') -and $hostText.Contains('series-x') -and $hostText.Contains('series-s'))) {\r\n",
            "    $console = if ($SeriesS) { 'series-s' } else { 'series-x' }\r\n",
            "    $args_ += @('--console', $console)\r\n",
            "}\r\n",
            "if ($opt['stream_budget'] -ne 'default' -and ((Split-Path -Leaf $hostExe) -ne 'victory.exe' -or $hostText.Contains('stream-budget'))) {\r\n",
            "    $args_ += @('--stream-budget', $opt['stream_budget'])\r\n",
            "}\r\n",
            "$hostText = $null\r\n",
            "$args_ += '--'\r\n",
            "if (-not $Intro) { $args_ += '-skipToIIS' }\r\n",
            "if ((Split-Path -Leaf $hostExe) -eq 'victory.exe') {\r\n",
            "    $env:VICTORY_DATA_DIR = $env:LARP_DATA_DIR\r\n",
            "    $env:VICTORY_CACHE_DIR = $env:LARP_CACHE_DIR\r\n",
            "    $env:VICTORY_FRAME_RATE = $env:LARP_FRAME_RATE\r\n",
            "}\r\n",
            "$p = Start-Process -FilePath $hostExe -ArgumentList $args_ -NoNewWindow -PassThru `\r\n",
            "    -RedirectStandardOutput $log -RedirectStandardError \"$log.err\"\r\n",
            "$null = $p.Handle\r\n",
            "$p.WaitForExit()\r\n",
            "if (Test-Path \"$log.err\") {\r\n",
            "    Get-Content \"$log.err\" | Add-Content $log\r\n",
            "    Remove-Item -LiteralPath \"$log.err\" -ErrorAction SilentlyContinue\r\n",
            "}\r\n",
            "exit $p.ExitCode\r\n",
        );
        atomic_write(&ps1_path, ps1.as_bytes())?;
    }

    let script = "@echo off\r\n\
setlocal\r\n\
set \"TARGET_DIR=%~dp0\"\r\n\
if \"%TARGET_DIR:~-1%\"==\"\\\" set \"TARGET_DIR=%TARGET_DIR:~0,-1%\"\r\n\
cd /d \"%TARGET_DIR%\"\r\n\
set CTA_MP=1\r\n\
set AMERICASM_MP=1\r\n\
set \"CTA_MP_HOST_UI_ACTIVE=\"\r\n\
set LARP_MP=0\r\n\
set \"LARP_DATA_DIR=%TARGET_DIR%\\data-mp\"\r\n\
set \"AMERICASM_DATA_DIR=%TARGET_DIR%\\data-mp\"\r\n\
set \"VICTORY_DATA_DIR=%TARGET_DIR%\\data-mp\"\r\n\
if exist \"%TARGET_DIR%\\AmericasM-Setup.exe\" (\r\n\
  start \"\" \"%TARGET_DIR%\\AmericasM-Setup.exe\" --launch --target \"%TARGET_DIR%\"\r\n\
  exit /b 0\r\n\
)\r\n\
if exist \"%TARGET_DIR%\\bin\\launch-americasm.ps1\" (\r\n\
  powershell -NoProfile -ExecutionPolicy Bypass -File \"%TARGET_DIR%\\bin\\launch-americasm.ps1\" %*\r\n\
  if errorlevel 1 pause\r\n\
  exit /b %errorlevel%\r\n\
)\r\n\
set \"HOST_EXE=\"\r\n\
for %%H in (bin\\larp.exe bin\\vodka.exe bin\\victory.exe larp.exe vodka.exe victory.exe) do (\r\n\
  if not defined HOST_EXE if exist \"%TARGET_DIR%\\%%H\" set \"HOST_EXE=%TARGET_DIR%\\%%H\"\r\n\
)\r\n\
if defined HOST_EXE if exist \"%TARGET_DIR%\\game-dir.txt\" (\r\n\
  set /p GAME_DIR=<\"%TARGET_DIR%\\game-dir.txt\"\r\n\
  call \"%%HOST_EXE%%\" run \"%%GAME_DIR%%\\game_scarlett_master.exe\" --execute -- -skipToIIS\r\n\
  if errorlevel 1 pause\r\n\
  exit /b %errorlevel%\r\n\
)\r\n\
echo Could not find host runtime launcher in \"%TARGET_DIR%\" or \"%TARGET_DIR%\\bin\\\".\r\n\
pause\r\n\
exit /b 1\r\n";

    atomic_write(&launcher_path, script.as_bytes())?;
    Ok(launcher_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "americasm_locator_{label}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn auto_detect_finds_all_supported_runners_including_localappdata_vodka_and_skips_game_exe() {
        let root = fresh_dir("all_runners");
        let local_appdata = root.join("LocalAppData");
        let roaming = root.join("Roaming");
        let program_files = root.join("ProgramFiles");
        let user_profile = root.join("UserProfile");
        let drive_c = root.join("DriveC");

        // Create 80 alphabetical decoy folders inside LocalAppData before `VODKA` to verify
        // direct known-runner probing never truncates `VODKA`.
        for i in 0..80 {
            fs::create_dir_all(local_appdata.join(format!("App_{i:03}"))).unwrap();
        }
        // 1. VODKA in `%LOCALAPPDATA%\VODKA\vodka.exe`
        let vodka_dir = local_appdata.join("VODKA");
        fs::create_dir_all(&vodka_dir).unwrap();
        fs::write(vodka_dir.join("vodka.exe"), b"MZ").unwrap();

        // 2. larp in `C:\Games\LarpBuild\bin\larp.exe`
        let larp_bin_dir = drive_c.join("Games").join("LarpBuild");
        fs::create_dir_all(larp_bin_dir.join("bin")).unwrap();
        fs::write(larp_bin_dir.join("bin").join("larp.exe"), b"MZ").unwrap();

        // 3. larp directly at root in `%USERPROFILE%\Desktop\LarpDirect\larp.exe`
        let larp_direct_dir = user_profile.join("Desktop").join("LarpDirect");
        fs::create_dir_all(&larp_direct_dir).unwrap();
        fs::write(larp_direct_dir.join("larp.exe"), b"MZ").unwrap();

        // 4. OceanDrive (`victory.exe`) in `%ProgramFiles%\OceanDrive`
        let oceandrive_dir = program_files.join("OceanDrive");
        fs::create_dir_all(&oceandrive_dir).unwrap();
        fs::write(oceandrive_dir.join("victory.exe"), b"MZ").unwrap();

        // 5. Hyperport (`hyperport.exe`) in `%LOCALAPPDATA%\Programs\Hyperport`
        let hyperport_dir = local_appdata.join("Programs").join("Hyperport");
        fs::create_dir_all(&hyperport_dir).unwrap();
        fs::write(hyperport_dir.join("hyperport.exe"), b"MZ").unwrap();

        // 6. Ravana (`ravana.exe`) in `%USERPROFILE%\Downloads\RavanaBuild`
        let ravana_dir = user_profile.join("Downloads").join("RavanaBuild");
        fs::create_dir_all(&ravana_dir).unwrap();
        fs::write(ravana_dir.join("ravana.exe"), b"MZ").unwrap();

        // 7. Custom user runner declared via `%LOCALAPPDATA%\AmericasM\americasm-hosts.toml`
        let am_dir = local_appdata.join("AmericasM");
        fs::create_dir_all(&am_dir).unwrap();
        fs::write(
            am_dir.join(crate::host::HOSTS_FILE_NAME),
            "[[host]]\nname = \"customfork\"\nexe = \"customfork.exe\"\n",
        )
        .unwrap();
        let custom_dir = drive_c.join("Games").join("CustomForkBuild");
        fs::create_dir_all(&custom_dir).unwrap();
        fs::write(custom_dir.join("customfork.exe"), b"MZ").unwrap();

        // 8. Raw game files folder holding `game_scarlett_master.exe` MUST be skipped. Discovery
        // goes by file names and never opens an executable, so the file need not be the real
        // 120 MB for the check to mean the same. The folder also has the `mods\` folder that
        // makes any program beside it a host runtime, so only the title executable being left
        // out of the programs keeps it from being offered.
        let raw_game_dir = drive_c.join("Games").join("TitleFiles");
        fs::create_dir_all(raw_game_dir.join("mods")).unwrap();
        fs::write(raw_game_dir.join(crate::game_dir::GAME_EXE_FILENAME), b"MZ").unwrap();
        // The same layout with any other program IS a host runtime folder: the control that
        // shows the folder above is left out because of its executable, nothing else.
        let modded_dir = drive_c.join("Games").join("SomeModdedBuild");
        fs::create_dir_all(modded_dir.join("mods")).unwrap();
        fs::write(modded_dir.join("somehost.exe"), b"MZ").unwrap();

        let env = AutoDetectEnv {
            exe_dir: None,
            cwd: None,
            user_profile: Some(user_profile),
            local_app_data: Some(local_appdata),
            app_data: Some(roaming),
            program_files: vec![program_files],
            drive_roots: vec![drive_c],
            extra_hints: Vec::new(),
        };

        let found = discover_install_candidates(&env);
        let _ = fs::remove_dir_all(&root);

        for expected in [
            &vodka_dir,
            &larp_bin_dir,
            &larp_direct_dir,
            &oceandrive_dir,
            &hyperport_dir,
            &ravana_dir,
            &custom_dir,
        ] {
            assert!(
                found.contains(expected),
                "expected auto-detect to find {} in {found:?}",
                expected.display()
            );
        }
        assert!(
            found.contains(&modded_dir),
            "a folder with `mods\\` and a program must be offered: {found:?}"
        );
        assert!(
            !found.contains(&raw_game_dir),
            "raw game files folder (game_scarlett_master.exe) must never appear as a host runner"
        );
    }
}
