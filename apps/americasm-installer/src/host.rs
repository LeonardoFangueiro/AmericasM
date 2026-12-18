//! Host runtime profiles: which program runs the title, where it reads mods from, and which
//! environment variables it listens to.
//!
//! AmericasM is one mod that runs inside many host runtimes (larp and its forks). They share one
//! command line (`<host> run <title.exe> --execute [--stream-budget MB] -- <title args>`) but
//! differ in three places that decide whether the mod loads at all and whether multiplayer data
//! stays apart from singleplayer saves: the program name, the folder (and file extension) mods
//! are read from, and the prefix of the environment variables.
//!
//! There are too many forks to list, so a host is resolved in three steps, first match wins:
//!
//! 1. **Profile file** ([`HOSTS_FILE_NAME`]) in the install folder or in
//!    `%LOCALAPPDATA%\AmericasM\`: the user (or a fork's author) describes a host in a few lines,
//!    no rebuild needed. See [`parse_profiles`].
//! 2. **Built-in profiles** ([`builtin_specs`]) for the hosts that were read and compared.
//! 3. **Detection by content** ([`scan_host_program`]): every fork keeps the variable scheme of
//!    its ancestor, `<PREFIX>_DATA_DIR` beside `<PREFIX>_CACHE_DIR`, with hundreds of
//!    `<PREFIX>_*` names in the program file. The program in the folder with the most of them is
//!    the host, whatever it is called, and `<PREFIX>_NO_MODS` tells a folder-based mod loader
//!    from a per-user one.
//!
//! Everything here is pure path and byte logic, so it is unit tested without any host installed.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::{ASI_FILENAME, MODS_SUBDIR};

/// File name the mod is installed under for hosts that only load `.dll` files.
pub const ASI_AS_DLL_FILENAME: &str = "americasm.dll";
/// Folder under the multiplayer data folder that stands in for the per-user application folders
/// of a host whose save variable is unknown.
pub const HOST_APPDATA_SUBDIR: &str = "host-appdata";
/// User-editable host profile file.
pub const HOSTS_FILE_NAME: &str = "americasm-hosts.toml";
/// Largest profile file read.
const MAX_HOSTS_FILE_BYTES: u64 = 64 * 1024;
/// Largest program file scanned by [`scan_host_program`].
const MAX_SCAN_BYTES: u64 = 512 * 1024 * 1024;
/// Fewest `<PREFIX>_` names a program must hold to count as a host runtime (a launcher that only
/// passes a few variables on stays below it; real hosts hold hundreds).
const MIN_HOST_VARIABLES: usize = 24;
/// Programs looked at per folder during detection.
const MAX_PROGRAMS_PER_DIR: usize = 64;

/// Where a resolved profile came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostSource {
    /// [`HOSTS_FILE_NAME`].
    ProfileFile,
    /// [`builtin_specs`].
    BuiltIn,
    /// [`scan_host_program`].
    Detected,
    /// Nothing matched: the largest program in the folder that renders through Direct3D.
    Guessed,
}

/// Description of one host runtime, independent of any install folder.
///
/// `mods_dirs` entries are templates: `{root}` is the install folder, `{exe_dir}` the folder of
/// the host program, `{localappdata}` is `%LOCALAPPDATA%`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostSpec {
    /// Name shown to the user and reported to the server.
    pub name: String,
    /// Program file names, lowercase.
    pub exe_names: Vec<String>,
    /// Prefix of the host's environment variables (`LARP`, `VICTORY`, ...).
    pub env_prefix: String,
    /// Folders the host loads mods from (templates).
    pub mods_dirs: Vec<String>,
    /// File names the mod is written under in each of those folders.
    pub mod_files: Vec<String>,
    /// Command line for a host that does not take larp's (`{game_exe}`, `{game_dir}`, `{root}`
    /// are filled in). Empty means larp's: `run <game exe> --execute -- -skipToIIS`.
    pub launch_args: Vec<String>,
    /// Further variables the host reads its save folder from; each is set to the isolated
    /// multiplayer data folder.
    pub data_env: Vec<String>,
    /// Extra launch variables, each `KEY=VALUE`, added after the standard ones and never
    /// replacing them (see [`parse_extra_env`] for what a profile file may carry).
    pub extra_env: Vec<String>,
    /// The host is known to load the mod from `mods_dirs`. When `false` the pass-through
    /// library is installed beside the host program as well.
    pub mod_loader_known: bool,
    /// The variable the host reads its save folder from is known. When `false` the launch
    /// moves the host's per-user folders into the multiplayer data folder instead.
    pub isolation_known: bool,
}

/// The hosts whose sources were read and compared.
pub fn builtin_specs() -> Vec<HostSpec> {
    let spec = |name: &str, exe: &str, prefix: &str, dir: &str, file: &str| HostSpec {
        name: name.to_owned(),
        exe_names: vec![exe.to_owned()],
        env_prefix: prefix.to_owned(),
        mods_dirs: vec![dir.to_owned()],
        mod_files: vec![file.to_owned()],
        launch_args: Vec::new(),
        data_env: Vec::new(),
        extra_env: Vec::new(),
        mod_loader_known: true,
        isolation_known: true,
    };
    vec![
        // Upstream larp, the CNF build, larp-dilih: `<root>\mods` is read wherever larp.exe is.
        spec("larp", "larp.exe", "LARP", r"{root}\mods", ASI_FILENAME),
        // VODKA reads only the `mods` folder beside vodka.exe.
        // Its mouse is read on a dedicated message-only window thread by default, and the
        // WebView2 UI of the mod then takes the pointer: the camera stops following the mouse.
        // `LARP_MOUSE_RAW_THREAD=0` reads it on the main thread (VODKA's `mouselook.rs`).
        HostSpec {
            extra_env: vec!["LARP_MOUSE_RAW_THREAD=0".to_owned()],
            ..spec(
                "vodka",
                "vodka.exe",
                "LARP",
                r"{exe_dir}\mods",
                ASI_FILENAME,
            )
        },
        // OceanDrive reads only `.dll` files of its per-user folder.
        spec(
            "oceandrive",
            "victory.exe",
            "VICTORY",
            r"{localappdata}\victory\mods",
            ASI_AS_DLL_FILENAME,
        ),
        // Hyperport (mr-zetra/hyperport) is built on VODKA: it prefers `HYPERPORT_*` over
        // `LARP_*` (so content detection on its `larp-*` crates would miss `HYPERPORT_DATA_DIR`),
        // inherits VODKA's dedicated raw-mouse thread (`LARP_MOUSE_RAW_THREAD=0`), and loads
        // `.asi` / `.dll` mods from `<exe_dir>\mods` and `HYPERPORT_MODS_DIR`.
        HostSpec {
            mods_dirs: vec![r"{exe_dir}\mods".to_owned(), r"{root}\mods".to_owned()],
            extra_env: vec!["LARP_MOUSE_RAW_THREAD=0".to_owned()],
            ..spec(
                "hyperport",
                "hyperport.exe",
                "HYPERPORT",
                r"{exe_dir}\mods",
                ASI_FILENAME,
            )
        },
        // Ravana (iamsandakelum/ravana) is a clean-room Windows runtime with its own CLI
        // (`ravana run --plain --game-dir <dir>`) and `RAVANA_SAVES` save isolation rather than
        // `<PREFIX>_DATA_DIR` / `<PREFIX>_CACHE_DIR`. It has no built-in mod loader.
        HostSpec {
            name: "ravana".to_owned(),
            exe_names: vec!["ravana.exe".to_owned()],
            env_prefix: "RAVANA".to_owned(),
            mods_dirs: vec![r"{root}\mods".to_owned()],
            mod_files: vec![ASI_FILENAME.to_owned()],
            launch_args: vec![
                "run".to_owned(),
                "--plain".to_owned(),
                "--game-dir".to_owned(),
                "{game_dir}".to_owned(),
            ],
            data_env: vec!["RAVANA_SAVES".to_owned()],
            extra_env: Vec::new(),
            mod_loader_known: false,
            isolation_known: true,
        },
    ]
}

/// A host runtime found in an install folder.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostProfile {
    pub name: String,
    /// Full path of the host program.
    pub exe: PathBuf,
    pub env_prefix: String,
    pub mods_dirs: Vec<String>,
    pub mod_files: Vec<String>,
    /// Command line for a host that does not take larp's (`{game_exe}`, `{game_dir}`, `{root}`
    /// are filled in). Empty means larp's: `run <game exe> --execute -- -skipToIIS`.
    pub launch_args: Vec<String>,
    /// Further variables the host reads its save folder from; each is set to the isolated
    /// multiplayer data folder.
    pub data_env: Vec<String>,
    /// Extra launch variables, each `KEY=VALUE`, added after the standard ones and never
    /// replacing them (see [`parse_extra_env`] for what a profile file may carry).
    pub extra_env: Vec<String>,
    /// The host is known to load the mod from `mods_dirs`. When `false` the pass-through
    /// library is installed beside the host program as well.
    pub mod_loader_known: bool,
    /// The variable the host reads its save folder from is known. When `false` the launch
    /// moves the host's per-user folders into the multiplayer data folder instead.
    pub isolation_known: bool,
    pub source: HostSource,
}

// -----------------------------------------------------------------------------
// Profile file
// -----------------------------------------------------------------------------

