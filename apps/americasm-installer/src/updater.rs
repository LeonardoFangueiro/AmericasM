//! Mandatory Ed25519 + BLAKE3 signed GitHub Releases auto-updater (`americasm-installer`).
//!
//! Security guarantees:
//! - Zero `unsafe` code (`#![deny(unsafe_code)]` inherited from crate root).
//! - Queries `https://api.github.com/repos/Vonsek/AmericasM/releases/latest` over strict TLS
//!   (`WINHTTP_FLAG_SECURE`, `2 MiB` cap, `User-Agent: AmericasM-Updater`).
//! - Enforces strict HTTPS download host allowlist (`github.com`, `objects.githubusercontent.com`,
//!   `release-assets.githubusercontent.com`) on every initial URL and redirect hop.
//! - Downloads into an isolated staging temp dir and verifies **Ed25519 signature + BLAKE3 hash**
//!   on EVERY artifact BEFORE modifying any installed file.
//! - Atomically swaps verified binaries (with Windows `.old` rename-swap fallback for running
//!   executables, cleaning stale `.old` files on next launch) and rolls back cleanly on any I/O
//!   failure.
//! - NEVER reads or writes `<target>/data/` (singleplayer save directory).

use std::cmp::Ordering;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use americasm_proto::{AsiReleaseSignature, decode_ed25519_pubkey_hex, verify_asi_bytes};

use crate::winhttp::{
    GITHUB_API_ALLOWED_HOSTS, GITHUB_ASSET_ALLOWED_HOSTS, https_get_bytes,
    validate_allowed_https_url,
};
use crate::{
    ASI_FILENAME, ASI_SIDECAR_FILENAME, DATA_MP_SUBDIR, ENABLED_MARKER_FILENAME,
    INSTALL_RECEIPT_FILENAME, InstallerError, MAX_ASI_BYTES, MODS_SUBDIR, compare_semver,
    ensure_outside_sp_data, escape_json, inspect_install, is_symlink_or_reparse_point,
    validate_target_dir,
};

/// Canonical GitHub Releases API endpoint for latest AmericasM client release.
pub const DEFAULT_GITHUB_RELEASES_URL: &str =
    "https://api.github.com/repos/Vonsek/AmericasM/releases/latest";

/// Installed client version marker written in `<target>/americasm_version.txt`.
pub const VERSION_FILENAME: &str = "americasm_version.txt";
/// The fresh start of 2026-12-11: version numbers restarted at 1.0.0 (release line 2). Every
/// install from this line writes this marker next to the version file; an install without it is
/// from the old line (1.1.x, 2.0.0, 3.0.0 builds) and always counts as older than any release of
/// this line, whatever its number.
pub const RELEASE_LINE_FILENAME: &str = "americasm_release_line.txt";
/// The release line this build belongs to (see [`RELEASE_LINE_FILENAME`]).
pub const RELEASE_LINE: u32 = 2;

/// `true` when `target_dir` holds an AmericasM install from before the fresh start: it has a
/// version file or signed module but no release-line marker of this line.
pub fn install_is_old_line(target_dir: &Path) -> bool {
    let installed = target_dir.join(VERSION_FILENAME).is_file()
        || target_dir
            .join(MODS_SUBDIR)
            .join(ASI_SIDECAR_FILENAME)
            .is_file();
    if !installed {
        return false;
    }
    let line = fs::read_to_string(target_dir.join(RELEASE_LINE_FILENAME))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok());
    line.is_none_or(|l| l < RELEASE_LINE)
}
/// Optional runtime AOB signatures catalog installed alongside the client.
pub const SIGNATURES_TOML_FILENAME: &str = "americasm-signatures.toml";
/// Detached signature sidecar for `americasm-signatures.toml`.
pub const SIGNATURES_TOML_SIG_FILENAME: &str = "americasm-signatures.toml.sig.json";
/// Optional self-updating installer binary filename.
pub const SETUP_EXE_FILENAME: &str = "AmericasM-Setup.exe";
/// Detached signature sidecar for `AmericasM-Setup.exe`.
pub const SETUP_EXE_SIG_FILENAME: &str = "AmericasM-Setup.exe.sig.json";

/// Maximum GitHub Releases JSON response accepted (`2 MiB`).
pub const MAX_GITHUB_RELEASE_JSON_BYTES: usize = 2 * 1024 * 1024;
/// Maximum detached signature JSON file size (`64 KiB`).
pub const MAX_SIG_FILE_BYTES: usize = 64 * 1024;
/// Maximum `americasm-signatures.toml` size (`256 KiB`).
pub const MAX_SIGNATURES_TOML_BYTES: usize = 256 * 1024;
/// Maximum `americasm_version.txt` size (`128` bytes).
pub const MAX_VERSION_FILE_BYTES: usize = 128;

static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

/// One downloadable release asset parsed from GitHub Releases JSON.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitHubReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
}

/// Latest GitHub release metadata (`tag_name` + release assets).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitHubRelease {
    pub tag_name: String,
    pub version: String,
    pub assets: Vec<GitHubReleaseAsset>,
    /// Published before the fresh start ([`FRESH_START_PUBLISHED_AT`]): a release of the old
    /// line (1.0.0 to 2.0.0 of 2026-12-08/09). Its number may be higher than a new release's,
    /// so it is never offered, installed or used as a fallback.
    pub old_line: bool,
}

/// Releases published before this time belong to the old release line. Version numbers restarted
/// at 1.0.0 on this day, so an old `v1.1.6` must never count as newer than a new `v1.0.0`.
pub const FRESH_START_PUBLISHED_AT: &str = "2026-12-11T00:00:00Z";

/// Result of checking GitHub Releases against the locally installed version.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitHubUpdateCheck {
    pub current_version: String,
    pub latest_version: String,
    pub tag_name: String,
    pub update_available: bool,
    pub release: GitHubRelease,
    /// Set when the newest release was published without its signed files and an older
    /// complete release was picked instead: the version that was skipped.
    pub skipped_incomplete_version: Option<String>,
}

/// Which releases the updater follows.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum UpdateChannel {
    /// Only full releases (the "Latest" release on GitHub).
    #[default]
    Stable,
    /// Full releases plus the experimental builds that every push to the development branch
    /// publishes as GitHub pre-releases. The newest of the two is installed.
    Experimental,
}

impl UpdateChannel {
    /// The value stored in [`UPDATE_CHANNEL_FILENAME`].
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Experimental => "experimental",
        }
    }

    /// Reads a stored value; anything unknown is the stable channel.
    pub fn parse(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("experimental") {
            Self::Experimental
        } else {
            Self::Stable
        }
    }
}

/// Holds the chosen update channel, in `%LOCALAPPDATA%\AmericasM\AmericasM.app\`.
pub const UPDATE_CHANNEL_FILENAME: &str = "update-channel.txt";
/// Overrides the stored update channel (`stable` or `experimental`).
pub const UPDATE_CHANNEL_ENV: &str = "AMERICASM_UPDATE_CHANNEL";

/// Where the chosen update channel is kept.
pub fn update_channel_path() -> Option<PathBuf> {
    crate::AppDataLayout::resolve().map(|layout| layout.app_dir.join(UPDATE_CHANNEL_FILENAME))
}

/// The update channel the player picked (stable when nothing was picked).
pub fn read_update_channel() -> UpdateChannel {
    if let Ok(v) = std::env::var(UPDATE_CHANNEL_ENV)
        && !v.trim().is_empty()
    {
        return UpdateChannel::parse(&v);
    }
    update_channel_path()
        .and_then(|path| {
            let meta = fs::symlink_metadata(&path).ok()?;
            if is_symlink_or_reparse_point(&meta) || !meta.is_file() || meta.len() > 64 {
                return None;
            }
            fs::read_to_string(path).ok()
        })
        .map_or(UpdateChannel::Stable, |raw| UpdateChannel::parse(&raw))
}

/// Saves the update channel. The next update check (Play, or Verify & repair) follows it.
pub fn save_update_channel(channel: UpdateChannel) -> Result<PathBuf, InstallerError> {
    let path = update_channel_path().ok_or_else(|| {
        InstallerError::Manifest("no AppData folder to keep the update channel in".to_owned())
    })?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(&path)
        && is_symlink_or_reparse_point(&meta)
    {
        return Err(InstallerError::Manifest(
            "update-channel.txt is a link; refusing to write through it".to_owned(),
        ));
    }
    fs::write(&path, format!("{}\n", channel.as_str()))?;
    Ok(path)
}

/// `true` for the version of an experimental build (`3.1.3-exp.42`).
pub fn is_experimental_version(version: &str) -> bool {
    let v = version.trim();
    let v = v.split_once('+').map_or(v, |(core, _)| core);
    v.split_once('-')
        .is_some_and(|(_, pre)| pre.split('.').next() == Some("exp"))
}

/// Whether `release_version` should replace `installed_version` on `channel`: a newer version,
/// or, on the stable channel, any full release when an experimental build is installed (the way
/// back from the experimental channel, even though the build's number is higher).
pub fn channel_wants_release(
    channel: UpdateChannel,
    release_version: &str,
    installed_version: &str,
) -> bool {
    match compare_semver(release_version, installed_version) {
        Ordering::Greater => true,
        Ordering::Equal => false,
        Ordering::Less => {
            channel == UpdateChannel::Stable
                && is_experimental_version(installed_version)
                && !is_experimental_version(release_version)
        }
    }
}

/// Draft / pre-release flags of one release in GitHub Releases JSON.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ReleaseFlags {
    draft: bool,
    prerelease: bool,
}

/// Verified artifact bundle staged in memory / temp dir prior to atomic install swap.
#[derive(Clone, Debug)]
pub struct StagedUpdatePayload {
    pub version: String,
    pub asi_asset_name: String,
    pub asi_bytes: Vec<u8>,
    pub asi_sig_json: String,
    pub signatures_toml: Option<(Vec<u8>, String)>,
    pub setup_exe: Option<(Vec<u8>, String)>,
    /// The pass-through library (`americasm_proxy.dll`) and its signature, for a host without a
    /// mod loader. Required when the host needs it.
    pub load_proxy: Option<(Vec<u8>, String)>,
}

/// Summary of an applied signed auto-update.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpdateApplyReport {
    pub previous_version: String,
    pub installed_version: String,
    pub updated_asi: bool,
    pub updated_signatures_toml: bool,
    pub updated_setup_exe: bool,
    pub asi_blake3_hex: String,
}

/// Reads the locally installed AmericasM version from `<target>/americasm_version.txt`,
/// falling back to the installed sidecar version or `CARGO_PKG_VERSION`.
pub fn read_installed_version(target_dir: &Path) -> String {
    let ver_path = target_dir.join(VERSION_FILENAME);
    if let Ok(meta) = fs::symlink_metadata(&ver_path)
        && !is_symlink_or_reparse_point(&meta)
        && meta.is_file()
        && let Ok(f) = File::open(&ver_path)
    {
        let mut buf = Vec::new();
        if f.take(MAX_VERSION_FILE_BYTES as u64)
            .read_to_end(&mut buf)
            .is_ok()
            && let Ok(s) = String::from_utf8(buf)
        {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.strip_prefix('v').unwrap_or(trimmed).to_owned();
            }
        }
    }
    if let Ok(st) = inspect_install(target_dir, None)
        && let Some(ver) = st.version
        && !ver.trim().is_empty()
    {
        return ver
            .trim()
            .strip_prefix('v')
            .unwrap_or(ver.trim())
            .to_owned();
    }
    env!("CARGO_PKG_VERSION").to_owned()
}

/// The file a leftover copy belongs to, when `name` is one of the leftovers this installer's
/// own file writes leave: `<name>.old` and `<name>.old<digits>` (a swap of a file the game
/// still holds, and the old-copy name of Setups before 1.0.0), `<name>.bak.<pid>.<seq>` (a
/// replaced file still in use), `<name>.stage.<pid>.<seq>` (a staged file of a transaction cut
/// short) and `<name>.tmp.<pid>.<seq>.<hex>` (an atomic write cut short). Returns the name in
/// lowercase. Other mods use the same suffixes in the same folders, so callers only accept
/// names of files this installer writes.
fn leftover_base(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let hex = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit());
    let two_numbers = |tail: &str| {
        tail.split_once('.')
            .is_some_and(|(pid, seq)| digits(pid) && digits(seq))
    };
    if let Some((base, tail)) = lower.rsplit_once(".old")
        && (tail.is_empty() || digits(tail))
    {
        return Some(base.to_owned());
    }
    for marker in [".bak.", ".stage."] {
        if let Some((base, tail)) = lower.rsplit_once(marker)
            && two_numbers(tail)
        {
            return Some(base.to_owned());
        }
    }
    if let Some((base, tail)) = lower.rsplit_once(".tmp.") {
        let parts: Vec<&str> = tail.split('.').collect();
        if parts.len() == 3 && digits(parts[0]) && digits(parts[1]) && hex(parts[2]) {
            return Some(base.to_owned());
        }
    }
    None
}

/// Names (any case) of the files this installer writes into the game folder, its `mods\`,
/// `bin\` and `data-mp\` folders and the host's mod folders. Only leftovers of these are cleaned up.
fn own_file_names() -> [&'static str; 19] {
    [
        ASI_FILENAME,
        ASI_SIDECAR_FILENAME,
        crate::host::ASI_AS_DLL_FILENAME,
        ENABLED_MARKER_FILENAME,
        VERSION_FILENAME,
        RELEASE_LINE_FILENAME,
        SIGNATURES_TOML_FILENAME,
        SIGNATURES_TOML_SIG_FILENAME,
        SETUP_EXE_FILENAME,
        SETUP_EXE_SIG_FILENAME,
        crate::program::PROGRAM_EXE_FILENAME,
        crate::program::PROGRAM_EXE_SIG_FILENAME,
        crate::PROXY_RELEASE_SIG_FILENAME,
        crate::LAUNCHER_CMD_FILENAME,
        crate::locator::LAUNCHER_PS1_FILENAME,
        UPDATE_JOURNAL_FILENAME,
        INSTALL_RECEIPT_FILENAME,
        RELEASE_FLOOR_FILENAME,
        crate::program::INSTALL_RECORD_FILENAME,
    ]
}

/// `true` for a leftover copy of one of our files (see [`leftover_base`]). Exposed for tests.
#[doc(hidden)]
pub fn is_installer_backup(name: &str) -> bool {
    leftover_base(name).is_some_and(|base| {
        own_file_names()
            .iter()
            .any(|file| file.eq_ignore_ascii_case(&base))
    })
}

/// Removes the leftovers ([`is_installer_backup`]) of an earlier update or install: in the game
/// folder, `mods\`, `bin\`, and the folders the detected host loads mods from (with the folder
/// of the host program, where a leftover of the pass-through library is removed only when its
/// content shows it is ours). An interrupted update is finished or undone first
/// ([`recover_interrupted_update`]); when that fails nothing is removed, so its backups stay
/// for the next attempt. Never traverses symlinks or touches `<target>/data/`.
pub fn cleanup_stale_old_files(target_dir: &Path) -> io::Result<usize> {
    let local_appdata = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    cleanup_stale_old_files_with(target_dir, local_appdata.as_deref())
}

