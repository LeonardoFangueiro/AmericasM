//! Static and manifest-level resource conflict detector (F15).
//!
//! Scans one or more AmericasM resource folders (`resource.toml` plus Lua/JS scripts) and detects:
//! - conflicting resource names (exact and case-insensitive collisions across folders/categories)
//! - circular dependency chains (full multi-cycle discovery with exact `resource.toml:line`)
//! - dependency version conflicts (missing deps, mismatched installed semver, and mutually
//!   incompatible cross-resource semver ranges)
//! - duplicate commands (`RegisterCommand`, `Compat.RegisterCommand`, `ESX.RegisterCommand`,
//!   `QBCore.Commands.Add`)
//! - conflicting keybinds (`RegisterKeyMapping` keybind collisions and duplicate bound commands)
//! - exclusive callback collisions (`RegisterServerCallback`, `lib.callback.register`,
//!   `ESX.RegisterServerCallback`, `QBCore.Functions.CreateCallback`, `Compat.Callback.register`)
//! - missing exports (`exports["res"]:Fn(...)` / `exports.res.Fn(...)` against declared `[exports]`
//!   and static `exports("Fn", ...)` registrations)
//! - NUI registration conflicts (multiple `[nui].loadscreen`, exclusive `loading`/`chat` layers,
//!   and duplicate `RegisterNUICallback` / `RegisterNuiCallback` endpoints inside a resource)
//!
//! Explicitly distinguishes legitimate multi-resource pub/sub event listeners (`AddEventHandler`,
//! `RegisterNetEvent`, `RegisterServerEvent`) from conflicts, and flags dynamically constructed
//! exclusive registrations as `UNKNOWN` rather than silently ignoring them or emitting false
//! positives.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use crate::ResourceError;
use crate::manifest::{
    NuiLayer, ResourceManifest, Semver, SemverComparator, SemverOp, SemverReq, parse_resource_toml,
    resolve_confined_path,
};

/// Schema version emitted by [`ConflictReport::to_json`].
pub const CONFLICT_REPORT_SCHEMA_VERSION: u32 = 1;

/// Maximum script file size scanned statically (4 MiB). Larger files are flagged as `UNKNOWN`.
pub const MAX_SCANNED_SCRIPT_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum tokens scanned per script file to keep analysis strictly bounded.
const MAX_TOKENS_PER_FILE: usize = 250_000;

/// Maximum directory nesting depth when scanning `[category]` resource folders.
const MAX_CATEGORY_DEPTH: usize = 4;

/// Execution side of a script or manifest entry.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum ConflictSide {
    Manifest,
    Shared,
    Server,
    Client,
}

impl ConflictSide {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manifest => "manifest",
            Self::Shared => "shared",
            Self::Server => "server",
            Self::Client => "client",
        }
    }

    /// Returns `true` when two sides can execute in the same runtime namespace.
    pub const fn overlaps(self, other: Self) -> bool {
        matches!(
            (self, other),
            (Self::Shared, _)
                | (_, Self::Shared)
                | (Self::Server, Self::Server)
                | (Self::Client, Self::Client)
                | (Self::Manifest, Self::Manifest)
        )
    }
}

impl fmt::Display for ConflictSide {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Severity / certainty level of a conflict diagnostic.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum ConflictSeverity {
    /// Confirmed conflict or broken reference that fails CI by default.
    Error,
    /// Potential conflict or hygiene concern.
    Warning,
    /// Registration or call could not be statically resolved (flagged as `UNKNOWN`).
    Unknown,
    /// Informational note (e.g. legitimate shared event listeners across resources).
    Info,
}

impl ConflictSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warning => "WARNING",
            Self::Unknown => "UNKNOWN",
            Self::Info => "INFO",
        }
    }
}

impl fmt::Display for ConflictSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Category of conflict or static analysis finding.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum ConflictKind {
    ConflictingResourceName,
    CircularDependency,
    DependencyVersionConflict,
    DuplicateCommand,
    ConflictingKeybind,
    ExclusiveCallbackCollision,
    MissingExport,
    NuiRegistrationConflict,
    UnresolvedDynamicRegistration,
    SharedEventListener,
}

impl ConflictKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ConflictingResourceName => "conflicting_resource_name",
            Self::CircularDependency => "circular_dependency",
            Self::DependencyVersionConflict => "dependency_version_conflict",
            Self::DuplicateCommand => "duplicate_command",
            Self::ConflictingKeybind => "conflicting_keybind",
            Self::ExclusiveCallbackCollision => "exclusive_callback_collision",
            Self::MissingExport => "missing_export",
            Self::NuiRegistrationConflict => "nui_registration_conflict",
            Self::UnresolvedDynamicRegistration => "unresolved_dynamic_registration",
            Self::SharedEventListener => "shared_event_listener",
        }
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::ConflictingResourceName => "AM-CONF-001",
            Self::CircularDependency => "AM-CONF-002",
            Self::DependencyVersionConflict => "AM-CONF-003",
            Self::DuplicateCommand => "AM-CONF-004",
            Self::ConflictingKeybind => "AM-CONF-005",
            Self::ExclusiveCallbackCollision => "AM-CONF-006",
            Self::MissingExport => "AM-CONF-007",
            Self::NuiRegistrationConflict => "AM-CONF-008",
            Self::UnresolvedDynamicRegistration => "AM-CONF-UNK",
            Self::SharedEventListener => "AM-INFO-EVT",
        }
    }
}

impl fmt::Display for ConflictKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Owning resource and exact `file:line` source location for a diagnostic participant.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct ConflictOwner {
    pub resource: String,
    pub file: String,
    pub line: usize,
    pub side: ConflictSide,
    pub detail: String,
}

impl ConflictOwner {
    pub fn location_string(&self) -> String {
        format!("{}/{}:{}", self.resource, self.file, self.line)
    }
}

/// Single actionable diagnostic emitted by the conflict detector.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConflictDiagnostic {
    pub kind: ConflictKind,
    pub severity: ConflictSeverity,
    pub code: String,
    pub identifier: String,
    pub message: String,
    pub remediation: String,
    pub owners: Vec<ConflictOwner>,
}

/// Summary of a legitimate shared event listened to by multiple resources.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SharedEventSummary {
    pub event_name: String,
    pub side: ConflictSide,
    pub owners: Vec<ConflictOwner>,
}

/// Deterministic exit code for CI integration.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ConflictExitCode {
    /// Zero errors (and within strictness policy).
    Clean = 0,
    /// CLI usage or filesystem I/O failure.
    OperationalError = 1,
    /// One or more confirmed conflicts (`ERROR`) detected.
    ConflictsDetected = 2,
    /// Zero confirmed conflicts, but warnings or `UNKNOWN` findings failed strict policy.
    StrictPolicyFailed = 3,
}

impl ConflictExitCode {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Complete machine- and human-readable conflict analysis report.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ConflictReport {
    pub schema_version: u32,
    pub resources_scanned: usize,
    pub scripts_scanned: usize,
    pub diagnostics: Vec<ConflictDiagnostic>,
    pub shared_events: Vec<SharedEventSummary>,
}

impl ConflictReport {
    pub fn new() -> Self {
        Self {
            schema_version: CONFLICT_REPORT_SCHEMA_VERSION,
            resources_scanned: 0,
            scripts_scanned: 0,
            diagnostics: Vec::new(),
            shared_events: Vec::new(),
        }
    }

    pub fn error_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == ConflictSeverity::Error)
            .count()
    }

    pub fn warning_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == ConflictSeverity::Warning)
            .count()
    }

    pub fn unknown_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == ConflictSeverity::Unknown)
            .count()
    }

    pub fn info_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == ConflictSeverity::Info)
            .count()
    }

    pub fn has_conflicts(&self) -> bool {
        self.error_count() > 0
    }

    pub fn exit_code(&self, strict_unknown: bool, fail_on_warnings: bool) -> ConflictExitCode {
        if self.error_count() > 0 {
            ConflictExitCode::ConflictsDetected
        } else if (strict_unknown && self.unknown_count() > 0)
            || (fail_on_warnings && self.warning_count() > 0)
        {
            ConflictExitCode::StrictPolicyFailed
        } else {
            ConflictExitCode::Clean
        }
    }

    /// Formats a concise, actionable human-readable report.
    pub fn format_human(&self, include_shared_events: bool) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "Conflict scan: {} resource(s), {} script(s) | errors={} warnings={} unknown={} shared_events={}\n",
            self.resources_scanned,
            self.scripts_scanned,
            self.error_count(),
            self.warning_count(),
            self.unknown_count(),
            self.shared_events.len()
        ));

        for diag in &self.diagnostics {
            if diag.severity == ConflictSeverity::Info && !include_shared_events {
                continue;
            }
            out.push_str(&format!(
                "[{}] {} ({}) {}: {}\n",
                diag.severity.as_str(),
                diag.code,
                diag.kind.as_str(),
                diag.identifier,
                diag.message
            ));
            for owner in &diag.owners {
                out.push_str(&format!(
                    "    at {} [{}] — {}\n",
                    owner.location_string(),
                    owner.side.as_str(),
                    owner.detail
                ));
            }
            if !diag.remediation.is_empty() {
                out.push_str(&format!("    fix: {}\n", diag.remediation));
            }
        }

        if include_shared_events && !self.shared_events.is_empty() {
            out.push_str("Legitimate shared event listeners (not conflicts):\n");
            for ev in &self.shared_events {
                let locs: Vec<String> = ev.owners.iter().map(|o| o.location_string()).collect();
                out.push_str(&format!(
                    "  [INFO] {} [{}]: {}\n",
                    ev.event_name,
                    ev.side.as_str(),
                    locs.join(", ")
                ));
            }
        }

        out
    }

    /// Serializes the report to deterministic, properly escaped JSON (zero serde dependency).
    pub fn to_json(&self) -> String {
        let mut s = String::with_capacity(1024);
        s.push('{');
        s.push_str(&format!("\"schema_version\":{},", self.schema_version));
        s.push_str(&format!("\"resources_scanned\":{},", self.resources_scanned));
        s.push_str(&format!("\"scripts_scanned\":{},", self.scripts_scanned));
        s.push_str("\"summary\":{");
        s.push_str(&format!("\"errors\":{},", self.error_count()));
        s.push_str(&format!("\"warnings\":{},", self.warning_count()));
        s.push_str(&format!("\"unknown\":{},", self.unknown_count()));
        s.push_str(&format!("\"info\":{},", self.info_count()));
        s.push_str(&format!("\"shared_events\":{}", self.shared_events.len()));
        s.push_str("},\"diagnostics\":[");
        for (i, d) in self.diagnostics.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push('{');
            push_json_kv(&mut s, "code", &d.code, true);
            push_json_kv(&mut s, "kind", d.kind.as_str(), true);
            push_json_kv(&mut s, "severity", d.severity.as_str(), true);
            push_json_kv(&mut s, "identifier", &d.identifier, true);
            push_json_kv(&mut s, "message", &d.message, true);
            push_json_kv(&mut s, "remediation", &d.remediation, true);
            s.push_str("\"owners\":[");
            for (j, o) in d.owners.iter().enumerate() {
                if j > 0 {
                    s.push(',');
                }
                push_owner_json(&mut s, o);
            }
            s.push_str("]}");
        }
        s.push_str("],\"shared_events\":[");
        for (i, ev) in self.shared_events.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push('{');
            push_json_kv(&mut s, "event_name", &ev.event_name, true);
            push_json_kv(&mut s, "side", ev.side.as_str(), true);
            s.push_str("\"owners\":[");
            for (j, o) in ev.owners.iter().enumerate() {
                if j > 0 {
                    s.push(',');
                }
                push_owner_json(&mut s, o);
            }
            s.push_str("]}");
        }
        s.push_str("]}");
        s
    }
}

fn push_owner_json(out: &mut String, o: &ConflictOwner) {
    out.push('{');
    push_json_kv(out, "resource", &o.resource, true);
    push_json_kv(out, "file", &o.file, true);
    out.push_str(&format!("\"line\":{},", o.line));
    push_json_kv(out, "side", o.side.as_str(), true);
    push_json_kv(out, "detail", &o.detail, false);
    out.push('}');
}

fn push_json_kv(out: &mut String, key: &str, val: &str, trailing_comma: bool) {
    out.push('"');
    escape_json_str(out, key);
    out.push_str("\":\"");
    escape_json_str(out, val);
    out.push('"');
    if trailing_comma {
        out.push(',');
    }
}

fn escape_json_str(out: &mut String, input: &str) {
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
}

/// Configuration for [`detect_conflicts_in_dirs`].
#[derive(Clone, Debug, Default)]
pub struct ConflictDetectorConfig {
    /// Optional sibling resource directories used to resolve dependencies & exports
    /// when analyzing a single resource or subset.
    pub extra_pool_dirs: Vec<PathBuf>,
}