/// Parses [`HOSTS_FILE_NAME`]. The format is the small part of TOML needed here:
///
/// ```toml
/// [[host]]
/// name = "myfork"
/// exe = "myfork.exe"                 # or ["myfork.exe", "myfork-diag.exe"]
/// env_prefix = "LARP"
/// mods_dir = '{exe_dir}\mods'        # or a list; {root} {exe_dir} {localappdata}
/// mod_file = "americasm.asi"         # or "americasm.dll", or both in a list
/// # Only for a host that is not of the larp line:
/// launch_args = ["--game", "{game_exe}"]   # its own command line
/// data_env = ["OTHERHOST_SAVE_PATH"]       # variables it reads its save folder from
/// load = "proxy"                           # it has no mod loader: use the pass-through library
/// extra_env = ["MYFORK_OPTION=0"]          # further KEY=VALUE variables for its launch
/// ```
///
/// Only `exe` is required. A host without `mods_dir` gets `{root}\mods`, without `mod_file`
/// `americasm.asi`, without `env_prefix` `LARP`. Unknown keys and tables are ignored, a table
/// without `exe` is dropped.
pub fn parse_profiles(text: &str) -> Vec<HostSpec> {
    let mut specs = Vec::new();
    let mut current: Option<BTreeMap<String, Vec<String>>> = None;
    let finish = |table: Option<BTreeMap<String, Vec<String>>>, specs: &mut Vec<HostSpec>| {
        let Some(mut table) = table else { return };
        let mut take = |key: &str| table.remove(key).unwrap_or_default();
        let exe_names: Vec<String> = take("exe")
            .into_iter()
            .map(|e| e.to_ascii_lowercase())
            .filter(|e| is_plain_file_name(e))
            .collect();
        if exe_names.is_empty() {
            return;
        }
        let first_or = |values: Vec<String>, default: &str| {
            values
                .into_iter()
                .next()
                .unwrap_or_else(|| default.to_owned())
        };
        let or_default = |values: Vec<String>, default: &str| {
            if values.is_empty() {
                vec![default.to_owned()]
            } else {
                values
            }
        };
        let default_name = exe_names[0].trim_end_matches(".exe").to_owned();
        let data_env: Vec<String> = take("data_env")
            .into_iter()
            .filter(|v| is_variable_name(v))
            .collect();
        let extra_env = parse_extra_env(take("extra_env"), &data_env);
        let given_prefix = take("env_prefix").into_iter().next().filter(|prefix| {
            prefix.starts_with(|c: char| c.is_ascii_alphabetic()) && is_variable_name(prefix)
        });
        // Saves are known to be kept apart only when the profile names the variable.
        let isolation_known = given_prefix.is_some() || !data_env.is_empty();
        let given_dirs = take("mods_dir");
        let use_proxy = first_or(take("load"), "").eq_ignore_ascii_case("proxy");
        let mod_files: Vec<String> = or_default(take("mod_file"), ASI_FILENAME)
            .into_iter()
            .filter(|f| is_plain_file_name(f))
            .collect();
        specs.push(HostSpec {
            name: first_or(take("name"), &default_name),
            exe_names,
            env_prefix: given_prefix
                .as_deref()
                .unwrap_or("LARP")
                .to_ascii_uppercase(),
            mods_dirs: or_default(given_dirs, r"{root}\mods"),
            mod_files: if mod_files.is_empty() {
                vec![ASI_FILENAME.to_owned()]
            } else {
                mod_files
            },
            launch_args: take("launch_args"),
            data_env,
            extra_env,
            mod_loader_known: !use_proxy,
            isolation_known,
        });
    };

    for raw in text.trim_start_matches('\u{FEFF}').lines() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            finish(current.take(), &mut specs);
            if line.replace(' ', "") == "[[host]]" {
                current = Some(BTreeMap::new());
            }
            continue;
        }
        if let (Some(table), Some((key, value))) = (current.as_mut(), line.split_once('=')) {
            table.insert(key.trim().to_ascii_lowercase(), parse_value(value.trim()));
        }
    }
    finish(current, &mut specs);
    specs
}

/// Longest value an `extra_env` entry may set.
const MAX_EXTRA_ENV_VALUE_LEN: usize = 1024;

/// Name endings of the variables the launcher manages for every host (`<PREFIX>_DATA_DIR`, ...).
const MANAGED_ENV_SUFFIXES: [&str; 11] = [
    "_DATA_DIR",
    "_CACHE_DIR",
    "_FRAME_RATE",
    "_DLSS_PATH",
    "_FSR_PATH",
    "_MODS_DIR",
    "_MP",
    "_DS_TRIGGERS",
    "_PROMPTS",
    "_SERIES_S",
    "_LMB_MELEE",
];

/// Whether the launcher sets `name` itself, so a profile's `extra_env` may not: a managed
/// name ending, the per-user folder variables, or a save variable of the profile (`data_env`).
fn is_launcher_managed_env(name: &str, data_env: &[String]) -> bool {
    let upper = name.to_ascii_uppercase();
    upper == "LOCALAPPDATA"
        || upper == "APPDATA"
        || MANAGED_ENV_SUFFIXES.iter().any(|s| upper.ends_with(s))
        || data_env.iter().any(|d| d.eq_ignore_ascii_case(name))
}

/// The valid `KEY=VALUE` entries of a profile's `extra_env`: a plain variable name, and a value
/// of bounded length without control characters. AmericasM's own switches (`AMERICASM_*`,
/// `CTA_*`) and every variable the launcher manages (data, cache, frame rate, upscaler and mods
/// folders, multiplayer and controller switches, `LOCALAPPDATA`/`APPDATA`, the profile's own
/// `data_env`) cannot be set this way: a profile must not turn the isolated multiplayer launch
/// off or point it back at the singleplayer folders. Anything else is dropped, like the other
/// profile fields.
fn parse_extra_env(values: Vec<String>, data_env: &[String]) -> Vec<String> {
    values
        .into_iter()
        .filter(|entry| {
            let Some((key, value)) = entry.split_once('=') else {
                return false;
            };
            let upper = key.to_ascii_uppercase();
            is_variable_name(key)
                && !upper.starts_with("AMERICASM_")
                && !upper.starts_with("CTA_")
                && !is_launcher_managed_env(key, data_env)
                && value.len() <= MAX_EXTRA_ENV_VALUE_LEN
                && !value.chars().any(char::is_control)
        })
        .collect()
}

/// A plain environment variable name.
fn is_variable_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A bare file name: no folder part, so a profile cannot point outside the folder it names.
fn is_plain_file_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', ':'])
}

/// Cuts a `#` comment that is outside quotes.
fn strip_comment(line: &str) -> &str {
    let mut quote = None;
    for (i, c) in line.char_indices() {
        match (quote, c) {
            (None, '#') => return &line[..i],
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), _) if q == c => quote = None,
            _ => {}
        }
    }
    line
}

/// One quoted string or a `[...]` list of them. Double quotes take `\\` for a backslash, single
/// quotes are literal.
fn parse_value(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '"' && c != '\'' {
            continue;
        }
        let mut item = String::new();
        while let Some(n) = chars.next() {
            if n == c {
                break;
            }
            if c == '"' && n == '\\' && chars.peek() == Some(&'\\') {
                chars.next();
            }
            item.push(n);
        }
        if !item.is_empty() {
            out.push(item);
        }
    }
    out
}

/// Reads the profile files that apply to `target_dir`: the one in the folder first, then the
/// per-user one.
pub fn load_profile_specs(target_dir: &Path, local_appdata: Option<&Path>) -> Vec<HostSpec> {
    let mut files = vec![target_dir.join(HOSTS_FILE_NAME)];
    if let Some(lad) = local_appdata {
        files.push(lad.join("AmericasM").join(HOSTS_FILE_NAME));
    }
    files
        .iter()
        .filter_map(|f| read_capped(f, MAX_HOSTS_FILE_BYTES))
        .filter_map(|bytes| String::from_utf8(bytes).ok())
        .flat_map(|text| parse_profiles(&text))
        .collect()
}

fn read_capped(path: &Path, cap: u64) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > cap {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(cap)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(bytes)
}

// -----------------------------------------------------------------------------
// Detection by content
// -----------------------------------------------------------------------------

/// What the bytes of a program say about it as a host runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProgramTraits {
    /// Prefix of its environment variables.
    pub env_prefix: String,
    /// How many `<PREFIX>_` names it holds.
    pub variables: usize,
    /// It has `<PREFIX>_NO_MODS`: the folder-based mod loader of the larp line.
    pub folder_mod_loader: bool,
}

