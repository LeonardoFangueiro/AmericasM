//! `resource.toml` manifest parser (V1 backward-compatible + V2 capabilities/imports/exports/semver)
//! and strict path-traversal containment validator.

use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::ResourceError;
use crate::typed_events::{
    EventDirection, TypedEventDraft, TypedEventsManifest, parse_typed_event_array,
};

/// Default manifest API version when `[resource].api_version` is omitted (V1 backward-compatible).
pub const DEFAULT_API_VERSION: u32 = 1;

/// Highest supported manifest API version.
pub const CURRENT_API_VERSION: u32 = 2;

/// Pure zero-dependency semantic version (`major.minor.patch`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Semver {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Semver {
    /// Parses `major.minor.patch` (ignoring optional `-prerelease` / `+build` suffixes).
    pub fn parse(raw: &str) -> Result<Self, ResourceError> {
        let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
        let core = trimmed.split(['-', '+']).next().unwrap_or("").trim();
        let mut parts = core.split('.');
        let major_s = parts
            .next()
            .ok_or_else(|| ResourceError::InvalidManifest(format!("invalid semver '{raw}'")))?;
        let minor_s = parts.next().ok_or_else(|| {
            ResourceError::InvalidManifest(format!("invalid semver '{raw}' (expected M.m.p)"))
        })?;
        let patch_s = parts.next().unwrap_or("0");
        if parts.next().is_some() {
            return Err(ResourceError::InvalidManifest(format!(
                "invalid semver '{raw}' (too many components)"
            )));
        }
        let major = major_s.parse::<u64>().map_err(|_| {
            ResourceError::InvalidManifest(format!("invalid semver major in '{raw}'"))
        })?;
        let minor = minor_s.parse::<u64>().map_err(|_| {
            ResourceError::InvalidManifest(format!("invalid semver minor in '{raw}'"))
        })?;
        let patch = patch_s.parse::<u64>().map_err(|_| {
            ResourceError::InvalidManifest(format!("invalid semver patch in '{raw}'"))
        })?;
        Ok(Self {
            major,
            minor,
            patch,
        })
    }
}

impl fmt::Display for Semver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Comparison operator supported in zero-dep semver ranges (`>=`, `<=`, `>`, `<`, `^`, exact).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum SemverOp {
    Exact,
    Ge,
    Gt,
    Le,
    Lt,
    Caret,
}

/// Single comparator within a [`SemverReq`] conjunction.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct SemverComparator {
    pub op: SemverOp,
    pub version: Semver,
}

impl SemverComparator {
    pub fn parse(raw: &str) -> Result<Self, ResourceError> {
        let s = raw.trim();
        if s.is_empty() {
            return Err(ResourceError::InvalidManifest(
                "empty semver comparator".to_owned(),
            ));
        }
        let (op, rest) = if let Some(r) = s.strip_prefix(">=") {
            (SemverOp::Ge, r)
        } else if let Some(r) = s.strip_prefix("<=") {
            (SemverOp::Le, r)
        } else if let Some(r) = s.strip_prefix('>') {
            (SemverOp::Gt, r)
        } else if let Some(r) = s.strip_prefix('<') {
            (SemverOp::Lt, r)
        } else if let Some(r) = s.strip_prefix('^') {
            (SemverOp::Caret, r)
        } else if let Some(r) = s.strip_prefix("==") {
            (SemverOp::Exact, r)
        } else if let Some(r) = s.strip_prefix('=') {
            (SemverOp::Exact, r)
        } else {
            (SemverOp::Exact, s)
        };
        let version = Semver::parse(rest.trim())?;
        Ok(Self { op, version })
    }

    pub fn matches(&self, candidate: Semver) -> bool {
        match self.op {
            SemverOp::Exact => candidate == self.version,
            SemverOp::Ge => candidate >= self.version,
            SemverOp::Gt => candidate > self.version,
            SemverOp::Le => candidate <= self.version,
            SemverOp::Lt => candidate < self.version,
            SemverOp::Caret => {
                if candidate < self.version {
                    return false;
                }
                if self.version.major > 0 {
                    candidate
                        < Semver {
                            major: self.version.major.saturating_add(1),
                            minor: 0,
                            patch: 0,
                        }
                } else if self.version.minor > 0 {
                    candidate
                        < Semver {
                            major: 0,
                            minor: self.version.minor.saturating_add(1),
                            patch: 0,
                        }
                } else {
                    candidate == self.version
                }
            }
        }
    }
}

/// Comma-separated conjunction of semver comparators (e.g. `">= 2.0.0, < 3.0.0"` or `"^1.2.0"`).
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct SemverReq {
    pub raw: String,
    pub comparators: Vec<SemverComparator>,
}

impl SemverReq {
    pub fn parse(raw: &str) -> Result<Self, ResourceError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ResourceError::InvalidManifest(
                "empty semver requirement".to_owned(),
            ));
        }
        let mut comparators = Vec::new();
        for piece in trimmed.split(',') {
            let p = piece.trim();
            if p.is_empty() {
                return Err(ResourceError::InvalidManifest(format!(
                    "empty comparator in semver requirement '{raw}'"
                )));
            }
            comparators.push(SemverComparator::parse(p)?);
        }
        Ok(Self {
            raw: trimmed.to_owned(),
            comparators,
        })
    }

    pub fn matches(&self, version: Semver) -> bool {
        self.comparators.iter().all(|c| c.matches(version))
    }
}

impl fmt::Display for SemverReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

/// Structured dependency entry parsed from `[resource].dependencies`:
/// accepts bare names (`"americasm-lib"`) or semver ranges (`"americasm-lib >= 2.0.0, < 3.0.0"`).
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct DependencySpec {
    pub name: String,
    pub version_req: Option<SemverReq>,
}

impl DependencySpec {
    pub fn bare(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version_req: None,
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ResourceError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ResourceError::InvalidResourceName(raw.to_owned()));
        }
        let split_idx = trimmed
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(trimmed.len());
        let name = trimmed[..split_idx].trim();
        validate_resource_name(name)?;
        let rest = trimmed[split_idx..].trim();
        let version_req = if rest.is_empty() {
            None
        } else {
            Some(SemverReq::parse(rest)?)
        };
        Ok(Self {
            name: name.to_owned(),
            version_req,
        })
    }
}

impl fmt::Display for DependencySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.version_req {
            Some(req) => write!(f, "{} {}", self.name, req.raw),
            None => f.write_str(&self.name),
        }
    }
}

impl PartialEq<&str> for DependencySpec {
    fn eq(&self, other: &&str) -> bool {
        self == *other
    }
}

impl PartialEq<str> for DependencySpec {
    fn eq(&self, other: &str) -> bool {
        match &self.version_req {
            None => self.name == other,
            Some(req) => other
                .strip_prefix(self.name.as_str())
                .and_then(|rest| rest.strip_prefix(' '))
                .is_some_and(|rest| rest == req.raw),
        }
    }
}

impl PartialEq<String> for DependencySpec {
    fn eq(&self, other: &String) -> bool {
        self == other.as_str()
    }
}

