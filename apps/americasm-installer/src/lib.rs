//! Standalone AmericasM verified client installer, uninstaller, and auto-updater (`americasm-installer`).
//!
//! Security guarantees:
//! - `#![deny(unsafe_code)]` across the entire crate (only isolated WinHTTP FFI in `winhttp.rs`).
//! - Verifies Ed25519 + BLAKE3 detached release signatures via [`americasm_proto::verify_asi_bytes`]
//!   **before** creating directories or writing any bytes to the target directory.
//! - Isolates all multiplayer state under `<target>/data-mp/` and **never** modifies `<target>/data/`.

#![deny(unsafe_code)]

pub mod appdata;
pub mod bug_report;
pub mod crash_bundle;
pub mod deeplink;
pub mod delta_patch;
pub mod game_dir;
pub mod host;
pub mod host_profiles;
pub mod host_settings;
pub mod hub;
pub mod launch_watch;
pub mod locator;
pub mod nat_probe;
pub mod player_id;
pub mod prefetch;
pub mod program;
pub mod update_health;
pub mod updater;
pub mod winhttp;
pub mod wizard;

pub use appdata::{
    AMERICASM_APPDATA_DIR_ENV, AMERICASM_PORTABLE_ENV, APP_SUBDIR, APPDATA_ROOT_SUBDIR,
    ASI_CRASH_LOG_FILENAME, AppDataBootstrapReport, AppDataLauncherConfig, AppDataLayout,
    AppDataStatus, DIAG_LOG_FILENAME, EffectiveLaunchSettings, IDENTITY_KEY_FILENAME,
    KEYBINDS_FILENAME, KVP_SUBDIR, LAUNCHER_CONFIG_JSON_FILENAME, LOGS_SUBDIR, NETDUMPS_SUBDIR,
    NUI_CACHE_SUBDIR, PLAY_LOG_FILENAME, RESOURCE_CACHE_SUBDIR, SETTINGS_INI_FILENAME,
    SINGLE_EXE_FILENAME, STREAM_CACHE_SUBDIR, TITLE_PROFILE_SUBDIR, bootstrap_single_exe_appdata,
    bootstrap_single_exe_appdata_with_registration, build_appdata_shortcut_specs,
    inspect_appdata_status, is_portable_mode_enabled, read_appdata_launcher_config,
    resolve_active_appdata_for_target, resolve_effective_launch_settings,
    resolve_effective_launch_settings_with, write_appdata_launcher_config,
};
pub use crash_bundle::{
    CrashBundleReport, export_redacted_crash_bundle,
    export_redacted_crash_bundle_with_localappdata, redact_sensitive_line,
};
pub use deeplink::{
    AMERICASM_SERVER_ENV, ConnectTarget, DEFAULT_AMERICASM_PORT, HKCU_PROTOCOL_KEY,
    ProtocolRegistrationSpec, SKIP_URL_PROTOCOL_ENV, build_hkcu_protocol_spec,
    parse_americasm_deep_link, register_americasm_url_protocol_hkcu,
    url_protocol_registration_skipped,
};
pub use delta_patch::{
    AMDPATCH_HEADER_LEN, AMDPATCH_MAGIC, AMDPATCH_SIG_LEN, AMDPATCH_VERSION, DeltaPatchError,
    DeltaPatchReport, apply_verified_delta_patch_file, create_delta_patch,
    verify_and_apply_delta_patch, write_release_delta_patch,
};
pub use host_profiles::{
    CatalogLoadSource, HOST_PROFILES_DOMAIN, HOST_PROFILES_FILENAME, HOST_PROFILES_SIG_FILENAME,
    HostProfileCatalog, HostProfileCatalogError, MAX_HOST_PROFILES_BYTES,
    host_profiles_transcript, sign_host_profiles_toml, verify_host_profiles_toml,
};
pub use hub::{
    AMERICASM_SERIES_S_ENV, HubPingResult, HubServerEntry, HubTab, KNOWN_SERVERS_FILENAME,
    LARP_SERIES_S_ENV, apply_ping_result, filter_hub_servers, guard_installer_mp_write_path,
    guard_installer_safe_output_path, known_servers_path_for_target, load_hub_servers,
    make_known_server_meta, mark_ping_offline, probe_server_udp, record_hub_recent_connection,
    sanitize_direct_connect_addr, set_hub_server_favorite,
};
pub use player_id::{
    PlayerIdRestore, backup_player_id, player_id_backup_name, player_id_key_path, read_player_id,
    restore_player_id,
};

pub use locator::{
    AutoDetectEnv, LAUNCHER_CMD_FILENAME, OFFICIAL_RELEASE_PUBKEY_HEX, SAVED_PATH_DIR,
    SAVED_PATH_FILENAME, auto_detect_install_dirs, default_saved_path_file,
    discover_install_candidates, is_likely_host_runtime_dir, load_saved_install_path,
    pick_folder_dialog, rank_install_candidates, resolve_release_pubkey, save_install_path,
    scan_shallow_candidates, write_launcher_script,
};

pub use program::{
    INSTALL_RECORD_FILENAME, PROGRAM_EXE_FILENAME, PROGRAM_EXE_SIG_FILENAME, ProgramExe,
    SKIP_REGISTRY_ENV, TidyReport, UNINSTALL_KEY, build_apps_entry, ensure_program_exe_from,
    ensure_program_exe_in_target, is_own_program_bytes, is_program_exe_name, own_install_folder,
    remove_legacy_files, tidy_install, update_install_record,
};
pub use updater::{
    DEFAULT_GITHUB_RELEASES_URL, GitHubRelease, GitHubReleaseAsset, GitHubUpdateCheck,
    MAX_GITHUB_RELEASE_JSON_BYTES, MAX_SIG_FILE_BYTES, MAX_SIGNATURES_TOML_BYTES,
    RELEASE_FLOOR_FILENAME, RELEASE_LINE, RELEASE_LINE_FILENAME, RecoveryOutcome,
    SETUP_EXE_FILENAME, SETUP_EXE_SIG_FILENAME, SIGNATURES_TOML_FILENAME,
    SIGNATURES_TOML_SIG_FILENAME, STABLE_FLOOR_FILENAME, StagedUpdatePayload,
    UPDATE_CHANNEL_ENV, UPDATE_CHANNEL_FILENAME, UPDATE_JOURNAL_FILENAME, UPDATE_LOCK_FILENAME,
    UpdateApplyReport, UpdateChannel, UpdatePlanAction, UpdateRecovery, VERSION_FILENAME,
    apply_verified_staged_update, channel_wants_release, check_github_latest_release,
    check_github_release_for_channel, is_experimental_version, read_update_channel,
    release_replaces_running_setup_on, resolve_experimental_release_check, save_update_channel,
    cleanup_stale_old_files,
    cleanup_stale_old_files_with, delta_patch_asset_name, ensure_update_recovered_for,
    fetch_verified_asi_for_release, install_is_old_line, is_installer_backup,
    newest_complete_release, parse_github_release_json, parse_github_release_list_json,
    perform_signed_github_update, perform_signed_github_update_with_progress,
    plan_signed_update_for_release, read_installed_version, recover_interrupted_update,
    release_is_complete, release_list_url_for, release_replaces_running_setup,
    resolve_github_release_check, try_delta_update_asi,
    try_recover_interrupted_update, verified_release_floor,
};
pub use winhttp::{
    GITHUB_API_ALLOWED_HOSTS, GITHUB_ASSET_ALLOWED_HOSTS, ParsedHttpsUrl, UPDATER_USER_AGENT,
    validate_allowed_https_url,
};
pub use wizard::{
    FolderInspection, FolderValidation, FriendlyError, GameLaunchSpec, HUB_SHORTCUT_FILENAME,
    InstallOptions, LAUNCHER_CONFIG_REL, LauncherConfig, PLAY_SHORTCUT_FILENAME, START_MENU_SUBDIR,
    ShortcutSpec, WizardAction, WizardMode, WizardOutcome, WizardPage, WizardState,
    build_game_launch_spec, build_game_launch_spec_with_appdata,
    build_game_launch_spec_with_options, build_game_launch_spec_with_server, build_shortcut_specs,
    format_hub_shortcut_args, format_launch_shortcut_args, friendly_error, host_display_name,
    inspect_folder_for_wizard, prepare_isolated_launch_dirs,
    prepare_isolated_launch_dirs_with_appdata, read_launcher_config, refresh_keeps_shortcut,
    shortcut_belongs_to, validate_install_folder, write_launcher_config,
};

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use americasm_proto::{
    AsiReleaseSignature, AsiSignError, asi_release_transcript, decode_ed25519_pubkey_hex,
    encode_ed25519_pubkey_hex, verify_asi_bytes, verify_ed25519_strict,
};
use thiserror::Error;

static TMP_WRITE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Returns `true` if `meta` (from `fs::symlink_metadata`) represents a symlink or Windows
/// NTFS reparse point (junction / mount point / directory symlink).
pub(crate) fn is_symlink_or_reparse_point(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// Canonical filename installed inside `<target>/mods/`.
pub const ASI_FILENAME: &str = "americasm.asi";
/// Detached signature sidecar filename installed alongside the module.
pub const ASI_SIDECAR_FILENAME: &str = "americasm.asi.sig.json";
/// Subdirectory under `<target>` where runtime modules are installed.
pub const MODS_SUBDIR: &str = "mods";
/// Signature profile the mod reads from its own folder.
pub const SIGNATURES_FILENAME: &str = "americasm-signatures.toml";
/// Install marker written at `<target>/cta-mp.enabled` (install state for status/uninstall).
/// The ASI only honours a marker placed beside `americasm.asi` (`<target>/mods/`), and the
/// installer never writes one there: MP stays opt-in through the launcher's `AMERICASM_MP=1`.
pub const ENABLED_MARKER_FILENAME: &str = "cta-mp.enabled";
/// Isolated multiplayer data directory created at `<target>/data-mp/`.
pub const DATA_MP_SUBDIR: &str = "data-mp";
/// Singleplayer data directory that the installer MUST NEVER touch.
pub const SP_DATA_SUBDIR: &str = "data";
/// Install receipt JSON stored inside `<target>/data-mp/`.
pub const INSTALL_RECEIPT_FILENAME: &str = "americasm-install.json";
/// Maximum `.asi` payload size loaded into memory for verification (`64 MiB`).
pub const MAX_ASI_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum HTTP response bytes accepted from an update manifest server (`32 KiB`).
pub const MAX_MANIFEST_HTTP_BYTES: usize = 32 * 1024;

#[derive(Debug, Error)]
pub enum InstallerError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("target directory '{0}' does not exist or is not a directory")]
    InvalidTargetDir(PathBuf),
    #[error("source module '{0}' does not exist or is not a file")]
    InvalidAsiFile(PathBuf),
    #[error("source module exceeds maximum allowed size of {MAX_ASI_BYTES} bytes")]
    AsiTooLarge,
    #[error("invalid Ed25519 signer public key hex (expected 64 hex characters)")]
    InvalidPublicKeyHex,
    #[error("release signature verification failed: {0}")]
    SignatureVerification(#[from] AsiSignError),
    #[error("refusing unsafe path '{0}'")]
    UnsafePath(String),
    #[error("update manifest error: {0}")]
    Manifest(String),
    /// Verified files could not be put in place. Every file was put back as it was, unless the
    /// message says otherwise (then the next start finishes the job).
    #[error("update could not be installed: {0}")]
    UpdateApply(String),
    /// The updater stopped before it contacted anything (an interrupted update is unresolved), so
    /// nothing says whether an update check would have worked.
    #[error("{0}")]
    UpdateBlocked(String),
    /// The installed files the game would load do not match their signatures.
    #[error("installed AmericasM files failed verification: {0}")]
    Integrity(String),
}