/// Looks for the variable scheme every fork inherits: `<PREFIX>_DATA_DIR` together with
/// `<PREFIX>_CACHE_DIR`. String constants sit back to back in a program file, so the capitals
/// before `_DATA_DIR` may start with the tail of another constant (`...INILARP_DATA_DIR`); the
/// prefix is what the two names have in common, and of several candidates the one the program
/// uses most.
pub fn scan_host_program(bytes: &[u8]) -> Option<ProgramTraits> {
    let data = runs_before(bytes, b"_DATA_DIR");
    if data.is_empty() {
        return None;
    }
    let cache = runs_before(bytes, b"_CACHE_DIR");
    if cache.is_empty() {
        return None;
    }
    let mut best: Option<(usize, &[u8])> = None;
    for d in &data {
        for c in &cache {
            let common = d
                .iter()
                .rev()
                .zip(c.iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            // Kestrel Next (`KN_`) and VI-AIO (`VI_`) use two-letter prefixes for both paths.
            // Keep the three-character minimum for other suffixes unless at least one run is a
            // standalone two-letter uppercase prefix confirmed by a left-bounded folder mod-loader
            // variable (`<PREFIX>_NO_MODS`, `<PREFIX>_HOST_NAME`, `<PREFIX>_MODS_DIR`), so two
            // longer prefixes sharing a two-letter tail (e.g. `GODFATHER` + `SHADER` -> `ER`)
            // can never hijack save isolation.
            let prefix = &d[d.len() - common..];
            if common < 3
                && !(common == 2
                    && !(d.len() > 2 && c.len() > 2)
                    && prefix.iter().all(|b| b.is_ascii_uppercase())
                    && has_folder_mod_loader_marker(bytes, prefix))
            {
                continue;
            }
            if best.is_some_and(|(_, p)| p == prefix) {
                continue;
            }
            let mut name = prefix.to_vec();
            name.push(b'_');
            let uses = count_left_bounded(bytes, &name);
            if uses == 0 {
                continue;
            }
            if best.is_none_or(|(n, p)| uses > n || (uses == n && prefix.len() < p.len())) {
                best = Some((uses, prefix));
            }
        }
    }
    let (variables, prefix) = best?;
    let env_prefix = String::from_utf8(prefix.to_vec()).ok()?;
    Some(ProgramTraits {
        folder_mod_loader: has_folder_mod_loader_marker(bytes, env_prefix.as_bytes()),
        env_prefix,
        variables,
    })
}

/// Whether `b` is part of an uppercase environment-variable identifier (`[A-Z0-9_]`), so a
/// candidate prefix immediately preceded by `b` is actually the tail of a longer identifier.
fn is_env_ident_byte(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'
}

/// Counts occurrences of `needle` in `haystack` whose preceding byte is not `[A-Z0-9_]`.
fn count_left_bounded(haystack: &[u8], needle: &[u8]) -> usize {
    if needle.is_empty() || haystack.len() < needle.len() {
        return 0;
    }
    let mut count = 0usize;
    let mut from = 0usize;
    while let Some(rel) = find(&haystack[from..], needle) {
        let i = from + rel;
        if i == 0 || !is_env_ident_byte(haystack[i - 1]) {
            count += 1;
        }
        from = i + 1;
    }
    count
}

/// Whether `bytes` carries a folder-based mod loader variable for `prefix`:
/// `<PREFIX>_NO_MODS` (larp and most forks), `<PREFIX>_HOST_NAME` (delphinium, VI-AIO, ReVIve,
/// sixmoon), or `<PREFIX>_MODS_DIR` (VODKA, Hyperport). Two-letter prefixes require a left
/// boundary so a suffix like `ER_NO_MODS` cannot match inside `GODFATHER_NO_MODS`, while
/// longer resolved prefixes still match back-to-back `.rdata` string constants.
fn has_folder_mod_loader_marker(bytes: &[u8], prefix: &[u8]) -> bool {
    [b"_NO_MODS".as_slice(), b"_HOST_NAME", b"_MODS_DIR"]
        .iter()
        .any(|suffix| {
            let mut needle = Vec::with_capacity(prefix.len() + suffix.len());
            needle.extend_from_slice(prefix);
            needle.extend_from_slice(suffix);
            if prefix.len() == 2 {
                count_left_bounded(bytes, &needle) > 0
            } else {
                find(bytes, &needle).is_some()
            }
        })
}

/// The runs of capitals and digits (at most 16) right before each `suffix`.
fn runs_before<'a>(bytes: &'a [u8], suffix: &[u8]) -> Vec<&'a [u8]> {
    let mut out: Vec<&[u8]> = Vec::new();
    let mut from = 0;
    while let Some(at) = find(&bytes[from..], suffix).map(|i| i + from) {
        let mut start = at;
        while start > 0
            && at - start < 16
            && (bytes[start - 1].is_ascii_uppercase() || bytes[start - 1].is_ascii_digit())
        {
            start -= 1;
        }
        let run = &bytes[start..at];
        if (run.len() >= 3
            || (run.len() == 2 && run.iter().all(|b| b.is_ascii_uppercase())))
            && !out.contains(&run)
            && out.len() < 32
        {
            out.push(run);
        }
        from = at + suffix.len();
    }
    out
}

/// A file VODKA's zip does not ship: its D3D12 runtime. `vodka.exe` loads it from `.\\D3D12\\`
/// (`D3D12SDKPath`); without it there is no D3D12 device and the window just closes.
const VODKA_D3D12_CORE: [&str; 2] = ["D3D12", "D3D12Core.dll"];

/// Checks the runtime files the host cannot start without. `vodka` and `hyperport` both export a
/// static `D3D12SDKPath` without OS fallback, so without `D3D12\D3D12Core.dll` beside the host
/// program there is no D3D12 device. Nothing is downloaded. A program that does not export
/// `D3D12SDKPath` (an older build, or another fork that is just called `vodka.exe`) never looks
/// in `D3D12\`, so it is not refused.
pub fn check_host_runtimes(host: &HostProfile) -> Result<(), crate::InstallerError> {
    let Some(dir) = host
        .exe
        .parent()
        .filter(|_| matches!(host.name.as_str(), "vodka" | "hyperport"))
    else {
        return Ok(());
    };
    let core = dir.join(VODKA_D3D12_CORE[0]).join(VODKA_D3D12_CORE[1]);
    let uses_sdk_path = read_capped(&host.exe, MAX_SCAN_BYTES)
        .is_some_and(|bytes| find(&bytes, b"D3D12SDKPath").is_some());
    if uses_sdk_path && !core.is_file() {
        return Err(crate::InstallerError::Manifest(format!(
            "{} runtimes missing: '{}' not found",
            host.name,
            core.display()
        )));
    }
    Ok(())
}

/// Text a host program of the larp line carries when it takes `--console series-x|series-s`.
const CONSOLE_FLAG_MARKER: &[u8] = b"--console series-s";

/// Whether the host program takes `--console series-x|series-s`. larp picks the console the
/// title sees (Series X or Series S: device type and memory) from this flag, else from its own
/// settings menu; it reads no variable for it. A fork without the flag is left alone.
pub fn accepts_console_flag(exe: &Path) -> bool {
    run_flags(exe).console
}

#[derive(Default)]
pub(crate) struct RunFlags {
    pub console: bool,
    pub stream_budget: bool,
}

/// Inspect once without running the host. clap can store the option name and
/// each value separately. Require a known host or matching runtime markers.
pub(crate) fn run_flags(exe: &Path) -> RunFlags {
    let Some(bytes) = read_capped(exe, MAX_SCAN_BYTES) else {
        return RunFlags::default();
    };
    let name = exe.file_name().unwrap_or_default();
    let larp = name.eq_ignore_ascii_case("larp.exe") || name.eq_ignore_ascii_case("vodka.exe");
    let contains = |needle: &[u8]| find(&bytes, needle).is_some();
    let console = contains(CONSOLE_FLAG_MARKER)
        || (contains(b"console")
            && contains(b"series-s")
            && contains(b"series-x")
            && (larp
                || name.eq_ignore_ascii_case("victory.exe")
                || (contains(b"execute") && contains(b"_DATA_DIR") && contains(b"_CACHE_DIR"))));
    // Older larp packages already accepted the saved budget. Victory and
    // derivatives can reject the entire command when this flag is absent.
    RunFlags {
        console,
        stream_budget: larp || contains(b"stream-budget"),
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let n = needle.len();
    if n == 0 {
        return Some(0);
    }
    if haystack.len() < n {
        return None;
    }
    let first = needle[0];
    let last = needle[n - 1];
    let search = &haystack[..=haystack.len() - n];

    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGHS: u64 = 0x8080_8080_8080_8080;
    let splat = u64::from(first).wrapping_mul(ONES);

    let mut base = 0usize;
    let chunks = search.chunks_exact(8);
    let rem = chunks.remainder();
    for chunk in chunks {
        let word = u64::from_ne_bytes(chunk.try_into().unwrap());
        let x = word ^ splat;
        if (x.wrapping_sub(ONES) & !x & HIGHS) != 0 {
            for (k, &b) in chunk.iter().enumerate() {
                if b == first {
                    let pos = base + k;
                    if haystack[pos + n - 1] == last && &haystack[pos..pos + n] == needle {
                        return Some(pos);
                    }
                }
            }
        }
        base += 8;
    }
    for (k, &b) in rem.iter().enumerate() {
        if b == first {
            let pos = base + k;
            if haystack[pos + n - 1] == last && &haystack[pos..pos + n] == needle {
                return Some(pos);
            }
        }
    }
    None
}

/// The spec a detected program gets. A folder-based loader (the larp line) reads `.asi` files
/// from `mods` in the install folder and beside the program. Anything else is treated like the
/// per-user loader of OceanDrive, which takes `.dll` files only; the folder copies are kept as
/// well in case the fork reads them.
pub fn spec_from_traits(exe_name: &str, traits: &ProgramTraits) -> HostSpec {
    let exe = exe_name.to_ascii_lowercase();
    let folder_dirs = [r"{root}\mods", r"{exe_dir}\mods"].map(str::to_owned);
    let (mods_dirs, mod_files) = if traits.folder_mod_loader {
        (folder_dirs.to_vec(), vec![ASI_FILENAME.to_owned()])
    } else {
        let per_user = format!(
            r"{{localappdata}}\{}\mods",
            traits.env_prefix.to_ascii_lowercase()
        );
        let mut dirs = vec![per_user];
        dirs.extend(folder_dirs);
        (
            dirs,
            vec![ASI_AS_DLL_FILENAME.to_owned(), ASI_FILENAME.to_owned()],
        )
    };
    HostSpec {
        name: exe.trim_end_matches(".exe").to_owned(),
        exe_names: vec![exe],
        env_prefix: traits.env_prefix.clone(),
        mods_dirs,
        mod_files,
        launch_args: Vec::new(),
        data_env: Vec::new(),
        extra_env: Vec::new(),
        mod_loader_known: traits.folder_mod_loader,
        isolation_known: true,
    }
}

// -----------------------------------------------------------------------------
// Resolution
// -----------------------------------------------------------------------------

/// All known host runtime specs from user profile files (`%LOCALAPPDATA%\AmericasM\americasm-hosts.toml`),
/// Ed25519-verified signed catalog (`%LOCALAPPDATA%\AmericasM\host-profiles.toml`), and compiled
/// [`builtin_specs`]. Pure metadata/TOML lookup (never scans binary executables).
pub fn known_host_specs(local_appdata: Option<&Path>) -> Vec<HostSpec> {
    let mut specs = Vec::new();
    if let Some(la) = local_appdata {
        let user_file = la.join("AmericasM").join(HOSTS_FILE_NAME);
        if let Some(bytes) = read_capped(&user_file, MAX_HOSTS_FILE_BYTES)
            && let Ok(text) = String::from_utf8(bytes)
        {
            specs.extend(parse_profiles(&text));
        }
        if let Ok(pubkey_hex) = crate::locator::resolve_release_pubkey(None)
            && let Some(pubkey) = americasm_proto::decode_ed25519_pubkey_hex(pubkey_hex.trim())
        {
            let (catalog, src) = crate::host_profiles::HostProfileCatalog::load_verified_or_fallback(
                &la.join("AmericasM"),
                &pubkey,
            );
            if matches!(
                src,
                crate::host_profiles::CatalogLoadSource::SignedCatalog { .. }
            ) {
                specs.extend(catalog.specs().iter().cloned());
            }
        }
    }
    for builtin in builtin_specs() {
        if !specs
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case(&builtin.name))
        {
            specs.push(builtin);
        }
    }
    specs
}