/// Fine-grained runtime capability gated by `[capabilities]` for `api_version >= 2` resources.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ResourceCapability {
    Db,
    Http,
    Nui,
    Stream,
    EntitySpawn,
    RoutingBuckets,
    AceMutate,
    /// Game volume, mute and resource sound playback for a player.
    Audio,
    /// Health, damage and death of the resource's own `ServerPed`s.
    PedDamage,
}

impl ResourceCapability {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Db => "db",
            Self::Http => "http",
            Self::Nui => "nui",
            Self::Stream => "stream",
            Self::EntitySpawn => "entity_spawn",
            Self::RoutingBuckets => "routing_buckets",
            Self::AceMutate => "ace_mutate",
            Self::Audio => "audio",
            Self::PedDamage => "ped_damage",
        }
    }
}

impl fmt::Display for ResourceCapability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Declarative fail-closed `[capabilities]` section in `resource.toml` (`api_version >= 2`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct CapabilitiesManifest {
    pub db: bool,
    pub http: bool,
    pub nui: bool,
    pub stream: bool,
    pub entity_spawn: bool,
    pub routing_buckets: bool,
    pub ace_mutate: bool,
    pub audio: bool,
    pub ped_damage: bool,
    /// Other resources may read this resource's KVP (`GetExternalKvp*`), read-only. Never part
    /// of `all_enabled`: KVP stays private to its resource unless the manifest says so.
    pub kvp_shared: bool,
}

impl CapabilitiesManifest {
    /// Returns a permissive capability set matching V1 (`api_version == 1`) semantics.
    pub const fn all_enabled() -> Self {
        Self {
            db: true,
            http: true,
            nui: true,
            stream: true,
            entity_spawn: true,
            routing_buckets: true,
            ace_mutate: true,
            audio: true,
            ped_damage: true,
            kvp_shared: false,
        }
    }

    pub const fn is_declared(&self, cap: ResourceCapability) -> bool {
        match cap {
            ResourceCapability::Db => self.db,
            ResourceCapability::Http => self.http,
            ResourceCapability::Nui => self.nui,
            ResourceCapability::Stream => self.stream,
            ResourceCapability::EntitySpawn => self.entity_spawn,
            ResourceCapability::RoutingBuckets => self.routing_buckets,
            ResourceCapability::AceMutate => self.ace_mutate,
            ResourceCapability::Audio => self.audio,
            ResourceCapability::PedDamage => self.ped_damage,
        }
    }
}

/// `[imports]` static cross-resource module imports (`@<declared_dep>/<rel_path>`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ImportsManifest {
    pub shared: Vec<String>,
    pub server: Vec<String>,
    pub client: Vec<String>,
}

impl ImportsManifest {
    pub fn is_empty(&self) -> bool {
        self.shared.is_empty() && self.server.is_empty() && self.client.is_empty()
    }
}

/// Single typed export signature declared under `[exports]` for LuaLS / Markdown docgen.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExportSignatureDoc {
    pub name: String,
    pub params: Vec<String>,
    pub returns: String,
    pub description: String,
}

/// `[exports]` typed export documentation metadata (`server` and `client`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExportsManifest {
    pub server: Vec<ExportSignatureDoc>,
    pub client: Vec<ExportSignatureDoc>,
}

/// What to do with type errors in a resource's TypeScript (`[typescript].check`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum TypeCheck {
    /// Print them and start the resource.
    #[default]
    Warn,
    /// Do not start the resource.
    Error,
    /// Do not look for them.
    Off,
}

/// `[typescript]`: how the `.ts` and `.tsx` scripts compile to Lua. Every key is optional.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TypeScriptManifest {
    pub check: TypeCheck,
    /// TypeScript's `strict` option.
    pub strict: bool,
    /// The function a JSX element in a `.tsx` script calls.
    pub jsx_factory: String,
}

impl Default for TypeScriptManifest {
    fn default() -> Self {
        Self {
            check: TypeCheck::Warn,
            strict: true,
            jsx_factory: "h".to_owned(),
        }
    }
}

/// Deterministic WebView2 NUI frame z-order layer (`[nui].layer`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum NuiLayer {
    Hud,
    Chat,
    #[default]
    Modal,
    Loading,
}

impl NuiLayer {
    pub fn parse(raw: &str) -> Result<Self, ResourceError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "hud" => Ok(Self::Hud),
            "chat" => Ok(Self::Chat),
            "modal" => Ok(Self::Modal),
            "loading" => Ok(Self::Loading),
            other => Err(ResourceError::InvalidManifest(format!(
                "invalid [nui].layer '{other}' (expected 'hud', 'chat', 'modal', or 'loading')"
            ))),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hud => "hud",
            Self::Chat => "chat",
            Self::Modal => "modal",
            Self::Loading => "loading",
        }
    }

    pub const fn z_index(self) -> u32 {
        match self {
            Self::Hud => 100,
            Self::Chat => 200,
            Self::Modal => 300,
            Self::Loading => 900,
        }
    }
}

/// Top-level `[resource]` metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResourceMeta {
    pub api_version: u32,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub dependencies: Vec<DependencySpec>,
    pub provides: Vec<String>,
}

impl Default for ResourceMeta {
    fn default() -> Self {
        Self {
            api_version: DEFAULT_API_VERSION,
            name: String::new(),
            version: String::new(),
            author: String::new(),
            description: String::new(),
            dependencies: Vec::new(),
            provides: Vec::new(),
        }
    }
}

impl ResourceMeta {
    /// Returns `true` if `dep_name` is explicitly declared in `[resource].dependencies`.
    pub fn has_dependency(&self, dep_name: &str) -> bool {
        self.dependencies.iter().any(|d| d.name == dep_name)
    }
}

/// `[scripts]` lists of shared, server, and client script files.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ScriptsManifest {
    pub shared: Vec<String>,
    pub server: Vec<String>,
    pub client: Vec<String>,
}

/// Privacy classification declared under `[nui].privacy` for F07 Streamer Mode.
///
/// Defaults to [`NuiPrivacyClass::Unclassified`], which Streamer Mode hides by default until the
/// resource explicitly classifies its surface or the player opts in.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum NuiPrivacyClass {
    #[default]
    Unclassified,
    Safe,
    Sensitive,
}

impl NuiPrivacyClass {
    pub fn parse(raw: &str) -> Result<Self, ResourceError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "unclassified" | "unknown" | "" => Ok(Self::Unclassified),
            "safe" | "public" => Ok(Self::Safe),
            "sensitive" | "private" | "redacted" => Ok(Self::Sensitive),
            other => Err(ResourceError::InvalidManifest(format!(
                "invalid [nui].privacy '{other}' (expected 'unclassified', 'safe', or 'sensitive')"
            ))),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unclassified => "unclassified",
            Self::Safe => "safe",
            Self::Sensitive => "sensitive",
        }
    }
}

/// Maximum number of HUD widgets a single resource manifest may declare under `[hud].widgets`.
pub const MAX_MANIFEST_HUD_WIDGETS: usize = 32;