/// [`cleanup_stale_old_files`] with `%LOCALAPPDATA%` passed in.
pub fn cleanup_stale_old_files_with(
    target_dir: &Path,
    local_appdata: Option<&Path>,
) -> io::Result<usize> {
    recover_interrupted_update(target_dir).map_err(|e| match e {
        InstallerError::Io(err) => err,
        other => io::Error::other(other.to_string()),
    })?;
    let mut dirs: Vec<PathBuf> = vec![
        target_dir.to_path_buf(),
        target_dir.join(MODS_SUBDIR),
        target_dir.join("bin"),
        target_dir.join(DATA_MP_SUBDIR),
    ];
    let mut proxy_dirs: Vec<PathBuf> = vec![target_dir.to_path_buf(), target_dir.join("bin")];
    if let Some(profile) = crate::host::detect_host_in(target_dir, local_appdata) {
        for (dir, _) in profile.extra_mod_locations(target_dir, local_appdata) {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        let exe_dir = profile.exe_dir();
        if !proxy_dirs.contains(&exe_dir) {
            proxy_dirs.push(exe_dir);
        }
    }
    let mut removed = 0usize;
    let mut remove = |dir: &Path, path: &Path| {
        let Ok(emeta) = fs::symlink_metadata(path) else {
            return;
        };
        let inside = if path.starts_with(target_dir) {
            ensure_outside_sp_data(target_dir, path).is_ok()
        } else {
            ensure_outside_sp_data(dir, path).is_ok()
        };
        if !is_symlink_or_reparse_point(&emeta)
            && emeta.is_file()
            && inside
            && fs::remove_file(path).is_ok()
        {
            removed += 1;
        }
    };
    let list = |dir: &Path| -> Vec<(PathBuf, String)> {
        let Ok(meta) = fs::symlink_metadata(dir) else {
            return Vec::new();
        };
        if is_symlink_or_reparse_point(&meta) || !meta.is_dir() {
            return Vec::new();
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|e| {
                let path = e.path();
                let name = path.file_name()?.to_str()?.to_owned();
                Some((path, name))
            })
            .collect()
    };
    for dir in &dirs {
        for (path, name) in list(dir) {
            if is_installer_backup(&name) {
                remove(dir, &path);
            }
        }
    }
    // Leftovers of the pass-through library carry a system library's name: only ours go.
    for dir in &proxy_dirs {
        for (path, name) in list(dir) {
            let is_proxy_leftover = leftover_base(&name).is_some_and(|base| {
                crate::host::PROXY_FILE_NAMES
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(&base))
            });
            if is_proxy_leftover
                && crate::host::read_file_capped(&path, crate::host::MAX_PROXY_SCAN_BYTES)
                    .is_some_and(|b| crate::host::is_own_proxy(&b))
            {
                remove(dir, &path);
            }
        }
    }
    Ok(removed)
}

/// Decision produced before downloading a GitHub release for `target_dir`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UpdatePlanAction {
    /// Every installed artifact is cryptographically verified and already at/above the target release.
    AlreadyCurrent {
        version: String,
        asi_blake3_hex: String,
    },
    /// A newer release is available or `force` was requested.
    Update {
        current_version: String,
        target_version: String,
    },
    /// Existing install is missing or damaged and must be repaired even if the release version matches.
    Repair {
        known_version: Option<String>,
        target_version: String,
        reason: String,
    },
    /// No verified install exists in the target directory yet.
    Install {
        target_version: String,
        reason: String,
    },
}

/// Evaluates whether `target_dir` is already current for `latest_release`, or needs an update,
/// repair, or fresh install, using the full signed install check
/// ([`crate::inspect_signed_install_state`]).
pub fn plan_signed_update_for_release(
    target_dir: &Path,
    expected_pubkey_hex: &str,
    latest_release: &GitHubRelease,
    force: bool,
) -> Result<UpdatePlanAction, InstallerError> {
    let install_state = crate::inspect_signed_install_state(target_dir, expected_pubkey_hex)?;
    Ok(plan_signed_update_from_state(
        &install_state,
        latest_release,
        force,
        read_update_channel(),
    ))
}

fn plan_signed_update_from_state(
    install_state: &crate::SignedInstallState,
    latest_release: &GitHubRelease,
    force: bool,
    channel: UpdateChannel,
) -> UpdatePlanAction {
    match install_state {
        crate::SignedInstallState::Current {
            version,
            asi_blake3_hex,
        } => {
            let update_available = channel_wants_release(channel, &latest_release.version, version);
            if !force && !update_available {
                UpdatePlanAction::AlreadyCurrent {
                    version: version.clone(),
                    asi_blake3_hex: asi_blake3_hex.clone(),
                }
            } else {
                UpdatePlanAction::Update {
                    current_version: version.clone(),
                    target_version: latest_release.version.clone(),
                }
            }
        }
        crate::SignedInstallState::Repairable {
            known_version,
            reason,
        } => UpdatePlanAction::Repair {
            known_version: known_version.clone(),
            target_version: latest_release.version.clone(),
            reason: reason.clone(),
        },
        crate::SignedInstallState::Unknown { reason } => UpdatePlanAction::Install {
            target_version: latest_release.version.clone(),
            reason: reason.clone(),
        },
    }
}

/// Queries GitHub Releases (`https://api.github.com/repos/Vonsek/AmericasM/releases/latest` by
/// default) over strict WinHTTP TLS and compares the latest tag against `current_version`, on the
/// update channel the player picked ([`read_update_channel`]).
pub fn check_github_latest_release(
    current_version: &str,
    api_url: Option<&str>,
) -> Result<GitHubUpdateCheck, InstallerError> {
    check_github_release_for_channel(current_version, api_url, read_update_channel())
}

/// [`check_github_latest_release`] for an explicit update channel. The experimental channel
/// reads the release list (pre-releases included) and falls back to the stable check when the
/// list cannot be read.
pub fn check_github_release_for_channel(
    current_version: &str,
    api_url: Option<&str>,
    channel: UpdateChannel,
) -> Result<GitHubUpdateCheck, InstallerError> {
    let url = api_url.unwrap_or(DEFAULT_GITHUB_RELEASES_URL);
    if channel == UpdateChannel::Experimental
        && let Some(list_url) = release_list_url_for(url)
        && let Ok(list_raw) = fetch_release_json(&list_url)
        && let Ok(check) = resolve_experimental_release_check(current_version, &list_raw)
    {
        return Ok(check);
    }
    match fetch_release_json(url) {
        Ok(latest_raw) => {
            resolve_github_release_check(current_version, &latest_raw, || {
                match release_list_url_for(url) {
                    Some(list_url) => fetch_release_json(&list_url),
                    None => Err(InstallerError::Manifest(
                        "release list fallback URL is unavailable for this endpoint".to_owned(),
                    )),
                }
            })
        }
        Err(api_err) => {
            if is_github_rate_limit_error(&api_err)
                && let Some(direct_sig_url) = direct_latest_asi_sig_url_for(url)
                && let Ok(sig_raw) = https_get_bytes(
                    &direct_sig_url,
                    GITHUB_ASSET_ALLOWED_HOSTS,
                    "application/octet-stream",
                    MAX_SIG_FILE_BYTES,
                    Duration::from_secs(10),
                )
                && let Ok(sig_text) = String::from_utf8(sig_raw)
                && let Ok(check) =
                    resolve_direct_sig_release_check(current_version, url, &sig_text)
            {
                return Ok(check);
            }
            Err(api_err)
        }
    }
}

/// Returns `true` when `err` indicates GitHub REST API rate-limiting (`HTTP 403` or `HTTP 429`).
pub fn is_github_rate_limit_error(err: &InstallerError) -> bool {
    let InstallerError::Manifest(msg) = err else {
        return false;
    };
    msg.contains("HTTP 403") || msg.contains("HTTP 429")
}

/// Maps `https://api.github.com/repos/<owner>/<repo>/releases/latest` to
/// `https://github.com/<owner>/<repo>` for non-API fallback downloads.
pub fn github_web_repo_base_for(api_latest_url: &str) -> Option<String> {
    let rest = api_latest_url.strip_prefix("https://api.github.com/repos/")?;
    let owner_repo = rest.strip_suffix("/releases/latest")?;
    let mut parts = owner_repo.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if parts.next().is_some()
        || owner.is_empty()
        || repo.is_empty()
        || !owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        || !repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return None;
    }
    Some(format!("https://github.com/{owner}/{repo}"))
}

/// Direct `github.com` release-download URL for the latest signed `americasm.asi.sig.json`
/// sidecar, bypassing `api.github.com`'s 60 req/hr unauthenticated IP rate limit.
pub fn direct_latest_asi_sig_url_for(api_latest_url: &str) -> Option<String> {
    let base = github_web_repo_base_for(api_latest_url)?;
    Some(format!("{base}/releases/latest/download/{ASI_SIDECAR_FILENAME}"))
}

/// Synthesizes a [`GitHubUpdateCheck`] from a direct-downloaded `americasm.asi.sig.json`
/// sidecar when `api.github.com` returns `HTTP 403`/`429`. Every downloaded artifact is still
/// verified against Ed25519 + BLAKE3 signatures before installation.
pub fn resolve_direct_sig_release_check(
    current_version: &str,
    api_latest_url: &str,
    asi_sig_json: &str,
) -> Result<GitHubUpdateCheck, InstallerError> {
    let repo_base = github_web_repo_base_for(api_latest_url).ok_or_else(|| {
        InstallerError::Manifest("direct release fallback unavailable for endpoint".to_owned())
    })?;
    let sig = AsiReleaseSignature::from_json(asi_sig_json)?;
    if sig.filename != ASI_FILENAME {
        return Err(InstallerError::Manifest(format!(
            "direct release sidecar targets unexpected artifact '{}'",
            sig.filename
        )));
    }
    let version = sig
        .version
        .trim()
        .strip_prefix('v')
        .unwrap_or(sig.version.trim())
        .to_owned();
    if version.is_empty()
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
    {
        return Err(InstallerError::Manifest(
            "direct release sidecar carries invalid version".to_owned(),
        ));
    }
    let tag_name = format!("v{version}");
    let dl_base = format!("{repo_base}/releases/download/{tag_name}");
    let asset = |name: &str| GitHubReleaseAsset {
        name: name.to_owned(),
        browser_download_url: format!("{dl_base}/{name}"),
    };
    let proxy_sig_name = format!("{}.sig.json", crate::PROXY_RELEASE_FILENAME);
    let release = GitHubRelease {
        tag_name: tag_name.clone(),
        version: version.clone(),
        old_line: false,
        assets: vec![
            asset(ASI_FILENAME),
            asset(ASI_SIDECAR_FILENAME),
            asset(SIGNATURES_TOML_FILENAME),
            asset(SIGNATURES_TOML_SIG_FILENAME),
            asset(crate::PROXY_RELEASE_FILENAME),
            asset(&proxy_sig_name),
            asset(SETUP_EXE_FILENAME),
            asset(SETUP_EXE_SIG_FILENAME),
        ],
    };
    let update_available = compare_semver(&release.version, current_version) == Ordering::Greater;
    Ok(GitHubUpdateCheck {
        current_version: current_version
            .trim()
            .strip_prefix('v')
            .unwrap_or(current_version.trim())
            .to_owned(),
        latest_version: release.version.clone(),
        tag_name,
        update_available,
        release,
        skipped_incomplete_version: None,
    })
}

/// Pure, testable core of [`check_github_latest_release`]: parses the `/releases/latest` JSON and
/// consults `fetch_list` if fallback to `/releases` is needed.
///
/// Guarantees:
/// - Never selects an `old_line` release or an incomplete (partial) release tag as an install
///   target, and never mistakes unavailable/incomplete assets for "already current".
/// - When the newest release is incomplete or from the old line, falls back to the newest
///   complete release of [`RELEASE_LINE`] from the release list; if none exists (or listing fails),
///   returns an explicit `InstallerError::Manifest` error.
pub fn resolve_github_release_check(
    current_version: &str,
    latest_raw: &str,
    mut fetch_list: impl FnMut() -> Result<String, InstallerError>,
) -> Result<GitHubUpdateCheck, InstallerError> {
    let mut release = parse_github_release_json(latest_raw)?;
    let mut skipped_incomplete_version = None;
    let mut list_error: Option<String> = None;
    // A release published without its signed files (only an archive, say) cannot be installed.
    // Fall back to the newest release that has the full signed set instead of failing.
    if !release_is_complete(&release) || release.old_line {
        match fetch_list().and_then(|list_raw| parse_github_release_list_json(&list_raw)) {
            Ok(list) => {
                if let Some(best) = newest_complete_release(&list) {
                    if !release.old_line {
                        skipped_incomplete_version = Some(release.version.clone());
                    }
                    release = best.clone();
                }
            }
            Err(err) => {
                list_error = Some(err.to_string());
            }
        }
    }
    if release.old_line {
        // Only releases from before the fresh start exist: nothing of this line to install.
        return Err(InstallerError::Manifest(format!(
            "GitHub release is missing required americasm.asi asset of release line {RELEASE_LINE} (newest is v{} from before the fresh start)",
            release.version
        )));
    }
    if !release_is_complete(&release) {
        let detail = match list_error {
            Some(err) => format!("; fallback release list lookup failed: {err}"),
            None => "; no complete fallback release is available".to_owned(),
        };
        return Err(InstallerError::Manifest(format!(
            "GitHub release v{} is incomplete (missing required signed release assets){detail}",
            release.version
        )));
    }
    let update_available =
        channel_wants_release(UpdateChannel::Stable, &release.version, current_version);
    Ok(GitHubUpdateCheck {
        current_version: current_version
            .trim()
            .strip_prefix('v')
            .unwrap_or(current_version.trim())
            .to_owned(),
        latest_version: release.version.clone(),
        tag_name: release.tag_name.clone(),
        update_available,
        release,
        skipped_incomplete_version,
    })
}

/// Pure core of the experimental channel: picks the newest complete release from the release
/// list JSON, experimental pre-releases included (a full release wins when its number is higher).
pub fn resolve_experimental_release_check(
    current_version: &str,
    list_raw: &str,
) -> Result<GitHubUpdateCheck, InstallerError> {
    let list = parse_github_release_list_json_for(list_raw, UpdateChannel::Experimental)?;
    let release = newest_complete_release(&list).cloned().ok_or_else(|| {
        InstallerError::Manifest(
            "no complete release or experimental build of this release line is available"
                .to_owned(),
        )
    })?;
    let update_available =
        channel_wants_release(UpdateChannel::Experimental, &release.version, current_version);
    Ok(GitHubUpdateCheck {
        current_version: current_version
            .trim()
            .strip_prefix('v')
            .unwrap_or(current_version.trim())
            .to_owned(),
        latest_version: release.version.clone(),
        tag_name: release.tag_name.clone(),
        update_available,
        release,
        skipped_incomplete_version: None,
    })
}

fn fetch_release_json(url: &str) -> Result<String, InstallerError> {
    let raw_bytes = https_get_bytes(
        url,
        GITHUB_API_ALLOWED_HOSTS,
        "application/vnd.github+json",
        MAX_GITHUB_RELEASE_JSON_BYTES,
        Duration::from_secs(10),
    )?;
    String::from_utf8(raw_bytes)
        .map_err(|_| InstallerError::Manifest("GitHub release JSON is not valid UTF-8".to_owned()))
}

/// Downloads the latest release assets from GitHub (strict HTTPS allowlist), verifies Ed25519 +
/// BLAKE3 signatures on every downloaded file inside an isolated staging temp dir, and atomically
/// swaps the verified artifacts into `target_dir`.
///
/// If `force == false` and the installation is already up to date, returns `Ok(None)` without
/// downloading or modifying any files.
pub fn perform_signed_github_update(
    target_dir: &Path,
    expected_pubkey_hex: &str,
    api_url: Option<&str>,
    force: bool,
) -> Result<Option<UpdateApplyReport>, InstallerError> {
    perform_signed_github_update_with_progress(
        target_dir,
        expected_pubkey_hex,
        api_url,
        force,
        |_, _| {},
    )
}