/// Request parameters for a verified installation.
#[derive(Clone, Debug)]
pub struct InstallRequest {
    pub target_dir: PathBuf,
    pub asi_path: PathBuf,
    pub sig_path: PathBuf,
    pub expected_pubkey_hex: String,
    pub expected_version: Option<String>,
}

/// Result receipt produced after a verified installation succeeds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallReceipt {
    pub installed_profile: bool,
    pub version: String,
    pub filename: String,
    pub blake3_hex: String,
    pub signer_pubkey_hex: String,
    pub installed_asi_path: PathBuf,
    pub installed_sig_path: PathBuf,
    pub marker_path: PathBuf,
    pub data_mp_dir: PathBuf,
}

/// Result summary produced by [`uninstall`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UninstallReport {
    pub removed_asi: bool,
    pub removed_sig: bool,
    pub removed_marker: bool,
    pub removed_data_mp: bool,
    pub removed_empty_mods_dir: bool,
    /// Files still in use (the running `AmericasM.exe`), to remove once the program has exited
    /// (`program::remove_after_exit`).
    pub pending_after_exit: Vec<PathBuf>,
    /// Files kept because they changed since Setup placed them, so they cannot be shown to be
    /// ours (a locally built mod, an edited profile).
    pub kept_modified: Vec<PathBuf>,
    /// Files of ours that could not be removed (in use, no permission). The record of installed
    /// files is kept for a later uninstall.
    pub failed: Vec<PathBuf>,
}

/// Current installation health returned by [`inspect_install`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallStatus {
    pub installed: bool,
    pub marker_present: bool,
    pub data_mp_present: bool,
    pub sp_data_present: bool,
    pub version: Option<String>,
    pub blake3_hex: Option<String>,
    pub signature_valid: Option<bool>,
}

/// Update manifest parsed from an auto-update endpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpdateManifest {
    pub version: String,
    pub filename: String,
    pub blake3_hex: String,
    pub signer_pubkey_hex: String,
    pub signature_hex: String,
    pub download_url: Option<String>,
}

/// Result returned by [`check_update_from_url`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub manifest: UpdateManifest,
}

/// Reads and verifies the signature profile of the release whose module is `asi_path`: the
/// `americasm-signatures.toml` beside it, against the same key and version as the module.
/// `Ok(None)` when the release has no profile.
fn load_verified_profile(
    asi_path: &Path,
    expected_pubkey: &[u8; 32],
    version: &str,
) -> Result<Option<(Vec<u8>, AsiReleaseSignature)>, InstallerError> {
    let release_dir = asi_path.parent().unwrap_or_else(|| Path::new("."));
    let toml_src = release_dir.join(SIGNATURES_TOML_FILENAME);
    let sig_src = release_dir.join(SIGNATURES_TOML_SIG_FILENAME);
    if !toml_src.is_file() || !sig_src.is_file() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    File::open(&toml_src)?
        .take(MAX_SIGNATURES_TOML_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_SIGNATURES_TOML_BYTES {
        return Err(InstallerError::Manifest(
            "americasm-signatures.toml exceeds maximum size".to_owned(),
        ));
    }
    let sig = AsiReleaseSignature::load_json(&sig_src)?;
    verify_asi_bytes(
        &bytes,
        SIGNATURES_TOML_FILENAME,
        Some(version),
        &sig,
        expected_pubkey,
    )?;
    Ok(Some((bytes, sig)))
}

/// Installs the signature profile of the release whose module is `asi_path`: the
/// `americasm-signatures.toml` beside it, verified against the same key and version as the
/// module, goes to the game folder and to `mods\` (the mod reads that copy first), its signature
/// to the game folder. Returns false, changing nothing, when the release has no profile.
pub fn install_signatures_profile(
    asi_path: &Path,
    target_dir: &Path,
    expected_pubkey_hex: &str,
    version: &str,
) -> Result<bool, InstallerError> {
    let expected_pubkey = decode_ed25519_pubkey_hex(expected_pubkey_hex.trim())
        .ok_or(InstallerError::InvalidPublicKeyHex)?;
    let Some((bytes, sig)) = load_verified_profile(asi_path, &expected_pubkey, version)? else {
        return Ok(false);
    };
    let toml_dest = target_dir.join(SIGNATURES_TOML_FILENAME);
    let mods_toml_dest = target_dir.join(MODS_SUBDIR).join(SIGNATURES_TOML_FILENAME);
    let sig_dest = target_dir.join(SIGNATURES_TOML_SIG_FILENAME);
    for p in [&toml_dest, &mods_toml_dest, &sig_dest] {
        ensure_outside_sp_data(target_dir, p)?;
    }
    atomic_write(&toml_dest, &bytes)?;
    atomic_write(&mods_toml_dest, &bytes)?;
    atomic_write(&sig_dest, sig.to_json().as_bytes())?;
    Ok(true)
}

/// Verifies the `.asi` binary against its detached Ed25519 + BLAKE3 sidecar and installs it cleanly.
///
/// Every input is verified first: the module, the signature profile beside it (required), and
/// the pass-through library beside it when the detected host needs one (required then). If any
/// check fails, **nothing** is created or modified inside `req.target_dir`. The files are then
/// installed as one journaled transaction (see [`updater::recover_interrupted_update`]), the
/// version files last. Singleplayer `<target>/data/` is never read or modified.
pub fn install_verified(req: &InstallRequest) -> Result<InstallReceipt, InstallerError> {
    validate_target_dir(&req.target_dir)?;

    let expected_pubkey = decode_ed25519_pubkey_hex(req.expected_pubkey_hex.trim())
        .ok_or(InstallerError::InvalidPublicKeyHex)?;

    // 1. Load sidecar and binary bytes via a single bounded file handle (zero metadata/read TOCTOU)
    //    FIRST — zero writes to target_dir until cryptographically verified!
    let asi_file = File::open(&req.asi_path)
        .map_err(|_| InstallerError::InvalidAsiFile(req.asi_path.clone()))?;
    let asi_meta = asi_file
        .metadata()
        .map_err(|_| InstallerError::InvalidAsiFile(req.asi_path.clone()))?;
    if !asi_meta.is_file() {
        return Err(InstallerError::InvalidAsiFile(req.asi_path.clone()));
    }
    let mut asi_bytes = Vec::new();
    asi_file
        .take(MAX_ASI_BYTES.saturating_add(1))
        .read_to_end(&mut asi_bytes)?;
    if asi_bytes.len() as u64 > MAX_ASI_BYTES {
        return Err(InstallerError::AsiTooLarge);
    }

    let sig = AsiReleaseSignature::load_json(&req.sig_path)?;
    verify_asi_bytes(
        &asi_bytes,
        ASI_FILENAME,
        req.expected_version.as_deref(),
        &sig,
        &expected_pubkey,
    )?;

    // 2. The rest of the release, verified against the same key and version.
    let profile = load_verified_profile(&req.asi_path, &expected_pubkey, &sig.version)?
        .ok_or_else(|| {
            InstallerError::Manifest(format!(
                "the release is incomplete: '{SIGNATURES_TOML_FILENAME}' and its signature must be beside '{ASI_FILENAME}'"
            ))
        })?;
    let release_dir = req.asi_path.parent().unwrap_or_else(|| Path::new("."));
    let proxy = read_release_proxy(release_dir)?;
    let proxy = plan_load_proxy(
        &req.target_dir,
        proxy.as_ref().map(|(b, s)| (b.as_slice(), s)),
        &sig.version,
        &expected_pubkey,
    )?;

    // 3. Install everything as one transaction.
    let mods_dir = req.target_dir.join(MODS_SUBDIR);
    let data_mp_dir = req.target_dir.join(DATA_MP_SUBDIR);
    updater::commit_verified_release(
        &req.target_dir,
        &updater::VerifiedRelease {
            asi_bytes: &asi_bytes,
            asi_sig: sig.clone(),
            profile: Some((profile.0.as_slice(), profile.1)),
            setup: None,
            proxy,
        },
    )?;

    Ok(InstallReceipt {
        installed_profile: true,
        version: sig.version,
        filename: sig.filename,
        blake3_hex: sig.blake3_hex,
        signer_pubkey_hex: sig.signer_pubkey_hex,
        installed_asi_path: mods_dir.join(ASI_FILENAME),
        installed_sig_path: mods_dir.join(ASI_SIDECAR_FILENAME),
        marker_path: req.target_dir.join(ENABLED_MARKER_FILENAME),
        data_mp_dir,
    })
}

/// Every copy of the mod (and the signature profile beside it) the detected host needs besides
/// `<target>\mods\americasm.asi`, as `(path, bytes)`. Checks each path and creates its folder.
pub(crate) fn plan_host_mod_copies(
    target_dir: &Path,
    asi_bytes: &[u8],
    profile: Option<&[u8]>,
    local_appdata: Option<&Path>,
) -> Result<Vec<(PathBuf, Vec<u8>)>, InstallerError> {
    let Some(host) = host::detect_host_in(target_dir, local_appdata) else {
        return Ok(Vec::new());
    };
    let mut plan: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    for (dir, name) in host.extra_mod_locations(target_dir, local_appdata) {
        let dest = dir.join(&name);
        let profile_dest = dir.join(SIGNATURES_FILENAME);
        if dest.starts_with(target_dir) {
            ensure_outside_sp_data(target_dir, &dest)?;
            ensure_outside_sp_data(target_dir, &profile_dest)?;
            fs::create_dir_all(&dir)?;
        } else {
            // A host folder outside the install folder: it cannot be singleplayer `data/`, but
            // the symlink and junction checks still apply from that folder down.
            fs::create_dir_all(&dir)?;
            ensure_outside_sp_data(&dir, &dest)?;
            ensure_outside_sp_data(&dir, &profile_dest)?;
        }
        if !plan.iter().any(|(p, _)| p == &dest) {
            plan.push((dest, asi_bytes.to_vec()));
        }
        if let Some(bytes) = profile
            && !plan.iter().any(|(p, _)| p == &profile_dest)
            && profile_dest != target_dir.join(MODS_SUBDIR).join(SIGNATURES_FILENAME)
        {
            plan.push((profile_dest, bytes.to_vec()));
        }
    }
    Ok(plan)
}

/// Places copies of the verified mod where the detected host actually loads mods from, when
/// that is not `<target>/mods/americasm.asi` (see [`host`]): beside the host program, in a
/// per-user folder, or under a `.dll` name. The signature profile goes beside each copy, because
/// the mod looks for it in its own folder. No multiplayer marker is written: a per-user folder is
/// shared by every install of that host, and multiplayer is switched on by the launcher only.
/// Returns the paths written.
pub fn install_host_mod_copy(
    target_dir: &Path,
    asi_bytes: &[u8],
) -> Result<Vec<PathBuf>, InstallerError> {
    let local_appdata = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    install_host_mod_copy_with(target_dir, asi_bytes, local_appdata.as_deref())
}

/// Testable core of [`install_host_mod_copy`] with `%LOCALAPPDATA%` passed in.
pub fn install_host_mod_copy_with(
    target_dir: &Path,
    asi_bytes: &[u8],
    local_appdata: Option<&Path>,
) -> Result<Vec<PathBuf>, InstallerError> {
    let signatures = fs::read(target_dir.join(MODS_SUBDIR).join(SIGNATURES_FILENAME)).ok();
    let plan = plan_host_mod_copies(target_dir, asi_bytes, signatures.as_deref(), local_appdata)?;
    let mut written = Vec::new();
    for (dest, bytes) in plan {
        atomic_write(&dest, &bytes)?;
        if !dest
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(SIGNATURES_FILENAME))
        {
            written.push(dest);
        }
    }
    Ok(written)
}