/// 9-point viewport anchor declared under `[hud].widgets` for F04 Movable HUD Widgets.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum HudAnchorManifest {
    #[default]
    TopLeft,
    TopCenter,
    TopRight,
    MiddleLeft,
    Center,
    MiddleRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

impl HudAnchorManifest {
    pub fn parse(raw: &str) -> Result<Self, ResourceError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "top-left" | "top_left" | "topleft" | "tl" => Ok(Self::TopLeft),
            "top-center" | "top_center" | "topcenter" | "tc" => Ok(Self::TopCenter),
            "top-right" | "top_right" | "topright" | "tr" => Ok(Self::TopRight),
            "middle-left" | "middle_left" | "middleleft" | "ml" => Ok(Self::MiddleLeft),
            "center" | "middle-center" | "middle_center" | "mc" => Ok(Self::Center),
            "middle-right" | "middle_right" | "middleright" | "mr" => Ok(Self::MiddleRight),
            "bottom-left" | "bottom_left" | "bottomleft" | "bl" => Ok(Self::BottomLeft),
            "bottom-center" | "bottom_center" | "bottomcenter" | "bc" => Ok(Self::BottomCenter),
            "bottom-right" | "bottom_right" | "bottomright" | "br" => Ok(Self::BottomRight),
            other => Err(ResourceError::InvalidManifest(format!(
                "invalid [hud].widgets anchor '{other}'"
            ))),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TopLeft => "top-left",
            Self::TopCenter => "top-center",
            Self::TopRight => "top-right",
            Self::MiddleLeft => "middle-left",
            Self::Center => "center",
            Self::MiddleRight => "middle-right",
            Self::BottomLeft => "bottom-left",
            Self::BottomCenter => "bottom-center",
            Self::BottomRight => "bottom-right",
        }
    }
}

/// Collapse behavior declared under `[hud].widgets` for F04 Movable HUD Widgets.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum HudCollapsePolicyManifest {
    #[default]
    Never,
    CollapseOnPause,
    CollapseOnCreator,
    CollapseOnLowSpace,
    AutoHideWhenIdle,
}

impl HudCollapsePolicyManifest {
    pub fn parse(raw: &str) -> Result<Self, ResourceError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "never" | "none" => Ok(Self::Never),
            "collapse-on-pause" | "collapse_on_pause" | "pause" => Ok(Self::CollapseOnPause),
            "collapse-on-creator" | "collapse_on_creator" | "creator" => {
                Ok(Self::CollapseOnCreator)
            }
            "collapse-on-low-space" | "collapse_on_low_space" | "low-space" | "low_space" => {
                Ok(Self::CollapseOnLowSpace)
            }
            "auto-hide-when-idle" | "auto_hide_when_idle" | "idle" => Ok(Self::AutoHideWhenIdle),
            other => Err(ResourceError::InvalidManifest(format!(
                "invalid [hud].widgets collapse_policy '{other}'"
            ))),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::CollapseOnPause => "collapse-on-pause",
            Self::CollapseOnCreator => "collapse-on-creator",
            Self::CollapseOnLowSpace => "collapse-on-low-space",
            Self::AutoHideWhenIdle => "auto-hide-when-idle",
        }
    }
}

/// Single movable HUD widget declaration under `[hud].widgets`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HudWidgetManifest {
    pub id: String,
    pub label: String,
    pub anchor: HudAnchorManifest,
    pub min_width: u32,
    pub min_height: u32,
    pub default_width: u32,
    pub default_height: u32,
    pub collapse_policy: HudCollapsePolicyManifest,
    pub priority: u8,
    pub allow_hide: bool,
}

/// `[hud]` movable widget declarations for F04 Customizable HUD.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HudManifest {
    pub widgets: Vec<HudWidgetManifest>,
}

/// `[nui]` UI page, loading screen, layer, cursor policy, privacy class, and static web asset declarations.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NuiManifest {
    pub page: Option<String>,
    pub loadscreen: Option<String>,
    pub loadscreen_manual_shutdown: bool,
    pub layer: NuiLayer,
    pub cursor_allowed: bool,
    pub privacy: NuiPrivacyClass,
    pub files: Vec<String>,
    /// `lazy = true`: the page is registered when the resource starts and loads on first use
    /// (a message to it, a focus request, a reload). Default `false`: it loads at start.
    pub lazy: bool,
    /// `callback_strict_mode`: whether only this resource's own pages may call its NUI
    /// callbacks. `None` (unset) means on.
    pub callback_strict_mode: Option<bool>,
}

impl NuiManifest {
    /// NUI callback strict mode: on unless the manifest turned it off.
    pub fn strict_callbacks(&self) -> bool {
        self.callback_strict_mode.unwrap_or(true)
    }
}

/// `[stream]` custom asset files delivered to clients.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StreamManifest {
    pub assets: Vec<String>,
    /// Folders whose files are all streamed (FiveM `stream/` convention). The server expands
    /// them into `assets` when it indexes the resource, so new files only need a refresh.
    pub dirs: Vec<String>,
}

/// Complete parsed `resource.toml` manifest.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ResourceManifest {
    pub resource: ResourceMeta,
    pub capabilities: CapabilitiesManifest,
    pub imports: ImportsManifest,
    pub scripts: ScriptsManifest,
    pub nui: NuiManifest,
    pub hud: HudManifest,
    pub stream: StreamManifest,
    pub exports: ExportsManifest,
    pub events: TypedEventsManifest,
    pub typescript: TypeScriptManifest,
}

impl ResourceManifest {
    /// Parses and validates a `resource.toml` file from disk.
    pub fn load(path: &Path) -> Result<Self, ResourceError> {
        let text = read_manifest_text(path)?;
        parse_resource_toml(&text)
    }