/// Scans a single resource directory or a collection directory (supporting `[category]` folders)
/// and returns a full [`ConflictReport`].
pub fn detect_conflicts_in_path(
    target: &Path,
    extra_resources_dir: Option<&Path>,
) -> Result<ConflictReport, String> {
    if !target.exists() {
        return Err(format!("path does not exist: {}", target.display()));
    }
    let target_dirs = collect_resource_dirs(target)?;
    if target_dirs.is_empty() {
        return Err(format!(
            "no resource.toml found in {} or its subdirectories",
            target.display()
        ));
    }

    let mut cfg = ConflictDetectorConfig::default();
    if let Some(extra) = extra_resources_dir {
        cfg.extra_pool_dirs.extend(collect_resource_dirs(extra)?);
    }
    if target.join("resource.toml").is_file()
        && let Some(parent) = target.parent()
    {
        // A bare relative target such as "shop" has an empty parent path.
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        cfg.extra_pool_dirs.extend(collect_resource_dirs(parent)?);
    }

    detect_conflicts_in_dirs(&target_dirs, &cfg)
}

/// Scans explicit target resource directories (plus optional extra pool directories for
/// dependency/export resolution) and returns a deterministic [`ConflictReport`].
pub fn detect_conflicts_in_dirs(
    target_dirs: &[PathBuf],
    config: &ConflictDetectorConfig,
) -> Result<ConflictReport, String> {
    let mut report = ConflictReport::new();

    // Canonicalize target set so we know which resources are primary targets vs context pool.
    let target_canon: BTreeSet<PathBuf> = target_dirs
        .iter()
        .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()))
        .collect();

    // Load all candidate directories (targets first, then pool extras deduplicated by canonical path).
    let mut seen_paths: BTreeSet<PathBuf> = BTreeSet::new();
    let mut ordered_dirs: Vec<(PathBuf, bool)> = Vec::new();
    for dir in target_dirs {
        let canon = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        if seen_paths.insert(canon) {
            ordered_dirs.push((dir.clone(), true));
        }
    }
    for dir in &config.extra_pool_dirs {
        let canon = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        let is_target = target_canon.contains(&canon);
        if seen_paths.insert(canon) {
            ordered_dirs.push((dir.clone(), is_target));
        }
    }

    let mut loaded: Vec<LoadedResource> = Vec::new();
    for (dir, is_target) in ordered_dirs {
        let manifest_path = match resolve_confined_path(&dir, "resource.toml") {
            Ok((_, path)) => path,
            Err(err) if is_target => return Err(format!("{}: {err}", dir.display())),
            Err(_) => continue,
        };
        let raw_manifest = match fs::read_to_string(&manifest_path) {
            Ok(text) => text,
            Err(err) if is_target => {
                return Err(format!("cannot read {}: {err}", manifest_path.display()));
            }
            Err(_) => continue,
        };
        let manifest = match parse_resource_toml(&raw_manifest) {
            Ok(m) => m,
            Err(err) => {
                if is_target {
                    let folder = dir
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("unknown")
                        .to_owned();
                    report.diagnostics.push(ConflictDiagnostic {
                        kind: ConflictKind::UnresolvedDynamicRegistration,
                        severity: ConflictSeverity::Unknown,
                        code: ConflictKind::UnresolvedDynamicRegistration.code().to_owned(),
                        identifier: format!("{folder}/resource.toml"),
                        message: format!(
                            "UNKNOWN: failed to parse resource.toml for '{folder}' ({err}); skipping script scan"
                        ),
                        remediation:
                            "Fix manifest errors reported by `americasm-cli validate` and re-run conflict detection."
                                .to_owned(),
                        owners: vec![ConflictOwner {
                            resource: folder,
                            file: "resource.toml".to_owned(),
                            line: 1,
                            side: ConflictSide::Manifest,
                            detail: err.to_string(),
                        }],
                    });
                }
                continue;
            }
        };
        if is_target {
            report.resources_scanned += 1;
        }
        let runtime_lang = detect_script_lang(&raw_manifest);
        loaded.push(LoadedResource {
            name: manifest.resource.name.clone(),
            root_dir: dir,
            raw_manifest,
            manifest,
            runtime_lang,
            is_target,
        });
    }

    // 1. Conflicting resource names (exact + case-insensitive) among loaded resources.
    check_conflicting_resource_names(&loaded, &mut report);

    // Build lookup by canonical resource name (first target wins if duplicates exist, duplicates already reported).
    let mut by_name: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, res) in loaded.iter().enumerate() {
        by_name.entry(res.name.clone()).or_insert(idx);
    }

    // 2. Circular dependency detection across all target resources (+ reachable closure).
    check_circular_dependencies(&loaded, &by_name, &mut report);

    // 3. Dependency version conflicts (missing deps, installed mismatch, cross-resource semver range conflicts).
    check_dependency_version_conflicts(&loaded, &by_name, &mut report);

    // 4. NUI manifest registration conflicts (duplicate loadscreen, exclusive layers).
    check_nui_manifest_conflicts(&loaded, &mut report);

    // 5. Static script scan for commands, keybinds, callbacks, exports, and shared event listeners.
    let mut facts = CollectedScriptFacts::default();

    // Seed declared [exports] from every loaded resource (targets + pool) so cross-resource
    // export calls against pool dependencies resolve accurately.
    for res in &loaded {
        for exp in &res.manifest.exports.server {
            facts
                .declared_exports
                .entry(res.name.clone())
                .or_default()
                .insert((exp.name.clone(), ConflictSide::Server));
        }
        for exp in &res.manifest.exports.client {
            facts
                .declared_exports
                .entry(res.name.clone())
                .or_default()
                .insert((exp.name.clone(), ConflictSide::Client));
        }
    }

    for res in &loaded {
        scan_resource_scripts(res, &mut facts, &mut report)?;
    }

    // 6. Evaluate script-level conflicts (only reporting findings that involve at least one target resource).
    let target_names: BTreeSet<String> = loaded
        .iter()
        .filter(|r| r.is_target)
        .map(|r| r.name.clone())
        .collect();

    check_duplicate_commands(&facts, &target_names, &mut report);
    check_conflicting_keybinds(&facts, &target_names, &mut report);
    check_exclusive_callbacks(&facts, &target_names, &mut report);
    check_nui_callback_collisions(&facts, &target_names, &mut report);
    check_missing_exports(&loaded, &by_name, &facts, &target_names, &mut report);
    collect_shared_event_listeners(&facts, &target_names, &mut report);

    // Sort diagnostics deterministically for stable CI output and snapshots.
    report.diagnostics.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.identifier.cmp(&b.identifier))
            .then_with(|| a.owners.cmp(&b.owners))
    });
    report.shared_events.sort_by(|a, b| {
        a.event_name
            .cmp(&b.event_name)
            .then_with(|| a.side.cmp(&b.side))
    });

    Ok(report)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum ScriptLang {
    Lua,
    Js,
    Wasm,
}

struct LoadedResource {
    name: String,
    root_dir: PathBuf,
    raw_manifest: String,
    manifest: ResourceManifest,
    runtime_lang: ScriptLang,
    is_target: bool,
}

fn detect_script_lang(raw_manifest: &str) -> ScriptLang {
    let mut in_resource = false;
    for raw in raw_manifest.trim_start_matches('\u{FEFF}').lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_resource = line[1..line.len() - 1]
                .trim()
                .eq_ignore_ascii_case("resource");
            continue;
        }
        if in_resource
            && let Some((k, v)) = line.split_once('=')
            && k.trim().eq_ignore_ascii_case("runtime")
        {
            return match v
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .to_ascii_lowercase()
                .as_str()
            {
                "js" | "javascript" => ScriptLang::Js,
                "wasm" | "webassembly" => ScriptLang::Wasm,
                _ => ScriptLang::Lua,
            };
        }
    }
    ScriptLang::Lua
}

fn is_category_dir(name: &str) -> bool {
    name.starts_with('[') && name.ends_with(']') && name.len() > 2
}

fn collect_resource_dirs(root: &Path) -> Result<Vec<PathBuf>, String> {
    if root.join("resource.toml").is_file() {
        return Ok(vec![root.to_path_buf()]);
    }
    if !root.is_dir() {
        return Err(format!("expected directory path, got {}", root.display()));
    }
    let mut out = Vec::new();
    collect_resource_dirs_recursive(root, 0, &mut out)?;
    out.sort();
    Ok(out)
}

fn collect_resource_dirs_recursive(
    dir: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory {}: {e}", dir.display()))?;
    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    children.sort();
    for path in children {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        if path.join("resource.toml").is_file() {
            out.push(path);
            continue;
        }
        if depth < MAX_CATEGORY_DEPTH
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
            && is_category_dir(name)
        {
            collect_resource_dirs_recursive(&path, depth + 1, out)?;
        }
    }
    Ok(())
}

/// Finds the 1-based line number of `key` inside `[section]` of a `resource.toml` file.
fn find_manifest_line(raw: &str, target_section: &str, key_needle: &str) -> usize {
    find_manifest_line_any(raw, &[target_section], key_needle)
}

/// Finds the 1-based line number of `key` inside any of `target_sections` of a `resource.toml` file.
fn find_manifest_line_any(raw: &str, target_sections: &[&str], key_needle: &str) -> usize {
    let mut section = String::new();
    let mut fallback_line = 1usize;
    for (idx, line) in raw.trim_start_matches('\u{FEFF}').lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.split('#').next().unwrap_or("").trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = trimmed[1..trimmed.len() - 1].trim().to_ascii_lowercase();
            if target_sections.contains(&section.as_str()) && fallback_line == 1 {
                fallback_line = line_no;
            }
            continue;
        }
        if target_sections.contains(&section.as_str())
            && let Some((k, _)) = trimmed.split_once('=')
            && k.trim().eq_ignore_ascii_case(key_needle)
        {
            return line_no;
        }
    }
    fallback_line
}

/// Finds the 1-based line number of a specific dependency string inside `resource.toml`.
fn find_dependency_line(raw: &str, dep_name: &str) -> usize {
    let mut in_resource = false;
    let mut deps_line = find_manifest_line(raw, "resource", "dependencies");
    for (idx, line) in raw.trim_start_matches('\u{FEFF}').lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.split('#').next().unwrap_or("").trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_resource = trimmed[1..trimmed.len() - 1]
                .trim()
                .eq_ignore_ascii_case("resource");
            continue;
        }
        if in_resource {
            if let Some((k, _)) = trimmed.split_once('=')
                && k.trim().eq_ignore_ascii_case("dependencies")
            {
                deps_line = line_no;
            }
            if line_no >= deps_line && trimmed.contains(dep_name) {
                return line_no;
            }
        }
    }
    deps_line
}

// ---------------------------------------------------------------------------
// 1. Conflicting resource names
// ---------------------------------------------------------------------------

fn check_conflicting_resource_names(loaded: &[LoadedResource], report: &mut ConflictReport) {
    let mut by_lower: BTreeMap<String, Vec<&LoadedResource>> = BTreeMap::new();
    for res in loaded {
        by_lower
            .entry(res.name.to_ascii_lowercase())
            .or_default()
            .push(res);
    }

    for (lower_name, group) in by_lower {
        if group.len() < 2 || !group.iter().any(|r| r.is_target) {
            continue;
        }
        let exact_same = group.iter().all(|r| r.name == group[0].name);
        let owners: Vec<ConflictOwner> = group
            .iter()
            .map(|r| {
                let line = find_manifest_line(&r.raw_manifest, "resource", "name");
                let dir_label = r
                    .root_dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&r.name);
                ConflictOwner {
                    resource: r.name.clone(),
                    file: format!("{}/resource.toml", dir_label),
                    line,
                    side: ConflictSide::Manifest,
                    detail: format!(
                        "name = \"{}\" in {}",
                        r.name,
                        r.root_dir.display().to_string().replace('\\', "/")
                    ),
                }
            })
            .collect();

        let message = if exact_same {
            format!(
                "resource name '{}' is declared by {} separate directories",
                group[0].name,
                group.len()
            )
        } else {
            let distinct: Vec<&str> = group.iter().map(|r| r.name.as_str()).collect();
            format!(
                "case-insensitive resource name collision for '{}' ({})",
                lower_name,
                distinct.join(", ")
            )
        };

        report.diagnostics.push(ConflictDiagnostic {
            kind: ConflictKind::ConflictingResourceName,
            severity: ConflictSeverity::Error,
            code: ConflictKind::ConflictingResourceName.code().to_owned(),
            identifier: group[0].name.clone(),
            message,
            remediation:
                "Give each resource a globally unique [resource].name (case-insensitive) and remove duplicate folders."
                    .to_owned(),
            owners,
        });
    }
}

// ---------------------------------------------------------------------------
// 2. Circular dependency detection (discovers all distinct cycles)
// ---------------------------------------------------------------------------