/// Installs the pass-through library of `americasm-proxy` beside the host program, under the
/// name of a system library that program imports, so the mod loads in a host without a mod
/// loader. `proxy_bytes` must be that library. Returns the path written.
///
/// Refuses when no host program is known, when the host imports none of the libraries the
/// pass-through can stand in for, and when a file of that name that is not ours is already there.
pub fn install_load_proxy(
    target_dir: &Path,
    proxy_bytes: &[u8],
) -> Result<PathBuf, InstallerError> {
    validate_target_dir(target_dir)?;
    if !host::is_own_proxy(proxy_bytes) {
        return Err(InstallerError::Manifest(
            "the file given is not the AmericasM pass-through library".to_owned(),
        ));
    }
    let Some(profile) = host::detect_host(target_dir) else {
        return Err(InstallerError::Manifest(format!(
            "no host program found in '{}': name it in {}",
            target_dir.display(),
            host::HOSTS_FILE_NAME
        )));
    };
    let imports = host::read_file_capped(&profile.exe, host::MAX_PROXY_SCAN_BYTES)
        .map(|bytes| host::imported_libraries(&bytes))
        .unwrap_or_default();
    let Some(name) = host::choose_proxy_name(&imports) else {
        return Err(InstallerError::Manifest(format!(
            "'{}' imports none of {:?}, so the pass-through library would not be loaded",
            profile.exe.display(),
            host::PROXY_FILE_NAMES
        )));
    };
    let dest = profile.exe_dir().join(name);
    ensure_outside_sp_data(target_dir, &dest)?;
    if let Some(existing) = host::read_file_capped(&dest, host::MAX_PROXY_SCAN_BYTES)
        && !host::is_own_proxy(&existing)
    {
        return Err(InstallerError::UnsafePath(format!(
            "'{}' already exists and is not ours; not replacing it",
            dest.display()
        )));
    }
    if dest.exists() && host::read_file_capped(&dest, host::MAX_PROXY_SCAN_BYTES).is_none() {
        return Err(InstallerError::UnsafePath(dest.display().to_string()));
    }
    atomic_write(&dest, proxy_bytes)?;
    Ok(dest)
}

/// File name of the pass-through library in a release, beside `americasm.asi`.
pub const PROXY_RELEASE_FILENAME: &str = "americasm_proxy.dll";
/// Its signature sidecar, signed with the release key like the mod itself.
pub const PROXY_RELEASE_SIG_FILENAME: &str = "americasm_proxy.dll.sig.json";

/// The pass-through library as it will be installed: where, the verified bytes, its signature.
#[derive(Clone, Debug)]
pub struct ProxyPlacement {
    pub dest: PathBuf,
    pub bytes: Vec<u8>,
    pub sig: AsiReleaseSignature,
}

/// Where the pass-through library must go for the host detected in `target_dir`: `Ok(None)`
/// when no host is found or the host loads mods itself. An error when the host needs it but
/// imports none of the system libraries it can stand in for (no supported load path), or when
/// a file of that name that is not ours is in the way.
pub fn load_proxy_destination(target_dir: &Path) -> Result<Option<PathBuf>, InstallerError> {
    let Some(profile) = host::detect_host(target_dir) else {
        return Ok(None);
    };
    if profile.mod_loader_known {
        return Ok(None);
    }
    let imports = host::read_file_capped(&profile.exe, host::MAX_PROXY_SCAN_BYTES)
        .map(|exe| host::imported_libraries(&exe))
        .unwrap_or_default();
    let Some(name) = host::choose_proxy_name(&imports) else {
        return Err(InstallerError::Manifest(format!(
            "'{}' has no mod loader and imports none of {:?}, so AmericasM cannot be loaded into it",
            profile.exe.display(),
            host::PROXY_FILE_NAMES
        )));
    };
    let dest = profile.exe_dir().join(name);
    ensure_outside_sp_data(target_dir, &dest)?;
    if dest.exists()
        && !host::read_file_capped(&dest, host::MAX_PROXY_SCAN_BYTES)
            .is_some_and(|bytes| host::is_own_proxy(&bytes))
    {
        return Err(InstallerError::UnsafePath(format!(
            "'{}' already exists and is not ours; not replacing it",
            dest.display()
        )));
    }
    Ok(Some(dest))
}

/// The pass-through library and its signature from a release folder, when both are there.
fn read_release_proxy(
    release_dir: &Path,
) -> Result<Option<(Vec<u8>, AsiReleaseSignature)>, InstallerError> {
    let proxy_path = release_dir.join(PROXY_RELEASE_FILENAME);
    let sig_path = release_dir.join(PROXY_RELEASE_SIG_FILENAME);
    if !proxy_path.is_file() || !sig_path.is_file() {
        return Ok(None);
    }
    let Some(bytes) = host::read_file_capped(&proxy_path, MAX_ASI_BYTES) else {
        return Err(InstallerError::AsiTooLarge);
    };
    Ok(Some((bytes, AsiReleaseSignature::load_json(&sig_path)?)))
}

/// Decides and verifies the pass-through library for the host in `target_dir`, changing
/// nothing. `Ok(None)` when the host needs none. When it needs one, `proxy` must be given and
/// verify against `pubkey` and the release `version`; otherwise this is an error.
pub(crate) fn plan_load_proxy(
    target_dir: &Path,
    proxy: Option<(&[u8], &AsiReleaseSignature)>,
    version: &str,
    pubkey: &[u8; 32],
) -> Result<Option<ProxyPlacement>, InstallerError> {
    let Some(dest) = load_proxy_destination(target_dir)? else {
        return Ok(None);
    };
    let Some((bytes, sig)) = proxy else {
        return Err(InstallerError::Manifest(format!(
            "this game host needs '{PROXY_RELEASE_FILENAME}' with its signature, and the release does not have it"
        )));
    };
    verify_asi_bytes(bytes, PROXY_RELEASE_FILENAME, Some(version), sig, pubkey)?;
    if !host::is_own_proxy(bytes) {
        return Err(InstallerError::Manifest(
            "the release's pass-through library is not the AmericasM one".to_owned(),
        ));
    }
    Ok(Some(ProxyPlacement {
        dest,
        bytes: bytes.to_vec(),
        sig: sig.clone(),
    }))
}

/// Part of the normal install: when the host is not known to load the mod by itself, installs
/// the pass-through library found beside the release's `americasm.asi`, after checking its
/// signature against the same release key, and keeps its signature in `mods\`. Returns the
/// path written, or `None` when the host needs no pass-through library. A host that needs one
/// but has no supported load path, a release without it, or a library whose signature does not
/// verify is an error, before anything is written.
pub fn install_signed_load_proxy(
    target_dir: &Path,
    release_dir: &Path,
    expected_pubkey: &[u8; 32],
) -> Result<Option<PathBuf>, InstallerError> {
    if load_proxy_destination(target_dir)?.is_none() {
        return Ok(None);
    }
    let proxy = read_release_proxy(release_dir)?;
    let version = proxy
        .as_ref()
        .map(|(_, s)| s.version.clone())
        .unwrap_or_default();
    let Some(placement) = plan_load_proxy(
        target_dir,
        proxy.as_ref().map(|(b, s)| (b.as_slice(), s)),
        &version,
        expected_pubkey,
    )?
    else {
        return Ok(None);
    };
    let sig_dest = target_dir
        .join(MODS_SUBDIR)
        .join(PROXY_RELEASE_SIG_FILENAME);
    ensure_outside_sp_data(target_dir, &sig_dest)?;
    let dest = install_load_proxy(target_dir, &placement.bytes)?;
    fs::create_dir_all(target_dir.join(MODS_SUBDIR))?;
    atomic_write(&sig_dest, placement.sig.to_json().as_bytes())?;
    Ok(Some(dest))
}

/// What an uninstall step did with the files it looked at.
#[derive(Default)]
struct RemovalTally {
    removed: Vec<PathBuf>,
    kept_modified: Vec<PathBuf>,
    failed: Vec<PathBuf>,
}

impl RemovalTally {
    /// Removes `path` only when `is_ours` holds for its content: a file that changed (or is not
    /// ours) is kept and listed, a removal that fails is listed. Returns `true` when removed.
    fn remove_if(&mut self, path: &Path, is_ours: impl FnOnce(&[u8]) -> bool) -> bool {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        if is_symlink_or_reparse_point(&meta) || !meta.is_file() {
            self.kept_modified.push(path.to_path_buf());
            return false;
        }
        if meta.len() > MAX_ASI_BYTES {
            self.kept_modified.push(path.to_path_buf());
            return false;
        }
        // A file that cannot be read (held open by the game) cannot be removed either.
        let Ok(bytes) = fs::read(path) else {
            self.failed.push(path.to_path_buf());
            return false;
        };
        if !is_ours(&bytes) {
            self.kept_modified.push(path.to_path_buf());
            return false;
        }
        match fs::remove_file(path) {
            Ok(()) => {
                self.removed.push(path.to_path_buf());
                true
            }
            Err(_) => {
                self.failed.push(path.to_path_buf());
                false
            }
        }
    }
}

/// `true` when `bytes` hash to the file a signature describes.
fn matches_sig(sig: Option<&AsiReleaseSignature>, bytes: &[u8]) -> bool {
    sig.is_some_and(|s| {
        blake3::hash(bytes)
            .to_hex()
            .as_str()
            .eq_ignore_ascii_case(&s.blake3_hex)
    })
}

/// `true` when `bytes` are a signature sidecar for `filename`.
fn is_sidecar_for(bytes: &[u8], filename: &str) -> bool {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|t| AsiReleaseSignature::from_json(t).ok())
        .is_some_and(|s| s.filename.eq_ignore_ascii_case(filename))
}