    /// Validates resource metadata, semver version, dependencies, static `@dep/path` imports,
    /// export declarations, and every referenced relative path.
    pub fn validate(&mut self) -> Result<(), ResourceError> {
        if self.resource.api_version == 0 || self.resource.api_version > CURRENT_API_VERSION {
            return Err(ResourceError::InvalidManifest(format!(
                "unsupported api_version {} (supported: 1..={CURRENT_API_VERSION})",
                self.resource.api_version
            )));
        }

        validate_resource_name(&self.resource.name)?;
        if self.resource.api_version >= 2 {
            let _ = Semver::parse(&self.resource.version)?;
        }

        for alias in &self.resource.provides {
            validate_resource_name(alias)?;
        }
        let mut seen_deps = std::collections::HashSet::new();
        for dep in &self.resource.dependencies {
            validate_resource_name(&dep.name)?;
            if dep.name == self.resource.name {
                return Err(ResourceError::InvalidManifest(format!(
                    "resource '{}' cannot depend on itself",
                    self.resource.name
                )));
            }
            if !seen_deps.insert(dep.name.clone()) {
                return Err(ResourceError::InvalidManifest(format!(
                    "duplicate dependency '{}' in resource '{}'",
                    dep.name, self.resource.name
                )));
            }
        }

        normalize_import_list(&self.resource, &mut self.imports.shared)?;
        normalize_import_list(&self.resource, &mut self.imports.server)?;
        normalize_import_list(&self.resource, &mut self.imports.client)?;

        normalize_list(&mut self.scripts.shared)?;
        normalize_list(&mut self.scripts.server)?;
        normalize_list(&mut self.scripts.client)?;
        normalize_list(&mut self.nui.files)?;
        normalize_list(&mut self.stream.assets)?;
        normalize_list(&mut self.stream.dirs)?;

        if let Some(page) = &mut self.nui.page {
            *page = validate_relative_path(page)?;
            if !self.nui.files.contains(page) {
                self.nui.files.push(page.clone());
            }
        }
        if let Some(loadscreen) = &mut self.nui.loadscreen {
            *loadscreen = validate_relative_path(loadscreen)?;
            if !self.nui.files.contains(loadscreen) {
                self.nui.files.push(loadscreen.clone());
            }
        }

        for exp in self.exports.server.iter().chain(self.exports.client.iter()) {
            validate_export_name(&exp.name)?;
        }

        self.events.validate()?;

        if self.hud.widgets.len() > MAX_MANIFEST_HUD_WIDGETS {
            return Err(ResourceError::InvalidManifest(format!(
                "[hud].widgets declares {} widgets (max {MAX_MANIFEST_HUD_WIDGETS})",
                self.hud.widgets.len()
            )));
        }
        let mut seen_widgets = std::collections::HashSet::with_capacity(self.hud.widgets.len());
        for w in &mut self.hud.widgets {
            validate_hud_widget_id(&w.id)?;
            if !seen_widgets.insert(w.id.to_ascii_lowercase()) {
                return Err(ResourceError::InvalidManifest(format!(
                    "duplicate [hud].widgets id '{}'",
                    w.id
                )));
            }
            if w.min_width < 16 || w.min_width > 1920 || w.min_height < 16 || w.min_height > 1080 {
                return Err(ResourceError::InvalidManifest(format!(
                    "[hud].widgets '{}' min size {}x{} out of range (16..=1920 x 16..=1080)",
                    w.id, w.min_width, w.min_height
                )));
            }
            if w.default_width == 0 {
                w.default_width = w.min_width;
            }
            if w.default_height == 0 {
                w.default_height = w.min_height;
            }
            if w.default_width < w.min_width
                || w.default_width > 1920
                || w.default_height < w.min_height
                || w.default_height > 1080
            {
                return Err(ResourceError::InvalidManifest(format!(
                    "[hud].widgets '{}' default size {}x{} must be >= min {}x{} and <= 1920x1080",
                    w.id, w.default_width, w.default_height, w.min_width, w.min_height
                )));
            }
            if w.label.trim().is_empty() {
                w.label = w.id.clone();
            } else if w.label.chars().count() > 64 {
                w.label = w.label.chars().take(64).collect();
            }
        }

        // Reject duplicate relative paths declared across conflicting file categories
        // (prevents e.g. a server-only script from being overwritten/leaked as a client script).
        let mut seen: std::collections::HashMap<String, &'static str> =
            std::collections::HashMap::new();
        let groups: [(&'static str, &[String]); 5] = [
            ("scripts.shared", &self.scripts.shared),
            ("scripts.server", &self.scripts.server),
            ("scripts.client", &self.scripts.client),
            ("nui.files", &self.nui.files),
            ("stream.assets", &self.stream.assets),
        ];
        for (group_name, list) in groups {
            for path in list {
                let lc = path.to_ascii_lowercase();
                if let Some(&prev_group) = seen.get(&lc)
                    && prev_group != group_name
                {
                    return Err(ResourceError::InvalidManifest(format!(
                        "file '{path}' cannot be declared in both '{prev_group}' and '{group_name}'"
                    )));
                }
                seen.insert(lc, group_name);
            }
        }
        Ok(())
    }
}

/// Validates and splits a static import spec `"@<dep>/<rel_path>"` into `(dep_name, normalized_rel_path)`.
pub fn parse_import_spec(spec: &str) -> Result<(String, String), ResourceError> {
    let trimmed = spec.trim();
    let Some(rest) = trimmed.strip_prefix('@') else {
        return Err(ResourceError::InvalidManifest(format!(
            "import '{spec}' must start with '@<dependency>/<path>'"
        )));
    };
    let Some((dep, rel)) = rest.split_once('/') else {
        return Err(ResourceError::InvalidManifest(format!(
            "import '{spec}' must have form '@<dependency>/<path>'"
        )));
    };
    validate_resource_name(dep)?;
    let norm_rel = validate_relative_path(rel)?;
    Ok((dep.to_owned(), norm_rel))
}

fn normalize_import_list(meta: &ResourceMeta, list: &mut Vec<String>) -> Result<(), ResourceError> {
    let mut out = Vec::with_capacity(list.len());
    for raw in list.iter() {
        let (dep, norm_rel) = parse_import_spec(raw)?;
        if dep == meta.name {
            return Err(ResourceError::InvalidImport {
                resource: meta.name.clone(),
                import: raw.clone(),
                reason: "cannot import from self; list local scripts under [scripts]".to_owned(),
            });
        }
        if !meta.has_dependency(&dep) {
            return Err(ResourceError::InvalidImport {
                resource: meta.name.clone(),
                import: raw.clone(),
                reason: format!(
                    "imported resource '{dep}' must be declared in [resource].dependencies"
                ),
            });
        }
        let normalized = format!("@{dep}/{norm_rel}");
        if !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    *list = out;
    Ok(())
}

fn validate_export_name(name: &str) -> Result<(), ResourceError> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(ResourceError::InvalidManifest(format!(
            "invalid export name '{name}'"
        )));
    }
    Ok(())
}

/// Largest `resource.toml` / `fxmanifest.lua` accepted.
pub const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

/// Reads a manifest as UTF-8 text, refusing files over [`MAX_MANIFEST_BYTES`] without buffering them.
pub(crate) fn read_manifest_text(path: &Path) -> Result<String, ResourceError> {
    use std::io::Read;
    let io_err = |source| ResourceError::Io {
        path: path.display().to_string(),
        source,
    };
    let mut raw = Vec::new();
    fs::File::open(path)
        .map_err(io_err)?
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(io_err)?;
    if raw.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(ResourceError::InvalidManifest(format!(
            "'{}' exceeds the {MAX_MANIFEST_BYTES}-byte manifest limit",
            path.display()
        )));
    }
    String::from_utf8(raw)
        .map_err(|e| io_err(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))
}

/// Validates that a resource identifier is safe (non-empty ASCII `[a-zA-Z0-9_-]`, <= 64 chars).
pub fn validate_resource_name(name: &str) -> Result<(), ResourceError> {
    let trimmed = name;
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(ResourceError::InvalidResourceName(name.to_owned()));
    }
    Ok(())
}