/// Finds the host runtime of `target_dir` (see the module docs for the order).
pub fn detect_host(target_dir: &Path) -> Option<HostProfile> {
    let local_appdata = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    detect_host_in(target_dir, local_appdata.as_deref())
}

/// [`detect_host`] with `%LOCALAPPDATA%` passed in.
pub fn detect_host_in(target_dir: &Path, local_appdata: Option<&Path>) -> Option<HostProfile> {
    let by_name = |specs: Vec<HostSpec>, source| {
        find_by_name(target_dir, &specs, |p| p.is_file())
            .map(|(spec, exe)| profile(spec, exe, source))
    };
    // Consult Ed25519-verified signed `host-profiles.toml` catalog (when present alongside
    // `%LOCALAPPDATA%\AmericasM` or `target_dir`) ahead of compiled builtins.
    let signed_catalog_specs = || -> Option<Vec<HostSpec>> {
        let pubkey_hex = crate::locator::resolve_release_pubkey(None).ok()?;
        let pubkey = americasm_proto::decode_ed25519_pubkey_hex(pubkey_hex.trim())?;
        let mut search_dirs: Vec<PathBuf> = Vec::with_capacity(2);
        if let Some(la) = local_appdata {
            search_dirs.push(la.join("AmericasM"));
        }
        search_dirs.push(target_dir.to_path_buf());
        for dir in search_dirs {
            let (catalog, src) =
                crate::host_profiles::HostProfileCatalog::load_verified_or_fallback(&dir, &pubkey);
            if matches!(
                src,
                crate::host_profiles::CatalogLoadSource::SignedCatalog { .. }
            ) {
                return Some(catalog.specs().to_vec());
            }
        }
        None
    };
    by_name(
        load_profile_specs(target_dir, local_appdata),
        HostSource::ProfileFile,
    )
    .or_else(|| {
        signed_catalog_specs().and_then(|specs| by_name(specs, HostSource::ProfileFile))
    })
    .or_else(|| by_name(builtin_specs(), HostSource::BuiltIn))
    .or_else(|| detect_by_content_or_guess(target_dir))
}

fn profile(spec: HostSpec, exe: PathBuf, source: HostSource) -> HostProfile {
    HostProfile {
        name: spec.name,
        exe,
        env_prefix: spec.env_prefix,
        mods_dirs: spec.mods_dirs,
        mod_files: spec.mod_files,
        launch_args: spec.launch_args,
        data_env: spec.data_env,
        extra_env: spec.extra_env,
        mod_loader_known: spec.mod_loader_known,
        isolation_known: spec.isolation_known,
        source,
    }
}

/// First spec with a program in `bin\` or in the folder itself; `is_file` answers whether a
/// path is an existing file.
pub fn find_by_name(
    target_dir: &Path,
    specs: &[HostSpec],
    is_file: impl Fn(&Path) -> bool,
) -> Option<(HostSpec, PathBuf)> {
    specs.iter().find_map(|spec| {
        [target_dir.join("bin"), target_dir.to_path_buf()]
            .into_iter()
            .flat_map(|dir| spec.exe_names.iter().map(move |name| dir.join(name)))
            .find(|exe| is_file(exe))
            .map(|exe| (spec.clone(), exe))
    })
}

/// Program names that are never the host: the title executable itself, our own tools, launchers,
/// installers, crash reporters.
fn is_helper_program(file_name: &str) -> bool {
    let name = file_name.to_ascii_lowercase();
    if name == crate::game_dir::GAME_EXE_FILENAME {
        return true;
    }
    [
        "americasm",
        "cta-",
        "launcher",
        "setup",
        "unins",
        "crash",
        "update",
        "redist",
    ]
    .iter()
    .any(|part| name.contains(part))
}

fn guessed_profile(exe: PathBuf) -> Option<HostProfile> {
    let file = exe.file_name()?.to_string_lossy().to_ascii_lowercase();
    let spec = HostSpec {
        name: file.trim_end_matches(".exe").to_owned(),
        exe_names: vec![file],
        env_prefix: "LARP".to_owned(),
        mods_dirs: vec![r"{root}\mods".to_owned()],
        mod_files: vec![ASI_FILENAME.to_owned()],
        launch_args: Vec::new(),
        data_env: Vec::new(),
        extra_env: Vec::new(),
        mod_loader_known: false,
        isolation_known: false,
    };
    Some(profile(spec, exe, HostSource::Guessed))
}

/// Last resort for a host that is not of the larp line: the largest program in `bin\` or the
/// folder itself that imports Direct3D 12 or DXGI. Nothing is known about its mod loader or its
/// save folder, so it gets the pass-through library and moved per-user folders.
#[cfg_attr(not(test), allow(dead_code))]
fn guess_host(target_dir: &Path) -> Option<HostProfile> {
    let mut best: Option<(u64, PathBuf)> = None;
    for path in programs_in(target_dir) {
        let Some(bytes) = read_capped(&path, MAX_SCAN_BYTES) else {
            continue;
        };
        let renders = imported_libraries(&bytes)
            .iter()
            .any(|lib| lib == "d3d12.dll" || lib == "dxgi.dll");
        if !renders || is_americasm_program(&bytes) {
            continue;
        }
        let size = bytes.len() as u64;
        if best.as_ref().is_none_or(|(s, _)| size > *s) {
            best = Some((size, path));
        }
    }
    let (_, exe) = best?;
    guessed_profile(exe)
}

/// Single-pass fallback combining [`detect_by_content`] and [`guess_host`] so each candidate
/// executable is read from disk at most once and non-host binaries skip redundant scans.
fn detect_by_content_or_guess(target_dir: &Path) -> Option<HostProfile> {
    let mut best_content: Option<(ProgramTraits, PathBuf)> = None;
    let mut best_guess: Option<(u64, PathBuf)> = None;
    for path in programs_in(target_dir) {
        let Some(bytes) = read_capped(&path, MAX_SCAN_BYTES) else {
            continue;
        };
        if let Some(traits) = scan_host_program(&bytes)
            && traits.variables >= MIN_HOST_VARIABLES
        {
            if !is_americasm_program(&bytes)
                && best_content
                    .as_ref()
                    .is_none_or(|(b, _)| traits.variables > b.variables)
            {
                best_content = Some((traits, path));
            }
            continue;
        }
        if best_content.is_none() {
            let renders = imported_libraries(&bytes)
                .iter()
                .any(|lib| lib == "d3d12.dll" || lib == "dxgi.dll");
            let size = bytes.len() as u64;
            if renders
                && best_guess.as_ref().is_none_or(|(s, _)| size > *s)
                && !is_americasm_program(&bytes)
            {
                best_guess = Some((size, path));
            }
        }
    }
    if let Some((traits, exe)) = best_content {
        let name = exe.file_name()?.to_string_lossy().into_owned();
        return Some(profile(
            spec_from_traits(&name, &traits),
            exe,
            HostSource::Detected,
        ));
    }
    let (_, exe) = best_guess?;
    guessed_profile(exe)
}

/// The `.exe` files of `bin\` and of the folder itself.
fn programs_in(target_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in [target_dir.join("bin"), target_dir.to_path_buf()] {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        // A runtime package can have hundreds of DLLs. Only count potential hosts.
        let start = out.len();
        out.extend(
            entries
                .flatten()
                .filter_map(|entry| {
                    let path = entry.path();
                    (path.extension()?.eq_ignore_ascii_case("exe")
                        && !is_helper_program(&entry.file_name().to_string_lossy())
                        && entry.file_type().ok()?.is_file())
                    .then_some(path)
                })
                .take(MAX_PROGRAMS_PER_DIR),
        );
        out[start..].sort_unstable();
    }
    out
}

/// Scans the programs of `bin\` and of the folder itself and takes the one with the most host
/// variables.
fn is_americasm_program(bytes: &[u8]) -> bool {
    find(bytes, b"AMERICASM_DATA_DIR").is_some()
}

pub(crate) fn detect_by_content(target_dir: &Path) -> Option<HostProfile> {
    let mut best: Option<(ProgramTraits, PathBuf)> = None;
    for path in programs_in(target_dir) {
        let Some(traits) = read_capped(&path, MAX_SCAN_BYTES)
            .filter(|bytes| !is_americasm_program(bytes))
            .and_then(|bytes| scan_host_program(&bytes))
        else {
            continue;
        };
        if traits.variables >= MIN_HOST_VARIABLES
            && best
                .as_ref()
                .is_none_or(|(b, _)| traits.variables > b.variables)
        {
            best = Some((traits, path));
        }
    }
    let (traits, exe) = best?;
    let name = exe.file_name()?.to_string_lossy().into_owned();
    Some(profile(
        spec_from_traits(&name, &traits),
        exe,
        HostSource::Detected,
    ))
}

impl HostProfile {
    /// Folder the host program is in.
    pub fn exe_dir(&self) -> PathBuf {
        self.exe.parent().map(Path::to_path_buf).unwrap_or_default()
    }