/// Removes the copies of the mod that [`install_host_mod_copy`] placed for the detected host
/// (beside the host program, in a per-user folder, or under a `.dll` name), with the signature
/// profile beside each. Only files named `americasm*` whose content matches the installed
/// module or profile signature are removed; changed ones are kept.
fn remove_host_mod_copies(
    target_dir: &Path,
    asi_sig: Option<&AsiReleaseSignature>,
    profile_sig: Option<&AsiReleaseSignature>,
    tally: &mut RemovalTally,
) {
    let local_appdata = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let Some(profile) = host::detect_host_in(target_dir, local_appdata.as_deref()) else {
        return;
    };
    for (dir, name) in profile.extra_mod_locations(target_dir, local_appdata.as_deref()) {
        if !name.to_ascii_lowercase().starts_with("americasm") {
            continue;
        }
        let dest = dir.join(&name);
        let safe = if dest.starts_with(target_dir) {
            ensure_outside_sp_data(target_dir, &dest).is_ok()
        } else {
            ensure_outside_sp_data(&dir, &dest).is_ok()
        };
        if !safe {
            continue;
        }
        tally.remove_if(&dest, |b| matches_sig(asi_sig, b));
        let profile_copy = dir.join(SIGNATURES_FILENAME);
        if dir != target_dir.join(MODS_SUBDIR) {
            tally.remove_if(&profile_copy, |b| matches_sig(profile_sig, b));
        }
    }
}

/// Removes the pass-through library installed by [`install_load_proxy`]. Files of the same
/// names that are not ours are left alone. Returns the paths removed.
pub fn remove_load_proxy(target_dir: &Path) -> Result<Vec<PathBuf>, InstallerError> {
    validate_target_dir(target_dir)?;
    let mut removed = Vec::new();
    for dir in [target_dir.join("bin"), target_dir.to_path_buf()] {
        for name in host::PROXY_FILE_NAMES {
            let path = dir.join(name);
            if host::read_file_capped(&path, host::MAX_PROXY_SCAN_BYTES)
                .is_some_and(|bytes| host::is_own_proxy(&bytes))
            {
                fs::remove_file(&path)?;
                removed.push(path);
            }
        }
    }
    Ok(removed)
}

/// Cleanly removes installed AmericasM files without touching singleplayer `<target>/data/`.
///
/// A file is removed only when it can be shown to be ours: its hash matches the installed
/// signature (or the record of installed files), or its content is what Setup writes. A file
/// that changed is kept and listed in [`UninstallReport::kept_modified`]; a file of ours that
/// cannot be removed is listed in [`UninstallReport::failed`], and the record of installed
/// files is kept so a later uninstall can finish.
pub fn uninstall(
    target_dir: &Path,
    purge_data_mp: bool,
) -> Result<UninstallReport, InstallerError> {
    validate_target_dir(target_dir)?;

    let mods_dir = target_dir.join(MODS_SUBDIR);
    let asi_path = mods_dir.join(ASI_FILENAME);
    let sig_path = mods_dir.join(ASI_SIDECAR_FILENAME);
    let marker_path = target_dir.join(ENABLED_MARKER_FILENAME);
    let data_mp_dir = target_dir.join(DATA_MP_SUBDIR);
    let receipt_path = data_mp_dir.join(INSTALL_RECEIPT_FILENAME);
    let floor_path = data_mp_dir.join(updater::RELEASE_FLOOR_FILENAME);
    let stable_floor_path = data_mp_dir.join(updater::STABLE_FLOOR_FILENAME);
    let toml_sig_path = target_dir.join(SIGNATURES_TOML_SIG_FILENAME);
    let proxy_sig_path = mods_dir.join(PROXY_RELEASE_SIG_FILENAME);

    for p in [
        &asi_path,
        &sig_path,
        &marker_path,
        &data_mp_dir,
        &receipt_path,
        &floor_path,
        &stable_floor_path,
        &toml_sig_path,
        &proxy_sig_path,
    ] {
        ensure_outside_sp_data(target_dir, p)?;
    }

    // An update cut short must be cleanly resolved first; if recovery fails (corrupt journal,
    // locked rollback target, missing backup), block uninstall so the journal, recovery copies,
    // and last working install are never destroyed.
    updater::ensure_update_recovered_for(target_dir, "uninstall")?;

    let asi_sig = AsiReleaseSignature::load_json(&sig_path).ok();
    let profile_sig = AsiReleaseSignature::load_json(&toml_sig_path).ok();
    let recorded = program::recorded_hashes(target_dir);
    let in_record = |path: &Path, bytes: &[u8]| {
        let hash = blake3::hash(bytes).to_hex().to_string();
        path.strip_prefix(target_dir).ok().is_some_and(|rel| {
            let rel = rel.to_string_lossy().replace('\\', "/");
            recorded
                .iter()
                .any(|(h, n)| h == &hash && n.eq_ignore_ascii_case(&rel))
        })
    };
    let mut tally = RemovalTally::default();

    // The pass-through library of hosts without a mod loader (only files that are ours).
    for dir in [target_dir.join("bin"), target_dir.to_path_buf()] {
        for name in host::PROXY_FILE_NAMES {
            let path = dir.join(name);
            if host::read_file_capped(&path, host::MAX_PROXY_SCAN_BYTES)
                .is_some_and(|bytes| host::is_own_proxy(&bytes))
            {
                tally.remove_if(&path, host::is_own_proxy);
            }
        }
    }
    remove_host_mod_copies(
        target_dir,
        asi_sig.as_ref(),
        profile_sig.as_ref(),
        &mut tally,
    );

    let removed_asi = tally.remove_if(&asi_path, |b| {
        matches_sig(asi_sig.as_ref(), b) || in_record(&asi_path, b)
    });
    for p in [
        mods_dir.join(SIGNATURES_FILENAME),
        target_dir.join(SIGNATURES_TOML_FILENAME),
    ] {
        tally.remove_if(&p, |b| {
            matches_sig(profile_sig.as_ref(), b) || in_record(&p, b)
        });
    }
    let removed_marker = tally.remove_if(&marker_path, |b| b.starts_with(b"enabled=1\n"));
    tally.remove_if(&receipt_path, |b| {
        std::str::from_utf8(b)
            .ok()
            .and_then(|t| parse_flat_json_strings(t).ok())
            .is_some_and(|m| m.contains_key("version") && m.contains_key("blake3_hex"))
    });
    tally.remove_if(&target_dir.join(VERSION_FILENAME), |b| {
        let t = String::from_utf8_lossy(b);
        let t = t.trim();
        b.len() <= updater::MAX_VERSION_FILE_BYTES
            && !t.is_empty()
            && t.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
    });
    tally.remove_if(&target_dir.join(RELEASE_LINE_FILENAME), |b| {
        let t = String::from_utf8_lossy(b);
        let t = t.trim();
        !t.is_empty() && t.len() <= 8 && t.bytes().all(|c| c.is_ascii_digit())
    });
    tally.remove_if(&floor_path, |b| is_sidecar_for(b, ASI_FILENAME));
    tally.remove_if(&stable_floor_path, |b| is_sidecar_for(b, ASI_FILENAME));
    tally.remove_if(&proxy_sig_path, |b| {
        is_sidecar_for(b, PROXY_RELEASE_FILENAME)
    });
    // The signatures go last: they are what shows the files above are ours.
    let removed_sig = tally.remove_if(&sig_path, |b| is_sidecar_for(b, ASI_FILENAME));
    tally.remove_if(&toml_sig_path, |b| {
        is_sidecar_for(b, SIGNATURES_TOML_FILENAME)
    });

    // `AmericasM.exe`, the files earlier versions left (launcher scripts and the folder
    // shortcut, each only when its content shows it is ours), and the files the install record
    // lists while unchanged.
    let program_files = program::remove_program_files_report(target_dir);
    tally.removed.extend(program_files.removed);
    for path in program_files.kept_modified {
        if !tally.kept_modified.contains(&path) {
            tally.kept_modified.push(path);
        }
    }
    for path in program_files.failed {
        if !tally.failed.contains(&path) {
            tally.failed.push(path);
        }
    }
    let pending_after_exit = program_files.pending_after_exit;
    let _ = cleanup_stale_old_files(target_dir);

    let removed_data_mp = if purge_data_mp {
        match fs::symlink_metadata(&data_mp_dir) {
            Ok(meta) => {
                if is_symlink_or_reparse_point(&meta) {
                    return Err(InstallerError::UnsafePath(
                        "refusing to recursively delete symlinked or junctioned data-mp/ directory"
                            .to_owned(),
                    ));
                }
                if !meta.is_dir() {
                    false
                } else if tally.failed.is_empty() {
                    fs::remove_dir_all(&data_mp_dir)?;
                    true
                } else {
                    // Keep the record of installed files for the uninstall that finishes the job.
                    let record = data_mp_dir.join(INSTALL_RECORD_FILENAME);
                    for entry in fs::read_dir(&data_mp_dir)?.flatten() {
                        let path = entry.path();
                        if path == record {
                            continue;
                        }
                        let Ok(m) = fs::symlink_metadata(&path) else {
                            continue;
                        };
                        let res = if m.is_dir() && !is_symlink_or_reparse_point(&m) {
                            fs::remove_dir_all(&path)
                        } else {
                            fs::remove_file(&path)
                        };
                        if res.is_err() {
                            tally.failed.push(path);
                        }
                    }
                    false
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(InstallerError::Io(e)),
        }
    } else {
        false
    };

    let removed_empty_mods_dir = match fs::symlink_metadata(&mods_dir) {
        Ok(meta)
            if !is_symlink_or_reparse_point(&meta) && meta.is_dir() && is_dir_empty(&mods_dir)? =>
        {
            fs::remove_dir(&mods_dir)?;
            true
        }
        Ok(meta) if is_symlink_or_reparse_point(&meta) => {
            return Err(InstallerError::UnsafePath(
                "refusing to traverse symlinked or junctioned mods/ directory".to_owned(),
            ));
        }
        _ => false,
    };

    Ok(UninstallReport {
        removed_asi,
        removed_sig,
        removed_marker,
        removed_data_mp,
        removed_empty_mods_dir,
        pending_after_exit,
        kept_modified: tally.kept_modified,
        failed: tally.failed,
    })
}

/// Non-destructive uninstall preview grouped by program artifacts, downloaded cache, settings,
/// player identity, and unrelated/modified files that will be preserved (F16).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UninstallPreview {
    /// Owned AmericasM program/mod/signature files that uninstall will remove.
    pub program_files: Vec<PathBuf>,
    /// Downloaded cache directories under `data-mp\` (removed only if `will_remove_profile`).
    pub cache_dirs: Vec<PathBuf>,
    /// User settings and server lists under `data-mp\` (removed only if `will_remove_profile`).
    pub settings_files: Vec<PathBuf>,
    /// Player identity keys/backups under `data-mp\` (removed only if `will_remove_profile`).
    pub identity_files: Vec<PathBuf>,
    /// Unrelated mods or modified files beside AmericasM that uninstall will keep intact.
    pub kept_unrelated_or_modified: Vec<PathBuf>,
    /// `true` only when profile removal (`purge_data_mp`) was explicitly requested.
    pub will_remove_profile: bool,
}

/// Builds a grouped, non-destructive [`UninstallPreview`] for `target_dir` without modifying any
/// files on disk (F16).
pub fn preview_uninstall(
    target_dir: &Path,
    purge_data_mp: bool,
) -> Result<UninstallPreview, InstallerError> {
    validate_target_dir(target_dir)?;
    let mut preview = UninstallPreview {
        will_remove_profile: purge_data_mp,
        ..UninstallPreview::default()
    };

    let mods_dir = target_dir.join(MODS_SUBDIR);
    let data_mp_dir = target_dir.join(DATA_MP_SUBDIR);
    let asi_sig = AsiReleaseSignature::load_json(&mods_dir.join(ASI_SIDECAR_FILENAME)).ok();
    let profile_sig =
        AsiReleaseSignature::load_json(&target_dir.join(SIGNATURES_TOML_SIG_FILENAME)).ok();
    let recorded = program::recorded_hashes(target_dir);
    let in_record = |path: &Path, bytes: &[u8]| {
        let hash = blake3::hash(bytes).to_hex().to_string();
        path.strip_prefix(target_dir).ok().is_some_and(|rel| {
            let rel = rel.to_string_lossy().replace('\\', "/");
            recorded
                .iter()
                .any(|(h, n)| h == &hash && n.eq_ignore_ascii_case(&rel))
        })
    };

    let classify_program = |path: &Path, is_ours: bool, preview: &mut UninstallPreview| {
        if !path.is_file() {
            return;
        }
        if is_ours {
            if !preview.program_files.contains(&path.to_path_buf()) {
                preview.program_files.push(path.to_path_buf());
            }
        } else if !preview
            .kept_unrelated_or_modified
            .contains(&path.to_path_buf())
        {
            preview.kept_unrelated_or_modified.push(path.to_path_buf());
        }
    };

    // Inspect mods/ for owned files vs unrelated mods.
    if let Ok(entries) = fs::read_dir(&mods_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_owned();
            let bytes = fs::read(&p).unwrap_or_default();
            let is_ours = if name.eq_ignore_ascii_case(ASI_FILENAME) {
                matches_sig(asi_sig.as_ref(), &bytes) || in_record(&p, &bytes)
            } else if name.eq_ignore_ascii_case(ASI_SIDECAR_FILENAME) {
                is_sidecar_for(&bytes, ASI_FILENAME)
            } else if name.eq_ignore_ascii_case(SIGNATURES_FILENAME) {
                matches_sig(profile_sig.as_ref(), &bytes) || in_record(&p, &bytes)
            } else if name.eq_ignore_ascii_case(PROXY_RELEASE_SIG_FILENAME) {
                is_sidecar_for(&bytes, PROXY_RELEASE_FILENAME)
            } else {
                false
            };
            classify_program(&p, is_ours, &mut preview);
        }
    }

    // Root-level owned program/metadata files.
    for (rel, check) in [
        (SIGNATURES_TOML_FILENAME, "profile"),
        (SIGNATURES_TOML_SIG_FILENAME, "profile_sig"),
        (ENABLED_MARKER_FILENAME, "marker"),
        (VERSION_FILENAME, "version"),
        (RELEASE_LINE_FILENAME, "line"),
        (program::PROGRAM_EXE_FILENAME, "program_exe"),
        (program::PROGRAM_EXE_SIG_FILENAME, "program_sig"),
    ] {
        let p = target_dir.join(rel);
        if !p.is_file() {
            continue;
        }
        let bytes = fs::read(&p).unwrap_or_default();
        let is_ours = match check {
            "profile" => matches_sig(profile_sig.as_ref(), &bytes) || in_record(&p, &bytes),
            "profile_sig" => is_sidecar_for(&bytes, SIGNATURES_TOML_FILENAME),
            "marker" => bytes.starts_with(b"enabled=1\n"),
            "version" => bytes.len() <= updater::MAX_VERSION_FILE_BYTES,
            "line" => bytes.len() <= 8,
            "program_exe" => program::is_own_program_bytes(&bytes),
            "program_sig" => is_sidecar_for(&bytes, SETUP_EXE_FILENAME),
            _ => false,
        };
        classify_program(&p, is_ours, &mut preview);
    }

    // Group data-mp/ into cache, settings, and identity.
    if data_mp_dir.is_dir() {
        for cache_name in [
            "cache",
            STREAM_CACHE_SUBDIR,
            NUI_CACHE_SUBDIR,
            RESOURCE_CACHE_SUBDIR,
        ] {
            let d = data_mp_dir.join(cache_name);
            if d.is_dir() {
                preview.cache_dirs.push(d);
            }
        }
        for settings_rel in [
            KNOWN_SERVERS_FILENAME,
            KEYBINDS_FILENAME,
            LAUNCHER_CONFIG_REL,
        ] {
            let f = data_mp_dir.join(settings_rel);
            if f.is_file() {
                preview.settings_files.push(f);
            }
        }
        let title_settings = data_mp_dir
            .join(TITLE_PROFILE_SUBDIR)
            .join(SETTINGS_INI_FILENAME);
        if title_settings.is_file() {
            preview.settings_files.push(title_settings);
        }
        if let Ok(entries) = fs::read_dir(&data_mp_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                if let Some(name) = p.file_name().and_then(|n| n.to_str())
                    && (name.eq_ignore_ascii_case(IDENTITY_KEY_FILENAME)
                        || name
                            .to_ascii_lowercase()
                            .starts_with("identity.key.before-restore-"))
                {
                    preview.identity_files.push(p);
                }
            }
        }
    }

    Ok(preview)
}