/// Strictly validates a relative resource file path and returns its normalized `/`-separated form.
///
/// Rejects:
/// - empty paths or NUL bytes
/// - Windows drive prefixes (`C:...`), UNC paths (`\\server\...`), leading `/` or `\`
/// - parent directory segments (`..`) or current-dir ambiguity
/// - control characters (`< 0x20`)
pub fn validate_relative_path(raw: &str) -> Result<String, ResourceError> {
    if raw != raw.trim() {
        return Err(ResourceError::UnsafePath(raw.to_owned()));
    }
    let trimmed = raw;
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.contains(':')
        || trimmed.chars().any(|c| (c as u32) < 0x20 || c == '\x7f')
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
    {
        return Err(ResourceError::UnsafePath(raw.to_owned()));
    }

    let normalized_slashes = trimmed.replace('\\', "/");
    let mut clean_parts: Vec<&str> = Vec::new();
    for part in normalized_slashes.split('/') {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.ends_with('.')
            || part.ends_with(' ')
            || is_windows_reserved_device_name(part)
        {
            return Err(ResourceError::UnsafePath(raw.to_owned()));
        }
        clean_parts.push(part);
    }
    if clean_parts.is_empty() {
        return Err(ResourceError::UnsafePath(raw.to_owned()));
    }

    let candidate = Path::new(&normalized_slashes);
    if candidate.is_absolute() {
        return Err(ResourceError::UnsafePath(raw.to_owned()));
    }
    for comp in candidate.components() {
        match comp {
            Component::Normal(_) => {}
            Component::Prefix(_)
            | Component::RootDir
            | Component::CurDir
            | Component::ParentDir => {
                return Err(ResourceError::UnsafePath(raw.to_owned()));
            }
        }
    }

    Ok(clean_parts.join("/"))
}

/// Returns `true` if `segment` (ignoring any extension after the first `.`) is a Windows
/// reserved device name (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`).
fn is_windows_reserved_device_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment).trim_end();
    if stem.eq_ignore_ascii_case("CON")
        || stem.eq_ignore_ascii_case("PRN")
        || stem.eq_ignore_ascii_case("AUX")
        || stem.eq_ignore_ascii_case("NUL")
    {
        return true;
    }
    let bytes = stem.as_bytes();
    if bytes.len() == 4 {
        let prefix = &bytes[..3];
        let digit = bytes[3];
        if (prefix.eq_ignore_ascii_case(b"COM") || prefix.eq_ignore_ascii_case(b"LPT"))
            && (b'1'..=b'9').contains(&digit)
        {
            return true;
        }
    }
    false
}

/// Resolves `rel_path` inside `resource_root` and verifies via canonicalization that the
/// target file stays strictly confined inside `resource_root` (blocking symlinks/junctions
/// pointing outside the resource directory!).
pub fn resolve_confined_path(
    resource_root: &Path,
    rel_path: &str,
) -> Result<(String, PathBuf), ResourceError> {
    let normalized = validate_relative_path(rel_path)?;
    let canon_root = fs::canonicalize(resource_root).map_err(|source| ResourceError::Io {
        path: resource_root.display().to_string(),
        source,
    })?;
    let joined = canon_root.join(&normalized);
    let canon_target = fs::canonicalize(&joined).map_err(|source| ResourceError::Io {
        path: joined.display().to_string(),
        source,
    })?;
    if !canon_target.starts_with(&canon_root) || !canon_target.is_file() {
        return Err(ResourceError::UnsafePath(rel_path.to_owned()));
    }
    Ok((normalized, canon_target))
}