/// Same as [`perform_signed_github_update`], reporting live `(progress_pct, step_message)` updates
/// for the native GUI setup wizard and silent launcher splash.
pub fn perform_signed_github_update_with_progress(
    target_dir: &Path,
    expected_pubkey_hex: &str,
    api_url: Option<&str>,
    force: bool,
    mut on_progress: impl FnMut(u8, &str),
) -> Result<Option<UpdateApplyReport>, InstallerError> {
    validate_target_dir(target_dir)?;
    on_progress(10, "Preparing...");
    // An update cut short earlier is finished or undone first; if that fails, nothing else is
    // touched and the journal + recovery copies stay preserved.
    // This stops before any network access, so it must not read as a check that worked.
    ensure_update_recovered_for(target_dir, "update").map_err(|e| match e {
        InstallerError::UpdateApply(msg) => InstallerError::UpdateBlocked(msg),
        other => other,
    })?;
    let _ = cleanup_stale_old_files(target_dir);
    // Inspect the actual installed binaries against the release key (not just unsigned version
    // metadata or sidecars) so damaged or missing artifacts always trigger repair.
    let install_state = crate::inspect_signed_install_state(target_dir, expected_pubkey_hex)?;
    let current_version = match &install_state {
        crate::SignedInstallState::Current { version, .. } => version.clone(),
        crate::SignedInstallState::Repairable {
            known_version: Some(v),
            ..
        } => v.clone(),
        crate::SignedInstallState::Repairable {
            known_version: None,
            ..
        }
        | crate::SignedInstallState::Unknown { .. } => "0.0.0".to_owned(),
    };
    on_progress(18, "Checking for the latest version...");
    let channel = read_update_channel();
    let check = check_github_release_for_channel(&current_version, api_url, channel)?;
    match plan_signed_update_from_state(&install_state, &check.release, force, channel) {
        UpdatePlanAction::AlreadyCurrent { version, .. } => {
            on_progress(90, &format!("Already up to date (version {version})."));
            return Ok(None);
        }
        UpdatePlanAction::Repair {
            reason,
            target_version,
            ..
        } => {
            on_progress(
                24,
                &format!(
                    "Installed files need repair ({reason}); downloading version {target_version}..."
                ),
            );
        }
        UpdatePlanAction::Update { .. } | UpdatePlanAction::Install { .. } => {}
    }

    let found = match &check.skipped_incomplete_version {
        Some(skipped) => format!(
            "Found version {} (version {skipped} is not ready to download yet).",
            check.latest_version
        ),
        None => format!("Found version {}.", check.latest_version),
    };
    on_progress(28, &found);
    let asi_asset = find_asset(&check.release.assets, &["americasm.asi", ASI_FILENAME])
        .ok_or_else(|| {
            InstallerError::Manifest(
                "GitHub release is missing required americasm.asi asset".to_owned(),
            )
        })?;
    let asi_sig_asset = find_detached_sig_asset(&check.release.assets, &asi_asset.name)
        .ok_or_else(|| {
            InstallerError::Manifest(format!(
                "GitHub release is missing detached signature for '{}'",
                asi_asset.name
            ))
        })?;

    // Validate ALL candidate URLs against the strict HTTPS host allowlist BEFORE downloading.
    let _ =
        validate_allowed_https_url(&asi_asset.browser_download_url, GITHUB_ASSET_ALLOWED_HOSTS)?;
    let _ = validate_allowed_https_url(
        &asi_sig_asset.browser_download_url,
        GITHUB_ASSET_ALLOWED_HOSTS,
    )?;

    // The signature profile is part of every release: the mod cannot find the game's code
    // without it, so a release without it is refused before anything is downloaded.
    let toml_asset =
        find_asset(&check.release.assets, &[SIGNATURES_TOML_FILENAME]).ok_or_else(|| {
            InstallerError::Manifest(format!(
                "GitHub release is missing required '{SIGNATURES_TOML_FILENAME}' asset"
            ))
        })?;
    let toml_sig =
        find_detached_sig_asset(&check.release.assets, &toml_asset.name).ok_or_else(|| {
            InstallerError::Manifest(format!(
                "GitHub release is missing detached signature for '{}'",
                toml_asset.name
            ))
        })?;
    let _ =
        validate_allowed_https_url(&toml_asset.browser_download_url, GITHUB_ASSET_ALLOWED_HOSTS)?;
    let _ = validate_allowed_https_url(&toml_sig.browser_download_url, GITHUB_ASSET_ALLOWED_HOSTS)?;
    let sig_toml_pair = Some((toml_asset, toml_sig));

    // A host without a mod loader needs the pass-through library: refuse a release without it,
    // and a host that imports nothing it can stand in for, before anything is downloaded.
    let proxy_pair = if crate::load_proxy_destination(target_dir)?.is_some() {
        let proxy_asset = find_asset(&check.release.assets, &[crate::PROXY_RELEASE_FILENAME])
            .ok_or_else(|| {
                InstallerError::Manifest(format!(
                    "this game host needs '{}', which the release does not have",
                    crate::PROXY_RELEASE_FILENAME
                ))
            })?;
        let proxy_sig = find_detached_sig_asset(&check.release.assets, &proxy_asset.name)
            .ok_or_else(|| {
                InstallerError::Manifest(format!(
                    "GitHub release is missing detached signature for '{}'",
                    proxy_asset.name
                ))
            })?;
        let _ = validate_allowed_https_url(
            &proxy_asset.browser_download_url,
            GITHUB_ASSET_ALLOWED_HOSTS,
        )?;
        let _ = validate_allowed_https_url(
            &proxy_sig.browser_download_url,
            GITHUB_ASSET_ALLOWED_HOSTS,
        )?;
        Some((proxy_asset, proxy_sig))
    } else {
        None
    };

    // An older release (the fallback when the newest one is incomplete) keeps the Setup that is
    // running: replacing it would downgrade the launcher behind the Play shortcut.
    let setup_pair = if !release_replaces_running_setup_on(channel, &check.latest_version) {
        None
    } else if let Some(exe_asset) = find_asset(&check.release.assets, &[SETUP_EXE_FILENAME]) {
        if let Some(exe_sig) = find_detached_sig_asset(&check.release.assets, &exe_asset.name) {
            let _ = validate_allowed_https_url(
                &exe_asset.browser_download_url,
                GITHUB_ASSET_ALLOWED_HOSTS,
            )?;
            let _ = validate_allowed_https_url(
                &exe_sig.browser_download_url,
                GITHUB_ASSET_ALLOWED_HOSTS,
            )?;
            Some((exe_asset, exe_sig))
        } else {
            return Err(InstallerError::Manifest(format!(
                "GitHub release contains unsigned '{SETUP_EXE_FILENAME}' (missing detached signature)"
            )));
        }
    } else {
        None
    };

    // Download into an isolated staging temp dir; RAII guard deletes staging on all exit paths.
    let stage = StageDirGuard::create()?;

    // Fetch the chosen release's signed ASI sidecar FIRST, then try signed delta bound to that
    // exact sidecar (retrying full once on any mismatch), verifying the full payload BEFORE any
    // write to staging or target_dir.
    let (asi_bytes, asi_sig_json, _used_delta) = fetch_verified_asi_for_release(
        target_dir,
        &check.release,
        asi_asset,
        asi_sig_asset,
        expected_pubkey_hex,
        |url, max| {
            https_get_bytes(
                url,
                GITHUB_ASSET_ALLOWED_HOSTS,
                "application/octet-stream",
                max,
                Duration::from_secs(30),
            )
        },
        &mut on_progress,
    )?;
    fs::write(stage.path().join(&asi_asset.name), &asi_bytes)?;
    fs::write(stage.path().join(&asi_sig_asset.name), &asi_sig_json)?;

    let signatures_toml = if let Some((toml_asset, toml_sig)) = sig_toml_pair {
        on_progress(58, "Downloading game compatibility data...");
        let toml_bytes = https_get_bytes(
            &toml_asset.browser_download_url,
            GITHUB_ASSET_ALLOWED_HOSTS,
            "application/octet-stream",
            MAX_SIGNATURES_TOML_BYTES,
            Duration::from_secs(15),
        )?;
        let toml_sig_raw = https_get_bytes(
            &toml_sig.browser_download_url,
            GITHUB_ASSET_ALLOWED_HOSTS,
            "application/octet-stream",
            MAX_SIG_FILE_BYTES,
            Duration::from_secs(15),
        )?;
        let toml_sig_json = String::from_utf8(toml_sig_raw).map_err(|_| {
            InstallerError::Manifest("signatures.toml signature is not valid UTF-8".to_owned())
        })?;
        fs::write(stage.path().join(&toml_asset.name), &toml_bytes)?;
        fs::write(stage.path().join(&toml_sig.name), &toml_sig_json)?;
        Some((toml_bytes, toml_sig_json))
    } else {
        None
    };

    let setup_exe = if let Some((exe_asset, exe_sig)) = setup_pair {
        on_progress(70, "Downloading the latest Setup...");
        let exe_bytes = https_get_bytes(
            &exe_asset.browser_download_url,
            GITHUB_ASSET_ALLOWED_HOSTS,
            "application/octet-stream",
            MAX_ASI_BYTES as usize,
            Duration::from_secs(30),
        )?;
        let exe_sig_raw = https_get_bytes(
            &exe_sig.browser_download_url,
            GITHUB_ASSET_ALLOWED_HOSTS,
            "application/octet-stream",
            MAX_SIG_FILE_BYTES,
            Duration::from_secs(15),
        )?;
        let exe_sig_json = String::from_utf8(exe_sig_raw).map_err(|_| {
            InstallerError::Manifest("setup exe signature is not valid UTF-8".to_owned())
        })?;
        fs::write(stage.path().join(&exe_asset.name), &exe_bytes)?;
        fs::write(stage.path().join(&exe_sig.name), &exe_sig_json)?;
        Some((exe_bytes, exe_sig_json))
    } else {
        None
    };

    // The pass-through library, only for a host that is not known to load the mod itself. It
    // is verified and installed in the same transaction as the mod.
    let mut load_proxy = None;
    if let Some((proxy_asset, proxy_sig)) = proxy_pair {
        on_progress(70, "Downloading host loader & signature...");
        let proxy_bytes = https_get_bytes(
            &proxy_asset.browser_download_url,
            GITHUB_ASSET_ALLOWED_HOSTS,
            "application/octet-stream",
            MAX_ASI_BYTES as usize,
            Duration::from_secs(30),
        )?;
        let proxy_sig_raw = https_get_bytes(
            &proxy_sig.browser_download_url,
            GITHUB_ASSET_ALLOWED_HOSTS,
            "application/octet-stream",
            MAX_SIG_FILE_BYTES,
            Duration::from_secs(15),
        )?;
        let proxy_sig_json = String::from_utf8(proxy_sig_raw).map_err(|_| {
            InstallerError::Manifest("loader signature is not valid UTF-8".to_owned())
        })?;
        fs::write(
            stage.path().join(crate::PROXY_RELEASE_FILENAME),
            &proxy_bytes,
        )?;
        fs::write(
            stage.path().join(crate::PROXY_RELEASE_SIG_FILENAME),
            &proxy_sig_json,
        )?;
        load_proxy = Some((proxy_bytes, proxy_sig_json));
    }

    let payload = StagedUpdatePayload {
        version: check.latest_version,
        asi_asset_name: asi_asset.name.clone(),
        asi_bytes,
        asi_sig_json,
        signatures_toml,
        setup_exe,
        load_proxy,
    };

    on_progress(82, "Checking signatures and installing files...");
    let report = apply_verified_staged_update(target_dir, &payload, expected_pubkey_hex)?;
    on_progress(
        92,
        &format!("Installed version {}.", report.installed_version),
    );
    Ok(Some(report))
}

/// Release asset name of the signed delta patch that turns the installed `americasm.asi` with
/// this BLAKE3 hash into the release's `americasm.asi`
/// (`americasm.asi.<first 16 hex digits of the installed file's BLAKE3>.amdpatch`).
pub fn delta_patch_asset_name(installed_asi_blake3_hex: &str) -> String {
    let prefix: String = installed_asi_blake3_hex.chars().take(16).collect();
    format!("{ASI_FILENAME}.{prefix}.amdpatch")
}

/// Tries to rebuild the release's `americasm.asi` from the installed one with a signed
/// `AMDPATCH1` delta from the release assets. Returns `None` (caller downloads the full file)
/// when there is no installed mod, no patch for this exact installed build, or the patch fails
/// any check (signature, pre/post BLAKE3, size, bounds). Never writes anything.
pub fn try_delta_update_asi(
    target_dir: &Path,
    assets: &[GitHubReleaseAsset],
    expected_pubkey_hex: &str,
    fetch: impl FnMut(&str, usize) -> Result<Vec<u8>, InstallerError>,
    on_progress: &mut impl FnMut(u8, &str),
) -> Option<Vec<u8>> {
    let pubkey = decode_ed25519_pubkey_hex(expected_pubkey_hex.trim())?;
    rebuild_signed_delta(target_dir, assets, &pubkey, |_| true, fetch, on_progress)
}

// Verify the patch signature and both hashes in one place. Release downloads
// must additionally match the selected release before announcing any savings.
fn rebuild_signed_delta(
    target_dir: &Path,
    assets: &[GitHubReleaseAsset],
    pubkey: &[u8; 32],
    matches_release: impl FnOnce(&[u8]) -> bool,
    mut fetch: impl FnMut(&str, usize) -> Result<Vec<u8>, InstallerError>,
    on_progress: &mut impl FnMut(u8, &str),
) -> Option<Vec<u8>> {
    let installed = target_dir.join(MODS_SUBDIR).join(ASI_FILENAME);
    let meta = fs::symlink_metadata(&installed).ok()?;
    if is_symlink_or_reparse_point(&meta) || !meta.is_file() || meta.len() > MAX_ASI_BYTES {
        return None;
    }
    let old_bytes = fs::read(&installed).ok()?;
    let pre_hex = blake3::hash(&old_bytes).to_hex().to_string();
    let wanted = delta_patch_asset_name(&pre_hex);
    let asset = assets.iter().find(|a| a.name == wanted)?;
    validate_allowed_https_url(&asset.browser_download_url, GITHUB_ASSET_ALLOWED_HOSTS).ok()?;
    on_progress(40, "Downloading only what changed...");
    let patch = match fetch(&asset.browser_download_url, MAX_ASI_BYTES as usize) {
        Ok(p) => p,
        Err(_) => {
            on_progress(
                40,
                "The small update could not be downloaded; getting the full file...",
            );
            return None;
        }
    };
    match crate::delta_patch::verify_and_apply_delta_patch(&old_bytes, &patch, pubkey) {
        Ok((new_bytes, _ops)) => {
            if !matches_release(&new_bytes) {
                on_progress(
                    40,
                    "The small update targeted a different release; getting the full file...",
                );
                return None;
            }
            on_progress(
                52,
                &format!(
                    "Downloaded {} KB instead of {} KB.",
                    patch.len().div_ceil(1024),
                    new_bytes.len().div_ceil(1024)
                ),
            );
            Some(new_bytes)
        }
        Err(_) => {
            on_progress(
                40,
                "The small update did not fit this install; getting the full file...",
            );
            None
        }
    }
}