/// Environment switch for developers: `1` starts the game even when the installed files do not
/// match their release signatures (a locally built mod, say). Never set by Setup itself.
pub const ALLOW_UNVERIFIED_LAUNCH_ENV: &str = "AMERICASM_ALLOW_UNVERIFIED_LAUNCH";

/// `true` when [`ALLOW_UNVERIFIED_LAUNCH_ENV`] is `1`.
pub fn unverified_launch_allowed() -> bool {
    std::env::var_os(ALLOW_UNVERIFIED_LAUNCH_ENV).is_some_and(|v| v == "1")
}

/// Checks the files the game will actually load against the installed signatures, before a
/// launch: `mods\americasm.asi` against its sidecar and the release key; the signature profile
/// (in `mods\` and the game folder) against its signature and the module's version; every copy
/// the detected host loads instead (beside the host program, in a per-user folder, under a
/// `.dll` name) and the profile beside it; and the pass-through library a host without a mod
/// loader needs, against its signature. An update that was cut short and not finished also
/// fails. Returns the verified version.
pub fn verify_installed_release(
    target_dir: &Path,
    expected_pubkey_hex: &str,
) -> Result<String, InstallerError> {
    let local_appdata = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    verify_installed_release_with(target_dir, expected_pubkey_hex, local_appdata.as_deref())
}

/// [`verify_installed_release`] with `%LOCALAPPDATA%` passed in.
pub fn verify_installed_release_with(
    target_dir: &Path,
    expected_pubkey_hex: &str,
    local_appdata: Option<&Path>,
) -> Result<String, InstallerError> {
    validate_target_dir(target_dir)?;
    let pubkey = decode_ed25519_pubkey_hex(expected_pubkey_hex.trim())
        .ok_or(InstallerError::InvalidPublicKeyHex)?;
    let bad = |msg: String| InstallerError::Integrity(msg);
    let shown = |p: &Path| {
        p.strip_prefix(target_dir)
            .map(|r| r.display().to_string())
            .unwrap_or_else(|_| p.display().to_string())
    };
    if target_dir.join(updater::UPDATE_JOURNAL_FILENAME).exists() {
        return Err(bad(
            "an update was cut short and could not be finished or undone".to_owned(),
        ));
    }
    let read = |p: &Path, cap: u64| {
        host::read_file_capped(p, cap).ok_or_else(|| bad(format!("{} is missing", shown(p))))
    };
    let load_sig = |p: &Path| {
        AsiReleaseSignature::load_json(p)
            .map_err(|_| bad(format!("{} is missing or damaged", shown(p))))
    };
    let mods_dir = target_dir.join(MODS_SUBDIR);
    let asi_path = mods_dir.join(ASI_FILENAME);
    let asi = read(&asi_path, MAX_ASI_BYTES)?;
    let asi_sig = load_sig(&mods_dir.join(ASI_SIDECAR_FILENAME))?;
    verify_asi_bytes(&asi, ASI_FILENAME, None, &asi_sig, &pubkey).map_err(|e| {
        bad(format!(
            "{} does not match its signature ({e})",
            shown(&asi_path)
        ))
    })?;
    let version = asi_sig.version.clone();

    let profile_sig = load_sig(&target_dir.join(SIGNATURES_TOML_SIG_FILENAME))?;
    for p in [
        mods_dir.join(SIGNATURES_FILENAME),
        target_dir.join(SIGNATURES_TOML_FILENAME),
    ] {
        let bytes = read(&p, MAX_SIGNATURES_TOML_BYTES as u64)?;
        verify_asi_bytes(
            &bytes,
            SIGNATURES_TOML_FILENAME,
            Some(&version),
            &profile_sig,
            &pubkey,
        )
        .map_err(|e| bad(format!("{} does not match its signature ({e})", shown(&p))))?;
    }

    if let Some(profile) = host::detect_host_in(target_dir, local_appdata) {
        for (dir, name) in profile.extra_mod_locations(target_dir, local_appdata) {
            let dest = dir.join(&name);
            if !matches_sig(Some(&asi_sig), &read(&dest, MAX_ASI_BYTES)?) {
                return Err(bad(format!(
                    "{} differs from the installed module",
                    shown(&dest)
                )));
            }
            let profile_copy = dir.join(SIGNATURES_FILENAME);
            if dir != mods_dir
                && !matches_sig(
                    Some(&profile_sig),
                    &read(&profile_copy, MAX_SIGNATURES_TOML_BYTES as u64)?,
                )
            {
                return Err(bad(format!(
                    "{} differs from the installed signature profile",
                    shown(&profile_copy)
                )));
            }
        }
    }

    if let Some(dest) = load_proxy_destination(target_dir).map_err(|e| bad(e.to_string()))? {
        let bytes = read(&dest, MAX_ASI_BYTES)?;
        let proxy_sig = load_sig(&mods_dir.join(PROXY_RELEASE_SIG_FILENAME))?;
        verify_asi_bytes(
            &bytes,
            PROXY_RELEASE_FILENAME,
            Some(&version),
            &proxy_sig,
            &pubkey,
        )
        .map_err(|e| {
            bad(format!(
                "{} does not match its signature ({e})",
                shown(&dest)
            ))
        })?;
    }
    Ok(version)
}

/// Cryptographically verified state of an AmericasM installation under a target directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SignedInstallState {
    /// Every artifact the game loads (module, profile, host copies, proxy) is present and matches
    /// a valid signature from the expected release key.
    Current {
        version: String,
        asi_blake3_hex: String,
    },
    /// Install artifacts, signed metadata, or an unresolved update journal exist, but at least
    /// one required installed artifact is missing, damaged, or failed signature verification.
    Repairable {
        known_version: Option<String>,
        reason: String,
    },
    /// No AmericasM install artifacts or signed release metadata are present (fresh directory).
    Unknown { reason: String },
}

fn has_install_artifacts_or_metadata(target_dir: &Path) -> bool {
    let mods_dir = target_dir.join(MODS_SUBDIR);
    let data_mp_dir = target_dir.join(DATA_MP_SUBDIR);
    [
        target_dir.join(updater::UPDATE_JOURNAL_FILENAME),
        mods_dir.join(ASI_FILENAME),
        mods_dir.join(ASI_SIDECAR_FILENAME),
        target_dir.join(ENABLED_MARKER_FILENAME),
        target_dir.join(VERSION_FILENAME),
        target_dir.join(SIGNATURES_TOML_SIG_FILENAME),
        data_mp_dir.join(INSTALL_RECEIPT_FILENAME),
        data_mp_dir.join(updater::RELEASE_FLOOR_FILENAME),
    ]
    .iter()
    .any(|p| fs::symlink_metadata(p).is_ok())
}