    /// The folders this host loads mods from. A template that needs `%LOCALAPPDATA%` is left
    /// out when it is not known, and so is one that does not come out as an absolute or
    /// install-relative plain path.
    pub fn mods_dirs(&self, target_dir: &Path, local_appdata: Option<&Path>) -> Vec<PathBuf> {
        let exe_dir = self.exe_dir();
        let mut out: Vec<PathBuf> = Vec::new();
        for template in &self.mods_dirs {
            if template.contains("{localappdata}") && local_appdata.is_none() {
                continue;
            }
            let lad = local_appdata.map(|p| p.to_string_lossy().into_owned());
            let text = template
                .replace("{root}", &target_dir.to_string_lossy())
                .replace("{exe_dir}", &exe_dir.to_string_lossy())
                .replace("{localappdata}", lad.as_deref().unwrap_or(""));
            let path = PathBuf::from(text);
            let plain = !path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir));
            if plain && !text_has_template(&path) && !out.contains(&path) {
                out.push(path);
            }
        }
        out
    }

    /// Every place the mod must be written so this host loads it, other than the standard
    /// `<target>\mods\americasm.asi` the installer always writes.
    pub fn extra_mod_locations(
        &self,
        target_dir: &Path,
        local_appdata: Option<&Path>,
    ) -> Vec<(PathBuf, String)> {
        let standard = (target_dir.join(MODS_SUBDIR), ASI_FILENAME.to_owned());
        let mut out = Vec::new();
        for dir in self.mods_dirs(target_dir, local_appdata) {
            for name in &self.mod_files {
                let place = (dir.clone(), name.clone());
                if place != standard && !out.contains(&place) {
                    out.push(place);
                }
            }
        }
        out
    }

    /// Fills `env` with the isolated multiplayer environment for this host. The AmericasM
    /// variables are always set; the host variables use the host's own prefix so its saves and
    /// caches go to `data_mp_dir` / `cache_dir` and never to singleplayer `data\`. The
    /// controller options and upscaler folders are also set under the `LARP_` names, as the
    /// larp family reads them whatever the host. The host's `extra_env` is not applied here:
    /// see [`HostProfile::apply_extra_env`].
    pub fn apply_launch_env(
        &self,
        env: &mut BTreeMap<String, String>,
        target_dir: &Path,
        data_mp_dir: &Path,
        cache_dir: &Path,
        frame_rate: &str,
    ) {
        let prefix = &self.env_prefix;
        let data_mp = data_mp_dir.to_string_lossy().into_owned();
        let bin_dir = self.exe_dir();
        let text = |p: PathBuf| p.to_string_lossy().into_owned();
        env.insert("AMERICASM_MP".to_owned(), "1".to_owned());
        env.insert("CTA_MP".to_owned(), "1".to_owned());
        env.insert("AMERICASM_DATA_DIR".to_owned(), data_mp.clone());
        env.insert("AMERICASM_HOST".to_owned(), self.name.clone());
        // The host's own multiplayer (if it has one) must stay off beside the standalone mod.
        env.insert("LARP_MP".to_owned(), "0".to_owned());
        for name in &self.data_env {
            env.insert(name.clone(), data_mp.clone());
        }
        if !self.isolation_known {
            // The host's save variable is unknown. Nearly every host keeps saves under the
            // per-user application folders when nothing says otherwise, so those are moved
            // into the multiplayer data folder for this launch only.
            let appdata = data_mp_dir.join(HOST_APPDATA_SUBDIR);
            env.insert("LOCALAPPDATA".to_owned(), text(appdata.join("Local")));
            env.insert("APPDATA".to_owned(), text(appdata.join("Roaming")));
        }
        env.insert(format!("{prefix}_DATA_DIR"), data_mp);
        env.insert(format!("{prefix}_CACHE_DIR"), text(cache_dir.to_path_buf()));
        env.insert(format!("{prefix}_FRAME_RATE"), frame_rate.to_owned());
        // The upscaler folders sit next to the host program: `bin\` for larp, the folder root
        // for VODKA. The `LARP_` names stay for every host, as they always were.
        for name in [prefix.as_str(), "LARP"] {
            env.insert(format!("{name}_DLSS_PATH"), text(bin_dir.join("dlss")));
            env.insert(format!("{name}_FSR_PATH"), text(bin_dir.join("fsr")));
        }
        // Hosts with a mods-folder variable (VODKA and its forks) also read this folder, so the
        // standard install location works there even when no profile names the right one.
        env.insert(
            format!("{prefix}_MODS_DIR"),
            text(target_dir.join(MODS_SUBDIR)),
        );
        // Controller trigger feedback and button prompts (DualSense-style) go under the host's
        // own prefix and, as before, under the `LARP_` names for every host. VODKA and Hyperport
        // (VODKA-derived) are left without `DS_TRIGGERS`: unset, they turn them on only while a
        // PlayStation pad is connected, and `1` would force the PS5 rumble curve on Xbox pads too.
        for name in [prefix.as_str(), "LARP"] {
            if !matches!(self.name.as_str(), "vodka" | "hyperport") {
                env.insert(format!("{name}_DS_TRIGGERS"), "1".to_owned());
            }
            env.insert(format!("{name}_PROMPTS"), "auto".to_owned());
        }
    }

    /// Adds the host's `extra_env` to the finished launch environment. It only adds: an entry
    /// whose name matches an existing variable, ignoring case, is skipped, so a profile can
    /// never replace anything the launcher set (data, cache, multiplayer switches) or leave a
    /// second spelling of it. Call it last, after every other variable is in `env`.
    pub fn apply_extra_env(&self, env: &mut BTreeMap<String, String>) {
        for entry in &self.extra_env {
            if let Some((key, value)) = entry.split_once('=')
                && !env.keys().any(|k| k.eq_ignore_ascii_case(key))
            {
                env.insert(key.to_owned(), value.to_owned());
            }
        }
    }
}

impl HostProfile {
    /// The host's own command line from its profile, or `None` for larp's.
    pub fn custom_launch_args(&self, game_exe: &Path, target_dir: &Path) -> Option<Vec<String>> {
        if self.launch_args.is_empty() {
            return None;
        }
        let game_dir = game_exe.parent().unwrap_or(Path::new(""));
        Some(
            self.launch_args
                .iter()
                .map(|arg| {
                    arg.replace("{game_exe}", &game_exe.to_string_lossy())
                        .replace("{game_dir}", &game_dir.to_string_lossy())
                        .replace("{root}", &target_dir.to_string_lossy())
                })
                .collect(),
        )
    }
}

// -----------------------------------------------------------------------------
// Load path that needs no mod loader (the pass-through library of `americasm-proxy`)
// -----------------------------------------------------------------------------

/// System libraries the pass-through library can stand in for, best first. Must match
/// `americasm_proxy::PROXY_FILE_NAMES`.
pub const PROXY_FILE_NAMES: [&str; 2] = ["xinput1_4.dll", "version.dll"];
/// Text inside the pass-through library; a file without it is never overwritten or removed.
pub const PROXY_MARKER: &str = "AMERICASM-LOAD-PROXY-V1";