/// Downloads `americasm.asi` and its detached signature sidecar for `release`:
/// 1. Fetches and authenticates the chosen release's detached ASI sidecar first.
/// 2. Attempts signed delta reconstruction bound to that exact sidecar (never reporting savings
///    unless the reconstructed bytes pass `verify_asi_bytes` against the chosen sidecar).
/// 3. Retries the full ASI download once if no delta applies or if the delta targets a different
///    build, and verifies the full payload against the signed sidecar BEFORE returning.
pub fn fetch_verified_asi_for_release(
    target_dir: &Path,
    release: &GitHubRelease,
    asi_asset: &GitHubReleaseAsset,
    asi_sig_asset: &GitHubReleaseAsset,
    expected_pubkey_hex: &str,
    mut fetch: impl FnMut(&str, usize) -> Result<Vec<u8>, InstallerError>,
    on_progress: &mut impl FnMut(u8, &str),
) -> Result<(Vec<u8>, String, bool), InstallerError> {
    let pubkey = decode_ed25519_pubkey_hex(expected_pubkey_hex.trim())
        .ok_or(InstallerError::InvalidPublicKeyHex)?;
    let asi_sig_raw = fetch(&asi_sig_asset.browser_download_url, MAX_SIG_FILE_BYTES)?;
    let asi_sig_json = String::from_utf8(asi_sig_raw).map_err(|_| {
        InstallerError::Manifest("ASI signature file is not valid UTF-8".to_owned())
    })?;
    let asi_sig = AsiReleaseSignature::from_json(&asi_sig_json)?;
    if !sidecar_is_authentic(&asi_sig, &asi_asset.name, &pubkey) {
        return Err(InstallerError::Manifest(format!(
            "detached signature for '{}' is not authentic for the expected release key",
            asi_asset.name
        )));
    }
    if asi_sig.version != release.version {
        return Err(InstallerError::Manifest(format!(
            "detached signature version '{}' does not match selected release '{}'",
            asi_sig.version, release.version
        )));
    }

    if let Some(rebuilt) = rebuild_signed_delta(
        target_dir,
        &release.assets,
        &pubkey,
        |bytes| {
            verify_asi_bytes(
                bytes,
                &asi_asset.name,
                Some(&release.version),
                &asi_sig,
                &pubkey,
            )
            .is_ok()
        },
        &mut fetch,
        on_progress,
    ) {
        return Ok((rebuilt, asi_sig_json, true));
    }

    on_progress(40, "Downloading AmericasM...");
    let full_bytes = fetch(&asi_asset.browser_download_url, MAX_ASI_BYTES as usize)?;
    if full_bytes.len() as u64 > MAX_ASI_BYTES {
        return Err(InstallerError::AsiTooLarge);
    }
    verify_asi_bytes(
        &full_bytes,
        &asi_asset.name,
        Some(&release.version),
        &asi_sig,
        &pubkey,
    )?;
    Ok((full_bytes, asi_sig_json, false))
}

/// Cryptographically verifies EVERY artifact in `payload` (Ed25519 + BLAKE3 + version + filename)
/// BEFORE modifying `target_dir`, then atomically swaps all verified files with full rollback
/// protection and Windows `.old` rename-swap support.
pub fn apply_verified_staged_update(
    target_dir: &Path,
    payload: &StagedUpdatePayload,
    expected_pubkey_hex: &str,
) -> Result<UpdateApplyReport, InstallerError> {
    validate_target_dir(target_dir)?;
    ensure_update_recovered_for(target_dir, "apply update")?;
    let expected_pubkey = decode_ed25519_pubkey_hex(expected_pubkey_hex.trim())
        .ok_or(InstallerError::InvalidPublicKeyHex)?;

    if payload.asi_bytes.len() as u64 > MAX_ASI_BYTES {
        return Err(InstallerError::AsiTooLarge);
    }

    // 1. Verify ASI signature + BLAKE3 BEFORE creating or modifying ANY file in `target_dir`!
    let asi_sig = AsiReleaseSignature::from_json(&payload.asi_sig_json)?;
    if payload.asi_asset_name != ASI_FILENAME && payload.asi_asset_name != "americasm.asi" {
        return Err(InstallerError::Manifest(format!(
            "unexpected ASI asset name '{}'",
            payload.asi_asset_name
        )));
    }
    verify_asi_bytes(
        &payload.asi_bytes,
        &payload.asi_asset_name,
        Some(&payload.version),
        &asi_sig,
        &expected_pubkey,
    )?;

    // 2. Verify optional `americasm-signatures.toml` against its detached Ed25519 + BLAKE3 signature.
    let verified_toml = if let Some((ref toml_bytes, ref toml_sig_json)) = payload.signatures_toml {
        if toml_bytes.len() > MAX_SIGNATURES_TOML_BYTES {
            return Err(InstallerError::Manifest(
                "americasm-signatures.toml exceeds maximum size".to_owned(),
            ));
        }
        let toml_sig = AsiReleaseSignature::from_json(toml_sig_json)?;
        verify_asi_bytes(
            toml_bytes,
            SIGNATURES_TOML_FILENAME,
            Some(&payload.version),
            &toml_sig,
            &expected_pubkey,
        )?;
        Some((toml_bytes.as_slice(), toml_sig))
    } else {
        None
    };

    // 3. Verify optional `AmericasM-Setup.exe` against its detached Ed25519 + BLAKE3 signature.
    let verified_setup = if let Some((ref exe_bytes, ref exe_sig_json)) = payload.setup_exe {
        if exe_bytes.len() as u64 > MAX_ASI_BYTES {
            return Err(InstallerError::AsiTooLarge);
        }
        let exe_sig = AsiReleaseSignature::from_json(exe_sig_json)?;
        verify_asi_bytes(
            exe_bytes,
            SETUP_EXE_FILENAME,
            Some(&payload.version),
            &exe_sig,
            &expected_pubkey,
        )?;
        Some((exe_bytes.as_slice(), exe_sig))
    } else {
        None
    };

    // 4. Verify the pass-through library the host needs (and refuse when it is missing).
    let load_proxy = match &payload.load_proxy {
        Some((bytes, sig_json)) => {
            Some((bytes.as_slice(), AsiReleaseSignature::from_json(sig_json)?))
        }
        None => None,
    };
    let proxy = crate::plan_load_proxy(
        target_dir,
        load_proxy.as_ref().map(|(b, s)| (*b, s)),
        &asi_sig.version,
        &expected_pubkey,
    )?;

    // updater-01 / R27: refuse a signed downgrade. The installed version is the newest one a
    // file signed with this release key vouches for (the installed module's sidecar, its copy
    // in `data-mp\`, the profile and program signatures), never the unsigned version or
    // release-line files, so damaged or missing metadata cannot switch the check off.
    // Re-applying the same version (repair / --force) stays allowed; rolling back needs an
    // explicit `install`.
    if let Some(floor) = verified_release_floor(target_dir, &expected_pubkey)
        && compare_semver(&asi_sig.version, &floor) == Ordering::Less
        && !stable_return_allowed(
            read_update_channel(),
            &floor,
            &asi_sig.version,
            verified_stable_floor(target_dir, &expected_pubkey).as_deref(),
        )
    {
        return Err(InstallerError::Manifest(format!(
            "refusing signed downgrade from v{floor} to v{}; use `install` to roll back explicitly",
            asi_sig.version
        )));
    }

    let previous_version = read_installed_version(target_dir);
    commit_verified_release(
        target_dir,
        &VerifiedRelease {
            asi_bytes: &payload.asi_bytes,
            asi_sig: asi_sig.clone(),
            profile: verified_toml,
            setup: verified_setup,
            proxy,
        },
    )?;

    Ok(UpdateApplyReport {
        previous_version,
        installed_version: asi_sig.version,
        updated_asi: true,
        updated_signatures_toml: payload.signatures_toml.is_some(),
        updated_setup_exe: payload.setup_exe.is_some(),
        asi_blake3_hex: asi_sig.blake3_hex,
    })
}

/// Copy of the installed module's signature in `data-mp\`: a second signed record of the
/// installed version, so a lost sidecar does not lower the downgrade floor.
pub const RELEASE_FLOOR_FILENAME: &str = "americasm-release-floor.sig.json";

/// Copy of the signature of the last full (non-experimental) release installed, in `data-mp\`.
/// Leaving the experimental channel may go back to this release or a newer one, never older.
pub const STABLE_FLOOR_FILENAME: &str = "americasm-stable-floor.sig.json";

/// The newest full release installed in `target_dir` that a file signed with `pubkey` vouches
/// for ([`STABLE_FLOOR_FILENAME`]).
pub fn verified_stable_floor(target_dir: &Path, pubkey: &[u8; 32]) -> Option<String> {
    let sig =
        AsiReleaseSignature::load_json(&target_dir.join(DATA_MP_SUBDIR).join(STABLE_FLOOR_FILENAME))
            .ok()?;
    (sidecar_is_authentic(&sig, ASI_FILENAME, pubkey) && !is_experimental_version(&sig.version))
        .then_some(sig.version)
}

/// The one signed downgrade the updater makes by itself: on the stable channel, from an
/// experimental build to a full release no older than the last full release installed here.
pub fn stable_return_allowed(
    channel: UpdateChannel,
    floor: &str,
    target_version: &str,
    stable_floor: Option<&str>,
) -> bool {
    channel == UpdateChannel::Stable
        && is_experimental_version(floor)
        && !is_experimental_version(target_version)
        && stable_floor.is_none_or(|f| compare_semver(target_version, f) != Ordering::Less)
}

/// `true` when `sig` is a signature by `pubkey` over its own version, file name and hash: proof
/// that this release key published that version.
fn sidecar_is_authentic(sig: &AsiReleaseSignature, filename: &str, pubkey: &[u8; 32]) -> bool {
    if !sig.filename.eq_ignore_ascii_case(filename) {
        return false;
    }
    let (Some(signer), Some(digest), Some(signature)) = (
        decode_ed25519_pubkey_hex(&sig.signer_pubkey_hex),
        crate::decode_hex_fixed::<32>(&sig.blake3_hex),
        crate::decode_hex_fixed::<64>(&sig.signature_hex),
    ) else {
        return false;
    };
    signer == *pubkey
        && americasm_proto::verify_ed25519_strict(
            pubkey,
            &americasm_proto::asi_release_transcript(&sig.version, &sig.filename, &digest),
            &signature,
        )
}

/// The newest release version installed in `target_dir` that a file signed with `pubkey`
/// vouches for, or `None` when there is none (a fresh folder, or only files of the old release
/// line, which another key signed).
pub fn verified_release_floor(target_dir: &Path, pubkey: &[u8; 32]) -> Option<String> {
    let sources = [
        (
            target_dir.join(MODS_SUBDIR).join(ASI_SIDECAR_FILENAME),
            ASI_FILENAME,
        ),
        (
            target_dir.join(DATA_MP_SUBDIR).join(RELEASE_FLOOR_FILENAME),
            ASI_FILENAME,
        ),
        (
            target_dir.join(SIGNATURES_TOML_SIG_FILENAME),
            SIGNATURES_TOML_FILENAME,
        ),
        (
            target_dir.join(crate::program::PROGRAM_EXE_SIG_FILENAME),
            SETUP_EXE_FILENAME,
        ),
    ];
    sources
        .iter()
        .filter_map(|(path, filename)| {
            let sig = AsiReleaseSignature::load_json(path).ok()?;
            sidecar_is_authentic(&sig, filename, pubkey).then_some(sig.version)
        })
        .max_by(|a, b| compare_semver(a, b))
}

/// Every file of one release, each verified against the release key and version.
pub(crate) struct VerifiedRelease<'a> {
    pub asi_bytes: &'a [u8],
    pub asi_sig: AsiReleaseSignature,
    pub profile: Option<(&'a [u8], AsiReleaseSignature)>,
    pub setup: Option<(&'a [u8], AsiReleaseSignature)>,
    pub proxy: Option<crate::ProxyPlacement>,
}

/// Installs a verified release as one journaled transaction: the module and its signatures,
/// the signature profile, the program, the copies the detected host loads, the pass-through
/// library, and, last, the marker, receipt and version files. Nothing is half-installed: any
/// failure puts every file back, and an interrupted run is finished or undone on the next start.
pub(crate) fn commit_verified_release(
    target_dir: &Path,
    rel: &VerifiedRelease<'_>,
) -> Result<(), InstallerError> {
    let local_appdata = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    // A host that ships no `configure.cmd` (VODKA) leaves `game-dir.txt` to Setup.
    let game_dir = crate::game_dir::game_dir_to_record(target_dir);
    commit_verified_release_with(
        target_dir,
        rel,
        local_appdata.as_deref(),
        game_dir.as_deref(),
    )
}

/// [`commit_verified_release`] with `%LOCALAPPDATA%` and the game folder to record in a missing
/// `game-dir.txt` passed in (`None`: leave it alone).
pub(crate) fn commit_verified_release_with(
    target_dir: &Path,
    rel: &VerifiedRelease<'_>,
    local_appdata: Option<&Path>,
    game_dir: Option<&Path>,
) -> Result<(), InstallerError> {
    ensure_update_recovered_for(target_dir, "install release")?;
    let asi_sig = &rel.asi_sig;
    let mods_dir = target_dir.join(MODS_SUBDIR);
    let installed_asi_path = mods_dir.join(ASI_FILENAME);
    let installed_sig_path = mods_dir.join(ASI_SIDECAR_FILENAME);
    let toml_path = target_dir.join(SIGNATURES_TOML_FILENAME);
    // The mod reads the signature profile from its own folder first, so a copy there must be
    // replaced too, or an older profile beside the mod would win over the updated one.
    let mods_toml_path = mods_dir.join(SIGNATURES_TOML_FILENAME);
    let toml_sig_path = target_dir.join(SIGNATURES_TOML_SIG_FILENAME);
    // The release's `AmericasM-Setup.exe` is the program players start: it is kept as
    // `AmericasM.exe` in the game folder.
    let setup_path = target_dir.join(crate::program::PROGRAM_EXE_FILENAME);
    let setup_sig_path = target_dir.join(crate::program::PROGRAM_EXE_SIG_FILENAME);
    let proxy_sig_path = mods_dir.join(crate::PROXY_RELEASE_SIG_FILENAME);
    let marker_path = target_dir.join(ENABLED_MARKER_FILENAME);
    let version_path = target_dir.join(VERSION_FILENAME);
    let line_path = target_dir.join(RELEASE_LINE_FILENAME);
    let data_mp_dir = target_dir.join(DATA_MP_SUBDIR);
    let receipt_path = data_mp_dir.join(INSTALL_RECEIPT_FILENAME);
    let floor_path = data_mp_dir.join(RELEASE_FLOOR_FILENAME);
    let stable_floor_path = data_mp_dir.join(STABLE_FLOOR_FILENAME);
    let journal_path = target_dir.join(UPDATE_JOURNAL_FILENAME);

    for p in [
        &line_path,
        &mods_dir,
        &installed_asi_path,
        &installed_sig_path,
        &toml_path,
        &mods_toml_path,
        &toml_sig_path,
        &setup_path,
        &setup_sig_path,
        &proxy_sig_path,
        &marker_path,
        &version_path,
        &data_mp_dir,
        &receipt_path,
        &floor_path,
        &stable_floor_path,
        &journal_path,
    ] {
        ensure_outside_sp_data(target_dir, p)?;
    }

    fs::create_dir_all(&mods_dir)?;
    fs::create_dir_all(data_mp_dir.join("config"))?;

    // Ordered swap plan: payload first, version files last.
    let mut plan: Vec<(PathBuf, Vec<u8>, bool)> = Vec::new();
    plan.push((installed_asi_path, rel.asi_bytes.to_vec(), true));
    plan.push((installed_sig_path, asi_sig.to_json().into_bytes(), false));
    if let Some((toml_bytes, toml_sig)) = &rel.profile {
        plan.push((toml_path, toml_bytes.to_vec(), false));
        plan.push((mods_toml_path.clone(), toml_bytes.to_vec(), false));
        plan.push((toml_sig_path, toml_sig.to_json().into_bytes(), false));
    }
    if let Some((exe_bytes, exe_sig)) = &rel.setup {
        plan.push((setup_path, exe_bytes.to_vec(), true));
        plan.push((setup_sig_path, exe_sig.to_json().into_bytes(), false));
    }
    // Hosts that read mods from another folder or under another name get their copy (and the
    // profile beside it) in the same transaction.
    let profile_for_copies = match &rel.profile {
        Some((bytes, _)) => Some(bytes.to_vec()),
        None => fs::read(&mods_toml_path).ok(),
    };
    for (dest, bytes) in crate::plan_host_mod_copies(
        target_dir,
        rel.asi_bytes,
        profile_for_copies.as_deref(),
        local_appdata,
    )? {
        plan.push((dest, bytes, true));
    }
    if let Some(proxy) = &rel.proxy {
        plan.push((proxy.dest.clone(), proxy.bytes.clone(), true));
        plan.push((proxy_sig_path, proxy.sig.to_json().into_bytes(), false));
    }

    let marker_content = format!(
        "enabled=1\nversion={}\nblake3={}\nsigner={}\n",
        asi_sig.version, asi_sig.blake3_hex, asi_sig.signer_pubkey_hex
    );
    let receipt_json = format!(
        "{{\n  \"version\": \"{}\",\n  \"filename\": \"{}\",\n  \"blake3_hex\": \"{}\",\n  \"signer_pubkey_hex\": \"{}\"\n}}\n",
        escape_json(&asi_sig.version),
        escape_json(&asi_sig.filename),
        escape_json(&asi_sig.blake3_hex),
        escape_json(&asi_sig.signer_pubkey_hex),
    );
    plan.push((marker_path, marker_content.into_bytes(), false));
    plan.push((receipt_path, receipt_json.into_bytes(), false));
    plan.push((floor_path, asi_sig.to_json().into_bytes(), false));
    if !is_experimental_version(&asi_sig.version) {
        plan.push((stable_floor_path, asi_sig.to_json().into_bytes(), false));
    }
    let clean_version = asi_sig
        .version
        .trim()
        .strip_prefix('v')
        .unwrap_or(asi_sig.version.trim());
    plan.push((
        version_path,
        format!("{clean_version}\n").into_bytes(),
        false,
    ));
    plan.push((line_path, format!("{RELEASE_LINE}\n").into_bytes(), false));

    apply_transactional_swaps(Some(&journal_path), &plan, None)
        .map_err(|e| InstallerError::UpdateApply(format!("could not install the files: {e}")))?;

    // The game folder, only created and only once the install is whole. A failure here leaves
    // the install as it is: Play looks for the folder again before it starts.
    if let Some(game_dir) = game_dir {
        let _ = crate::game_dir::create_game_dir_file(target_dir, game_dir);
    }
    Ok(())
}

/// Journal of an update in progress, next to the install. It lists every file swap with the
/// hashes before and after, so an update cut short (power loss, a crash, a locked file whose
/// rollback failed) is finished or undone on the next start, before any backup is cleaned up.
pub const UPDATE_JOURNAL_FILENAME: &str = "americasm-update-journal.txt";
const JOURNAL_HEADER: &str = "americasm-update-journal 1";
const MAX_JOURNAL_BYTES: u64 = 256 * 1024;

/// Held (opened without sharing) while a transaction or a recovery runs, so a second Setup in
/// the same folder never undoes an update that is still being applied.
pub const UPDATE_LOCK_FILENAME: &str = "americasm-update.lock";

struct UpdateLock {
    path: PathBuf,
    file: Option<File>,
}

impl Drop for UpdateLock {
    fn drop(&mut self) {
        // Close it first: it was opened without delete sharing.
        drop(self.file.take());
        let _ = fs::remove_file(&self.path);
    }
}

fn acquire_update_lock(target_dir: &Path) -> io::Result<UpdateLock> {
    let path = target_dir.join(UPDATE_LOCK_FILENAME);
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(0);
    }
    match opts.open(&path) {
        Ok(file) => Ok(UpdateLock {
            path,
            file: Some(file),
        }),
        // ERROR_SHARING_VIOLATION: another Setup holds it.
        Err(e) if e.raw_os_error() == Some(32) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "another AmericasM Setup is updating this folder",
        )),
        Err(e) => Err(e),
    }
}