/// Pure-Rust zero-dependency parser for `resource.toml`
/// (`[resource]`, `[capabilities]`, `[imports]`, `[scripts]`, `[nui]`, `[stream]`, `[exports]`,
/// `[events]`, `[[events]]`, `[typescript]`).
pub fn parse_resource_toml(text: &str) -> Result<ResourceManifest, ResourceError> {
    let mut manifest = ResourceManifest::default();
    let mut section = String::new();
    let mut active_event: Option<TypedEventDraft> = None;
    let mut pending_key: Option<String> = None;
    let mut pending_val = String::new();
    let mut pending_scan = BracketScan::default();

    let flush_kv = |sec: &str,
                    key: &str,
                    val: &str,
                    manifest: &mut ResourceManifest,
                    active_event: &mut Option<TypedEventDraft>|
     -> Result<(), ResourceError> {
        let key_lc = key.trim().to_ascii_lowercase();
        let val = val.trim();
        if sec == "events_item" {
            if let Some(draft) = active_event.as_mut() {
                draft.apply_kv(&key_lc, val)?;
            }
            return Ok(());
        }
        match (sec, key_lc.as_str()) {
            ("resource", "api_version") => {
                manifest.resource.api_version = parse_toml_u32(val)?;
            }
            ("resource", "name") => manifest.resource.name = parse_toml_string(val)?,
            ("resource", "version") => manifest.resource.version = parse_toml_string(val)?,
            ("resource", "author") => manifest.resource.author = parse_toml_string(val)?,
            ("resource", "description") => {
                manifest.resource.description = parse_toml_string(val)?;
            }
            ("resource", "provides") => manifest.resource.provides = parse_toml_string_array(val)?,
            ("resource", "dependencies") => {
                let raw_deps = parse_toml_string_array(val)?;
                let mut specs = Vec::with_capacity(raw_deps.len());
                for item in raw_deps {
                    specs.push(DependencySpec::parse(&item)?);
                }
                manifest.resource.dependencies = specs;
            }
            ("capabilities", "db") => manifest.capabilities.db = parse_toml_bool(val)?,
            ("capabilities", "http") => manifest.capabilities.http = parse_toml_bool(val)?,
            ("capabilities", "nui") => manifest.capabilities.nui = parse_toml_bool(val)?,
            ("capabilities", "stream") => manifest.capabilities.stream = parse_toml_bool(val)?,
            ("capabilities", "entity_spawn") => {
                manifest.capabilities.entity_spawn = parse_toml_bool(val)?;
            }
            ("capabilities", "routing_buckets") => {
                manifest.capabilities.routing_buckets = parse_toml_bool(val)?;
            }
            ("capabilities", "ace_mutate") => {
                manifest.capabilities.ace_mutate = parse_toml_bool(val)?;
            }
            ("capabilities", "audio") => manifest.capabilities.audio = parse_toml_bool(val)?,
            ("capabilities", "ped_damage") => {
                manifest.capabilities.ped_damage = parse_toml_bool(val)?;
            }
            ("capabilities", "kvp_shared") => {
                manifest.capabilities.kvp_shared = parse_toml_bool(val)?;
            }
            ("imports", "shared") => manifest.imports.shared = parse_toml_string_array(val)?,
            ("imports", "server") => manifest.imports.server = parse_toml_string_array(val)?,
            ("imports", "client") => manifest.imports.client = parse_toml_string_array(val)?,
            ("scripts", "shared") => manifest.scripts.shared = parse_toml_string_array(val)?,
            ("scripts", "server") => manifest.scripts.server = parse_toml_string_array(val)?,
            ("scripts", "client") => manifest.scripts.client = parse_toml_string_array(val)?,
            ("nui", "page") => {
                let s = parse_toml_string(val)?;
                manifest.nui.page = if s.is_empty() { None } else { Some(s) };
            }
            ("nui" | "resource" | "", "loadscreen") => {
                let s = parse_toml_string(val)?;
                manifest.nui.loadscreen = if s.is_empty() { None } else { Some(s) };
            }
            ("nui" | "resource" | "", "loadscreen_manual_shutdown") => {
                manifest.nui.loadscreen_manual_shutdown = parse_toml_bool(val)?;
            }
            ("nui", "layer") => {
                let s = parse_toml_string(val)?;
                manifest.nui.layer = NuiLayer::parse(&s)?;
            }
            ("nui", "cursor_allowed") => {
                manifest.nui.cursor_allowed = parse_toml_bool(val)?;
            }
            ("nui", "privacy") => {
                let s = parse_toml_string(val)?;
                manifest.nui.privacy = NuiPrivacyClass::parse(&s)?;
            }
            ("nui", "files") => manifest.nui.files = parse_toml_string_array(val)?,
            ("nui", "lazy") => manifest.nui.lazy = parse_toml_bool(val)?,
            ("nui" | "resource" | "", "callback_strict_mode" | "nui_callback_strict_mode") => {
                manifest.nui.callback_strict_mode = Some(parse_toml_bool(val)?);
            }
            ("hud", "widgets") => {
                manifest.hud.widgets = parse_toml_hud_widget_array(val)?;
            }
            ("stream", "assets") => manifest.stream.assets = parse_toml_string_array(val)?,
            ("stream", "dirs") => manifest.stream.dirs = parse_toml_string_array(val)?,
            ("exports", "server") => {
                manifest.exports.server = parse_toml_export_array(val)?;
            }
            ("exports", "client") => {
                manifest.exports.client = parse_toml_export_array(val)?;
            }
            ("typescript", "check") => {
                manifest.typescript.check = match parse_toml_string(val)?.as_str() {
                    "warn" => TypeCheck::Warn,
                    "error" => TypeCheck::Error,
                    "off" => TypeCheck::Off,
                    other => {
                        return Err(ResourceError::InvalidManifest(format!(
                            "invalid [typescript].check '{other}' (expected 'warn', 'error' or 'off')"
                        )));
                    }
                };
            }
            ("typescript", "strict") => manifest.typescript.strict = parse_toml_bool(val)?,
            ("typescript", "jsx_factory") => {
                manifest.typescript.jsx_factory = parse_toml_string(val)?;
            }
            ("events", "strict") => {
                manifest.events.strict = parse_toml_bool(val)?;
            }
            ("events", "c2s") => {
                manifest
                    .events
                    .events
                    .extend(parse_typed_event_array(val, Some(EventDirection::C2S))?);
            }
            ("events", "s2c") => {
                manifest
                    .events
                    .events
                    .extend(parse_typed_event_array(val, Some(EventDirection::S2C))?);
            }
            ("events", "bidirectional") => {
                manifest.events.events.extend(parse_typed_event_array(
                    val,
                    Some(EventDirection::Bidirectional),
                )?);
            }
            ("events", "declarations") => {
                manifest
                    .events
                    .events
                    .extend(parse_typed_event_array(val, None)?);
            }
            _ => {}
        }
        Ok(())
    };

    for raw in text.trim_start_matches('\u{FEFF}').lines() {
        let line = strip_toml_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(key) = pending_key.as_ref() {
            pending_val.push(' ');
            pending_val.push_str(line);
            // Scan only the new text; the scan state carries over (rescanning was O(n^2)).
            pending_scan.feed(" ");
            pending_scan.feed(line);
            if pending_scan.balanced() {
                let k = key.clone();
                let v = std::mem::take(&mut pending_val);
                pending_key = None;
                flush_kv(&section, &k, &v, &mut manifest, &mut active_event)?;
            }
            continue;
        }

        if line.starts_with("[[") && line.ends_with("]]") {
            if let Some(draft) = active_event.take() {
                manifest.events.events.push(draft.finish()?);
            }
            let table_name = line[2..line.len() - 2].trim().to_ascii_lowercase();
            if table_name == "events" {
                section = "events_item".to_owned();
                active_event = Some(TypedEventDraft::new());
            } else {
                section = table_name;
            }
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') {
            if let Some(draft) = active_event.take() {
                manifest.events.events.push(draft.finish()?);
            }
            section = line[1..line.len() - 1].trim().to_ascii_lowercase();
            continue;
        }

        let Some((k, v)) = line.split_once('=') else {
            return Err(ResourceError::InvalidManifest(format!(
                "expected key = value, got '{line}'"
            )));
        };
        let v = v.trim();
        let mut scan = BracketScan::default();
        scan.feed(v);
        if (v.starts_with('[') || v.starts_with('{')) && !scan.balanced() {
            pending_key = Some(k.trim().to_owned());
            pending_val = v.to_owned();
            pending_scan = scan;
        } else {
            flush_kv(&section, k, v, &mut manifest, &mut active_event)?;
        }
    }

    if let Some(k) = pending_key {
        return Err(ResourceError::InvalidManifest(format!(
            "unclosed array or inline table for key '{k}'"
        )));
    }
    if let Some(draft) = active_event.take() {
        manifest.events.events.push(draft.finish()?);
    }

    if manifest.resource.version.is_empty() {
        manifest.resource.version = "0.1.0".to_owned();
    }
    manifest.validate()?;
    Ok(manifest)
}

fn normalize_list(list: &mut Vec<String>) -> Result<(), ResourceError> {
    let mut out = Vec::with_capacity(list.len());
    let mut seen = std::collections::HashSet::with_capacity(list.len());
    for item in list.iter() {
        let norm = validate_relative_path(item)?;
        if seen.insert(norm.clone()) {
            out.push(norm);
        }
    }
    *list = out;
    Ok(())
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_double && !in_single => return &line[..idx],
            _ => {}
        }
    }
    line
}

#[derive(Default)]
struct BracketScan {
    sq_depth: i32,
    curly_depth: i32,
    in_double: bool,
    in_single: bool,
    escaped: bool,
}

impl BracketScan {
    fn feed(&mut self, s: &str) {
        for ch in s.chars() {
            if self.escaped {
                self.escaped = false;
                continue;
            }
            let plain = !self.in_double && !self.in_single;
            match ch {
                '\\' if self.in_double => self.escaped = true,
                '"' if !self.in_single => self.in_double = !self.in_double,
                '\'' if !self.in_double => self.in_single = !self.in_single,
                '[' if plain => self.sq_depth += 1,
                ']' if plain => self.sq_depth -= 1,
                '{' if plain => self.curly_depth += 1,
                '}' if plain => self.curly_depth -= 1,
                _ => {}
            }
        }
    }

    fn balanced(&self) -> bool {
        self.sq_depth == 0 && self.curly_depth == 0
    }
}