/// Inspects `target_dir` using the same full signature check as launch
/// ([`verify_installed_release`]), distinguishing a verified [`SignedInstallState::Current`]
/// install from a damaged [`SignedInstallState::Repairable`] install and an empty/uninitialized
/// [`SignedInstallState::Unknown`] directory.
pub fn inspect_signed_install_state(
    target_dir: &Path,
    expected_pubkey_hex: &str,
) -> Result<SignedInstallState, InstallerError> {
    let local_appdata = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    inspect_signed_install_state_with(target_dir, expected_pubkey_hex, local_appdata.as_deref())
}

/// [`inspect_signed_install_state`] with `%LOCALAPPDATA%` passed in.
pub fn inspect_signed_install_state_with(
    target_dir: &Path,
    expected_pubkey_hex: &str,
    local_appdata: Option<&Path>,
) -> Result<SignedInstallState, InstallerError> {
    validate_target_dir(target_dir)?;
    let pubkey = decode_ed25519_pubkey_hex(expected_pubkey_hex.trim())
        .ok_or(InstallerError::InvalidPublicKeyHex)?;
    match verify_installed_release_with(target_dir, expected_pubkey_hex, local_appdata) {
        Ok(version) => {
            let sig_path = target_dir.join(MODS_SUBDIR).join(ASI_SIDECAR_FILENAME);
            let asi_sig = AsiReleaseSignature::load_json(&sig_path).map_err(|e| {
                InstallerError::Integrity(format!(
                    "{MODS_SUBDIR}\\{ASI_SIDECAR_FILENAME} could not be read ({e})"
                ))
            })?;
            Ok(SignedInstallState::Current {
                version,
                asi_blake3_hex: asi_sig.blake3_hex,
            })
        }
        Err(InstallerError::Integrity(reason)) => {
            let known_version = updater::verified_release_floor(target_dir, &pubkey);
            if known_version.is_some() || has_install_artifacts_or_metadata(target_dir) {
                Ok(SignedInstallState::Repairable {
                    known_version,
                    reason,
                })
            } else {
                Ok(SignedInstallState::Unknown { reason })
            }
        }
        Err(other) => Err(other),
    }
}

/// Inspects an installation directory and optionally verifies the installed `.asi` against `pubkey_hex`.
pub fn inspect_install(
    target_dir: &Path,
    expected_pubkey_hex: Option<&str>,
) -> Result<InstallStatus, InstallerError> {
    validate_target_dir(target_dir)?;
    let mods_dir = target_dir.join(MODS_SUBDIR);
    let asi_path = mods_dir.join(ASI_FILENAME);
    let sig_path = mods_dir.join(ASI_SIDECAR_FILENAME);
    let marker_path = target_dir.join(ENABLED_MARKER_FILENAME);
    let data_mp_dir = target_dir.join(DATA_MP_SUBDIR);
    let sp_data_dir = target_dir.join(SP_DATA_SUBDIR);

    let installed = asi_path.is_file();
    let marker_present = marker_path.is_file();
    let data_mp_present = data_mp_dir.is_dir();
    let sp_data_present = sp_data_dir.is_dir();

    let mut version = None;
    let mut blake3_hex = None;
    let mut signature_valid = None;

    if installed {
        let f = File::open(&asi_path)?;
        let mut bytes = Vec::new();
        f.take(MAX_ASI_BYTES.saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_ASI_BYTES {
            return Err(InstallerError::AsiTooLarge);
        }
        blake3_hex = Some(blake3::hash(&bytes).to_hex().to_string());
        if sig_path.is_file()
            && let Ok(sig) = AsiReleaseSignature::load_json(&sig_path)
        {
            version = Some(sig.version.clone());
            if let Some(pk_hex) = expected_pubkey_hex {
                let expected_pk = decode_ed25519_pubkey_hex(pk_hex.trim())
                    .ok_or(InstallerError::InvalidPublicKeyHex)?;
                signature_valid =
                    Some(verify_asi_bytes(&bytes, ASI_FILENAME, None, &sig, &expected_pk).is_ok());
            }
        }
    }

    Ok(InstallStatus {
        installed,
        marker_present,
        data_mp_present,
        sp_data_present,
        version,
        blake3_hex,
        signature_valid,
    })
}

/// Fetches an update manifest JSON from an `http://` URL, cryptographically verifies its Ed25519
/// signature over the canonical release transcript (enforcing `expected_pubkey_hex` when pinned),
/// and compares semantic versions.
///
/// Rejects `file://` URLs by default; use [`check_update_from_local_file`] for explicit offline checks.
pub fn check_update_from_url(
    manifest_url: &str,
    current_version: &str,
    expected_pubkey_hex: Option<&str>,
) -> Result<UpdateCheckResult, InstallerError> {
    let raw = if manifest_url.starts_with("http://") {
        fetch_http_get(manifest_url)?
    } else if manifest_url.starts_with("https://") {
        return Err(InstallerError::Manifest(
            "HTTPS requires an external TLS terminator or explicit local manifest file in offline zero-dep mode"
                .to_owned(),
        ));
    } else if manifest_url.starts_with("file://") {
        return Err(InstallerError::Manifest(
            "file:// URLs are forbidden in check_update_from_url; pass a local path to check_update_from_local_file"
                .to_owned(),
        ));
    } else {
        return Err(InstallerError::Manifest(
            "manifest URL must start with http://".to_owned(),
        ));
    };

    verify_and_compare_update_manifest(&raw, current_version, expected_pubkey_hex)
}

/// Loads and cryptographically verifies an update manifest JSON from an explicit local file path
/// (bounded read, rejects symlinks/reparse points).
pub fn check_update_from_local_file(
    path: &Path,
    current_version: &str,
    expected_pubkey_hex: Option<&str>,
) -> Result<UpdateCheckResult, InstallerError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| InstallerError::Manifest(format!("cannot inspect manifest file: {e}")))?;
    if is_symlink_or_reparse_point(&meta) || !meta.is_file() {
        return Err(InstallerError::Manifest(
            "manifest path must be a regular non-symlink file".to_owned(),
        ));
    }
    let file = File::open(path)
        .map_err(|e| InstallerError::Manifest(format!("cannot open manifest file: {e}")))?;
    let mut raw_bytes = Vec::new();
    file.take((MAX_MANIFEST_HTTP_BYTES + 1) as u64)
        .read_to_end(&mut raw_bytes)?;
    if raw_bytes.len() > MAX_MANIFEST_HTTP_BYTES {
        return Err(InstallerError::Manifest(
            "manifest file exceeds maximum size".to_owned(),
        ));
    }
    let raw = String::from_utf8(raw_bytes)
        .map_err(|_| InstallerError::Manifest("manifest file is not valid UTF-8".to_owned()))?;
    verify_and_compare_update_manifest(&raw, current_version, expected_pubkey_hex)
}

fn verify_and_compare_update_manifest(
    raw: &str,
    current_version: &str,
    expected_pubkey_hex: Option<&str>,
) -> Result<UpdateCheckResult, InstallerError> {
    let manifest = parse_update_manifest_json(raw)?;
    if manifest.filename != ASI_FILENAME {
        return Err(InstallerError::Manifest(format!(
            "unexpected manifest filename '{}' (expected '{ASI_FILENAME}')",
            manifest.filename
        )));
    }
    let declared_pk = decode_ed25519_pubkey_hex(&manifest.signer_pubkey_hex)
        .ok_or_else(|| InstallerError::Manifest("invalid signer_pubkey_hex".to_owned()))?;
    // lib-01: never verify against the key the manifest declares for itself. Without an
    // explicit pin, fall back to the built-in official release key.
    let pk_hex = expected_pubkey_hex.unwrap_or(OFFICIAL_RELEASE_PUBKEY_HEX);
    let verify_pk =
        decode_ed25519_pubkey_hex(pk_hex.trim()).ok_or(InstallerError::InvalidPublicKeyHex)?;
    if blake3::Hash::from_bytes(verify_pk) != blake3::Hash::from_bytes(declared_pk) {
        return Err(InstallerError::Manifest(format!(
            "manifest signer public key mismatch: expected {}, got {}",
            encode_ed25519_pubkey_hex(&verify_pk),
            manifest.signer_pubkey_hex
        )));
    }

    // Cryptographically verify Ed25519 signature over the canonical domain-separated release transcript!
    let digest_bytes = decode_hex_fixed::<32>(&manifest.blake3_hex)
        .ok_or_else(|| InstallerError::Manifest("invalid blake3_hex".to_owned()))?;
    let sig_bytes = decode_hex_fixed::<64>(&manifest.signature_hex)
        .ok_or_else(|| InstallerError::Manifest("invalid signature_hex".to_owned()))?;
    let transcript = asi_release_transcript(&manifest.version, &manifest.filename, &digest_bytes);
    if !verify_ed25519_strict(&verify_pk, &transcript, &sig_bytes) {
        return Err(InstallerError::SignatureVerification(
            AsiSignError::InvalidSignature,
        ));
    }

    let update_available = compare_semver(&manifest.version, current_version) == Ordering::Greater;
    Ok(UpdateCheckResult {
        current_version: current_version.to_owned(),
        latest_version: manifest.version.clone(),
        update_available,
        manifest,
    })
}

