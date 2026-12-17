//! Strictly non-blocking, constant-time BLAKE3 bearer-token-protected Admin REST API.
//!
//! Security & anti-lag guarantees:
//! - Loopback-default (`127.0.0.1:30123`), **disabled unless `admin_api_token` is configured**.
//! - Constant-time BLAKE3 token digest verification (no timing side-channel, no length leak).
//! - Strictly non-blocking pending connection table (`MAX_PENDING_ADMIN_CONNS = 16`, 2 s deadline,
//!   per-IP token-bucket rate limiter) so Slowloris clients NEVER stall the UDP game loop!
//! - Endpoints: `GET /v1/status`, `GET /v1/players`, `GET /v1/resources`, `GET /v1/audit`,
//!   `GET /v1/bans`, `GET /v1/switches`, `POST /v1/kick`, `POST /v1/warn`, `POST /v1/ban`, `POST /v1/unban`,
//!   `POST /v1/announce`, `POST /v1/console`, `POST /v1/switches`, `POST /v1/resource/start`,
//!   `POST /v1/resource/stop`, `POST /v1/resource/restart`, `POST /v1/resources/upload`.
//! - Resource pack upload is the only route allowed a body above 4 KiB: the larger cap
//!   ([`MAX_UPLOAD_BYTES`]) and longer deadline are granted only after the Bearer token, Host
//!   and Origin were verified from the headers, and only one upload may be in flight at a time.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use americasm_browser::whitelist_client::{
    parse_signed_notification_ack_json, parse_signed_status_query_json, parse_signed_submit_json,
    parse_signed_withdraw_json,
};
use americasm_proto::{MAX_STRING_LEN, PlayerId, SpDisableSwitches};
use americasm_resources::{ConfigAdminRole, ConfigValue};
use americasm_scripting::AceEngine;

use crate::admin_approval::{
    ActorContext, AdminInterface, ApprovalError, ApprovalManager, ApprovalPolicyConfig,
    ApprovalProposalSpec, GateOutcome, SensitiveAction, SharedApprovalManager, ct_eq_hex_32,
    is_sensitive_param_key,
};
use crate::resource_config_store::{
    ConfigActor, ConfigStoreError, ResourceConfigStore, parse_config_patch_json,
};
use crate::security::TokenBucket;
use crate::server_rules::{RulesPromptPayload, ServerRulesConfig, ServerRulesManager};
use crate::temp_permissions::{
    GranterAuthority, RecurringShiftUtc, TempGrantKind, TempGrantRequest, TempPermError,
    TempPermissionManager, TempStaffRole,
};
use crate::webhook::{WebhookDispatcher, WebhookHandle};
use crate::webhook_queue::{DeliveryStatus, WebhookQueueError, is_in_memory_sqlite_path};
use crate::whitelist_apps::{
    DeleteWhitelistAppTarget, ReviewerContext, ReviewerRole, WhitelistAppError, WhitelistAppStore,
    dispatch_discord_webhook, encode_config_json_redacted, encode_error_json,
    encode_form_spec_response, encode_list_page_json, encode_purge_report_json,
    encode_review_outcome_json, encode_status_response, encode_submit_response,
    parse_config_patch_json as parse_whitelist_app_config_patch_json, parse_delete_request_json,
    parse_list_filter_query, parse_review_decision_json, parse_reviewer_context_json,
};

/// Default loopback bind address for the Admin REST API (disabled unless token configured).
pub const DEFAULT_ADMIN_API_BIND: &str = "127.0.0.1:30123";

/// Maximum HTTP request size (headers + JSON body = 8 KiB).
const MAX_ADMIN_REQ_BYTES: usize = 8192;

/// Maximum JSON request body size accepted by Admin REST API (4 KiB).
pub const MAX_ADMIN_BODY_BYTES: usize = 4096;

/// Maximum JSON request body size accepted by structured feature routes (24 KiB:
/// `/v1/rules/publish`, `/v1/whitelist/apply`, `/v1/whitelist/applications/config`,
/// `/v1/ops/resource-config/apply`).
pub const MAX_FEATURE_JSON_BODY_BYTES: usize = 24 * 1024;

/// Maximum HTTP client response size accepted by [`admin_http_request`] (2 MiB).
const MAX_ADMIN_CLIENT_RESP_BYTES: usize = 2 * 1024 * 1024;

/// Maximum tracked distinct client IPs in the Admin HTTP rate/auth limiters.
const MAX_TRACKED_ADMIN_IPS: usize = 1024;

/// Consecutive invalid Bearer token attempts before per-IP 60 s lockout.
const MAX_ADMIN_AUTH_FAILURES: u32 = 5;

/// Per-IP auth-failure lockout duration (60 s).
const ADMIN_AUTH_LOCKOUT: Duration = Duration::from_secs(60);

/// Maximum concurrent non-blocking in-flight Admin REST API connections.
pub const MAX_PENDING_ADMIN_CONNS: usize = 16;

/// Connection deadline preventing stalled Slowloris sockets from lingering.
const CONN_DEADLINE: Duration = Duration::from_secs(2);

/// Maximum resource pack upload body (`POST /v1/resources/upload`, 64 MiB).
pub const MAX_UPLOAD_BYTES: usize = 64 * 1024 * 1024;

/// Deadline for an authenticated resource pack upload connection.
const UPLOAD_DEADLINE: Duration = Duration::from_secs(120);

/// Maximum number of files in one uploaded resource pack.
pub const MAX_UPLOAD_FILES: usize = 4096;

/// Maximum relative path length (bytes) of one uploaded file.
const MAX_UPLOAD_PATH_LEN: usize = 240;

/// Maximum directory depth of one uploaded file.
const MAX_UPLOAD_PATH_DEPTH: usize = 16;

/// File extensions a resource pack may never contain (native code / shell scripts).
const BLOCKED_UPLOAD_EXTENSIONS: &[&str] = &[
    "exe", "dll", "asi", "sys", "drv", "ocx", "cpl", "scr", "com", "msi", "msp", "bat", "cmd",
    "ps1", "psm1", "vbs", "vbe", "wsf", "wsh", "hta", "lnk", "reg", "jar", "so", "dylib", "sh",
];

/// API route for resource pack uploads.
const UPLOAD_ROUTE: &str = "/v1/resources/upload";

/// One file of an uploaded resource pack (path already validated and normalized).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UploadedFile {
    pub rel_path: String,
    pub data: Vec<u8>,
}

/// Parsed `POST /v1/resources/upload` body (`AMPACK1` framing).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UploadedPack {
    pub name: String,
    pub overwrite: bool,
    pub start: bool,
    pub files: Vec<UploadedFile>,
}

/// Partial update payload for `POST /v1/switches` (only supplied booleans are changed).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SwitchesPatch {
    pub disable_story_missions: Option<bool>,
    pub disable_cutscenes: Option<bool>,
    pub disable_intro_prologue: Option<bool>,
    pub disable_sp_autosave: Option<bool>,
    pub disable_character_switch: Option<bool>,
    pub disable_story_phone_sms: Option<bool>,
    pub disable_mission_markers_blips: Option<bool>,
    pub disable_sp_random_events: Option<bool>,
    pub disable_sp_criminal_profile: Option<bool>,
    pub disable_sp_story_hud: Option<bool>,
    pub disable_pause_on_menu_or_focus: Option<bool>,
    pub disable_slowmo_special_ability: Option<bool>,
    pub disable_wanted: Option<bool>,
    pub disable_sp_economy: Option<bool>,
    pub disable_sp_shops_garages: Option<bool>,
    pub disable_sp_stats: Option<bool>,
    pub server_controls_respawn: Option<bool>,
    pub disable_achievements: Option<bool>,
    pub block_platform_online: Option<bool>,
    pub server_controls_time_weather: Option<bool>,
    pub server_controls_population: Option<bool>,
    pub disable_highlight_mode: Option<bool>,
    pub disable_alarm_highlight: Option<bool>,
    pub disable_focus_mode: Option<bool>,
    pub disable_native_weapon_wheel: Option<bool>,
    pub disable_native_radio_panel: Option<bool>,
    pub disable_native_phone: Option<bool>,
    pub disable_open_interiors: Option<bool>,
}

impl SwitchesPatch {
    /// Applies every `Some(b)` field onto `target` and returns the list of modified field names.
    pub fn apply_to(&self, target: &mut SpDisableSwitches) -> Vec<&'static str> {
        let mut changed = Vec::new();
        macro_rules! apply_field {
            ($field:ident) => {
                if let Some(v) = self.$field
                    && target.$field != v
                {
                    target.$field = v;
                    changed.push(stringify!($field));
                }
            };
        }
        apply_field!(disable_story_missions);
        apply_field!(disable_cutscenes);
        apply_field!(disable_intro_prologue);
        apply_field!(disable_sp_autosave);
        apply_field!(disable_character_switch);
        apply_field!(disable_story_phone_sms);
        apply_field!(disable_mission_markers_blips);
        apply_field!(disable_sp_random_events);
        apply_field!(disable_sp_criminal_profile);
        apply_field!(disable_sp_story_hud);
        apply_field!(disable_pause_on_menu_or_focus);
        apply_field!(disable_slowmo_special_ability);
        apply_field!(disable_wanted);
        apply_field!(disable_sp_economy);
        apply_field!(disable_sp_shops_garages);
        apply_field!(disable_sp_stats);
        apply_field!(server_controls_respawn);
        apply_field!(disable_achievements);
        apply_field!(block_platform_online);
        apply_field!(server_controls_time_weather);
        apply_field!(server_controls_population);
        apply_field!(disable_highlight_mode);
        apply_field!(disable_alarm_highlight);
        apply_field!(disable_focus_mode);
        apply_field!(disable_native_weapon_wheel);
        apply_field!(disable_native_radio_panel);
        apply_field!(disable_native_phone);
        apply_field!(disable_open_interiors);
        changed
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Allowed canonical weather preset names accepted by `POST /v1/world-policy`.
pub const VALID_WORLD_WEATHERS: &[&str] = &[
    "EXTRASUNNY",
    "CLEAR",
    "CLOUDS",
    "OVERCAST",
    "RAIN",
    "THUNDER",
    "CLEARING",
    "FOGGY",
    "SMOG",
    "SNOWLIGHT",
];

/// Partial update payload for `POST /v1/world-policy` aligned 1:1 with `americasm-webpanel` `/api/world`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WorldPolicyPatch {
    pub traffic_density: Option<u8>,
    pub ped_density: Option<u8>,
    pub enable_police: Option<bool>,
    pub purge_story: Option<bool>,
    pub disable_sp_economy: Option<bool>,
    pub pvp_friendly_fire: Option<bool>,
    pub clock_frozen: Option<bool>,
    pub clock_hour: Option<u8>,
    pub clock_minute: Option<u8>,
    pub weather: Option<String>,
}

impl WorldPolicyPatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Partial update payload for `POST /v1/whitelist`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WhitelistPatch {
    pub whitelist_only: Option<bool>,
    pub add: Option<String>,
    pub remove: Option<String>,
}

impl WhitelistPatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Partial update payload for `POST /v1/setup` (built-in txAdmin-style first-run web wizard).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SetupWizardPatch {
    pub name: Option<String>,
    pub preset: Option<String>,
    pub max_players: Option<u16>,
    pub visibility: Option<String>,
    pub bind: Option<String>,
    pub onesync_population_mode: Option<String>,
}

impl SetupWizardPatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Partial update payload for `POST /v1/loading-screen` (customizable loading screen branding).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LoadingScreenPatch {
    pub enabled: Option<bool>,
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub accent_hex: Option<String>,
    pub bg_hex: Option<String>,
    pub discord_url: Option<String>,
    pub website_url: Option<String>,
    pub tips: Option<Vec<String>>,
    pub rules: Option<Vec<String>>,
}

impl LoadingScreenPatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Parsed Admin REST request dispatched to [`crate::Server`] callback.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AdminApiRequest {
    Status,
    Metrics,
    Players,
    Resources,
    Resmon,
    ScheduledTasks,
    CancelScheduledTask {
        owner_resource: String,
        job_name: String,
        reason: String,
    },
    Convars,
    AntiCheat,
    OneSync,
    Backup,
    Logs {
        since: u64,
        before: u64,
        limit: usize,
        level: String,
        target: String,
    },
    GetSetup,
    StageStarter(crate::config::WorldPreset),
    /// `POST /v1/setup {"recipe":"rp|freeroam|race"}`: rewrite server.toml for the next start.
    ApplyRecipe(crate::recipes::Recipe),
    /// `POST /v1/hot-reload {"enabled":bool}`.
    SetHotReload(bool),
    SaveSetup {
        patch: SetupWizardPatch,
    },
    GetLoadingScreen,
    SetLoadingScreen {
        patch: LoadingScreenPatch,
    },
    Maintenance {
        supervisor: bool,
        body: Option<String>,
    },
    PlayerHistory {
        search: String,
        event: String,
        limit: usize,
    },
    Audit {
        limit: usize,
    },
    Bans,
    GetSwitches,
    SetSwitches {
        patch: SwitchesPatch,
    },
    GetWorldPolicy,
    SetWorldPolicy {
        patch: WorldPolicyPatch,
    },
    GetWhitelist,
    SetWhitelist {
        patch: WhitelistPatch,
    },
    Warn {
        player_id: PlayerId,
        actor: String,
        reason: String,
    },
    Kick {
        actor: String,
        player_id: PlayerId,
        reason: String,
    },
    /// `minutes` set: the ban ends by itself after that time.
    Ban {
        actor: String,
        player_id: PlayerId,
        reason: String,
        minutes: Option<u32>,
    },
    Unban {
        actor: String,
        target: String,
    },
    Announce {
        message: String,
    },
    Console {
        command: String,
    },
    StartResource {
        resource: String,
    },
    StopResource {
        resource: String,
    },
    RestartResource {
        resource: String,
    },
    UploadResource {
        pack: UploadedPack,
    },
}

enum Phase {
    Reading,
    Writing,
}

struct PendingAdminConn {
    stream: TcpStream,
    ip: IpAddr,
    req_buf: Vec<u8>,
    expected_total_len: Option<usize>,
    early_error_status: Option<(u16, &'static str)>,
    resp_buf: Vec<u8>,
    resp_written: usize,
    phase: Phase,
    deadline: Instant,
    /// Read cap for this connection (raised only for an authenticated upload).
    max_total: usize,
    /// `true` once the headers of an authenticated upload were admitted.
    upload: bool,
    /// `true` when an extended-body (<= 24 KiB) feature JSON route was admitted.
    extended_json: bool,
}

struct TrackedAdminBucket {
    bucket: TokenBucket,
    last_seen: Instant,
    /// Last time this bucket denied a request (such entries are evicted last).
    throttled_at: Option<Instant>,
}

struct AdminAuthFailureWindow {
    count: u32,
    window_start: Instant,
    locked_until: Option<Instant>,
}

type WhitelistCheckHook = Arc<dyn Fn(&str) -> bool + Send + Sync>;
type WhitelistAdmitHook = Arc<dyn Fn(&str) + Send + Sync>;
type RulesPromptRefreshHook = Arc<dyn Fn(PlayerId, RulesPromptPayload) + Send + Sync>;
type ResourceConfigApplyHook =
    Arc<dyn Fn(&str, &BTreeMap<String, ConfigValue>) -> Result<(), String> + Send + Sync>;

/// Live feature runtime hosted by [`AdminHttpServer`], wiring F02, F08, F16, F18, F19, and F20
/// end-to-end with clean server integration hooks (admission, live resource apply, prompt refresh).
struct AdminFeatureHost {
    server_name: String,
    whitelist_apps: Arc<Mutex<WhitelistAppStore>>,
    whitelist_sqlite_path: Option<PathBuf>,
    is_whitelisted_hook: Option<WhitelistCheckHook>,
    on_whitelist_admit_hook: Option<WhitelistAdmitHook>,
    server_rules: Arc<Mutex<ServerRulesManager>>,
    on_rules_prompt_refresh: Option<RulesPromptRefreshHook>,
    resource_configs: Arc<Mutex<ResourceConfigStore>>,
    on_resource_apply_hook: Option<ResourceConfigApplyHook>,
    _default_webhook: Option<WebhookDispatcher>,
    webhook_handle: WebhookHandle,
    approvals: Arc<SharedApprovalManager>,
    pending_policy_updates: HashMap<String, ApprovalPolicyConfig>,
    temp_permissions: Arc<Mutex<TempPermissionManager>>,
    ace: Option<Arc<Mutex<AceEngine>>>,
    clock_override: Option<u64>,
}

impl AdminFeatureHost {
    fn new_default() -> Self {
        let default_webhook = WebhookDispatcher::new(Vec::new());
        let webhook_handle = default_webhook.handle();
        let resource_configs =
            ResourceConfigStore::open_in_memory().expect("in-memory resource config store");
        Self {
            server_name: "AmericasM Server".to_owned(),
            whitelist_apps: Arc::new(Mutex::new(WhitelistAppStore::new(
                "cta:00000000000000000000000000000000",
                "AmericasM Server",
            ))),
            whitelist_sqlite_path: None,
            is_whitelisted_hook: None,
            on_whitelist_admit_hook: None,
            server_rules: Arc::new(Mutex::new(ServerRulesManager::new(
                "AmericasM Server",
                ServerRulesConfig::default(),
            ))),
            on_rules_prompt_refresh: None,
            resource_configs: Arc::new(Mutex::new(resource_configs)),
            on_resource_apply_hook: None,
            _default_webhook: Some(default_webhook),
            webhook_handle,
            approvals: Arc::new(SharedApprovalManager::new(ApprovalManager::new(
                ApprovalPolicyConfig::default(),
            ))),
            pending_policy_updates: HashMap::new(),
            temp_permissions: Arc::new(Mutex::new(TempPermissionManager::new())),
            ace: None,
            clock_override: None,
        }
    }

    fn now_unix(&self) -> u64 {
        self.clock_override.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
        })
    }

    fn persist_whitelist_if_configured(&self, store: &WhitelistAppStore) -> Result<(), String> {
        let Some(path) = self.whitelist_sqlite_path.as_deref() else {
            return Ok(());
        };
        if is_in_memory_sqlite_path(path) {
            return Ok(());
        }
        crate::config::precreate_private_db_file(path);
        let mut conn = rusqlite::Connection::open(path)
            .map_err(|e| format!("open whitelist sqlite failed: {e}"))?;
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        WhitelistAppStore::init_sqlite_schema(&conn)
            .map_err(|e| format!("init whitelist sqlite schema failed: {e}"))?;
        store
            .save_to_sqlite(&mut conn)
            .map_err(|e| format!("save whitelist sqlite failed: {e}"))
    }
}

/// Canonical parsed HTTP/HTTPS `Origin` (`scheme://host[:port]`, with default ports stripped).
#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedOrigin {
    scheme: &'static str,
    host: String,
    port: Option<u16>,
}

/// Strictly non-blocking bearer-token-authenticated Admin REST API & optional built-in Web Panel server.
pub struct AdminHttpServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    token_hash: [u8; 32],
    webpanel_delegation_hash: Option<[u8; 32]>,
    serve_web_ui: bool,
    allowed_origins: Vec<ParsedOrigin>,
    trusted_proxies: Vec<IpAddr>,
    ip_buckets: HashMap<IpAddr, TrackedAdminBucket>,
    auth_failures: HashMap<IpAddr, AdminAuthFailureWindow>,
    pending: Vec<PendingAdminConn>,
    features: AdminFeatureHost,
}

impl AdminHttpServer {
    /// Binds a non-blocking Admin REST API listener requiring `Authorization: Bearer <token>`.
    pub fn bind(bind_addr: &str, token: &str) -> io::Result<Self> {
        Self::bind_with_ui(bind_addr, token, false)
    }

    /// Binds the built-in localhost Web Admin Panel + `/setup` first-run web wizard listener
    /// (Flat Industrial Design #2, strict CSP `default-src 'self'`, Bearer auth on `/v1/*`).
    pub fn bind_web_panel(bind_addr: &str, token: &str) -> io::Result<Self> {
        Self::bind_with_ui(bind_addr, token, true)
    }