fn parse_toml_bool(val: &str) -> Result<bool, ResourceError> {
    match val.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(ResourceError::InvalidManifest(format!(
            "expected boolean true/false, got '{other}'"
        ))),
    }
}

fn parse_toml_u32(val: &str) -> Result<u32, ResourceError> {
    val.trim().replace('_', "").parse::<u32>().map_err(|_| {
        ResourceError::InvalidManifest(format!("expected unsigned integer, got '{val}'"))
    })
}

fn parse_toml_string(val: &str) -> Result<String, ResourceError> {
    let trimmed = val.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        return Err(ResourceError::InvalidManifest(format!(
                            "unsupported escape \\{other}"
                        )));
                    }
                    None => {
                        return Err(ResourceError::InvalidManifest(
                            "trailing backslash in string".to_owned(),
                        ));
                    }
                }
            } else {
                out.push(ch);
            }
        }
        Ok(out)
    } else if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        Ok(inner.to_owned())
    } else {
        Err(ResourceError::InvalidManifest(format!(
            "expected quoted string, got '{trimmed}'"
        )))
    }
}

fn split_top_level_comma(inner: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut sq_depth = 0i32;
    let mut curly_depth = 0i32;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in inner.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '[' if !in_double && !in_single => sq_depth += 1,
            ']' if !in_double && !in_single => sq_depth -= 1,
            '{' if !in_double && !in_single => curly_depth += 1,
            '}' if !in_double && !in_single => curly_depth -= 1,
            ',' if !in_double && !in_single && sq_depth == 0 && curly_depth == 0 => {
                let piece = inner[start..idx].trim();
                if !piece.is_empty() {
                    parts.push(piece);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn parse_toml_string_array(val: &str) -> Result<Vec<String>, ResourceError> {
    let trimmed = val.trim();
    let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Err(ResourceError::InvalidManifest(format!(
            "expected string array [...], got '{trimmed}'"
        )));
    };
    let mut items = Vec::new();
    for piece in split_top_level_comma(inner) {
        items.push(parse_toml_string(piece)?);
    }
    Ok(items)
}

fn parse_toml_export_array(val: &str) -> Result<Vec<ExportSignatureDoc>, ResourceError> {
    let trimmed = val.trim();
    let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Err(ResourceError::InvalidManifest(format!(
            "expected export array [...], got '{trimmed}'"
        )));
    };
    let mut out = Vec::new();
    for piece in split_top_level_comma(inner) {
        if piece.starts_with('{') && piece.ends_with('}') {
            let body = &piece[1..piece.len() - 1];
            let mut doc = ExportSignatureDoc {
                name: String::new(),
                params: Vec::new(),
                returns: "any".to_owned(),
                description: String::new(),
            };
            for field in split_top_level_comma(body) {
                let Some((k, v)) = field.split_once('=') else {
                    return Err(ResourceError::InvalidManifest(format!(
                        "invalid inline table field '{field}' in [exports]"
                    )));
                };
                match k.trim().to_ascii_lowercase().as_str() {
                    "name" => doc.name = parse_toml_string(v)?,
                    "params" => doc.params = parse_toml_string_array(v)?,
                    "returns" => doc.returns = parse_toml_string(v)?,
                    "description" | "summary" => doc.description = parse_toml_string(v)?,
                    _ => {}
                }
            }
            if doc.name.is_empty() {
                return Err(ResourceError::InvalidManifest(
                    "[exports] inline table entry missing 'name'".to_owned(),
                ));
            }
            out.push(doc);
        } else {
            let name = parse_toml_string(piece)?;
            out.push(ExportSignatureDoc {
                name,
                params: Vec::new(),
                returns: "any".to_owned(),
                description: String::new(),
            });
        }
    }
    Ok(out)
}

fn validate_hud_widget_id(id: &str) -> Result<(), ResourceError> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.'))
    {
        return Err(ResourceError::InvalidManifest(format!(
            "invalid [hud].widgets id '{id}'"
        )));
    }
    Ok(())
}