pub(crate) fn decode_hex_fixed<const N: usize>(hex: &str) -> Option<[u8; N]> {
    if hex.len() != N * 2 {
        return None;
    }
    let b = hex.as_bytes();
    let mut out = [0u8; N];
    for i in 0..N {
        let hi = match b[i * 2] {
            b'0'..=b'9' => b[i * 2] - b'0',
            b'a'..=b'f' => b[i * 2] - b'a' + 10,
            b'A'..=b'F' => b[i * 2] - b'A' + 10,
            _ => return None,
        };
        let lo = match b[i * 2 + 1] {
            b'0'..=b'9' => b[i * 2 + 1] - b'0',
            b'a'..=b'f' => b[i * 2 + 1] - b'a' + 10,
            b'A'..=b'F' => b[i * 2 + 1] - b'A' + 10,
            _ => return None,
        };
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

/// Parses an update manifest JSON (compatible with `AsiReleaseSignature` plus optional `download_url`).
pub fn parse_update_manifest_json(raw: &str) -> Result<UpdateManifest, InstallerError> {
    if raw.len() > MAX_MANIFEST_HTTP_BYTES {
        return Err(InstallerError::Manifest(
            "manifest JSON exceeds size limit".to_owned(),
        ));
    }
    let fields = parse_flat_json_strings(raw)?;
    let req = |k: &str| -> Result<String, InstallerError> {
        fields
            .get(k)
            .cloned()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| InstallerError::Manifest(format!("missing required field '{k}'")))
    };
    let version = req("version")?;
    let filename = req("filename")?;
    let blake3_hex = req("blake3_hex")?.to_ascii_lowercase();
    let signer_pubkey_hex = req("signer_pubkey_hex")?.to_ascii_lowercase();
    let signature_hex = req("signature_hex")?.to_ascii_lowercase();
    let download_url = fields
        .get("download_url")
        .cloned()
        .filter(|s| !s.is_empty());

    // Validate cryptographic hex field lengths via AsiReleaseSignature::from_json.
    let sidecar_only = format!(
        r#"{{"version":"{}","filename":"{}","blake3_hex":"{}","signer_pubkey_hex":"{}","signature_hex":"{}"}}"#,
        escape_json(&version),
        escape_json(&filename),
        escape_json(&blake3_hex),
        escape_json(&signer_pubkey_hex),
        escape_json(&signature_hex),
    );
    let _ = AsiReleaseSignature::from_json(&sidecar_only)?;

    if let Some(ref url) = download_url
        && !url.starts_with("http://")
        && !url.starts_with("https://")
    {
        return Err(InstallerError::Manifest(
            "download_url must use http:// or https://".to_owned(),
        ));
    }

    Ok(UpdateManifest {
        version,
        filename,
        blake3_hex,
        signer_pubkey_hex,
        signature_hex,
        download_url,
    })
}

/// Deterministic SemVer 2.0 precedence (`major.minor.patch[-prerelease][+build]`, ignoring an
/// optional leading `v`). Build metadata is ignored; prerelease identifiers compare numerically
/// when both are numbers (`rc.10` > `rc.2`), numbers rank below text, and a longer identifier
/// list wins when all shared ones are equal. A missing or malformed number counts as 0.
pub fn compare_semver(a: &str, b: &str) -> Ordering {
    let parse = |s: &str| -> (u64, u64, u64, String) {
        let trimmed = s.trim().strip_prefix('v').unwrap_or(s.trim());
        let trimmed = trimmed.split_once('+').map_or(trimmed, |(v, _build)| v);
        let (core, pre) = match trimmed.split_once('-') {
            Some((c, p)) => (c, p.to_owned()),
            None => (trimmed, String::new()),
        };
        let mut parts = core.split('.');
        let maj = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        let min = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        let pat = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        (maj, min, pat, pre)
    };
    let compare_pre = |a: &str, b: &str| -> Ordering {
        fn numeric(s: &str) -> Option<&str> {
            (!s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
                .then(|| s.trim_start_matches('0'))
        }
        let mut ai = a.split('.');
        let mut bi = b.split('.');
        loop {
            let ord = match (ai.next(), bi.next()) {
                (None, None) => return Ordering::Equal,
                (None, Some(_)) => return Ordering::Less,
                (Some(_), None) => return Ordering::Greater,
                (Some(x), Some(y)) => match (numeric(x), numeric(y)) {
                    // Arbitrary-length numbers: fewer digits is smaller, then digit by digit.
                    (Some(nx), Some(ny)) => nx.len().cmp(&ny.len()).then_with(|| nx.cmp(ny)),
                    (Some(_), None) => Ordering::Less,
                    (None, Some(_)) => Ordering::Greater,
                    (None, None) => x.cmp(y),
                },
            };
            if ord != Ordering::Equal {
                return ord;
            }
        }
    };
    let (a_maj, a_min, a_pat, a_pre) = parse(a);
    let (b_maj, b_min, b_pat, b_pre) = parse(b);
    a_maj
        .cmp(&b_maj)
        .then_with(|| a_min.cmp(&b_min))
        .then_with(|| a_pat.cmp(&b_pat))
        .then_with(|| match (a_pre.is_empty(), b_pre.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => compare_pre(&a_pre, &b_pre),
        })
}

/// Computes a deterministic BLAKE3 digest over every file path and byte inside `dir`.
/// Used to verify singleplayer `data/` remains 100% untouched.
pub fn hash_directory_tree_blake3(dir: &Path) -> io::Result<String> {
    let mut files = Vec::new();
    collect_files_recursive(dir, dir, &mut files)?;
    files.sort();
    let mut hasher = blake3::Hasher::new();
    for rel in files {
        let norm = rel.to_string_lossy().replace('\\', "/");
        hasher.update(&(norm.len() as u32).to_le_bytes());
        hasher.update(norm.as_bytes());
        let full = dir.join(&rel);
        let mut f = File::open(&full)?;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn collect_files_recursive(root: &Path, cur: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(cur)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_files_recursive(root, &path, out)?;
        } else if path.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(rel.to_path_buf());
        }
    }
    Ok(())
}

/// Returns `true` when `dir` contains a detected host runtime executable distinct from the
/// title executable (`game_scarlett_master.exe`), e.g. OceanDrive's `victory.exe` sitting
/// beside `game_scarlett_master.exe` in a single-folder Xbox host layout.
pub(crate) fn has_separate_host_exe(dir: &Path) -> bool {
    crate::host::detect_host(dir).is_some_and(|h| {
        !h.exe
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(crate::game_dir::GAME_EXE_FILENAME))
    })
}

pub(crate) fn validate_target_dir(dir: &Path) -> Result<(), InstallerError> {
    let meta = fs::symlink_metadata(dir)
        .map_err(|_| InstallerError::InvalidTargetDir(dir.to_path_buf()))?;
    if is_symlink_or_reparse_point(&meta) {
        return Err(InstallerError::UnsafePath(format!(
            "refusing symlink or junction as target: {}",
            dir.display()
        )));
    }
    if !meta.is_dir() {
        return Err(InstallerError::InvalidTargetDir(dir.to_path_buf()));
    }
    // SP isolation: the target must never be `Leonardo\game`, never be (or sit inside) a host's
    // Singleplayer `data\` folder, never sit nested inside a game install, and never be a plain
    // game install (`game_scarlett_master.exe`) without a separate host runtime executable.
    // A single-folder host layout (e.g. OceanDrive `victory.exe` beside `game_scarlett_master.exe`)
    // is permitted only at the host root itself, while SP `data\` remains strictly untouched.
    // Checked on both the given and the canonical path so junctions cannot bypass it.
    let canon = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    for path in [dir, canon.as_path()] {
        let segs: Vec<String> = path
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(
                    s.to_string_lossy()
                        .trim_end_matches(['.', ' '])
                        .to_ascii_lowercase(),
                ),
                _ => None,
            })
            .collect();
        let in_leonardo_game = segs
            .windows(2)
            .any(|w| w[0] == "leonardo" && w[1] == "game");
        let in_nested_game_install = path
            .ancestors()
            .skip(1)
            .filter(|a| !a.as_os_str().is_empty())
            .any(|a| a.join(crate::game_dir::GAME_EXE_FILENAME).is_file());
        let plain_game_dir = path.join(crate::game_dir::GAME_EXE_FILENAME).is_file()
            && !has_separate_host_exe(path);
        let in_sp_data_dir = segs.last().is_some_and(|s| s == SP_DATA_SUBDIR)
            || path.ancestors().any(|a| {
                a.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| {
                        n.trim_end_matches(['.', ' '])
                            .eq_ignore_ascii_case(SP_DATA_SUBDIR)
                    })
                    && a.parent().is_some_and(|parent| {
                        parent.join("options.ini").is_file()
                            || parent.join("controls.ini").is_file()
                            || has_separate_host_exe(parent)
                    })
            });
        if in_leonardo_game || in_nested_game_install || plain_game_dir || in_sp_data_dir {
            return Err(InstallerError::UnsafePath(format!(
                "refusing Singleplayer game install or data\\ folder as target: {}",
                dir.display()
            )));
        }
    }
    Ok(())
}

pub(crate) fn ensure_outside_sp_data(
    target_dir: &Path,
    candidate: &Path,
) -> Result<(), InstallerError> {
    let rel = candidate
        .strip_prefix(target_dir)
        .map_err(|_| InstallerError::UnsafePath(candidate.display().to_string()))?;
    let mut comps = rel.components();
    match comps.next() {
        Some(Component::Normal(first)) if first.eq_ignore_ascii_case(SP_DATA_SUBDIR) => {
            return Err(InstallerError::UnsafePath(
                "refusing to write inside singleplayer data/ directory".to_owned(),
            ));
        }
        Some(Component::Normal(_)) => {
            for c in comps {
                if !matches!(c, Component::Normal(_)) {
                    return Err(InstallerError::UnsafePath(candidate.display().to_string()));
                }
            }
        }
        _ => return Err(InstallerError::UnsafePath(candidate.display().to_string())),
    }

    // Walk every ancestor from `target_dir` down to `candidate` using `symlink_metadata`,
    // rejecting symlinks and Windows NTFS junctions/reparse points so `mods/` or `data-mp/`
    // can never be redirected into singleplayer `data/` or arbitrary system directories.
    let canon_target = fs::canonicalize(target_dir)
        .map_err(|_| InstallerError::InvalidTargetDir(target_dir.to_path_buf()))?;
    let sp_data_path = target_dir.join(SP_DATA_SUBDIR);
    let canon_sp_data =
        fs::canonicalize(&sp_data_path).unwrap_or_else(|_| canon_target.join(SP_DATA_SUBDIR));

    let mut cur = target_dir.to_path_buf();
    let mut deepest_existing = canon_target.clone();
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return Err(InstallerError::UnsafePath(candidate.display().to_string()));
        };
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_symlink_or_reparse_point(&meta) {
                    return Err(InstallerError::UnsafePath(format!(
                        "refusing symlink or junction at '{}'",
                        cur.display()
                    )));
                }
                let canon_cur = fs::canonicalize(&cur)
                    .map_err(|_| InstallerError::UnsafePath(cur.display().to_string()))?;
                if !canon_cur.starts_with(&canon_target) || canon_cur.starts_with(&canon_sp_data) {
                    return Err(InstallerError::UnsafePath(format!(
                        "resolved path '{}' escapes target confinement or enters SP data/",
                        canon_cur.display()
                    )));
                }
                deepest_existing = canon_cur;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(_) => return Err(InstallerError::UnsafePath(cur.display().to_string())),
        }
    }
    if !deepest_existing.starts_with(&canon_target) || deepest_existing.starts_with(&canon_sp_data)
    {
        return Err(InstallerError::UnsafePath(candidate.display().to_string()));
    }
    Ok(())
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let pid = std::process::id();
    let seq = TMP_WRITE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let base_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("installer");
    let tmp_name = format!("{base_name}.tmp.{pid}.{seq}.{nanos:x}");
    let tmp_path = path.with_file_name(tmp_name);

    // `create_new(true)` guarantees we NEVER follow a pre-planted symlink at `tmp_path`!
    let write_res = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .and_then(|mut f| {
            f.write_all(bytes)?;
            f.flush()
        });
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Ok(existing_meta) = fs::symlink_metadata(path)
        && is_symlink_or_reparse_point(&existing_meta)
    {
        let _ = fs::remove_file(&tmp_path);
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing to overwrite symlink or reparse point",
        ));
    }

    if fs::rename(&tmp_path, path).is_err() {
        let backup_path = path.with_file_name(format!("{base_name}.bak.{pid}.{seq}"));
        if fs::rename(path, &backup_path).is_ok() {
            match fs::rename(&tmp_path, path) {
                Ok(()) => {
                    let _ = fs::remove_file(&backup_path);
                }
                Err(err) => {
                    let _ = fs::rename(&backup_path, path);
                    let _ = fs::remove_file(&tmp_path);
                    return Err(err);
                }
            }
        } else {
            let _ = fs::remove_file(path);
            if let Err(err) = fs::rename(&tmp_path, path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(err);
            }
        }
    }
    Ok(())
}