/// One file swap of a transaction.
#[derive(Clone, Debug, Eq, PartialEq)]
struct JournalEntry {
    dest: PathBuf,
    stage: PathBuf,
    /// Where the file being replaced is kept until the transaction commits.
    backup: Option<PathBuf>,
    /// BLAKE3 of the file being replaced; `None` when there was none.
    old_hash: Option<String>,
    new_hash: String,
}

/// What [`recover_interrupted_update`] found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdateRecovery {
    /// No interrupted update.
    Nothing,
    /// An update cut short before it was complete: every file is back as it was.
    RolledBack,
    /// An update cut short after all files were in place: its backups were removed.
    RolledForward,
}

/// Distinct recovery outcome returned by [`try_recover_interrupted_update`], separating resolved
/// transactions from an unresolved journal or failed rollback whose artifacts stay preserved.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RecoveryOutcome {
    /// No interrupted update journal was present.
    Nothing,
    /// An interrupted update was cleanly undone and its journal removed.
    RolledBack,
    /// A committed update finished tidying backups and its journal was removed.
    RolledForward,
    /// Recovery could not resolve the interrupted transaction (corrupt/unreadable journal,
    /// locked target, missing backup, or active update lock). The journal and every recovery
    /// backup copy remain preserved on disk.
    Unresolved {
        journal_path: PathBuf,
        reason: String,
    },
}

/// Attempts to resolve any interrupted update in `target_dir`, returning [`RecoveryOutcome`]
/// without destroying the journal or recovery backups on failure.
pub fn try_recover_interrupted_update(target_dir: &Path) -> RecoveryOutcome {
    match recover_interrupted_update(target_dir) {
        Ok(UpdateRecovery::Nothing) => RecoveryOutcome::Nothing,
        Ok(UpdateRecovery::RolledBack) => RecoveryOutcome::RolledBack,
        Ok(UpdateRecovery::RolledForward) => RecoveryOutcome::RolledForward,
        Err(err) => RecoveryOutcome::Unresolved {
            journal_path: target_dir.join(UPDATE_JOURNAL_FILENAME),
            reason: err.to_string(),
        },
    }
}

/// Ensures any interrupted update in `target_dir` is cleanly resolved before running `operation`
/// (e.g. `"launch"`, `"update"`, `"uninstall"`). If recovery cannot complete, returns an error
/// naming the blocked operation and confirming that the journal and recovery copies were preserved.
pub fn ensure_update_recovered_for(
    target_dir: &Path,
    operation: &str,
) -> Result<UpdateRecovery, InstallerError> {
    match try_recover_interrupted_update(target_dir) {
        RecoveryOutcome::Nothing => Ok(UpdateRecovery::Nothing),
        RecoveryOutcome::RolledBack => Ok(UpdateRecovery::RolledBack),
        RecoveryOutcome::RolledForward => Ok(UpdateRecovery::RolledForward),
        RecoveryOutcome::Unresolved {
            journal_path,
            reason,
        } => Err(InstallerError::UpdateApply(format!(
            "cannot {operation} while an interrupted update remains unresolved ({reason}); preserved {} and recovery backup copies so the last working install is not destroyed",
            journal_path.display()
        ))),
    }
}

fn hash_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn hash_path(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if is_symlink_or_reparse_point(&meta) || !meta.is_file() {
        return None;
    }
    let mut hasher = blake3::Hasher::new();
    let mut f = File::open(path).ok()?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hasher.finalize().to_hex().to_string())
}

/// Writes `bytes` to a new file and flushes it to disk, then renames it over `path`.
fn write_durable(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let seq = STAGE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("journal");
    let tmp = path.with_file_name(format!("{name}.stage.{}.{seq}", std::process::id()));
    let res = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(bytes)?;
            f.sync_all()
        })
        .and_then(|()| fs::rename(&tmp, path));
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn path_text(p: &Path) -> io::Result<&str> {
    p.to_str()
        .filter(|s| !s.contains(['\t', '\r', '\n']))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unsupported file name"))
}

fn write_journal(path: &Path, committed: bool, entries: &[JournalEntry]) -> io::Result<()> {
    let mut text = format!(
        "{JOURNAL_HEADER}\nphase {}\n",
        if committed { "committed" } else { "swapping" }
    );
    for e in entries {
        let backup = match &e.backup {
            Some(b) => path_text(b)?,
            None => "-",
        };
        text.push_str(&format!(
            "entry\t{}\t{}\t{}\t{}\t{}\n",
            path_text(&e.dest)?,
            path_text(&e.stage)?,
            backup,
            e.old_hash.as_deref().unwrap_or("-"),
            e.new_hash
        ));
    }
    write_durable(path, text.as_bytes())
}

fn bad_journal(msg: &str) -> InstallerError {
    InstallerError::UpdateApply(format!(
        "the record of an interrupted update ({UPDATE_JOURNAL_FILENAME}) is damaged: {msg}"
    ))
}

/// A recovery name of `dest`: in the same folder, named after it plus `suffix_start`.
fn is_sibling_named(dest: &Path, other: &Path, suffix_start: &str) -> bool {
    let (Some(base), Some(name)) = (
        dest.file_name().and_then(|n| n.to_str()),
        other.file_name().and_then(|n| n.to_str()),
    ) else {
        return false;
    };
    dest.parent() == other.parent()
        && name
            .strip_prefix(base)
            .is_some_and(|rest| rest.starts_with(suffix_start))
}

fn read_journal(path: &Path) -> Result<(bool, Vec<JournalEntry>), InstallerError> {
    let mut raw = Vec::new();
    File::open(path)?
        .take(MAX_JOURNAL_BYTES + 1)
        .read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_JOURNAL_BYTES {
        return Err(bad_journal("too large"));
    }
    let text = String::from_utf8(raw).map_err(|_| bad_journal("not text"))?;
    let mut lines = text.lines();
    if lines.next() != Some(JOURNAL_HEADER) {
        return Err(bad_journal("unknown format"));
    }
    let committed = match lines.next() {
        Some("phase committed") => true,
        Some("phase swapping") => false,
        _ => return Err(bad_journal("no phase")),
    };
    let hash = |s: &str| -> Result<Option<String>, InstallerError> {
        if s == "-" {
            return Ok(None);
        }
        if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
            Ok(Some(s.to_ascii_lowercase()))
        } else {
            Err(bad_journal("bad hash"))
        }
    };
    let mut entries = Vec::new();
    for line in lines.filter(|l| !l.is_empty()) {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() != 6 || f[0] != "entry" {
            return Err(bad_journal("bad entry"));
        }
        let dest = PathBuf::from(f[1]);
        let stage = PathBuf::from(f[2]);
        let backup = (f[3] != "-").then(|| PathBuf::from(f[3]));
        // Only names this updater creates beside each destination are ever renamed or removed.
        if !dest.is_absolute()
            || !is_sibling_named(&dest, &stage, ".stage.")
            || backup.as_ref().is_some_and(|b| {
                !is_sibling_named(&dest, b, ".old") && !is_sibling_named(&dest, b, ".bak.")
            })
        {
            return Err(bad_journal("unexpected file name"));
        }
        let old_hash = hash(f[4])?;
        let new_hash = hash(f[5])?.ok_or_else(|| bad_journal("no new hash"))?;
        if backup.is_some() != old_hash.is_some() {
            return Err(bad_journal("backup without hash"));
        }
        entries.push(JournalEntry {
            dest,
            stage,
            backup,
            old_hash,
            new_hash,
        });
    }
    Ok((committed, entries))
}

/// Undoes one swap: the replaced file goes back, a file that did not exist before goes away.
/// Every step is checked against the hashes in the journal.
fn roll_back_entry(e: &JournalEntry) -> Result<(), String> {
    let dest_hash = hash_path(&e.dest);
    match (&e.backup, &e.old_hash) {
        (Some(bak), Some(old)) => {
            if dest_hash.as_deref() == Some(old.as_str()) {
                // Not swapped yet (or already restored).
            } else if hash_path(bak).as_deref() == Some(old.as_str()) {
                if e.dest.exists() {
                    fs::remove_file(&e.dest)
                        .map_err(|err| format!("{}: {err}", e.dest.display()))?;
                }
                fs::rename(bak, &e.dest).map_err(|err| format!("{}: {err}", e.dest.display()))?;
            } else {
                return Err(format!(
                    "{}: the previous file is missing or changed",
                    e.dest.display()
                ));
            }
        }
        _ => {
            if dest_hash.as_deref() == Some(e.new_hash.as_str()) {
                fs::remove_file(&e.dest).map_err(|err| format!("{}: {err}", e.dest.display()))?;
            }
        }
    }
    if e.stage.exists() {
        let _ = fs::remove_file(&e.stage);
    }
    Ok(())
}

/// Removes what a committed transaction leaves: backups and stage files. A backup still in use
/// (the running program) stays and is removed by a later [`cleanup_stale_old_files`].
fn finish_committed(entries: &[JournalEntry]) {
    for e in entries {
        if let Some(bak) = &e.backup {
            let _ = fs::remove_file(bak);
        }
        if e.stage.exists() && hash_path(&e.dest).as_deref() == Some(e.new_hash.as_str()) {
            let _ = fs::remove_file(&e.stage);
        }
    }
}

/// Finishes or undoes an update that was cut short, using the journal it left next to the
/// install ([`UPDATE_JOURNAL_FILENAME`]). Runs before any backup cleanup. An error means the
/// files could not be put back: the journal and every backup stay for the next attempt.
pub fn recover_interrupted_update(target_dir: &Path) -> Result<UpdateRecovery, InstallerError> {
    let journal = target_dir.join(UPDATE_JOURNAL_FILENAME);
    match fs::symlink_metadata(&journal) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(UpdateRecovery::Nothing),
        Err(e) => return Err(e.into()),
        Ok(_) => {}
    }
    let _lock = acquire_update_lock(target_dir)?;
    match fs::symlink_metadata(&journal) {
        Ok(meta) if is_symlink_or_reparse_point(&meta) || !meta.is_file() => {
            return Err(bad_journal("not a regular file"));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(UpdateRecovery::Nothing),
        Err(e) => return Err(e.into()),
    }
    let (committed, entries) = read_journal(&journal)?;
    if committed {
        finish_committed(&entries);
        fs::remove_file(&journal)?;
        return Ok(UpdateRecovery::RolledForward);
    }
    let failures: Vec<String> = entries
        .iter()
        .rev()
        .filter_map(|e| roll_back_entry(e).err())
        .collect();
    if !failures.is_empty() {
        return Err(InstallerError::UpdateApply(format!(
            "an interrupted update could not be undone: {}",
            failures.join("; ")
        )));
    }
    fs::remove_file(&journal)?;
    Ok(UpdateRecovery::RolledBack)
}

/// Exposed for integration rollback testing.
#[doc(hidden)]
pub fn apply_transactional_swaps_for_test(plan: &[(PathBuf, Vec<u8>, bool)]) -> io::Result<()> {
    apply_transactional_swaps(None, plan, None)
}

/// Runs a journaled transaction and stops dead after `interrupt_after_renames` renames, without
/// any rollback, the way a power cut would. For the recovery tests only.
#[doc(hidden)]
pub fn apply_journaled_swaps_interrupted_for_test(
    target_dir: &Path,
    plan: &[(PathBuf, Vec<u8>, bool)],
    interrupt_after_renames: usize,
) -> io::Result<()> {
    apply_transactional_swaps(
        Some(&target_dir.join(UPDATE_JOURNAL_FILENAME)),
        plan,
        Some(interrupt_after_renames),
    )
}

/// Picks a free recovery name for `dest`: `<name>.old` for files a running program may hold,
/// `<name>.bak.<pid>.<seq>` otherwise. A stale file under that name is removed first; if it
/// cannot be (still in use), a numbered name is used.
fn backup_name_for(dest: &Path, base_name: &str, allow_old_swap: bool, seq: u64) -> PathBuf {
    let pid = std::process::id();
    if !allow_old_swap {
        return dest.with_file_name(format!("{base_name}.bak.{pid}.{seq}"));
    }
    let plain = dest.with_file_name(format!("{base_name}.old"));
    match fs::remove_file(&plain) {
        Ok(()) => plain,
        Err(e) if e.kind() == io::ErrorKind::NotFound => plain,
        Err(_) => dest.with_file_name(format!("{base_name}.old{pid}{seq}")),
    }
}