fn parse_toml_hud_widget_array(val: &str) -> Result<Vec<HudWidgetManifest>, ResourceError> {
    let trimmed = val.trim();
    let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Err(ResourceError::InvalidManifest(format!(
            "expected [hud].widgets array [...], got '{trimmed}'"
        )));
    };
    let mut out = Vec::new();
    for piece in split_top_level_comma(inner) {
        if !(piece.starts_with('{') && piece.ends_with('}')) {
            return Err(ResourceError::InvalidManifest(format!(
                "expected inline table {{ ... }} in [hud].widgets, got '{piece}'"
            )));
        }
        let body = &piece[1..piece.len() - 1];
        let mut widget = HudWidgetManifest {
            id: String::new(),
            label: String::new(),
            anchor: HudAnchorManifest::TopLeft,
            min_width: 120,
            min_height: 40,
            default_width: 0,
            default_height: 0,
            collapse_policy: HudCollapsePolicyManifest::Never,
            priority: 50,
            allow_hide: true,
        };
        for field in split_top_level_comma(body) {
            let Some((k, v)) = field.split_once('=') else {
                return Err(ResourceError::InvalidManifest(format!(
                    "invalid inline table field '{field}' in [hud].widgets"
                )));
            };
            match k.trim().to_ascii_lowercase().as_str() {
                "id" => widget.id = parse_toml_string(v)?,
                "label" | "name" => widget.label = parse_toml_string(v)?,
                "anchor" => {
                    let s = parse_toml_string(v)?;
                    widget.anchor = HudAnchorManifest::parse(&s)?;
                }
                "min_width" | "min_w" => widget.min_width = parse_toml_u32(v)?,
                "min_height" | "min_h" => widget.min_height = parse_toml_u32(v)?,
                "default_width" | "width" | "w" => widget.default_width = parse_toml_u32(v)?,
                "default_height" | "height" | "h" => widget.default_height = parse_toml_u32(v)?,
                "collapse_policy" | "collapse" => {
                    let s = parse_toml_string(v)?;
                    widget.collapse_policy = HudCollapsePolicyManifest::parse(&s)?;
                }
                "priority" => {
                    let p = parse_toml_u32(v)?;
                    widget.priority = u8::try_from(p).map_err(|_| {
                        ResourceError::InvalidManifest(format!(
                            "[hud].widgets priority {p} out of u8 range (0..=255)"
                        ))
                    })?;
                }
                "allow_hide" => widget.allow_hide = parse_toml_bool(v)?,
                _ => {}
            }
        }
        if widget.id.is_empty() {
            return Err(ResourceError::InvalidManifest(
                "[hud].widgets inline table entry missing 'id'".to_owned(),
            ));
        }
        out.push(widget);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kvp_shared_is_off_by_default_and_opt_in() {
        let base = "[resource]\napi_version = 2\nname = \"kv\"\nversion = \"1.0.0\"\n";
        let m = parse_resource_toml(base).expect("valid manifest");
        assert!(!m.capabilities.kvp_shared);
        assert!(!CapabilitiesManifest::all_enabled().kvp_shared);
        let m = parse_resource_toml(&format!("{base}[capabilities]\nkvp_shared = true\n"))
            .expect("valid manifest");
        assert!(m.capabilities.kvp_shared);
    }

    #[test]
    fn loadscreen_defaults_to_none_and_auto_shutdown() {
        let toml = r#"
[resource]
api_version = 2
name = "sample-res"
version = "1.0.0"
"#;
        let m = parse_resource_toml(toml).expect("valid manifest");
        assert_eq!(m.nui.loadscreen, None);
        assert!(!m.nui.loadscreen_manual_shutdown);
    }

    #[test]
    fn loadscreen_valid_relative_path_and_manual_shutdown() {
        let toml = r#"
[resource]
api_version = 2
name = "custom-load"
version = "1.0.0"

[capabilities]
nui = true

[nui]
loadscreen = "ui\\loading.html"
loadscreen_manual_shutdown = true
layer = "loading"
files = ["ui/style.css", "ui/app.js"]
"#;
        let m = parse_resource_toml(toml).expect("valid loadscreen manifest");
        assert_eq!(m.nui.loadscreen.as_deref(), Some("ui/loading.html"));
        assert!(m.nui.loadscreen_manual_shutdown);
        assert_eq!(m.nui.layer, NuiLayer::Loading);
        assert!(m.nui.files.contains(&"ui/loading.html".to_owned()));
    }

    #[test]
    fn nui_lazy_and_callback_strict_mode() {
        let base = "[resource]\napi_version = 2\nname = \"lazy-ui\"\nversion = \"1.0.0\"\n";
        let m = parse_resource_toml(base).expect("valid manifest");
        assert!(!m.nui.lazy);
        assert_eq!(m.nui.callback_strict_mode, None);
        assert!(m.nui.strict_callbacks(), "strict mode is on by default");

        let toml = format!(
            "{base}\n[nui]\npage = \"html/index.html\"\nlazy = true\ncallback_strict_mode = false\n"
        );
        let m = parse_resource_toml(&toml).expect("valid lazy manifest");
        assert!(m.nui.lazy);
        assert_eq!(m.nui.callback_strict_mode, Some(false));
        assert!(!m.nui.strict_callbacks());

        let toml = format!("{base}nui_callback_strict_mode = true\n");
        let m = parse_resource_toml(&toml).expect("strict mode under [resource]");
        assert_eq!(m.nui.callback_strict_mode, Some(true));
        assert!(parse_resource_toml(&format!("{base}\n[nui]\nlazy = 3\n")).is_err());
    }

    #[test]
    fn loadscreen_also_accepted_under_resource_section() {
        let toml = r#"
[resource]
api_version = 2
name = "custom-load-top"
version = "1.0.0"
loadscreen = "ui/loading.html"
loadscreen_manual_shutdown = false
"#;
        let m = parse_resource_toml(toml).expect("valid resource-section loadscreen");
        assert_eq!(m.nui.loadscreen.as_deref(), Some("ui/loading.html"));
        assert!(!m.nui.loadscreen_manual_shutdown);
        assert!(m.nui.files.contains(&"ui/loading.html".to_owned()));
    }

    #[test]
    fn loadscreen_rejects_path_traversal_and_unsafe_paths() {
        for bad in [
            "../outside.html",
            "ui/../../secret.html",
            "/etc/passwd",
            "C:\\Windows\\win.ini",
            "ui/CON.html",
        ] {
            let toml = format!(
                "[resource]\napi_version = 2\nname = \"bad-load\"\nversion = \"1.0.0\"\n[nui]\nloadscreen = \"{}\"\n",
                bad.replace('\\', "\\\\")
            );
            let err = parse_resource_toml(&toml).expect_err("must reject unsafe loadscreen path");
            assert!(
                matches!(err, ResourceError::UnsafePath(_)),
                "expected UnsafePath for '{bad}', got {err:?}"
            );
        }
    }

    #[test]
    fn loadscreen_rejects_server_script_overlap() {
        let toml = r#"
[resource]
api_version = 2
name = "conflict-load"
version = "1.0.0"

[scripts]
server = ["ui/loading.html"]

[nui]
loadscreen = "ui/loading.html"
"#;
        let err = parse_resource_toml(toml).expect_err("must reject conflict with server script");
        assert!(matches!(err, ResourceError::InvalidManifest(_)));
    }

    #[test]
    fn hud_widgets_and_nui_privacy_parse_and_validate() {
        let toml = r#"
[resource]
api_version = 2
name = "custom-hud"
version = "1.0.0"

[capabilities]
nui = true

[nui]
page = "ui/index.html"
layer = "hud"
privacy = "safe"

[hud]
widgets = [
  { id = "speedo", label = "Speedometer", anchor = "bottom-right", min_width = 180, min_height = 64, default_width = 220, default_height = 72, collapse_policy = "collapse-on-pause", priority = 60, allow_hide = true },
  { id = "fuel", anchor = "bottom_right", min_width = 140, min_height = 44, collapse_policy = "collapse_on_low_space" },
]
"#;
        let m = parse_resource_toml(toml).expect("valid hud + privacy manifest");
        assert_eq!(m.nui.privacy, NuiPrivacyClass::Safe);
        assert_eq!(m.hud.widgets.len(), 2);
        assert_eq!(m.hud.widgets[0].id, "speedo");
        assert_eq!(m.hud.widgets[0].label, "Speedometer");
        assert_eq!(m.hud.widgets[0].anchor, HudAnchorManifest::BottomRight);
        assert_eq!(m.hud.widgets[0].min_width, 180);
        assert_eq!(m.hud.widgets[0].default_width, 220);
        assert_eq!(
            m.hud.widgets[0].collapse_policy,
            HudCollapsePolicyManifest::CollapseOnPause
        );
        assert_eq!(m.hud.widgets[1].label, "fuel");
        assert_eq!(m.hud.widgets[1].default_width, 140);
        assert_eq!(
            m.hud.widgets[1].collapse_policy,
            HudCollapsePolicyManifest::CollapseOnLowSpace
        );
    }

    #[test]
    fn nui_privacy_defaults_to_unclassified_and_rejects_invalid_values() {
        let default_toml = r#"
[resource]
api_version = 2
name = "legacy-nui"
version = "1.0.0"
[nui]
page = "ui/index.html"
"#;
        let m = parse_resource_toml(default_toml).expect("legacy manifest stays valid");
        assert_eq!(m.nui.privacy, NuiPrivacyClass::Unclassified);

        let bad_privacy = r#"
[resource]
api_version = 2
name = "bad-privacy"
version = "1.0.0"
[nui]
privacy = "super_secret"
"#;
        assert!(parse_resource_toml(bad_privacy).is_err());

        let dup_widget = r#"
[resource]
api_version = 2
name = "dup-hud"
version = "1.0.0"
[hud]
widgets = [
  { id = "box", anchor = "top-left", min_width = 100, min_height = 40 },
  { id = "BOX", anchor = "top-right", min_width = 100, min_height = 40 },
]
"#;
        assert!(parse_resource_toml(dup_widget).is_err());
    }
}