fn is_dir_empty(dir: &Path) -> io::Result<bool> {
    Ok(fs::read_dir(dir)?.next().is_none())
}

fn fetch_http_get(url: &str) -> Result<String, InstallerError> {
    if url
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
    {
        return Err(InstallerError::Manifest(
            "invalid control or whitespace character in manifest URL".to_owned(),
        ));
    }
    let stripped = url
        .strip_prefix("http://")
        .ok_or_else(|| InstallerError::Manifest("expected http:// URL".to_owned()))?;
    let (host_port_raw, path) = match stripped.split_once('/') {
        Some((h, p)) => (h, format!("/{p}")),
        None => (stripped, "/".to_owned()),
    };
    if host_port_raw.is_empty()
        || host_port_raw.contains('@')
        || host_port_raw.contains('?')
        || host_port_raw.contains('#')
        || path.contains('\r')
        || path.contains('\n')
    {
        return Err(InstallerError::Manifest("invalid manifest URL".to_owned()));
    }
    let host_port = if let Some(after_open) = host_port_raw.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return Err(InstallerError::Manifest(
                "invalid IPv6 manifest URL".to_owned(),
            ));
        };
        if ipv6.is_empty() {
            return Err(InstallerError::Manifest(
                "empty IPv6 host in manifest URL".to_owned(),
            ));
        }
        if tail.is_empty() {
            format!("[{ipv6}]:80")
        } else if let Some(port_str) = tail.strip_prefix(':') {
            let port = port_str
                .parse::<u16>()
                .ok()
                .filter(|&p| p != 0)
                .ok_or_else(|| InstallerError::Manifest("invalid manifest URL port".to_owned()))?;
            format!("[{ipv6}]:{port}")
        } else {
            return Err(InstallerError::Manifest(
                "invalid IPv6 manifest URL".to_owned(),
            ));
        }
    } else if let Some((host, port_str)) = host_port_raw.rsplit_once(':') {
        if host.is_empty() || host.contains(':') {
            return Err(InstallerError::Manifest(
                "invalid manifest URL host".to_owned(),
            ));
        }
        let port = port_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p != 0)
            .ok_or_else(|| InstallerError::Manifest("invalid manifest URL port".to_owned()))?;
        format!("{host}:{port}")
    } else {
        format!("{host_port_raw}:80")
    };
    let addr = host_port
        .to_socket_addrs()
        .map_err(|e| InstallerError::Manifest(format!("DNS resolve failed: {e}")))?
        .next()
        .ok_or_else(|| InstallerError::Manifest("unable to resolve manifest host".to_owned()))?;

    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| InstallerError::Manifest(format!("connect failed: {e}")))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_port}\r\nUser-Agent: AmericasM-Setup/0.1\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes())?;

    let mut raw = Vec::new();
    let mut limited = stream.take((MAX_MANIFEST_HTTP_BYTES + 4096) as u64);
    limited.read_to_end(&mut raw)?;

    let hdr_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| InstallerError::Manifest("malformed HTTP response".to_owned()))?;
    let head = std::str::from_utf8(&raw[..hdr_end])
        .map_err(|_| InstallerError::Manifest("non-UTF8 HTTP headers".to_owned()))?;
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| InstallerError::Manifest("missing HTTP status".to_owned()))?;
    if status != 200 {
        return Err(InstallerError::Manifest(format!(
            "manifest server returned HTTP {status}"
        )));
    }
    let body = &raw[hdr_end + 4..];
    if body.len() > MAX_MANIFEST_HTTP_BYTES {
        return Err(InstallerError::Manifest(
            "manifest body exceeds size limit".to_owned(),
        ));
    }
    String::from_utf8(body.to_vec())
        .map_err(|_| InstallerError::Manifest("manifest body is not valid UTF-8".to_owned()))
}

pub(crate) fn parse_flat_json_strings(
    raw: &str,
) -> Result<BTreeMap<String, String>, InstallerError> {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let skip_ws = |idx: &mut usize| {
        while *idx < len && bytes[*idx].is_ascii_whitespace() {
            *idx += 1;
        }
    };
    skip_ws(&mut i);
    if i >= len || bytes[i] != b'{' {
        return Err(InstallerError::Manifest("expected JSON object".to_owned()));
    }
    i += 1;
    let mut map = BTreeMap::new();
    loop {
        skip_ws(&mut i);
        if i >= len {
            return Err(InstallerError::Manifest(
                "unterminated JSON object".to_owned(),
            ));
        }
        if bytes[i] == b'}' {
            i += 1;
            skip_ws(&mut i);
            if i != len {
                return Err(InstallerError::Manifest(
                    "trailing bytes after JSON".to_owned(),
                ));
            }
            return Ok(map);
        }
        let (key, next) = parse_json_string(raw, i)?;
        i = next;
        skip_ws(&mut i);
        if i >= len || bytes[i] != b':' {
            return Err(InstallerError::Manifest("expected ':' in JSON".to_owned()));
        }
        i += 1;
        skip_ws(&mut i);
        let (val, next) = parse_json_string(raw, i)?;
        i = next;
        if map.insert(key.clone(), val).is_some() {
            return Err(InstallerError::Manifest(format!(
                "duplicate JSON key '{key}'"
            )));
        }
        skip_ws(&mut i);
        if i < len && bytes[i] == b',' {
            i += 1;
        } else if i < len && bytes[i] == b'}' {
            continue;
        } else {
            return Err(InstallerError::Manifest(
                "expected ',' or '}' in JSON".to_owned(),
            ));
        }
    }
}

fn parse_json_string(raw: &str, start: usize) -> Result<(String, usize), InstallerError> {
    let bytes = raw.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return Err(InstallerError::Manifest("expected JSON string".to_owned()));
    }
    let mut i = start + 1;
    let mut out = String::new();
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Ok((out, i + 1)),
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    return Err(InstallerError::Manifest("unterminated escape".to_owned()));
                }
                match bytes[i] {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    _ => {
                        return Err(InstallerError::Manifest(
                            "unsupported JSON escape".to_owned(),
                        ));
                    }
                }
                i += 1;
            }
            b if b < 0x20 => {
                return Err(InstallerError::Manifest(
                    "unescaped control character in JSON".to_owned(),
                ));
            }
            _ => {
                let ch = raw[i..]
                    .chars()
                    .next()
                    .ok_or_else(|| InstallerError::Manifest("invalid UTF-8".to_owned()))?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    Err(InstallerError::Manifest(
        "unterminated JSON string".to_owned(),
    ))
}

pub(crate) fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use americasm_proto::{PlayerIdentity, sign_asi_bytes};

    fn temp_dir(label: &str) -> PathBuf {
        let seq = TMP_WRITE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "americasm_lib_lifecycle_{label}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn payload(signer: &PlayerIdentity, version: &str, asi: &[u8]) -> StagedUpdatePayload {
        let toml = format!("[signatures]\nversion = \"{version}\"\n").into_bytes();
        StagedUpdatePayload {
            version: version.to_owned(),
            asi_asset_name: ASI_FILENAME.to_owned(),
            asi_bytes: asi.to_vec(),
            asi_sig_json: sign_asi_bytes(asi, ASI_FILENAME, version, signer)
                .unwrap()
                .to_json(),
            signatures_toml: Some((
                toml.clone(),
                sign_asi_bytes(&toml, SIGNATURES_TOML_FILENAME, version, signer)
                    .unwrap()
                    .to_json(),
            )),
            setup_exe: None,
            load_proxy: None,
        }
    }

    #[test]
    fn f16_uninstall_preview_groups_state_and_upgrade_uninstall_reinstall_preserves_unrelated_and_identity() {
        let target = temp_dir("f16");
        let signer = PlayerIdentity::generate().unwrap();
        let pubkey_hex = encode_ed25519_pubkey_hex(&signer.verifying_key_bytes());

        // Seed an unrelated user mod beside AmericasM.
        fs::create_dir_all(target.join(MODS_SUBDIR)).unwrap();
        let unrelated_mod = target.join(MODS_SUBDIR).join("unrelated_camera.asi");
        let unrelated_bytes = b"USER-UNRELATED-MOD-BYTES";
        fs::write(&unrelated_mod, unrelated_bytes).unwrap();

        // Install v1.5.1, upgrade to v1.5.2, then upgrade to v1.5.3.
        apply_verified_staged_update(&target, &payload(&signer, "1.5.1", b"MZ-V151"), &pubkey_hex)
            .unwrap();
        apply_verified_staged_update(&target, &payload(&signer, "1.5.2", b"MZ-V152"), &pubkey_hex)
            .unwrap();
        apply_verified_staged_update(&target, &payload(&signer, "1.5.3", b"MZ-V153"), &pubkey_hex)
            .unwrap();

        // Create user identity, settings, and cache under data-mp/.
        let id_path = target.join(DATA_MP_SUBDIR).join(IDENTITY_KEY_FILENAME);
        let me = PlayerIdentity::load_or_generate(&id_path).unwrap();
        let my_id = me.id().as_str().to_owned();
        write_launcher_config(&target, &LauncherConfig::default()).unwrap();
        fs::create_dir_all(target.join(DATA_MP_SUBDIR).join(STREAM_CACHE_SUBDIR)).unwrap();

        // Non-destructive preview groups program, cache, settings, identity, and unrelated mods.
        let prev = preview_uninstall(&target, false).unwrap();
        assert!(!prev.will_remove_profile);
        assert!(prev.program_files.iter().any(|p| p.ends_with(ASI_FILENAME)));
        assert!(prev.cache_dirs.iter().any(|p| p.ends_with(STREAM_CACHE_SUBDIR)));
        assert!(prev.settings_files.iter().any(|p| p.ends_with("launcher.ini")));
        assert!(prev.identity_files.iter().any(|p| p == &id_path));
        assert!(prev.kept_unrelated_or_modified.contains(&unrelated_mod));

        // Uninstall without purging profile preserves unrelated mod and player identity.
        let rep = uninstall(&target, false).unwrap();
        assert!(rep.removed_asi);
        assert!(!rep.removed_data_mp);
        assert_eq!(fs::read(&unrelated_mod).unwrap(), unrelated_bytes);
        assert_eq!(read_player_id(&id_path).as_deref(), Some(my_id.as_str()));

        // Reinstall cleanly and verify state is Current while unrelated mod & identity still work.
        apply_verified_staged_update(&target, &payload(&signer, "1.5.3", b"MZ-V153"), &pubkey_hex)
            .unwrap();
        assert!(matches!(
            inspect_signed_install_state(&target, &pubkey_hex).unwrap(),
            SignedInstallState::Current { ref version, .. } if version == "1.5.3"
        ));
        assert_eq!(fs::read(&unrelated_mod).unwrap(), unrelated_bytes);
        assert_eq!(read_player_id(&id_path).as_deref(), Some(my_id.as_str()));

        let _ = fs::remove_dir_all(&target);
    }
}