    fn bind_with_ui(bind_addr: &str, token: &str, serve_web_ui: bool) -> io::Result<Self> {
        if token.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "admin_api_token must not be empty",
            ));
        }
        let listener = TcpListener::bind(bind_addr)?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        let token_hash = *blake3::hash(token.as_bytes()).as_bytes();
        let webpanel_delegation_hash = std::env::var("AMERICASM_WEBPANEL_DELEGATION_TOKEN")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                std::env::var("AMERICASM_WEBPANEL_DELEGATION_TOKEN_FILE")
                    .ok()
                    .and_then(|p| std::fs::read_to_string(p.trim()).ok())
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .map(|s| *blake3::hash(s.as_bytes()).as_bytes());
        let allowed_origins = std::env::var("AMERICASM_ADMIN_ALLOWED_ORIGINS")
            .ok()
            .map(|raw| {
                raw.split(',')
                    .filter_map(parse_allowed_origin)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let trusted_proxies = std::env::var("AMERICASM_ADMIN_TRUSTED_PROXIES")
            .ok()
            .map(|raw| {
                raw.split(',')
                    .filter_map(|s| s.trim().parse::<IpAddr>().ok())
                    .map(crate::bans::canonicalize_ip)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Ok(Self {
            listener,
            local_addr,
            token_hash,
            webpanel_delegation_hash,
            serve_web_ui,
            allowed_origins,
            trusted_proxies,
            ip_buckets: HashMap::new(),
            auth_failures: HashMap::new(),
            pending: Vec::with_capacity(MAX_PENDING_ADMIN_CONNS),
            features: AdminFeatureHost::new_default(),
        })
    }

    /// Configures the persistent F02 [`WhitelistAppStore`] and optional SQLite WAL path.
    pub fn configure_whitelist_store(
        &mut self,
        store: Arc<Mutex<WhitelistAppStore>>,
        sqlite_path: Option<PathBuf>,
        server_name: impl Into<String>,
    ) {
        self.features.whitelist_apps = store;
        self.features.whitelist_sqlite_path = sqlite_path;
        self.features.server_name = server_name.into();
    }

    /// Registers server-join whitelist check and auto-admit hooks for F02 (`server.rs` integration).
    pub fn set_whitelist_hooks(
        &mut self,
        is_whitelisted: WhitelistCheckHook,
        on_admit: WhitelistAdmitHook,
    ) {
        self.features.is_whitelisted_hook = Some(is_whitelisted);
        self.features.on_whitelist_admit_hook = Some(on_admit);
    }

    /// Returns a shared handle to the live F02 [`WhitelistAppStore`].
    pub fn whitelist_store(&self) -> Arc<Mutex<WhitelistAppStore>> {
        Arc::clone(&self.features.whitelist_apps)
    }

    /// Configures the F08 [`ServerRulesManager`] and optional live prompt-refresh callback.
    pub fn configure_server_rules(
        &mut self,
        rules: Arc<Mutex<ServerRulesManager>>,
        on_prompt_refresh: Option<RulesPromptRefreshHook>,
    ) {
        self.features.server_rules = rules;
        self.features.on_rules_prompt_refresh = on_prompt_refresh;
    }

    /// Returns a shared handle to the live F08 [`ServerRulesManager`].
    pub fn server_rules(&self) -> Arc<Mutex<ServerRulesManager>> {
        Arc::clone(&self.features.server_rules)
    }

    /// Configures the F16 [`ResourceConfigStore`] and live runtime apply callback.
    pub fn configure_resource_configs(
        &mut self,
        store: Arc<Mutex<ResourceConfigStore>>,
        on_live_apply: Option<ResourceConfigApplyHook>,
    ) {
        self.features.resource_configs = store;
        self.features.on_resource_apply_hook = on_live_apply;
    }

    /// Returns a shared handle to the live F16 [`ResourceConfigStore`].
    pub fn resource_configs(&self) -> Arc<Mutex<ResourceConfigStore>> {
        Arc::clone(&self.features.resource_configs)
    }

    /// Attaches the server's durable F19 [`WebhookHandle`] for `/v1/ops/webhooks*` and F02 alerts.
    pub fn attach_webhook_handle(&mut self, handle: WebhookHandle) {
        self.features.webhook_handle = handle;
        self.features._default_webhook = None;
    }

    /// Returns a clone of the attached durable F19 [`WebhookHandle`].
    pub fn webhook_handle(&self) -> WebhookHandle {
        self.features.webhook_handle.clone()
    }

    /// Attaches a shared F18 [`SharedApprovalManager`] for dual-control enforcement.
    pub fn configure_approvals(&mut self, approvals: Arc<SharedApprovalManager>) {
        self.features.approvals = approvals;
    }

    /// Returns a shared handle to the F18 [`SharedApprovalManager`].
    pub fn approvals(&self) -> Arc<SharedApprovalManager> {
        Arc::clone(&self.features.approvals)
    }

    /// Attaches a shared F20 [`TempPermissionManager`] for per-request UTC shift checks.
    pub fn configure_temp_permissions(&mut self, temp_perms: Arc<Mutex<TempPermissionManager>>) {
        self.features.temp_permissions = temp_perms;
    }

    /// Returns a shared handle to the F20 [`TempPermissionManager`].
    pub fn temp_permissions(&self) -> Arc<Mutex<TempPermissionManager>> {
        Arc::clone(&self.features.temp_permissions)
    }

    /// Attaches the server's native [`AceEngine`] so F20 checks enforce explicit ACE `deny`
    /// precedence and permanent Admin permission-grant validation.
    pub fn configure_ace(&mut self, ace: Arc<Mutex<AceEngine>>) {
        self.features.ace = Some(ace);
    }

    /// Returns the attached [`AceEngine`] if configured.
    pub fn ace(&self) -> Option<Arc<Mutex<AceEngine>>> {
        self.features.ace.as_ref().map(Arc::clone)
    }

    /// Configures a dedicated secret authenticating delegated `X-AmericasM-*` operator identity
    /// headers from `americasm-webpanel` (`X-AmericasM-Delegation-Token`). Without this secret,
    /// direct `AdminHttpServer` requests are ALWAYS pinned to `blake3(provided_token)` so a single
    /// `admin_api_token` holder can never self-approve F18 proposals.
    pub fn configure_webpanel_delegation(&mut self, delegation_token: &str) {
        let trimmed = delegation_token.trim();
        self.webpanel_delegation_hash = if trimmed.is_empty() {
            None
        } else {
            Some(*blake3::hash(trimmed.as_bytes()).as_bytes())
        };
    }

    /// Returns `true` if a WebPanel delegation secret is configured for multi-admin F18 delegation.
    pub fn has_webpanel_delegation(&self) -> bool {
        self.webpanel_delegation_hash.is_some()
    }

    /// Overrides the UTC wall clock used by feature stores (deterministic test helper).
    pub fn set_clock_override(&mut self, now_unix: Option<u64>) {
        self.features.clock_override = now_unix;
    }

    /// Processes a single raw HTTP/1.1 request in-process without opening client sockets.
    pub fn dispatch_in_process<F>(
        &mut self,
        raw: &[u8],
        ip: IpAddr,
        now: Instant,
        handler: &mut F,
    ) -> Vec<u8>
    where
        F: FnMut(AdminApiRequest) -> (u16, String),
    {
        let extended_json = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .and_then(|hdr_end| std::str::from_utf8(&raw[..hdr_end]).ok())
            .and_then(|hdrs| hdrs.lines().next())
            .is_some_and(|first_line| {
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("").split('?').next().unwrap_or("");
                is_extended_feature_json_route(method, path)
                    && raw.len() <= MAX_FEATURE_JSON_BODY_BYTES + 4096
            });
        self.process_request(raw, ip, now, false, extended_json, handler)
    }

    /// Configures explicit allowed public `https://` origins (or loopback origins) for browser requests.
    /// Plaintext non-loopback `http://` origins and wildcards are ignored.
    pub fn with_allowed_origins<I, S>(mut self, origins: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.allowed_origins = origins
            .into_iter()
            .filter_map(|o| parse_allowed_origin(o.as_ref()))
            .collect();
        self
    }

    /// Configures explicit trusted reverse-proxy peer IPs allowed to forward configured public origins/hosts.
    pub fn with_trusted_proxies<I>(mut self, proxies: I) -> Self
    where
        I: IntoIterator<Item = IpAddr>,
    {
        self.trusted_proxies = proxies
            .into_iter()
            .map(crate::bans::canonicalize_ip)
            .collect();
        self
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Advances non-blocking Admin REST connections without ever blocking `Server::step()`.
    pub fn poll<F>(&mut self, now: Instant, mut handler: F)
    where
        F: FnMut(AdminApiRequest) -> (u16, String),
    {
        for _ in 0..8 {
            if self.pending.len() >= MAX_PENDING_ADMIN_CONNS {
                break;
            }
            match self.listener.accept() {
                Ok((stream, peer)) => {
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    self.pending.push(PendingAdminConn {
                        stream,
                        ip: crate::bans::canonicalize_ip(peer.ip()),
                        req_buf: Vec::with_capacity(512),
                        expected_total_len: None,
                        early_error_status: None,
                        resp_buf: Vec::new(),
                        resp_written: 0,
                        phase: Phase::Reading,
                        deadline: now + CONN_DEADLINE,
                        max_total: MAX_ADMIN_REQ_BYTES,
                        upload: false,
                        extended_json: false,
                    });
                }
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::Interrupted =>
                {
                    break;
                }
                Err(_) => break,
            }
        }

        let mut idx = 0usize;
        while idx < self.pending.len() {
            if now >= self.pending[idx].deadline {
                let _ = self.pending[idx].stream.shutdown(Shutdown::Both);
                self.pending.swap_remove(idx);
                continue;
            }

            let mut done = false;
            let mut ready = false;

            if matches!(self.pending[idx].phase, Phase::Reading) {
                let mut tmp = [0u8; 16 * 1024];
                loop {
                    let rem = self.pending[idx]
                        .max_total
                        .saturating_sub(self.pending[idx].req_buf.len());
                    if rem == 0 {
                        if self.pending[idx].expected_total_len.is_some() {
                            ready = true;
                        } else {
                            self.pending[idx].early_error_status =
                                Some((413, r#"{"error":"payload too large"}"#));
                            ready = true;
                        }
                        break;
                    }
                    let cap = tmp.len().min(rem);
                    match self.pending[idx].stream.read(&mut tmp[..cap]) {
                        Ok(0) => {
                            ready = true;
                            break;
                        }
                        Ok(n) => {
                            self.pending[idx].req_buf.extend_from_slice(&tmp[..n]);
                            if self.pending[idx].expected_total_len.is_none()
                                && let Some(hdr_end) = self.pending[idx]
                                    .req_buf
                                    .windows(4)
                                    .position(|w| w == b"\r\n\r\n")
                            {
                                match parse_content_length_strict(
                                    &self.pending[idx].req_buf[..hdr_end],
                                ) {
                                    Ok(cl) => {
                                        let total = hdr_end.saturating_add(4).saturating_add(cl);
                                        if (cl > MAX_ADMIN_BODY_BYTES
                                            || total > MAX_ADMIN_REQ_BYTES)
                                            && let Err(early) =
                                                self.admit_upload(idx, hdr_end, cl, now)
                                        {
                                            self.pending[idx].early_error_status = Some(early);
                                            ready = true;
                                            break;
                                        }
                                        self.pending[idx].expected_total_len = Some(total);
                                    }
                                    Err(msg) => {
                                        self.pending[idx].early_error_status = Some((400, msg));
                                        ready = true;
                                        break;
                                    }
                                }
                            }
                            let conn = &self.pending[idx];
                            if let Some(target_len) = conn.expected_total_len
                                && conn.req_buf.len() >= target_len
                            {
                                ready = true;
                                break;
                            }
                        }
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                || e.kind() == io::ErrorKind::Interrupted =>
                        {
                            break;
                        }
                        Err(_) => {
                            done = true;
                            break;
                        }
                    }
                }
            }

            if !done && ready {
                let ip = self.pending[idx].ip;
                let early = self.pending[idx].early_error_status;
                let limit_ip = {
                    let buf = &self.pending[idx].req_buf;
                    let hdr_end = buf
                        .windows(4)
                        .position(|w| w == b"\r\n\r\n")
                        .unwrap_or(buf.len());
                    std::str::from_utf8(&buf[..hdr_end])
                        .map_or(ip, |headers| self.limiter_source(ip, headers))
                };
                let allowed = self.allow_ip(limit_ip, now);
                let resp = if !allowed {
                    build_json_response(429, r#"{"error":"rate limit exceeded"}"#)
                } else if let Some((status, err_json)) = early {
                    build_json_response(status, err_json)
                } else {
                    let raw = std::mem::take(&mut self.pending[idx].req_buf);
                    let upload = self.pending[idx].upload;
                    let extended_json = self.pending[idx].extended_json;
                    self.process_request(&raw, ip, now, upload, extended_json, &mut handler)
                };
                self.pending[idx].resp_buf = resp;
                self.pending[idx].resp_written = 0;
                self.pending[idx].phase = Phase::Writing;
            }

            if !done && matches!(self.pending[idx].phase, Phase::Writing) {
                loop {
                    let conn = &mut self.pending[idx];
                    if conn.resp_written >= conn.resp_buf.len() {
                        let _ = conn.stream.flush();
                        let _ = conn.stream.shutdown(Shutdown::Write);
                        done = true;
                        break;
                    }
                    match conn.stream.write(&conn.resp_buf[conn.resp_written..]) {
                        Ok(0) => {
                            done = true;
                            break;
                        }
                        Ok(n) => conn.resp_written += n,
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                || e.kind() == io::ErrorKind::Interrupted =>
                        {
                            break;
                        }
                        Err(_) => {
                            done = true;
                            break;
                        }
                    }
                }
            }

            if done {
                self.pending.swap_remove(idx);
            } else {
                idx += 1;
            }
        }
    }

    /// Decides from the headers alone whether a request with a body above the normal 4 KiB cap
    /// may continue: only an authenticated `POST /v1/resources/upload` from an allowed Host and
    /// Origin, at most [`MAX_UPLOAD_BYTES`], with no other upload in flight.
    fn admit_upload(
        &mut self,
        idx: usize,
        hdr_end: usize,
        content_length: usize,
        now: Instant,
    ) -> Result<(), (u16, &'static str)> {
        const TOO_LARGE: (u16, &str) = (413, r#"{"error":"payload too large"}"#);
        let ip = self.pending[idx].ip;
        let Ok(headers) = std::str::from_utf8(&self.pending[idx].req_buf[..hdr_end]) else {
            return Err((400, r#"{"error":"invalid UTF-8 headers"}"#));
        };
        let headers = headers.to_owned();
        let limit_ip = self.limiter_source(ip, &headers);
        let mut first = headers.lines().next().unwrap_or("").split_whitespace();
        let method = first.next().unwrap_or("");
        let path = first.next().unwrap_or("").split('?').next().unwrap_or("");
        let is_ext_json = is_extended_feature_json_route(method, path);
        if method != "POST" || (path != UPLOAD_ROUTE && !is_ext_json) {
            return Err(TOO_LARGE);
        }
        if has_duplicate_security_header(&headers) {
            return Err((400, r#"{"error":"duplicate security header"}"#));
        }
        if self
            .check_admin_host(extract_header(&headers, "host"), ip)
            .is_err()
        {
            return Err((
                403,
                r#"{"error":"forbidden host","hint":"bind on loopback or forward from AMERICASM_ADMIN_TRUSTED_PROXIES for a configured origin"}"#,
            ));
        }
        if self
            .check_admin_origin(
                extract_header(&headers, "origin"),
                extract_header(&headers, "host"),
                extract_header(&headers, "x-forwarded-proto"),
                ip,
            )
            .is_err()
        {
            return Err((
                403,
                r#"{"error":"forbidden origin","hint":"configure AMERICASM_ADMIN_ALLOWED_ORIGINS (https://...) and AMERICASM_ADMIN_TRUSTED_PROXIES for proxied access"}"#,
            ));
        }
        if is_ext_json {
            if !is_player_signed_whitelist_route(method, path) {
                if self.is_auth_locked_out(limit_ip, now) {
                    return Err((429, r#"{"error":"auth throttled"}"#));
                }
                let token = extract_bearer_token(&headers).unwrap_or("");
                if !verify_token_hash_ct(&self.token_hash, token) {
                    if !token.is_empty() {
                        let _ = self.record_auth_failure(limit_ip, now);
                    }
                    return Err((401, r#"{"error":"unauthorized"}"#));
                }
            }
            if content_length > MAX_FEATURE_JSON_BODY_BYTES {
                return Err(TOO_LARGE);
            }
            let conn = &mut self.pending[idx];
            let total = hdr_end + 4 + content_length;
            conn.max_total = total;
            conn.extended_json = true;
            conn.req_buf
                .reserve(total.saturating_sub(conn.req_buf.len()));
            return Ok(());
        }
        if self.is_auth_locked_out(limit_ip, now) {
            return Err((429, r#"{"error":"auth throttled"}"#));
        }
        let token = extract_bearer_token(&headers).unwrap_or("");
        if !verify_token_hash_ct(&self.token_hash, token) {
            let _ = self.record_auth_failure(limit_ip, now);
            return Err((401, r#"{"error":"unauthorized"}"#));
        }
        if content_length > MAX_UPLOAD_BYTES {
            return Err(TOO_LARGE);
        }
        if self
            .pending
            .iter()
            .enumerate()
            .any(|(i, c)| i != idx && c.upload)
        {
            return Err((503, r#"{"error":"another upload is in progress"}"#));
        }
        let conn = &mut self.pending[idx];
        let total = hdr_end + 4 + content_length;
        conn.max_total = total;
        conn.upload = true;
        conn.deadline = now + UPLOAD_DEADLINE;
        conn.req_buf
            .reserve(total.saturating_sub(conn.req_buf.len()));
        Ok(())
    }

    fn allow_ip(&mut self, ip: IpAddr, now: Instant) -> bool {
        let ip = crate::asset_http::limiter_key(ip);
        if self.ip_buckets.len() >= MAX_TRACKED_ADMIN_IPS && !self.ip_buckets.contains_key(&ip) {
            self.ip_buckets.retain(|_, b| {
                now.saturating_duration_since(b.last_seen) < Duration::from_secs(60)
            });
            if self.ip_buckets.len() >= MAX_TRACKED_ADMIN_IPS {
                // Admit the new source by evicting the least-recently-seen entry, sparing
                // recently throttled ones so an IP rotation flood cannot reset active limits.
                let victim = self
                    .ip_buckets
                    .iter()
                    .min_by_key(|(_, b)| {
                        let throttled = b.throttled_at.is_some_and(|t| {
                            now.saturating_duration_since(t) < Duration::from_secs(60)
                        });
                        (throttled, b.last_seen)
                    })
                    .map(|(k, _)| *k);
                if let Some(k) = victim {
                    self.ip_buckets.remove(&k);
                }
            }
        }
        let tracked = self
            .ip_buckets
            .entry(ip)
            .or_insert_with(|| TrackedAdminBucket {
                bucket: TokenBucket::new(30.0, 15.0, now),
                last_seen: now,
                throttled_at: None,
            });
        tracked.last_seen = now;
        let ok = tracked.bucket.allow(1.0, now);
        if !ok {
            tracked.throttled_at = Some(now);
        }
        ok
    }

    /// The address rate limits and the wrong-token lockout count against. Behind a reverse
    /// proxy listed in `AMERICASM_ADMIN_TRUSTED_PROXIES` every visitor shares the proxy's
    /// address, so one stranger sending wrong tokens would lock the real admin out. For those
    /// peers the last `X-Forwarded-For` entry (the one the proxy itself appended) is used.
    fn limiter_source(&self, peer: IpAddr, headers: &str) -> IpAddr {
        if !self.trusted_proxies.contains(&peer) {
            return peer;
        }
        headers
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .filter(|(k, _)| k.trim().eq_ignore_ascii_case("x-forwarded-for"))
            .last()
            .and_then(|(_, v)| v.rsplit(',').next())
            .and_then(|last| last.trim().parse::<IpAddr>().ok())
            .map(crate::bans::canonicalize_ip)
            .unwrap_or(peer)
    }

    fn is_auth_locked_out(&mut self, ip: IpAddr, now: Instant) -> bool {
        let ip = crate::asset_http::limiter_key(ip);
        // An untracked source (including when the table is full) has no recorded failures.
        self.auth_failures
            .get(&ip)
            .is_some_and(|w| w.locked_until.is_some_and(|until| now < until))
    }

    fn record_auth_failure(&mut self, ip: IpAddr, now: Instant) -> bool {
        let ip = crate::asset_http::limiter_key(ip);
        if self.auth_failures.len() >= MAX_TRACKED_ADMIN_IPS
            && !self.auth_failures.contains_key(&ip)
        {
            self.auth_failures.retain(|_, w| {
                w.locked_until.is_some_and(|until| now < until)
                    || now.saturating_duration_since(w.window_start) < ADMIN_AUTH_LOCKOUT
            });
            if self.auth_failures.len() >= MAX_TRACKED_ADMIN_IPS {
                // Evict an unlocked entry first (oldest window); only if every entry is an
                // active lockout drop the one expiring soonest. Never refuse a new source.
                let victim = self
                    .auth_failures
                    .iter()
                    .min_by_key(|(_, w)| {
                        (
                            w.locked_until.is_some(),
                            w.locked_until.unwrap_or(w.window_start),
                        )
                    })
                    .map(|(k, _)| *k);
                if let Some(k) = victim {
                    self.auth_failures.remove(&k);
                }
            }
        }
        let w = self
            .auth_failures
            .entry(ip)
            .or_insert_with(|| AdminAuthFailureWindow {
                count: 0,
                window_start: now,
                locked_until: None,
            });
        if now.saturating_duration_since(w.window_start) >= ADMIN_AUTH_LOCKOUT {
            w.count = 0;
            w.window_start = now;
            w.locked_until = None;
        }
        w.count = w.count.saturating_add(1);
        if w.count >= MAX_ADMIN_AUTH_FAILURES {
            w.locked_until = Some(now + ADMIN_AUTH_LOCKOUT);
            return true;
        }
        false
    }

    fn process_request<F>(
        &mut self,
        raw: &[u8],
        ip: IpAddr,
        now: Instant,
        upload_admitted: bool,
        extended_json: bool,
        handler: &mut F,
    ) -> Vec<u8>
    where
        F: FnMut(AdminApiRequest) -> (u16, String),
    {
        let Some(hdr_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            return build_json_response(400, r#"{"error":"malformed HTTP request"}"#);
        };
        let Ok(header_str) = std::str::from_utf8(&raw[..hdr_end]) else {
            return build_json_response(400, r#"{"error":"invalid UTF-8 headers"}"#);
        };
        if let Err(err_json) = parse_content_length_strict(&raw[..hdr_end]) {
            return build_json_response(400, err_json);
        }
        if has_duplicate_security_header(header_str) {
            return build_json_response(400, r#"{"error":"duplicate security header"}"#);
        }
        if let Err(hint) = self.check_admin_host(extract_header(header_str, "host"), ip) {
            return build_json_response(
                403,
                &format!(r#"{{"error":"forbidden host","hint":"{hint}"}}"#),
            );
        }
        let body_bytes = &raw[hdr_end + 4..];
        let body_cap = if extended_json {
            MAX_FEATURE_JSON_BODY_BYTES
        } else {
            MAX_ADMIN_BODY_BYTES
        };
        if body_bytes.len() > body_cap && !upload_admitted {
            return build_json_response(413, r#"{"error":"payload too large"}"#);
        }
        let body_str = if body_bytes.len() > body_cap {
            ""
        } else {
            std::str::from_utf8(body_bytes).unwrap_or("")
        };

        let Some(first_line) = header_str.lines().next() else {
            return build_json_response(400, r#"{"error":"empty request line"}"#);
        };
        let mut parts = first_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let raw_target = parts.next().unwrap_or("");
        let (path, query) = match raw_target.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (raw_target, None),
        };

        // Defense-in-depth CSRF protection: reject untrusted Origin headers on POST /v1/*
        if method == "POST"
            && path.starts_with("/v1/")
            && let Err(hint) = self.check_admin_origin(
                extract_header(header_str, "origin"),
                extract_header(header_str, "host"),
                extract_header(header_str, "x-forwarded-proto"),
                ip,
            )
        {
            return build_json_response(
                403,
                &format!(r#"{{"error":"forbidden origin","hint":"{hint}"}}"#),
            );
        }

        // Lightweight unauthenticated liveness probe (zero secrets leaked) for Docker / Pterodactyl.
        if method == "GET" && path == "/health" {
            return build_json_response(200, r#"{"ok":true}"#);
        }

        // F02 Player-signed whitelist application endpoints (Ed25519 signature + server_id +
        // clock skew + anti-replay nonce; no admin Bearer token required).
        if is_player_signed_whitelist_route(method, path) {
            let (status, resp_body) = self.handle_player_whitelist_route(method, path, body_str);
            return build_json_response(status, &resp_body);
        }

        // Public static UI assets when serving the built-in localhost Web Admin Panel / /setup wizard.
        // Every `/v1/*` API route STILL requires constant-time BLAKE3 Bearer token verification below!
        if self.serve_web_ui {
            match (method, path) {
                ("GET", "/" | "/index.html") => {
                    return build_static_response(
                        200,
                        "text/html; charset=utf-8",
                        BUILTIN_PANEL_HTML,
                    );
                }
                ("GET", "/setup") => {
                    return build_static_response(
                        200,
                        "text/html; charset=utf-8",
                        BUILTIN_SETUP_HTML,
                    );
                }
                ("GET", "/panel.css") => {
                    return build_static_response(
                        200,
                        "text/css; charset=utf-8",
                        BUILTIN_PANEL_CSS,
                    );
                }
                ("GET", "/panel.js") => {
                    return build_static_response(
                        200,
                        "application/javascript; charset=utf-8",
                        BUILTIN_PANEL_JS,
                    );
                }
                _ => {}
            }
        }

        // Per-IP brute-force lockout checked BEFORE accepting any Bearer token.
        let limit_ip = self.limiter_source(ip, header_str);
        if self.is_auth_locked_out(limit_ip, now) {
            return build_json_response(429, r#"{"error":"auth throttled"}"#);
        }

        // Constant-time BLAKE3 bearer token verification on EVERY API request!
        let provided_token = extract_bearer_token(header_str).unwrap_or("");
        if !verify_token_hash_ct(&self.token_hash, provided_token) {
            // Only a wrong token is a guess. A request with no token is refused without counting:
            // any web page the admin opens can send those to 127.0.0.1 (no-cors fetch, CORS
            // preflight), and counting them let a page lock the admin out of their own panel.
            if !provided_token.is_empty() {
                let _ = self.record_auth_failure(limit_ip, now);
            }
            return build_json_response(401, r#"{"error":"unauthorized"}"#);
        }

        let caller = self.resolve_caller(ip, header_str, provided_token);

        // F20 per-request live UTC shift & explicit ACE deny verification when delegated operator headers are present.
        if let Some(err_resp) = self.check_temp_shift_headers(header_str) {
            return err_resp;
        }

        // Live hosted feature routes (F02 admin, F08 server rules, F16 resource config, F19 webhooks,
        // and authoritative F18 approvals / F20 temp-permissions).
        if let Some((status, resp_body)) = self.try_handle_feature_admin_route(
            &caller, method, path, query, body_str, header_str, handler,
        ) {
            return build_json_response(status, &resp_body);
        }

        let req = match (method, path) {
            ("GET", "/metrics") => AdminApiRequest::Metrics,
            ("GET", "/v1/status") => AdminApiRequest::Status,
            ("GET", "/v1/players") => AdminApiRequest::Players,
            ("GET", "/v1/resources") => AdminApiRequest::Resources,
            ("GET", "/v1/resmon") => AdminApiRequest::Resmon,
            ("GET", "/v1/scheduled-tasks") => AdminApiRequest::ScheduledTasks,
            ("POST", "/v1/scheduled-tasks/cancel") => {
                let Some(owner_resource) = parse_json_str(body_str, "owner_resource")
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                else {
                    return build_json_response(
                        400,
                        r#"{"error":"missing required 'owner_resource' field"}"#,
                    );
                };
                let Some(job_name) = parse_json_str(body_str, "job_name")
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                else {
                    return build_json_response(
                        400,
                        r#"{"error":"missing required 'job_name' field"}"#,
                    );
                };
                let reason = parse_json_str(body_str, "reason")
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "cancelled via admin api".to_owned());
                AdminApiRequest::CancelScheduledTask {
                    owner_resource,
                    job_name,
                    reason,
                }
            }
            ("GET", "/v1/convars") => AdminApiRequest::Convars,
            ("GET", "/v1/anticheat") => AdminApiRequest::AntiCheat,
            ("GET", "/v1/onesync") => AdminApiRequest::OneSync,
            ("POST", "/v1/backup") => AdminApiRequest::Backup,
            ("GET", "/v1/logs") => {
                let since = query.and_then(|q| parse_query_u64(q, "since")).unwrap_or(0);
                let limit = query
                    .and_then(|q| parse_query_usize(q, "limit"))
                    .unwrap_or(100)
                    .clamp(1, 256);
                let before = query.and_then(|q| parse_query_u64(q, "before")).unwrap_or(0);
                let level = query.and_then(|q| parse_query_str(q, "level")).unwrap_or_default();
                let target = query.and_then(|q| parse_query_str(q, "target")).unwrap_or_default();
                AdminApiRequest::Logs {
                    since,
                    before,
                    limit,
                    level,
                    target,
                }
            }
            ("GET", "/v1/setup") => AdminApiRequest::GetSetup,
            ("POST", "/v1/hot-reload") => match parse_json_bool(body_str, "enabled") {
                Some(on) => AdminApiRequest::SetHotReload(on),
                None => {
                    return build_json_response(400, r#"{"error":"send enabled: true or false"}"#);
                }
            },
            ("POST", "/v1/setup") if find_json_field_value(body_str, "recipe").is_some() => {
                match parse_json_str(body_str, "recipe").and_then(|r| r.parse().ok()) {
                    Some(recipe) => AdminApiRequest::ApplyRecipe(recipe),
                    None => {
                        return build_json_response(
                            400,
                            r#"{"error":"Choose the RP, Freeroam or Race recipe"}"#,
                        );
                    }
                }
            }
            ("POST", "/v1/setup") => {
                let patch = parse_setup_wizard_patch(body_str);
                if find_json_field_value(body_str, "starter").is_some() {
                    use crate::config::WorldPreset;
                    let starter = parse_json_str(body_str, "starter")
                        .and_then(|value| value.parse::<WorldPreset>().ok());
                    let Some(mode) =
                        starter.filter(|m| *m != WorldPreset::Custom && patch.is_empty())
                    else {
                        return build_json_response(
                            400,
                            r#"{"error":"Choose a starter separately from live settings"}"#,
                        );
                    };
                    AdminApiRequest::StageStarter(mode)
                } else {
                    if patch.is_empty() {
                        return build_json_response(
                            400,
                            r#"{"error":"missing valid setup fields"}"#,
                        );
                    }
                    AdminApiRequest::SaveSetup { patch }
                }
            }
            ("GET", "/v1/loading-screen") => AdminApiRequest::GetLoadingScreen,
            ("POST", "/v1/loading-screen") => {
                let patch = parse_loading_screen_patch(body_str);
                if patch.is_empty() {
                    return build_json_response(
                        400,
                        r#"{"error":"missing valid loading_screen fields"}"#,
                    );
                }
                AdminApiRequest::SetLoadingScreen { patch }
            }
            ("GET", "/v1/audit") => {
                let limit = query
                    .and_then(|q| parse_query_usize(q, "limit"))
                    .unwrap_or(50)
                    .clamp(1, 256);
                AdminApiRequest::Audit { limit }
            }
            ("GET" | "POST", "/v1/schedule" | "/v1/supervisor") => {
                AdminApiRequest::Maintenance {
                    supervisor: path == "/v1/supervisor",
                    body: (method == "POST").then(|| body_str.to_owned()),
                }
            }
            ("GET", "/v1/players/history") => {
                let query = query.unwrap_or_default();
                let mut search = String::new();
                let mut event = "all";
                for (key, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
                    match key {
                        "q" => match decode_search(value) {
                            Some(q) => search = q,
                            None => {
                                return build_json_response(400, r#"{"error":"invalid search"}"#);
                            }
                        },
                        "type" => event = value,
                        _ => {}
                    }
                }
                AdminApiRequest::PlayerHistory {
                    search,
                    event: event.to_owned(),
                    limit: parse_query_usize(query, "limit").unwrap_or(100),
                }
            }
            ("GET", "/v1/bans") => AdminApiRequest::Bans,
            ("GET", "/v1/switches") => AdminApiRequest::GetSwitches,
            ("POST", "/v1/switches") => {
                let patch = parse_switches_patch(body_str);
                if patch.is_empty() {
                    return build_json_response(
                        400,
                        r#"{"error":"missing valid boolean switch fields"}"#,
                    );
                }
                AdminApiRequest::SetSwitches { patch }
            }
            ("GET", "/v1/world-policy") => AdminApiRequest::GetWorldPolicy,
            ("POST", "/v1/world-policy") => match parse_world_policy_patch(body_str) {
                Ok(patch) if !patch.is_empty() => AdminApiRequest::SetWorldPolicy { patch },
                Ok(_) => {
                    return build_json_response(
                        400,
                        r#"{"error":"missing valid world-policy fields"}"#,
                    );
                }
                Err(msg) => {
                    return build_json_response(400, &format!(r#"{{"error":"{msg}"}}"#));
                }
            },
            ("GET", "/v1/whitelist") => AdminApiRequest::GetWhitelist,
            ("POST", "/v1/whitelist") => match parse_whitelist_patch(body_str) {
                Ok(patch) if !patch.is_empty() => AdminApiRequest::SetWhitelist { patch },
                Ok(_) => {
                    return build_json_response(
                        400,
                        r#"{"error":"missing valid whitelist fields"}"#,
                    );
                }
                Err(msg) => {
                    return build_json_response(400, &format!(r#"{{"error":"{msg}"}}"#));
                }
            },
            ("POST", "/v1/warn") => match parse_warning(body_str) {
                Ok(warning) => warning,
                Err(msg) => return build_json_response(400, &format!(r#"{{"error":"{msg}"}}"#)),
            },
            ("POST", "/v1/kick") => {
                let Some(pid) = parse_json_u16(body_str, "player_id").filter(|&id| id > 0) else {
                    return build_json_response(400, r#"{"error":"missing valid player_id"}"#);
                };
                let reason = parse_json_str(body_str, "reason")
                    .unwrap_or_else(|| "kicked via admin API".to_owned());
                AdminApiRequest::Kick {
                    actor: match staff_actor(body_str) {
                        Ok(a) => a,
                        Err(_) => return build_json_response(400, r#"{"error":"invalid actor"}"#),
                    },
                    player_id: PlayerId(pid),
                    reason,
                }
            }
            ("POST", "/v1/ban") => {
                let Some(pid) = parse_json_u16(body_str, "player_id").filter(|&id| id > 0) else {
                    return build_json_response(400, r#"{"error":"missing valid player_id"}"#);
                };
                let reason = parse_json_str(body_str, "reason")
                    .unwrap_or_else(|| "banned via admin API".to_owned());
                let minutes = match find_json_field_value(body_str, "minutes") {
                    None => None,
                    Some(_) => match parse_json_u32(body_str, "minutes")
                        .filter(|m| (1..=MAX_BAN_MINUTES).contains(m))
                    {
                        Some(m) => Some(m),
                        None => {
                            return build_json_response(
                                400,
                                r#"{"error":"minutes must be 1 to 525600 (one year)"}"#,
                            );
                        }
                    },
                };
                AdminApiRequest::Ban {
                    actor: match staff_actor(body_str) {
                        Ok(a) => a,
                        Err(_) => return build_json_response(400, r#"{"error":"invalid actor"}"#),
                    },
                    player_id: PlayerId(pid),
                    reason,
                    minutes,
                }
            }
            ("POST", "/v1/unban") => {
                let target = parse_json_str(body_str, "target")
                    .or_else(|| parse_json_str(body_str, "identity_id"))
                    .or_else(|| parse_json_str(body_str, "cta_id"))
                    .or_else(|| parse_json_str(body_str, "ip"))
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                let Some(target) = target else {
                    return build_json_response(400, r#"{"error":"missing unban target"}"#);
                };
                if target.len() > MAX_STRING_LEN {
                    return build_json_response(400, r#"{"error":"unban target too long"}"#);
                }
                AdminApiRequest::Unban {
                    actor: match staff_actor(body_str) {
                        Ok(a) => a,
                        Err(_) => return build_json_response(400, r#"{"error":"invalid actor"}"#),
                    },
                    target,
                }
            }
            ("POST", "/v1/console") => {
                let command = parse_json_str(body_str, "command")
                    .or_else(|| parse_json_str(body_str, "cmd"))
                    .or_else(|| parse_json_str(body_str, "line"))
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                let Some(command) = command else {
                    return build_json_response(400, r#"{"error":"missing console command"}"#);
                };
                if command.len() > MAX_STRING_LEN {
                    return build_json_response(400, r#"{"error":"console command too long"}"#);
                }
                AdminApiRequest::Console { command }
            }
            ("POST", "/v1/announce") => {
                let message = parse_json_str(body_str, "message")
                    .or_else(|| parse_json_str(body_str, "text"))
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                let Some(message) = message else {
                    return build_json_response(400, r#"{"error":"missing announcement message"}"#);
                };
                if message.len() > MAX_STRING_LEN {
                    return build_json_response(
                        400,
                        r#"{"error":"announcement message too long"}"#,
                    );
                }
                AdminApiRequest::Announce { message }
            }
            ("POST", "/v1/resource/start") => {
                let Some(resource) = parse_json_str(body_str, "resource")
                    .or_else(|| parse_json_str(body_str, "name"))
                    .filter(|s| !s.is_empty())
                else {
                    return build_json_response(400, r#"{"error":"missing resource name"}"#);
                };
                AdminApiRequest::StartResource { resource }
            }
            ("POST", "/v1/resource/stop") => {
                let Some(resource) = parse_json_str(body_str, "resource")
                    .or_else(|| parse_json_str(body_str, "name"))
                    .filter(|s| !s.is_empty())
                else {
                    return build_json_response(400, r#"{"error":"missing resource name"}"#);
                };
                AdminApiRequest::StopResource { resource }
            }
            ("POST", "/v1/resource/restart") => {
                let Some(resource) = parse_json_str(body_str, "resource")
                    .or_else(|| parse_json_str(body_str, "name"))
                    .filter(|s| !s.is_empty())
                else {
                    return build_json_response(400, r#"{"error":"missing resource name"}"#);
                };
                AdminApiRequest::RestartResource { resource }
            }
            ("POST", UPLOAD_ROUTE) => match parse_upload_pack(body_bytes) {
                Ok(pack) => AdminApiRequest::UploadResource { pack },
                Err(msg) => {
                    return build_json_response(
                        400,
                        &format!(r#"{{"error":"{}"}}"#, json_escape_min(&msg)),
                    );
                }
            },
            _ => return build_json_response(404, r#"{"error":"not found"}"#),
        };

        let is_metrics = matches!(req, AdminApiRequest::Metrics);
        let restarted_resource = match &req {
            AdminApiRequest::RestartResource { resource } => Some(resource.clone()),
            _ => None,
        };
        let (status, body) =
            self.execute_with_approval_gate(&caller, header_str, body_str, req, handler);
        if status == 200
            && let Some(resource) = restarted_resource
            && let Ok(mut cfg_store) = self.features.resource_configs.lock()
        {
            let _ = cfg_store.mark_resource_restarted(&resource);
        }
        if is_metrics {
            build_static_response(status, "text/plain; version=0.0.4; charset=utf-8", &body)
        } else {
            build_json_response(status, &body)
        }
    }

    fn resolve_caller(&self, ip: IpAddr, header_str: &str, provided_token: &str) -> ResolvedCaller {
        let bearer_cred_fp = *blake3::hash(provided_token.as_bytes()).as_bytes();
        let canonical_ip = crate::bans::canonicalize_ip(ip);
        let trusted_origin =
            canonical_ip.is_loopback() || self.trusted_proxies.contains(&canonical_ip);
        let delegation_ok = self.webpanel_delegation_hash.as_ref().is_some_and(|expected| {
            extract_header(header_str, "x-americasm-delegation-token")
                .is_some_and(|tok| verify_token_hash_ct(expected, tok))
        });
        let trusted_webpanel = trusted_origin
            && delegation_ok
            && extract_header(header_str, "x-americasm-interface")
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("webpanel"))
            && extract_header(header_str, "x-americasm-actor")
                .is_some_and(|s| !s.trim().is_empty())
            && parse_effective_role_level(header_str).is_some()
            && parse_permanent_role_level(header_str).is_some()
            && parse_cred_fp_header(header_str).is_some();
        ResolvedCaller {
            trusted_webpanel,
            bearer_cred_fp,
        }
    }

    fn check_temp_shift_headers(&self, header_str: &str) -> Option<Vec<u8>> {
        let actor = extract_header(header_str, "x-americasm-actor")?;
        let required_perm = extract_header(header_str, "x-americasm-required-perm")
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let ace_guard = self
            .features
            .ace
            .as_ref()
            .and_then(|a| a.lock().ok());
        let mgr = self
            .features
            .temp_permissions
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        // Explicit ACE `deny` ALWAYS takes precedence over both permanent roles and F20 temporary grants.
        if let (Some(perm), Some(engine)) = (required_perm, ace_guard.as_deref())
            && mgr.is_explicitly_denied(actor, engine, perm)
        {
            return Some(build_json_response(
                403,
                r#"{"error":"forbidden: explicitly denied by ACE policy"}"#,
            ));
        }

        let req_role_str = extract_header(header_str, "x-americasm-required-role")?;
        let perm_role_str = extract_header(header_str, "x-americasm-permanent-role")?;
        let required_level = parse_role_level(req_role_str)?;
        let permanent_level = parse_role_level(perm_role_str)?;
        if permanent_level >= required_level {
            return None;
        }
        let now_unix = self.features.now_unix();
        let role_ok = mgr.check_role_at(actor, permanent_level, required_level, now_unix);
        let perm_ok = required_perm.is_some_and(|p| {
            mgr.check_permission_at(actor, permanent_level, ace_guard.as_deref(), p, now_unix)
        });
        if role_ok || perm_ok {
            None
        } else {
            Some(build_json_response(
                403,
                r#"{"error":"forbidden: temporary staff shift is inactive, expired, or revoked"}"#,
            ))
        }
    }

    fn handle_player_whitelist_route(
        &self,
        method: &str,
        path: &str,
        body_str: &str,
    ) -> (u16, String) {
        let now_unix = self.features.now_unix();
        match (method, path) {
            ("GET", "/v1/whitelist/form") => {
                let store = self
                    .features
                    .whitelist_apps
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                (200, encode_form_spec_response(&store))
            }
            ("POST", "/v1/whitelist/apply") => {
                let req = match parse_signed_submit_json(body_str) {
                    Ok(r) => r,
                    Err(e) => return (400, encode_error_json(&e)),
                };
                let mut store = self
                    .features
                    .whitelist_apps
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let candidate_id = req.verify(store.server_id(), now_unix).ok();
                let already_whitelisted = candidate_id.as_ref().is_some_and(|cid| {
                    let cid = cid.as_str();
                    self.features
                        .is_whitelisted_hook
                        .as_ref()
                        .is_some_and(|f| f(cid))
                        || store.is_identity_admitted(cid)
                });
                match store.submit_signed(&req, already_whitelisted, now_unix) {
                    Ok(outcome) => {
                        if let Err(err) = self.features.persist_whitelist_if_configured(&store) {
                            return (500, encode_error_json(&err));
                        }
                        if let (Some(url), Some(ev)) = (
                            store.config().discord_webhook_url.as_deref(),
                            outcome.discord_event.as_ref(),
                        ) {
                            let _ = dispatch_discord_webhook(&self.features.webhook_handle, url, ev);
                        }
                        (201, encode_submit_response(&outcome.record))
                    }
                    Err(e) => (e.http_status(), encode_error_json(&e.to_string())),
                }
            }
            ("POST", "/v1/whitelist/withdraw") => {
                let req = match parse_signed_withdraw_json(body_str) {
                    Ok(r) => r,
                    Err(e) => return (400, encode_error_json(&e)),
                };
                let mut store = self
                    .features
                    .whitelist_apps
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                match store.withdraw_signed(&req, now_unix) {
                    Ok(rec) => {
                        if let Err(err) = self.features.persist_whitelist_if_configured(&store) {
                            return (500, encode_error_json(&err));
                        }
                        (200, encode_submit_response(&rec))
                    }
                    Err(e) => (e.http_status(), encode_error_json(&e.to_string())),
                }
            }
            ("POST", "/v1/whitelist/status") => {
                let req = match parse_signed_status_query_json(body_str) {
                    Ok(r) => r,
                    Err(e) => return (400, encode_error_json(&e)),
                };
                let mut store = self
                    .features
                    .whitelist_apps
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let candidate_id = req.verify(store.server_id(), now_unix).ok();
                let is_wl = candidate_id.as_ref().is_some_and(|cid| {
                    let cid = cid.as_str();
                    self.features
                        .is_whitelisted_hook
                        .as_ref()
                        .is_some_and(|f| f(cid))
                        || store.is_identity_admitted(cid)
                });
                match store.query_status_signed(&req, is_wl, now_unix) {
                    Ok(status) => (200, encode_status_response(&status)),
                    Err(e) => (e.http_status(), encode_error_json(&e.to_string())),
                }
            }
            ("POST", "/v1/whitelist/notifications/ack") => {
                let req = match parse_signed_notification_ack_json(body_str) {
                    Ok(r) => r,
                    Err(e) => return (400, encode_error_json(&e)),
                };
                let mut store = self
                    .features
                    .whitelist_apps
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                match store.ack_notifications_signed(&req, now_unix) {
                    Ok(acked) => {
                        if let Err(err) = self.features.persist_whitelist_if_configured(&store) {
                            return (500, encode_error_json(&err));
                        }
                        (200, format!(r#"{{"ok":true,"acknowledged":{acked}}}"#))
                    }
                    Err(e) => (e.http_status(), encode_error_json(&e.to_string())),
                }
            }
            _ => (404, r#"{"error":"not found"}"#.to_owned()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_handle_feature_admin_route<F>(
        &mut self,
        caller: &ResolvedCaller,
        method: &str,
        path: &str,
        query: Option<&str>,
        body_str: &str,
        header_str: &str,
        handler: &mut F,
    ) -> Option<(u16, String)>
    where
        F: FnMut(AdminApiRequest) -> (u16, String),
    {
        // Authoritative F18 approvals & F20 temporary permissions endpoints (single source of truth).
        if let Some(res) =
            self.try_handle_authz_route(caller, method, path, body_str, header_str, handler)
        {
            return Some(res);
        }

        // Enforce F18 dual-control gate on ALL mutating feature POST routes before executing!
        if let Some(gated_action) = feature_route_sensitive_action(method, path, body_str) {
            let iface = resolved_interface(caller);
            let requires = self
                .features
                .approvals
                .lock()
                .policy()
                .requires_approval(&gated_action, iface);
            if requires {
                let proposal_id = extract_header(header_str, "x-americasm-proposal-id")
                    .map(str::to_owned)
                    .or_else(|| parse_json_str(body_str, "proposal_id"));
                let Some(proposal_id) = proposal_id.filter(|s| !s.trim().is_empty()) else {
                    return Some((
                        409,
                        format!(
                            r#"{{"error":"dual approval required","requires_approval":true,"action":"{}"}}"#,
                            json_escape_min(gated_action.as_str())
                        ),
                    ));
                };
                let (actor, perm_role) = match extract_actor_context(caller, header_str) {
                    Ok(a) => a,
                    Err(err_resp) => return Some(err_resp),
                };
                if gated_action.min_actor_role() >= 4 && perm_role < 4 {
                    return Some((
                        403,
                        encode_error_json("forbidden: permanent superadmin role required"),
                    ));
                }
                let mut params = BTreeMap::new();
                params.insert("route".to_owned(), path.to_owned());
                params.insert(
                    "payload_blake3".to_owned(),
                    canonical_payload_digest_hex(body_str),
                );
                let target = parse_json_str(body_str, "resource")
                    .or_else(|| parse_json_str(body_str, "application_id"))
                    .unwrap_or_else(|| path.to_owned());
                let reason = parse_json_str(body_str, "reason")
                    .unwrap_or_else(|| format!("Admin HTTP {}", gated_action.as_str()));
                let spec = match ApprovalProposalSpec::new(gated_action, target, params, reason) {
                    Ok(s) => s,
                    Err(e) => return Some((400, encode_error_json(&e.to_string()))),
                };
                let now_unix = self.features.now_unix();
                let approvals = Arc::clone(&self.features.approvals);
                let mut resp_slot: Option<(u16, String)> = None;
                let exec_res = approvals.execute_approved(&proposal_id, &actor, &spec, now_unix, || {
                    let Some((st, resp)) = self.execute_feature_admin_route_inner(
                        method, path, query, body_str, header_str,
                    ) else {
                        return Err("feature route not found".to_owned());
                    };
                    let ok = (200..300).contains(&st);
                    resp_slot = Some((st, resp.clone()));
                    if ok {
                        Ok(format!("HTTP {st}"))
                    } else {
                        Err(format!("HTTP {st}: {resp}"))
                    }
                });
                return Some(match exec_res {
                    Ok(_) => resp_slot.unwrap_or((200, r#"{"ok":true}"#.to_owned())),
                    Err(ApprovalError::ExecutionFailed(_)) => resp_slot
                        .unwrap_or((500, r#"{"error":"approved feature mutation failed"}"#.to_owned())),
                    Err(e) => (approval_err_status(&e), encode_error_json(&e.to_string())),
                });
            }
        }

        self.execute_feature_admin_route_inner(method, path, query, body_str, header_str)
    }

    fn execute_feature_admin_route_inner(
        &mut self,
        method: &str,
        path: &str,
        query: Option<&str>,
        body_str: &str,
        header_str: &str,
    ) -> Option<(u16, String)> {
        let now_unix = self.features.now_unix();
        match (method, path) {
            // ---- F02 Whitelist Applications (Admin routes) ----
            ("GET", "/v1/whitelist/applications") => {
                let filter = parse_list_filter_query(query);
                let ctx = ReviewerContext::new("admin_http", ReviewerRole::Superadmin);
                let mut store = self
                    .features
                    .whitelist_apps
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                Some(match store.list_applications(&ctx, &filter, now_unix) {
                    Ok(page) => (200, encode_list_page_json(&page)),
                    Err(e) => (e.http_status(), encode_error_json(&e.to_string())),
                })
            }
            ("GET", "/v1/whitelist/applications/config") => {
                let store = self
                    .features
                    .whitelist_apps
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                Some((
                    200,
                    encode_config_json_redacted(
                        store.server_id(),
                        &self.features.server_name,
                        store.config(),
                    ),
                ))
            }
            ("POST", "/v1/whitelist/applications/config") => {
                let ctx = match parse_reviewer_context_json(body_str) {
                    Ok(c) => c,
                    Err(e) => return Some((400, encode_error_json(&e))),
                };
                let mut store = self
                    .features
                    .whitelist_apps
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let res = parse_whitelist_app_config_patch_json(body_str, store.config())
                    .map_err(WhitelistAppError::InvalidConfig)
                    .and_then(|next| store.update_config(&ctx, next));
                Some(match res {
                    Ok(()) => {
                        if let Err(err) = self.features.persist_whitelist_if_configured(&store) {
                            return Some((500, encode_error_json(&err)));
                        }
                        (
                            200,
                            encode_config_json_redacted(
                                store.server_id(),
                                &self.features.server_name,
                                store.config(),
                            ),
                        )
                    }
                    Err(e) => (e.http_status(), encode_error_json(&e.to_string())),
                })
            }
            ("POST", "/v1/whitelist/applications/review") => {
                let ctx = match parse_reviewer_context_json(body_str) {
                    Ok(c) => c,
                    Err(e) => return Some((400, encode_error_json(&e))),
                };
                let mut store = self
                    .features
                    .whitelist_apps
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let res = parse_review_decision_json(body_str)
                    .map_err(WhitelistAppError::ValidationFailed)
                    .and_then(|req| store.review_application(&ctx, req, now_unix));
                Some(match res {
                    Ok(outcome) => {
                        if let Err(err) = self.features.persist_whitelist_if_configured(&store) {
                            return Some((500, encode_error_json(&err)));
                        }
                        if let Some(ref cid) = outcome.should_add_to_whitelist
                            && let Some(ref admit) = self.features.on_whitelist_admit_hook
                        {
                            admit(cid);
                        }
                        if let (Some(url), Some(ev)) = (
                            store.config().discord_webhook_url.as_deref(),
                            outcome.discord_event.as_ref(),
                        ) {
                            let _ =
                                dispatch_discord_webhook(&self.features.webhook_handle, url, ev);
                        }
                        (200, encode_review_outcome_json(&outcome))
                    }
                    Err(e) => (e.http_status(), encode_error_json(&e.to_string())),
                })
            }
            ("POST", "/v1/whitelist/applications/delete") => {
                let ctx = match parse_reviewer_context_json(body_str) {
                    Ok(c) => c,
                    Err(e) => return Some((400, encode_error_json(&e))),
                };
                let mut store = self
                    .features
                    .whitelist_apps
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let res = match parse_delete_request_json(body_str) {
                    Ok(DeleteWhitelistAppTarget::ApplicationId(aid)) => store
                        .delete_application(&ctx, &aid)
                        .map(|removed| format!(r#"{{"ok":true,"removed":{removed}}}"#)),
                    Ok(DeleteWhitelistAppTarget::IdentityId(cid)) => store
                        .delete_identity_data(&ctx, &cid)
                        .map(|deleted| format!(r#"{{"ok":true,"deleted":{deleted}}}"#)),
                    Err(e) => Err(WhitelistAppError::ValidationFailed(e)),
                };
                Some(match res {
                    Ok(json) => {
                        if let Err(err) = self.features.persist_whitelist_if_configured(&store) {
                            return Some((500, encode_error_json(&err)));
                        }
                        (200, json)
                    }
                    Err(e) => (e.http_status(), encode_error_json(&e.to_string())),
                })
            }
            ("POST", "/v1/whitelist/applications/purge") => {
                let ctx = match parse_reviewer_context_json(body_str) {
                    Ok(c) => c,
                    Err(e) => return Some((400, encode_error_json(&e))),
                };
                let mut store = self
                    .features
                    .whitelist_apps
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if !ctx.role.allows(store.config().min_config_role) {
                    return Some((
                        403,
                        encode_error_json(
                            "permission denied: insufficient role for retention purge",
                        ),
                    ));
                }
                let report = store.purge_retention(now_unix);
                if let Err(err) = self.features.persist_whitelist_if_configured(&store) {
                    return Some((500, encode_error_json(&err)));
                }
                Some((200, encode_purge_report_json(report)))
            }

            // ---- F08 Interactive Versioned Server Rules ----
            ("GET" | "POST", p) if p == "/v1/rules" || p.starts_with("/v1/rules/") => {
                let actor = extract_header(header_str, "x-americasm-actor")
                    .or_else(|| parse_json_str(body_str, "actor").as_deref().map(|_| ""))
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| parse_json_str(body_str, "actor"))
                    .unwrap_or_else(|| "admin_http".to_owned());
                let mut rules = self
                    .features
                    .server_rules
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let (status, resp, effects) = rules.handle_admin_json_request_with_effects(
                    method, p, query, body_str, &actor, now_unix,
                );
                if let Some(pub_res) = effects
                    && let Some(ref refresh_cb) = self.features.on_rules_prompt_refresh
                {
                    for (pid, refreshed_prompt) in pub_res.invalidated_pending_players {
                        refresh_cb(pid, refreshed_prompt);
                    }
                }
                Some((status, resp))
            }

            // ---- F16 Visual Resource Configuration ----
            ("GET", "/v1/ops/resource-config") => {
                let store = self
                    .features
                    .resource_configs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                Some(match query.and_then(|q| parse_query_str(q, "resource")) {
                    Some(resource) => match store.get_redacted_config_json(&resource) {
                        Ok(json) => (200, json),
                        Err(err) => (config_err_status(&err), err.to_json()),
                    },
                    None => (200, store.list_resources_json()),
                })
            }
            ("GET", "/v1/ops/resource-config/history") => {
                let Some(resource) = query.and_then(|q| parse_query_str(q, "resource")) else {
                    return Some((400, r#"{"error":"missing resource parameter"}"#.to_owned()));
                };
                let limit = query
                    .and_then(|q| parse_query_usize(q, "limit"))
                    .unwrap_or(50)
                    .clamp(1, 200);
                let store = self
                    .features
                    .resource_configs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                Some(match store.history_json(&resource, limit) {
                    Ok(json) => (200, json),
                    Err(err) => (config_err_status(&err), err.to_json()),
                })
            }
            ("POST", "/v1/ops/resource-config/apply") => {
                let Some(resource) = parse_json_str(body_str, "resource") else {
                    return Some((400, r#"{"error":"missing resource name"}"#.to_owned()));
                };
                let Some(values_json) = extract_top_level_json_object(body_str, "values") else {
                    return Some((400, r#"{"error":"missing values JSON object"}"#.to_owned()));
                };
                let actor = parse_config_actor(body_str, header_str);
                let reason = parse_json_str(body_str, "reason")
                    .unwrap_or_else(|| "Updated via Admin HTTP".to_owned());
                let mut store = self
                    .features
                    .resource_configs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let schema = match store.schema(&resource) {
                    Some(s) => s.clone(),
                    None => {
                        let err = ConfigStoreError::UnknownResource(resource);
                        return Some((config_err_status(&err), err.to_json()));
                    }
                };
                let patch = match parse_config_patch_json(&schema, &values_json) {
                    Ok(p) => p,
                    Err(errs) => {
                        let err = ConfigStoreError::ValidationFailed(errs);
                        return Some((config_err_status(&err), err.to_json()));
                    }
                };
                let hook = self.features.on_resource_apply_hook.clone();
                let res = store.apply_patch_with_hook(
                    &resource,
                    &actor,
                    &patch,
                    &reason,
                    |res_name, vals| match &hook {
                        Some(cb) => cb(res_name, vals),
                        None => Ok(()),
                    },
                );
                Some(match res {
                    Ok(outcome) => (200, outcome.to_json()),
                    Err(err) => (config_err_status(&err), err.to_json()),
                })
            }
            ("POST", "/v1/ops/resource-config/reset") => {
                let Some(resource) = parse_json_str(body_str, "resource") else {
                    return Some((400, r#"{"error":"missing resource name"}"#.to_owned()));
                };
                let actor = parse_config_actor(body_str, header_str);
                let reason = parse_json_str(body_str, "reason")
                    .unwrap_or_else(|| "Reset to defaults".to_owned());
                let mut store = self
                    .features
                    .resource_configs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let hook = self.features.on_resource_apply_hook.clone();
                let res = store.reset_to_defaults_with_hook(
                    &resource,
                    &actor,
                    None,
                    &reason,
                    |res_name, vals| match &hook {
                        Some(cb) => cb(res_name, vals),
                        None => Ok(()),
                    },
                );
                Some(match res {
                    Ok(outcome) => (200, outcome.to_json()),
                    Err(err) => (config_err_status(&err), err.to_json()),
                })
            }
            ("POST", "/v1/ops/resource-config/rollback") => {
                let Some(resource) = parse_json_str(body_str, "resource") else {
                    return Some((400, r#"{"error":"missing resource name"}"#.to_owned()));
                };
                let Some(revision) = parse_json_u64(body_str, "revision") else {
                    return Some((400, r#"{"error":"missing valid revision"}"#.to_owned()));
                };
                let actor = parse_config_actor(body_str, header_str);
                let reason = parse_json_str(body_str, "reason")
                    .unwrap_or_else(|| format!("Rollback to revision {revision}"));
                let mut store = self
                    .features
                    .resource_configs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let hook = self.features.on_resource_apply_hook.clone();
                let res = store.rollback_to_revision_with_hook(
                    &resource,
                    &actor,
                    revision,
                    &reason,
                    |res_name, vals| match &hook {
                        Some(cb) => cb(res_name, vals),
                        None => Ok(()),
                    },
                );
                Some(match res {
                    Ok(outcome) => (200, outcome.to_json()),
                    Err(err) => (config_err_status(&err), err.to_json()),
                })
            }

            // ---- F19 Reliable Webhook Delivery Admin Routes ----
            ("GET", "/v1/ops/webhooks") => {
                let status = match query.and_then(|q| parse_query_str(q, "status")) {
                    Some(raw) => match DeliveryStatus::parse(&raw) {
                        Some(s) => Some(s),
                        None => {
                            return Some((
                                400,
                                r#"{"error":"invalid webhook status filter"}"#.to_owned(),
                            ));
                        }
                    },
                    None => None,
                };
                let limit = query
                    .and_then(|q| parse_query_usize(q, "limit"))
                    .unwrap_or(50)
                    .clamp(1, 200);
                Some(match self.features.webhook_handle.list_deliveries_json(status, limit) {
                    Ok(json) => (200, json),
                    Err(err) => (webhook_err_status(&err), encode_error_json(&err.to_string())),
                })
            }
            ("GET", "/v1/ops/webhooks/detail") => {
                let Some(id) = query.and_then(|q| parse_query_str(q, "id")) else {
                    return Some((400, r#"{"error":"missing id parameter"}"#.to_owned()));
                };
                Some(match self.features.webhook_handle.delivery_detail_json(&id) {
                    Ok(json) => (200, json),
                    Err(err) => (webhook_err_status(&err), encode_error_json(&err.to_string())),
                })
            }
            ("POST", "/v1/ops/webhooks/retry") => {
                let Some(id) = parse_json_str(body_str, "delivery_id") else {
                    return Some((400, r#"{"error":"missing delivery_id"}"#.to_owned()));
                };
                let extend_ttl = parse_json_u64(body_str, "extend_ttl_secs");
                Some(match self.features.webhook_handle.manual_retry(&id, extend_ttl) {
                    Ok(view) => (200, format!(r#"{{"ok":true,"delivery":{}}}"#, view.to_json())),
                    Err(err) => (webhook_err_status(&err), encode_error_json(&err.to_string())),
                })
            }
            ("POST", "/v1/ops/webhooks/cancel") => {
                let Some(id) = parse_json_str(body_str, "delivery_id") else {
                    return Some((400, r#"{"error":"missing delivery_id"}"#.to_owned()));
                };
                Some(match self.features.webhook_handle.cancel_delivery(&id) {
                    Ok(view) => (200, format!(r#"{{"ok":true,"delivery":{}}}"#, view.to_json())),
                    Err(err) => (webhook_err_status(&err), encode_error_json(&err.to_string())),
                })
            }
            _ => None,
        }
    }

    fn execute_with_approval_gate<F>(
        &self,
        caller: &ResolvedCaller,
        header_str: &str,
        body_str: &str,
        req: AdminApiRequest,
        handler: &mut F,
    ) -> (u16, String)
    where
        F: FnMut(AdminApiRequest) -> (u16, String),
    {
        let Some((action, target, params)) = sensitive_action_for_request(&req) else {
            return handler(req);
        };
        let iface = resolved_interface(caller);
        let requires = self
            .features
            .approvals
            .lock()
            .policy()
            .requires_approval(&action, iface);
        if !requires {
            return handler(req);
        }

        let proposal_id = extract_header(header_str, "x-americasm-proposal-id")
            .map(str::to_owned)
            .or_else(|| parse_json_str(body_str, "proposal_id"));
        let Some(proposal_id) = proposal_id.filter(|s| !s.trim().is_empty()) else {
            return (
                409,
                format!(
                    r#"{{"error":"dual approval required","requires_approval":true,"action":"{}"}}"#,
                    json_escape_min(action.as_str())
                ),
            );
        };
        let (actor, perm_role) = match extract_actor_context(caller, header_str) {
            Ok(a) => a,
            Err(err_resp) => return err_resp,
        };
        if action.min_actor_role() >= 4 && perm_role < 4 {
            return (
                403,
                encode_error_json("forbidden: permanent superadmin role required"),
            );
        }
        let reason = parse_json_str(body_str, "reason")
            .unwrap_or_else(|| format!("Admin HTTP {}", action.as_str()));
        let spec = match ApprovalProposalSpec::new(action, target, params, reason) {
            Ok(s) => s,
            Err(e) => return (400, encode_error_json(&e.to_string())),
        };
        let now_unix = self.features.now_unix();
        let mut response_slot: Option<(u16, String)> = None;
        let exec_res =
            self.features
                .approvals
                .execute_approved(&proposal_id, &actor, &spec, now_unix, || {
                    let (st, resp) = handler(req);
                    let ok = (200..300).contains(&st);
                    response_slot = Some((st, resp.clone()));
                    if ok {
                        Ok(format!("HTTP {st}"))
                    } else {
                        Err(format!("HTTP {st}: {resp}"))
                    }
                });
        match exec_res {
            Ok(_) => response_slot.unwrap_or((200, r#"{"ok":true}"#.to_owned())),
            Err(ApprovalError::ExecutionFailed(_)) => {
                response_slot.unwrap_or((500, r#"{"error":"approved action execution failed"}"#.to_owned()))
            }
            Err(e) => (approval_err_status(&e), encode_error_json(&e.to_string())),
        }
    }

    fn try_handle_authz_route<F>(
        &mut self,
        caller: &ResolvedCaller,
        method: &str,
        path: &str,
        body_str: &str,
        header_str: &str,
        handler: &mut F,
    ) -> Option<(u16, String)>
    where
        F: FnMut(AdminApiRequest) -> (u16, String),
    {
        let now_unix = self.features.now_unix();
        match (method, path) {
            // ---- F18 Authoritative Approval Endpoints ----
            ("GET", "/v1/approvals/policy") => {
                let json = self.features.approvals.lock().policy().to_json();
                Some((200, json))
            }
            ("POST", "/v1/approvals/policy") => {
                let Some(perm_role) = parse_permanent_role_level(header_str) else {
                    return Some((
                        403,
                        encode_error_json(
                            "forbidden: explicit X-AmericasM-Permanent-Role superadmin header required",
                        ),
                    ));
                };
                if perm_role < 4 {
                    return Some((
                        403,
                        encode_error_json(
                            "forbidden: permanent superadmin role required to modify approval policy",
                        ),
                    ));
                }
                let actor = match extract_actor_context_with_role(caller, header_str, perm_role) {
                    Ok(a) => a,
                    Err(err_resp) => return Some(err_resp),
                };
                let mut next = self.features.approvals.lock().policy().clone();
                if let Some(enabled) = parse_json_bool(body_str, "enabled") {
                    next.enabled = enabled;
                }
                if let Some(ttl) = parse_json_u64(body_str, "default_ttl_secs") {
                    next.default_ttl_secs = ttl;
                }
                if let Some(raw_actions) = parse_json_str(body_str, "required_actions") {
                    let mut set = BTreeSet::new();
                    for item in raw_actions.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        match SensitiveAction::parse(item) {
                            Ok(a) => {
                                set.insert(a);
                            }
                            Err(e) => return Some((400, encode_error_json(&e.to_string()))),
                        }
                    }
                    next.required_actions = set;
                }
                if let Some(raw_ifaces) = parse_json_str(body_str, "enforced_interfaces") {
                    let mut set = BTreeSet::new();
                    for item in raw_ifaces.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        match AdminInterface::parse(item) {
                            Ok(i) => {
                                set.insert(i);
                            }
                            Err(e) => return Some((400, encode_error_json(&e.to_string()))),
                        }
                    }
                    next.enforced_interfaces = set;
                }
                let next_norm = next.normalized();
                let reason = parse_json_str(body_str, "reason")
                    .unwrap_or_else(|| "Approval policy update".to_owned());
                let outcome = self.features.approvals.lock().request_policy_update(
                    &actor,
                    next_norm.clone(),
                    &reason,
                    now_unix,
                );
                Some(match outcome {
                    Ok(GateOutcome::ExecuteDirectly) => {
                        let pol_enabled = self.features.approvals.lock().policy().enabled;
                        let pol_json = self.features.approvals.lock().policy().to_json();
                        if pol_enabled && self.webpanel_delegation_hash.is_none() {
                            tracing::warn!(
                                "F18 dual-control enabled without webpanel_delegation_token / AMERICASM_WEBPANEL_DELEGATION_TOKEN; multi-admin WebPanel approvals will fail closed until a shared delegation secret is configured"
                            );
                            (
                                200,
                                format!(
                                    r#"{{"ok":true,"warning":"webpanel_delegation_token not configured; configure webpanel_delegation_token in server.toml/server.cfg or AMERICASM_WEBPANEL_DELEGATION_TOKEN on both americasm-server and americasm-webpanel for multi-admin WebPanel approvals","policy":{pol_json}}}"#
                                ),
                            )
                        } else {
                            (200, format!(r#"{{"ok":true,"policy":{pol_json}}}"#))
                        }
                    }
                    Ok(GateOutcome::ApprovalRequired(prop)) => {
                        self.features
                            .pending_policy_updates
                            .insert(prop.id.clone(), next_norm);
                        (
                            202,
                            format!(
                                r#"{{"ok":true,"status":"pending_approval","proposal_id":"{}","proposal_hash":"{}","message":"Weakening an active dual-control policy requires approval from a second distinct admin.","proposal":{}}}"#,
                                json_escape_min(&prop.id),
                                prop.proposal_hash_hex,
                                prop.to_json()
                            ),
                        )
                    }
                    Ok(GateOutcome::ExecuteApproved(_)) => {
                        let pol_json = self.features.approvals.lock().policy().to_json();
                        (200, format!(r#"{{"ok":true,"policy":{pol_json}}}"#))
                    }
                    Err(e) => (approval_err_status(&e), encode_error_json(&e.to_string())),
                })
            }
            ("GET", "/v1/approvals") => {
                let role = parse_effective_role_level(header_str).unwrap_or(0);
                if role < 2 {
                    return Some((
                        403,
                        encode_error_json("forbidden: moderator role or higher required"),
                    ));
                }
                let mut mgr = self.features.approvals.lock();
                mgr.sweep_expired(now_unix);
                let items: Vec<String> = mgr
                    .list_proposals(now_unix)
                    .into_iter()
                    .map(|p| p.to_json())
                    .collect();
                Some((200, format!("[{}]", items.join(","))))
            }
            ("POST", "/v1/approvals/propose") => {
                let (actor, perm_role) = match extract_actor_context(caller, header_str) {
                    Ok(a) => a,
                    Err(err_resp) => return Some(err_resp),
                };
                let Some(raw_action) = parse_json_str(body_str, "action") else {
                    return Some((400, encode_error_json("missing action")));
                };
                let action = match SensitiveAction::parse(&raw_action) {
                    Ok(a) => a,
                    Err(e) => return Some((400, encode_error_json(&e.to_string()))),
                };
                if action.min_actor_role() >= 4 && perm_role < 4 {
                    return Some((
                        403,
                        encode_error_json(
                            "forbidden: permanent superadmin role required to propose this action",
                        ),
                    ));
                }
                let Some(target) = parse_json_str(body_str, "target").filter(|t| !t.trim().is_empty())
                else {
                    return Some((400, encode_error_json("missing valid target")));
                };
                let reason = parse_json_str(body_str, "reason").unwrap_or_default();
                let params = parse_flat_json_params(body_str);
                if action == SensitiveAction::ModifyAdminAccount
                    && params.keys().any(|k| is_sensitive_param_key(k))
                {
                    return Some((
                        400,
                        encode_error_json(
                            "plaintext secret/token parameters are forbidden in modify_admin_account proposals; pass token_blake3 and secret_ref instead",
                        ),
                    ));
                }
                let spec = match ApprovalProposalSpec::new(action.clone(), target.clone(), params, reason)
                {
                    Ok(s) => s,
                    Err(e) => return Some((400, encode_error_json(&e.to_string()))),
                };
                let mut mgr = self.features.approvals.lock();
                if actor.role_level < action.min_actor_role() {
                    return Some((
                        403,
                        encode_error_json("forbidden: insufficient role to propose this action"),
                    ));
                }
                if !mgr.policy().requires_approval(&action, actor.interface) {
                    return Some((
                        200,
                        format!(
                            r#"{{"ok":true,"status":"execute_directly","action":"{}","target":"{}","proposal_hash":"{}"}}"#,
                            json_escape_min(action.as_str()),
                            json_escape_min(&target),
                            spec.proposal_hash_hex()
                        ),
                    ));
                }
                Some(match mgr.create_proposal(&actor, spec, now_unix) {
                    Ok(prop) => (
                        202,
                        format!(
                            r#"{{"ok":true,"status":"pending_approval","proposal_id":"{}","proposal_hash":"{}","proposal":{}}}"#,
                            json_escape_min(&prop.id),
                            prop.proposal_hash_hex,
                            prop.to_json()
                        ),
                    ),
                    Err(e) => (approval_err_status(&e), encode_error_json(&e.to_string())),
                })
            }
            ("POST", "/v1/approvals/approve") => {
                let (actor, perm_role) = match extract_actor_context(caller, header_str) {
                    Ok(a) => a,
                    Err(err_resp) => return Some(err_resp),
                };
                let Some(proposal_id) = parse_json_str(body_str, "proposal_id") else {
                    return Some((400, encode_error_json("missing proposal_id")));
                };
                let existing_min_role = self
                    .features
                    .approvals
                    .lock()
                    .get_proposal(&proposal_id, now_unix)
                    .map(|p| p.spec.action.min_actor_role());
                if existing_min_role.is_some_and(|r| r >= 4) && perm_role < 4 {
                    return Some((
                        403,
                        encode_error_json(
                            "forbidden: permanent superadmin role required to approve this action",
                        ),
                    ));
                }
                let expected_hash = parse_json_str(body_str, "proposal_hash");
                let note = parse_json_str(body_str, "note").unwrap_or_default();
                let res = self.features.approvals.lock().approve_proposal(
                    &proposal_id,
                    &actor,
                    expected_hash.as_deref(),
                    &note,
                    now_unix,
                );
                Some(match res {
                    Ok(prop) => (200, format!(r#"{{"ok":true,"proposal":{}}}"#, prop.to_json())),
                    Err(e) => (approval_err_status(&e), encode_error_json(&e.to_string())),
                })
            }
            ("POST", "/v1/approvals/deny") => {
                let (actor, _) = match extract_actor_context(caller, header_str) {
                    Ok(a) => a,
                    Err(err_resp) => return Some(err_resp),
                };
                let Some(proposal_id) = parse_json_str(body_str, "proposal_id") else {
                    return Some((400, encode_error_json("missing proposal_id")));
                };
                let reason = parse_json_str(body_str, "reason")
                    .unwrap_or_else(|| "Denied by reviewer".to_owned());
                let res = self.features.approvals.lock().deny_proposal(
                    &proposal_id,
                    &actor,
                    &reason,
                    now_unix,
                );
                Some(match res {
                    Ok(prop) => (200, format!(r#"{{"ok":true,"proposal":{}}}"#, prop.to_json())),
                    Err(e) => (approval_err_status(&e), encode_error_json(&e.to_string())),
                })
            }
            ("POST", "/v1/approvals/cancel") => {
                let (actor, _) = match extract_actor_context(caller, header_str) {
                    Ok(a) => a,
                    Err(err_resp) => return Some(err_resp),
                };
                let Some(proposal_id) = parse_json_str(body_str, "proposal_id") else {
                    return Some((400, encode_error_json("missing proposal_id")));
                };
                let reason = parse_json_str(body_str, "reason")
                    .unwrap_or_else(|| "Cancelled".to_owned());
                let res = self.features.approvals.lock().cancel_proposal(
                    &proposal_id,
                    &actor,
                    &reason,
                    now_unix,
                );
                Some(match res {
                    Ok(prop) => (200, format!(r#"{{"ok":true,"proposal":{}}}"#, prop.to_json())),
                    Err(e) => (approval_err_status(&e), encode_error_json(&e.to_string())),
                })
            }
            ("POST", "/v1/approvals/amend") => {
                let (actor, perm_role) = match extract_actor_context(caller, header_str) {
                    Ok(a) => a,
                    Err(err_resp) => return Some(err_resp),
                };
                let Some(proposal_id) = parse_json_str(body_str, "proposal_id") else {
                    return Some((400, encode_error_json("missing proposal_id")));
                };
                let (existing, prev_approvals) = {
                    let mgr = self.features.approvals.lock();
                    match mgr.get_proposal(&proposal_id, now_unix) {
                        Some(p) => {
                            let n = p.approvals.len();
                            (p, n)
                        }
                        None => return Some((404, encode_error_json("approval proposal not found"))),
                    }
                };
                if existing.spec.action.min_actor_role() >= 4 && perm_role < 4 {
                    return Some((
                        403,
                        encode_error_json(
                            "forbidden: permanent superadmin role required to amend this action",
                        ),
                    ));
                }
                let next_target = parse_json_str(body_str, "target")
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| existing.spec.target.clone());
                let next_reason = parse_json_str(body_str, "reason")
                    .unwrap_or_else(|| existing.spec.reason.clone());
                let next_params = if extract_top_level_json_object(body_str, "params").is_some() {
                    parse_flat_json_params(body_str)
                } else {
                    existing.spec.params.clone()
                };
                if existing.spec.action == SensitiveAction::ModifyAdminAccount
                    && next_params.keys().any(|k| is_sensitive_param_key(k))
                {
                    return Some((
                        400,
                        encode_error_json(
                            "plaintext secret/token parameters are forbidden in modify_admin_account proposals; pass token_blake3 and secret_ref instead",
                        ),
                    ));
                }
                let new_spec = match ApprovalProposalSpec::new(
                    existing.spec.action.clone(),
                    next_target,
                    next_params,
                    next_reason,
                ) {
                    Ok(s) => s,
                    Err(e) => return Some((400, encode_error_json(&e.to_string()))),
                };
                let res = self
                    .features
                    .approvals
                    .lock()
                    .amend_proposal(&proposal_id, &actor, new_spec, now_unix);
                Some(match res {
                    Ok(prop) => (
                        200,
                        format!(
                            r#"{{"ok":true,"cleared_approvals":{prev_approvals},"proposal_hash":"{}","proposal":{}}}"#,
                            prop.proposal_hash_hex,
                            prop.to_json()
                        ),
                    ),
                    Err(e) => (approval_err_status(&e), encode_error_json(&e.to_string())),
                })
            }
            ("POST", "/v1/approvals/execute") => {
                let (actor, perm_role) = match extract_actor_context(caller, header_str) {
                    Ok(a) => a,
                    Err(err_resp) => return Some(err_resp),
                };
                let Some(proposal_id) = parse_json_str(body_str, "proposal_id") else {
                    return Some((400, encode_error_json("missing proposal_id")));
                };
                let Some(expected_hash_hex) = parse_json_str(body_str, "proposal_hash") else {
                    return Some((
                        400,
                        encode_error_json("proposal_hash is required to execute an approved proposal"),
                    ));
                };
                let existing = {
                    let mgr = self.features.approvals.lock();
                    match mgr.get_proposal(&proposal_id, now_unix) {
                        Some(p) => p,
                        None => return Some((404, encode_error_json("approval proposal not found"))),
                    }
                };
                if existing.spec.action.min_actor_role() >= 4 && perm_role < 4 {
                    return Some((
                        403,
                        encode_error_json(
                            "forbidden: permanent superadmin role required to execute this action",
                        ),
                    ));
                }
                if !ct_eq_hex_32(&existing.proposal_hash, &expected_hash_hex) {
                    return Some((
                        409,
                        encode_error_json("proposal hash mismatch: execution rejected"),
                    ));
                }
                // Policy weakening execution: apply atomically on ApprovalManager.
                if existing.spec.action == SensitiveAction::ModifyApprovalPolicy
                    && let Some(next_pol) = self.features.pending_policy_updates.get(&proposal_id).cloned()
                {
                    let res = self.features.approvals.lock().apply_approved_policy_update(
                        &proposal_id,
                        &actor,
                        next_pol,
                        &existing.spec.reason,
                        now_unix,
                    );
                    return Some(match res {
                        Ok(receipt) => {
                            self.features.pending_policy_updates.remove(&proposal_id);
                            let prop = self
                                .features
                                .approvals
                                .lock()
                                .get_proposal(&proposal_id, now_unix)
                                .map(|p| p.to_json())
                                .unwrap_or_else(|| "{}".to_owned());
                            (
                                200,
                                format!(
                                    r#"{{"ok":true,"status":"executed","summary":"{}","proposal":{prop}}}"#,
                                    json_escape_min(&receipt.execution_output)
                                ),
                            )
                        }
                        Err(e) => (approval_err_status(&e), encode_error_json(&e.to_string())),
                    });
                }

                let approvals = Arc::clone(&self.features.approvals);
                let spec = existing.spec.clone();
                let exec_res = approvals.execute_approved(
                    &proposal_id,
                    &actor,
                    &spec,
                    now_unix,
                    || execute_server_approved_spec(&actor, &spec, self, header_str, handler),
                );
                Some(match exec_res {
                    Ok(receipt) => {
                        let prop = self
                            .features
                            .approvals
                            .lock()
                            .get_proposal(&proposal_id, now_unix)
                            .map(|p| p.to_json())
                            .unwrap_or_else(|| "{}".to_owned());
                        let delegate_field = if spec.action == SensitiveAction::ModifyAdminAccount {
                            r#","delegate":"webpanel_auth""#
                        } else {
                            ""
                        };
                        (
                            200,
                            format!(
                                r#"{{"ok":true,"status":"executed","summary":"{}"{delegate_field},"proposal":{prop}}}"#,
                                json_escape_min(&receipt.execution_output)
                            ),
                        )
                    }
                    Err(ApprovalError::ExecutionFailed(err)) => {
                        let prop = self
                            .features
                            .approvals
                            .lock()
                            .get_proposal(&proposal_id, now_unix)
                            .map(|p| p.to_json())
                            .unwrap_or_else(|| "{}".to_owned());
                        (
                            502,
                            format!(
                                r#"{{"ok":false,"status":"execution_failed","error":"{}","proposal":{prop}}}"#,
                                json_escape_min(&err)
                            ),
                        )
                    }
                    Err(e) => (approval_err_status(&e), encode_error_json(&e.to_string())),
                })
            }
            ("GET", "/v1/approvals/audit") => {
                let role = parse_effective_role_level(header_str).unwrap_or(0);
                if role < 3 {
                    return Some((
                        403,
                        encode_error_json("forbidden: admin role or higher required"),
                    ));
                }
                let mgr = self.features.approvals.lock();
                let items: Vec<String> = mgr.audit_history().iter().rev().map(|e| e.to_json()).collect();
                Some((200, format!("[{}]", items.join(","))))
            }

            // ---- F20 Authoritative Temporary Staff Permissions Endpoints ----
            ("GET", "/v1/temp-permissions") => {
                let mut mgr = self
                    .features
                    .temp_permissions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                mgr.sweep_expired(now_unix);
                let items: Vec<String> = mgr
                    .list_grants()
                    .into_iter()
                    .map(|g| g.to_json(now_unix))
                    .collect();
                Some((200, format!("[{}]", items.join(","))))
            }
            ("POST", "/v1/temp-permissions/grant") => {
                let Some(perm_role) = parse_permanent_role_level(header_str) else {
                    return Some((
                        403,
                        encode_error_json(
                            "forbidden: explicit X-AmericasM-Permanent-Role header required",
                        ),
                    ));
                };
                let eff_role = parse_effective_role_level(header_str).unwrap_or(perm_role);
                let Some(actor_name) = extract_header(header_str, "x-americasm-actor")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                else {
                    return Some((
                        403,
                        encode_error_json("forbidden: explicit X-AmericasM-Actor header required"),
                    ));
                };
                let Some(grantee) = parse_json_str(body_str, "grantee").filter(|s| !s.trim().is_empty())
                else {
                    return Some((400, encode_error_json("missing grantee")));
                };
                let kind_raw = parse_json_str(body_str, "kind").unwrap_or_else(|| "role".to_owned());
                let Some(val_raw) = parse_json_str(body_str, "value").filter(|s| !s.trim().is_empty())
                else {
                    return Some((400, encode_error_json("missing grant value")));
                };
                let kind = match kind_raw.trim().to_ascii_lowercase().as_str() {
                    "role" => match TempStaffRole::parse(&val_raw) {
                        Ok(r) => TempGrantKind::Role(r),
                        Err(e) => return Some((temp_perm_err_status(&e), encode_error_json(&e.to_string()))),
                    },
                    "permission" | "perm" => TempGrantKind::Permission(val_raw),
                    _ => return Some((400, encode_error_json("kind must be 'role' or 'permission'"))),
                };
                let granter = if perm_role < 3 {
                    return Some((
                        403,
                        encode_error_json(
                            "forbidden: permanent admin or superadmin role required to grant temporary permissions",
                        ),
                    ));
                } else if eff_role > perm_role {
                    GranterAuthority::from_temporary_session(&actor_name, perm_role, eff_role)
                } else {
                    let mut perm_set = std::collections::BTreeSet::new();
                    if perm_role == 3
                        && let TempGrantKind::Permission(ref requested_perm) = kind
                        && let Some(ace_arc) = self.features.ace.as_ref()
                        && let Ok(ace_guard) = ace_arc.lock()
                    {
                        let mgr_ro = self
                            .features
                            .temp_permissions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if !mgr_ro.is_explicitly_denied(&actor_name, &ace_guard, requested_perm)
                            && ace_guard.is_identity_allowed(&actor_name, requested_perm)
                        {
                            perm_set.insert(requested_perm.clone());
                        }
                    }
                    match GranterAuthority::permanent(&actor_name, perm_role, perm_set) {
                        Ok(g) => g,
                        Err(e) => return Some((temp_perm_err_status(&e), encode_error_json(&e.to_string()))),
                    }
                };
                let Some(starts_at) = parse_json_u64(body_str, "starts_at_unix_secs") else {
                    return Some((400, encode_error_json("missing starts_at_unix_secs")));
                };
                let Some(ends_at) = parse_json_u64(body_str, "ends_at_unix_secs") else {
                    return Some((400, encode_error_json("missing ends_at_unix_secs")));
                };
                let recurring_shift = match parse_json_str(body_str, "recurring_shift")
                    .filter(|s| !s.trim().is_empty())
                {
                    Some(spec) => match RecurringShiftUtc::parse_spec(&spec) {
                        Ok(s) => Some(s),
                        Err(e) => return Some((400, encode_error_json(&e.to_string()))),
                    },
                    None => None,
                };
                let reason = parse_json_str(body_str, "reason")
                    .unwrap_or_else(|| "Temporary shift grant".to_owned());
                let req = TempGrantRequest {
                    grantee,
                    kind,
                    starts_at_unix_secs: starts_at,
                    ends_at_unix_secs: ends_at,
                    recurring_shift,
                    reason,
                };
                let mut mgr = self
                    .features
                    .temp_permissions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                Some(match mgr.grant(&granter, req, now_unix) {
                    Ok(rec) => (
                        200,
                        format!(
                            r#"{{"ok":true,"grant_id":"{}","grant":{}}}"#,
                            json_escape_min(&rec.id),
                            rec.to_json(now_unix)
                        ),
                    ),
                    Err(e) => (temp_perm_err_status(&e), encode_error_json(&e.to_string())),
                })
            }
            ("POST", "/v1/temp-permissions/revoke") => {
                let Some(perm_role) = parse_permanent_role_level(header_str) else {
                    return Some((
                        403,
                        encode_error_json(
                            "forbidden: explicit X-AmericasM-Permanent-Role header required",
                        ),
                    ));
                };
                if perm_role < 3 {
                    return Some((
                        403,
                        encode_error_json(
                            "forbidden: permanent admin or superadmin role required to revoke temporary permissions",
                        ),
                    ));
                }
                let Some(actor_name) = extract_header(header_str, "x-americasm-actor")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                else {
                    return Some((
                        403,
                        encode_error_json("forbidden: explicit X-AmericasM-Actor header required"),
                    ));
                };
                let revoker = match GranterAuthority::permanent(
                    &actor_name,
                    perm_role,
                    std::collections::BTreeSet::new(),
                ) {
                    Ok(g) => g,
                    Err(e) => return Some((temp_perm_err_status(&e), encode_error_json(&e.to_string()))),
                };
                let Some(grant_id) = parse_json_str(body_str, "grant_id") else {
                    return Some((400, encode_error_json("missing grant_id")));
                };
                let reason = parse_json_str(body_str, "reason")
                    .unwrap_or_else(|| "Revoked".to_owned());
                let mut mgr = self
                    .features
                    .temp_permissions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                Some(match mgr.revoke(&revoker, &grant_id, &reason, now_unix) {
                    Ok(rec) => (
                        200,
                        format!(r#"{{"ok":true,"grant":{}}}"#, rec.to_json(now_unix)),
                    ),
                    Err(e) => (temp_perm_err_status(&e), encode_error_json(&e.to_string())),
                })
            }
            ("POST", "/v1/temp-permissions/check") => {
                let subject = parse_json_str(body_str, "subject")
                    .or_else(|| parse_json_str(body_str, "grantee"))
                    .or_else(|| extract_header(header_str, "x-americasm-actor").map(str::to_owned))
                    .unwrap_or_default();
                if subject.trim().is_empty() {
                    return Some((400, encode_error_json("missing subject")));
                }
                let perm_role = parse_json_str(body_str, "permanent_role")
                    .and_then(|s| parse_role_level(&s))
                    .or_else(|| parse_json_u64(body_str, "permanent_role").map(|n| n.min(4) as u8))
                    .unwrap_or(1);
                let req_role = parse_json_str(body_str, "required_role")
                    .and_then(|s| parse_role_level(&s))
                    .or_else(|| parse_json_u64(body_str, "required_role").map(|n| n.min(4) as u8))
                    .unwrap_or(1);
                let perm_name = parse_json_str(body_str, "permission").filter(|s| !s.trim().is_empty());
                let ace_guard = self.features.ace.as_ref().and_then(|a| a.lock().ok());
                let mgr = self
                    .features
                    .temp_permissions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let explicitly_denied = perm_name.as_deref().is_some_and(|p| {
                    ace_guard
                        .as_deref()
                        .is_some_and(|e| mgr.is_explicitly_denied(&subject, e, p))
                });
                let eff_role = mgr.effective_role_at(&subject, perm_role, now_unix);
                let role_allowed =
                    !explicitly_denied && mgr.check_role_at(&subject, perm_role, req_role, now_unix);
                let perm_allowed = !explicitly_denied
                    && perm_name.as_deref().is_some_and(|p| {
                        mgr.check_permission_at(&subject, perm_role, ace_guard.as_deref(), p, now_unix)
                    });
                let allowed = !explicitly_denied && (role_allowed || perm_allowed);
                Some((
                    200,
                    format!(
                        r#"{{"subject":"{}","permanent_role":{},"effective_role":{},"effective_role_name":"{}","role_allowed":{},"permission_allowed":{},"explicitly_denied":{},"allowed":{},"temporary_elevated":{}}}"#,
                        json_escape_min(&subject),
                        perm_role,
                        eff_role,
                        role_level_name(eff_role),
                        role_allowed,
                        perm_allowed,
                        explicitly_denied,
                        allowed,
                        eff_role > perm_role
                    ),
                ))
            }
            ("GET", "/v1/temp-permissions/audit") => {
                let perm_role = parse_permanent_role_level(header_str).unwrap_or(0);
                if perm_role < 3 {
                    return Some((
                        403,
                        encode_error_json("forbidden: permanent admin role required"),
                    ));
                }
                let mgr = self
                    .features
                    .temp_permissions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let items: Vec<String> = mgr.audit_history().iter().rev().map(|e| e.to_json()).collect();
                Some((200, format!("[{}]", items.join(","))))
            }
            _ => None,
        }
    }
}

fn execute_server_approved_spec<F>(
    actor: &ActorContext,
    spec: &ApprovalProposalSpec,
    server: &mut AdminHttpServer,
    header_str: &str,
    handler: &mut F,
) -> Result<String, String>
where
    F: FnMut(AdminApiRequest) -> (u16, String),
{
    let parse_pid = || -> Result<PlayerId, String> {
        let raw = spec
            .params
            .get("player_id")
            .map(String::as_str)
            .unwrap_or_else(|| {
                spec.target
                    .strip_prefix("player:")
                    .unwrap_or(&spec.target)
                    .trim_start_matches('#')
            });
        raw.trim()
            .parse::<u16>()
            .ok()
            .filter(|&id| id > 0)
            .map(PlayerId)
            .ok_or_else(|| format!("missing valid numeric player_id for target '{}'", spec.target))
    };

    let run_req = |req: AdminApiRequest, label: &str, h: &mut F| -> Result<String, String> {
        let (st, resp) = h(req);
        if (200..300).contains(&st) {
            Ok(format!("server {label} HTTP {st}"))
        } else {
            Err(format!("server {label} returned HTTP {st}: {resp}"))
        }
    };

    match &spec.action {
        SensitiveAction::PermanentBan => {
            let player_id = parse_pid()?;
            let reason = spec
                .params
                .get("reason")
                .cloned()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| spec.reason.clone());
            run_req(
                AdminApiRequest::Ban {
                    actor: actor.canonical_id.clone(),
                    player_id,
                    reason,
                    minutes: None,
                },
                "/v1/ban",
                handler,
            )
        }
        SensitiveAction::Unban => {
            let target = spec
                .params
                .get("target")
                .cloned()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| spec.target.clone());
            run_req(
                AdminApiRequest::Unban {
                    actor: actor.canonical_id.clone(),
                    target,
                },
                "/v1/unban",
                handler,
            )
        }
        SensitiveAction::MassKick => {
            let player_id = parse_pid()?;
            let reason = spec
                .params
                .get("reason")
                .cloned()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| spec.reason.clone());
            run_req(
                AdminApiRequest::Kick {
                    actor: actor.canonical_id.clone(),
                    player_id,
                    reason,
                },
                "/v1/kick",
                handler,
            )
        }
        SensitiveAction::StopResource => {
            let resource = spec
                .params
                .get("resource")
                .cloned()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| spec.target.clone());
            run_req(
                AdminApiRequest::StopResource { resource },
                "/v1/resource/stop",
                handler,
            )
        }
        SensitiveAction::ConsoleCommand => {
            let command = spec
                .params
                .get("command")
                .or_else(|| spec.params.get("cmd"))
                .cloned()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| spec.target.clone());
            run_req(
                AdminApiRequest::Console { command },
                "/v1/console",
                handler,
            )
        }
        SensitiveAction::ModifyWhitelist => {
            if let Some(route) = spec.params.get("route")
                && route.starts_with("/v1/whitelist/applications/")
            {
                let payload = spec.params.get("payload").map(String::as_str).unwrap_or("{}");
                let (st, resp) = server
                    .execute_feature_admin_route_inner("POST", route, None, payload, header_str)
                    .ok_or_else(|| format!("unknown whitelist route '{route}'"))?;
                return if (200..300).contains(&st) {
                    Ok(format!("server {route} HTTP {st}"))
                } else {
                    Err(format!("server {route} returned HTTP {st}: {resp}"))
                };
            }
            let patch = WhitelistPatch {
                whitelist_only: spec
                    .params
                    .get("whitelist_only")
                    .and_then(|v| v.parse::<bool>().ok()),
                add: spec.params.get("add").cloned().filter(|s| !s.trim().is_empty()),
                remove: spec
                    .params
                    .get("remove")
                    .cloned()
                    .filter(|s| !s.trim().is_empty()),
            };
            if patch.is_empty() {
                return Err("modify_whitelist proposal requires whitelist_only, add, or remove".to_owned());
            }
            run_req(AdminApiRequest::SetWhitelist { patch }, "/v1/whitelist", handler)
        }
        SensitiveAction::ModifyServerPolicy => {
            if let Some(weather) = spec.params.get("weather") {
                let patch = WorldPolicyPatch {
                    weather: Some(weather.trim().to_ascii_uppercase()),
                    ..WorldPolicyPatch::default()
                };
                return run_req(
                    AdminApiRequest::SetWorldPolicy { patch },
                    "/v1/world-policy",
                    handler,
                );
            }
            if let Some(route) = spec.params.get("route") {
                let payload = spec.params.get("payload").map(String::as_str).unwrap_or("{}");
                if route.starts_with("/v1/rules/") || route.starts_with("/v1/ops/resource-config/") {
                    let (st, resp) = server
                        .execute_feature_admin_route_inner("POST", route, None, payload, header_str)
                        .ok_or_else(|| format!("unknown policy route '{route}'"))?;
                    return if (200..300).contains(&st) {
                        Ok(format!("server {route} HTTP {st}"))
                    } else {
                        Err(format!("server {route} returned HTTP {st}: {resp}"))
                    };
                }
            }
            Err("modify_server_policy proposal requires weather or supported route+payload".to_owned())
        }
        SensitiveAction::TriggerBackup => run_req(AdminApiRequest::Backup, "/v1/backup", handler),
        SensitiveAction::ScheduleRestart => {
            let payload = spec
                .params
                .get("payload")
                .cloned()
                .unwrap_or_else(|| "{}".to_owned());
            run_req(
                AdminApiRequest::Maintenance {
                    supervisor: false,
                    body: Some(payload),
                },
                "/v1/schedule",
                handler,
            )
        }
        // WebPanel-owned account management is authorized atomically here so replay is impossible;
        // WebPanel performs the local AuthManager mutation upon receiving `delegate: "webpanel_auth"`.
        SensitiveAction::ModifyAdminAccount => Ok(format!(
            "authorized single-use webpanel_auth mutation for {}",
            spec.target
        )),
        other => Err(format!(
            "unsupported approved action '{}' on server executor",
            other.as_str()
        )),
    }
}

/// Ban duration threshold (`30 days`) at or above which timed bans are gated as `PermanentBan`
/// under F18 dual-approval so ultra-long timed bans (e.g. `minutes: 525600`) cannot bypass approval.
const LONG_BAN_APPROVAL_THRESHOLD_MINUTES: u64 = 43_200;

struct ResolvedCaller {
    trusted_webpanel: bool,
    bearer_cred_fp: [u8; 32],
}

fn resolved_interface(caller: &ResolvedCaller) -> AdminInterface {
    if caller.trusted_webpanel {
        AdminInterface::WebPanel
    } else {
        AdminInterface::AdminHttp
    }
}

fn feature_route_sensitive_action(
    method: &str,
    path: &str,
    body_str: &str,
) -> Option<SensitiveAction> {
    if method != "POST" {
        return None;
    }
    match path {
        "/v1/whitelist/applications/config"
        | "/v1/whitelist/applications/delete"
        | "/v1/whitelist/applications/purge" => Some(SensitiveAction::ModifyWhitelist),
        "/v1/whitelist/applications/review" => {
            let admits = parse_json_str(body_str, "decision").is_some_and(|d| {
                matches!(
                    d.trim().to_ascii_lowercase().as_str(),
                    "accept" | "accepted" | "approve" | "approved"
                )
            });
            admits.then_some(SensitiveAction::ModifyWhitelist)
        }
        "/v1/rules/config"
        | "/v1/rules/publish"
        | "/v1/ops/resource-config/apply"
        | "/v1/ops/resource-config/reset"
        | "/v1/ops/resource-config/rollback" => Some(SensitiveAction::ModifyServerPolicy),
        _ => None,
    }
}

fn parse_effective_role_level(header_str: &str) -> Option<u8> {
    extract_header(header_str, "x-americasm-actor-role").and_then(parse_role_level)
}

fn parse_permanent_role_level(header_str: &str) -> Option<u8> {
    extract_header(header_str, "x-americasm-permanent-role").and_then(parse_role_level)
}

fn parse_cred_fp_header(header_str: &str) -> Option<[u8; 32]> {
    let hex = extract_header(header_str, "x-americasm-cred-fp")?.trim();
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn extract_actor_context(
    caller: &ResolvedCaller,
    header_str: &str,
) -> Result<(ActorContext, u8), (u16, String)> {
    let Some(eff_role) = parse_effective_role_level(header_str) else {
        return Err((
            403,
            encode_error_json("forbidden: explicit X-AmericasM-Actor-Role header required"),
        ));
    };
    let perm_role = parse_permanent_role_level(header_str).unwrap_or(eff_role);
    let actor = extract_actor_context_with_role(caller, header_str, eff_role)?;
    Ok((actor, perm_role))
}

fn extract_actor_context_with_role(
    caller: &ResolvedCaller,
    header_str: &str,
    role: u8,
) -> Result<ActorContext, (u16, String)> {
    let Some(actor_name) = extract_header(header_str, "x-americasm-actor")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err((
            403,
            encode_error_json("forbidden: explicit X-AmericasM-Actor header required"),
        ));
    };
    let iface = resolved_interface(caller);
    let sess = extract_header(header_str, "x-americasm-session")
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    // On direct AdminHttpServer calls (not passing the authenticated WebPanel delegation boundary),
    // ALWAYS pin credential_fingerprint to `blake3(provided_token)` so a single token holder can
    // never self-approve by spoofing actor/session/cred-fp headers.
    let cred_fp = if caller.trusted_webpanel {
        parse_cred_fp_header(header_str)
    } else {
        Some(caller.bearer_cred_fp)
    };
    ActorContext::new(actor_name, role, iface, sess, cred_fp)
        .map_err(|e| (400, encode_error_json(&e.to_string())))
}

fn role_level_name(level: u8) -> &'static str {
    match level {
        1 => "viewer",
        2 => "moderator",
        3 => "admin",
        4 => "superadmin",
        _ => "viewer",
    }
}

fn temp_perm_err_status(err: &TempPermError) -> u16 {
    match err {
        TempPermError::NotFound => 404,
        TempPermError::TemporaryGranterForbidden
        | TempPermError::SelfGrantForbidden
        | TempPermError::OwnerElevationForbidden
        | TempPermError::PermanentGrantForbidden
        | TempPermError::PrivilegeEscalationForbidden => 403,
        TempPermError::AlreadyRevoked
        | TempPermError::AlreadyExpired
        | TempPermError::CapacityExceeded => 409,
        _ => 400,
    }
}

fn parse_flat_json_params(body_str: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(obj) = extract_top_level_json_object(body_str, "params") else {
        return out;
    };
    let inner = &obj[1..obj.len().saturating_sub(1)];
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && out.len() < 32 {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n' | b',') {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'"' {
            break;
        }
        let Some((key, next_i)) = decode_json_string_at(inner, i) else {
            break;
        };
        i = next_i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i).copied() != Some(b':') {
            break;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'"' {
            let Some((val, after)) = decode_json_string_at(inner, i) else {
                break;
            };
            i = after;
            if !key.is_empty() && key.len() <= 64 {
                out.insert(key, val);
            }
        } else {
            let start = i;
            while i < bytes.len() && !matches!(bytes[i], b',' | b'}' | b' ' | b'\t' | b'\r' | b'\n') {
                i += 1;
            }
            let val = inner[start..i].trim().to_owned();
            if !key.is_empty() && key.len() <= 64 && !val.is_empty() {
                out.insert(key, val);
            }
        }
    }
    out
}

fn decode_json_string_at(s: &str, start: usize) -> Option<(String, usize)> {
    let mut chars = s[start..].char_indices();
    let (_, '"') = chars.next()? else {
        return None;
    };
    let mut out = String::new();
    let mut esc = false;
    for (rel, ch) in chars {
        if esc {
            match ch {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                other => out.push(other),
            }
            esc = false;
        } else if ch == '\\' {
            esc = true;
        } else if ch == '"' {
            return Some((out, start + rel + 1));
        } else {
            out.push(ch);
        }
    }
    None
}

fn is_player_signed_whitelist_route(method: &str, path: &str) -> bool {
    matches!(
        (method, path),
        ("GET", "/v1/whitelist/form")
            | (
                "POST",
                "/v1/whitelist/apply"
                    | "/v1/whitelist/withdraw"
                    | "/v1/whitelist/status"
                    | "/v1/whitelist/notifications/ack"
            )
    )
}

fn is_extended_feature_json_route(method: &str, path: &str) -> bool {
    matches!(
        (method, path),
        (
            "POST",
            "/v1/rules/publish"
                | "/v1/whitelist/apply"
                | "/v1/whitelist/applications/config"
                | "/v1/ops/resource-config/apply"
        )
    )
}

fn parse_role_level(raw: &str) -> Option<u8> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "viewer" | "1" => Some(1),
        "moderator" | "mod" | "2" => Some(2),
        "admin" | "3" => Some(3),
        "superadmin" | "owner" | "4" => Some(4),
        _ => None,
    }
}

fn parse_config_actor(body_str: &str, header_str: &str) -> ConfigActor {
    let username = parse_json_str(body_str, "actor")
        .or_else(|| extract_header(header_str, "x-americasm-actor").map(str::to_owned))
        .unwrap_or_else(|| "admin_http".to_owned());
    let role = parse_json_str(body_str, "actor_role")
        .or_else(|| extract_header(header_str, "x-americasm-actor-role").map(str::to_owned))
        .and_then(|s| ConfigAdminRole::parse(&s))
        .unwrap_or(ConfigAdminRole::Superadmin);
    ConfigActor::new(username, role)
}

fn config_err_status(err: &ConfigStoreError) -> u16 {
    match err {
        ConfigStoreError::UnknownResource(_) | ConfigStoreError::RevisionNotFound { .. } => 404,
        ConfigStoreError::PermissionDenied { .. } => 403,
        ConfigStoreError::ValidationFailed(_) => 400,
        ConfigStoreError::ApplyFailedRolledBack(_) => 422,
        ConfigStoreError::Storage(_) => 500,
    }
}

fn webhook_err_status(err: &WebhookQueueError) -> u16 {
    match err {
        WebhookQueueError::NotFound(_) => 404,
        WebhookQueueError::InvalidState(_) | WebhookQueueError::QueueFull { .. } => 409,
        WebhookQueueError::InvalidRequest(_) | WebhookQueueError::PolicyRejected(_) => 400,
        WebhookQueueError::Storage(_) => 500,
    }
}

fn approval_err_status(err: &ApprovalError) -> u16 {
    match err {
        ApprovalError::NotFound => 404,
        ApprovalError::Forbidden
        | ApprovalError::SelfApprovalForbidden
        | ApprovalError::InsufficientRole { .. }
        | ApprovalError::DistinctInterfaceRequired => 403,
        ApprovalError::Expired => 410,
        ApprovalError::InvalidSpec(_) | ApprovalError::InvalidActor => 400,
        _ => 409,
    }
}

fn canonical_payload_digest_hex(payload: &str) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"americasm-f18-payload-v1\0");
    h.update(payload.trim().as_bytes());
    h.finalize().to_hex().to_string()
}

fn upload_pack_digest_hex(pack: &UploadedPack) -> String {
    let mut files: Vec<(&str, blake3::Hash)> = pack
        .files
        .iter()
        .map(|f| (f.rel_path.as_str(), blake3::hash(&f.data)))
        .collect();
    files.sort_by(|a, b| a.0.cmp(b.0));
    let mut h = blake3::Hasher::new();
    h.update(b"americasm-f18-upload-pack-v1\0");
    h.update(&(pack.name.len() as u64).to_le_bytes());
    h.update(pack.name.as_bytes());
    h.update(&[u8::from(pack.overwrite), u8::from(pack.start)]);
    h.update(&(files.len() as u64).to_le_bytes());
    for (rel, digest) in files {
        h.update(&(rel.len() as u64).to_le_bytes());
        h.update(rel.as_bytes());
        h.update(digest.as_bytes());
    }
    h.finalize().to_hex().to_string()
}

fn switches_patch_digest_hex(p: &SwitchesPatch) -> String {
    let fields: [(&str, Option<bool>); 27] = [
        ("disable_story_missions", p.disable_story_missions),
        ("disable_cutscenes", p.disable_cutscenes),
        ("disable_intro_prologue", p.disable_intro_prologue),
        ("disable_sp_autosave", p.disable_sp_autosave),
        ("disable_character_switch", p.disable_character_switch),
        ("disable_story_phone_sms", p.disable_story_phone_sms),
        ("disable_mission_markers_blips", p.disable_mission_markers_blips),
        ("disable_sp_random_events", p.disable_sp_random_events),
        ("disable_sp_criminal_profile", p.disable_sp_criminal_profile),
        ("disable_sp_story_hud", p.disable_sp_story_hud),
        ("disable_pause_on_menu_or_focus", p.disable_pause_on_menu_or_focus),
        ("disable_slowmo_special_ability", p.disable_slowmo_special_ability),
        ("disable_wanted", p.disable_wanted),
        ("disable_sp_economy", p.disable_sp_economy),
        ("disable_sp_shops_garages", p.disable_sp_shops_garages),
        ("disable_sp_stats", p.disable_sp_stats),
        ("server_controls_respawn", p.server_controls_respawn),
        ("disable_achievements", p.disable_achievements),
        ("block_platform_online", p.block_platform_online),
        ("server_controls_time_weather", p.server_controls_time_weather),
        ("server_controls_population", p.server_controls_population),
        ("disable_highlight_mode", p.disable_highlight_mode),
        ("disable_alarm_highlight", p.disable_alarm_highlight),
        ("disable_focus_mode", p.disable_focus_mode),
        ("disable_native_weapon_wheel", p.disable_native_weapon_wheel),
        ("disable_native_radio_panel", p.disable_native_radio_panel),
        ("disable_native_phone", p.disable_native_phone),
    ];
    let mut h = blake3::Hasher::new();
    h.update(b"americasm-f18-switches-v1\0");
    for (k, v) in fields {
        h.update(k.as_bytes());
        h.update(&[match v {
            None => 0u8,
            Some(false) => 1u8,
            Some(true) => 2u8,
        }]);
    }
    // Switches added later only count when set, so digests of older patches stay the same.
    let later: [(&str, Option<bool>); 1] = [("disable_open_interiors", p.disable_open_interiors)];
    for (k, v) in later {
        if let Some(v) = v {
            h.update(k.as_bytes());
            h.update(&[if v { 2u8 } else { 1u8 }]);
        }
    }
    h.finalize().to_hex().to_string()
}

fn loading_screen_patch_digest_hex(p: &LoadingScreenPatch) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"americasm-f18-loading-screen-v1\0");
    let hash_opt_str = |h: &mut blake3::Hasher, k: &str, v: &Option<String>| {
        h.update(k.as_bytes());
        match v {
            None => {
                h.update(&[0u8]);
            }
            Some(s) => {
                h.update(&[1u8]);
                h.update(&(s.len() as u64).to_le_bytes());
                h.update(s.as_bytes());
            }
        }
    };
    h.update(&[match p.enabled {
        None => 0u8,
        Some(false) => 1u8,
        Some(true) => 2u8,
    }]);
    hash_opt_str(&mut h, "title", &p.title);
    hash_opt_str(&mut h, "subtitle", &p.subtitle);
    hash_opt_str(&mut h, "accent_hex", &p.accent_hex);
    hash_opt_str(&mut h, "bg_hex", &p.bg_hex);
    hash_opt_str(&mut h, "discord_url", &p.discord_url);
    hash_opt_str(&mut h, "website_url", &p.website_url);
    for (k, list) in [("tips", &p.tips), ("rules", &p.rules)] {
        h.update(k.as_bytes());
        match list {
            None => {
                h.update(&[0u8]);
            }
            Some(items) => {
                h.update(&[1u8]);
                h.update(&(items.len() as u64).to_le_bytes());
                for item in items {
                    h.update(&(item.len() as u64).to_le_bytes());
                    h.update(item.as_bytes());
                }
            }
        }
    }
    h.finalize().to_hex().to_string()
}

fn sensitive_action_for_request(
    req: &AdminApiRequest,
) -> Option<(SensitiveAction, String, BTreeMap<String, String>)> {
    let mut params = BTreeMap::new();
    match req {
        AdminApiRequest::Ban {
            player_id,
            minutes,
            ..
        } if minutes.is_none()
            || minutes.is_some_and(|m| u64::from(m) >= LONG_BAN_APPROVAL_THRESHOLD_MINUTES) =>
        {
            params.insert("player_id".to_owned(), player_id.raw().to_string());
            if let Some(m) = minutes {
                params.insert("minutes".to_owned(), m.to_string());
            }
            Some((
                SensitiveAction::PermanentBan,
                format!("player:{}", player_id.raw()),
                params,
            ))
        }
        AdminApiRequest::Unban { target, .. } => {
            params.insert("target".to_owned(), target.clone());
            Some((SensitiveAction::Unban, target.clone(), params))
        }
        AdminApiRequest::StopResource { resource } => {
            params.insert("resource".to_owned(), resource.clone());
            Some((SensitiveAction::StopResource, resource.clone(), params))
        }
        AdminApiRequest::UploadResource { pack } => {
            params.insert("resource".to_owned(), pack.name.clone());
            params.insert("overwrite".to_owned(), pack.overwrite.to_string());
            params.insert("start".to_owned(), pack.start.to_string());
            params.insert("file_count".to_owned(), pack.files.len().to_string());
            params.insert("pack_blake3".to_owned(), upload_pack_digest_hex(pack));
            Some((SensitiveAction::UploadResource, pack.name.clone(), params))
        }
        AdminApiRequest::Console { command } => {
            params.insert("command".to_owned(), command.clone());
            Some((SensitiveAction::ConsoleCommand, "server".to_owned(), params))
        }
        AdminApiRequest::SetWhitelist { patch } => {
            if let Some(wl) = patch.whitelist_only {
                params.insert("whitelist_only".to_owned(), wl.to_string());
            }
            if let Some(ref add) = patch.add {
                params.insert("add".to_owned(), add.clone());
            }
            if let Some(ref rem) = patch.remove {
                params.insert("remove".to_owned(), rem.clone());
            }
            Some((SensitiveAction::ModifyWhitelist, "whitelist".to_owned(), params))
        }
        AdminApiRequest::SetSwitches { patch } => {
            params.insert("operation".to_owned(), "set_switches".to_owned());
            params.insert("patch_blake3".to_owned(), switches_patch_digest_hex(patch));
            Some((SensitiveAction::ModifyServerPolicy, "server".to_owned(), params))
        }
        AdminApiRequest::SetWorldPolicy { patch } => {
            params.insert("operation".to_owned(), "set_world_policy".to_owned());
            if let Some(v) = patch.traffic_density {
                params.insert("traffic_density".to_owned(), v.to_string());
            }
            if let Some(v) = patch.ped_density {
                params.insert("ped_density".to_owned(), v.to_string());
            }
            if let Some(v) = patch.enable_police {
                params.insert("enable_police".to_owned(), v.to_string());
            }
            if let Some(v) = patch.purge_story {
                params.insert("purge_story".to_owned(), v.to_string());
            }
            if let Some(v) = patch.disable_sp_economy {
                params.insert("disable_sp_economy".to_owned(), v.to_string());
            }
            if let Some(v) = patch.pvp_friendly_fire {
                params.insert("pvp_friendly_fire".to_owned(), v.to_string());
            }
            if let Some(v) = patch.clock_frozen {
                params.insert("clock_frozen".to_owned(), v.to_string());
            }
            if let Some(v) = patch.clock_hour {
                params.insert("clock_hour".to_owned(), v.to_string());
            }
            if let Some(v) = patch.clock_minute {
                params.insert("clock_minute".to_owned(), v.to_string());
            }
            if let Some(ref w) = patch.weather {
                params.insert("weather".to_owned(), w.clone());
            }
            Some((SensitiveAction::ModifyServerPolicy, "server".to_owned(), params))
        }
        AdminApiRequest::SetLoadingScreen { patch } => {
            params.insert("operation".to_owned(), "set_loading_screen".to_owned());
            params.insert("patch_blake3".to_owned(), loading_screen_patch_digest_hex(patch));
            Some((SensitiveAction::ModifyServerPolicy, "server".to_owned(), params))
        }
        AdminApiRequest::SaveSetup { patch } => {
            params.insert("operation".to_owned(), "save_setup".to_owned());
            if let Some(ref v) = patch.name {
                params.insert("name".to_owned(), v.clone());
            }
            if let Some(ref v) = patch.preset {
                params.insert("preset".to_owned(), v.clone());
            }
            if let Some(v) = patch.max_players {
                params.insert("max_players".to_owned(), v.to_string());
            }
            if let Some(ref v) = patch.visibility {
                params.insert("visibility".to_owned(), v.clone());
            }
            if let Some(ref v) = patch.bind {
                params.insert("bind".to_owned(), v.clone());
            }
            if let Some(ref v) = patch.onesync_population_mode {
                params.insert("onesync_population_mode".to_owned(), v.clone());
            }
            Some((SensitiveAction::ModifyServerPolicy, "server".to_owned(), params))
        }
        AdminApiRequest::StageStarter(mode) => {
            params.insert("operation".to_owned(), "stage_starter".to_owned());
            params.insert("starter".to_owned(), format!("{mode:?}"));
            Some((SensitiveAction::ModifyServerPolicy, "server".to_owned(), params))
        }
        AdminApiRequest::ApplyRecipe(recipe) => {
            params.insert("operation".to_owned(), "apply_recipe".to_owned());
            params.insert("recipe".to_owned(), recipe.id().to_owned());
            Some((SensitiveAction::ModifyServerPolicy, "server".to_owned(), params))
        }
        AdminApiRequest::Backup => {
            Some((SensitiveAction::TriggerBackup, "sqlite".to_owned(), params))
        }
        AdminApiRequest::Maintenance {
            supervisor: false,
            body: Some(payload),
        } => {
            params.insert("operation".to_owned(), "schedule".to_owned());
            params.insert("payload_blake3".to_owned(), canonical_payload_digest_hex(payload));
            Some((SensitiveAction::ScheduleRestart, "server".to_owned(), params))
        }
        AdminApiRequest::Maintenance {
            supervisor: true,
            body: Some(payload),
        } => {
            params.insert("operation".to_owned(), "supervisor".to_owned());
            params.insert("payload_blake3".to_owned(), canonical_payload_digest_hex(payload));
            Some((SensitiveAction::ModifyServerPolicy, "server".to_owned(), params))
        }
        _ => None,
    }
}

/// Extracts a top-level JSON object field value (`"values":{...}`) using a depth-1 scanner
/// that properly tracks string quotes, escapes, and nested braces/arrays.
fn extract_top_level_json_object(body: &str, field_name: &str) -> Option<String> {
    let bytes = body.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i).copied() != Some(b'{') {
        return None;
    }
    i += 1;
    let mut depth = 1usize;
    while i < bytes.len() && depth > 0 {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n' | b',') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'}' {
            depth -= 1;
            i += 1;
            continue;
        }
        if depth == 1 && bytes[i] == b'"' {
            let key_start = i + 1;
            i += 1;
            let mut esc = false;
            while i < bytes.len() {
                if esc {
                    esc = false;
                } else if bytes[i] == b'\\' {
                    esc = true;
                } else if bytes[i] == b'"' {
                    break;
                }
                i += 1;
            }
            let key = &body[key_start..i.min(bytes.len())];
            if i < bytes.len() {
                i += 1;
            }
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if bytes.get(i).copied() != Some(b':') {
                return None;
            }
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if key == field_name && bytes.get(i).copied() == Some(b'{') {
                let start = i;
                let mut obj_depth = 0usize;
                let mut in_str = false;
                let mut esc2 = false;
                while i < bytes.len() {
                    let b = bytes[i];
                    if in_str {
                        if esc2 {
                            esc2 = false;
                        } else if b == b'\\' {
                            esc2 = true;
                        } else if b == b'"' {
                            in_str = false;
                        }
                    } else {
                        match b {
                            b'"' => in_str = true,
                            b'{' => obj_depth += 1,
                            b'}' => {
                                obj_depth = obj_depth.saturating_sub(1);
                                if obj_depth == 0 {
                                    return Some(body[start..=i].to_owned());
                                }
                            }
                            _ => {}
                        }
                    }
                    i += 1;
                }
                return None;
            }
            // Skip value at depth 1
            let mut in_str = false;
            let mut esc2 = false;
            let mut nest = 0usize;
            while i < bytes.len() {
                let b = bytes[i];
                if in_str {
                    if esc2 {
                        esc2 = false;
                    } else if b == b'\\' {
                        esc2 = true;
                    } else if b == b'"' {
                        in_str = false;
                    }
                } else {
                    match b {
                        b'"' => in_str = true,
                        b'{' | b'[' => nest += 1,
                        b'}' | b']' => {
                            if nest == 0 {
                                break;
                            }
                            nest -= 1;
                        }
                        b',' if nest == 0 => {
                            i += 1;
                            break;
                        }
                        _ => {}
                    }
                }
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    None
}

fn parse_json_u64(body: &str, key: &str) -> Option<u64> {
    let val = find_json_field_value(body, key)?;
    let end = val
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if end == 0 {
        return None;
    }
    val[..end].parse::<u64>().ok()
}

/// Minimal JSON string escaping for error messages built in this module.
fn json_escape_min(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Validates one uploaded file path: relative, no `..`, no drive/UNC/absolute prefix, no control
/// characters, bounded length and depth, and not a native-code or shell-script extension.
pub fn validate_upload_path(raw: &str) -> Result<String, String> {
    if raw.contains('\\') {
        return Err(format!(
            "unsafe path '{}': backslashes are not allowed",
            raw.escape_debug()
        ));
    }
    let norm = americasm_resources::validate_relative_path(raw)
        .map_err(|_| format!("unsafe path '{}'", raw.escape_debug()))?;
    if norm.len() > MAX_UPLOAD_PATH_LEN {
        return Err(format!("path too long: '{}'", raw.escape_debug()));
    }
    if norm.split('/').count() > MAX_UPLOAD_PATH_DEPTH {
        return Err(format!("path too deep: '{}'", raw.escape_debug()));
    }
    let file_name = norm.rsplit('/').next().unwrap_or("");
    if let Some((_, ext)) = file_name.rsplit_once('.') {
        let ext = ext.to_ascii_lowercase();
        if BLOCKED_UPLOAD_EXTENSIONS.contains(&ext.as_str()) {
            return Err(format!(
                "file type .{ext} is not allowed in a resource: '{norm}'"
            ));
        }
    }
    Ok(norm)
}

/// Parses an `AMPACK1` resource pack upload body.
///
/// ```text
/// AMPACK1\n
/// name <resource-name>\n
/// overwrite 0|1\n          (optional, default 0)
/// start 0|1\n              (optional, default 1)
/// file <byte-length> <relative/path>\n<exactly byte-length bytes>   (repeated)
/// end\n
/// ```
pub fn parse_upload_pack(body: &[u8]) -> Result<UploadedPack, String> {
    fn next_line<'a>(body: &'a [u8], pos: &mut usize) -> Result<&'a str, String> {
        let rest = &body[*pos..];
        let limit = rest.len().min(512);
        let Some(nl) = rest[..limit].iter().position(|&b| b == b'\n') else {
            return Err("malformed upload: missing line end".to_owned());
        };
        let line = std::str::from_utf8(&rest[..nl])
            .map_err(|_| "malformed upload: header line is not UTF-8".to_owned())?;
        *pos += nl + 1;
        Ok(line)
    }
    fn parse_flag(v: &str) -> Result<bool, String> {
        match v {
            "0" => Ok(false),
            "1" => Ok(true),
            _ => Err("malformed upload: flags must be 0 or 1".to_owned()),
        }
    }

    let mut pos = 0usize;
    if next_line(body, &mut pos)? != "AMPACK1" {
        return Err("not an AMPACK1 upload".to_owned());
    }
    let mut pack = UploadedPack {
        start: true,
        ..UploadedPack::default()
    };
    let mut seen_lower: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut ended = false;
    while pos < body.len() {
        let line = next_line(body, &mut pos)?;
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "name" if pack.files.is_empty() => {
                let name = value.to_owned();
                americasm_resources::validate_resource_name(&name).map_err(|_| {
                    "invalid resource name (use letters, digits, - and _)".to_owned()
                })?;
                if name != name.trim() {
                    return Err("invalid resource name".to_owned());
                }
                pack.name = name;
            }
            "overwrite" if pack.files.is_empty() => pack.overwrite = parse_flag(value)?,
            "start" if pack.files.is_empty() => pack.start = parse_flag(value)?,
            "file" => {
                let (len_str, path) = value.split_once(' ').ok_or_else(|| {
                    "malformed upload: file line needs a length and a path".to_owned()
                })?;
                if len_str.is_empty()
                    || !len_str.bytes().all(|b| b.is_ascii_digit())
                    || len_str.len() > 10
                {
                    return Err("malformed upload: bad file length".to_owned());
                }
                let len: usize = len_str
                    .parse()
                    .map_err(|_| "malformed upload: bad file length".to_owned())?;
                let rel_path = validate_upload_path(path)?;
                if !seen_lower.insert(rel_path.to_ascii_lowercase()) {
                    return Err(format!("duplicate file in upload: '{rel_path}'"));
                }
                if pack.files.len() >= MAX_UPLOAD_FILES {
                    return Err(format!("too many files (max {MAX_UPLOAD_FILES})"));
                }
                let end = pos
                    .checked_add(len)
                    .filter(|&e| e <= body.len())
                    .ok_or_else(|| format!("upload truncated inside '{rel_path}'"))?;
                let data = &body[pos..end];
                if data.starts_with(b"MZ") || data.starts_with(b"\x7fELF") {
                    return Err(format!("native executables are not allowed: '{rel_path}'"));
                }
                pack.files.push(UploadedFile {
                    rel_path,
                    data: data.to_vec(),
                });
                pos = end;
            }
            "end" if value.is_empty() => {
                ended = true;
                break;
            }
            _ => {
                return Err(format!(
                    "malformed upload: unexpected line '{}'",
                    line.escape_debug()
                ));
            }
        }
    }
    if !ended || pos != body.len() {
        return Err("malformed upload: missing end marker or trailing data".to_owned());
    }
    if pack.name.is_empty() {
        return Err("missing resource name".to_owned());
    }
    if pack.files.is_empty() {
        return Err("upload contains no files".to_owned());
    }
    let has_manifest = pack.files.iter().any(|f| {
        matches!(
            f.rel_path.as_str(),
            "resource.toml" | "fxmanifest.lua" | "__resource.lua"
        )
    });
    if !has_manifest {
        return Err(
            "no resource.toml or fxmanifest.lua at the top of the folder (pick the resource folder itself)"
                .to_owned(),
        );
    }
    Ok(pack)
}

/// Constant-time BLAKE3 comparison between expected token hash and candidate bearer token.
pub fn verify_token_hash_ct(expected_hash: &[u8; 32], candidate: &str) -> bool {
    let cand_hash = blake3::hash(candidate.as_bytes());
    let mut diff = 0u8;
    for (&a, &b) in expected_hash.iter().zip(cand_hash.as_bytes().iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Convenience helper for integration tests & CLI tools issuing authenticated Admin REST requests.
pub fn admin_http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    bearer_token: Option<&str>,
    body: Option<&str>,
) -> io::Result<(u16, String)> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let body_bytes = body.unwrap_or("").as_bytes();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(tok) = bearer_token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    if !body_bytes.is_empty() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body_bytes.len()
        ));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    if !body_bytes.is_empty() {
        stream.write_all(body_bytes)?;
    }
    stream.flush()?;

    let mut resp = Vec::new();
    (&mut stream)
        .take((MAX_ADMIN_CLIENT_RESP_BYTES as u64) + 1)
        .read_to_end(&mut resp)?;
    if resp.len() > MAX_ADMIN_CLIENT_RESP_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Admin HTTP response exceeds maximum allowed size",
        ));
    }
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP response"))?;
    let hdr = std::str::from_utf8(&resp[..split])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let status = hdr
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing status"))?;
    let resp_body = String::from_utf8(resp[split + 4..].to_vec())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok((status, resp_body))
}

fn parse_content_length_strict(headers: &[u8]) -> Result<usize, &'static str> {
    let s = std::str::from_utf8(headers).map_err(|_| r#"{"error":"invalid UTF-8 headers"}"#)?;
    let mut cl: Option<usize> = None;
    for line in s.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let name = k.trim();
            if name.eq_ignore_ascii_case("transfer-encoding") {
                return Err(r#"{"error":"transfer-encoding not supported"}"#);
            }
            if name.eq_ignore_ascii_case("content-length") {
                if cl.is_some() {
                    return Err(r#"{"error":"duplicate content-length"}"#);
                }
                let parsed = v
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| r#"{"error":"invalid content-length"}"#)?;
                cl = Some(parsed);
            }
        }
    }
    Ok(cl.unwrap_or(0))
}

fn has_duplicate_security_header(headers: &str) -> bool {
    let mut seen_host = false;
    let mut seen_auth = false;
    let mut seen_origin = false;
    for line in headers.lines().skip(1) {
        if let Some((k, _)) = line.split_once(':') {
            let name = k.trim();
            if name.eq_ignore_ascii_case("host") {
                if seen_host {
                    return true;
                }
                seen_host = true;
            } else if name.eq_ignore_ascii_case("authorization") {
                if seen_auth {
                    return true;
                }
                seen_auth = true;
            } else if name.eq_ignore_ascii_case("origin") {
                if seen_origin {
                    return true;
                }
                seen_origin = true;
            }
        }
    }
    false
}

fn extract_header<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    for line in headers.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case(name)
        {
            return Some(v.trim());
        }
    }
    None
}

fn is_allowed_admin_host(host_header: Option<&str>, local_addr: SocketAddr) -> bool {
    let Some(raw) = host_header.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if raw.bytes().any(|b| b <= 0x20 || b == 0x7F) {
        return false;
    }
    let port_str = local_addr.port().to_string();
    let (host, port) = if let Some(rest) = raw.strip_prefix('[') {
        match rest.find(']') {
            Some(end) => {
                let h = &raw[..=end + 1];
                let after = &rest[end + 1..];
                (h, after.strip_prefix(':'))
            }
            None => return false,
        }
    } else if let Some((h, p)) = raw.rsplit_once(':')
        && !h.contains(':')
    {
        (h, Some(p))
    } else {
        (raw, None)
    };
    if !local_addr.ip().is_loopback() {
        // Explicitly bound to a non-loopback interface (e.g. 0.0.0.0 in Docker/Pterodactyl):
        // accept any syntactically safe Host header so remote operators and reverse proxies work.
        return !host.is_empty()
            && !host
                .bytes()
                .any(|b| b <= 0x20 || b == 0x7F || matches!(b, b'/' | b'\\' | b'@' | b'?' | b'#'));
    }
    match port {
        Some(p) if p == port_str => {}
        Some(_) => return false,
        None if local_addr.port() == 80 => {}
        None => return false,
    }
    let ip_str = crate::bans::canonicalize_ip(local_addr.ip()).to_string();
    let host_lc = host.to_ascii_lowercase();
    host_lc == "localhost"
        || host_lc == "127.0.0.1"
        || host_lc == "[::1]"
        || host_lc == ip_str
        || host_lc == format!("[{ip_str}]")
}

impl AdminHttpServer {
    fn check_admin_host(&self, host_header: Option<&str>, peer_ip: IpAddr) -> Result<(), &'static str> {
        if is_allowed_admin_host(host_header, self.local_addr) {
            return Ok(());
        }
        let Some(raw) = host_header.map(str::trim).filter(|s| !s.is_empty()) else {
            return Err("missing Host header");
        };
        if self.trusted_proxies.contains(&peer_ip)
            && host_matches_allowed_origin(raw, &self.allowed_origins)
        {
            return Ok(());
        }
        if !self.allowed_origins.is_empty() && !self.trusted_proxies.contains(&peer_ip) {
            return Err("peer IP is not in AMERICASM_ADMIN_TRUSTED_PROXIES for remote Host header");
        }
        Err("Host header is not permitted for this bind address; use loopback or configure AMERICASM_ADMIN_ALLOWED_ORIGINS + AMERICASM_ADMIN_TRUSTED_PROXIES")
    }

    fn check_admin_origin(
        &self,
        origin_header: Option<&str>,
        host_header: Option<&str>,
        forwarded_proto: Option<&str>,
        peer_ip: IpAddr,
    ) -> Result<(), &'static str> {
        let Some(raw) = origin_header.map(str::trim).filter(|s| !s.is_empty()) else {
            // Non-browser clients (curl, CLI, server-to-server) omit Origin.
            return Ok(());
        };
        let Some(parsed) = parse_origin(raw) else {
            return Err("malformed Origin header");
        };
        if is_loopback_or_local_origin(&parsed, self.local_addr) {
            return Ok(());
        }
        // Issue #55: when explicitly bound to a non-loopback interface (e.g. 0.0.0.0:40120 in
        // Docker/LAN), allow strict same-origin requests whose Origin authority matches the
        // validated Host header (case-insensitive, IPv6-safe, default-port normalized). Cross-origin
        // requests (different host or port) remain blocked with 403 to preserve CSRF protection.
        if !self.local_addr.ip().is_loopback()
            && host_header.is_some_and(|h| origin_matches_host(&parsed, h))
        {
            if parsed.scheme == "https"
                && let Some(proto) = forwarded_proto.map(str::trim).filter(|s| !s.is_empty())
                && !proto.eq_ignore_ascii_case("https")
            {
                return Err(
                    "reverse proxy sent non-https X-Forwarded-Proto; terminate TLS before forwarding",
                );
            }
            if !self.trusted_proxies.is_empty() && !self.trusted_proxies.contains(&peer_ip) {
                return Err("request peer is not listed in AMERICASM_ADMIN_TRUSTED_PROXIES");
            }
            return Ok(());
        }
        if !self.allowed_origins.iter().any(|allowed| allowed == &parsed) {
            return Err(if self.local_addr.ip().is_loopback() {
                "origin is not listed in AMERICASM_ADMIN_ALLOWED_ORIGINS (use loopback or configure an explicit https:// origin)"
            } else {
                "origin must match the Host header (same-origin) or be listed in AMERICASM_ADMIN_ALLOWED_ORIGINS"
            });
        }
        if let Some(proto) = forwarded_proto.map(str::trim).filter(|s| !s.is_empty())
            && !proto.eq_ignore_ascii_case("https")
        {
            return Err("reverse proxy sent non-https X-Forwarded-Proto; terminate TLS before forwarding");
        }
        if !self.trusted_proxies.is_empty() && !self.trusted_proxies.contains(&peer_ip) {
            return Err("request peer is not listed in AMERICASM_ADMIN_TRUSTED_PROXIES");
        }
        Ok(())
    }
}

fn parse_origin(raw: &str) -> Option<ParsedOrigin> {
    let raw = raw.trim();
    if raw.is_empty() || raw.bytes().any(|b| b <= 0x20 || b == 0x7F) {
        return None;
    }
    let (scheme, rest) = if raw.len() >= 7 && raw[..7].eq_ignore_ascii_case("http://") {
        ("http", &raw[7..])
    } else if raw.len() >= 8 && raw[..8].eq_ignore_ascii_case("https://") {
        ("https", &raw[8..])
    } else {
        return None;
    };
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('\\')
        || rest.contains('@')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('*')
    {
        return None;
    }
    let (host, port_str) = split_host_and_port(rest)?;
    if host.is_empty() {
        return None;
    }
    let port = match port_str {
        Some(p) => {
            let parsed = p.parse::<u16>().ok()?;
            if parsed == 0 {
                return None;
            }
            if (scheme == "http" && parsed == 80) || (scheme == "https" && parsed == 443) {
                None
            } else {
                Some(parsed)
            }
        }
        None => None,
    };
    Some(ParsedOrigin {
        scheme,
        host: host.to_ascii_lowercase(),
        port,
    })
}

fn parse_allowed_origin(raw: &str) -> Option<ParsedOrigin> {
    let parsed = parse_origin(raw)?;
    let is_loopback = matches!(parsed.host.as_str(), "localhost" | "127.0.0.1" | "[::1]");
    if parsed.scheme != "https" && !is_loopback {
        // Never allow plaintext remote origins in the explicit allowlist.
        return None;
    }
    Some(parsed)
}

fn split_host_and_port(rest: &str) -> Option<(&str, Option<&str>)> {
    if let Some(after_open) = rest.strip_prefix('[') {
        let end = after_open.find(']')?;
        let host = &rest[..=end + 1];
        let rem = &rest[end + 2..];
        if rem.is_empty() {
            Some((host, None))
        } else if let Some(p) = rem.strip_prefix(':') {
            Some((host, Some(p)))
        } else {
            None
        }
    } else if let Some((h, p)) = rest.rsplit_once(':')
        && !h.contains(':')
    {
        Some((h, Some(p)))
    } else {
        Some((rest, None))
    }
}

/// Strict same-origin check comparing a parsed `http`/`https` `Origin` header against a
/// `Host` header (`host[:port]`, case-insensitive, IPv6-bracket safe, default-port normalized).
fn origin_matches_host(parsed: &ParsedOrigin, host_header: &str) -> bool {
    let raw = host_header.trim();
    if raw.is_empty()
        || raw.bytes().any(|b| {
            b <= 0x20 || b == 0x7F || matches!(b, b'/' | b'\\' | b'@' | b'?' | b'#' | b'*')
        })
    {
        return false;
    }
    let Some((host, port_str)) = split_host_and_port(raw) else {
        return false;
    };
    if host.is_empty() || (!host.starts_with('[') && host.contains(':')) {
        return false;
    }
    let port = match port_str {
        Some(p) => match p.parse::<u16>() {
            Ok(v) if v > 0 => Some(v),
            _ => return false,
        },
        None => None,
    };
    if parsed.host != host.to_ascii_lowercase() {
        return false;
    }
    let norm_port = match (parsed.scheme, port) {
        ("http", Some(80)) | ("https", Some(443)) => None,
        (_, other) => other,
    };
    parsed.port == norm_port
}

fn host_matches_allowed_origin(host_header: &str, allowed_origins: &[ParsedOrigin]) -> bool {
    allowed_origins
        .iter()
        .any(|allowed| origin_matches_host(allowed, host_header))
}

fn is_loopback_or_local_origin(parsed: &ParsedOrigin, local_addr: SocketAddr) -> bool {
    let ip_str = crate::bans::canonicalize_ip(local_addr.ip()).to_string();
    parsed.host == "localhost"
        || parsed.host == "127.0.0.1"
        || parsed.host == "[::1]"
        || (!local_addr.ip().is_unspecified()
            && (parsed.host == ip_str || parsed.host == format!("[{ip_str}]")))
}

fn extract_bearer_token(headers: &str) -> Option<&str> {
    for line in headers.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("authorization")
        {
            let val = v.trim();
            if let Some(prefix) = val.get(..7)
                && prefix.eq_ignore_ascii_case("bearer ")
            {
                return val.get(7..).map(str::trim);
            }
        }
    }
    None
}

fn parse_query_usize(query: &str, key: &str) -> Option<usize> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return v.trim().parse::<usize>().ok();
        }
    }
    None
}

/// Raw value of `key`, restricted to log-filter characters (no percent-decoding).
fn parse_query_str(query: &str, key: &str) -> Option<String> {
    let (_, v) = query
        .split('&')
        .filter_map(|p| p.split_once('='))
        .find(|(k, _)| *k == key)?;
    Some(
        v.chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '.' | '-'))
            .take(64)
            .collect(),
    )
}

fn parse_query_u64(query: &str, key: &str) -> Option<u64> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return v.trim().parse::<u64>().ok();
        }
    }
    None
}

/// Locates the value slice immediately following `"key" :` (skipping string values or escaped quotes
/// that happen to equal `key`).
fn find_json_field_value<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\"");
    let mut offset = 0usize;
    while let Some(haystack) = json.get(offset..) {
        let rel = haystack.find(&needle)?;
        let abs = offset.checked_add(rel)?;
        // Reject escaped quotes immediately before the key (count consecutive backslashes).
        let backslashes = json.as_bytes().get(..abs).map_or(0, |prefix| {
            prefix.iter().rev().take_while(|&&b| b == b'\\').count()
        });
        let after_key = abs.checked_add(needle.len())?;
        if backslashes % 2 == 0
            && let Some(rest) = json.get(after_key..)
            && let Some(after_colon) = rest.trim_start().strip_prefix(':')
        {
            return Some(after_colon.trim_start());
        }
        offset = after_key;
    }
    None
}

fn parse_json_str(json: &str, key: &str) -> Option<String> {
    let after_colon = find_json_field_value(json, key)?;
    let after_quote = after_colon.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = after_quote.chars();
    while let Some(ch) = chars.next() {
        if out.len() > MAX_ADMIN_REQ_BYTES {
            return None;
        }
        match ch {
            '\\' => match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('/') => out.push('/'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => break,
            },
            '"' => return Some(out),
            c => out.push(c),
        }
    }
    None
}

fn parse_json_u32(json: &str, key: &str) -> Option<u32> {
    let after = find_json_field_value(json, key)?;
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u32>().ok()
}

/// Longest timed ban: one year. Longer means permanent (leave the time out).
pub const MAX_BAN_MINUTES: u32 = 525_600;

fn parse_json_u16(json: &str, key: &str) -> Option<u16> {
    let after = find_json_field_value(json, key)?;
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u16>().ok()
}

fn decode_search(raw: &str) -> Option<String> {
    if raw.len() > 768 {
        return None;
    }
    let mut bytes = raw.bytes();
    let mut out = Vec::new();
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'+' => b' ',
            b'%' => {
                let high = char::from(bytes.next()?).to_digit(16)?;
                let low = char::from(bytes.next()?).to_digit(16)?;
                u8::try_from(high * 16 + low).ok()?
            }
            _ => b,
        });
    }
    String::from_utf8(out)
        .ok()
        .filter(|s| s.len() <= 256 && !s.chars().any(char::is_control))
}

fn staff_actor(body: &str) -> Result<String, &'static str> {
    let actor = if find_json_field_value(body, "actor").is_some() {
        parse_json_str(body, "actor")
            .filter(|name| {
                (1..=32).contains(&name.len())
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            })
            .ok_or("invalid actor")?
    } else {
        "admin_http".to_owned()
    };
    Ok(actor)
}

fn parse_warning(body: &str) -> Result<AdminApiRequest, &'static str> {
    let target = find_json_field_value(body, "player_id").ok_or("missing player_id")?;
    let digits = target.bytes().take_while(u8::is_ascii_digit).count();
    if !target[digits..].trim_start().starts_with([',', '}']) {
        return Err("invalid player_id");
    }
    let player_id = target[..digits]
        .parse::<u16>()
        .ok()
        .filter(|&id| id > 0)
        .ok_or("invalid player_id")?;
    let reason = parse_json_str(body, "reason").ok_or("missing reason")?;
    let reason = reason.trim();
    if reason.is_empty() || reason.len() > 256 || reason.chars().any(char::is_control) {
        return Err("expected a single line of 1 to 256 bytes");
    }
    let actor = staff_actor(body)?;
    Ok(AdminApiRequest::Warn {
        player_id: PlayerId(player_id),
        actor,
        reason: reason.to_owned(),
    })
}

fn parse_world_policy_patch(json: &str) -> Result<WorldPolicyPatch, &'static str> {
    let weather = if find_json_field_value(json, "weather").is_some() {
        let Some(raw) = parse_json_str(json, "weather") else {
            return Err("invalid weather value");
        };
        let upper = raw.trim().to_ascii_uppercase();
        if !VALID_WORLD_WEATHERS.contains(&upper.as_str()) {
            return Err("invalid weather value");
        }
        Some(upper)
    } else {
        None
    };

    let traffic_density = if find_json_field_value(json, "traffic_density").is_some() {
        let Some(v) = parse_json_u16(json, "traffic_density").filter(|&v| v <= 100) else {
            return Err("invalid traffic_density (expected 0..=100)");
        };
        Some(v as u8)
    } else {
        None
    };

    let ped_density = if find_json_field_value(json, "ped_density").is_some() {
        let Some(v) = parse_json_u16(json, "ped_density").filter(|&v| v <= 100) else {
            return Err("invalid ped_density (expected 0..=100)");
        };
        Some(v as u8)
    } else {
        None
    };

    let clock_hour = if find_json_field_value(json, "clock_hour").is_some()
        || find_json_field_value(json, "hour").is_some()
    {
        let Some(h) = parse_json_u16(json, "clock_hour")
            .or_else(|| parse_json_u16(json, "hour"))
            .filter(|&h| h <= 23)
        else {
            return Err("invalid clock_hour (expected 0..=23)");
        };
        Some(h as u8)
    } else {
        None
    };

    let clock_minute = if find_json_field_value(json, "clock_minute").is_some()
        || find_json_field_value(json, "minute").is_some()
    {
        let Some(m) = parse_json_u16(json, "clock_minute")
            .or_else(|| parse_json_u16(json, "minute"))
            .filter(|&m| m <= 59)
        else {
            return Err("invalid clock_minute (expected 0..=59)");
        };
        Some(m as u8)
    } else {
        None
    };

    let parse_opt_bool = |key: &str| -> Result<Option<bool>, &'static str> {
        if find_json_field_value(json, key).is_some() {
            parse_json_bool(json, key)
                .map(Some)
                .ok_or("invalid boolean world-policy field")
        } else {
            Ok(None)
        }
    };

    Ok(WorldPolicyPatch {
        traffic_density,
        ped_density,
        enable_police: parse_opt_bool("enable_police")?,
        purge_story: parse_opt_bool("purge_story")?,
        disable_sp_economy: parse_opt_bool("disable_sp_economy")?,
        pvp_friendly_fire: parse_opt_bool("pvp_friendly_fire")?,
        clock_frozen: parse_opt_bool("clock_frozen")?,
        clock_hour,
        clock_minute,
        weather,
    })
}

fn parse_whitelist_patch(json: &str) -> Result<WhitelistPatch, &'static str> {
    let whitelist_only = parse_json_bool(json, "whitelist_only")
        .or_else(|| parse_json_bool(json, "whitelisted"))
        .or_else(|| parse_json_bool(json, "enabled"));
    let add = parse_json_str(json, "add")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let remove = parse_json_str(json, "remove")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    if let Some(ref a) = add
        && (a.len() > 128 || a.chars().any(|c| c.is_control() || c.is_whitespace()))
    {
        return Err("invalid whitelist add cta_id");
    }
    if let Some(ref r) = remove
        && (r.len() > 128 || r.chars().any(|c| c.is_control() || c.is_whitespace()))
    {
        return Err("invalid whitelist remove cta_id");
    }
    Ok(WhitelistPatch {
        whitelist_only,
        add,
        remove,
    })
}

fn parse_json_bool(json: &str, key: &str) -> Option<bool> {
    let after = find_json_field_value(json, key)?;
    if let Some(rest) = after.strip_prefix("true")
        && rest
            .as_bytes()
            .first()
            .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
    {
        return Some(true);
    }
    if let Some(rest) = after.strip_prefix("false")
        && rest
            .as_bytes()
            .first()
            .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
    {
        return Some(false);
    }
    None
}

fn parse_json_string_array(json: &str, key: &str) -> Option<Vec<String>> {
    let after = find_json_field_value(json, key)?;
    let rest = after.strip_prefix('[')?;
    let mut items = Vec::new();
    let mut chars = rest.chars();
    loop {
        let mut ch = loop {
            match chars.next() {
                Some(c) if c.is_ascii_whitespace() || c == ',' => continue,
                Some(c) => break c,
                None => return None,
            }
        };
        if ch == ']' {
            return Some(items);
        }
        if ch != '"' {
            return None;
        }
        let mut out = String::new();
        let mut escaped = false;
        loop {
            ch = chars.next()?;
            if escaped {
                match ch {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    other => out.push(other),
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                break;
            } else {
                out.push(ch);
            }
        }
        items.push(out);
    }
}

fn parse_loading_screen_patch(json: &str) -> LoadingScreenPatch {
    LoadingScreenPatch {
        enabled: parse_json_bool(json, "enabled"),
        title: parse_json_str(json, "title"),
        subtitle: parse_json_str(json, "subtitle"),
        accent_hex: parse_json_str(json, "accent_hex"),
        bg_hex: parse_json_str(json, "bg_hex"),
        discord_url: parse_json_str(json, "discord_url"),
        website_url: parse_json_str(json, "website_url"),
        tips: parse_json_string_array(json, "tips"),
        rules: parse_json_string_array(json, "rules"),
    }
}

fn parse_switches_patch(json: &str) -> SwitchesPatch {
    SwitchesPatch {
        disable_story_missions: parse_json_bool(json, "disable_story_missions"),
        disable_cutscenes: parse_json_bool(json, "disable_cutscenes"),
        disable_intro_prologue: parse_json_bool(json, "disable_intro_prologue"),
        disable_sp_autosave: parse_json_bool(json, "disable_sp_autosave"),
        disable_character_switch: parse_json_bool(json, "disable_character_switch"),
        disable_story_phone_sms: parse_json_bool(json, "disable_story_phone_sms"),
        disable_mission_markers_blips: parse_json_bool(json, "disable_mission_markers_blips"),
        disable_sp_random_events: parse_json_bool(json, "disable_sp_random_events"),
        disable_sp_criminal_profile: parse_json_bool(json, "disable_sp_criminal_profile"),
        disable_sp_story_hud: parse_json_bool(json, "disable_sp_story_hud"),
        disable_pause_on_menu_or_focus: parse_json_bool(json, "disable_pause_on_menu_or_focus"),
        disable_slowmo_special_ability: parse_json_bool(json, "disable_slowmo_special_ability"),
        disable_wanted: parse_json_bool(json, "disable_wanted"),
        disable_sp_economy: parse_json_bool(json, "disable_sp_economy"),
        disable_sp_shops_garages: parse_json_bool(json, "disable_sp_shops_garages"),
        disable_sp_stats: parse_json_bool(json, "disable_sp_stats"),
        server_controls_respawn: parse_json_bool(json, "server_controls_respawn"),
        disable_achievements: parse_json_bool(json, "disable_achievements"),
        block_platform_online: parse_json_bool(json, "block_platform_online"),
        server_controls_time_weather: parse_json_bool(json, "server_controls_time_weather"),
        server_controls_population: parse_json_bool(json, "server_controls_population"),
        disable_highlight_mode: parse_json_bool(json, "disable_highlight_mode"),
        disable_alarm_highlight: parse_json_bool(json, "disable_alarm_highlight"),
        disable_focus_mode: parse_json_bool(json, "disable_focus_mode"),
        disable_native_weapon_wheel: parse_json_bool(json, "disable_native_weapon_wheel"),
        disable_native_radio_panel: parse_json_bool(json, "disable_native_radio_panel"),
        disable_native_phone: parse_json_bool(json, "disable_native_phone"),
        disable_open_interiors: parse_json_bool(json, "disable_open_interiors"),
    }
}

fn build_json_response(status: u16, body: &str) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nX-Frame-Options: DENY\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut out = Vec::with_capacity(head.len() + body.len());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(body.as_bytes());
    out
}

fn build_static_response(status: u16, content_type: &str, body: &str) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Content-Security-Policy: default-src 'self'; style-src 'self'; script-src 'self'; connect-src 'self' https://americasm.tech https://api.github.com https://raw.githubusercontent.com; frame-ancestors 'none'\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let mut out = Vec::with_capacity(head.len() + body.len());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(body.as_bytes());
    out
}

fn parse_setup_wizard_patch(body: &str) -> SetupWizardPatch {
    SetupWizardPatch {
        name: parse_json_str(body, "name")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && s.len() <= MAX_STRING_LEN),
        preset: parse_json_str(body, "preset")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        max_players: parse_json_u16(body, "max_players").filter(|&n| (1..=1024).contains(&n)),
        visibility: parse_json_str(body, "visibility")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        bind: parse_json_str(body, "bind")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && s.len() <= 64),
        onesync_population_mode: parse_json_str(body, "onesync_population_mode")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
    }
}

/// Built-in localhost Web Admin Panel HTML (Flat Industrial Design #2, strict CSP, zero inline JS).
pub const BUILTIN_PANEL_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>AmericasM Localhost Admin Panel</title>
  <link rel="stylesheet" href="/panel.css">
</head>
<body data-page="panel">
  <div class="shell">
    <header class="topbar">
      <div class="brand">
        <span class="logo">AM</span>
        <div>
          <h1>AmericasM Server Admin</h1>
          <div id="srv-sub" class="muted">Built-in Localhost Control Plane</div>
        </div>
      </div>
      <div class="actions">
        <a href="/setup" class="btn">Setup Wizard</a>
        <button id="btn-refresh" type="button" class="btn btn-primary">Refresh</button>
      </div>
    </header>

    <section id="auth-card" class="card">
      <h2>Sign in</h2>
      <p class="muted">Paste the admin token from <code>admin_token.txt</code> in your server folder.</p>
      <form id="auth-form" class="row" autocomplete="off">
        <input id="token-input" type="password" class="input" placeholder="Admin token" aria-label="Admin token" required autofocus>
        <button id="auth-btn" type="submit" class="btn btn-primary">Sign in</button>
      </form>
      <div id="auth-err" class="err hidden" role="alert"></div>
    </section>

    <main id="panel-main" class="hidden">
      <nav class="tabbar" role="tablist" aria-label="Panel sections">
        <button type="button" class="tab-btn active" role="tab" aria-selected="true" aria-controls="tab-overview" data-tab="overview">Overview &amp; Resmon</button>
        <button type="button" class="tab-btn" role="tab" aria-selected="false" aria-controls="tab-onesync" data-tab="onesync">OneSync Infinity</button>
        <button type="button" class="tab-btn" role="tab" aria-selected="false" aria-controls="tab-anticheat" data-tab="anticheat">Anti-Cheat v2 &amp; Backups</button>
      </nav>

      <div id="tab-overview" class="tab-pane stack" role="tabpanel">
        <div class="kpis">
          <div class="kpi"><div class="kpi-l">Players</div><div id="k-players" class="kpi-v">0 / 64</div></div>
          <div class="kpi"><div class="kpi-l">Tick Health</div><div id="k-tick" class="kpi-v">25 Hz · 0 us</div></div>
          <div class="kpi"><div class="kpi-l">Resources</div><div id="k-res" class="kpi-v">0</div></div>
          <div class="kpi"><div class="kpi-l">Entities</div><div id="k-ent" class="kpi-v">0</div></div>
        </div>

        <section class="card">
          <div class="card-h"><h2>Performance (resmon) &amp; Hot-Reload</h2><label class="check" title="Restart a resource by itself when one of its files is saved"><input id="hr-toggle" type="checkbox" disabled> Reload on save</label></div>
          <div class="table-wrap">
            <table>
              <thead><tr><th>Resource</th><th>Avg (us)</th><th>Peak (us)</th><th>RAM (KiB)</th><th>Handles</th><th>Status</th><th>Actions</th></tr></thead>
              <tbody id="resmon-rows"><tr><td colspan="7" class="muted">Loading...</td></tr></tbody>
            </table>
          </div>
        </section>

        <section class="card">
          <div class="card-h"><h2>Upload Resource Pack</h2></div>
          <p class="muted">Pick a resource folder that has resource.toml or fxmanifest.lua at its top (up to 64 MiB). Programs and shell scripts (.exe, .dll, .asi, .bat, .sh...) are refused. Hidden files such as .git are skipped.</p>
          <form id="up-form" class="row" autocomplete="off">
            <input id="up-files" type="file" class="input" webkitdirectory multiple aria-label="Resource folder" required>
            <input id="up-name" type="text" class="input mono" placeholder="resource name" aria-label="Resource name" maxlength="64" required>
            <label class="check"><input id="up-overwrite" type="checkbox"> Replace existing</label>
            <label class="check"><input id="up-start" type="checkbox" checked> Start it</label>
            <button id="up-btn" type="submit" class="btn btn-primary">Upload</button>
          </form>
          <div id="up-msg" class="msg" role="status" aria-live="polite"></div>
        </section>

        <section class="card">
          <div class="card-h"><h2>Install from the Scripts page</h2><a class="btn btn-sm" href="https://americasm.tech/scripts" target="_blank" rel="noopener">Open the Scripts page</a></div>
          <p class="muted">Scripts shared on americasm.tech. You see the GitHub repository and every file before anything is installed.</p>
          <form id="sc-form" class="row" autocomplete="off">
            <input id="sc-q" type="search" class="input" placeholder="Search scripts" aria-label="Search scripts" maxlength="80">
            <button type="submit" class="btn">Search</button>
          </form>
          <div class="table-wrap">
            <table>
              <thead><tr><th>Script</th><th>Author</th><th>Repository</th><th>Actions</th></tr></thead>
              <tbody id="sc-rows"><tr><td colspan="4" class="muted">Search to see scripts.</td></tr></tbody>
            </table>
          </div>
          <div id="sc-confirm" class="stack" hidden>
            <p id="sc-confirm-title"></p>
            <label class="field" id="sc-root-wrap" hidden><span>Folder to install</span><select id="sc-root" class="input"></select></label>
            <label class="field"><span>Resource name</span><input id="sc-name" type="text" class="input mono" maxlength="64"></label>
            <div id="sc-files" class="console-box file-list" role="list"></div>
            <div class="row">
              <label class="check"><input id="sc-overwrite" type="checkbox"> Replace existing</label>
              <label class="check"><input id="sc-start" type="checkbox" checked> Start it</label>
              <button id="sc-install" type="button" class="btn btn-primary">Install</button>
              <button id="sc-cancel" type="button" class="btn">Cancel</button>
            </div>
          </div>
          <div id="sc-msg" class="msg" role="status" aria-live="polite"></div>
        </section>

        <section class="card">
          <div class="card-h"><h2>Live Console &amp; Log Stream</h2></div>
          <div id="log-box" class="console-box" role="log" aria-live="polite"></div>
          <form id="cmd-form" class="row" autocomplete="off">
            <input id="cmd-input" type="text" class="input mono" placeholder="status | players | resources | pcap start | backup..." aria-label="Console command" required>
            <button type="submit" class="btn btn-primary">Run</button>
          </form>
        </section>
      </div>

      <div id="tab-onesync" class="tab-pane stack hidden" role="tabpanel">
        <div class="kpis">
          <div class="kpi"><div class="kpi-l">OneSync Mode</div><div id="os-mode" class="kpi-v">vehicles</div></div>
          <div class="kpi"><div class="kpi-l">Spatial Grid</div><div id="os-grid" class="kpi-v">0 ent · 0 cells</div></div>
          <div class="kpi"><div class="kpi-l">LOD Tiers (N/M/F)</div><div id="os-lod" class="kpi-v">0 / 0 / 0</div></div>
          <div class="kpi"><div class="kpi-l">LMP3 / V2 Peers</div><div id="os-proto" class="kpi-v">0 / 0</div></div>
        </div>
        <section class="card">
          <div class="card-h"><h2>OneSync Infinity Spatial &amp; Epoch Telemetry</h2></div>
          <div class="table-wrap">
            <table>
              <thead><tr><th>Metric</th><th>Value</th></tr></thead>
              <tbody id="onesync-rows"><tr><td colspan="2" class="muted">Loading...</td></tr></tbody>
            </table>
          </div>
        </section>
      </div>

      <div id="tab-anticheat" class="tab-pane stack hidden" role="tabpanel">
        <div class="kpis">
          <div class="kpi"><div class="kpi-l">Anti-Cheat v2</div><div id="ac-state" class="kpi-v">Enabled</div></div>
          <div class="kpi"><div class="kpi-l">Violations</div><div id="ac-count" class="kpi-v">0</div></div>
          <div class="kpi"><div class="kpi-l">Salted Bans</div><div id="ac-bans" class="kpi-v">0</div></div>
          <div class="kpi"><div class="kpi-l">PCAP Clips</div><div id="ac-pcap" class="kpi-v">0</div></div>
        </div>
        <section class="card">
          <div class="card-h">
            <h2>SQLite Hot Backup &amp; Packet Capture</h2>
            <div class="actions">
              <button id="btn-backup" type="button" class="btn btn-primary btn-sm">Run SQLite Backup</button>
            </div>
          </div>
          <div id="backup-msg" class="msg" role="status">No backup triggered this session.</div>
        </section>
        <section class="card">
          <div class="card-h"><h2>Recent Anti-Cheat v2 Findings</h2></div>
          <div class="table-wrap">
            <table>
              <thead><tr><th>Player</th><th>Rule</th><th>Action</th><th>Detail</th><th>PCAP Clip</th></tr></thead>
              <tbody id="ac-rows"><tr><td colspan="5" class="muted">No violations recorded.</td></tr></tbody>
            </table>
          </div>
        </section>
      </div>
    </main>
  </div>
  <script src="/panel.js"></script>
</body>
</html>
"#;

/// Built-in txAdmin-style First-Run Web Setup Wizard HTML (`/setup`, Flat Industrial Design #2).
pub const BUILTIN_SETUP_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>AmericasM First-Run Setup Wizard</title>
  <link rel="stylesheet" href="/panel.css">
</head>
<body data-page="setup">
  <div class="shell narrow">
    <header class="topbar">
      <div class="brand">
        <span class="logo">AM</span>
        <div>
          <h1>AmericasM Setup Wizard</h1>
          <div class="muted">Configure server.cfg or server.toml without editing files manually</div>
        </div>
      </div>
      <a href="/" class="btn">Back to Admin Panel</a>
    </header>

    <section class="card">
      <h2>Admin Token</h2>
      <p class="muted">Required to read and save <code>server.cfg</code> or <code>server.toml</code> (copied from <code>admin_token.txt</code>).</p>
      <div class="row">
        <input id="setup-token" type="password" class="input" placeholder="Admin token" aria-label="Admin token" autocomplete="off">
        <button id="setup-load-btn" type="button" class="btn">Load current settings</button>
      </div>
    </section>

    <section class="card">
      <h2>Server Profile</h2>
      <form id="setup-form" class="stack">
        <label class="field"><span>Server Name</span><input id="s-name" type="text" class="input" value="AmericasM Dedicated Server" required></label>
        <div class="grid2">
          <label class="field"><span>Max Players (1 to 1024)</span><input id="s-max" type="number" min="1" max="1024" class="input" value="64"></label>
          <label class="field"><span>UDP Bind Address</span><input id="s-bind" type="text" class="input mono" value="0.0.0.0:30120"></label>
        </div>
        <div class="grid2">
          <label class="field"><span>Visibility</span>
            <select id="s-vis" class="input">
              <option value="private">private (Direct Connect / LAN)</option>
              <option value="public">public (Listed on americasm.tech)</option>
              <option value="public-whitelisted">public-whitelisted (Listed + Whitelist)</option>
            </select>
          </label>
          <label class="field"><span>OneSync Population Mode</span>
            <select id="s-onesync" class="input">
              <option value="infinity">infinity (V3 80m Spatial Grid + 4-Tier LOD)</option>
              <option value="vehicles" selected>vehicles (Synced parked &amp; street cars)</option>
              <option value="full">full (Synced ambient vehicles + NPC peds)</option>
              <option value="off">off (Server-spawned entities only)</option>
            </select>
          </label>
        </div>
        <div class="card" id="setup-port-hint">Public Hosting: Open UDP 30120 (gameplay) + TCP 30122 (resource assets)</div>
        <button id="setup-save-btn" type="submit" class="btn btn-primary">Save Configuration</button>
        <div id="setup-msg" class="msg" role="status" aria-live="polite"></div>
      </form>
    </section>
    <section class="card stack">
      <h2>Resources for next start</h2>
      <p>Current server setting <strong id="active-starter">Unknown</strong></p>
      <p>Save a bundled startup list and its economy settings separately. Running scripts stay active until restart. Edit custom lists in server.toml.</p>
      <label class="field"><span>Startup mode</span>
        <select id="s-preset" class="input">
          <option value="" selected>Choose a mode</option>
          <option value="rp-starter">RP Starter</option>
          <option value="freeroam">Freeroam</option>
          <option value="blank-sandbox">Blank Sandbox (no resources)</option>
        </select>
      </label>
      <button id="starter-save-btn" type="button" class="btn btn-primary">Save for next start</button>
      <div id="starter-msg" class="msg" role="status" aria-live="polite"></div>
    </section>
    <section class="card stack">
      <h2>Recipes</h2>
      <p>Turn this server into a ready roleplay, freeroam or race server. The recipe sets the startup resources and world rules in server.toml and keeps your name, ports and admins. The old file is saved as server.toml.before-recipe. Restart the server to start it.</p>
      <label class="field"><span>Recipe</span>
        <select id="s-recipe" class="input">
          <option value="" selected>Choose a recipe</option>
          <option value="rp">Roleplay: characters, jobs, money, houses and cars (ASX)</option>
          <option value="freeroam">Freeroam: open world with cars and chat</option>
          <option value="race">Race: checkpoint races with a leaderboard</option>
        </select>
      </label>
      <button id="recipe-btn" type="button" class="btn btn-primary">Use this recipe</button>
      <div id="recipe-msg" class="msg" role="status" aria-live="polite"></div>
    </section>
  </div>
  <script src="/panel.js"></script>
</body>
</html>
"#;

/// Built-in Flat Industrial Design #2 stylesheet (ZERO CSS `gradient(`!).
pub const BUILTIN_PANEL_CSS: &str = r#"* { box-sizing: border-box; margin: 0; padding: 0; }
html { color-scheme: dark; }
body { background-color: #171A21; color: #E6ECF5; font-family: "Segoe UI", system-ui, sans-serif; font-size: 14px; line-height: 1.45; }
.shell { max-width: 1120px; margin: 0 auto; padding: 20px; display: flex; flex-direction: column; gap: 16px; }
.shell.narrow { max-width: 720px; }
.topbar { display: flex; justify-content: space-between; align-items: center; gap: 12px; background-color: #161C24; border: 1px solid #2E3A4B; padding: 14px 16px; }
.brand { display: flex; align-items: center; gap: 12px; min-width: 0; }
.logo { display: inline-flex; flex: 0 0 auto; align-items: center; justify-content: center; width: 34px; height: 34px; background-color: #4C7A17; color: #FFFFFF; font-weight: 700; }
h1 { font-size: 18px; font-weight: 700; }
h2 { font-size: 15px; font-weight: 700; margin-bottom: 8px; }
.muted { color: #8B99AD; font-size: 13px; }
.mono { font-family: Consolas, ui-monospace, monospace; }
.err { color: #FCA5A5; margin-top: 8px; font-size: 13px; }
.msg { font-size: 13px; color: #9AB0C4; min-height: 19px; }
.msg.ok { color: #38B261; }
.msg.err { color: #FCA5A5; margin-top: 0; }
.card { background-color: #1B222C; border: 1px solid #2E3A4B; padding: 16px; }
.card-h { display: flex; justify-content: space-between; align-items: center; gap: 8px; margin-bottom: 10px; }
.kpis { display: grid; grid-template-columns: repeat(auto-fit, minmax(180px, 1fr)); gap: 12px; }
.kpi { background-color: #1B222C; border: 1px solid #2E3A4B; padding: 14px; }
.kpi-l { font-size: 11px; text-transform: uppercase; letter-spacing: 0.06em; color: #8B99AD; }
.kpi-v { font-size: 20px; font-weight: 700; margin-top: 4px; font-variant-numeric: tabular-nums; }
.row { display: flex; gap: 8px; align-items: center; margin-top: 8px; }
.check { display: inline-flex; gap: 6px; align-items: center; font-size: 13px; color: #C9D4E3; white-space: nowrap; }
.actions { display: flex; gap: 8px; align-items: center; }
.stack { display: flex; flex-direction: column; gap: 12px; }
.grid2 { display: grid; grid-template-columns: minmax(0, 1fr) minmax(0, 1fr); gap: 12px; }
.field { display: flex; flex-direction: column; gap: 4px; font-size: 13px; min-width: 0; }
.input { background-color: #11161E; color: #E6ECF5; border: 1px solid #2E3A4B; padding: 8px 10px; font-size: 13px; font-family: inherit; flex: 1 1 auto; min-width: 0; }
.input.mono { font-family: Consolas, ui-monospace, monospace; }
.field .input { width: 100%; }
.input::placeholder { color: #6B7E91; }
.btn { display: inline-flex; align-items: center; justify-content: center; background-color: #232C39; color: #E6ECF5; border: 1px solid #2E3A4B; padding: 8px 12px; font-size: 13px; font-weight: 600; font-family: inherit; cursor: pointer; text-decoration: none; white-space: nowrap; }
.btn:hover { background-color: #2A3545; }
.btn-primary { background-color: #4C7A17; border-color: #4C7A17; color: #FFFFFF; }
.btn-primary:hover { background-color: #3F6513; border-color: #3F6513; }
.btn-primary:active { background-color: #375811; border-color: #375811; }
.btn-danger { background-color: #7F1D1D; border-color: #D94444; color: #FFFFFF; }
.btn-danger:hover { background-color: #991B1B; }
.btn:disabled { opacity: 0.5; cursor: not-allowed; pointer-events: none; }
.btn-sm { padding: 4px 8px; font-size: 12px; }
:focus-visible { outline: 2px solid #4CA3E8; outline-offset: 2px; }
.input:focus-visible { outline: 1px solid #4CA3E8; outline-offset: 0; border-color: #4CA3E8; }
.table-wrap { overflow-x: auto; }
table { width: 100%; border-collapse: collapse; font-size: 13px; font-variant-numeric: tabular-nums; }
th, td { text-align: left; padding: 8px 10px; border-bottom: 1px solid #2E3A4B; }
th { background-color: #161C24; color: #8B99AD; font-size: 11px; text-transform: uppercase; white-space: nowrap; }
td.cell-actions { white-space: nowrap; }
.console-box { background-color: #11161E; border: 1px solid #2E3A4B; height: 240px; overflow-y: auto; padding: 10px; font-family: Consolas, ui-monospace, monospace; font-size: 12px; }
.log-row { white-space: pre-wrap; margin-bottom: 3px; }
[hidden] { display: none !important; }
.console-box.file-list { height: auto; min-height: 0; max-height: 240px; }
.tabbar { display: flex; gap: 6px; border-bottom: 1px solid #2E3A4B; padding-bottom: 8px; overflow-x: auto; }
.tab-btn { background-color: #1B222C; color: #9AB0C4; border: 1px solid #2E3A4B; padding: 7px 14px; font-size: 13px; font-weight: 600; font-family: inherit; cursor: pointer; white-space: nowrap; }
.tab-btn:hover { color: #E6ECF5; background-color: #232C39; }
.tab-btn.active { background-color: #2A3545; border-color: #4CA3E8; color: #F0F4F8; }
@media (max-width: 640px) {
  .shell { padding: 12px; gap: 12px; }
  .topbar { flex-wrap: wrap; }
  .grid2 { grid-template-columns: minmax(0, 1fr); }
  .row { flex-wrap: wrap; }
  .row .btn { flex: 1 1 auto; }
}
.hidden { display: none; }
"#;

/// Built-in localhost Web Admin Panel + `/setup` controller (zero `innerHTML`, strict CSP).
pub const BUILTIN_PANEL_JS: &str = r#""use strict";
(function () {
  const page = document.body.dataset.page || "panel";
  const KEY = "americasm_builtin_token";
  let token = sessionStorage.getItem(KEY) || "";
  let logSeq = 0;

  function el(id) { return document.getElementById(id); }
  async function api(method, path, body) {
    const headers = { Authorization: "Bearer " + token };
    const opts = { method: method, headers: headers, cache: "no-store" };
    if (body !== undefined) {
      headers["Content-Type"] = "application/json";
      opts.body = JSON.stringify(body);
    }
    let res;
    try {
      res = await fetch(path, opts);
    } catch (_) {
      return { ok: false, status: 0, data: {} };
    }
    const data = await res.json().catch(function () { return {}; });
    return { ok: res.ok, status: res.status, data: data || {} };
  }
  function describe(r) {
    if (r.status === 0) { return "Can't reach the server. Check that americasm-server is still running."; }
    if (r.status === 401) { return "That admin token isn't right. Copy it again from admin_token.txt."; }
    if (r.status === 403) {
      const err = (r.data && r.data.error) ? String(r.data.error) : "access forbidden";
      const hint = (r.data && r.data.hint) ? (" " + String(r.data.hint)) : "";
      return "Request blocked (HTTP 403: " + err + ")." + hint;
    }
    if (r.status === 429) { return "Too many wrong tokens. Wait a minute, then try again."; }
    return String((r.data && r.data.error) || ("Request failed (HTTP " + r.status + ")."));
  }
  function setMsg(node, text, kind) {
    node.textContent = text;
    node.classList.toggle("ok", kind === "ok");
    node.classList.toggle("err", kind === "err");
  }

  if (page === "setup") {
    const tokIn = el("setup-token");
    if (token) { tokIn.value = token; }
    function updatePortHint() {
      const bindVal = (el("s-bind").value || "").trim();
      const parts = bindVal.split(":");
      const parsed = Number(parts[parts.length - 1]);
      const udpPort = Number.isInteger(parsed) && parsed > 0 && parsed <= 65535 ? parsed : 30120;
      const assetPort = Math.min(65535, udpPort + 2);
      const hint = el("setup-port-hint");
      if (hint) {
        hint.textContent = "Public Hosting: Open UDP " + udpPort + " (gameplay) + TCP " + assetPort + " (resource assets)";
      }
    }
    el("s-bind").addEventListener("input", updatePortHint);
    async function loadSetup() {
      token = tokIn.value.trim();
      const msg = el("setup-msg");
      if (!token) { setMsg(msg, "Paste the admin token first.", "err"); tokIn.focus(); return; }
      sessionStorage.setItem(KEY, token);
      const r = await api("GET", "/v1/setup");
      if (r.status === 401) { sessionStorage.removeItem(KEY); }
      if (!r.ok) { setMsg(msg, describe(r), "err"); return; }
      const d = r.data || {};
      if (d.name) { el("s-name").value = d.name; }
      el("active-starter").textContent = d.preset || "Unknown";
      if (d.max_players) { el("s-max").value = String(d.max_players); }
      if (d.bind) { el("s-bind").value = d.bind; }
      if (d.visibility) { el("s-vis").value = d.visibility; }
      if (d.onesync_population_mode) { el("s-onesync").value = d.onesync_population_mode; }
      updatePortHint();
      setMsg(msg, "Loaded the current settings.", "");
    }
    updatePortHint();
    el("setup-load-btn").addEventListener("click", loadSetup);
    const starterBtn = el("starter-save-btn");
    starterBtn.addEventListener("click", async function () {
      token = tokIn.value.trim();
      const msg = el("starter-msg");
      const starter = el("s-preset").value;
      if (!token) { setMsg(msg, "Paste the admin token first.", "err"); tokIn.focus(); return; }
      if (!starter) { setMsg(msg, "Choose a startup mode.", "err"); return; }
      starterBtn.disabled = true;
      const r = await api("POST", "/v1/setup", { starter });
      starterBtn.disabled = false;
      if (r.ok && r.data && r.data.restart_required === true) {
        el("active-starter").textContent = starter + " (restart required)";
        setMsg(msg, "Saved " + starter + " to server.toml. Restart the server to apply it. Running resources are unchanged.", "ok");
      } else {
        setMsg(msg, r.ok ? "The server did not confirm the startup list." : describe(r), "err");
      }
    });
    el("setup-form").addEventListener("submit", async function (ev) {
      ev.preventDefault();
      token = tokIn.value.trim();
      const msg = el("setup-msg");
      if (!token) { setMsg(msg, "Paste the admin token first.", "err"); tokIn.focus(); return; }
      sessionStorage.setItem(KEY, token);
      const saveBtn = el("setup-save-btn");
      saveBtn.disabled = true;
      saveBtn.textContent = "Saving...";
      const r = await api("POST", "/v1/setup", {
        name: el("s-name").value.trim(),
        max_players: Number(el("s-max").value) || 64,
        bind: el("s-bind").value.trim(),
        visibility: el("s-vis").value,
        onesync_population_mode: el("s-onesync").value
      });
      saveBtn.disabled = false;
      saveBtn.textContent = "Save Configuration";
      if (r.ok && r.data && r.data.saved_file === false) {
        setMsg(msg, "Applied to the running server, but not saved: the config file is not writable. Put the same values in it to keep them after a restart.", "err");
      } else if (r.ok && r.data && r.data.restart_required === true) {
        setMsg(msg, "Saved to the config file. Restart required for changes to take effect.", "ok");
      } else if (r.ok) {
        setMsg(msg, "Saved to the config file.", "ok");
      } else {
        setMsg(msg, "Couldn't save: " + describe(r), "err");
      }
    });
    const recipeBtn = el("recipe-btn");
    recipeBtn.addEventListener("click", async function () {
      token = tokIn.value.trim();
      const msg = el("recipe-msg");
      const recipe = el("s-recipe").value;
      if (!token) { setMsg(msg, "Paste the admin token first.", "err"); tokIn.focus(); return; }
      if (!recipe) { setMsg(msg, "Choose a recipe.", "err"); return; }
      recipeBtn.disabled = true;
      const r = await api("POST", "/v1/setup", { recipe });
      recipeBtn.disabled = false;
      if (r.ok && r.data && r.data.restart_required === true) {
        setMsg(msg, "Saved with " + r.data.resource_count + " resources. Restart the server to start it. The old file is " + r.data.backup + ".", "ok");
      } else {
        setMsg(msg, r.ok ? "The server did not confirm the recipe." : describe(r), "err");
      }
    });
    if (token) { loadSetup(); }
    return;
  }

  function appendLog(text) {
    const box = el("log-box");
    const div = document.createElement("div");
    div.className = "log-row";
    div.textContent = String(text);
    box.appendChild(div);
    while (box.childNodes.length > 250) { box.removeChild(box.firstChild); }
    box.scrollTop = box.scrollHeight;
  }

  let armedStop = "";
  let armTimer = 0;
  function rowButton(label, cls, key) {
    const b = document.createElement("button");
    b.type = "button";
    b.className = cls;
    b.textContent = label;
    b.dataset.key = key;
    return b;
  }
  async function resourceAction(action, name, btn) {
    btn.disabled = true;
    const r = await api("POST", "/v1/resource/" + action, { resource: name });
    btn.disabled = false;
    appendLog(r.ok ? ((action === "restart" ? "Restarted " : "Stopped ") + name) : ("Couldn't " + action + " " + name + ": " + describe(r)));
    refresh();
  }

  async function refresh() {
    if (!token) { return; }
    // One request first: a wrong token must cost one failed attempt, not three (the server
    // locks the address out after five), and must not stay saved for the next poll.
    const st = await api("GET", "/v1/status");
    if (st.status === 401) {
      token = "";
      sessionStorage.removeItem(KEY);
    }
    const [rm, lg] = st.ok ? await Promise.all([
      api("GET", "/v1/resmon"),
      api("GET", "/v1/logs?since=" + logSeq + "&limit=80")
    ]) : [{ ok: false }, { ok: false }];
    if (!st.ok) {
      el("auth-card").classList.remove("hidden");
      el("panel-main").classList.add("hidden");
      el("auth-err").textContent = describe(st);
      el("auth-err").classList.remove("hidden");
      return;
    }
    el("auth-card").classList.add("hidden");
    el("panel-main").classList.remove("hidden");
    el("srv-sub").textContent = String(st.data.name || "AmericasM Server") + " · " + String(st.data.profile || "high");
    el("k-players").textContent = String(st.data.players || 0) + " / " + String(st.data.max_players || 64);
    el("k-res").textContent = String(st.data.running_resources || 0);
    if (rm.ok && rm.data) {
      el("k-tick").textContent = String(rm.data.tick_rate_hz || 25) + " Hz · " + Number(rm.data.tick_ema_us || 0).toFixed(1) + " us";
      const ent = Number(rm.data.active_vehicles || 0) + Number(rm.data.active_world_props || 0) + Number(rm.data.active_server_peds || 0);
      el("k-ent").textContent = String(ent);
      const tbody = el("resmon-rows");
      const rows = [];
      for (const r of (rm.data.resources || [])) {
        const tr = document.createElement("tr");
        const cols = [r.name, Number(r.avg_us || 0).toFixed(1), String(r.peak_us || 0), Number(r.memory_kb || 0).toFixed(1), String(r.handles || 0), r.status || "running"];
        for (const c of cols) { const td = document.createElement("td"); td.textContent = String(c); tr.appendChild(td); }
        const tdA = document.createElement("td");
        tdA.className = "cell-actions";
        const name = String(r.name || "");
        const bR = rowButton("Restart", "btn btn-sm", "restart:" + name);
        bR.setAttribute("aria-label", "Restart " + name);
        bR.addEventListener("click", function () { resourceAction("restart", name, bR); });
        const armed = armedStop === name;
        const bS = rowButton(armed ? "Confirm stop" : "Stop", "btn btn-sm btn-danger", "stop:" + name);
        bS.setAttribute("aria-label", armed ? ("Confirm stopping " + name) : ("Stop " + name));
        bS.addEventListener("click", function () {
          window.clearTimeout(armTimer);
          if (armedStop !== name) {
            // Stopping a resource kicks its features for everyone: ask for a second click.
            armedStop = name;
            bS.textContent = "Confirm stop";
            bS.setAttribute("aria-label", "Confirm stopping " + name);
            armTimer = window.setTimeout(function () { armedStop = ""; refresh(); }, 4000);
            return;
          }
          armedStop = "";
          resourceAction("stop", name, bS);
        });
        tdA.appendChild(bR); tdA.appendChild(document.createTextNode(" ")); tdA.appendChild(bS);
        tr.appendChild(tdA);
        rows.push(tr);
      }
      if (rows.length === 0) {
        const tr = document.createElement("tr"); const td = document.createElement("td"); td.colSpan = 7; td.className = "muted"; td.textContent = "No running resources."; tr.appendChild(td); rows.push(tr);
      }
      // Polling rebuilds the rows: keep keyboard focus on the same button.
      const active = document.activeElement;
      const focusKey = active && tbody.contains(active) && active.dataset ? active.dataset.key : "";
      tbody.replaceChildren.apply(tbody, rows);
      if (focusKey) {
        const again = Array.prototype.find.call(tbody.querySelectorAll("button"), function (b) { return b.dataset.key === focusKey; });
        if (again) { again.focus(); }
      }
    }
    if (lg.ok && lg.data && Array.isArray(lg.data.entries)) {
      if (typeof lg.data.latest_seq === "number" && lg.data.latest_seq > logSeq) { logSeq = lg.data.latest_seq; }
      for (const e of lg.data.entries) {
        appendLog("[" + String(e.level || "INFO") + "] [" + String(e.target || "server") + "] " + String(e.message || ""));
      }
    }
    const [os, ac] = await Promise.all([api("GET", "/v1/onesync"), api("GET", "/v1/anticheat")]);
    if (os.ok && os.data) {
      el("os-mode").textContent = String(os.data.mode || "vehicles");
      el("os-grid").textContent = String(os.data.entities || 0) + " ent · " + String(os.data.cells || 0) + " cells";
      el("os-lod").textContent = String(os.data.near_scoped || 0) + " / " + String(os.data.mid_scoped || 0) + " / " + String(os.data.far_scoped || 0);
      el("os-proto").textContent = String(os.data.lmp3_clients || 0) + " / " + String(os.data.v2_clients || 0);
      const osBody = el("onesync-rows");
      const osRows = [];
      const pairs = [
        ["Population Zones (160m)", os.data.population_zones],
        ["Scope Enters (total)", os.data.scope_enters_total],
        ["Scope Leaves (total)", os.data.scope_leaves_total],
        ["Epoch Migrations (total)", os.data.epoch_migrations_total],
        ["Stale Epoch Rejects (total)", os.data.stale_epoch_rejects_total],
        ["Hard Caps (peds / vehicles)", String(os.data.max_peds_cap || 64) + " / " + String(os.data.max_vehicles_cap || 64)]
      ];
      for (const p of pairs) {
        const tr = document.createElement("tr");
        const td1 = document.createElement("td"); td1.textContent = String(p[0]);
        const td2 = document.createElement("td"); td2.className = "mono"; td2.textContent = String(p[1] ?? 0);
        tr.appendChild(td1); tr.appendChild(td2); osRows.push(tr);
      }
      osBody.replaceChildren.apply(osBody, osRows);
    }
    if (ac.ok && ac.data) {
      el("ac-state").textContent = ac.data.enabled ? "Enabled" : "Disabled";
      el("ac-count").textContent = String(ac.data.violations_total || 0);
      el("ac-bans").textContent = String(ac.data.salted_ban_records || 0);
      el("ac-pcap").textContent = String(ac.data.pcap_clips_captured || 0);
      if (ac.data.last_backup_path) {
        el("backup-msg").textContent = "Last backup: " + String(ac.data.last_backup_path);
      }
      const acBody = el("ac-rows");
      const acRows = [];
      for (const f of (ac.data.recent || [])) {
        const tr = document.createElement("tr");
        const cols = [String(f.player_id || 0), String(f.rule || ""), String(f.action || ""), String(f.detail || ""), String(f.clip_path || "-")];
        for (const c of cols) { const td = document.createElement("td"); td.textContent = c; tr.appendChild(td); }
        acRows.push(tr);
      }
      if (acRows.length === 0) {
        const tr = document.createElement("tr"); const td = document.createElement("td"); td.colSpan = 5; td.className = "muted"; td.textContent = "No violations recorded."; tr.appendChild(td); acRows.push(tr);
      }
      acBody.replaceChildren.apply(acBody, acRows);
    }
  }

  for (const btn of document.querySelectorAll(".tab-btn")) {
    btn.addEventListener("click", function () {
      const target = btn.dataset.tab;
      for (const b of document.querySelectorAll(".tab-btn")) {
        b.classList.toggle("active", b === btn);
        b.setAttribute("aria-selected", b === btn ? "true" : "false");
      }
      for (const p of document.querySelectorAll(".tab-pane")) { p.classList.toggle("hidden", p.id !== ("tab-" + target)); }
    });
  }
  const btnBackup = el("btn-backup");
  if (btnBackup) {
    btnBackup.addEventListener("click", async function () {
      btnBackup.disabled = true;
      setMsg(el("backup-msg"), "Running SQLite hot backup...", "");
      const r = await api("POST", "/v1/backup", {});
      btnBackup.disabled = false;
      setMsg(el("backup-msg"), r.ok ? ("Backup saved: " + String(r.data.path || "OK")) : ("Backup failed: " + describe(r)), r.ok ? "ok" : "err");
      refresh();
    });
  }

  el("auth-form").addEventListener("submit", function (ev) {
    ev.preventDefault();
    token = el("token-input").value.trim();
    if (!token) {
      el("auth-err").textContent = "Paste the admin token first.";
      el("auth-err").classList.remove("hidden");
      el("token-input").focus();
      return;
    }
    sessionStorage.setItem(KEY, token);
    el("auth-err").classList.add("hidden");
    refresh();
  });
  el("btn-refresh").addEventListener("click", refresh);
  const upFiles = el("up-files");
  upFiles.addEventListener("change", function () {
    const f = upFiles.files && upFiles.files[0];
    if (f && f.webkitRelativePath) {
      const root = f.webkitRelativePath.split("/")[0];
      el("up-name").value = root.replace(/[^A-Za-z0-9_-]/g, "_").slice(0, 64);
    }
  });
  el("up-form").addEventListener("submit", async function (ev) {
    ev.preventDefault();
    const msg = el("up-msg");
    const btn = el("up-btn");
    const name = el("up-name").value.trim();
    const all = Array.prototype.slice.call(upFiles.files || []);
    const parts = ["AMPACK1\nname " + name + "\noverwrite " + (el("up-overwrite").checked ? "1" : "0") + "\nstart " + (el("up-start").checked ? "1" : "0") + "\n"];
    let total = 0;
    let count = 0;
    let skipped = 0;
    for (const f of all) {
      let rel = f.webkitRelativePath || f.name;
      const slash = rel.indexOf("/");
      if (f.webkitRelativePath && slash >= 0) { rel = rel.slice(slash + 1); }
      if (rel.split("/").some(function (p) { return p.charAt(0) === "."; })) { skipped++; continue; }
      parts.push("file " + f.size + " " + rel + "\n");
      parts.push(f);
      total += f.size;
      count++;
    }
    parts.push("end\n");
    if (!count) { setMsg(msg, "Pick a resource folder first.", "err"); return; }
    if (total > 63 * 1024 * 1024) { setMsg(msg, "That folder is too big (" + Math.round(total / 1048576) + " MiB). The limit is 64 MiB.", "err"); return; }
    btn.disabled = true;
    setMsg(msg, "Uploading " + count + " files (" + Math.max(1, Math.round(total / 1024)) + " KiB)...", "");
    let r;
    try {
      const res = await fetch("/v1/resources/upload", {
        method: "POST",
        headers: { Authorization: "Bearer " + token, "Content-Type": "application/octet-stream" },
        body: new Blob(parts, { type: "application/octet-stream" }),
        cache: "no-store"
      });
      const data = await res.json().catch(function () { return {}; });
      r = { ok: res.ok, status: res.status, data: data || {} };
    } catch (_) {
      r = { ok: false, status: 0, data: {} };
    }
    btn.disabled = false;
    if (r.ok) {
      const d = r.data;
      setMsg(msg, (d.replaced ? "Replaced " : "Installed ") + d.resource + " (" + d.files + " files)" + (d.started ? " and started it." : ".") + (skipped ? " Skipped " + skipped + " hidden files." : ""), "ok");
      appendLog("Uploaded resource " + d.resource);
    } else if (r.status === 409) {
      setMsg(msg, describe(r), "err");
    } else {
      setMsg(msg, "Upload refused: " + describe(r), "err");
    }
    refresh();
  });
  async function sendPack(name, overwrite, start, entries) {
    const parts = ["AMPACK1\nname " + name + "\noverwrite " + (overwrite ? "1" : "0") + "\nstart " + (start ? "1" : "0") + "\n"];
    for (const e of entries) {
      parts.push("file " + e.blob.size + " " + e.rel + "\n");
      parts.push(e.blob);
    }
    parts.push("end\n");
    try {
      const res = await fetch("/v1/resources/upload", {
        method: "POST",
        headers: { Authorization: "Bearer " + token, "Content-Type": "application/octet-stream" },
        body: new Blob(parts, { type: "application/octet-stream" }),
        cache: "no-store"
      });
      const data = await res.json().catch(function () { return {}; });
      return { ok: res.ok, status: res.status, data: data || {} };
    } catch (_) {
      return { ok: false, status: 0, data: {} };
    }
  }

  const hrToggle = el("hr-toggle");
  let hrLoaded = false;
  async function loadHotReload() {
    if (!token || hrLoaded) { return; }
    const r = await api("GET", "/v1/setup");
    if (r.ok && r.data && typeof r.data.hot_reload === "boolean") {
      hrLoaded = true;
      hrToggle.checked = r.data.hot_reload;
      hrToggle.disabled = false;
    }
  }
  loadHotReload();
  setInterval(loadHotReload, 5000);
  hrToggle.addEventListener("change", async function () {
    const on = hrToggle.checked;
    hrToggle.disabled = true;
    const r = await api("POST", "/v1/hot-reload", { enabled: on });
    hrToggle.disabled = false;
    if (r.ok) {
      appendLog(on ? "Reload on save is on. Saving a file in a running resource restarts it." : "Reload on save is off.");
    } else {
      hrToggle.checked = !on;
      appendLog("Couldn't change reload on save: " + describe(r));
    }
  });

  const SCRIPTS_API = "https://americasm.tech/scripts-api";
  const BLOCKED = /\.(exe|dll|asi|sys|drv|ocx|cpl|scr|com|msi|msp|bat|cmd|ps1|psm1|vbs|vbe|wsf|wsh|hta|lnk|reg|jar|so|dylib|sh)$/i;
  const MANIFESTS = ["resource.toml", "fxmanifest.lua", "__resource.lua"];
  let scPlan = null;
  function scCell(row, text) { const td = document.createElement("td"); td.textContent = text; row.appendChild(td); return td; }
  function safeName(s) { return String(s || "").replace(/[^A-Za-z0-9_-]/g, "_").slice(0, 64); }
  async function scSearch() {
    const body = el("sc-rows");
    const msg = el("sc-msg");
    setMsg(msg, "Loading scripts...", "");
    let data;
    try {
      const res = await fetch(SCRIPTS_API + "/scripts?q=" + encodeURIComponent(el("sc-q").value.trim()), { cache: "no-store" });
      data = await res.json();
      if (!res.ok) { throw new Error(data && data.error ? data.error : "HTTP " + res.status); }
    } catch (e) {
      setMsg(msg, "Couldn't reach the Scripts page: " + e.message, "err");
      return;
    }
    body.textContent = "";
    const list = (data.scripts || []).filter(function (s) { return s.repo; });
    if (!list.length) {
      const tr = document.createElement("tr");
      const td = scCell(tr, "No scripts found.");
      td.colSpan = 4; td.className = "muted";
      body.appendChild(tr);
    }
    for (const s of list) {
      const tr = document.createElement("tr");
      scCell(tr, s.title + (s.version ? " " + s.version : ""));
      scCell(tr, s.author && s.author.name ? s.author.name : "");
      scCell(tr, s.repo).className = "mono";
      const act = scCell(tr, "");
      const b = document.createElement("button");
      b.type = "button"; b.className = "btn btn-sm btn-primary"; b.textContent = "Install";
      b.addEventListener("click", function () { scPrepare(s, b); });
      act.appendChild(b);
      body.appendChild(tr);
    }
    setMsg(msg, list.length ? "" : "", "");
  }
  async function gh(path) {
    const res = await fetch("https://api.github.com" + path, { headers: { Accept: "application/vnd.github+json" }, cache: "no-store" });
    const data = await res.json().catch(function () { return {}; });
    if (!res.ok) { throw new Error(res.status === 403 ? "GitHub is limiting requests. Try again in a while." : (data.message || "HTTP " + res.status)); }
    return data;
  }
  function scShowRoot() {
    const root = el("sc-root").value;
    const prefix = root ? root + "/" : "";
    const files = [];
    let skipped = 0;
    let bytes = 0;
    for (const t of scPlan.tree) {
      if (t.type !== "blob" || !t.path.startsWith(prefix)) { continue; }
      const rel = t.path.slice(prefix.length);
      if (rel.split("/").some(function (p) { return p.charAt(0) === "."; })) { continue; }
      if (BLOCKED.test(rel)) { skipped++; continue; }
      files.push({ path: t.path, rel: rel, size: t.size || 0 });
      bytes += t.size || 0;
    }
    scPlan.files = files;
    el("sc-name").value = safeName(root ? root.split("/").pop() : scPlan.repo.split("/")[1]);
    const box = el("sc-files");
    box.textContent = "";
    for (const f of files) {
      const div = document.createElement("div");
      div.className = "log-row mono"; div.setAttribute("role", "listitem");
      div.textContent = f.rel + "  (" + Math.max(1, Math.round(f.size / 1024)) + " KiB)";
      box.appendChild(div);
    }
    el("sc-confirm-title").textContent = "Install from github.com/" + scPlan.repo + " (" + scPlan.branch + " at " + scPlan.sha.slice(0, 7) + "): " + files.length + " files, " + Math.max(1, Math.round(bytes / 1024)) + " KiB." + (skipped ? " Left out " + skipped + (skipped === 1 ? " program or shell file." : " program or shell files.") : "");
    el("sc-install").disabled = !files.length || bytes > 63 * 1024 * 1024 || files.length > 4096;
  }
  async function scPrepare(s, btn) {
    const msg = el("sc-msg");
    btn.disabled = true;
    setMsg(msg, "Reading github.com/" + s.repo + "...", "");
    try {
      if (!/^[A-Za-z0-9-]{1,39}\/[A-Za-z0-9._-]{1,100}$/.test(s.repo) || s.repo.indexOf("..") >= 0) { throw new Error("That isn't a GitHub repository name."); }
      const info = await gh("/repos/" + s.repo);
      const branch = info.default_branch || "main";
      // Pin one commit: the files shown for review are exactly the files that get downloaded,
      // even if the repository changes in between.
      const head = await gh("/repos/" + s.repo + "/commits/" + encodeURIComponent(branch));
      const sha = String(head.sha || "");
      if (!/^[0-9a-f]{40}$/.test(sha)) { throw new Error("GitHub didn't name a commit for " + branch + "."); }
      const tree = await gh("/repos/" + s.repo + "/git/trees/" + sha + "?recursive=1");
      const roots = [];
      for (const t of tree.tree || []) {
        const base = t.path.split("/").pop();
        if (t.type === "blob" && MANIFESTS.indexOf(base) >= 0) {
          const dir = t.path.slice(0, Math.max(0, t.path.length - base.length - 1));
          if (roots.indexOf(dir) < 0 && !dir.split("/").some(function (p) { return p.charAt(0) === "."; })) { roots.push(dir); }
        }
      }
      if (!roots.length) { throw new Error("That repository has no resource.toml or fxmanifest.lua, so it isn't a resource."); }
      roots.sort(function (a, b) { return a.length - b.length || a.localeCompare(b); });
      scPlan = { repo: s.repo, branch: branch, sha: sha, tree: tree.tree || [], files: [] };
      const sel = el("sc-root");
      sel.textContent = "";
      for (const r of roots) {
        const o = document.createElement("option");
        o.value = r; o.textContent = r || "(top of the repository)";
        sel.appendChild(o);
      }
      el("sc-root-wrap").hidden = roots.length < 2;
      scShowRoot();
      el("sc-confirm").hidden = false;
      setMsg(msg, tree.truncated ? "This repository is very large; only part of it is listed." : "", tree.truncated ? "err" : "");
    } catch (e) {
      setMsg(msg, "Couldn't read the repository: " + e.message, "err");
    }
    btn.disabled = false;
  }
  el("sc-root").addEventListener("change", scShowRoot);
  el("sc-cancel").addEventListener("click", function () { el("sc-confirm").hidden = true; scPlan = null; setMsg(el("sc-msg"), "", ""); });
  el("sc-form").addEventListener("submit", function (ev) { ev.preventDefault(); scSearch(); });
  el("sc-install").addEventListener("click", async function () {
    const msg = el("sc-msg");
    const btn = el("sc-install");
    const name = el("sc-name").value.trim();
    if (!scPlan || !scPlan.files.length) { return; }
    if (!/^[A-Za-z0-9_-]{1,64}$/.test(name)) { setMsg(msg, "Use letters, numbers, - and _ for the name.", "err"); return; }
    btn.disabled = true;
    const entries = [];
    try {
      let done = 0;
      for (const f of scPlan.files) {
        setMsg(msg, "Downloading " + (++done) + " of " + scPlan.files.length + "...", "");
        const url = "https://raw.githubusercontent.com/" + scPlan.repo + "/" + scPlan.sha + "/" + f.path.split("/").map(encodeURIComponent).join("/");
        const res = await fetch(url, { cache: "no-store" });
        if (!res.ok) { throw new Error(f.rel + ": HTTP " + res.status); }
        entries.push({ rel: f.rel, blob: await res.blob() });
      }
    } catch (e) {
      btn.disabled = false;
      setMsg(msg, "Download failed, nothing was installed: " + e.message, "err");
      return;
    }
    setMsg(msg, "Installing...", "");
    const r = await sendPack(name, el("sc-overwrite").checked, el("sc-start").checked, entries);
    btn.disabled = false;
    if (r.ok) {
      const d = r.data;
      setMsg(msg, (d.replaced ? "Replaced " : "Installed ") + d.resource + " from " + scPlan.repo + (d.started ? " and started it." : "."), "ok");
      appendLog("Installed resource " + d.resource + " from github.com/" + scPlan.repo);
      el("sc-confirm").hidden = true;
      scPlan = null;
    } else {
      setMsg(msg, "Install refused: " + describe(r), "err");
    }
    refresh();
  });

  el("cmd-form").addEventListener("submit", async function (ev) {
    ev.preventDefault();
    const cmd = el("cmd-input").value.trim();
    if (!cmd) { return; }
    el("cmd-input").value = "";
    appendLog("> " + cmd);
    const r = await api("POST", "/v1/console", { command: cmd });
    appendLog(r.ok ? String(r.data.output || "OK") : ("ERROR: " + describe(r)));
    refresh();
  });
  if (token) { refresh(); }
  setInterval(refresh, 2500);
})();
"#;

#[cfg(test)]
mod tests {
    #[test]
    fn warning_route_dispatches_one_named_target_and_rejects_bad_requests() {
        use super::AdminHttpServer;
        let mut http = AdminHttpServer::bind("127.0.0.1:0", "test-admin").unwrap();
        let mut actions = Vec::new();
        let mut dispatch = |token: &str, body: &str| {
            let req = format!(
                "POST /v1/warn HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}",
                http.local_addr(),
                body.len()
            );
            let response = http.process_request(
                req.as_bytes(),
                "127.0.0.1".parse().unwrap(),
                std::time::Instant::now(),
                false,
                false,
                &mut |request| {
                    actions.push(request);
                    (200, "{}".to_owned())
                },
            );
            String::from_utf8(response).unwrap()
        };
        let valid = r#"{"player_id":7,"actor":"moderator_1","reason":"  Mind the queue  "}"#;
        assert!(dispatch("wrong", valid).starts_with("HTTP/1.1 401"));
        let response = dispatch("test-admin", valid);
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        for invalid in [
            r#"{"player_id":0,"reason":"Hello"}"#,
            r#"{"player_id":7.5,"reason":"Hello"}"#,
            r#"{"player_id":65536,"reason":"Hello"}"#,
            r#"{"player_id":7,"reason":"  "}"#,
            r#"{"player_id":7,"reason":"line\nbreak"}"#,
            r#"{"player_id":7,"actor":"bad name","reason":"Hello"}"#,
        ] {
            let response = dispatch("test-admin", invalid);
            assert!(response.starts_with("HTTP/1.1 400"), "{response}");
        }
        assert_eq!(actions.len(), 1);
        assert_eq!(
            actions[0],
            super::AdminApiRequest::Warn {
                player_id: super::PlayerId(7),
                actor: "moderator_1".to_owned(),
                reason: "Mind the queue".to_owned(),
            }
        );
    }

    fn upload_body(name: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut b = format!("AMPACK1\nname {name}\noverwrite 0\nstart 1\n").into_bytes();
        for (p, d) in files {
            b.extend_from_slice(format!("file {} {p}\n", d.len()).as_bytes());
            b.extend_from_slice(d);
        }
        b.extend_from_slice(b"end\n");
        b
    }

    #[test]
    fn upload_pack_parses_valid_folder() {
        let body = upload_body(
            "radio",
            &[
                ("fxmanifest.lua", b"fx_version 'cerulean'\n"),
                ("html/a b.html", b"<p>"),
            ],
        );
        let pack = super::parse_upload_pack(&body).expect("valid pack");
        assert_eq!(pack.name, "radio");
        assert!(pack.start && !pack.overwrite);
        assert_eq!(pack.files[1].rel_path, "html/a b.html");
    }

    #[test]
    fn upload_pack_rejects_unsafe_content() {
        let m: (&str, &[u8]) = ("fxmanifest.lua", b"x");
        for bad in [
            upload_body("r", &[m, ("../x.lua", b"x")]),
            upload_body("r", &[m, ("/abs.lua", b"x")]),
            upload_body("r", &[m, ("C:/x.lua", b"x")]),
            upload_body("r", &[m, ("a\\b.lua", b"x")]),
            upload_body("r", &[m, ("x.DLL", b"x")]),
            upload_body("r", &[m, ("x.lua", b"MZ\x90")]),
            upload_body("r", &[m, ("FXMANIFEST.lua", b"x")]),
            upload_body("../r", &[m]),
            upload_body("r", &[("server.lua", b"x")]),
        ] {
            assert!(super::parse_upload_pack(&bad).is_err());
        }
        let mut trailing = upload_body("r", &[m]);
        trailing.extend_from_slice(b"junk");
        assert!(super::parse_upload_pack(&trailing).is_err());
        let full = upload_body("r", &[m]);
        assert!(super::parse_upload_pack(&full[..full.len() - 4]).is_err());
    }
    use super::*;

    #[test]
    fn constant_time_blake3_token_verification() {
        let hash = *blake3::hash(b"super-secret-admin-token").as_bytes();
        assert!(verify_token_hash_ct(&hash, "super-secret-admin-token"));
        assert!(!verify_token_hash_ct(&hash, "super-secret-admin-tokeN"));
        assert!(!verify_token_hash_ct(&hash, "short"));
        assert!(!verify_token_hash_ct(&hash, ""));
    }

    #[test]
    fn extract_bearer_token_handles_multibyte_utf8_without_panic() {
        // Multi-byte UTF-8 straddling byte index 7 must never panic.
        assert_eq!(
            extract_bearer_token(
                "GET /v1/status HTTP/1.1\r\nAuthorization: \u{00e5}\u{00e4}\u{00f6}\u{00e5}\u{00e4}\u{00f6}\r\n"
            ),
            None
        );
        assert_eq!(
            extract_bearer_token("GET /v1/status HTTP/1.1\r\nAuthorization: Bearer tok-123\r\n"),
            Some("tok-123")
        );
    }

    #[test]
    fn json_field_parser_ignores_matching_string_values_and_escaped_keys() {
        let body = r#"{"reason":"player_id","note":"\"message\": \"fake\"","player_id":7,"message":"real"}"#;
        assert_eq!(parse_json_u16(body, "player_id"), Some(7));
        assert_eq!(parse_json_str(body, "message").as_deref(), Some("real"));
        assert_eq!(parse_json_str(body, "reason").as_deref(), Some("player_id"));
    }

    #[test]
    fn switches_patch_parses_and_applies_booleans_strictly() {
        let body = r#"{"disable_wanted":true,"server_controls_population":false,"disable_sp_criminal_profile":false,"disable_sp_story_hud":false,"note":"\"disable_wanted\":false"}"#;
        let patch = parse_switches_patch(body);
        assert_eq!(patch.disable_wanted, Some(true));
        assert_eq!(patch.server_controls_population, Some(false));
        assert_eq!(patch.disable_sp_criminal_profile, Some(false));
        assert_eq!(patch.disable_sp_story_hud, Some(false));
        assert_eq!(patch.disable_sp_economy, None);
        let mut sw = SpDisableSwitches::default();
        let changed = patch.apply_to(&mut sw);
        assert!(sw.disable_wanted);
        assert!(!sw.server_controls_population);
        assert!(!sw.disable_sp_criminal_profile);
        assert!(!sw.disable_sp_story_hud);
        assert_eq!(
            changed,
            vec![
                "disable_sp_criminal_profile",
                "disable_sp_story_hud",
                "disable_wanted"
            ]
        );
    }

    #[test]
    fn rejects_duplicate_content_length_transfer_encoding_and_oversized_body() {
        let mut srv = AdminHttpServer::bind("127.0.0.1:0", "sec15-admin-secret-token").unwrap();
        let addr = srv.local_addr();
        let t0 = Instant::now();

        let send_raw = |srv: &mut AdminHttpServer, raw: &str| -> String {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            s.write_all(raw.as_bytes()).unwrap();
            for _ in 0..40 {
                srv.poll(t0, |_| (200, r#"{"ok":true}"#.to_owned()));
                std::thread::sleep(Duration::from_millis(2));
            }
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            out
        };

        // Duplicate Content-Length -> 400
        let dup_cl = format!(
            "POST /v1/announce HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer sec15-admin-secret-token\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n{{}}"
        );
        assert!(send_raw(&mut srv, &dup_cl).starts_with("HTTP/1.1 400"));

        // Transfer-Encoding -> 400
        let te = format!(
            "POST /v1/announce HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer sec15-admin-secret-token\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
        );
        assert!(send_raw(&mut srv, &te).starts_with("HTTP/1.1 400"));

        // Oversized Content-Length > MAX_ADMIN_BODY_BYTES -> 413
        let big = format!(
            "POST /v1/announce HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer sec15-admin-secret-token\r\nContent-Length: {}\r\n\r\n",
            MAX_ADMIN_BODY_BYTES + 100
        );
        assert!(send_raw(&mut srv, &big).starts_with("HTTP/1.1 413"));

        // Foreign Host (DNS rebinding) -> 403
        let bad_host = "GET /v1/status HTTP/1.1\r\nHost: evil.attacker.tld\r\nAuthorization: Bearer sec15-admin-secret-token\r\n\r\n";
        assert!(send_raw(&mut srv, bad_host).starts_with("HTTP/1.1 403"));
    }

    #[test]
    fn auth_failure_throttle_locks_out_after_five_bad_tokens() {
        let mut srv = AdminHttpServer::bind("127.0.0.1:0", "real-admin-token-123").unwrap();
        let addr = srv.local_addr();
        let t0 = Instant::now();

        let call = |srv: &mut AdminHttpServer, tok: &str, ts: Instant| -> u16 {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let req = format!(
                "GET /v1/status HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {tok}\r\nConnection: close\r\n\r\n"
            );
            s.write_all(req.as_bytes()).unwrap();
            for _ in 0..40 {
                srv.poll(ts, |_| (200, r#"{"ok":true}"#.to_owned()));
                std::thread::sleep(Duration::from_millis(2));
            }
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            out.lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|c| c.parse().ok())
                .unwrap_or(0)
        };

        // Requests with no token (what a web page can send) never lock the admin out.
        let tokenless = |srv: &mut AdminHttpServer, ts: Instant| -> u16 {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let req =
                format!("GET /v1/status HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
            s.write_all(req.as_bytes()).unwrap();
            for _ in 0..40 {
                srv.poll(ts, |_| (200, r#"{"ok":true}"#.to_owned()));
                std::thread::sleep(Duration::from_millis(2));
            }
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            out.lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|c| c.parse().ok())
                .unwrap_or(0)
        };
        for i in 0..8 {
            assert_eq!(tokenless(&mut srv, t0), 401, "tokenless attempt {i}");
        }
        assert_eq!(call(&mut srv, "real-admin-token-123", t0), 200);

        for i in 0..5 {
            assert_eq!(call(&mut srv, "wrong-token", t0), 401, "attempt {i}");
        }
        // 6th request even with VALID token returns 429 until lockout expires!
        assert_eq!(call(&mut srv, "real-admin-token-123", t0), 429);
        // After 61 s window expires, valid token succeeds (200)
        assert_eq!(
            call(
                &mut srv,
                "real-admin-token-123",
                t0 + Duration::from_secs(61)
            ),
            200
        );
    }

    #[test]
    fn post_v1_rejects_non_loopback_origin_with_403_and_allows_loopback() {
        let mut srv = AdminHttpServer::bind("127.0.0.1:0", "origin-test-token").unwrap();
        let addr = srv.local_addr();
        let t0 = Instant::now();

        let post_with_origin = |srv: &mut AdminHttpServer, origin: Option<&str>| -> u16 {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let body = r#"{"command":"status"}"#;
            let origin_hdr = origin
                .map(|o| format!("Origin: {o}\r\n"))
                .unwrap_or_default();
            let req = format!(
                "POST /v1/console HTTP/1.1\r\nHost: {addr}\r\n{origin_hdr}Authorization: Bearer origin-test-token\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(req.as_bytes()).unwrap();
            for _ in 0..40 {
                srv.poll(t0, |_| (200, r#"{"ok":true}"#.to_owned()));
                std::thread::sleep(Duration::from_millis(2));
            }
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            out.lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|c| c.parse().ok())
                .unwrap_or(0)
        };

        assert_eq!(
            post_with_origin(&mut srv, Some("https://evil.attacker.com")),
            403
        );
        assert_eq!(post_with_origin(&mut srv, Some("null")), 403);
        assert_eq!(
            post_with_origin(&mut srv, Some(&format!("http://{addr}"))),
            200
        );
        assert_eq!(
            post_with_origin(&mut srv, Some("http://localhost:40120")),
            200
        );
        assert_eq!(post_with_origin(&mut srv, None), 200);
    }

    #[test]
    fn health_endpoint_is_unauthenticated_and_host_check_respects_bind_scope() {
        // Loopback bind strictly blocks non-loopback Host headers.
        let loopback: SocketAddr = "127.0.0.1:40120".parse().unwrap();
        assert!(is_allowed_admin_host(Some("127.0.0.1:40120"), loopback));
        assert!(is_allowed_admin_host(Some("localhost:40120"), loopback));
        assert!(!is_allowed_admin_host(Some("203.0.113.10:40120"), loopback));
        assert!(!is_allowed_admin_host(
            Some("panel.example.com:40120"),
            loopback
        ));

        // Explicit non-loopback bind (Docker/Pterodactyl 0.0.0.0) allows remote Host headers.
        let wildcard: SocketAddr = "0.0.0.0:40120".parse().unwrap();
        assert!(is_allowed_admin_host(Some("203.0.113.10:40120"), wildcard));
        assert!(is_allowed_admin_host(
            Some("panel.example.com:40120"),
            wildcard
        ));
        assert!(is_allowed_admin_host(Some("127.0.0.1:40120"), wildcard));
        assert!(!is_allowed_admin_host(Some("evil/path:40120"), wildcard));
        assert!(!is_allowed_admin_host(None, wildcard));

        // Live unauthenticated GET /health returns 200 {"ok":true} even on non-WebPanel admin listener.
        let mut srv = AdminHttpServer::bind("127.0.0.1:0", "health-secret-token").unwrap();
        let addr = srv.local_addr();
        let t0 = Instant::now();
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let req = format!("GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        s.write_all(req.as_bytes()).unwrap();
        for _ in 0..40 {
            srv.poll(t0, |_| (500, "should not invoke authed handler".to_owned()));
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        assert!(out.starts_with("HTTP/1.1 200 OK"), "got: {out}");
        assert!(out.contains(r#"{"ok":true}"#), "got: {out}");
    }

    #[test]
    fn wrong_tokens_through_a_trusted_proxy_lock_out_only_their_own_client() {
        let proxy: IpAddr = "127.0.0.1".parse().unwrap();
        let mut srv = AdminHttpServer::bind("127.0.0.1:0", "proxy-lock-token")
            .unwrap()
            .with_trusted_proxies([proxy]);
        let addr = srv.local_addr();
        let t0 = Instant::now();
        let call = |srv: &mut AdminHttpServer, peer: IpAddr, xff: &str, tok: &str| -> u16 {
            let mut handler =
                |_req: AdminApiRequest| -> (u16, String) { (200, r#"{"ok":true}"#.to_owned()) };
            let req = format!(
                "GET /v1/status HTTP/1.1\r\nHost: {addr}\r\n{xff}Authorization: Bearer {tok}\r\nConnection: close\r\n\r\n"
            );
            let resp = srv.process_request(req.as_bytes(), peer, t0, false, false, &mut handler);
            String::from_utf8_lossy(&resp)
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0)
        };
        // A stranger behind the proxy burns the five attempts. A forged first entry is ignored:
        // only the entry the proxy appended (the last one) counts.
        let forged = "X-Forwarded-For: 198.51.100.9, 203.0.113.7\r\n";
        for _ in 0..5 {
            assert_eq!(call(&mut srv, proxy, forged, "wrong"), 401);
        }
        let stranger = "X-Forwarded-For: 203.0.113.7\r\n";
        assert_eq!(call(&mut srv, proxy, stranger, "proxy-lock-token"), 429);
        // The admin, from another address through the same proxy, is not locked out.
        let admin = "X-Forwarded-For: 198.51.100.9\r\n";
        assert_eq!(call(&mut srv, proxy, admin, "proxy-lock-token"), 200);
        // A peer that is not a trusted proxy cannot pick its own limiter key.
        let direct: IpAddr = "192.0.2.50".parse().unwrap();
        let spoof = "GET / HTTP/1.1\r\nX-Forwarded-For: 203.0.113.7";
        assert_eq!(srv.limiter_source(direct, spoof), direct);
    }

    #[test]
    fn auth_lockout_is_keyed_on_ipv6_slash64() {
        let mut srv = AdminHttpServer::bind("127.0.0.1:0", "tok").expect("bind admin http");
        let now = Instant::now();
        let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:dead:beef::7".parse().unwrap();
        for _ in 0..MAX_ADMIN_AUTH_FAILURES {
            let _ = srv.record_auth_failure(a, now);
        }
        // Rotating the interface id inside the same /64 must not escape the lockout.
        assert!(srv.is_auth_locked_out(b, now));
        assert!(!srv.is_auth_locked_out("2001:db8:1:3::1".parse().unwrap(), now));
    }

    #[test]
    fn full_limiter_tables_admit_new_sources_and_keep_active_lockouts() {
        let mut srv = AdminHttpServer::bind("127.0.0.1:0", "tok").expect("bind admin http");
        let now = Instant::now();
        let locked = IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 9));
        for _ in 0..MAX_ADMIN_AUTH_FAILURES {
            let _ = srv.record_auth_failure(locked, now);
        }
        assert!(srv.is_auth_locked_out(locked, now));
        let t1 = now + Duration::from_millis(1);
        for i in 0..(MAX_TRACKED_ADMIN_IPS + 200) {
            let decoy = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, (i >> 8) as u8, i as u8));
            let _ = srv.record_auth_failure(decoy, t1);
            let _ = srv.allow_ip(decoy, t1);
        }
        assert!(srv.auth_failures.len() <= MAX_TRACKED_ADMIN_IPS);
        assert!(srv.ip_buckets.len() <= MAX_TRACKED_ADMIN_IPS);
        // The real lockout survives the flood (idle decoys are evicted first).
        let t2 = now + Duration::from_millis(2);
        assert!(srv.is_auth_locked_out(locked, t2));
        // A brand-new legitimate source is neither locked out nor throttled.
        let fresh = IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 99));
        assert!(!srv.is_auth_locked_out(fresh, t2));
        assert!(srv.allow_ip(fresh, t2));
        assert!(!srv.record_auth_failure(fresh, t2));
    }

    #[test]
    fn o02_world_policy_patch_rejects_malformed_or_out_of_range_fields_atomically() {
        // Out-of-range or wrong-type fields must be rejected instead of silently ignored/clamped.
        for bad in [
            r#"{"traffic_density":50,"weather":"METEOR_SHOWER"}"#,
            r#"{"traffic_density":50,"weather":123}"#,
            r#"{"traffic_density":150,"hour":12}"#,
            r#"{"ped_density":101}"#,
            r#"{"hour":24}"#,
            r#"{"clock_hour":99}"#,
            r#"{"minute":60}"#,
            r#"{"clock_minute":"thirty"}"#,
            r#"{"pvp_friendly_fire":"yes"}"#,
            r#"{"clock_frozen":1}"#,
        ] {
            assert!(
                parse_world_policy_patch(bad).is_err(),
                "must reject malformed/out-of-range world policy patch: {bad}"
            );
        }

        let valid = parse_world_policy_patch(
            r#"{"traffic_density":100,"ped_density":0,"pvp_friendly_fire":false,"clock_frozen":true,"hour":23,"minute":59,"weather":"clear"}"#,
        )
        .expect("valid boundary patch must succeed");
        assert_eq!(valid.traffic_density, Some(100));
        assert_eq!(valid.ped_density, Some(0));
        assert_eq!(valid.pvp_friendly_fire, Some(false));
        assert_eq!(valid.clock_frozen, Some(true));
        assert_eq!(valid.clock_hour, Some(23));
        assert_eq!(valid.clock_minute, Some(59));
        assert_eq!(valid.weather.as_deref(), Some("CLEAR"));
    }

    #[test]
    fn o04_explicit_https_origin_and_trusted_proxy_validation() {
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let untrusted: IpAddr = "198.51.100.42".parse().unwrap();

        // 1. Embedded web panel with explicit allowed HTTPS origin + trusted loopback proxy:
        let mut srv = AdminHttpServer::bind_web_panel("127.0.0.1:0", "o04-panel-token")
            .unwrap()
            .with_allowed_origins(["https://panel.example.com", "http://insecure.example.com"])
            .with_trusted_proxies([loopback]);
        let addr = srv.local_addr();
        let t0 = Instant::now();

        let post = |srv: &mut AdminHttpServer, host: &str, extra_hdrs: &str| -> (u16, String) {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let body = r#"{"command":"status"}"#;
            let req = format!(
                "POST /v1/console HTTP/1.1\r\nHost: {host}\r\n{extra_hdrs}Authorization: Bearer o04-panel-token\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(req.as_bytes()).unwrap();
            for _ in 0..40 {
                srv.poll(t0, |_| (200, r#"{"ok":true}"#.to_owned()));
                std::thread::sleep(Duration::from_millis(2));
            }
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            let status = out
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|c| c.parse().ok())
                .unwrap_or(0);
            (status, out)
        };

        // Valid configured HTTPS origin via trusted loopback proxy (including canonical :443) -> 200
        let (st_https, _) = post(
            &mut srv,
            "panel.example.com",
            "Origin: https://panel.example.com\r\nX-Forwarded-Proto: https\r\n",
        );
        assert_eq!(st_https, 200, "configured HTTPS origin via trusted proxy must succeed");

        let (st_https_443, _) = post(
            &mut srv,
            "panel.example.com:443",
            "Origin: https://panel.example.com:443\r\nX-Forwarded-Proto: https\r\n",
        );
        assert_eq!(st_https_443, 200, "canonical :443 HTTPS origin must match");

        // Plaintext HTTP non-loopback origin must never be accepted even if passed to builder
        let (st_http_pub, body_http_pub) = post(
            &mut srv,
            &addr.to_string(),
            "Origin: http://insecure.example.com\r\n",
        );
        assert_eq!(st_http_pub, 403, "plaintext public origin must be denied: {body_http_pub}");

        // Wrong origin remains denied with diagnostic hint
        let (st_evil, body_evil) = post(
            &mut srv,
            &addr.to_string(),
            "Origin: https://evil.example.com\r\n",
        );
        assert_eq!(st_evil, 403);
        assert!(body_evil.contains("forbidden origin") && body_evil.contains("hint"), "{body_evil}");

        // Downgraded X-Forwarded-Proto: http from proxy is denied
        let (st_downgrade, body_down) = post(
            &mut srv,
            "panel.example.com",
            "Origin: https://panel.example.com\r\nX-Forwarded-Proto: http\r\n",
        );
        assert_eq!(st_downgrade, 403, "http X-Forwarded-Proto must be denied: {body_down}");
        assert!(body_down.contains("hint"), "{body_down}");

        // Loopback origin continues to work
        let (st_loop, _) = post(
            &mut srv,
            &addr.to_string(),
            &format!("Origin: http://{addr}\r\n"),
        );
        assert_eq!(st_loop, 200, "loopback origin must still be allowed");

        // 2. Untrusted proxy peer: configured trusted_proxies excludes the actual peer IP -> denied!
        let mut strict_proxy_srv = AdminHttpServer::bind("127.0.0.1:0", "o04-panel-token")
            .unwrap()
            .with_allowed_origins(["https://panel.example.com"])
            .with_trusted_proxies([untrusted]);
        let strict_addr = strict_proxy_srv.local_addr();
        let mut s = TcpStream::connect(strict_addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let body = r#"{"command":"status"}"#;
        let req = format!(
            "POST /v1/console HTTP/1.1\r\nHost: {strict_addr}\r\nOrigin: https://panel.example.com\r\nX-Forwarded-Proto: https\r\nAuthorization: Bearer o04-panel-token\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).unwrap();
        for _ in 0..40 {
            strict_proxy_srv.poll(t0, |_| (200, r#"{"ok":true}"#.to_owned()));
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        assert!(
            out.starts_with("HTTP/1.1 403") && out.contains("hint"),
            "peer outside trusted_proxies must be denied with diagnostic hint: {out}"
        );
    }

    #[test]
    fn issue_55_lan_same_origin_post_allowed_and_cross_origin_csrf_blocked() {
        let mut srv = AdminHttpServer::bind_web_panel("0.0.0.0:0", "issue55-lan-token")
            .expect("bind wildcard admin panel");
        let connect_addr = SocketAddr::new(
            IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            srv.local_addr().port(),
        );
        let t0 = Instant::now();

        let post = |srv: &mut AdminHttpServer, host: &str, extra_hdrs: &str| -> (u16, String) {
            let mut s = TcpStream::connect(connect_addr).expect("connect to wildcard panel");
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let body = r#"{"starter":"rp-starter"}"#;
            let req = format!(
                "POST /v1/setup HTTP/1.1\r\nHost: {host}\r\n{extra_hdrs}Authorization: Bearer issue55-lan-token\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(req.as_bytes()).unwrap();
            for _ in 0..40 {
                srv.poll(t0, |_| {
                    (200, r#"{"ok":true,"restart_required":true}"#.to_owned())
                });
                std::thread::sleep(Duration::from_millis(2));
            }
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            let status = out
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|c| c.parse().ok())
                .unwrap_or(0);
            (status, out)
        };

        // 1. Docker/LAN same-origin POST must succeed (exact Issue #55 reproduction).
        let (st_lan, body_lan) = post(
            &mut srv,
            "10.0.0.157:40120",
            "Origin: http://10.0.0.157:40120\r\n",
        );
        assert_eq!(st_lan, 200, "LAN same-origin POST must succeed: {body_lan}");

        // 2. Case-insensitive hostname, default-port normalization (:80 / :443), and IPv6 brackets.
        let (st_http80, body_http80) = post(
            &mut srv,
            "MyServer.LAN:80",
            "Origin: http://myserver.lan\r\n",
        );
        assert_eq!(st_http80, 200, "http default :80 normalization must match: {body_http80}");

        let (st_https443, body_https443) = post(
            &mut srv,
            "panel.lan",
            "Origin: https://PANEL.LAN:443\r\n",
        );
        assert_eq!(st_https443, 200, "https default :443 normalization must match: {body_https443}");

        let (st_v6, body_v6) = post(
            &mut srv,
            "[FD00::10]:40120",
            "Origin: http://[fd00::10]:40120\r\n",
        );
        assert_eq!(st_v6, 200, "IPv6 bracket same-origin must match: {body_v6}");

        // 3. Cross-origin CSRF attempts MUST be blocked with 403 even on 0.0.0.0 bind!
        let (st_evil, body_evil) = post(
            &mut srv,
            "10.0.0.157:40120",
            "Origin: https://evil.attacker.com\r\n",
        );
        assert_eq!(st_evil, 403, "cross-origin evil Origin must be blocked: {body_evil}");
        assert!(body_evil.contains("forbidden origin") && body_evil.contains("same-origin"), "{body_evil}");

        let (st_port_mismatch, body_port) = post(
            &mut srv,
            "10.0.0.157:40120",
            "Origin: http://10.0.0.157:9999\r\n",
        );
        assert_eq!(st_port_mismatch, 403, "cross-port same-host Origin must be blocked: {body_port}");

        let (st_scheme_port, body_sp) = post(
            &mut srv,
            "10.0.0.157:80",
            "Origin: https://10.0.0.157\r\n",
        );
        assert_eq!(st_scheme_port, 403, "https default port must not match Host :80: {body_sp}");

        let (st_null, _) = post(&mut srv, "10.0.0.157:40120", "Origin: null\r\n");
        assert_eq!(st_null, 403, "opaque null Origin must be blocked");

        let (st_dup, body_dup) = post(
            &mut srv,
            "10.0.0.157:40120",
            "Origin: http://10.0.0.157:40120\r\nOrigin: https://evil.attacker.com\r\n",
        );
        assert_eq!(st_dup, 400, "duplicate Origin header must be rejected: {body_dup}");

        // 4. Loopback bind MUST remain strictly loopback-only (never accept non-loopback Origin
        //    even if Origin matches Host).
        let loopback_srv = AdminHttpServer::bind_web_panel("127.0.0.1:0", "issue55-loop-token")
            .expect("bind loopback panel");
        let loop_ip: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(
            loopback_srv
                .check_admin_origin(
                    Some("http://10.0.0.157:40120"),
                    Some("10.0.0.157:40120"),
                    None,
                    loop_ip,
                )
                .is_err(),
            "loopback bind must reject non-loopback Origin even when Host matches"
        );
        assert!(
            loopback_srv
                .check_admin_origin(
                    Some("http://127.0.0.1:40120"),
                    Some("127.0.0.1:40120"),
                    None,
                    loop_ip,
                )
                .is_ok(),
            "loopback bind must continue allowing loopback Origin"
        );
    }

    #[test]
    fn issue_55_builtin_panel_js_separates_403_from_401_and_surfaces_restart_required() {
        // 403 must never be lumped with 401 or blame the admin token / wipe sessionStorage.
        assert!(
            !BUILTIN_PANEL_JS.contains("401 || r.status === 403")
                && !BUILTIN_PANEL_JS.contains("401 || st.status === 403"),
            "BUILTIN_PANEL_JS must keep 403 distinct from 401"
        );
        assert!(
            BUILTIN_PANEL_JS.contains("if (r.status === 401) { return \"That admin token isn't right."),
            "401 must retain the wrong-token diagnostic"
        );
        assert!(
            BUILTIN_PANEL_JS.contains("if (r.status === 403)")
                && BUILTIN_PANEL_JS.contains("Request blocked (HTTP 403:"),
            "403 must report the blocked request error/hint instead of blaming the token"
        );
        // Both /setup save handlers must explicitly surface restart_required: true.
        assert!(
            BUILTIN_PANEL_JS.contains("Restart the server to apply it")
                && BUILTIN_PANEL_JS.contains("(restart required)")
                && BUILTIN_PANEL_JS.contains("Restart required for changes to take effect."),
            "BUILTIN_PANEL_JS must clearly surface restart_required: true on /setup"
        );
        // Preserve strict CSP & Flat Design #2 invariants.
        assert!(!BUILTIN_PANEL_JS.contains("innerHTML"));
        assert!(!BUILTIN_PANEL_JS.to_ascii_lowercase().contains("gradient("));
    }
}