/// Applies `(dest, bytes, allow_windows_old_swap)` as one transaction: every file is staged and
/// flushed beside its destination first, the journal is written, then each destination is
/// renamed to its backup and the staged file renamed into place. Any failure rolls every swap
/// back; a rollback that fails keeps the journal (for [`recover_interrupted_update`]) and is
/// reported in the error. On success the journal is marked committed, then backups and the
/// journal are removed.
pub(crate) fn apply_transactional_swaps(
    journal: Option<&Path>,
    plan: &[(PathBuf, Vec<u8>, bool)],
    interrupt_after_renames: Option<usize>,
) -> io::Result<()> {
    // 1. Check every destination and stage every file before anything is renamed.
    let mut entries: Vec<JournalEntry> = Vec::with_capacity(plan.len());
    let cleanup_stages = |entries: &[JournalEntry]| {
        for e in entries {
            let _ = fs::remove_file(&e.stage);
        }
    };
    for (dest, bytes, allow_old_swap) in plan {
        let existed = match fs::symlink_metadata(dest) {
            Ok(meta) if is_symlink_or_reparse_point(&meta) => {
                cleanup_stages(&entries);
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "refusing to overwrite symlink or reparse point",
                ));
            }
            Ok(meta) if meta.is_dir() => {
                cleanup_stages(&entries);
                return Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    "refusing to overwrite directory with file",
                ));
            }
            Ok(_) => true,
            Err(_) => false,
        };
        let seq = STAGE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        let base_name = dest
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("update")
            .to_owned();
        let stage = dest.with_file_name(format!("{base_name}.stage.{}.{seq}", std::process::id()));
        let old_hash = if existed {
            match hash_path(dest) {
                Some(h) => Some(h),
                None => {
                    cleanup_stages(&entries);
                    return Err(io::Error::other(format!(
                        "cannot read '{}' before replacing it",
                        dest.display()
                    )));
                }
            }
        } else {
            None
        };
        let backup = existed.then(|| backup_name_for(dest, &base_name, *allow_old_swap, seq));
        let write_res = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&stage)
            .and_then(|mut f| {
                f.write_all(bytes)?;
                f.sync_all()
            });
        let entry = JournalEntry {
            dest: dest.clone(),
            stage,
            backup,
            old_hash,
            new_hash: hash_hex(bytes),
        };
        if let Err(err) = write_res {
            let _ = fs::remove_file(&entry.stage);
            cleanup_stages(&entries);
            return Err(err);
        }
        entries.push(entry);
    }
    let _lock = match journal.and_then(Path::parent).map(acquire_update_lock) {
        Some(Err(err)) => {
            cleanup_stages(&entries);
            return Err(err);
        }
        Some(Ok(lock)) => Some(lock),
        None => None,
    };
    if let Some(journal) = journal
        && let Err(err) = write_journal(journal, false, &entries)
    {
        cleanup_stages(&entries);
        return Err(err);
    }

    // 2. Swap, one destination at a time.
    let mut renames = 0usize;
    for (i, e) in entries.iter().enumerate() {
        let mut step = || -> io::Result<bool> {
            if let Some(bak) = &e.backup {
                fs::rename(&e.dest, bak)?;
                renames += 1;
                if interrupt_after_renames == Some(renames) {
                    return Ok(true);
                }
            }
            fs::rename(&e.stage, &e.dest)?;
            renames += 1;
            Ok(interrupt_after_renames == Some(renames))
        };
        match step() {
            Ok(false) => {}
            Ok(true) => {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "simulated interruption",
                ));
            }
            Err(err) => {
                let failures: Vec<String> = entries[..=i]
                    .iter()
                    .rev()
                    .filter_map(|e| roll_back_entry(e).err())
                    .collect();
                cleanup_stages(&entries[i..]);
                if failures.is_empty() {
                    if let Some(journal) = journal {
                        let _ = fs::remove_file(journal);
                    }
                    return Err(err);
                }
                return Err(io::Error::other(format!(
                    "{err}; undoing the update failed too ({}): it is retried on the next start",
                    failures.join("; ")
                )));
            }
        }
    }

    // 3. Commit, then tidy up.
    if let Some(journal) = journal {
        write_journal(journal, true, &entries)?;
    }
    finish_committed(&entries);
    if let Some(journal) = journal {
        let _ = fs::remove_file(journal);
    }
    Ok(())
}

fn find_asset<'a>(
    assets: &'a [GitHubReleaseAsset],
    names: &[&str],
) -> Option<&'a GitHubReleaseAsset> {
    for want in names {
        if let Some(a) = assets.iter().find(|a| a.name.eq_ignore_ascii_case(want)) {
            return Some(a);
        }
    }
    None
}

fn find_detached_sig_asset<'a>(
    assets: &'a [GitHubReleaseAsset],
    artifact_name: &str,
) -> Option<&'a GitHubReleaseAsset> {
    let candidates = [
        format!("{artifact_name}.sig.json"),
        format!("{artifact_name}.sig"),
    ];
    for cand in &candidates {
        if let Some(a) = assets.iter().find(|a| a.name.eq_ignore_ascii_case(cand)) {
            return Some(a);
        }
    }
    None
}

struct StageDirGuard(PathBuf);

impl StageDirGuard {
    fn create() -> io::Result<Self> {
        let pid = std::process::id();
        let seq = STAGE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        let path = std::env::temp_dir().join(format!("americasm_stage_{pid}_{seq}_{nanos:x}"));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StageDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// ------------------------------------------------ Zero-dep GitHub Releases JSON parser

/// Parses the GitHub Releases API `GET /repos/<owner>/<repo>/releases/latest` JSON payload,
/// extracting `tag_name` and the `assets` list (`name`, `browser_download_url`).
pub fn parse_github_release_json(raw: &str) -> Result<GitHubRelease, InstallerError> {
    if raw.len() > MAX_GITHUB_RELEASE_JSON_BYTES {
        return Err(InstallerError::Manifest(
            "GitHub release JSON exceeds 2 MiB limit".to_owned(),
        ));
    }
    let mut p = JsonCursor::new(raw);
    p.skip_ws();
    let (release, _) = p.parse_release_object()?;
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return Err(InstallerError::Manifest(
            "trailing bytes after GitHub release JSON".to_owned(),
        ));
    }
    release
        .ok_or_else(|| InstallerError::Manifest("GitHub release JSON missing tag_name".to_owned()))
}

/// Parses the GitHub Releases API `GET /repos/<owner>/<repo>/releases` JSON array. Drafts,
/// pre-releases and entries without a tag are left out; the order of the API is kept.
pub fn parse_github_release_list_json(raw: &str) -> Result<Vec<GitHubRelease>, InstallerError> {
    parse_github_release_list_json_for(raw, UpdateChannel::Stable)
}

/// [`parse_github_release_list_json`] for an update channel: the experimental channel also keeps
/// the experimental pre-releases (tags like `v3.1.3-exp.42`). Drafts are always left out.
pub fn parse_github_release_list_json_for(
    raw: &str,
    channel: UpdateChannel,
) -> Result<Vec<GitHubRelease>, InstallerError> {
    if raw.len() > MAX_GITHUB_RELEASE_JSON_BYTES {
        return Err(InstallerError::Manifest(
            "GitHub release list JSON exceeds 2 MiB limit".to_owned(),
        ));
    }
    let mut p = JsonCursor::new(raw);
    p.skip_ws();
    p.expect_byte(b'[')?;
    let mut out = Vec::new();
    p.skip_ws();
    if p.peek() == Some(b']') {
        p.pos += 1;
    } else {
        loop {
            p.skip_ws();
            let (release, flags) = p.parse_release_object()?;
            if let Some(release) = release
                && !flags.draft
                && (!flags.prerelease
                    || (channel == UpdateChannel::Experimental
                        && is_experimental_version(&release.version)))
            {
                out.push(release);
            }
            p.skip_ws();
            match p.peek() {
                Some(b',') => p.pos += 1,
                Some(b']') => {
                    p.pos += 1;
                    break;
                }
                _ => {
                    return Err(InstallerError::Manifest(
                        "malformed GitHub release list JSON".to_owned(),
                    ));
                }
            }
        }
    }
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return Err(InstallerError::Manifest(
            "trailing bytes after GitHub release list JSON".to_owned(),
        ));
    }
    Ok(out)
}

/// `true` when `release` carries everything the updater needs, each with its detached
/// signature: `americasm.asi`, the signature profile `americasm-signatures.toml` (the mod cannot
/// work without it) and the pass-through library `americasm_proxy.dll` (hosts without a mod
/// loader need it), plus a signature for `AmericasM-Setup.exe` when the release ships it. A
/// release published without its signed files (for example only a zip archive) is incomplete,
/// and installing from it would fail or leave a mod that cannot start.
pub fn release_is_complete(release: &GitHubRelease) -> bool {
    let signed = |name: &str| {
        find_asset(&release.assets, &[name])
            .is_some_and(|asset| find_detached_sig_asset(&release.assets, &asset.name).is_some())
    };
    if ![
        ASI_FILENAME,
        SIGNATURES_TOML_FILENAME,
        crate::PROXY_RELEASE_FILENAME,
    ]
    .iter()
    .all(|name| signed(name))
    {
        return false;
    }
    find_asset(&release.assets, &[SETUP_EXE_FILENAME]).is_none() || signed(SETUP_EXE_FILENAME)
}

/// Picks the newest complete release (by version) from a release list.
pub fn newest_complete_release(releases: &[GitHubRelease]) -> Option<&GitHubRelease> {
    releases
        .iter()
        .filter(|r| release_is_complete(r) && !r.old_line)
        .max_by(|a, b| compare_semver(&a.version, &b.version))
}

/// `true` when a release's `AmericasM-Setup.exe` may replace the Setup that is running: only a
/// release of the same or a newer version. An older one (the fallback when the newest release is
/// incomplete) would downgrade the launcher behind the Play shortcut.
pub fn release_replaces_running_setup(release_version: &str) -> bool {
    release_replaces_running_setup_on(UpdateChannel::Stable, release_version)
}

/// [`release_replaces_running_setup`] on an update channel: on the stable channel a full release
/// also replaces an experimental Setup, the way back from the experimental channel.
pub fn release_replaces_running_setup_on(channel: UpdateChannel, release_version: &str) -> bool {
    let running = env!("CARGO_PKG_VERSION");
    compare_semver(release_version, running) != Ordering::Less
        || channel_wants_release(channel, release_version, running)
}

/// The release-list endpoint that belongs to a `.../releases/latest` endpoint.
pub fn release_list_url_for(latest_url: &str) -> Option<String> {
    latest_url
        .strip_suffix("/releases/latest")
        .map(|base| format!("{base}/releases?per_page=20"))
}