fn check_circular_dependencies(
    loaded: &[LoadedResource],
    by_name: &BTreeMap<String, usize>,
    report: &mut ConflictReport,
) {
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut on_stack: BTreeSet<String> = BTreeSet::new();
    let mut stack: Vec<String> = Vec::new();
    let mut reported_cycles: BTreeSet<Vec<String>> = BTreeSet::new();

    for res in loaded.iter().filter(|r| r.is_target) {
        if !visited.contains(&res.name) {
            dfs_cycles(
                &res.name,
                loaded,
                by_name,
                &mut visited,
                &mut on_stack,
                &mut stack,
                &mut reported_cycles,
                report,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn dfs_cycles(
    name: &str,
    loaded: &[LoadedResource],
    by_name: &BTreeMap<String, usize>,
    visited: &mut BTreeSet<String>,
    on_stack: &mut BTreeSet<String>,
    stack: &mut Vec<String>,
    reported_cycles: &mut BTreeSet<Vec<String>>,
    report: &mut ConflictReport,
) {
    visited.insert(name.to_owned());
    on_stack.insert(name.to_owned());
    stack.push(name.to_owned());

    if let Some(&idx) = by_name.get(name) {
        let res = &loaded[idx];
        for dep in &res.manifest.resource.dependencies {
            if on_stack.contains(&dep.name) {
                if let Some(pos) = stack.iter().position(|n| n == &dep.name) {
                    let cycle_nodes = &stack[pos..];
                    let canonical = canonicalize_cycle(cycle_nodes);
                    if reported_cycles.insert(canonical) {
                        let mut display_chain = cycle_nodes.to_vec();
                        display_chain.push(dep.name.clone());
                        let owners = build_cycle_owners(cycle_nodes, loaded, by_name);
                        let chain_str = display_chain.join(" -> ");
                        report.diagnostics.push(ConflictDiagnostic {
                            kind: ConflictKind::CircularDependency,
                            severity: ConflictSeverity::Error,
                            code: ConflictKind::CircularDependency.code().to_owned(),
                            identifier: chain_str.clone(),
                            message: format!("circular dependency detected: {chain_str}"),
                            remediation:
                                "Break the cycle by extracting shared code into a base library resource or removing the back-edge in [resource].dependencies."
                                    .to_owned(),
                            owners,
                        });
                    }
                }
            } else if by_name.contains_key(&dep.name) && !visited.contains(&dep.name) {
                dfs_cycles(
                    &dep.name,
                    loaded,
                    by_name,
                    visited,
                    on_stack,
                    stack,
                    reported_cycles,
                    report,
                );
            }
        }
    }

    stack.pop();
    on_stack.remove(name);
}

fn canonicalize_cycle(nodes: &[String]) -> Vec<String> {
    if nodes.is_empty() {
        return Vec::new();
    }
    let min_pos = nodes
        .iter()
        .enumerate()
        .min_by(|a, b| a.1.cmp(b.1))
        .map(|(i, _)| i)
        .unwrap_or(0);
    let mut rotated = Vec::with_capacity(nodes.len());
    rotated.extend_from_slice(&nodes[min_pos..]);
    rotated.extend_from_slice(&nodes[..min_pos]);
    rotated
}

fn build_cycle_owners(
    cycle_nodes: &[String],
    loaded: &[LoadedResource],
    by_name: &BTreeMap<String, usize>,
) -> Vec<ConflictOwner> {
    let mut owners = Vec::with_capacity(cycle_nodes.len());
    for i in 0..cycle_nodes.len() {
        let from = &cycle_nodes[i];
        let to = &cycle_nodes[(i + 1) % cycle_nodes.len()];
        let line = by_name
            .get(from)
            .map(|&idx| find_dependency_line(&loaded[idx].raw_manifest, to))
            .unwrap_or(1);
        owners.push(ConflictOwner {
            resource: from.clone(),
            file: "resource.toml".to_owned(),
            line,
            side: ConflictSide::Manifest,
            detail: format!("depends on '{to}'"),
        });
    }
    owners
}

// ---------------------------------------------------------------------------
// 3. Dependency version conflicts (missing, mismatched, incompatible ranges)
// ---------------------------------------------------------------------------

struct DepConstraintRef {
    consumer: String,
    line: usize,
    req: SemverReq,
}

fn check_dependency_version_conflicts(
    loaded: &[LoadedResource],
    by_name: &BTreeMap<String, usize>,
    report: &mut ConflictReport,
) {
    let mut constraints_by_dep: BTreeMap<String, Vec<DepConstraintRef>> = BTreeMap::new();

    for res in loaded.iter().filter(|r| r.is_target) {
        for dep in &res.manifest.resource.dependencies {
            let line = find_dependency_line(&res.raw_manifest, &dep.name);
            if let Some(req) = &dep.version_req {
                constraints_by_dep
                    .entry(dep.name.clone())
                    .or_default()
                    .push(DepConstraintRef {
                        consumer: res.name.clone(),
                        line,
                        req: req.clone(),
                    });
            }

            let Some(&dep_idx) = by_name.get(&dep.name) else {
                report.diagnostics.push(ConflictDiagnostic {
                    kind: ConflictKind::DependencyVersionConflict,
                    severity: ConflictSeverity::Error,
                    code: ConflictKind::DependencyVersionConflict.code().to_owned(),
                    identifier: format!("{} -> {}", res.name, dep.name),
                    message: format!(
                        "resource '{}' depends on missing resource '{}'",
                        res.name, dep.name
                    ),
                    remediation: format!(
                        "Install resource '{}' or remove it from [resource].dependencies in {}/resource.toml.",
                        dep.name, res.name
                    ),
                    owners: vec![ConflictOwner {
                        resource: res.name.clone(),
                        file: "resource.toml".to_owned(),
                        line,
                        side: ConflictSide::Manifest,
                        detail: format!("requires '{dep}'"),
                    }],
                });
                continue;
            };

            let dep_res = &loaded[dep_idx];
            if let Some(req) = &dep.version_req {
                match Semver::parse(&dep_res.manifest.resource.version) {
                    Ok(found_ver) if !req.matches(found_ver) => {
                        let dep_ver_line =
                            find_manifest_line(&dep_res.raw_manifest, "resource", "version");
                        report.diagnostics.push(ConflictDiagnostic {
                            kind: ConflictKind::DependencyVersionConflict,
                            severity: ConflictSeverity::Error,
                            code: ConflictKind::DependencyVersionConflict.code().to_owned(),
                            identifier: format!("{} -> {} {}", res.name, dep.name, req.raw),
                            message: format!(
                                "resource '{}' requires '{} {}', but installed version is '{}'",
                                res.name, dep.name, req.raw, dep_res.manifest.resource.version
                            ),
                            remediation: format!(
                                "Upgrade '{}' to satisfy '{}' or update the version constraint in {}/resource.toml.",
                                dep.name, req.raw, res.name
                            ),
                            owners: vec![
                                ConflictOwner {
                                    resource: res.name.clone(),
                                    file: "resource.toml".to_owned(),
                                    line,
                                    side: ConflictSide::Manifest,
                                    detail: format!("requires '{} {}'", dep.name, req.raw),
                                },
                                ConflictOwner {
                                    resource: dep_res.name.clone(),
                                    file: "resource.toml".to_owned(),
                                    line: dep_ver_line,
                                    side: ConflictSide::Manifest,
                                    detail: format!(
                                        "provides version '{}'",
                                        dep_res.manifest.resource.version
                                    ),
                                },
                            ],
                        });
                    }
                    Err(_) => {
                        let dep_ver_line =
                            find_manifest_line(&dep_res.raw_manifest, "resource", "version");
                        report.diagnostics.push(ConflictDiagnostic {
                            kind: ConflictKind::DependencyVersionConflict,
                            severity: ConflictSeverity::Error,
                            code: ConflictKind::DependencyVersionConflict.code().to_owned(),
                            identifier: format!("{} -> {}", res.name, dep.name),
                            message: format!(
                                "resource '{}' requires semver '{} {}', but '{}' has non-semver version '{}'",
                                res.name, dep.name, req.raw, dep.name, dep_res.manifest.resource.version
                            ),
                            remediation: format!(
                                "Set a valid semver [resource].version (M.m.p) in {}/resource.toml.",
                                dep.name
                            ),
                            owners: vec![
                                ConflictOwner {
                                    resource: res.name.clone(),
                                    file: "resource.toml".to_owned(),
                                    line,
                                    side: ConflictSide::Manifest,
                                    detail: format!("requires '{} {}'", dep.name, req.raw),
                                },
                                ConflictOwner {
                                    resource: dep_res.name.clone(),
                                    file: "resource.toml".to_owned(),
                                    line: dep_ver_line,
                                    side: ConflictSide::Manifest,
                                    detail: format!(
                                        "non-semver version '{}'",
                                        dep_res.manifest.resource.version
                                    ),
                                },
                            ],
                        });
                    }
                    Ok(_) => {}
                }
            }
        }
    }

    // Check pairwise/group semver constraint satisfiability across consumers of the same dependency.
    for (dep_name, refs) in constraints_by_dep {
        if refs.len() < 2 {
            continue;
        }
        let all_reqs: Vec<&SemverReq> = refs.iter().map(|r| &r.req).collect();
        if !semver_requirements_satisfiable(&all_reqs) {
            let summary: Vec<String> = refs
                .iter()
                .map(|r| format!("{} ({})", r.consumer, r.req.raw))
                .collect();
            let owners: Vec<ConflictOwner> = refs
                .iter()
                .map(|r| ConflictOwner {
                    resource: r.consumer.clone(),
                    file: "resource.toml".to_owned(),
                    line: r.line,
                    side: ConflictSide::Manifest,
                    detail: format!("requires '{dep_name} {}'", r.req.raw),
                })
                .collect();
            report.diagnostics.push(ConflictDiagnostic {
                kind: ConflictKind::DependencyVersionConflict,
                severity: ConflictSeverity::Error,
                code: ConflictKind::DependencyVersionConflict.code().to_owned(),
                identifier: format!("semver-conflict:{dep_name}"),
                message: format!(
                    "no single version of '{}' can satisfy all declared constraints: {}",
                    dep_name,
                    summary.join(" vs ")
                ),
                remediation: format!(
                    "Align [resource].dependencies version ranges for '{dep_name}' across the conflicting resources."
                ),
                owners,
            });
        }
    }
}

/// Exact semver interval intersection checker over `{Exact, Ge, Gt, Le, Lt, Caret}` comparators.
fn semver_requirements_satisfiable(reqs: &[&SemverReq]) -> bool {
    // Represented as lower bound (version, inclusive) and upper bound (version, inclusive).
    let mut lower: Option<(Semver, bool)> = None;
    let mut upper: Option<(Semver, bool)> = None;

    for req in reqs {
        for comp in &req.comparators {
            apply_comparator(comp, &mut lower, &mut upper);
        }
    }

    match (lower, upper) {
        (Some((lo, lo_inc)), Some((hi, hi_inc))) => {
            if lo > hi {
                return false;
            }
            if lo == hi {
                return lo_inc && hi_inc;
            }
            if !lo_inc && !hi_inc {
                // Strictly between lo and hi: still satisfiable unless lo and hi are consecutive patches
                // with equal major/minor (e.g., >1.0.0 and <1.0.1 has no integer semver in between).
                if lo.major == hi.major
                    && lo.minor == hi.minor
                    && hi.patch == lo.patch.saturating_add(1)
                {
                    return false;
                }
            }
            true
        }
        _ => true,
    }
}

fn tighten_lower(lower: &mut Option<(Semver, bool)>, cand: Semver, inclusive: bool) {
    match lower {
        None => *lower = Some((cand, inclusive)),
        Some((cur, cur_inc)) => {
            if cand > *cur || (cand == *cur && *cur_inc && !inclusive) {
                *lower = Some((cand, inclusive));
            }
        }
    }
}

fn tighten_upper(upper: &mut Option<(Semver, bool)>, cand: Semver, inclusive: bool) {
    match upper {
        None => *upper = Some((cand, inclusive)),
        Some((cur, cur_inc)) => {
            if cand < *cur || (cand == *cur && *cur_inc && !inclusive) {
                *upper = Some((cand, inclusive));
            }
        }
    }
}

fn apply_comparator(
    comp: &SemverComparator,
    lower: &mut Option<(Semver, bool)>,
    upper: &mut Option<(Semver, bool)>,
) {
    let v = comp.version;
    match comp.op {
        SemverOp::Exact => {
            tighten_lower(lower, v, true);
            tighten_upper(upper, v, true);
        }
        SemverOp::Ge => tighten_lower(lower, v, true),
        SemverOp::Gt => tighten_lower(lower, v, false),
        SemverOp::Le => tighten_upper(upper, v, true),
        SemverOp::Lt => tighten_upper(upper, v, false),
        SemverOp::Caret => {
            tighten_lower(lower, v, true);
            if v.major > 0 {
                tighten_upper(
                    upper,
                    Semver {
                        major: v.major.saturating_add(1),
                        minor: 0,
                        patch: 0,
                    },
                    false,
                );
            } else if v.minor > 0 {
                tighten_upper(
                    upper,
                    Semver {
                        major: 0,
                        minor: v.minor.saturating_add(1),
                        patch: 0,
                    },
                    false,
                );
            } else {
                tighten_upper(upper, v, true);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 4. NUI manifest registration conflicts
// ---------------------------------------------------------------------------

fn check_nui_manifest_conflicts(loaded: &[LoadedResource], report: &mut ConflictReport) {
    let mut loadscreens: Vec<(ConflictOwner, bool)> = Vec::new();
    let mut loading_layer_pages: Vec<(ConflictOwner, bool)> = Vec::new();
    let mut chat_layer_pages: Vec<(ConflictOwner, bool)> = Vec::new();

    for res in loaded {
        if let Some(ls) = &res.manifest.nui.loadscreen {
            let line =
                find_manifest_line_any(&res.raw_manifest, &["nui", "resource", ""], "loadscreen");
            loadscreens.push((
                ConflictOwner {
                    resource: res.name.clone(),
                    file: "resource.toml".to_owned(),
                    line,
                    side: ConflictSide::Manifest,
                    detail: format!("loadscreen = \"{ls}\""),
                },
                res.is_target,
            ));
        }
        if res.manifest.nui.layer == NuiLayer::Loading
            && (res.manifest.nui.page.is_some() || res.manifest.nui.loadscreen.is_some())
        {
            let line = find_manifest_line(&res.raw_manifest, "nui", "layer");
            loading_layer_pages.push((
                ConflictOwner {
                    resource: res.name.clone(),
                    file: "resource.toml".to_owned(),
                    line,
                    side: ConflictSide::Manifest,
                    detail: "layer = \"loading\"".to_owned(),
                },
                res.is_target,
            ));
        }
        if res.manifest.nui.layer == NuiLayer::Chat && res.manifest.nui.page.is_some() {
            let line = find_manifest_line(&res.raw_manifest, "nui", "layer");
            chat_layer_pages.push((
                ConflictOwner {
                    resource: res.name.clone(),
                    file: "resource.toml".to_owned(),
                    line,
                    side: ConflictSide::Manifest,
                    detail: "layer = \"chat\"".to_owned(),
                },
                res.is_target,
            ));
        }
    }

    if loadscreens.len() > 1 && loadscreens.iter().any(|(_, is_target)| *is_target) {
        let count = loadscreens.len();
        report.diagnostics.push(ConflictDiagnostic {
            kind: ConflictKind::NuiRegistrationConflict,
            severity: ConflictSeverity::Error,
            code: ConflictKind::NuiRegistrationConflict.code().to_owned(),
            identifier: "nui:loadscreen".to_owned(),
            message: format!(
                "{count} resources declare an exclusive [nui].loadscreen; only one loading screen can be active"
            ),
            remediation:
                "Keep only one loading screen resource enabled or remove [nui].loadscreen from redundant resources."
                    .to_owned(),
            owners: loadscreens.into_iter().map(|(o, _)| o).collect(),
        });
    }

    if loading_layer_pages.len() > 1
        && loading_layer_pages.iter().any(|(_, is_target)| *is_target)
    {
        let count = loading_layer_pages.len();
        report.diagnostics.push(ConflictDiagnostic {
            kind: ConflictKind::NuiRegistrationConflict,
            severity: ConflictSeverity::Error,
            code: ConflictKind::NuiRegistrationConflict.code().to_owned(),
            identifier: "nui:layer:loading".to_owned(),
            message: format!("{count} resources claim exclusive NUI layer 'loading'"),
            remediation:
                "Only one resource may claim [nui].layer = \"loading\"; move secondary UI frames to 'hud' or 'modal'."
                    .to_owned(),
            owners: loading_layer_pages.into_iter().map(|(o, _)| o).collect(),
        });
    }

    if chat_layer_pages.len() > 1 && chat_layer_pages.iter().any(|(_, is_target)| *is_target) {
        let count = chat_layer_pages.len();
        report.diagnostics.push(ConflictDiagnostic {
            kind: ConflictKind::NuiRegistrationConflict,
            severity: ConflictSeverity::Error,
            code: ConflictKind::NuiRegistrationConflict.code().to_owned(),
            identifier: "nui:layer:chat".to_owned(),
            message: format!("{count} resources claim exclusive NUI layer 'chat'"),
            remediation:
                "Only one resource should own [nui].layer = \"chat\"; keep a single chat UI resource enabled."
                    .to_owned(),
            owners: chat_layer_pages.into_iter().map(|(o, _)| o).collect(),
        });
    }
}

// ---------------------------------------------------------------------------
// 5. Comment- and string-aware Lua/JS lexer & registration extractor
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
enum TokKind {
    Ident(String),
    Str(String),
    /// JS template literal containing `${...}` interpolation (dynamic!).
    DynamicTemplate,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Comma,
    Dot,
    Colon,
    Other(char),
}

#[derive(Clone, Debug)]
struct Token {
    kind: TokKind,
    line: usize,
}

fn tokenize_script(source: &str, lang: ScriptLang) -> (Vec<Token>, bool) {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut tokens = Vec::new();
    let mut truncated = false;

    while i < len {
        if tokens.len() >= MAX_TOKENS_PER_FILE {
            truncated = true;
            break;
        }
        let b = bytes[i];
        match b {
            b'\n' => {
                line += 1;
                i += 1;
            }
            b' ' | b'\t' | b'\r' => {
                i += 1;
            }
            // Lua comments: `--` or `--[[ ... ]]` / `--[=[ ... ]=]`
            b'-' if lang == ScriptLang::Lua && i + 1 < len && bytes[i + 1] == b'-' => {
                i += 2;
                if let Some((eq_count, open_end)) = match_lua_long_bracket(bytes, i) {
                    i = skip_lua_long_bracket(bytes, open_end, eq_count, &mut line);
                } else {
                    while i < len && bytes[i] != b'\n' {
                        i += 1;
                    }
                }
            }
            // JS line comment `//`
            b'/' if lang == ScriptLang::Js && i + 1 < len && bytes[i + 1] == b'/' => {
                i += 2;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            // JS block comment `/* ... */`
            b'/' if lang == ScriptLang::Js && i + 1 < len && bytes[i + 1] == b'*' => {
                i += 2;
                let mut closed = false;
                while i + 1 < len {
                    if bytes[i] == b'\n' {
                        line += 1;
                    }
                    if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    if i < len && bytes[i] == b'\n' {
                        line += 1;
                    }
                    i = len;
                }
            }
            // Lua long string literal `[[ ... ]]` or `[=[ ... ]=]`
            b'[' if lang == ScriptLang::Lua
                && match_lua_long_bracket(bytes, i).is_some() =>
            {
                let start_line = line;
                if let Some((eq_count, open_end)) = match_lua_long_bracket(bytes, i) {
                    let body_start = open_end;
                    let end_after = skip_lua_long_bracket(bytes, open_end, eq_count, &mut line);
                    let close_len = 2 + eq_count;
                    let body_end = end_after.saturating_sub(close_len).max(body_start);
                    let text = String::from_utf8_lossy(&bytes[body_start..body_end]).into_owned();
                    tokens.push(Token {
                        kind: TokKind::Str(text),
                        line: start_line,
                    });
                    i = end_after;
                }
            }
            // Quoted string `"..."` or `'...'` (UTF-8 lossless byte buffer).
            b'"' | b'\'' => {
                let quote = b;
                let start_line = line;
                i += 1;
                let mut raw_bytes: Vec<u8> = Vec::new();
                while i < len {
                    let c = bytes[i];
                    if c == b'\n' {
                        line += 1;
                    }
                    if c == b'\\' && i + 1 < len {
                        let next = bytes[i + 1];
                        match next {
                            b'n' => raw_bytes.push(b'\n'),
                            b'r' => raw_bytes.push(b'\r'),
                            b't' => raw_bytes.push(b'\t'),
                            b'\\' => raw_bytes.push(b'\\'),
                            b'"' => raw_bytes.push(b'"'),
                            b'\'' => raw_bytes.push(b'\''),
                            _ => raw_bytes.push(next),
                        }
                        if next == b'\n' {
                            line += 1;
                        }
                        i += 2;
                        continue;
                    }
                    if c == quote {
                        i += 1;
                        break;
                    }
                    raw_bytes.push(c);
                    i += 1;
                }
                let val = String::from_utf8_lossy(&raw_bytes).into_owned();
                tokens.push(Token {
                    kind: TokKind::Str(val),
                    line: start_line,
                });
            }
            // JS template literal `` `...` `` (UTF-8 lossless byte buffer).
            b'`' if lang == ScriptLang::Js => {
                let start_line = line;
                i += 1;
                let mut raw_bytes: Vec<u8> = Vec::new();
                let mut has_interp = false;
                while i < len {
                    let c = bytes[i];
                    if c == b'\n' {
                        line += 1;
                    }
                    if c == b'\\' && i + 1 < len {
                        raw_bytes.push(bytes[i + 1]);
                        i += 2;
                        continue;
                    }
                    if c == b'$' && i + 1 < len && bytes[i + 1] == b'{' {
                        has_interp = true;
                        i += 2;
                        let mut depth = 1usize;
                        while i < len && depth > 0 {
                            if bytes[i] == b'\n' {
                                line += 1;
                            } else if bytes[i] == b'{' {
                                depth += 1;
                            } else if bytes[i] == b'}' {
                                depth -= 1;
                            }
                            i += 1;
                        }
                        continue;
                    }
                    if c == b'`' {
                        i += 1;
                        break;
                    }
                    raw_bytes.push(c);
                    i += 1;
                }
                let val = String::from_utf8_lossy(&raw_bytes).into_owned();
                tokens.push(Token {
                    kind: if has_interp {
                        TokKind::DynamicTemplate
                    } else {
                        TokKind::Str(val)
                    },
                    line: start_line,
                });
            }
            b'(' => {
                tokens.push(Token {
                    kind: TokKind::LParen,
                    line,
                });
                i += 1;
            }
            b')' => {
                tokens.push(Token {
                    kind: TokKind::RParen,
                    line,
                });
                i += 1;
            }
            b'[' => {
                tokens.push(Token {
                    kind: TokKind::LBracket,
                    line,
                });
                i += 1;
            }
            b']' => {
                tokens.push(Token {
                    kind: TokKind::RBracket,
                    line,
                });
                i += 1;
            }
            b'{' => {
                tokens.push(Token {
                    kind: TokKind::LBrace,
                    line,
                });
                i += 1;
            }
            b'}' => {
                tokens.push(Token {
                    kind: TokKind::RBrace,
                    line,
                });
                i += 1;
            }
            b',' => {
                tokens.push(Token {
                    kind: TokKind::Comma,
                    line,
                });
                i += 1;
            }
            b'.' => {
                tokens.push(Token {
                    kind: TokKind::Dot,
                    line,
                });
                i += 1;
            }
            b':' => {
                tokens.push(Token {
                    kind: TokKind::Colon,
                    line,
                });
                i += 1;
            }
            c if c.is_ascii_alphabetic() || c == b'_' || (lang == ScriptLang::Js && c == b'$') => {
                let start = i;
                while i < len
                    && (bytes[i].is_ascii_alphanumeric()
                        || bytes[i] == b'_'
                        || (lang == ScriptLang::Js && bytes[i] == b'$'))
                {
                    i += 1;
                }
                let ident = String::from_utf8_lossy(&bytes[start..i]).into_owned();
                tokens.push(Token {
                    kind: TokKind::Ident(ident),
                    line,
                });
            }
            c => {
                tokens.push(Token {
                    kind: TokKind::Other(c as char),
                    line,
                });
                i += 1;
            }
        }
    }

    (tokens, truncated)
}

fn match_lua_long_bracket(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    if start >= bytes.len() || bytes[start] != b'[' {
        return None;
    }
    let mut i = start + 1;
    let mut eq = 0usize;
    while i < bytes.len() && bytes[i] == b'=' {
        eq += 1;
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'[' {
        Some((eq, i + 1))
    } else {
        None
    }
}

fn skip_lua_long_bracket(bytes: &[u8], start: usize, eq_count: usize, line: &mut usize) -> usize {
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            *line += 1;
        }
        if bytes[i] == b']' {
            let mut j = i + 1;
            let mut matched_eq = 0usize;
            while j < bytes.len() && bytes[j] == b'=' && matched_eq < eq_count {
                matched_eq += 1;
                j += 1;
            }
            if matched_eq == eq_count && j < bytes.len() && bytes[j] == b']' {
                return j + 1;
            }
        }
        i += 1;
    }
    bytes.len()
}

/// Extracts top-level comma-separated argument slices inside a parenthesized call starting at `lparen_idx`.
fn extract_call_args(tokens: &[Token], lparen_idx: usize) -> Option<(Vec<&[Token]>, usize)> {
    if !matches!(tokens.get(lparen_idx).map(|t| &t.kind), Some(TokKind::LParen)) {
        return None;
    }
    let mut args = Vec::new();
    let mut depth_paren = 1usize;
    let mut depth_bracket = 0usize;
    let mut depth_brace = 0usize;
    let mut arg_start = lparen_idx + 1;
    let mut i = lparen_idx + 1;

    while i < tokens.len() {
        match tokens[i].kind {
            TokKind::LParen => depth_paren += 1,
            TokKind::RParen => {
                depth_paren -= 1;
                if depth_paren == 0 {
                    if i > arg_start || !args.is_empty() {
                        args.push(&tokens[arg_start..i]);
                    }
                    return Some((args, i));
                }
            }
            TokKind::LBracket => depth_bracket += 1,
            TokKind::RBracket => depth_bracket = depth_bracket.saturating_sub(1),
            TokKind::LBrace => depth_brace += 1,
            TokKind::RBrace => depth_brace = depth_brace.saturating_sub(1),
            TokKind::Comma if depth_paren == 1 && depth_bracket == 0 && depth_brace == 0 => {
                args.push(&tokens[arg_start..i]);
                arg_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

enum ArgResolution {
    Literal(String),
    LiteralList(Vec<String>),
    Dynamic(String),
}

fn resolve_string_arg(arg: &[Token]) -> ArgResolution {
    if arg.len() == 1
        && let TokKind::Str(ref s) = arg[0].kind
    {
        return ArgResolution::Literal(s.clone());
    }
    // Support Lua table list `{"a", "b"}` or JS array `["a", "b"]` of string literals.
    if arg.len() >= 2
        && ((matches!(arg.first().map(|t| &t.kind), Some(TokKind::LBrace))
            && matches!(arg.last().map(|t| &t.kind), Some(TokKind::RBrace)))
            || (matches!(arg.first().map(|t| &t.kind), Some(TokKind::LBracket))
                && matches!(arg.last().map(|t| &t.kind), Some(TokKind::RBracket))))
    {
        let inner = &arg[1..arg.len() - 1];
        let mut items = Vec::new();
        let mut ok = !inner.is_empty();
        for tok in inner {
            match &tok.kind {
                TokKind::Str(s) => items.push(s.clone()),
                TokKind::Comma => {}
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if ok && !items.is_empty() {
            return ArgResolution::LiteralList(items);
        }
    }
    ArgResolution::Dynamic(format_tokens_preview(arg))
}

fn format_tokens_preview(tokens: &[Token]) -> String {
    let mut s = String::new();
    for (idx, tok) in tokens.iter().take(12).enumerate() {
        if idx > 0
            && !matches!(
                tok.kind,
                TokKind::Dot | TokKind::Colon | TokKind::LParen | TokKind::RParen | TokKind::Comma
            )
        {
            s.push(' ');
        }
        match &tok.kind {
            TokKind::Ident(id) => s.push_str(id),
            TokKind::Str(v) => {
                s.push('"');
                s.push_str(v);
                s.push('"');
            }
            TokKind::DynamicTemplate => s.push_str("`...${...}...`"),
            TokKind::LParen => s.push('('),
            TokKind::RParen => s.push(')'),
            TokKind::LBracket => s.push('['),
            TokKind::RBracket => s.push(']'),
            TokKind::LBrace => s.push('{'),
            TokKind::RBrace => s.push('}'),
            TokKind::Comma => s.push(','),
            TokKind::Dot => s.push('.'),
            TokKind::Colon => s.push(':'),
            TokKind::Other(c) => s.push(*c),
        }
    }
    if tokens.len() > 12 {
        s.push_str(" ...");
    }
    s
}

/// Returns `true` if the token right before `chain_start` is the `function` keyword
/// (meaning this is a function definition, not a call!).
fn is_function_definition_prefix(tokens: &[Token], chain_start: usize) -> bool {
    if chain_start == 0 {
        return false;
    }
    matches!(
        &tokens[chain_start - 1].kind,
        TokKind::Ident(kw) if kw == "function"
    )
}

#[derive(Default)]
struct CollectedScriptFacts {
    /// lowercase command name -> list of registrations
    commands: BTreeMap<String, Vec<CommandRegistration>>,
    /// `(lowercase_mapper, lowercase_key)` -> list of keybind registrations
    keybinds_by_key: BTreeMap<(String, String), Vec<KeybindRegistration>>,
    /// lowercase bound command name -> list of keybind registrations
    keybinds_by_cmd: BTreeMap<String, Vec<KeybindRegistration>>,
    /// lowercase server callback name -> list of registrations
    server_callbacks: BTreeMap<String, Vec<ConflictOwner>>,
    /// `(resource, lowercase_nui_callback)` -> list of registrations inside that resource
    nui_callbacks: BTreeMap<(String, String), Vec<ConflictOwner>>,
    /// resource -> set of `(export_name, side)`
    declared_exports: BTreeMap<String, BTreeSet<(String, ConflictSide)>>,
    /// resources that have dynamically registered exports (`exports(var, ...)`)
    dynamic_export_providers: BTreeSet<String>,
    /// cross-resource export calls
    export_calls: Vec<ExportCall>,
    /// `(event_name, side)` -> list of listeners
    event_listeners: BTreeMap<(String, ConflictSide), Vec<ConflictOwner>>,
}

struct CommandRegistration {
    original_name: String,
    owner: ConflictOwner,
}

struct KeybindRegistration {
    command: String,
    mapper: String,
    key: String,
    owner: ConflictOwner,
}

struct ExportCall {
    target_resource: String,
    export_name: String,
    owner: ConflictOwner,
}

fn read_bounded_script(path: &Path, max_bytes: u64) -> std::io::Result<Option<String>> {
    use std::io::Read;
    let file = fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Ok(None);
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

fn scan_resource_scripts(
    res: &LoadedResource,
    facts: &mut CollectedScriptFacts,
    report: &mut ConflictReport,
) -> Result<(), String> {
    let script_groups: [(ConflictSide, &[String]); 3] = [
        (ConflictSide::Shared, &res.manifest.scripts.shared),
        (ConflictSide::Server, &res.manifest.scripts.server),
        (ConflictSide::Client, &res.manifest.scripts.client),
    ];

    let mut seen_scripts: BTreeSet<(ConflictSide, String)> = BTreeSet::new();
    for (side, list) in script_groups {
        for rel in list {
            if !seen_scripts.insert((side, rel.clone())) {
                continue;
            }
            let full_path = match resolve_confined_path(&res.root_dir, rel) {
                Ok((_, path)) => path,
                Err(ResourceError::UnsafePath(_)) => {
                    if res.is_target {
                        report.diagnostics.push(ConflictDiagnostic {
                            kind: ConflictKind::UnresolvedDynamicRegistration,
                            severity: ConflictSeverity::Unknown,
                            code: ConflictKind::UnresolvedDynamicRegistration.code().to_owned(),
                            identifier: format!("{}/{rel}", res.name),
                            message: format!(
                                "UNKNOWN: script '{}' escaped resource root containment (symlink or unsafe path); skipped static scan",
                                rel
                            ),
                            remediation:
                                "Remove symlinks pointing outside the resource folder and use relative paths inside the resource root."
                                    .to_owned(),
                            owners: vec![ConflictOwner {
                                resource: res.name.clone(),
                                file: rel.clone(),
                                line: 1,
                                side,
                                detail: "rejected by path confinement".to_owned(),
                            }],
                        });
                    }
                    continue;
                }
                Err(err) if res.is_target => return Err(format!("{}/{rel}: {err}", res.name)),
                Err(_) => continue,
            };
            if res.runtime_lang == ScriptLang::Wasm {
                continue;
            }
            let meta = match fs::metadata(&full_path) {
                Ok(meta) => meta,
                Err(err) if res.is_target => return Err(format!("{}/{rel}: {err}", res.name)),
                Err(_) => continue,
            };
            if res.is_target {
                report.scripts_scanned += 1;
            }
            if meta.len() > MAX_SCANNED_SCRIPT_BYTES {
                if res.is_target {
                    report.diagnostics.push(ConflictDiagnostic {
                        kind: ConflictKind::UnresolvedDynamicRegistration,
                        severity: ConflictSeverity::Unknown,
                        code: ConflictKind::UnresolvedDynamicRegistration.code().to_owned(),
                        identifier: format!("{}/{rel}", res.name),
                        message: format!(
                            "script '{}' exceeds static scan limit ({} > {} bytes); registrations in this file are UNKNOWN",
                            rel,
                            meta.len(),
                            MAX_SCANNED_SCRIPT_BYTES
                        ),
                        remediation:
                            "Split oversized generated bundles or inspect registrations manually."
                                .to_owned(),
                        owners: vec![ConflictOwner {
                            resource: res.name.clone(),
                            file: rel.clone(),
                            line: 1,
                            side,
                            detail: format!("file size {} bytes", meta.len()),
                        }],
                    });
                }
                continue;
            }
            let source = match read_bounded_script(&full_path, MAX_SCANNED_SCRIPT_BYTES) {
                Ok(Some(text)) => text,
                Ok(None) => {
                    if res.is_target {
                        report.diagnostics.push(ConflictDiagnostic {
                            kind: ConflictKind::UnresolvedDynamicRegistration,
                            severity: ConflictSeverity::Unknown,
                            code: ConflictKind::UnresolvedDynamicRegistration.code().to_owned(),
                            identifier: format!("{}/{rel}", res.name),
                            message: format!(
                                "script '{}' exceeds static scan limit ({MAX_SCANNED_SCRIPT_BYTES} bytes); registrations in this file are UNKNOWN",
                                rel
                            ),
                            remediation:
                                "Split oversized generated bundles or inspect registrations manually."
                                    .to_owned(),
                            owners: vec![ConflictOwner {
                                resource: res.name.clone(),
                                file: rel.clone(),
                                line: 1,
                                side,
                                detail: format!("exceeds {MAX_SCANNED_SCRIPT_BYTES} bytes"),
                            }],
                        });
                    }
                    continue;
                }
                Err(err) if res.is_target => return Err(format!("{}/{rel}: {err}", res.name)),
                Err(_) => continue,
            };
            let (tokens, truncated) = tokenize_script(&source, res.runtime_lang);
            if truncated && res.is_target {
                report.diagnostics.push(ConflictDiagnostic {
                    kind: ConflictKind::UnresolvedDynamicRegistration,
                    severity: ConflictSeverity::Unknown,
                    code: ConflictKind::UnresolvedDynamicRegistration.code().to_owned(),
                    identifier: format!("{}/{rel}", res.name),
                    message: format!(
                        "script '{}' exceeded static token limit ({MAX_TOKENS_PER_FILE}); remaining registrations are UNKNOWN",
                        rel
                    ),
                    remediation: "Split large scripts so static conflict detection covers all registrations.".to_owned(),
                    owners: vec![ConflictOwner {
                        resource: res.name.clone(),
                        file: rel.clone(),
                        line: tokens.last().map(|t| t.line).unwrap_or(1),
                        side,
                        detail: "token limit reached".to_owned(),
                    }],
                });
            }
            analyze_tokens(res, rel, side, &tokens, facts, report);
        }
    }
    Ok(())
}

fn analyze_tokens(
    res: &LoadedResource,
    rel_file: &str,
    side: ConflictSide,
    tokens: &[Token],
    facts: &mut CollectedScriptFacts,
    report: &mut ConflictReport,
) {
    let mut i = 0usize;
    while i < tokens.len() {
        let preceded_by_member_op =
            i > 0 && matches!(tokens[i - 1].kind, TokKind::Dot | TokKind::Colon);

        // Check for global `exports` calls / registrations first (never member access like `module.exports`).
        if !preceded_by_member_op
            && matches!(&tokens[i].kind, TokKind::Ident(id) if id == "exports")
            && !is_function_definition_prefix(tokens, i)
            && let Some(next_tok) = tokens.get(i + 1)
        {
            match next_tok.kind {
                // `exports("FnName", fn)` registration
                TokKind::LParen => {
                    let line = tokens[i].line;
                    if let Some((args, _)) = extract_call_args(tokens, i + 1)
                        && let Some(first) = args.first()
                    {
                        match resolve_string_arg(first) {
                            ArgResolution::Literal(name) => {
                                facts
                                    .declared_exports
                                    .entry(res.name.clone())
                                    .or_default()
                                    .insert((name, side));
                            }
                            ArgResolution::LiteralList(_) | ArgResolution::Dynamic(_) => {
                                facts.dynamic_export_providers.insert(res.name.clone());
                                if res.is_target {
                                    let preview = format_tokens_preview(first);
                                    emit_unknown_registration(
                                        report,
                                        res,
                                        rel_file,
                                        line,
                                        side,
                                        "exports",
                                        &format!("exports({preview}, ...)"),
                                    );
                                }
                            }
                        }
                    }
                    i += 1;
                    continue;
                }
                // `exports["target"]:Fn(...)` or `exports["target"].Fn(...)` or `exports["target"]["Fn"](...)`
                TokKind::LBracket => {
                    analyze_exports_bracket_call(res, rel_file, side, tokens, i, facts, report);
                    i += 1;
                    continue;
                }
                // `exports.target:Fn(...)` or `exports.target.Fn(...)`
                TokKind::Dot => {
                    analyze_exports_dot_call(res, rel_file, side, tokens, i, facts, report);
                    i += 1;
                    continue;
                }
                _ => {}
            }
        }

        // Collect dotted identifier chains like `RegisterCommand`, `lib.callback.register`,
        // `ESX.RegisterServerCallback`, `QBCore.Functions.CreateCallback`, `QBCore.Commands.Add`, etc.
        // Skip chains starting right after `.` or `:` (e.g. `getObj().RegisterCommand(...)`).
        if !preceded_by_member_op
            && let TokKind::Ident(first_ident) = &tokens[i].kind
        {
            let chain_start = i;
            let call_line = tokens[i].line;
            let mut chain = vec![first_ident.as_str()];
            let mut j = i + 1;
            while j + 1 < tokens.len()
                && matches!(tokens[j].kind, TokKind::Dot | TokKind::Colon)
                && let TokKind::Ident(ref seg) = tokens[j + 1].kind
            {
                chain.push(seg.as_str());
                j += 2;
            }
            if j < tokens.len()
                && matches!(tokens[j].kind, TokKind::LParen)
                && !is_function_definition_prefix(tokens, chain_start)
                && let Some((args, _)) = extract_call_args(tokens, j)
            {
                handle_api_call(
                    res, rel_file, side, call_line, &chain, &args, facts, report,
                );
                // Advance past the callee chain (not past args so nested calls inside callbacks are also scanned!)
                i = j + 1;
                continue;
            }
        }

        i += 1;
    }
}

fn analyze_exports_bracket_call(
    res: &LoadedResource,
    rel_file: &str,
    side: ConflictSide,
    tokens: &[Token],
    exports_idx: usize,
    facts: &mut CollectedScriptFacts,
    report: &mut ConflictReport,
) {
    let line = tokens[exports_idx].line;
    // Find matching `]` for `exports[...]`
    let mut rbr = exports_idx + 2;
    let mut depth = 1usize;
    while rbr < tokens.len() && depth > 0 {
        match tokens[rbr].kind {
            TokKind::LBracket => depth += 1,
            TokKind::RBracket => depth -= 1,
            _ => {}
        }
        if depth > 0 {
            rbr += 1;
        }
    }
    if rbr >= tokens.len() {
        return;
    }
    let res_arg = &tokens[exports_idx + 2..rbr];
    let after = rbr + 1;
    if after >= tokens.len() {
        return;
    }

    match &tokens[after].kind {
        // `exports[target]:Fn(...)` or `exports[target].Fn(...)`
        TokKind::Colon | TokKind::Dot => {
            if let Some(Token {
                kind: TokKind::Ident(fn_name),
                ..
            }) = tokens.get(after + 1)
                && matches!(tokens.get(after + 2).map(|t| &t.kind), Some(TokKind::LParen))
            {
                match resolve_string_arg(res_arg) {
                    ArgResolution::Literal(target_res) => {
                        facts.export_calls.push(ExportCall {
                            target_resource: target_res.clone(),
                            export_name: fn_name.clone(),
                            owner: ConflictOwner {
                                resource: res.name.clone(),
                                file: rel_file.to_owned(),
                                line,
                                side,
                                detail: format!("exports[\"{target_res}\"]:{fn_name}(...)"),
                            },
                        });
                    }
                    _ => {
                        if res.is_target {
                            let preview = format_tokens_preview(res_arg);
                            emit_unknown_registration(
                                report,
                                res,
                                rel_file,
                                line,
                                side,
                                "exports-call",
                                &format!("exports[{preview}]:{fn_name}(...)"),
                            );
                        }
                    }
                }
            }
        }
        // `exports[target][fn](...)`
        TokKind::LBracket => {
            let mut rbr2 = after + 1;
            let mut d2 = 1usize;
            while rbr2 < tokens.len() && d2 > 0 {
                match tokens[rbr2].kind {
                    TokKind::LBracket => d2 += 1,
                    TokKind::RBracket => d2 -= 1,
                    _ => {}
                }
                if d2 > 0 {
                    rbr2 += 1;
                }
            }
            if rbr2 < tokens.len()
                && matches!(tokens.get(rbr2 + 1).map(|t| &t.kind), Some(TokKind::LParen))
            {
                let fn_arg = &tokens[after + 1..rbr2];
                match (resolve_string_arg(res_arg), resolve_string_arg(fn_arg)) {
                    (ArgResolution::Literal(target_res), ArgResolution::Literal(fn_name)) => {
                        facts.export_calls.push(ExportCall {
                            target_resource: target_res.clone(),
                            export_name: fn_name.clone(),
                            owner: ConflictOwner {
                                resource: res.name.clone(),
                                file: rel_file.to_owned(),
                                line,
                                side,
                                detail: format!("exports[\"{target_res}\"][\"{fn_name}\"](...)"),
                            },
                        });
                    }
                    _ => {
                        if res.is_target {
                            let rp = format_tokens_preview(res_arg);
                            let fp = format_tokens_preview(fn_arg);
                            emit_unknown_registration(
                                report,
                                res,
                                rel_file,
                                line,
                                side,
                                "exports-call",
                                &format!("exports[{rp}][{fp}](...)"),
                            );
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn analyze_exports_dot_call(
    res: &LoadedResource,
    rel_file: &str,
    side: ConflictSide,
    tokens: &[Token],
    exports_idx: usize,
    facts: &mut CollectedScriptFacts,
    _report: &mut ConflictReport,
) {
    let line = tokens[exports_idx].line;
    if let Some(Token {
        kind: TokKind::Ident(target_res),
        ..
    }) = tokens.get(exports_idx + 2)
        && matches!(
            tokens.get(exports_idx + 3).map(|t| &t.kind),
            Some(TokKind::Colon | TokKind::Dot)
        )
        && let Some(Token {
            kind: TokKind::Ident(fn_name),
            ..
        }) = tokens.get(exports_idx + 4)
        && matches!(
            tokens.get(exports_idx + 5).map(|t| &t.kind),
            Some(TokKind::LParen)
        )
    {
        facts.export_calls.push(ExportCall {
            target_resource: target_res.clone(),
            export_name: fn_name.clone(),
            owner: ConflictOwner {
                resource: res.name.clone(),
                file: rel_file.to_owned(),
                line,
                side,
                detail: format!("exports.{target_res}.{fn_name}(...)"),
            },
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_api_call(
    res: &LoadedResource,
    rel_file: &str,
    side: ConflictSide,
    line: usize,
    chain: &[&str],
    args: &[&[Token]],
    facts: &mut CollectedScriptFacts,
    report: &mut ConflictReport,
) {
    let joined = chain.join(".");
    match joined.as_str() {
        // Commands
        "RegisterCommand"
        | "Compat.RegisterCommand"
        | "ESX.RegisterCommand"
        | "QBCore.Commands.Add" => {
            let Some(first) = args.first() else { return };
            match resolve_string_arg(first) {
                ArgResolution::Literal(cmd) => {
                    record_command(facts, res, rel_file, line, side, &joined, cmd);
                }
                ArgResolution::LiteralList(cmds) => {
                    for cmd in cmds {
                        record_command(facts, res, rel_file, line, side, &joined, cmd);
                    }
                }
                ArgResolution::Dynamic(expr) => {
                    if res.is_target {
                        emit_unknown_registration(
                            report,
                            res,
                            rel_file,
                            line,
                            side,
                            &joined,
                            &format!("{joined}({expr}, ...)"),
                        );
                    }
                }
            }
        }
        // Keybinds: RegisterKeyMapping(commandString, description, defaultMapper, defaultParameter)
        "RegisterKeyMapping" => {
            if args.len() < 4 {
                return;
            }
            let cmd_res = resolve_string_arg(args[0]);
            let mapper_res = resolve_string_arg(args[2]);
            let key_res = resolve_string_arg(args[3]);
            match (cmd_res, mapper_res, key_res) {
                (
                    ArgResolution::Literal(cmd),
                    ArgResolution::Literal(mapper),
                    ArgResolution::Literal(key),
                ) => {
                    let owner = ConflictOwner {
                        resource: res.name.clone(),
                        file: rel_file.to_owned(),
                        line,
                        side,
                        detail: format!(
                            "RegisterKeyMapping(\"{cmd}\", ..., \"{mapper}\", \"{key}\")"
                        ),
                    };
                    if !key.trim().is_empty() {
                        facts
                            .keybinds_by_key
                            .entry((
                                mapper.trim().to_ascii_lowercase(),
                                key.trim().to_ascii_lowercase(),
                            ))
                            .or_default()
                            .push(KeybindRegistration {
                                command: cmd.clone(),
                                mapper: mapper.clone(),
                                key: key.clone(),
                                owner: owner.clone(),
                            });
                    }
                    if !cmd.trim().is_empty() {
                        facts
                            .keybinds_by_cmd
                            .entry(cmd.trim().to_ascii_lowercase())
                            .or_default()
                            .push(KeybindRegistration {
                                command: cmd,
                                mapper,
                                key,
                                owner,
                            });
                    }
                }
                (c, m, k) => {
                    // Still record literal command if command is static even when key is dynamic.
                    if let ArgResolution::Literal(ref cmd) = c
                        && !cmd.trim().is_empty()
                    {
                        let key_preview = match &k {
                            ArgResolution::Literal(v) => format!("\"{v}\""),
                            ArgResolution::Dynamic(e) => e.clone(),
                            ArgResolution::LiteralList(v) => v.join(","),
                        };
                        facts
                            .keybinds_by_cmd
                            .entry(cmd.trim().to_ascii_lowercase())
                            .or_default()
                            .push(KeybindRegistration {
                                command: cmd.clone(),
                                mapper: String::new(),
                                key: key_preview.clone(),
                                owner: ConflictOwner {
                                    resource: res.name.clone(),
                                    file: rel_file.to_owned(),
                                    line,
                                    side,
                                    detail: format!(
                                        "RegisterKeyMapping(\"{cmd}\", ..., {key_preview})"
                                    ),
                                },
                            });
                    }
                    if res.is_target {
                        let desc = format!(
                            "RegisterKeyMapping({}, ..., {}, {})",
                            preview_res(&c),
                            preview_res(&m),
                            preview_res(&k)
                        );
                        emit_unknown_registration(
                            report,
                            res,
                            rel_file,
                            line,
                            side,
                            "RegisterKeyMapping",
                            &desc,
                        );
                    }
                }
            }
        }
        // Exclusive Server RPC Callbacks
        "RegisterServerCallback"
        | "lib.callback.register"
        | "ESX.RegisterServerCallback"
        | "QBCore.Functions.CreateCallback"
        | "Compat.Callback.register" => {
            let Some(first) = args.first() else { return };
            match resolve_string_arg(first) {
                ArgResolution::Literal(cb_name) => {
                    facts
                        .server_callbacks
                        .entry(cb_name.to_ascii_lowercase())
                        .or_default()
                        .push(ConflictOwner {
                            resource: res.name.clone(),
                            file: rel_file.to_owned(),
                            line,
                            side,
                            detail: format!("{joined}(\"{cb_name}\", ...)"),
                        });
                }
                ArgResolution::Dynamic(_) | ArgResolution::LiteralList(_) => {
                    if res.is_target {
                        let shown = format_tokens_preview(first);
                        emit_unknown_registration(
                            report,
                            res,
                            rel_file,
                            line,
                            side,
                            &joined,
                            &format!("{joined}({shown}, ...)"),
                        );
                    }
                }
            }
        }
        // Resource-scoped NUI Callbacks
        "RegisterNUICallback" | "RegisterNuiCallback" => {
            let Some(first) = args.first() else { return };
            match resolve_string_arg(first) {
                ArgResolution::Literal(cb_name) => {
                    facts
                        .nui_callbacks
                        .entry((res.name.clone(), cb_name.to_ascii_lowercase()))
                        .or_default()
                        .push(ConflictOwner {
                            resource: res.name.clone(),
                            file: rel_file.to_owned(),
                            line,
                            side,
                            detail: format!("{joined}(\"{cb_name}\", ...)"),
                        });
                }
                ArgResolution::Dynamic(_) | ArgResolution::LiteralList(_) => {
                    if res.is_target {
                        let shown = format_tokens_preview(first);
                        emit_unknown_registration(
                            report,
                            res,
                            rel_file,
                            line,
                            side,
                            &joined,
                            &format!("{joined}({shown}, ...)"),
                        );
                    }
                }
            }
        }
        // Legitimate shared pub/sub event listeners (NEVER treated as conflicts!)
        "AddEventHandler"
        | "RegisterNetEvent"
        | "RegisterServerEvent"
        | "Compat.RegisterNetEvent" => {
            let Some(first) = args.first() else { return };
            if let ArgResolution::Literal(event_name) = resolve_string_arg(first) {
                facts
                    .event_listeners
                    .entry((event_name.clone(), side))
                    .or_default()
                    .push(ConflictOwner {
                        resource: res.name.clone(),
                        file: rel_file.to_owned(),
                        line,
                        side,
                        detail: format!("{joined}(\"{event_name}\", ...)"),
                    });
            }
        }
        _ => {}
    }
}

fn preview_res(r: &ArgResolution) -> String {
    match r {
        ArgResolution::Literal(s) => format!("\"{s}\""),
        ArgResolution::LiteralList(v) => format!("[{}]", v.join(", ")),
        ArgResolution::Dynamic(e) => e.clone(),
    }
}

fn record_command(
    facts: &mut CollectedScriptFacts,
    res: &LoadedResource,
    rel_file: &str,
    line: usize,
    side: ConflictSide,
    api: &str,
    cmd: String,
) {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return;
    }
    facts
        .commands
        .entry(trimmed.to_ascii_lowercase())
        .or_default()
        .push(CommandRegistration {
            original_name: trimmed.to_owned(),
            owner: ConflictOwner {
                resource: res.name.clone(),
                file: rel_file.to_owned(),
                line,
                side,
                detail: format!("{api}(\"{trimmed}\", ...)"),
            },
        });
}

fn emit_unknown_registration(
    report: &mut ConflictReport,
    res: &LoadedResource,
    rel_file: &str,
    line: usize,
    side: ConflictSide,
    api: &str,
    snippet: &str,
) {
    report.diagnostics.push(ConflictDiagnostic {
        kind: ConflictKind::UnresolvedDynamicRegistration,
        severity: ConflictSeverity::Unknown,
        code: ConflictKind::UnresolvedDynamicRegistration.code().to_owned(),
        identifier: format!("{api}@{}/{rel_file}:{line}", res.name),
        message: format!(
            "UNKNOWN: dynamic {api} registration '{snippet}' cannot be statically resolved for conflict checking"
        ),
        remediation:
            "Use a static string literal for registration names/keys where possible, or audit dynamic registrations manually."
                .to_owned(),
        owners: vec![ConflictOwner {
            resource: res.name.clone(),
            file: rel_file.to_owned(),
            line,
            side,
            detail: snippet.to_owned(),
        }],
    });
}

// ---------------------------------------------------------------------------
// 6. Conflict checks on collected script facts
// ---------------------------------------------------------------------------

fn check_duplicate_commands(
    facts: &CollectedScriptFacts,
    target_names: &BTreeSet<String>,
    report: &mut ConflictReport,
) {
    for (cmd_lower, regs) in &facts.commands {
        if regs.len() < 2 {
            continue;
        }
        // Check overlapping sides (Server vs Client commands with same name don't collide in separate VMs;
        // Shared overlaps with both).
        let mut conflicting: Vec<&CommandRegistration> = Vec::new();
        for (i, a) in regs.iter().enumerate() {
            let collides = regs
                .iter()
                .enumerate()
                .any(|(j, b)| i != j && a.owner.side.overlaps(b.owner.side));
            if collides {
                conflicting.push(a);
            }
        }
        if conflicting.len() < 2
            || !conflicting
                .iter()
                .any(|r| target_names.contains(&r.owner.resource))
        {
            continue;
        }
        let display_name = &conflicting[0].original_name;
        let distinct_resources: BTreeSet<&str> = conflicting
            .iter()
            .map(|r| r.owner.resource.as_str())
            .collect();
        let scope = if distinct_resources.len() > 1 {
            format!("across {} resources", distinct_resources.len())
        } else {
            format!(
                "multiple times inside resource '{}'",
                conflicting[0].owner.resource
            )
        };
        report.diagnostics.push(ConflictDiagnostic {
            kind: ConflictKind::DuplicateCommand,
            severity: ConflictSeverity::Error,
            code: ConflictKind::DuplicateCommand.code().to_owned(),
            identifier: cmd_lower.clone(),
            message: format!(
                "duplicate command '/{display_name}' registered {} times {scope}",
                conflicting.len()
            ),
            remediation: format!(
                "Rename or namespace one of the '/{display_name}' commands (e.g. '/<resource>_{cmd_lower}') or remove the duplicate registration."
            ),
            owners: conflicting.into_iter().map(|r| r.owner.clone()).collect(),
        });
    }
}

fn check_conflicting_keybinds(
    facts: &CollectedScriptFacts,
    target_names: &BTreeSet<String>,
    report: &mut ConflictReport,
) {
    // Same (mapper, default_key) bound multiple times.
    for ((mapper, key), regs) in &facts.keybinds_by_key {
        if regs.len() < 2
            || !regs
                .iter()
                .any(|r| target_names.contains(&r.owner.resource))
        {
            continue;
        }
        let cmds: Vec<&str> = regs.iter().map(|r| r.command.as_str()).collect();
        report.diagnostics.push(ConflictDiagnostic {
            kind: ConflictKind::ConflictingKeybind,
            severity: ConflictSeverity::Error,
            code: ConflictKind::ConflictingKeybind.code().to_owned(),
            identifier: format!("{mapper}:{key}"),
            message: format!(
                "conflicting default keybind '{mapper}:{key}' claimed by {} bindings ({})",
                regs.len(),
                cmds.join(", ")
            ),
            remediation: format!(
                "Assign distinct default keys for '{mapper}:{key}' in RegisterKeyMapping or leave secondary bindings unbound (\"\")."
            ),
            owners: regs.iter().map(|r| r.owner.clone()).collect(),
        });
    }

    // Same action command name registered in multiple RegisterKeyMapping calls.
    for (cmd_lower, regs) in &facts.keybinds_by_cmd {
        if regs.len() < 2
            || !regs
                .iter()
                .any(|r| target_names.contains(&r.owner.resource))
        {
            continue;
        }
        let keys: Vec<String> = regs
            .iter()
            .map(|r| {
                if r.mapper.is_empty() {
                    r.key.clone()
                } else {
                    format!("{}:{}", r.mapper, r.key)
                }
            })
            .collect();
        report.diagnostics.push(ConflictDiagnostic {
            kind: ConflictKind::ConflictingKeybind,
            severity: ConflictSeverity::Error,
            code: ConflictKind::ConflictingKeybind.code().to_owned(),
            identifier: format!("keybind-cmd:{cmd_lower}"),
            message: format!(
                "RegisterKeyMapping action '{}' registered {} times ({})",
                regs[0].command,
                regs.len(),
                keys.join(", ")
            ),
            remediation: format!(
                "Keep a single RegisterKeyMapping registration for action '{}'.",
                regs[0].command
            ),
            owners: regs.iter().map(|r| r.owner.clone()).collect(),
        });
    }
}

fn check_exclusive_callbacks(
    facts: &CollectedScriptFacts,
    target_names: &BTreeSet<String>,
    report: &mut ConflictReport,
) {
    for (cb_lower, owners) in &facts.server_callbacks {
        if owners.len() < 2 || !owners.iter().any(|o| target_names.contains(&o.resource)) {
            continue;
        }
        report.diagnostics.push(ConflictDiagnostic {
            kind: ConflictKind::ExclusiveCallbackCollision,
            severity: ConflictSeverity::Error,
            code: ConflictKind::ExclusiveCallbackCollision.code().to_owned(),
            identifier: cb_lower.clone(),
            message: format!(
                "exclusive server callback '{}' registered {} times; later registration overwrites earlier handler",
                cb_lower,
                owners.len()
            ),
            remediation: format!(
                "Namespace callback names with the owning resource prefix (e.g. '<resource>:{cb_lower}') and remove duplicate handlers."
            ),
            owners: owners.clone(),
        });
    }
}

fn check_nui_callback_collisions(
    facts: &CollectedScriptFacts,
    target_names: &BTreeSet<String>,
    report: &mut ConflictReport,
) {
    for ((res_name, cb_lower), owners) in &facts.nui_callbacks {
        if owners.len() < 2 || !target_names.contains(res_name) {
            continue;
        }
        report.diagnostics.push(ConflictDiagnostic {
            kind: ConflictKind::NuiRegistrationConflict,
            severity: ConflictSeverity::Error,
            code: ConflictKind::NuiRegistrationConflict.code().to_owned(),
            identifier: format!("{res_name}:nui:{cb_lower}"),
            message: format!(
                "duplicate NUI callback '{cb_lower}' registered {} times inside resource '{res_name}'",
                owners.len()
            ),
            remediation: format!(
                "Keep a single RegisterNUICallback(\"{cb_lower}\", ...) handler inside '{res_name}'."
            ),
            owners: owners.clone(),
        });
    }
}

fn check_missing_exports(
    loaded: &[LoadedResource],
    by_name: &BTreeMap<String, usize>,
    facts: &CollectedScriptFacts,
    target_names: &BTreeSet<String>,
    report: &mut ConflictReport,
) {
    let has_compat_framework = by_name.contains_key("americasm-compat-framework");
    let has_mysql_compat = by_name.contains_key("americasm-mysql");

    for call in &facts.export_calls {
        if !target_names.contains(&call.owner.resource) {
            continue;
        }

        // Virtual compat aliases provided by installed first-party bridge resources.
        if is_virtual_compat_export(
            &call.target_resource,
            &call.export_name,
            call.owner.side,
            has_compat_framework,
            has_mysql_compat,
        ) {
            continue;
        }

        let Some(&target_idx) = by_name.get(&call.target_resource) else {
            report.diagnostics.push(ConflictDiagnostic {
                kind: ConflictKind::MissingExport,
                severity: ConflictSeverity::Error,
                code: ConflictKind::MissingExport.code().to_owned(),
                identifier: format!("{}:{}", call.target_resource, call.export_name),
                message: format!(
                    "resource '{}' calls export '{}:{}', but target resource '{}' was not found",
                    call.owner.resource,
                    call.target_resource,
                    call.export_name,
                    call.target_resource
                ),
                remediation: format!(
                    "Install resource '{}' (and add it to [resource].dependencies) or fix the target resource name.",
                    call.target_resource
                ),
                owners: vec![call.owner.clone()],
            });
            continue;
        };

        let target_res = &loaded[target_idx];
        let export_found = facts
            .declared_exports
            .get(&call.target_resource)
            .is_some_and(|set| {
                set.iter()
                    .any(|(name, exp_side)| name == &call.export_name && exp_side.overlaps(call.owner.side))
            });

        if !export_found {
            if facts
                .dynamic_export_providers
                .contains(&call.target_resource)
            {
                report.diagnostics.push(ConflictDiagnostic {
                    kind: ConflictKind::UnresolvedDynamicRegistration,
                    severity: ConflictSeverity::Unknown,
                    code: ConflictKind::UnresolvedDynamicRegistration.code().to_owned(),
                    identifier: format!("{}:{}", call.target_resource, call.export_name),
                    message: format!(
                        "UNKNOWN: export '{}:{}' called by '{}' could not be verified because '{}' registers exports dynamically",
                        call.target_resource,
                        call.export_name,
                        call.owner.resource,
                        call.target_resource
                    ),
                    remediation: format!(
                        "Declare '{}' under [exports] in {}/resource.toml for static verification.",
                        call.export_name, call.target_resource
                    ),
                    owners: vec![call.owner.clone()],
                });
            } else {
                let export_key = if call.owner.side == ConflictSide::Client {
                    "client"
                } else {
                    "server"
                };
                let target_line =
                    find_manifest_line(&target_res.raw_manifest, "exports", export_key);
                report.diagnostics.push(ConflictDiagnostic {
                    kind: ConflictKind::MissingExport,
                    severity: ConflictSeverity::Error,
                    code: ConflictKind::MissingExport.code().to_owned(),
                    identifier: format!("{}:{}", call.target_resource, call.export_name),
                    message: format!(
                        "missing export '{}': '{}' calls {}:{}, which is not exported on side '{}'",
                        call.export_name,
                        call.owner.resource,
                        call.target_resource,
                        call.export_name,
                        call.owner.side.as_str()
                    ),
                    remediation: format!(
                        "Register exports(\"{}\", ...) and declare it in {}/resource.toml [exports], or fix the call site.",
                        call.export_name, call.target_resource
                    ),
                    owners: vec![
                        call.owner.clone(),
                        ConflictOwner {
                            resource: target_res.name.clone(),
                            file: "resource.toml".to_owned(),
                            line: target_line,
                            side: ConflictSide::Manifest,
                            detail: format!("missing export '{}'", call.export_name),
                        },
                    ],
                });
            }
        }
    }
}

fn is_virtual_compat_export(
    target_resource: &str,
    export_name: &str,
    caller_side: ConflictSide,
    has_compat_framework: bool,
    has_mysql_compat: bool,
) -> bool {
    if has_compat_framework
        && ((target_resource == "es_extended" && export_name == "getSharedObject")
            || (target_resource == "qb-core" && export_name == "GetCoreObject")
            // Every `exports.qbx_core:*` call is answered inside the caller's VM by framework.lua.
            || target_resource == "qbx_core")
    {
        return true;
    }

    if has_mysql_compat && caller_side.overlaps(ConflictSide::Server) {
        match target_resource {
            "oxmysql" => {
                if matches!(
                    export_name,
                    "ready" | "execute" | "executeSync" | "fetch" | "fetchSync"
                ) {
                    return true;
                }
                for base in [
                    "query",
                    "single",
                    "scalar",
                    "insert",
                    "update",
                    "prepare",
                    "rawExecute",
                    "transaction",
                ] {
                    if export_name == base
                        || export_name
                            .strip_prefix(base)
                            .is_some_and(|suffix| suffix == "_async" || suffix == "Sync")
                    {
                        return true;
                    }
                }
            }
            "mysql-async" => {
                return matches!(
                    export_name,
                    "mysql_execute"
                        | "mysql_fetch_all"
                        | "mysql_fetch_scalar"
                        | "mysql_insert"
                        | "mysql_transaction"
                        | "mysql_store"
                        | "is_ready"
                );
            }
            "ghmattimysql" => {
                return matches!(
                    export_name,
                    "execute"
                        | "executeSync"
                        | "scalar"
                        | "scalarSync"
                        | "transaction"
                        | "transactionSync"
                        | "store"
                );
            }
            _ => {}
        }
    }

    false
}

fn collect_shared_event_listeners(
    facts: &CollectedScriptFacts,
    target_names: &BTreeSet<String>,
    report: &mut ConflictReport,
) {
    for ((event_name, side), owners) in &facts.event_listeners {
        let distinct_resources: BTreeSet<&str> =
            owners.iter().map(|o| o.resource.as_str()).collect();
        if distinct_resources.len() >= 2
            && owners.iter().any(|o| target_names.contains(&o.resource))
        {
            report.shared_events.push(SharedEventSummary {
                event_name: event_name.clone(),
                side: *side,
                owners: owners.clone(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("am_conflict_test_{tag}_{nanos}"));
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    fn write_res(root: &Path, folder: &str, toml: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = root.join(folder);
        fs::create_dir_all(&dir).expect("mkdir res");
        fs::write(dir.join("resource.toml"), toml).expect("write toml");
        for (rel, body) in files {
            let p = dir.join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).expect("mkdir parent");
            }
            fs::write(p, body).expect("write file");
        }
        dir
    }

    #[test]
    fn detects_duplicate_command_with_exact_file_and_line() {
        let root = tmp_root("dup_cmd");
        write_res(
            &root,
            "alpha",
            "[resource]\napi_version = 2\nname = \"alpha\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\"]\n",
            &[("server/main.lua", "-- comment\nRegisterCommand('revive', function() end, false)\n")],
        );
        write_res(
            &root,
            "beta",
            "[resource]\napi_version = 2\nname = \"beta\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\"]\n",
            &[(
                "server/main.lua",
                "-- line 1\n-- line 2\nRegisterCommand(\"REVIVE\", function() end, false)\n",
            )],
        );

        let report = detect_conflicts_in_path(&root, None).expect("scan");
        assert_eq!(report.error_count(), 1);
        let d = &report.diagnostics[0];
        assert_eq!(d.kind, ConflictKind::DuplicateCommand);
        assert_eq!(d.identifier, "revive");
        assert_eq!(d.owners.len(), 2);
        assert_eq!(d.owners[0].resource, "alpha");
        assert_eq!(d.owners[0].line, 2);
        assert_eq!(d.owners[1].resource, "beta");
        assert_eq!(d.owners[1].line, 3);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_conflicting_keybinds_and_ignores_comments() {
        let root = tmp_root("keybind");
        write_res(
            &root,
            "res-a",
            "[resource]\napi_version = 2\nname = \"res-a\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client.lua\"]\n",
            &[(
                "client.lua",
                "-- RegisterKeyMapping('+fake', 'Ignored', 'keyboard', 'F5')\nRegisterKeyMapping('+open_a', 'Open A', 'keyboard', 'F5')\n",
            )],
        );
        write_res(
            &root,
            "res-b",
            "[resource]\napi_version = 2\nname = \"res-b\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client.lua\"]\n",
            &[(
                "client.lua",
                "RegisterKeyMapping('+open_b', 'Open B', 'KEYBOARD', 'f5')\n",
            )],
        );

        let report = detect_conflicts_in_path(&root, None).expect("scan");
        assert_eq!(report.error_count(), 1);
        assert_eq!(report.diagnostics[0].kind, ConflictKind::ConflictingKeybind);
        assert_eq!(report.diagnostics[0].identifier, "keyboard:f5");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_exclusive_server_callback_collision() {
        let root = tmp_root("cb");
        write_res(
            &root,
            "shop-a",
            "[resource]\napi_version = 2\nname = \"shop-a\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"s.lua\"]\n",
            &[("s.lua", "RegisterServerCallback('shop:price', function() return 1 end)\n")],
        );
        write_res(
            &root,
            "shop-b",
            "[resource]\napi_version = 2\nname = \"shop-b\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"s.lua\"]\n",
            &[("s.lua", "lib.callback.register('shop:price', function() return 2 end)\n")],
        );

        let report = detect_conflicts_in_path(&root, None).expect("scan");
        assert_eq!(report.error_count(), 1);
        assert_eq!(
            report.diagnostics[0].kind,
            ConflictKind::ExclusiveCallbackCollision
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn distinguishes_shared_event_listeners_from_conflicts() {
        let root = tmp_root("shared_events");
        write_res(
            &root,
            "listener-a",
            "[resource]\napi_version = 2\nname = \"listener-a\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"s.lua\"]\n",
            &[("s.lua", "AddEventHandler('playerJoining', function() end)\n")],
        );
        write_res(
            &root,
            "listener-b",
            "[resource]\napi_version = 2\nname = \"listener-b\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"s.lua\"]\n",
            &[("s.lua", "AddEventHandler('playerJoining', function() end)\n")],
        );

        let report = detect_conflicts_in_path(&root, None).expect("scan");
        assert_eq!(report.error_count(), 0);
        assert_eq!(report.exit_code(false, false), ConflictExitCode::Clean);
        assert_eq!(report.shared_events.len(), 1);
        assert_eq!(report.shared_events[0].event_name, "playerJoining");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn flags_dynamically_unresolved_registrations_as_unknown() {
        let root = tmp_root("unknown_dyn");
        write_res(
            &root,
            "dyn-res",
            "[resource]\napi_version = 2\nname = \"dyn-res\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"s.lua\"]\n",
            &[("s.lua", "local cmd = 'foo'\nRegisterCommand(cmd, function() end, false)\n")],
        );

        let report = detect_conflicts_in_path(&root, None).expect("scan");
        assert_eq!(report.error_count(), 0);
        assert_eq!(report.unknown_count(), 1);
        assert_eq!(
            report.diagnostics[0].kind,
            ConflictKind::UnresolvedDynamicRegistration
        );
        assert_eq!(report.diagnostics[0].severity, ConflictSeverity::Unknown);
        assert_eq!(report.exit_code(false, false), ConflictExitCode::Clean);
        assert_eq!(
            report.exit_code(true, false),
            ConflictExitCode::StrictPolicyFailed
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_circular_deps_version_conflicts_missing_exports_names_and_nui() {
        let root = tmp_root("all_kinds");
        write_res(
            &root,
            "lib-base",
            "[resource]\napi_version = 2\nname = \"lib-base\"\nversion = \"1.5.0\"\n[exports]\nserver = [{ name = \"Ping\", params = [], returns = \"boolean\" }]\n",
            &[],
        );
        write_res(
            &root,
            "cyc-a",
            "[resource]\napi_version = 2\nname = \"cyc-a\"\nversion = \"1.0.0\"\ndependencies = [\"cyc-b\", \"lib-base >= 2.0.0\"]\n[scripts]\nserver = [\"s.lua\"]\n[nui]\nloadscreen = \"ui/a.html\"\nlayer = \"loading\"\n",
            &[
                ("s.lua", "exports[\"lib-base\"]:MissingFn()\nRegisterNUICallback(\"close\", function() end)\nRegisterNUICallback(\"close\", function() end)\n"),
                ("ui/a.html", "<!doctype html><html><body>A</body></html>"),
            ],
        );
        write_res(
            &root,
            "cyc-b",
            "[resource]\napi_version = 2\nname = \"cyc-b\"\nversion = \"1.0.0\"\ndependencies = [\"cyc-a\", \"lib-base < 2.0.0\"]\n[nui]\nloadscreen = \"ui/b.html\"\nlayer = \"loading\"\n",
            &[("ui/b.html", "<!doctype html><html><body>B</body></html>")],
        );
        write_res(
            &root,
            "dup-name-copy",
            "[resource]\napi_version = 2\nname = \"lib-base\"\nversion = \"1.5.0\"\n",
            &[],
        );

        let report = detect_conflicts_in_path(&root, None).expect("scan");
        let kinds: BTreeSet<ConflictKind> = report.diagnostics.iter().map(|d| d.kind).collect();
        assert!(kinds.contains(&ConflictKind::ConflictingResourceName));
        assert!(kinds.contains(&ConflictKind::CircularDependency));
        assert!(kinds.contains(&ConflictKind::DependencyVersionConflict));
        assert!(kinds.contains(&ConflictKind::MissingExport));
        assert!(kinds.contains(&ConflictKind::NuiRegistrationConflict));

        let json = report.to_json();
        assert!(json.contains("\"schema_version\":1"));
        assert!(json.contains("\"conflicting_resource_name\""));
        assert!(json.contains("\"circular_dependency\""));
        assert!(json.contains("\"dependency_version_conflict\""));
        assert!(json.contains("\"missing_export\""));
        assert!(json.contains("\"nui_registration_conflict\""));
        assert_eq!(
            report.exit_code(false, false),
            ConflictExitCode::ConflictsDetected
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn semver_interval_intersection_catches_impossible_ranges() {
        let a = SemverReq::parse(">= 2.0.0").unwrap();
        let b = SemverReq::parse("< 2.0.0").unwrap();
        assert!(!semver_requirements_satisfiable(&[&a, &b]));

        let c = SemverReq::parse("^1.2.0").unwrap();
        let d = SemverReq::parse(">= 1.5.0, < 2.0.0").unwrap();
        assert!(semver_requirements_satisfiable(&[&c, &d]));

        let e = SemverReq::parse("^1.0.0").unwrap();
        let f = SemverReq::parse("^2.0.0").unwrap();
        assert!(!semver_requirements_satisfiable(&[&e, &f]));
    }

    #[test]
    fn preserves_utf8_literals_and_reports_resource_section_loadscreen_line_and_bad_toml() {
        let root = tmp_root("utf8_and_edges");
        write_res(
            &root,
            "utf8-a",
            "[resource]\napi_version = 2\nname = \"utf8-a\"\nversion = \"1.0.0\"\nloadscreen = \"ui/a.html\"\n[scripts]\nserver = [\"s.lua\"]\n",
            &[
                ("s.lua", "RegisterCommand('café', function() end, false)\n"),
                ("ui/a.html", "<!doctype html><html><body>A</body></html>"),
            ],
        );
        write_res(
            &root,
            "utf8-b",
            "[resource]\napi_version = 2\nname = \"utf8-b\"\nversion = \"1.0.0\"\n[nui]\nloadscreen = \"ui/b.html\"\n[scripts]\nserver = [\"s.lua\"]\n",
            &[
                ("s.lua", "RegisterCommand('café', function() end, false)\n"),
                ("ui/b.html", "<!doctype html><html><body>B</body></html>"),
            ],
        );
        write_res(&root, "broken-toml", "not valid toml line\n", &[]);

        let report = detect_conflicts_in_path(&root, None).expect("scan");
        let cmd_diag = report
            .diagnostics
            .iter()
            .find(|d| d.kind == ConflictKind::DuplicateCommand)
            .expect("utf8 command collision");
        assert_eq!(cmd_diag.identifier, "café");

        let ls_diag = report
            .diagnostics
            .iter()
            .find(|d| {
                d.kind == ConflictKind::NuiRegistrationConflict && d.identifier == "nui:loadscreen"
            })
            .expect("loadscreen collision");
        let a_owner = ls_diag
            .owners
            .iter()
            .find(|o| o.resource == "utf8-a")
            .expect("utf8-a owner");
        assert_eq!(a_owner.line, 5, "exact line of [resource].loadscreen");

        assert!(
            report.diagnostics.iter().any(|d| {
                d.severity == ConflictSeverity::Unknown
                    && d.identifier == "broken-toml/resource.toml"
            }),
            "unparseable manifest must be flagged as UNKNOWN rather than silently skipped"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn explicit_target_requires_a_readable_manifest() {
        let root = tmp_root("manifest_io");
        let scan = || detect_conflicts_in_dirs(std::slice::from_ref(&root), &Default::default());
        assert!(scan().unwrap_err().contains("resource.toml"));
        fs::write(root.join("resource.toml"), [0xff]).unwrap();
        assert!(scan().unwrap_err().contains("resource.toml"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unterminated_js_block_comment_emits_no_trailing_token() {
        let (tokens, truncated) = tokenize_script("/* unterminated comment ending with x", ScriptLang::Js);
        assert!(!truncated);
        assert!(
            tokens.is_empty(),
            "unterminated JS block comment must not leak trailing byte as token, got: {tokens:?}"
        );
    }

    #[test]
    fn symlink_escape_script_is_blocked_by_confinement() {
        let root = tmp_root("symlink_escape");
        let outside = root.join("outside.lua");
        fs::write(&outside, "RegisterCommand('leaked_cmd', function() end, false)\n")
            .expect("write outside");
        let res_dir = write_res(
            &root,
            "confined-res",
            "[resource]\napi_version = 2\nname = \"confined-res\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"escape.lua\"]\n",
            &[],
        );

        let link_path = res_dir.join("escape.lua");
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&outside, &link_path).is_ok();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &link_path).is_ok();

        if linked {
            // Also create a second resource with 'leaked_cmd' so if outside.lua were read, a conflict would fire.
            write_res(
                &root,
                "other-res",
                "[resource]\napi_version = 2\nname = \"other-res\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"s.lua\"]\n",
                &[("s.lua", "RegisterCommand('leaked_cmd', function() end, false)\n")],
            );
            let report = detect_conflicts_in_path(&root, None).expect("scan");
            assert_eq!(
                report.error_count(),
                0,
                "escaped symlink script must never be read into conflict facts"
            );
            assert!(
                report.diagnostics.iter().any(|d| {
                    d.severity == ConflictSeverity::Unknown
                        && d.identifier == "confined-res/escape.lua"
                }),
                "escaped symlink script must emit UNKNOWN containment diagnostic, got: {:?}",
                report.diagnostics
            );
        }

        let _ = fs::remove_dir_all(&root);
    }
}