/// Names (lowercase) of the libraries a 64-bit program imports, from its import table and its
/// delay-load table. Returns an empty list for anything that is not such a program.
pub fn imported_libraries(bytes: &[u8]) -> Vec<String> {
    let u16_at = |o: usize| {
        bytes
            .get(o..o + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
    };
    let u32_at = |o: usize| {
        bytes
            .get(o..o + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    };
    let mut out = Vec::new();
    let parse = || -> Option<Vec<String>> {
        if bytes.get(..2)? != b"MZ" {
            return None;
        }
        let pe = u32_at(0x3c)?;
        if bytes.get(pe..pe + 4)? != b"PE\0\0" {
            return None;
        }
        let sections = usize::from(u16_at(pe + 6)?);
        let optional = pe + 24;
        // PE32+ only: its data directories start 112 bytes into the optional header.
        if u16_at(optional)? != 0x20b {
            return None;
        }
        let table = optional + usize::from(u16_at(pe + 20)?);
        let to_offset = |rva: usize| -> Option<usize> {
            (0..sections.min(96)).find_map(|i| {
                let s = table + 40 * i;
                let (vsize, va) = (u32_at(s + 8)?, u32_at(s + 12)?);
                let (rsize, raw) = (u32_at(s + 16)?, u32_at(s + 20)?);
                (rva >= va && rva < va + vsize.max(rsize)).then(|| rva - va + raw)
            })
        };
        let name_at = |rva: usize| -> Option<String> {
            let start = to_offset(rva)?;
            let tail = bytes.get(start..)?;
            let len = tail.iter().take(260).position(|b| *b == 0)?;
            Some(String::from_utf8_lossy(&tail[..len]).to_ascii_lowercase())
        };
        let mut names = Vec::new();
        // (data directory index, entry size, offset of the name RVA in an entry)
        for (index, size, name_field) in [(1usize, 20usize, 12usize), (13, 32, 4)] {
            let Some(rva) = u32_at(optional + 112 + 8 * index).filter(|r| *r != 0) else {
                continue;
            };
            let Some(mut entry) = to_offset(rva) else {
                continue;
            };
            for _ in 0..512 {
                let Some(name_rva) = u32_at(entry + name_field).filter(|r| *r != 0) else {
                    break;
                };
                if let Some(name) = name_at(name_rva)
                    && !names.contains(&name)
                {
                    names.push(name);
                }
                entry += size;
            }
        }
        Some(names)
    };
    if let Some(names) = parse() {
        out = names;
    }
    out
}

/// The file name the pass-through library should take beside a host that imports `imports`,
/// or `None` when the host imports none of the libraries it can stand in for.
pub fn choose_proxy_name(imports: &[String]) -> Option<&'static str> {
    PROXY_FILE_NAMES
        .into_iter()
        .find(|name| imports.iter().any(|i| i == name))
}

/// Whether `bytes` is the pass-through library of this project.
pub fn is_own_proxy(bytes: &[u8]) -> bool {
    find(bytes, PROXY_MARKER.as_bytes()).is_some()
}

/// Largest program read for its import table, and largest pass-through library accepted.
pub const MAX_PROXY_SCAN_BYTES: u64 = MAX_SCAN_BYTES;

/// Reads at most `cap` bytes of a regular file (not a symlink); `None` when it is larger.
pub fn read_file_capped(path: &Path, cap: u64) -> Option<Vec<u8>> {
    read_capped(path, cap)
}

fn text_has_template(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text.contains('{') || text.contains('}')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detect(root: &str, files: &[&str]) -> Option<HostProfile> {
        let files: Vec<PathBuf> = files.iter().map(|f| Path::new(root).join(f)).collect();
        find_by_name(Path::new(root), &builtin_specs(), |p| {
            files.iter().any(|f| f == p)
        })
        .map(|(spec, exe)| profile(spec, exe, HostSource::BuiltIn))
    }

    #[test]
    fn americasms_own_program_is_never_taken_for_a_host() {
        let dir = std::env::temp_dir().join(format!(
            "americasm_self_host_guard_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Use a non-helper filename (`custom-app.exe`) and >= MIN_HOST_VARIABLES `LARP_*` vars
        // with `LARP_DATA_DIR` + `LARP_CACHE_DIR` so ONLY `is_americasm_program` blocks it (P2-8).
        let base_host = program("LARP", 40, true);
        let mut own = base_host.clone();
        own.extend_from_slice(b"AMERICASM_DATA_DIR");
        let exe_path = dir.join("custom-app.exe");
        std::fs::write(&exe_path, &own).unwrap();
        assert!(
            detect_by_content(&dir).is_none(),
            "renamed AmericasM binary embedding AMERICASM_DATA_DIR must never be detected as a host"
        );
        // Without AMERICASM_DATA_DIR, the exact same binary & filename IS detected as a host.
        std::fs::write(&exe_path, &base_host).unwrap();
        assert_eq!(
            detect_by_content(&dir).map(|h| h.exe),
            Some(exe_path.clone()),
            "proves the guard—not filename or variable count—rejected the AmericasM binary"
        );

        // Also verify `guess_host` rejects a D3D12-importing binary carrying `AMERICASM_DATA_DIR`.
        let mut pe = vec![0u8; 0x300];
        pe[0..2].copy_from_slice(b"MZ");
        pe[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes()); // e_lfanew = 0x80
        pe[0x80..0x84].copy_from_slice(b"PE\0\0");
        pe[0x86..0x88].copy_from_slice(&1u16.to_le_bytes()); // NumberOfSections = 1
        pe[0x94..0x96].copy_from_slice(&0xF0u16.to_le_bytes()); // SizeOfOptionalHeader = 0xF0
        let opt = 0x98;
        pe[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes()); // PE32+ magic
        // DataDirectory[1] (Import Table) at opt + 0x70 + 8 = opt + 0x78: RVA = 0x200, Size = 0x28
        pe[opt + 0x78..opt + 0x7c].copy_from_slice(&0x200u32.to_le_bytes());
        pe[opt + 0x7c..opt + 0x80].copy_from_slice(&0x28u32.to_le_bytes());
        // Section header at 0x98 + 0xF0 = 0x188: VSize=0x100, VAddr=0x200, RawSize=0x100, RawPtr=0x200
        let sec = opt + 0xF0;
        pe[sec + 8..sec + 12].copy_from_slice(&0x100u32.to_le_bytes());
        pe[sec + 12..sec + 16].copy_from_slice(&0x200u32.to_le_bytes());
        pe[sec + 16..sec + 20].copy_from_slice(&0x100u32.to_le_bytes());
        pe[sec + 20..sec + 24].copy_from_slice(&0x200u32.to_le_bytes());
        // Import descriptor at 0x200: Name RVA = 0x230 ("d3d12.dll\0")
        pe[0x20c..0x210].copy_from_slice(&0x230u32.to_le_bytes());
        pe[0x230..0x23a].copy_from_slice(b"d3d12.dll\0");

        let guess_dir = dir.join("guess");
        std::fs::create_dir_all(&guess_dir).unwrap();
        let guess_exe = guess_dir.join("custom-app.exe");
        let mut own_pe = pe.clone();
        own_pe.extend_from_slice(b"AMERICASM_DATA_DIR");
        std::fs::write(&guess_exe, &own_pe).unwrap();
        assert!(
            guess_host(&guess_dir).is_none(),
            "guess_host must reject AmericasM binaries importing d3d12.dll"
        );
        std::fs::write(&guess_exe, &pe).unwrap();
        assert_eq!(guess_host(&guess_dir).map(|h| h.exe), Some(guess_exe));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn each_builtin_host_is_found_in_bin_or_in_the_folder_itself() {
        for spec in builtin_specs() {
            let exe = &spec.exe_names[0];
            let in_bin = format!("bin/{exe}");
            assert_eq!(detect("root", &[&in_bin]).unwrap().name, spec.name);
            assert_eq!(detect("root", &[exe]).unwrap().name, spec.name);
        }
        assert_eq!(detect("root", &["something-else.exe"]), None);
    }

    #[test]
    fn bin_wins_over_the_folder_and_larp_wins_over_the_others() {
        let host = detect("root", &["larp.exe", "bin/larp.exe", "vodka.exe"]).unwrap();
        assert_eq!(host.name, "larp");
        assert_eq!(host.exe, Path::new("root").join("bin").join("larp.exe"));
    }

    #[test]
    fn builtin_hosts_get_the_mod_where_they_load_it() {
        let root = Path::new("root");
        let lad = Path::new("lad");
        let larp = detect("root", &["bin/larp.exe"]).unwrap();
        assert!(larp.extra_mod_locations(root, Some(lad)).is_empty());

        let vodka = detect("root", &["bin/vodka.exe"]).unwrap();
        assert_eq!(
            vodka.extra_mod_locations(root, None),
            [(root.join("bin").join("mods"), ASI_FILENAME.to_owned())]
        );
        // vodka.exe in the folder itself reads `<root>\mods`, the standard place.
        let flat = detect("root", &["vodka.exe"]).unwrap();
        assert!(flat.extra_mod_locations(root, None).is_empty());

        let ocean = detect("root", &["victory.exe"]).unwrap();
        assert_eq!(
            ocean.extra_mod_locations(root, Some(lad)),
            [(
                lad.join("victory").join("mods"),
                ASI_AS_DLL_FILENAME.to_owned()
            )]
        );
        assert!(ocean.extra_mod_locations(root, None).is_empty());
    }

    #[test]
    fn launch_env_uses_the_prefix_of_the_host() {
        let root = Path::new("root");
        let data = root.join("data-mp");
        let cache = root.join("cache");
        for (file, prefix, other) in [
            ("bin/larp.exe", "LARP", "VICTORY"),
            ("bin/vodka.exe", "LARP", "VICTORY"),
            ("victory.exe", "VICTORY", "LARP"),
        ] {
            let host = detect("root", &[file]).unwrap();
            let mut env = BTreeMap::new();
            host.apply_launch_env(&mut env, root, &data, &cache, "60");
            let data_str = data.to_string_lossy().into_owned();
            assert_eq!(env.get(&format!("{prefix}_DATA_DIR")), Some(&data_str));
            assert_eq!(env.get("AMERICASM_DATA_DIR"), Some(&data_str));
            assert!(!env.contains_key(&format!("{other}_DATA_DIR")));
            assert!(env.contains_key(&format!("{prefix}_MODS_DIR")));
            assert_eq!(env.get("AMERICASM_MP").map(String::as_str), Some("1"));
            assert_eq!(env.get("LARP_MP").map(String::as_str), Some("0"));
        }
    }

    #[test]
    fn a_profile_file_describes_a_new_fork_without_a_rebuild() {
        let specs = parse_profiles(
            "# my forks\n\
             [[host]]\n\
             name = \"hashfork\"   # trailing comment\n\
             exe = [\"HashFork.exe\", \"hashfork-diag.exe\"]\n\
             env_prefix = \"hf\"\n\
             mods_dir = ['{exe_dir}\\plugins', \"{localappdata}\\\\hf\\\\mods\"]\n\
             mod_file = [\"americasm.dll\"]\n\
             future_key = \"ignored\"\n\
             [other]\n\
             exe = \"not-a-host.exe\"\n\
             [[host]]\n\
             exe = \"plain.exe\"\n\
             [[host]]\n\
             name = \"no exe, dropped\"\n\
             [[host]]\n\
             exe = \"..\\\\escape.exe\"\n",
        );
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].name, "hashfork");
        assert_eq!(specs[0].exe_names, ["hashfork.exe", "hashfork-diag.exe"]);
        assert_eq!(specs[0].env_prefix, "HF");
        assert_eq!(
            specs[0].mods_dirs,
            [r"{exe_dir}\plugins", r"{localappdata}\hf\mods"]
        );
        assert_eq!(specs[0].mod_files, [ASI_AS_DLL_FILENAME]);
        // Defaults: larp-style.
        assert_eq!(specs[1].name, "plain");
        assert_eq!(specs[1].env_prefix, "LARP");
        assert_eq!(specs[1].mods_dirs, [r"{root}\mods"]);
        assert_eq!(specs[1].mod_files, [ASI_FILENAME]);
    }

    #[test]
    fn mods_folders_that_climb_out_or_keep_a_placeholder_are_dropped() {
        let host = HostProfile {
            name: "x".to_owned(),
            exe: Path::new("root").join("x.exe"),
            env_prefix: "LARP".to_owned(),
            mods_dirs: vec![
                r"{root}\..\elsewhere".to_owned(),
                r"{unknown}\mods".to_owned(),
                r"{localappdata}\x\mods".to_owned(),
                r"{root}\mods".to_owned(),
            ],
            mod_files: vec![ASI_FILENAME.to_owned()],
            launch_args: Vec::new(),
            data_env: Vec::new(),
            extra_env: Vec::new(),
            mod_loader_known: true,
            isolation_known: true,
            source: HostSource::ProfileFile,
        };
        let root = Path::new("root");
        assert_eq!(host.mods_dirs(root, None), [root.join("mods")]);
    }

    /// A stand-in for a program file: constants back to back, as a compiler lays them out.
    fn program(prefix: &str, extra_vars: usize, no_mods: bool) -> Vec<u8> {
        let mut text = format!("settings.ini{prefix}_DATA_DIRcache.log{prefix}_CACHE_DIR");
        for i in 0..extra_vars {
            text.push_str(&format!("{prefix}_OPTION_{i}x"));
        }
        if no_mods {
            text.push_str(&format!("mods: off ({prefix}_NO_MODS=1)"));
        }
        text.push_str("PIPELINE_CACHE_DIRSOME_DATA_DIR");
        text.into_bytes()
    }

    #[test]
    fn issue35_finds_renamed_runtime_in_a_crowded_package() {
        let root = std::env::temp_dir().join(format!("am35-crowded-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        for i in 0..MAX_PROGRAMS_PER_DIR + 10 {
            fs::write(root.join(format!("{i:03}.dll")), b"library").unwrap();
        }
        let exe = root.join("z-runtime.exe");
        fs::write(&exe, program("LARP", 40, true)).unwrap();
        let detected = detect_host_in(&root, None);
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(detected.unwrap().exe, exe);
    }

    #[test]
    fn issue35_launcher_markers_cannot_outrank_the_runtime() {
        let root = std::env::temp_dir().join(format!("am35-helper-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let exe = root.join("renamed.exe");
        fs::write(root.join("fork-launcher.exe"), program("LARP", 90, true)).unwrap();
        fs::write(&exe, program("LARP", 40, true)).unwrap();
        let detected = detect_host_in(&root, None);
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(detected.unwrap().exe, exe);
    }

    #[test]
    fn issue35_invalid_prefix_does_not_claim_save_isolation() {
        for prefix in ["___", "bad name", "bad-name", ""] {
            let profile = format!("[[host]]\nexe = 'fork.exe'\nenv_prefix = '{prefix}'\n");
            let spec = &parse_profiles(&profile)[0];
            assert!(!spec.isolation_known, "prefix {prefix:?}");
            assert_eq!(spec.env_prefix, "LARP");
            let explicit = format!("{profile}data_env = 'FORK_SAVE_PATH'\n");
            assert!(parse_profiles(&explicit)[0].isolation_known);
        }
    }

    #[test]
    fn a_host_is_recognised_by_its_variables_whatever_it_is_called() {
        let larp_like = scan_host_program(&program("LARP", 40, true)).unwrap();
        assert_eq!(larp_like.env_prefix, "LARP");
        assert!(larp_like.folder_mod_loader);
        assert!(larp_like.variables >= 40);

        let renamed = scan_host_program(&program("ZEBRA9", 40, false)).unwrap();
        assert_eq!(renamed.env_prefix, "ZEBRA9");
        assert!(!renamed.folder_mod_loader);

        // No data-dir / cache-dir pair with a common prefix: not a host.
        assert_eq!(scan_host_program(b"FOO_DATA_DIR and BAR_CACHE_DIR"), None);
        assert_eq!(scan_host_program(b"plain program"), None);
    }

    #[test]
    fn a_detected_host_gets_folders_that_fit_its_mod_loader() {
        let folder = spec_from_traits(
            "Renamed.exe",
            &scan_host_program(&program("LARP", 40, true)).unwrap(),
        );
        assert_eq!(folder.name, "renamed");
        assert_eq!(folder.mods_dirs, [r"{root}\mods", r"{exe_dir}\mods"]);
        assert_eq!(folder.mod_files, [ASI_FILENAME]);

        let per_user = spec_from_traits(
            "ocean2.exe",
            &scan_host_program(&program("OCEAN", 40, false)).unwrap(),
        );
        assert_eq!(per_user.mods_dirs[0], r"{localappdata}\ocean\mods");
        assert_eq!(per_user.mod_files, [ASI_AS_DLL_FILENAME, ASI_FILENAME]);
    }

    #[test]
    fn a_profile_can_describe_a_host_that_is_not_of_the_larp_line() {
        let specs = parse_profiles(
            "[[host]]\nexe = \"other.exe\"\nlaunch_args = [\"--game\", \"{game_exe}\", \"--dir={game_dir}\"]\ndata_env = [\"OTHER_SAVE_PATH\", \"bad name\"]\n",
        );
        assert_eq!(specs[0].data_env, ["OTHER_SAVE_PATH"]);
        let host = profile(
            specs[0].clone(),
            Path::new("root").join("other.exe"),
            HostSource::ProfileFile,
        );
        let game = Path::new("games").join("game_scarlett_master.exe");
        assert_eq!(
            host.custom_launch_args(&game, Path::new("root")).unwrap(),
            [
                "--game".to_owned(),
                game.to_string_lossy().into_owned(),
                format!("--dir={}", Path::new("games").display()),
            ]
        );
        let mut env = BTreeMap::new();
        let data = Path::new("root").join("data-mp");
        host.apply_launch_env(&mut env, Path::new("root"), &data, Path::new("c"), "60");
        assert_eq!(
            env.get("OTHER_SAVE_PATH"),
            Some(&data.to_string_lossy().into_owned())
        );
        // The built-in hosts keep larp's command line.
        let larp = detect("root", &["bin/larp.exe"]).unwrap();
        assert_eq!(larp.custom_launch_args(&game, Path::new("root")), None);
    }

    #[test]
    fn vodka_reads_the_mouse_on_the_main_thread_and_a_profile_can_add_variables() {
        let root = Path::new("root");
        let data = root.join("data-mp");
        let env_of = |host: &HostProfile| {
            let mut env = BTreeMap::new();
            host.apply_launch_env(&mut env, root, &data, &root.join("cache"), "60");
            host.apply_extra_env(&mut env);
            env
        };
        let raw_thread = "LARP_MOUSE_RAW_THREAD";
        let vodka = env_of(&detect("root", &["vodka.exe"]).unwrap());
        assert_eq!(vodka.get(raw_thread).map(String::as_str), Some("0"));
        let vodka_in_bin = env_of(&detect("root", &["bin/vodka.exe"]).unwrap());
        assert_eq!(vodka_in_bin.get(raw_thread).map(String::as_str), Some("0"));
        // Hosts other than VODKA are left alone.
        for file in ["bin/larp.exe", "victory.exe"] {
            assert!(!env_of(&detect("root", &[file]).unwrap()).contains_key(raw_thread));
        }

        let specs = parse_profiles(
            "[[host]]\nexe = \"fork.exe\"\ndata_env = [\"FORK_SAVE\"]\nextra_env = [\"FORK_A=1\", \"FORK_B=two words\", \"FORK_EMPTY=\", \
             \"no equals\", \"bad name=1\", \"=nokey\", \"AMERICASM_MP=0\", \"cta_mp=0\", \"FORK_C=\u{7}\", \
             \"larp_data_dir=C:\\sp\", \"FORK_SERIES_S=1\", \"localappdata=C:\\x\", \"APPDATA=C:\\x\", \
             \"fork_save=C:\\sp\", \"fork_mp=0\"]\n\
             [[host]]\nexe = \"plain.exe\"\n",
        );
        assert_eq!(
            specs[0].extra_env,
            ["FORK_A=1", "FORK_B=two words", "FORK_EMPTY="]
        );
        assert!(specs[1].extra_env.is_empty());
        let fork = profile(
            specs[0].clone(),
            root.join("fork.exe"),
            HostSource::ProfileFile,
        );
        let env = env_of(&fork);
        assert_eq!(env.get("FORK_A").map(String::as_str), Some("1"));
        assert_eq!(env.get("FORK_B").map(String::as_str), Some("two words"));
        assert_eq!(env.get("FORK_EMPTY").map(String::as_str), Some(""));
        // Extra variables add, they never replace what the launch already sets.
        let mut overriding = specs[0].clone();
        let data_key = format!("{}_DATA_DIR", overriding.env_prefix);
        overriding.extra_env = vec![
            format!(r"{data_key}=C:\sp\data"),
            r"americasm_data_dir=C:\sp\data".to_owned(),
        ];
        let env_over = env_of(&profile(
            overriding,
            root.join("fork.exe"),
            HostSource::ProfileFile,
        ));
        assert_eq!(env_over.get(&data_key), env.get(&data_key));
        assert!(env_over.contains_key(&data_key));
        assert!(!env_over.contains_key("americasm_data_dir"));
        // The variables the isolation depends on were not touched.
        assert_eq!(env.get("AMERICASM_MP").map(String::as_str), Some("1"));
        assert_eq!(env.get("CTA_MP").map(String::as_str), Some("1"));
        assert!(
            !env_of(&profile(
                specs[1].clone(),
                root.join("plain.exe"),
                HostSource::ProfileFile
            ))
            .contains_key("FORK_A")
        );
    }

    #[test]
    fn the_import_table_of_a_program_is_read_and_a_stand_in_name_chosen() {
        // This test program is itself a 64-bit Windows program that imports kernel32.
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            let me = std::fs::read(std::env::current_exe().unwrap()).unwrap();
            let imports = imported_libraries(&me);
            assert!(imports.iter().any(|i| i == "kernel32.dll"), "{imports:?}");
        }
        assert!(imported_libraries(b"MZ but not a program").is_empty());
        assert!(imported_libraries(&[]).is_empty());

        let libs = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            choose_proxy_name(&libs(&["kernel32.dll", "version.dll", "xinput1_4.dll"])),
            Some("xinput1_4.dll")
        );
        assert_eq!(
            choose_proxy_name(&libs(&["version.dll"])),
            Some("version.dll")
        );
        assert_eq!(
            choose_proxy_name(&libs(&["kernel32.dll", "dxgi.dll"])),
            None
        );
        assert!(is_own_proxy(b"..AMERICASM-LOAD-PROXY-V1.."));
        assert!(!is_own_proxy(b"some other library"));
    }

    #[test]
    fn a_host_with_an_unknown_save_variable_gets_its_per_user_folders_moved() {
        let root = Path::new("root");
        let data = root.join("data-mp");
        let env_of = |text: &str| {
            let spec = parse_profiles(text).remove(0);
            let host = profile(spec, root.join("h.exe"), HostSource::ProfileFile);
            let mut env = BTreeMap::new();
            host.apply_launch_env(&mut env, root, &data, &root.join("cache"), "60");
            (host, env)
        };
        // Nothing said about saves: per-user folders move under data-mp.
        let (host, env) = env_of("[[host]]\nexe = \"h.exe\"\nload = \"proxy\"\n");
        assert!(!host.isolation_known && !host.mod_loader_known);
        let local = data.join(HOST_APPDATA_SUBDIR).join("Local");
        assert_eq!(
            env.get("LOCALAPPDATA"),
            Some(&local.to_string_lossy().into_owned())
        );
        assert!(env.contains_key("APPDATA"));
        // The profile names the variable: the user's own folders are left alone.
        let (host, env) = env_of("[[host]]\nexe = \"h.exe\"\ndata_env = \"H_SAVES\"\n");
        assert!(host.isolation_known && host.mod_loader_known);
        assert!(!env.contains_key("LOCALAPPDATA"));
        // Built-in hosts are known on both counts (except clean-room Ravana, which has no built-in
        // mod loader and therefore uses the proxy path while keeping RAVANA_SAVES isolation).
        let larp = detect("root", &["bin/larp.exe"]).unwrap();
        assert!(larp.isolation_known && larp.mod_loader_known);
        assert!(is_helper_program("Game-Launcher.exe"));
        assert!(is_helper_program("AmericasM-Setup.exe"));
        assert!(!is_helper_program("otherhost.exe"));
    }

    #[test]
    fn two_letter_prefixes_and_host_name_mod_loaders_are_detected() {
        // VI-AIO (`VI-SP.exe`) uses a two-letter `VI_` prefix alongside `VI_NO_MODS`.
        let vi = scan_host_program(&program("VI", 40, true)).unwrap();
        assert_eq!(vi.env_prefix, "VI");
        assert!(vi.folder_mod_loader);

        // Kestrel Next (`kestrel-next.exe`) keeps working via `KN_` + `KN_NO_MODS`.
        let kn = scan_host_program(&program("KN", 40, true)).unwrap();
        assert_eq!(kn.env_prefix, "KN");
        assert!(kn.folder_mod_loader);

        // Unrelated two-letter prefix without a folder mod-loader marker is still rejected.
        assert_eq!(scan_host_program(&program("XY", 40, false)), None);

        // Two longer prefixes sharing a two-letter tail (e.g. `GODFATHER` + `SHADER` -> `ER`,
        // `PALMLINE` + `ENGINE` -> `NE`, `VIGILANTE` + `STATE` -> `TE`) must NEVER hijack
        // save isolation to the two-letter tail even with many matching `*ER_` strings or a
        // standalone `ER_CACHE_DIR`.
        for (fork, decoy_cache, extra_decoy) in [
            ("GODFATHER", "SHADER_CACHE_DIR", "RENDER_MODE BUFFER_SIZE DRIVER_VER"),
            ("PALMLINE", "ENGINE_CACHE_DIR", "PIPELINE_MODE SCENE_OPT"),
            ("VIGILANTE", "STATE_CACHE_DIR", "UPDATE_MODE WRITE_MASK"),
        ] {
            let mut bytes = program(fork, 30, true);
            bytes.extend_from_slice(format!(" {decoy_cache} ").as_bytes());
            for _ in 0..20 {
                bytes.extend_from_slice(format!(" {extra_decoy} ").as_bytes());
            }
            let traits = scan_host_program(&bytes).unwrap();
            assert_eq!(traits.env_prefix, fork, "tail hijacked {fork}");
            assert!(traits.folder_mod_loader);
        }

        // Even with a standalone `ER_CACHE_DIR` beside `GODFATHER_DATA_DIR` and
        // `GODFATHER_NO_MODS`, `ER_NO_MODS` must not match inside `GODFATHER_NO_MODS`.
        let mut bounded = program("GODFATHER", 30, true);
        bounded.extend_from_slice(b" ER_CACHE_DIR ");
        for _ in 0..40 {
            bounded.extend_from_slice(b" RENDER_MODE SHADER_OPT ");
        }
        let bounded_traits = scan_host_program(&bounded).unwrap();
        assert_eq!(bounded_traits.env_prefix, "GODFATHER");

        // Delphinium (`delphinium.exe`) has `DELPHINIUM_HOST_NAME` in `mods.rs` without `NO_MODS`.
        let mut delph_bytes = program("DELPHINIUM", 40, false);
        delph_bytes.extend_from_slice(b"DELPHINIUM_HOST_NAME");
        let delph = scan_host_program(&delph_bytes).unwrap();
        assert_eq!(delph.env_prefix, "DELPHINIUM");
        assert!(delph.folder_mod_loader);
        let spec = spec_from_traits("delphinium.exe", &delph);
        assert!(spec.mod_loader_known);
        assert_eq!(spec.mod_files, [ASI_FILENAME]);
    }

    #[test]
    fn hyperport_and_ravana_builtins_configure_isolation_and_quirks() {
        let root = Path::new("root");
        let data = root.join("data-mp");
        let cache = root.join("cache");
        let game = Path::new("games").join("game_scarlett_master.exe");

        let hyperport = detect("root", &["bin/hyperport.exe"]).unwrap();
        assert_eq!(hyperport.name, "hyperport");
        assert_eq!(hyperport.env_prefix, "HYPERPORT");
        assert!(hyperport.mod_loader_known && hyperport.isolation_known);
        let mut hp_env = BTreeMap::new();
        hyperport.apply_launch_env(&mut hp_env, root, &data, &cache, "60");
        hyperport.apply_extra_env(&mut hp_env);
        assert_eq!(
            hp_env.get("HYPERPORT_DATA_DIR"),
            Some(&data.to_string_lossy().into_owned())
        );
        assert_eq!(
            hp_env.get("HYPERPORT_CACHE_DIR"),
            Some(&cache.to_string_lossy().into_owned())
        );
        assert_eq!(
            hp_env.get("HYPERPORT_MODS_DIR"),
            Some(&root.join(MODS_SUBDIR).to_string_lossy().into_owned())
        );
        assert_eq!(
            hp_env.get("LARP_MOUSE_RAW_THREAD").map(String::as_str),
            Some("0")
        );
        assert!(!hp_env.contains_key("HYPERPORT_DS_TRIGGERS"));
        assert!(!hp_env.contains_key("LARP_DS_TRIGGERS"));

        let ravana = detect("root", &["ravana.exe"]).unwrap();
        assert_eq!(ravana.name, "ravana");
        assert_eq!(ravana.env_prefix, "RAVANA");
        assert!(!ravana.mod_loader_known);
        assert!(ravana.isolation_known);
        assert_eq!(
            ravana.custom_launch_args(&game, root).unwrap(),
            ["run", "--plain", "--game-dir", "games"]
        );
        let mut rv_env = BTreeMap::new();
        ravana.apply_launch_env(&mut rv_env, root, &data, &cache, "60");
        assert_eq!(
            rv_env.get("RAVANA_SAVES"),
            Some(&data.to_string_lossy().into_owned())
        );
        assert!(!rv_env.contains_key("LOCALAPPDATA"));
        assert!(!rv_env.contains_key("APPDATA"));
    }

    #[test]
    fn detect_host_skips_game_title_exe_and_copes_with_large_binaries() {
        let dir = std::env::temp_dir().join(format!(
            "americasm_large_game_exe_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // The title executable (`game_scarlett_master.exe`, about 120 MB in a real install) is
        // never scanned: nothing in it can make it a host runtime. Here it holds everything a
        // host runtime holds, so detection opening and scanning it would report it as one. That
        // is checked by what is returned, never by how long it took.
        let game_exe = dir.join(crate::game_dir::GAME_EXE_FILENAME);
        fs::write(&game_exe, program("LARP", 40, true)).unwrap();
        let found = detect_host_in(&dir, None);
        assert!(
            found.is_none(),
            "game_scarlett_master.exe must never be misclassified as a host runtime; got {found:?}"
        );
        // The same bytes under any other name ARE a host: the content above would have been
        // found had the title executable been scanned.
        let runtime = dir.join("custom-runtime.exe");
        fs::write(&runtime, program("LARP", 40, true)).unwrap();
        assert_eq!(
            detect_host_in(&dir, None).map(|h| h.exe),
            Some(runtime.clone()),
            "the tripwire content is a detectable host, so skipping the title exe is what kept it out"
        );
        fs::remove_file(&runtime).unwrap();

        // A large `.exe` holding nothing of a host is read through and reported as no host.
        let unknown_exe = dir.join("other_big_app.exe");
        let f2 = fs::File::create(&unknown_exe).unwrap();
        f2.set_len(16 * 1024 * 1024).unwrap();
        drop(f2);
        let found_unknown = detect_host_in(&dir, None);
        let _ = fs::remove_dir_all(&dir);

        assert!(found_unknown.is_none());

        // Alignment boundary checks for SWAR `find` across all 0..16 byte offsets.
        for offset in 0..16 {
            let mut buf = vec![b'x'; 48];
            let needle = b"LARP_DATA_DIR";
            buf[offset..offset + needle.len()].copy_from_slice(needle);
            assert_eq!(find(&buf, needle), Some(offset));
        }
        assert_eq!(find(b"short", b"longer_needle"), None);
        assert_eq!(find(b"abc", b"c"), Some(2));
    }
}