struct JsonCursor<'a> {
    raw: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(raw: &'a str) -> Self {
        Self {
            raw,
            bytes: raw.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), InstallerError> {
        if self.peek() == Some(expected) {
            self.pos += 1;
            Ok(())
        } else {
            Err(InstallerError::Manifest(format!(
                "expected '{}' in GitHub release JSON",
                expected as char
            )))
        }
    }

    /// Parses one release object. Returns the release (or `None` without a tag) and its
    /// draft / pre-release flags.
    fn parse_release_object(&mut self) -> Result<(Option<GitHubRelease>, ReleaseFlags), InstallerError> {
        self.expect_byte(b'{')?;
        let mut tag_name: Option<String> = None;
        let mut assets: Vec<GitHubReleaseAsset> = Vec::new();
        let mut flags = ReleaseFlags::default();
        let mut old_line = false;

        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
        } else {
            loop {
                self.skip_ws();
                let key = self.parse_string()?;
                self.skip_ws();
                self.expect_byte(b':')?;
                self.skip_ws();
                match key.as_str() {
                    "tag_name" => {
                        tag_name = Some(self.parse_string()?);
                    }
                    "assets" => {
                        assets = self.parse_assets_array()?;
                    }
                    "published_at" => {
                        // ISO 8601 UTC times compare correctly as text.
                        if self.peek() == Some(b'"') {
                            let at = self.parse_string()?;
                            old_line = at.as_str() < FRESH_START_PUBLISHED_AT;
                        } else {
                            self.skip_value(1)?;
                        }
                    }
                    "draft" => {
                        flags.draft = self.bytes[self.pos..].starts_with(b"true");
                        self.skip_value(1)?;
                    }
                    "prerelease" => {
                        flags.prerelease = self.bytes[self.pos..].starts_with(b"true");
                        self.skip_value(1)?;
                    }
                    _ => {
                        self.skip_value(1)?;
                    }
                }
                self.skip_ws();
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b'}') => {
                        self.pos += 1;
                        break;
                    }
                    _ => {
                        return Err(InstallerError::Manifest(
                            "malformed GitHub release JSON object".to_owned(),
                        ));
                    }
                }
            }
        }

        let Some(tag_name) = tag_name.filter(|s| !s.trim().is_empty()) else {
            return Ok((None, flags));
        };
        let version = tag_name
            .trim()
            .strip_prefix('v')
            .or_else(|| tag_name.trim().strip_prefix('V'))
            .unwrap_or(tag_name.trim())
            .to_owned();
        Ok((
            Some(GitHubRelease {
                tag_name,
                version,
                assets,
                old_line,
            }),
            flags,
        ))
    }

    fn parse_assets_array(&mut self) -> Result<Vec<GitHubReleaseAsset>, InstallerError> {
        self.expect_byte(b'[')?;
        let mut out = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(out);
        }
        loop {
            self.skip_ws();
            if self.peek() == Some(b'{') {
                if let Some(asset) = self.parse_asset_object()? {
                    out.push(asset);
                }
            } else {
                self.skip_value(1)?;
            }
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(out);
                }
                _ => {
                    return Err(InstallerError::Manifest(
                        "malformed assets array in GitHub release JSON".to_owned(),
                    ));
                }
            }
        }
    }

    fn parse_asset_object(&mut self) -> Result<Option<GitHubReleaseAsset>, InstallerError> {
        self.expect_byte(b'{')?;
        let mut name = None;
        let mut url = None;
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(None);
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            self.expect_byte(b':')?;
            self.skip_ws();
            match key.as_str() {
                "name" => name = Some(self.parse_string()?),
                "browser_download_url" => url = Some(self.parse_string()?),
                _ => self.skip_value(2)?,
            }
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                _ => {
                    return Err(InstallerError::Manifest(
                        "malformed asset object in GitHub release JSON".to_owned(),
                    ));
                }
            }
        }
        Ok(match (name, url) {
            (Some(n), Some(u)) if !n.is_empty() && !u.is_empty() => Some(GitHubReleaseAsset {
                name: n,
                browser_download_url: u,
            }),
            _ => None,
        })
    }

    fn parse_string(&mut self) -> Result<String, InstallerError> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let esc = self.peek().ok_or_else(|| {
                        InstallerError::Manifest("unterminated JSON string escape".to_owned())
                    })?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = self.raw.get(self.pos..self.pos + 4).ok_or_else(|| {
                                InstallerError::Manifest("truncated \\uXXXX escape".to_owned())
                            })?;
                            let code = u32::from_str_radix(hex, 16).map_err(|_| {
                                InstallerError::Manifest("invalid \\uXXXX escape".to_owned())
                            })?;
                            self.pos += 4;
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            }
                        }
                        _ => {
                            return Err(InstallerError::Manifest(
                                "unsupported JSON escape".to_owned(),
                            ));
                        }
                    }
                }
                b if b < 0x20 => {
                    return Err(InstallerError::Manifest(
                        "unescaped control char in JSON string".to_owned(),
                    ));
                }
                _ => {
                    let ch = self.raw[self.pos..].chars().next().ok_or_else(|| {
                        InstallerError::Manifest("invalid UTF-8 in JSON".to_owned())
                    })?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
        Err(InstallerError::Manifest(
            "unterminated JSON string".to_owned(),
        ))
    }

    fn skip_value(&mut self, depth: usize) -> Result<(), InstallerError> {
        if depth > 32 {
            return Err(InstallerError::Manifest("JSON nesting too deep".to_owned()));
        }
        self.skip_ws();
        match self.peek() {
            Some(b'"') => {
                let _ = self.parse_string()?;
                Ok(())
            }
            Some(b'{') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_ws();
                    let _ = self.parse_string()?;
                    self.skip_ws();
                    self.expect_byte(b':')?;
                    self.skip_value(depth + 1)?;
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => {
                            return Err(InstallerError::Manifest(
                                "malformed nested JSON object".to_owned(),
                            ));
                        }
                    }
                }
            }
            Some(b'[') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_value(depth + 1)?;
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => {
                            return Err(InstallerError::Manifest(
                                "malformed nested JSON array".to_owned(),
                            ));
                        }
                    }
                }
            }
            Some(b't') if self.raw[self.pos..].starts_with("true") => {
                self.pos += 4;
                Ok(())
            }
            Some(b'f') if self.raw[self.pos..].starts_with("false") => {
                self.pos += 5;
                Ok(())
            }
            Some(b'n') if self.raw[self.pos..].starts_with("null") => {
                self.pos += 4;
                Ok(())
            }
            Some(b'-' | b'0'..=b'9') => {
                while self.pos < self.bytes.len()
                    && matches!(
                        self.bytes[self.pos],
                        b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'
                    )
                {
                    self.pos += 1;
                }
                Ok(())
            }
            _ => Err(InstallerError::Manifest("unexpected JSON token".to_owned())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_proto::{PlayerIdentity, encode_ed25519_pubkey_hex, sign_asi_bytes};

    fn temp_dir(label: &str) -> PathBuf {
        let seq = STAGE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "americasm_updater_unit_{label}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_signed_payload(signer: &PlayerIdentity, version: &str, asi: &[u8]) -> StagedUpdatePayload {
        let toml = format!("[signatures]\nversion = \"{version}\"\n").into_bytes();
        let asi_sig = sign_asi_bytes(asi, ASI_FILENAME, version, signer)
            .unwrap()
            .to_json();
        let toml_sig = sign_asi_bytes(&toml, SIGNATURES_TOML_FILENAME, version, signer)
            .unwrap()
            .to_json();
        StagedUpdatePayload {
            version: version.to_owned(),
            asi_asset_name: ASI_FILENAME.to_owned(),
            asi_bytes: asi.to_vec(),
            asi_sig_json: asi_sig,
            signatures_toml: Some((toml, toml_sig)),
            setup_exe: None,
            load_proxy: None,
        }
    }

    fn make_release(version: &str) -> GitHubRelease {
        GitHubRelease {
            tag_name: format!("v{version}"),
            version: version.to_owned(),
            assets: vec![],
            old_line: false,
        }
    }

    #[test]
    fn f02_missing_or_damaged_asi_with_valid_sidecar_offers_repair() {
        let target = temp_dir("f02_asi");
        let signer = PlayerIdentity::generate().unwrap();
        let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
        let payload = make_signed_payload(&signer, "1.5.2", b"MZ-VALID-ASI-PAYLOAD");
        apply_verified_staged_update(&target, &payload, &pubkey_hex).unwrap();

        let rel = make_release("1.5.2");
        // Healthy install is AlreadyCurrent with real hash.
        let healthy = plan_signed_update_for_release(&target, &pubkey_hex, &rel, false).unwrap();
        assert!(
            matches!(healthy, UpdatePlanAction::AlreadyCurrent { ref asi_blake3_hex, .. } if asi_blake3_hex.len() == 64),
            "expected AlreadyCurrent with 64-char hash, got {healthy:?}"
        );

        // Corrupt ASI bytes while keeping valid current sidecar: MUST offer Repair naming americasm.asi.
        fs::write(target.join(MODS_SUBDIR).join(ASI_FILENAME), b"CORRUPTED-ASI").unwrap();
        let damaged = plan_signed_update_for_release(&target, &pubkey_hex, &rel, false).unwrap();
        assert!(
            matches!(damaged, UpdatePlanAction::Repair { ref reason, .. } if reason.contains(ASI_FILENAME)),
            "damaged ASI must trigger Repair naming the artifact, got {damaged:?}"
        );

        // Remove ASI completely while keeping valid current sidecar: MUST offer Repair.
        fs::remove_file(target.join(MODS_SUBDIR).join(ASI_FILENAME)).unwrap();
        let missing = plan_signed_update_for_release(&target, &pubkey_hex, &rel, false).unwrap();
        assert!(
            matches!(missing, UpdatePlanAction::Repair { ref reason, .. } if reason.contains(ASI_FILENAME)),
            "missing ASI must trigger Repair naming the artifact, got {missing:?}"
        );

        let _ = fs::remove_dir_all(&target);
    }

    #[test]
    fn f02_damaged_host_copy_with_valid_sidecar_offers_repair() {
        let target = temp_dir("f02_host_copy");
        // VODKA in `bin\vodka.exe` loads an extra host copy from `bin\mods\americasm.asi`.
        fs::create_dir_all(target.join("bin")).unwrap();
        fs::write(target.join("bin").join("vodka.exe"), b"MZ").unwrap();

        let signer = PlayerIdentity::generate().unwrap();
        let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
        let payload = make_signed_payload(&signer, "1.5.2", b"MZ-VALID-ASI-HOSTCOPY");
        apply_verified_staged_update(&target, &payload, &pubkey_hex).unwrap();

        let host_copy = target.join("bin").join(MODS_SUBDIR).join(ASI_FILENAME);
        assert!(host_copy.is_file(), "VODKA host copy should have been installed");

        // Damage the host copy while keeping mods/americasm.asi and sidecar valid.
        fs::write(&host_copy, b"DAMAGED-HOST-COPY").unwrap();
        let rel = make_release("1.5.2");
        let plan = plan_signed_update_for_release(&target, &pubkey_hex, &rel, false).unwrap();
        assert!(
            matches!(plan, UpdatePlanAction::Repair { ref reason, .. } if reason.contains("bin")),
            "damaged host copy must trigger Repair naming the host copy, got {plan:?}"
        );

        let _ = fs::remove_dir_all(&target);
    }

    #[test]
    fn f02_fresh_dir_is_install_not_already_current() {
        let target = temp_dir("f02_fresh");
        let signer = PlayerIdentity::generate().unwrap();
        let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
        let rel = make_release(env!("CARGO_PKG_VERSION"));
        let plan = plan_signed_update_for_release(&target, &pubkey_hex, &rel, false).unwrap();
        assert!(
            matches!(plan, UpdatePlanAction::Install { .. }),
            "fresh folder must return Install, not AlreadyCurrent, got {plan:?}"
        );
        let _ = fs::remove_dir_all(&target);
    }

    #[test]
    fn f03_uninstall_blocks_on_corrupt_journal_and_preserves_install_and_backups() {
        let target = temp_dir("f03_uninstall_corrupt_journal");
        let signer = PlayerIdentity::generate().unwrap();
        let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
        let asi = b"MZ-LAST-WORKING-INSTALL-V1";
        let payload = make_signed_payload(&signer, "1.5.2", asi);
        apply_verified_staged_update(&target, &payload, &pubkey_hex).unwrap();

        let journal_path = target.join(UPDATE_JOURNAL_FILENAME);
        let backup_path = target
            .join(MODS_SUBDIR)
            .join(format!("{ASI_FILENAME}.old"));
        fs::write(&journal_path, b"CORRUPTED-JOURNAL-HEADER\n").unwrap();
        fs::write(&backup_path, asi).unwrap();

        let res = crate::uninstall(&target, false);
        assert!(
            res.is_err(),
            "uninstall MUST refuse when update recovery fails on corrupt journal, got {res:?}"
        );
        assert!(
            journal_path.is_file(),
            "corrupt journal must be preserved after blocked uninstall"
        );
        assert_eq!(
            fs::read(&backup_path).unwrap(),
            asi,
            "recovery backup copy must be preserved after blocked uninstall"
        );
        assert_eq!(
            fs::read(target.join(MODS_SUBDIR).join(ASI_FILENAME)).unwrap(),
            asi,
            "working install must NOT be destroyed by uninstall when recovery fails"
        );
        let _ = fs::remove_dir_all(&target);
    }

    #[test]
    fn f03_uninstall_and_update_block_on_locked_rollback_preserving_journal_and_backup() {
        let target = temp_dir("f03_locked_rollback");
        let signer = PlayerIdentity::generate().unwrap();
        let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());
        let working_asi = b"MZ-LAST-WORKING-V1";
        let payload_v1 = make_signed_payload(&signer, "1.5.1", working_asi);
        apply_verified_staged_update(&target, &payload_v1, &pubkey_hex).unwrap();

        // Simulate an interrupted update where americasm.asi was swapped to new bytes
        // and the previous working copy is in its `.old` backup, with a swapping journal.
        let asi_path = target.join(MODS_SUBDIR).join(ASI_FILENAME);
        let partial_v2 = b"MZ-PARTIAL-V2";
        let interrupted = apply_journaled_swaps_interrupted_for_test(
            &target,
            &[(asi_path.clone(), partial_v2.to_vec(), true)],
            2,
        );
        assert!(interrupted.is_err(), "interrupted swap must return error");
        let journal_path = target.join(UPDATE_JOURNAL_FILENAME);
        let backup_path = target.join(MODS_SUBDIR).join(format!("{ASI_FILENAME}.old"));
        assert!(journal_path.is_file(), "interrupted swap must leave journal");
        assert_eq!(fs::read(&backup_path).unwrap(), working_asi);

        // Lock the target file exclusively on Windows so rollback cannot remove/replace it.
        #[cfg(windows)]
        let _lock_handle = {
            use std::os::windows::fs::OpenOptionsExt;
            OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&asi_path)
                .unwrap()
        };

        // Uninstall must fail and preserve BOTH journal and backup copy.
        let uninstall_res = crate::uninstall(&target, false);
        assert!(
            uninstall_res.is_err(),
            "uninstall must block when rollback fails on locked target, got {uninstall_res:?}"
        );
        assert!(journal_path.is_file(), "journal must remain preserved");
        assert_eq!(
            fs::read(&backup_path).unwrap(),
            working_asi,
            "last working backup must remain intact"
        );

        // A new staged update must also block without overwriting the journal or backup.
        let payload_v2 = make_signed_payload(&signer, "1.5.2", b"MZ-NEW-V2");
        let update_res = apply_verified_staged_update(&target, &payload_v2, &pubkey_hex);
        assert!(
            update_res.is_err(),
            "staged update must block when unresolved journal cannot roll back"
        );
        assert!(journal_path.is_file(), "journal must stay preserved");
        assert_eq!(
            fs::read(&backup_path).unwrap(),
            working_asi,
            "backup must not be clobbered by subsequent update attempt"
        );

        // Release lock: recovery now succeeds cleanly and restores working_asi.
        #[cfg(windows)]
        drop(_lock_handle);
        let rec = recover_interrupted_update(&target).unwrap();
        assert_eq!(rec, UpdateRecovery::RolledBack);
        assert_eq!(fs::read(&asi_path).unwrap(), working_asi);
        assert!(!journal_path.exists());

        let _ = fs::remove_dir_all(&target);
    }

    fn complete_release_json(tag: &str, published_at: &str) -> String {
        format!(
            r#"{{
                "tag_name": "{tag}",
                "published_at": "{published_at}",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {{"name": "americasm.asi", "browser_download_url": "https://github.com/Vonsek/AmericasM/releases/download/{tag}/americasm.asi"}},
                    {{"name": "americasm.asi.sig.json", "browser_download_url": "https://github.com/Vonsek/AmericasM/releases/download/{tag}/americasm.asi.sig.json"}},
                    {{"name": "americasm-signatures.toml", "browser_download_url": "https://github.com/Vonsek/AmericasM/releases/download/{tag}/americasm-signatures.toml"}},
                    {{"name": "americasm-signatures.toml.sig.json", "browser_download_url": "https://github.com/Vonsek/AmericasM/releases/download/{tag}/americasm-signatures.toml.sig.json"}},
                    {{"name": "americasm_proxy.dll", "browser_download_url": "https://github.com/Vonsek/AmericasM/releases/download/{tag}/americasm_proxy.dll"}},
                    {{"name": "americasm_proxy.dll.sig.json", "browser_download_url": "https://github.com/Vonsek/AmericasM/releases/download/{tag}/americasm_proxy.dll.sig.json"}}
                ]
            }}"#
        )
    }

    fn partial_release_json(tag: &str, published_at: &str) -> String {
        // Half-uploaded release: has americasm.asi, missing its signature and profile/proxy.
        format!(
            r#"{{
                "tag_name": "{tag}",
                "published_at": "{published_at}",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {{"name": "americasm.asi", "browser_download_url": "https://github.com/Vonsek/AmericasM/releases/download/{tag}/americasm.asi"}}
                ]
            }}"#
        )
    }

    #[test]
    fn journal_metadata_errors_are_not_a_clean_recovery() {
        let invalid = Path::new("unreadable\0target");
        assert!(recover_interrupted_update(invalid).is_err());
    }

    #[test]
    fn release_line_distinguishes_the_two_v2_tags() {
        let tag = "v2.0.0";
        let stale = complete_release_json(tag, "2026-12-09T12:00:00Z");
        let current = complete_release_json(tag, "2026-12-13T12:00:00Z");
        assert!(resolve_github_release_check("1.5.2", &stale, || Ok(format!("[{stale}]"))).is_err());
        let next = resolve_github_release_check("1.5.2", &current, || panic!("unexpected fallback"))
            .expect("full assets from the current release line");
        assert_eq!(next.tag_name, tag);
        assert!(next.update_available);
        let same = resolve_github_release_check("2.0.0", &current, || panic!("unexpected fallback"))
            .unwrap();
        assert!(!same.update_available);
    }

    #[test]
    fn f04_half_uploaded_newest_without_complete_fallback_errors_never_selects_partial_or_current() {
        let partial_latest = partial_release_json("v1.6.0", "2026-12-13T12:00:00Z");
        // Release list only contains the same partial release and an old-line release.
        let list_json = format!(
            "[{}, {}]",
            partial_latest,
            complete_release_json("v2.0.0", "2026-12-09T12:00:00Z")
        );

        // Even when current_version == 1.6.0, must report unavailable assets error, NOT Ok(already current).
        let res_same = resolve_github_release_check("1.6.0", &partial_latest, || Ok(list_json.clone()));
        assert!(
            res_same.is_err(),
            "incomplete release with no complete fallback must error (unavailable assets), not return already current; got {res_same:?}"
        );

        // When current_version == 1.5.2, must NEVER select partial tag v1.6.0 as an install target.
        let res_older = resolve_github_release_check("1.5.2", &partial_latest, || Ok(list_json.clone()));
        assert!(
            res_older.is_err(),
            "incomplete release with no complete fallback must never select partial tag v1.6.0; got {res_older:?}"
        );

        // When release listing itself fails, must also error instead of returning partial v1.6.0.
        let res_list_err = resolve_github_release_check("1.5.2", &partial_latest, || {
            Err(InstallerError::Manifest("simulated release list outage".to_owned()))
        });
        assert!(
            res_list_err.is_err(),
            "failed release listing must not fall through to incomplete v1.6.0; got {res_list_err:?}"
        );

        // When a complete older new-line release exists in the list, fallback picks it and records skipped_incomplete_version.
        let list_with_fallback = format!(
            "[{}, {}]",
            partial_latest,
            complete_release_json("v1.5.2", "2026-12-12T12:00:00Z")
        );
        let fallback = resolve_github_release_check("1.5.1", &partial_latest, || {
            Ok(list_with_fallback.clone())
        })
        .expect("complete fallback release should succeed");
        assert_eq!(fallback.latest_version, "1.5.2");
        assert_eq!(fallback.skipped_incomplete_version.as_deref(), Some("1.6.0"));
        assert!(fallback.update_available);
    }

    #[test]
    fn f05_wrong_target_signed_delta_does_not_report_savings_and_retries_full_once() {
        let target = temp_dir("f05_wrong_target_delta");
        let signer = PlayerIdentity::generate().unwrap();
        let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());

        // Install v1.5.1 on disk.
        let old_asi = b"MZ-OLD-ASI-BUILD-1-5-1-CONTENT-0000000000";
        let v1 = make_signed_payload(&signer, "1.5.1", old_asi);
        apply_verified_staged_update(&target, &v1, &pubkey_hex).unwrap();

        // Target release is v1.5.2 with new_asi_real, signed with the same key.
        let new_asi_real = b"MZ-REAL-TARGET-BUILD-1-5-2-CONTENT-ABCDEF";
        let real_sig_json = sign_asi_bytes(new_asi_real, ASI_FILENAME, "1.5.2", &signer)
            .unwrap()
            .to_json();

        // Build a VALID signed delta patch from old_asi -> WRONG target build!
        let wrong_target_asi = b"MZ-WRONG-TARGET-BUILD-1-5-1-HOTFIX-999999";
        let wrong_delta = crate::delta_patch::create_delta_patch(old_asi, wrong_target_asi, &signer)
            .unwrap();

        let pre_hex = blake3::hash(old_asi).to_hex().to_string();
        let delta_name = delta_patch_asset_name(&pre_hex);
        let delta_url = format!("https://github.com/Vonsek/AmericasM/releases/download/v1.5.2/{delta_name}");
        let full_url = "https://github.com/Vonsek/AmericasM/releases/download/v1.5.2/americasm.asi".to_owned();
        let sig_url = "https://github.com/Vonsek/AmericasM/releases/download/v1.5.2/americasm.asi.sig.json".to_owned();

        let asi_asset = GitHubReleaseAsset {
            name: ASI_FILENAME.to_owned(),
            browser_download_url: full_url.clone(),
        };
        let asi_sig_asset = GitHubReleaseAsset {
            name: ASI_SIDECAR_FILENAME.to_owned(),
            browser_download_url: sig_url.clone(),
        };
        let release = GitHubRelease {
            tag_name: "v1.5.2".to_owned(),
            version: "1.5.2".to_owned(),
            old_line: false,
            assets: vec![
                asi_asset.clone(),
                asi_sig_asset.clone(),
                GitHubReleaseAsset {
                    name: delta_name,
                    browser_download_url: delta_url.clone(),
                },
            ],
        };

        let mut full_fetches = 0usize;
        let mut progress_msgs: Vec<String> = Vec::new();
        let (bytes, _sig_json, used_delta) = fetch_verified_asi_for_release(
            &target,
            &release,
            &asi_asset,
            &asi_sig_asset,
            &pubkey_hex,
            |url, _max| {
                if url == sig_url {
                    Ok(real_sig_json.as_bytes().to_vec())
                } else if url == delta_url {
                    Ok(wrong_delta.clone())
                } else if url == full_url {
                    full_fetches += 1;
                    Ok(new_asi_real.to_vec())
                } else {
                    Err(InstallerError::Manifest(format!("unexpected url {url}")))
                }
            },
            &mut |_pct, msg| progress_msgs.push(msg.to_owned()),
        )
        .expect("should fall back to full download once when delta targets wrong build");

        assert!(
            !used_delta,
            "wrong-target delta must NOT be accepted as used_delta"
        );
        assert_eq!(
            full_fetches, 1,
            "must retry full download exactly once on delta target mismatch"
        );
        assert_eq!(
            bytes, new_asi_real,
            "returned bytes must match the signed target release, not wrong-target delta output"
        );
        assert!(
            !progress_msgs.iter().any(|m| m.contains("instead of")),
            "must NOT report delta bandwidth savings before binding to chosen signed sidecar; msgs={progress_msgs:?}"
        );

        let _ = fs::remove_dir_all(&target);
    }

    #[test]
    fn f05_corrupt_full_payload_is_rejected_before_returning() {
        let target = temp_dir("f05_corrupt_full");
        let signer = PlayerIdentity::generate().unwrap();
        let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());

        let new_asi_real = b"MZ-REAL-TARGET-BUILD-1-5-2";
        let real_sig_json = sign_asi_bytes(new_asi_real, ASI_FILENAME, "1.5.2", &signer)
            .unwrap()
            .to_json();
        let full_url = "https://github.com/Vonsek/AmericasM/releases/download/v1.5.2/americasm.asi".to_owned();
        let sig_url = "https://github.com/Vonsek/AmericasM/releases/download/v1.5.2/americasm.asi.sig.json".to_owned();
        let asi_asset = GitHubReleaseAsset {
            name: ASI_FILENAME.to_owned(),
            browser_download_url: full_url.clone(),
        };
        let asi_sig_asset = GitHubReleaseAsset {
            name: ASI_SIDECAR_FILENAME.to_owned(),
            browser_download_url: sig_url.clone(),
        };
        let release = GitHubRelease {
            tag_name: "v1.5.2".to_owned(),
            version: "1.5.2".to_owned(),
            old_line: false,
            assets: vec![asi_asset.clone(), asi_sig_asset.clone()],
        };

        let res = fetch_verified_asi_for_release(
            &target,
            &release,
            &asi_asset,
            &asi_sig_asset,
            &pubkey_hex,
            |url, _max| {
                if url == sig_url {
                    Ok(real_sig_json.as_bytes().to_vec())
                } else {
                    Ok(b"MZ-CORRUPTED-FULL-PAYLOAD".to_vec())
                }
            },
            &mut |_, _| {},
        );
        assert!(
            res.is_err(),
            "corrupted full download must fail signature verification before any staging write; got {res:?}"
        );
        let _ = fs::remove_dir_all(&target);
    }

    #[test]
    fn f05_matching_signed_delta_verifies_against_sidecar_and_reports_savings() {
        let target = temp_dir("f05_matching_delta");
        let signer = PlayerIdentity::generate().unwrap();
        let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());

        let old_asi = vec![b'A'; 16 * 1024];
        let v1 = make_signed_payload(&signer, "1.5.1", &old_asi);
        apply_verified_staged_update(&target, &v1, &pubkey_hex).unwrap();

        let mut new_asi = old_asi.clone();
        new_asi[0..8].copy_from_slice(b"V152-NEW");
        let real_sig_json = sign_asi_bytes(&new_asi, ASI_FILENAME, "1.5.2", &signer)
            .unwrap()
            .to_json();
        let good_delta =
            crate::delta_patch::create_delta_patch(&old_asi, &new_asi, &signer).unwrap();

        let pre_hex = blake3::hash(&old_asi).to_hex().to_string();
        let delta_name = delta_patch_asset_name(&pre_hex);
        let delta_url = format!("https://github.com/Vonsek/AmericasM/releases/download/v1.5.2/{delta_name}");
        let full_url = "https://github.com/Vonsek/AmericasM/releases/download/v1.5.2/americasm.asi".to_owned();
        let sig_url = "https://github.com/Vonsek/AmericasM/releases/download/v1.5.2/americasm.asi.sig.json".to_owned();

        let asi_asset = GitHubReleaseAsset {
            name: ASI_FILENAME.to_owned(),
            browser_download_url: full_url.clone(),
        };
        let asi_sig_asset = GitHubReleaseAsset {
            name: ASI_SIDECAR_FILENAME.to_owned(),
            browser_download_url: sig_url.clone(),
        };
        let release = GitHubRelease {
            tag_name: "v1.5.2".to_owned(),
            version: "1.5.2".to_owned(),
            old_line: false,
            assets: vec![
                asi_asset.clone(),
                asi_sig_asset.clone(),
                GitHubReleaseAsset {
                    name: delta_name,
                    browser_download_url: delta_url.clone(),
                },
            ],
        };

        let mut progress_msgs = Vec::new();
        let (bytes, _sig, used_delta) = fetch_verified_asi_for_release(
            &target,
            &release,
            &asi_asset,
            &asi_sig_asset,
            &pubkey_hex,
            |url, _max| {
                if url == sig_url {
                    Ok(real_sig_json.as_bytes().to_vec())
                } else if url == delta_url {
                    Ok(good_delta.clone())
                } else {
                    panic!("full download must not be called when matching delta verifies: {url}")
                }
            },
            &mut |_pct, msg| progress_msgs.push(msg.to_owned()),
        )
        .expect("matching signed delta should succeed");

        assert!(used_delta);
        assert_eq!(bytes, new_asi);
        assert!(
            progress_msgs.iter().any(|m| m.contains("instead of")),
            "verified matching delta should report bandwidth savings"
        );
        let _ = fs::remove_dir_all(&target);
    }

    #[test]
    fn rate_limit_fallback_maps_github_api_and_builds_complete_direct_release() {
        assert!(is_github_rate_limit_error(&InstallerError::Manifest(
            "HTTPS endpoint returned HTTP 403".to_owned()
        )));
        assert!(is_github_rate_limit_error(&InstallerError::Manifest(
            "HTTPS endpoint returned HTTP 429".to_owned()
        )));
        assert!(!is_github_rate_limit_error(&InstallerError::Manifest(
            "HTTPS endpoint returned HTTP 404".to_owned()
        )));

        assert_eq!(
            direct_latest_asi_sig_url_for(DEFAULT_GITHUB_RELEASES_URL).as_deref(),
            Some("https://github.com/Vonsek/AmericasM/releases/latest/download/americasm.asi.sig.json")
        );
        assert!(direct_latest_asi_sig_url_for("https://evil.example/repos/a/b/releases/latest").is_none());

        let signer = PlayerIdentity::generate().unwrap();
        let sig_json = sign_asi_bytes(b"asi-201", ASI_FILENAME, "2.0.1", &signer)
            .unwrap()
            .to_json();
        let check = resolve_direct_sig_release_check("2.0.0", DEFAULT_GITHUB_RELEASES_URL, &sig_json)
            .expect("direct sidecar fallback should synthesize a complete release");
        assert_eq!(check.tag_name, "v2.0.1");
        assert_eq!(check.latest_version, "2.0.1");
        assert!(check.update_available);
        assert!(release_is_complete(&check.release));
        assert!(check.release.assets.iter().all(|a| {
            a.browser_download_url
                .starts_with("https://github.com/Vonsek/AmericasM/releases/download/v2.0.1/")
        }));
    }

    fn list_entry(tag: &str, prerelease: bool, draft: bool) -> String {
        let base = format!("https://github.com/Vonsek/AmericasM/releases/download/{tag}");
        let assets = [
            ASI_FILENAME,
            ASI_SIDECAR_FILENAME,
            SIGNATURES_TOML_FILENAME,
            SIGNATURES_TOML_SIG_FILENAME,
            crate::PROXY_RELEASE_FILENAME,
            "americasm_proxy.dll.sig.json",
        ]
        .iter()
        .map(|n| format!(r#"{{"name":"{n}","browser_download_url":"{base}/{n}"}}"#))
        .collect::<Vec<_>>()
        .join(",");
        format!(
            r#"{{"tag_name":"{tag}","draft":{draft},"prerelease":{prerelease},"published_at":"2026-12-15T22:00:00Z","assets":[{assets}]}}"#
        )
    }

    #[test]
    fn experimental_versions_are_recognised() {
        assert!(is_experimental_version("3.1.3-exp.42"));
        assert!(is_experimental_version("v3.1.3-exp.1+abc"));
        assert!(!is_experimental_version("3.1.2"));
        assert!(!is_experimental_version("3.2.0-rc.1"));
        assert!(!is_experimental_version("3.2.0-expert"));
        assert_eq!(UpdateChannel::parse(" Experimental\n"), UpdateChannel::Experimental);
        assert_eq!(UpdateChannel::parse("beta"), UpdateChannel::Stable);
    }

    #[test]
    fn channel_decides_when_a_release_replaces_the_install() {
        use UpdateChannel::{Experimental, Stable};
        // Newer always wins, on both channels.
        assert!(channel_wants_release(Stable, "3.1.3", "3.1.2"));
        assert!(channel_wants_release(Experimental, "3.1.3-exp.7", "3.1.3-exp.6"));
        assert!(channel_wants_release(Experimental, "3.1.3", "3.1.3-exp.9"));
        // Same version: nothing to do.
        assert!(!channel_wants_release(Experimental, "3.1.3-exp.7", "3.1.3-exp.7"));
        // Back on stable, a full release replaces a (higher numbered) experimental build ...
        assert!(channel_wants_release(Stable, "3.1.2", "3.1.3-exp.9"));
        // ... but the experimental channel keeps it, and stable never goes back otherwise.
        assert!(!channel_wants_release(Experimental, "3.1.2", "3.1.3-exp.9"));
        assert!(!channel_wants_release(Stable, "3.1.1", "3.1.2"));
    }

    #[test]
    fn leaving_experimental_never_goes_below_the_last_stable_release() {
        use UpdateChannel::{Experimental, Stable};
        assert!(stable_return_allowed(Stable, "3.1.3-exp.9", "3.1.2", Some("3.1.2")));
        assert!(stable_return_allowed(Stable, "3.1.3-exp.9", "3.1.2", None));
        assert!(!stable_return_allowed(Stable, "3.1.3-exp.9", "3.1.1", Some("3.1.2")));
        assert!(!stable_return_allowed(Experimental, "3.1.3-exp.9", "3.1.2", Some("3.1.2")));
        assert!(!stable_return_allowed(Stable, "3.1.3", "3.1.2", Some("3.1.2")));
        assert!(!stable_return_allowed(Stable, "3.1.3-exp.9", "3.1.3-exp.8", None));
    }

    #[test]
    fn experimental_channel_picks_the_newest_build_and_stable_ignores_it() {
        let list = format!(
            "[{},{},{},{}]",
            list_entry("v3.1.3-exp.12", true, true),
            list_entry("v3.1.3-exp.11", true, false),
            list_entry("v3.2.0-rc.1", true, false),
            list_entry("v3.1.2", false, false),
        );
        let exp = resolve_experimental_release_check("3.1.2", &list).unwrap();
        assert_eq!(exp.latest_version, "3.1.3-exp.11", "drafts and non-experimental pre-releases are skipped");
        assert!(exp.update_available);

        let stable = parse_github_release_list_json(&list).unwrap();
        assert_eq!(stable.len(), 1);
        assert_eq!(stable[0].version, "3.1.2");

        // A full release newer than every experimental build wins on the experimental channel.
        let list = format!(
            "[{},{}]",
            list_entry("v3.1.4", false, false),
            list_entry("v3.1.3-exp.11", true, false),
        );
        let exp = resolve_experimental_release_check("3.1.3-exp.11", &list).unwrap();
        assert_eq!(exp.latest_version, "3.1.4");
        assert!(exp.update_available);
    }

    #[test]
    fn only_full_releases_raise_the_stable_floor() {
        let target = temp_dir("stable_floor");
        let signer = PlayerIdentity::generate().unwrap();
        let pubkey = signer.verifying_key_bytes();
        let pubkey_hex = encode_ed25519_pubkey_hex(&pubkey);
        let stable = make_signed_payload(&signer, "3.1.2", b"MZ-STABLE-3-1-2");
        apply_verified_staged_update(&target, &stable, &pubkey_hex).unwrap();
        assert_eq!(verified_stable_floor(&target, &pubkey).as_deref(), Some("3.1.2"));
        let exp = make_signed_payload(&signer, "3.1.3-exp.4", b"MZ-EXPERIMENTAL-3-1-3-4");
        apply_verified_staged_update(&target, &exp, &pubkey_hex).unwrap();
        assert_eq!(verified_stable_floor(&target, &pubkey).as_deref(), Some("3.1.2"));
        assert_eq!(verified_release_floor(&target, &pubkey).as_deref(), Some("3.1.3-exp.4"));
        let _ = fs::remove_dir_all(&target);
    }
}
