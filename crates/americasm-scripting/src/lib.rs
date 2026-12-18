//! Language-agnostic scripting runtime traits (`ScriptRuntime`, `ScriptHostApi`),
//! bounded `ScriptValue` wire codec, coalesced State Bag queue, native ACE permission engine,
//! deterministic `ResourceOwnershipRegistry`, and canonical API metadata consumed by
//! `tools/americasm-api-docgen`.
//!
//! Contains **zero** unsafe code.

#![forbid(unsafe_code)]

pub mod ace;
pub mod blips;
pub mod convar;
pub mod convars;
pub mod db;
pub mod docs;
pub mod draw;
pub mod error_hint;
pub mod event_fragments;
pub mod host;
pub mod instance_world_api;
pub mod kvp;
pub mod mysql_compat;
pub mod net_event_limits;
pub mod notice;
pub mod ownership;
pub mod persistent_scheduler;
pub mod player_blocks_api;
pub mod presentation_api;
pub mod profiler;
pub mod settings_tabs;
pub mod shot_events;
pub mod ts_types;
pub mod typed_events_runtime;
pub mod value;

use std::sync::{Arc, Mutex};

use americasm_proto::{
    BagTarget, BagValue, EventTarget, NetEntityId, PlayerId, ShopAppearanceRequest, ShopZone,
};
use americasm_resources::ResourceBundle;
use thiserror::Error;

pub use ace::{
    AceEngine, AceRule, MAX_ACE_TOKEN_LEN, MAX_EPHEMERAL_ACE_PER_RESOURCE, ace_object_matches,
    normalize_ace_token, parse_ace_principal_spec, parse_ace_rule_spec,
};
pub use americasm_resources::{CapabilitiesManifest, ResourceCapability};
pub use convars::{
    CONVAR_GAMETYPE, CONVAR_MAPNAME, CONVAR_STATE_BAG_PREFIX, ConVarEntry, ConVarScope,
    ConVarStore, ConvarEntry, ConvarStore, MAX_CONVAR_KEY_LEN, MAX_CONVAR_VAL_LEN, MAX_CONVARS,
    SENSITIVE_CONVAR_SUBSTRINGS, is_sensitive_convar_key, should_redact_convar,
    validate_convar_key, validate_convar_value,
};
pub use db::{
    ColumnChange, DbBridge, DbRow, DbValue, MAX_DB_CELL_BYTES, MAX_DB_PARAMS, MAX_DB_QUERY_ROWS,
    MAX_DB_SQL_LEN, TableSchema, resource_db_table_prefix, run_column_change, validate_resource_sql,
};
pub use docs::{ApiDocEntry, ApiParamDoc, BUILTIN_API_DOCS};
pub use host::{
    AppearancePatch, AudioPlace, AudioStreamOp, AudioStreamSource, CapabilityPolicy,
    ClientWorldOp, CoalescedBagQueue, DEFAULT_AUDIO_RANGE, DiscordPresenceOp, GameRadioState,
    CUSTOM_RADIO_STATION_HASH, MAX_AUDIO_RANGE, MAX_AUDIO_SOURCE_BYTES, MAX_STATION_NAME_BYTES,
    valid_audio_file, valid_audio_url,
    DEFAULT_DEFERRAL_TIMEOUT_MS, DeferralAction, DeferralKind, EntityOrphanMode, InMemoryHostApi,
    LoadingScreenOp, LocalPlayerSnapshot, MAX_BLIPS_PER_RESOURCE, MAX_LOADING_SCREEN_OPS, MAX_HUD_TEXT_BYTES, MAX_MARKERS_PER_RESOURCE,
    MAX_NUI_CALLBACKS_PER_TICK, MAX_NUI_JSON_BYTES, MAX_WORLD_TEXTS_PER_RESOURCE,
    NuiFocusKeepInputUpdate, NuiFocusUpdate, NuiOutboundMessage, OutboundEvent, OwnedWeapon,
    RoutingBucketOp, ScriptBlip, ScriptCommand, ScriptHudNotice, ScriptKeyMapping,
    ScriptVehicle, MAX_SCRIPT_VEHICLES, script_vehicles,
    ScriptWorldMarker, ScriptWorldText, ServerWorldOp, SpawnServerPedOpts, SpawnVehicleOpts,
    SpawnWorldPropOpts, DuiOp, MAX_SOUND_FADE_IN_SECS, PlaySoundOpts, valid_picture_path, valid_sound_path,
    WorldEnvPatch, WorldEnvView, normalize_control_name,
};
pub use kvp::{
    InMemoryKvpStore, KvpBridge, KvpFindHandleTable, KvpKind, KvpValue,
    MAX_CLIENT_KVP_BYTES_PER_RESOURCE, MAX_CLIENT_KVP_KEYS_PER_RESOURCE,
    MAX_KVP_FIND_HANDLES_PER_RESOURCE, MAX_KVP_KEY_LEN, MAX_KVP_VAL_BYTES,
    MAX_SERVER_KVP_KEYS_PER_RESOURCE, validate_kvp_key, validate_kvp_prefix, validate_kvp_resource,
    validate_kvp_value,
};
pub use net_event_limits::{EVENT_NET_EVENT_RATE_LIMITED, NetEventLimiter, NetEventVerdict};
pub use notice::{EVENT_NOTIFY, HudNotice, NoticeKind};
pub use ownership::{DisposalReport, OwnedHandle, OwnedKind, ResourceOwnershipRegistry};
pub use persistent_scheduler::{
    CleanupReport, DEFAULT_EXECUTION_TIMEOUT_MS, DEFAULT_MAX_CONSECUTIVE_OCCURRENCE_FAILURES,
    DEFAULT_MISFIRE_GRACE_MS, DEFAULT_ORPHAN_GRACE_MS, DEFAULT_RETRY_BASE_BACKOFF_MS,
    DEFAULT_RETRY_MAX_BACKOFF_MS, DELIVERY_SEMANTICS, DueJobDispatch, ExecutionOutcome,
    JobExecutionRecord, JobInspectionView, JobKey, JobState, MAX_CATCH_UP_RUNS,
    MAX_DUE_DISPATCHES_PER_TICK, MAX_ERROR_LEN, MAX_HANDLER_EVENT_LEN, MAX_HISTORY_ENTRIES,
    MAX_JOB_NAME_LEN, MAX_JOB_PAYLOAD_BYTES, MAX_JOB_RETRIES, MAX_JOBS_PER_RESOURCE,
    MAX_RECURRING_INTERVAL_MS, MAX_RETRY_BACKOFF_MS, MAX_TOTAL_PERSISTENT_JOBS,
    MIN_EXECUTION_TIMEOUT_MS, MIN_RECURRING_INTERVAL_MS, MIN_RETRY_BACKOFF_MS,
    MissedExecutionPolicy, OrphanCleanupPolicy, PersistentJob, PersistentScheduler,
    PersistentTaskBridge, RecoveryReport, RetryPolicy, ScheduleJobRequest,
    SchedulerInspectionSnapshot, SchedulerMetrics, SchedulerPersistenceOp, TaskSchedule,
    UpsertMode, current_utc_ms, parse_schedule_job_request, validate_handler_event_name,
    validate_job_name,
};
pub use player_blocks_api::{
    PLAYER_BLOCKS_API_DOCS, PlayerBlockQueryBridge, ensure_chat_message_sender_arg,
    resolve_outbound_script_chat_origin,
};
pub use presentation_api::{
    MAX_PRESENTATION_OPS_PER_TICK, PRESENTATION_API_DOCS, PresentationBridge, PresentationScriptOp,
    QueuedPresentationBridge, ScriptPresentationTarget,
};
pub use shot_events::{
    EVENT_SHOT_FIRED, SHOT_FIRED_MIN_INTERVAL, ShotFiredCoalescer, ShotFiredEvent,
};
pub use typed_events_runtime::{
    FieldViolation, MAX_REPORTED_VIOLATIONS, TYPED_EVENT_ENVELOPE_ARGS_KEY,
    TYPED_EVENT_ENVELOPE_FIELDS_KEY, TYPED_EVENT_ENVELOPE_VERSION_KEY, TypedEventMetrics,
    TypedEventRegistry, TypedEventValidationError, ValidatedTypedEvent, ValidationErrorCode,
    encode_typed_event_envelope, encode_typed_event_positional_envelope, generate_js_bindings,
    generate_lua_bindings, generate_typescript_bindings, validate_typed_event_args,
};
pub use value::{
    BAG_STRUCTURED_MAGIC, MAX_EVENT_ARGS, MAX_EVENT_PAYLOAD_BYTES, MAX_VALUE_DEPTH, ScriptValue,
    decode_script_args, decode_script_value, encode_script_args, encode_script_value,
    validate_script_args,
};

/// Reserved prefix for internal AmericasM framework events (rejected in Lua `RegisterNetEvent`).
pub const RESERVED_SYSTEM_EVENT_PREFIX: &str = "__am:";

/// Reserved client->server RPC request NetEvent name (`[req_id, name, args]`).
pub const EVENT_RPC_REQUEST: &str = "__am:rpc:req";

/// Reserved server->client RPC response NetEvent name (`[req_id, ok, payload]`).
pub const EVENT_RPC_RESPONSE: &str = "__am:rpc:res";

/// Default timeout in milliseconds for `TriggerServerCallback` / `AwaitServerCallback`.
pub const DEFAULT_RPC_TIMEOUT_MS: u64 = 10_000;

/// Maximum permitted timeout in milliseconds for `AwaitServerCallback`.
pub const MAX_RPC_TIMEOUT_MS: u64 = 30_000;

/// Maximum concurrent in-flight server RPC requests permitted per connected player.
pub const MAX_RPC_INFLIGHT_PER_PLAYER: usize = 16;

/// Sustained per-player server RPC token-bucket refill rate (requests per second).
pub const MAX_RPC_REQUESTS_PER_SEC: f64 = 20.0;

/// `true` for a teleport target inside the world bounds the admin `/tp` command accepts
/// (`|x|,|y| <= 50 000`, `-2 000 <= z <= 10 000`) with a finite heading, if one is given.
pub fn valid_teleport_target(pos: [f32; 3], heading: Option<f32>) -> bool {
    pos.iter().all(|v| v.is_finite())
        && pos[0].abs() <= 50_000.0
        && pos[1].abs() <= 50_000.0
        && (-2_000.0..=10_000.0).contains(&pos[2])
        && heading.is_none_or(f32::is_finite)
}

/// Execution side of a script runtime (Server vs Client).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ScriptSide {
    Server,
    Client,
}

/// Event dispatched across local resources or between client and server.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptEvent {
    pub name: String,
    pub source: Option<PlayerId>,
    pub args: Vec<ScriptValue>,
}

/// Rolling per-resource execution & sandbox telemetry (per `performance design guidelines` §3.3).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResourceMetrics {
    pub last_tick_us: u64,
    pub tick_ema_us: f64,
    pub tick_p99_us: u64,
    pub warnings: u64,
    pub throttled_ticks: u64,
    pub memory_bytes: usize,
}

/// Host-supplied SSRF-safe outbound HTTP bridge invoked by server-side `PerformHttpRequest`.
pub trait HttpBridge: Send + Sync {
    fn perform_request(
        &self,
        resource: &str,
        url: &str,
        method: &str,
        body: &str,
        headers: &[(String, String)],
    ) -> Result<String, String>;

    /// Sends one request off the tick thread and hands the answer to `done` (status, body and
    /// headers), for the callback form of `PerformHttpRequest`. Returns at once.
    fn request(
        &self,
        resource: &str,
        url: &str,
        method: &str,
        body: &str,
        headers: &[(String, String)],
        done: Box<dyn FnOnce(HttpResponse) + Send>,
    ) -> Result<(), String> {
        let _ = (resource, url, method, body, headers, done);
        Err("HTTP requests with a response callback are not supported on this server".to_owned())
    }
}

/// Answer to a [`HttpBridge::request`]. `status` is 0 when no HTTP answer arrived (`error` says why).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub headers: Vec<(String, String)>,
    pub error: Option<String>,
}

/// Something that happened on a server-side WebSocket client connection, handed to the owning
/// resource on its next tick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebSocketEvent {
    /// The handshake finished and the socket is ready for `WebSocketSend`.
    Open { id: u64 },
    /// One complete (reassembled) message from the backend.
    Message { id: u64, data: Vec<u8>, binary: bool },
    /// The connection ended. `code` is the close code (1006 when it dropped without one).
    Close { id: u64, code: u16, reason: String },
    /// A failure before or during the connection. A `Close` always follows.
    Error { id: u64, message: String },
}

/// Host-supplied SSRF-safe outbound WebSocket client bridge for server-side resources.
///
/// All network I/O happens off the tick thread; the runtime pulls finished events with
/// [`WebSocketBridge::drain_events`] once per tick and delivers them to the owning resource.
pub trait WebSocketBridge: Send + Sync {
    /// Starts connecting to `url` (`wss://` or `ws://`) and returns the connection id at once.
    fn connect(&self, resource: &str, url: &str, headers: &[(String, String)])
    -> Result<u64, String>;
    /// Queues one text (`binary == false`) or binary message on an open connection.
    fn send(&self, resource: &str, id: u64, data: &[u8], binary: bool) -> Result<(), String>;
    /// Starts a clean close of one connection.
    fn close(&self, resource: &str, id: u64, code: u16, reason: &str) -> Result<(), String>;
    /// Closes every connection owned by `resource` and drops its undelivered events.
    fn close_resource(&self, resource: &str);
    /// Takes up to `max` pending events, oldest first, each tagged with its owning resource.
    fn drain_events(&self, max: usize) -> Vec<(String, WebSocketEvent)>;
}

/// Host-supplied server-authoritative economy bridge invoked by Lua `GetPlayerMoney` /
/// `SetPlayerMoney` / `AddPlayerMoney` / `RemovePlayerMoney` / `TransferPlayerMoney`.
pub trait EconomyBridge: Send + Sync {
    fn get_money(&self, player_id: PlayerId, account: &str) -> Result<i64, String>;
    fn set_money(&self, player_id: PlayerId, account: &str, amount: i64) -> Result<i64, String>;
    fn add_money(&self, player_id: PlayerId, account: &str, delta: i64) -> Result<i64, String>;
    fn remove_money(&self, player_id: PlayerId, account: &str, delta: i64) -> Result<i64, String>;
    fn transfer_money(
        &self,
        from: PlayerId,
        to: PlayerId,
        account: &str,
        amount: i64,
    ) -> Result<(i64, i64), String>;
}

/// Validates a canonical economy account name (`^[a-z0-9_]{1,24}$`, e.g. `"cash"`, `"bank"`, `"crypto"`).
pub fn validate_economy_account_name(account: &str) -> Result<String, String> {
    let trimmed = account.trim();
    if trimmed.is_empty() || trimmed.len() > 24 {
        return Err("economy account name must be 1..=24 characters".to_owned());
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(format!(
            "invalid economy account '{trimmed}': must match ^[a-z0-9_]{{1,24}}$"
        ));
    }
    Ok(trimmed.to_owned())
}

/// Errors produced by script loading, execution, sandbox limits, or payload bounds.
#[derive(Debug, Error)]
pub enum ScriptError {
    #[error("resource error: {0}")]
    Resource(#[from] americasm_resources::ResourceError),
    #[error("resource '{0}' is not loaded")]
    ResourceNotLoaded(String),
    #[error("export '{resource}:{export}' not found")]
    ExportNotFound { resource: String, export: String },
    #[error("payload exceeds maximum size of {max} bytes (got {got})")]
    PayloadTooLarge { got: usize, max: usize },
    #[error("script value nesting depth exceeds {0}")]
    MaxDepthExceeded(usize),
    #[error("invalid encoded script payload: {0}")]
    InvalidPayload(String),
    #[error("sandbox violation: {0}")]
    SandboxViolation(String),
    #[error(
        "permission denied: {}. Hint: {}",
        .0,
        error_hint::hint("permission denied").unwrap_or_default()
    )]
    PermissionDenied(String),
    #[error(
        "script watchdog aborted runaway execution in '{resource}' ({elapsed_us} us > {budget_us} us). Hint: {}",
        error_hint::hint("watchdog").unwrap_or_default()
    )]
    WatchdogTimeout {
        resource: String,
        elapsed_us: u64,
        budget_us: u64,
    },
    #[error("script runtime error in '{resource}': {}", error_hint::explain(.message))]
    Runtime { resource: String, message: String },
}

/// Host capability surface exposed to every language runtime (`lua`, future `js`/`wasm`).
pub trait ScriptHostApi: Send + Sync {
    /// Queues a server-bound net event (used by client scripts or loopback tests).
    fn trigger_server_event(
        &self,
        resource: &str,
        name: &str,
        args: Vec<ScriptValue>,
    ) -> Result<(), ScriptError>;

    /// Queues a client-bound net event (`Broadcast` or targeted `Player(id)`).
    fn trigger_client_event(
        &self,
        resource: &str,
        name: &str,
        target: EventTarget,
        args: Vec<ScriptValue>,
    ) -> Result<(), ScriptError>;

    /// Queues a local event dispatched to handlers across loaded resources.
    fn trigger_local_event(
        &self,
        resource: &str,
        name: &str,
        args: Vec<ScriptValue>,
    ) -> Result<(), ScriptError>;

    /// Registers a chat/console command owned by `resource`.
    fn register_command(
        &self,
        resource: &str,
        name: &str,
        restricted: bool,
    ) -> Result<(), ScriptError>;

    /// Registers a resource-based key mapping (`RegisterKeyMapping`).
    fn register_key_mapping(
        &self,
        resource: &str,
        command: &str,
        description: &str,
        mapper: &str,
        key: &str,
    ) -> Result<(), ScriptError>;

    /// Reads a State Bag value (`Global`, `Player(id)`, or `Entity(net_id)`).
    fn get_state_bag(&self, target: BagTarget, key: &str) -> Option<BagValue>;

    /// Writes a State Bag value (coalesced per tick with byte-equality deduplication!).
    fn set_state_bag(
        &self,
        resource: &str,
        target: BagTarget,
        key: &str,
        value: BagValue,
        replicated: bool,
    ) -> Result<(), ScriptError>;

    /// `SetPlayerStatePrivate`: while `private`, replicated writes to `key` in `player_id`'s
    /// State Bag reach that player only. Server side.
    fn set_player_state_private(
        &self,
        resource: &str,
        _player_id: PlayerId,
        _key: &str,
        _private: bool,
    ) -> Result<(), ScriptError> {
        // Never accept the call and then publish the value.
        Err(ScriptError::Runtime {
            resource: resource.to_owned(),
            message: "this host has no private state bag keys".to_owned(),
        })
    }

    /// Returns the number of currently active players.
    fn player_count(&self) -> usize;

    /// Returns a player's latest authoritative `[x, y, z]` world coordinates, if known.
    fn player_pos(&self, player_id: PlayerId) -> Option<[f32; 3]>;

    /// Returns the local client player's latest telemetry snapshot (client-side runtime).
    fn local_player_snapshot(&self) -> Option<LocalPlayerSnapshot> {
        None
    }

    /// The server's world clock and weather (server-side runtime).
    fn world_env(&self) -> Option<WorldEnvView> {
        None
    }

    /// Changes the server's world clock and weather for every player (server-side runtime).
    fn set_world_env(&self, _resource: &str, _patch: WorldEnvPatch) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Queues a client script's DUI change for the client mod (client-side runtime).
    fn dui_op(&self, _resource: &str, _op: DuiOp) {}

    /// Returns a player's heading in radians, if known.
    fn player_heading(&self, _player_id: PlayerId) -> Option<f32> {
        None
    }

    /// Returns a player's current health (`0.0..=200.0`), if known.
    fn player_health(&self, _player_id: PlayerId) -> Option<f32> {
        None
    }

    /// Returns whether a player is currently seated in a vehicle.
    fn is_player_in_vehicle(&self, _player_id: PlayerId) -> bool {
        false
    }

    /// Returns the RP shop zone the local player is currently standing inside, if any.
    fn current_shop_zone(&self) -> Option<ShopZone> {
        self.local_player_snapshot()
            .and_then(|s| s.current_shop_zone)
    }

    /// Creates a resource-owned coordinate blip (capped at [`MAX_BLIPS_PER_RESOURCE`]) and
    /// returns its numeric blip handle (`> 0`), or `0` if unavailable / cap reached.
    fn add_blip_for_coord(
        &self,
        _resource: &str,
        _pos: [f32; 3],
        _label: &str,
    ) -> Result<u32, ScriptError> {
        Ok(0)
    }

    /// Creates a resource-owned coordinate blip using an explicit pre-assigned handle ID so
    /// runtime-issued blip IDs stay 1:1 synchronized with host storage.
    fn add_blip_for_coord_with_id(
        &self,
        resource: &str,
        _blip_id: u32,
        pos: [f32; 3],
        label: &str,
    ) -> Result<u32, ScriptError> {
        self.add_blip_for_coord(resource, pos, label)
    }

    /// Creates a styled resource-owned coordinate blip (`sprite`, `color`) with an explicit handle ID.
    fn add_blip_for_coord_styled_with_id(
        &self,
        resource: &str,
        blip_id: u32,
        pos: [f32; 3],
        label: &str,
        _sprite: u32,
        _color: u32,
    ) -> Result<u32, ScriptError> {
        self.add_blip_for_coord_with_id(resource, blip_id, pos, label)
    }

    /// Registers a client-side declarative 3D ground marker (capped at [`MAX_MARKERS_PER_RESOURCE`]).
    #[allow(clippy::too_many_arguments)]
    fn register_world_marker_with_id(
        &self,
        _resource: &str,
        _marker_id: u32,
        _kind: u8,
        _pos: [f32; 3],
        _scale: [f32; 3],
        _color: [u8; 4],
        _draw_dist: f32,
    ) -> Result<u32, ScriptError> {
        Ok(0)
    }

    /// Monotonic lower-bound hint for the next unused 3D world marker handle.
    fn next_world_marker_id_hint(&self) -> u32 {
        1
    }

    /// Removes a resource-owned 3D ground marker by handle.
    fn remove_world_marker(&self, _resource: &str, _marker_id: u32) -> bool {
        false
    }

    /// Registers a client-side declarative 3D floating world prompt (`DrawText3D`, capped at
    /// [`MAX_WORLD_TEXTS_PER_RESOURCE`]).
    fn register_world_text_with_id(
        &self,
        _resource: &str,
        _text_id: u32,
        _pos: [f32; 3],
        _text: &str,
        _max_dist: f32,
    ) -> Result<u32, ScriptError> {
        Ok(0)
    }

    /// Monotonic lower-bound hint for the next unused 3D world text handle.
    fn next_world_text_id_hint(&self) -> u32 {
        1
    }

    /// Removes a resource-owned floating 3D world text prompt by handle.
    fn remove_world_text(&self, _resource: &str, _text_id: u32) -> bool {
        false
    }

    /// Plays a synced emote/animation (`ReliableMsg::AnimSync`) on the local player.
    fn play_emote(
        &self,
        _resource: &str,
        _dict_hash: u32,
        _clip_hash: u32,
        _flags: u32,
        _prop_model: u64,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    fn play_task_anim(
        &self,
        _resource: &str,
        _anim: americasm_proto::facet::PedAnim,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Stops any active synced emote on the local player.
    fn stop_emote(&self, _resource: &str) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Draws one of the local player's own weapons or handheld items (0 = empty hands).
    fn select_weapon(&self, _resource: &str, _item: u32) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Sets the armor of the local player's worn armor pieces, `0..=100` of their full value.
    fn set_armour(&self, _resource: &str, _value: f32) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Changes the local player's Discord Rich Presence (client scripts only).
    fn set_discord_presence(
        &self,
        _resource: &str,
        _op: host::DiscordPresenceOp,
    ) -> Result<(), ScriptError> {
        Ok(())
    }

    /// Starts, changes or stops one of the resource's audio streams (client scripts only).
    fn audio_stream(&self, _resource: &str, _op: host::AudioStreamOp) -> Result<(), ScriptError> {
        Ok(())
    }

    /// Submits a shop-gated clothing/barber appearance update (`ReliableMsg::ShopAppearance`).
    fn submit_shop_appearance(
        &self,
        _resource: &str,
        _req: ShopAppearanceRequest,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Returns `true` if `control` (e.g. `"E"`, `"G"`, `"Alt"`) was edge-pressed this tick AND
    /// gameplay input is not suppressed by chat, `F8` console, or focused NUI.
    fn is_control_just_pressed(&self, _control: &str) -> bool {
        false
    }

    /// Returns a monotonic lower-bound hint for the next unused blip ID on this host.
    fn next_blip_id_hint(&self) -> u32 {
        1
    }

    /// Removes a resource-owned blip by ID. Returns `true` if removed.
    fn remove_blip(&self, _resource: &str, _blip_id: u32) -> bool {
        false
    }

    /// Replaces a resource-owned blip with `blip` (same id and resource): its place, name, style
    /// and look, as the blip setters (`SetBlipSprite`, `SetBlipColour`, ...) leave it. Returns
    /// `true` if the blip exists and belongs to `blip.resource`.
    fn put_blip(&self, _blip: ScriptBlip) -> bool {
        false
    }

    /// Queues a bounded client HUD toast notification (`<= MAX_HUD_TEXT_BYTES`).
    fn show_notification(&self, _resource: &str, _text: &str) -> Result<(), ScriptError> {
        Ok(())
    }

    /// Queues a client notice with a title, type and time (`Notify`); a host that shows only
    /// plain toasts shows its body.
    fn show_notice(&self, resource: &str, notice: &HudNotice) -> Result<(), ScriptError> {
        self.show_notification(resource, &notice.body)
    }

    /// Queues a bounded client HUD help prompt (`<= MAX_HUD_TEXT_BYTES`).
    fn show_help_text(&self, _resource: &str, _text: &str) -> Result<(), ScriptError> {
        Ok(())
    }

    /// Queues a client resource's change of its settings tabs (`AddSettingsTab`,
    /// `RemoveSettingsTab`, `SetSettingsValue`) for the client to show.
    fn settings_tab_op(
        &self,
        _resource: &str,
        _op: settings_tabs::TabOp,
    ) -> Result<(), ScriptError> {
        Ok(())
    }

    /// Returns a player's current resource-based routing bucket (dimension ID, default `0`).
    fn get_player_routing_bucket(&self, _player_id: PlayerId) -> u32 {
        0
    }

    /// Moves a player into routing bucket `bucket` (server-side instanced dimension).
    fn set_player_routing_bucket(
        &self,
        _resource: &str,
        _player_id: PlayerId,
        _bucket: u32,
    ) -> Result<(), ScriptError> {
        Ok(())
    }

    /// Moves a networked entity (`NetEntityId`) into routing bucket `bucket`.
    fn set_entity_routing_bucket(
        &self,
        _resource: &str,
        _net_id: NetEntityId,
        _bucket: u32,
    ) -> Result<(), ScriptError> {
        Ok(())
    }

    /// Revives a downed/dead player in place with authoritative `health`, clearing `player:downed`.
    fn revive_player(
        &self,
        _resource: &str,
        _target_id: PlayerId,
        _health: f32,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Moves a player to `pos` (server-authoritative teleport). `heading` is in radians;
    /// `None` keeps the player's current heading.
    fn teleport_player(
        &self,
        _resource: &str,
        _target_id: PlayerId,
        _pos: [f32; 3],
        _heading: Option<f32>,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Disconnects a connected player with an authoritative kick reason.
    fn drop_player(
        &self,
        _resource: &str,
        _target_id: PlayerId,
        _reason: &str,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Persistently bans and disconnects a connected player with an authoritative reason.
    fn ban_player(
        &self,
        _resource: &str,
        _target_id: PlayerId,
        _reason: &str,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Sets a player's server-authoritative health (`0.0..=200.0`).
    fn set_player_health(
        &self,
        _resource: &str,
        _target_id: PlayerId,
        _health: f32,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Grants a weapon hash and ammo to a player's authoritative server loadout.
    fn give_player_weapon(
        &self,
        _resource: &str,
        _target_id: PlayerId,
        _weapon_hash: u32,
        _ammo: u32,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Removes a weapon hash from a player's authoritative server loadout.
    fn remove_player_weapon(
        &self,
        _resource: &str,
        _target_id: PlayerId,
        _weapon_hash: u32,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Spawns a server-authoritative vehicle, tracked in `ResourceOwnershipRegistry` unless
    /// `opts.persist == true`. Returns the allocated `NetEntityId`.
    fn spawn_server_vehicle(
        &self,
        _resource: &str,
        _model_hash: u64,
        _pos: [f32; 3],
        _heading: f32,
        _opts: SpawnVehicleOpts,
    ) -> Result<NetEntityId, ScriptError> {
        Ok(NetEntityId::NONE)
    }

    /// Spawns a server-authoritative vehicle using a pre-assigned `NetEntityId` so per-VM IDs
    /// remain 1:1 synchronized with the host registry.
    fn spawn_server_vehicle_with_id(
        &self,
        resource: &str,
        _net_id: NetEntityId,
        model_hash: u64,
        pos: [f32; 3],
        heading: f32,
        opts: SpawnVehicleOpts,
    ) -> Result<NetEntityId, ScriptError> {
        self.spawn_server_vehicle(resource, model_hash, pos, heading, opts)
    }

    /// Returns a monotonic lower-bound hint for the next unused entity `NetEntityId` on this host.
    fn next_entity_id_hint(&self) -> u32 {
        1
    }

    /// Deletes a server-authoritative vehicle by `net_id`.
    fn delete_server_vehicle(
        &self,
        _resource: &str,
        _net_id: NetEntityId,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Queues a server vehicle dirt level (`0.0..=15.0`) for the server to store and broadcast.
    fn set_vehicle_dirt(
        &self,
        _resource: &str,
        _net_id: NetEntityId,
        _level: f32,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Sets authoritative world door lock and open ratio (`0.0..=1.0`) and broadcasts to clients.
    fn set_door_state(
        &self,
        _resource: &str,
        _door_hash: u32,
        _locked: bool,
        _open_ratio: f32,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Spawns a server-authoritative `WorldProp`, tracked in `ResourceOwnershipRegistry` unless
    /// `opts.persist == true`. Gated by `ResourceCapability::EntitySpawn` for `api_version >= 2`.
    fn spawn_world_prop(
        &self,
        _resource: &str,
        _model_hash: u64,
        _pos: [f32; 3],
        _heading: f32,
        _opts: SpawnWorldPropOpts,
    ) -> Result<NetEntityId, ScriptError> {
        Ok(NetEntityId::NONE)
    }

    /// Spawns a server-authoritative `WorldProp` with a pre-assigned `NetEntityId`.
    fn spawn_world_prop_with_id(
        &self,
        resource: &str,
        _net_id: NetEntityId,
        model_hash: u64,
        pos: [f32; 3],
        heading: f32,
        opts: SpawnWorldPropOpts,
    ) -> Result<NetEntityId, ScriptError> {
        self.spawn_world_prop(resource, model_hash, pos, heading, opts)
    }

    /// Deletes a server-authoritative `WorldProp` by `net_id`.
    fn delete_world_prop(
        &self,
        _resource: &str,
        _net_id: NetEntityId,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Spawns a server-authoritative replicated `ServerPed` (NPC), auto-disposed on resource stop.
    /// Gated by `ResourceCapability::EntitySpawn` for `api_version >= 2`.
    fn spawn_server_ped(
        &self,
        _resource: &str,
        _model_hash: u64,
        _pos: [f32; 3],
        _heading: f32,
        _opts: SpawnServerPedOpts,
    ) -> Result<NetEntityId, ScriptError> {
        Ok(NetEntityId::NONE)
    }

    /// Spawns a server-authoritative replicated `ServerPed` with a pre-assigned `NetEntityId`.
    fn spawn_server_ped_with_id(
        &self,
        resource: &str,
        _net_id: NetEntityId,
        model_hash: u64,
        pos: [f32; 3],
        heading: f32,
        opts: SpawnServerPedOpts,
    ) -> Result<NetEntityId, ScriptError> {
        self.spawn_server_ped(resource, model_hash, pos, heading, opts)
    }

    /// Deletes a server-authoritative replicated `ServerPed` by `net_id`.
    fn delete_server_ped(
        &self,
        _resource: &str,
        _net_id: NetEntityId,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// `SetPedHealth`: sets a `ServerPed`'s health. Only the resource that spawned the ped may
    /// change it, and it needs the `ped_damage` capability.
    fn set_server_ped_health(
        &self,
        _resource: &str,
        _net_id: NetEntityId,
        _health: f32,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// `SetPedMaxHealth`: resizes a `ServerPed`'s health pool (owner and `ped_damage` only).
    fn set_server_ped_max_health(
        &self,
        _resource: &str,
        _net_id: NetEntityId,
        _max_health: f32,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// `SetPedInvincible`: whether players can hurt a `ServerPed` (owner and `ped_damage` only).
    fn set_server_ped_invincible(
        &self,
        _resource: &str,
        _net_id: NetEntityId,
        _invincible: bool,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// `SetPlayerGameVolume`: the game's own sound volume for one player (`audio` capability).
    fn set_player_game_volume(
        &self,
        _resource: &str,
        _target_id: PlayerId,
        _volume: f32,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// `SetPlayerAudioMuted`: silences the game's own sound for one player (`audio` capability).
    fn set_player_audio_muted(
        &self,
        _resource: &str,
        _target_id: PlayerId,
        _muted: bool,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// `PlayPlayerSound`: plays one of the resource's own sound files for one player.
    fn play_player_sound(
        &self,
        _resource: &str,
        _target_id: PlayerId,
        _sound_id: u32,
        _file: &str,
        _opts: PlaySoundOpts,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// `StopPlayerSound`: stops one sound this resource started for the player.
    fn stop_player_sound(
        &self,
        _resource: &str,
        _target_id: PlayerId,
        _sound_id: u32,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// `StopAllPlayerSounds`: stops every sound this resource plays for the player.
    fn stop_all_player_sounds(
        &self,
        _resource: &str,
        _target_id: PlayerId,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Returns all server-registered RP shop zones (`Clothing` / `Barber`).
    fn shop_zones(&self) -> Vec<ShopZone>;

    /// Optional monotonic generation counter bumped whenever [`Self::shop_zones`] changes.
    /// Returning `Some(ver)` allows runtimes to skip cloning shop zones on unchanged ticks.
    fn shop_zones_version(&self) -> Option<u64> {
        None
    }

    /// Optional host-supplied SQLite bridge exposed to server-side Lua `DbQuery` / `DbExecute`.
    fn db_bridge(&self) -> Option<Arc<dyn DbBridge>> {
        None
    }

    /// Optional host-supplied SSRF-safe HTTP bridge exposed to server-side `PerformHttpRequest`.
    fn http_bridge(&self) -> Option<Arc<dyn HttpBridge>> {
        None
    }

    /// Optional host-supplied server-authoritative economy bridge exposed to Lua economy natives.
    fn economy_bridge(&self) -> Option<Arc<dyn EconomyBridge>> {
        None
    }

    /// Optional host-supplied restart-safe persistent task scheduler bridge (F13, server-only).
    fn persistent_task_bridge(&self) -> Option<Arc<dyn PersistentTaskBridge>> {
        None
    }

    /// Queues a capability-checked per-instance environment mutation (F09).
    fn push_instance_env_op(
        &self,
        _resource: &str,
        _op: instance_world_api::InstanceEnvOp,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Queues a capability-checked per-instance variable mutation (F10).
    fn push_instance_var_op(
        &self,
        _resource: &str,
        _op: instance_world_api::InstanceVarOp,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Reads a cached per-instance variable `(bucket, key)` (F10).
    fn get_instance_var(&self, _bucket: u32, _key: &str) -> Option<BagValue> {
        None
    }

    /// Optional host-supplied F11 synchronized presentation scheduler bridge.
    fn presentation_bridge(&self) -> Option<Arc<dyn PresentationBridge>> {
        None
    }

    /// Optional host-supplied read-only F06 player-blocking query bridge.
    fn player_block_query(&self) -> Option<Arc<dyn PlayerBlockQueryBridge>> {
        None
    }

    /// Schedules a named restart-safe persistent task strictly owned by `resource` (F13).
    fn schedule_persistent_task(
        &self,
        resource: &str,
        mut req: ScheduleJobRequest,
    ) -> Result<PersistentJob, ScriptError> {
        let Some(bridge) = self.persistent_task_bridge() else {
            return Err(ScriptError::SandboxViolation(
                "persistent task scheduler bridge is not available on this host".to_owned(),
            ));
        };
        req.owner_resource = resource.to_owned();
        bridge.schedule_job(req)
    }

    /// Acknowledges (`ok == true`) or negatively acknowledges (`ok == false`) an active persistent
    /// task dispatch owned by `resource` (F13).
    fn ack_persistent_task(
        &self,
        resource: &str,
        dispatch_id: u64,
        ok: bool,
        error_msg: Option<&str>,
    ) -> Result<bool, ScriptError> {
        let Some(bridge) = self.persistent_task_bridge() else {
            return Err(ScriptError::SandboxViolation(
                "persistent task scheduler bridge is not available on this host".to_owned(),
            ));
        };
        bridge.ack_job(resource, dispatch_id, ok, error_msg)
    }

    /// Cancels a named persistent task owned by `resource` (F13).
    fn cancel_persistent_task(
        &self,
        resource: &str,
        job_name: &str,
        reason: &str,
    ) -> Result<bool, ScriptError> {
        let Some(bridge) = self.persistent_task_bridge() else {
            return Err(ScriptError::SandboxViolation(
                "persistent task scheduler bridge is not available on this host".to_owned(),
            ));
        };
        bridge.cancel_job(resource, job_name, reason)
    }

    /// Reads status metadata for a named persistent task owned by `resource` (F13).
    fn get_persistent_task(
        &self,
        resource: &str,
        job_name: &str,
    ) -> Result<Option<JobInspectionView>, ScriptError> {
        let Some(bridge) = self.persistent_task_bridge() else {
            return Err(ScriptError::SandboxViolation(
                "persistent task scheduler bridge is not available on this host".to_owned(),
            ));
        };
        bridge.get_job(resource, job_name)
    }

    /// Lists all persistent tasks owned by `resource` (F13).
    fn list_persistent_tasks(&self, resource: &str) -> Result<Vec<JobInspectionView>, ScriptError> {
        let Some(bridge) = self.persistent_task_bridge() else {
            return Err(ScriptError::SandboxViolation(
                "persistent task scheduler bridge is not available on this host".to_owned(),
            ));
        };
        bridge.list_jobs(resource)
    }

    /// Purges all persistent tasks owned by `resource` (used during transactional startup rollback).
    fn purge_persistent_tasks_for_resource(&self, resource: &str) -> usize {
        self.persistent_task_bridge()
            .map_or(0, |b| b.purge_resource_jobs(resource))
    }

    /// The per-event limits server scripts set (`SetNetEventRateLimit`).
    fn net_event_limiter(&self) -> Option<Arc<NetEventLimiter>> {
        None
    }

    /// Enqueues a `playerConnecting` deferral lifecycle action (`defer`/`update`/`done`).
    fn push_deferral_action(&self, _action: DeferralAction) {}

    /// Sets the server-authoritative [`EntityOrphanMode`] for a replicated entity (`SetEntityOrphanMode`).
    fn set_entity_orphan_mode(
        &self,
        _resource: &str,
        _net_id: NetEntityId,
        _mode: EntityOrphanMode,
    ) -> Result<(), ScriptError> {
        Ok(())
    }

    /// Sets fields of a player's saved character appearance (`SetPlayerAppearance`). Returns true
    /// when the change was queued.
    fn set_player_appearance(
        &self,
        _resource: &str,
        _target_id: PlayerId,
        _patch: AppearancePatch,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Returns a complete `(target, key, value, replicated)` snapshot when the host has been
    /// synchronized from a canonical [`americasm_proto::StateBagStore`], allowing runtimes to prune
    /// deleted keys while preserving server-private (`replicated == false`) entries.
    fn synced_state_bags_snapshot(&self) -> Option<Vec<(BagTarget, String, BagValue, bool)>> {
        None
    }

    /// Monotonic mutation epoch of the host's synced State Bag snapshot, or `None` if unsynced
    /// or unsupported by the host implementation (`SYNC-QA-02`). Runtimes whose cache already
    /// matches this epoch skip `synced_state_bags_snapshot()` completely.
    fn synced_state_bags_epoch(&self) -> Option<u64> {
        None
    }

    /// Returns a player's verified cryptographic Ed25519 identity (`cta:<32-hex>`), if connected.
    fn player_identifier(&self, _player_id: PlayerId) -> Option<String> {
        None
    }

    /// Returns a snapshot of connected `(PlayerId, cta_id)` mappings for synchronous server Lua reads.
    fn player_identifiers_snapshot(&self) -> Vec<(PlayerId, String)> {
        Vec::new()
    }

    /// Reads a ConVar value by name (`GetConvar` / `GetConvarInt`).
    fn get_convar(&self, _name: &str) -> Option<String> {
        None
    }

    /// Sets a server-side ConVar (`SetConvar` / `SetConvarReplicated`).
    fn set_convar(
        &self,
        _resource: &str,
        _name: &str,
        _value: &str,
        _replicated: bool,
    ) -> Result<(), ScriptError> {
        Ok(())
    }

    /// Sets a server-side ConVar with an explicit [`ConVarScope`] (`SetConvar` /
    /// `SetConvarReplicated` / `SetConvarServerInfo`).
    fn set_convar_scoped(
        &self,
        resource: &str,
        name: &str,
        value: &str,
        scope: ConVarScope,
    ) -> Result<(), ScriptError> {
        self.set_convar(resource, name, value, scope == ConVarScope::Replicated)
    }

    /// Returns a snapshot of `(name, value, replicated)` ConVars visible to this runtime.
    fn convars_snapshot(&self) -> Vec<(String, String, bool)> {
        Vec::new()
    }

    /// Returns a snapshot of `(name, value, scope)` ConVars visible to this runtime.
    fn convars_scoped_snapshot(&self) -> Vec<(String, String, ConVarScope)> {
        self.convars_snapshot()
            .into_iter()
            .map(|(k, v, rep)| {
                (
                    k,
                    v,
                    if rep {
                        ConVarScope::Replicated
                    } else {
                        ConVarScope::ServerOnly
                    },
                )
            })
            .collect()
    }

    /// Optional host-supplied persistent per-resource [`KvpBridge`] (SQLite WAL on server,
    /// isolated `<data-mp>\kvp\` JSON on client).
    fn kvp_bridge(&self) -> Option<Arc<dyn KvpBridge>> {
        None
    }

    /// Reads a per-resource KVP value owned strictly by `resource`.
    fn get_resource_kvp(
        &self,
        _resource: &str,
        _key: &str,
    ) -> Result<Option<KvpValue>, ScriptError> {
        Ok(None)
    }

    /// Writes a per-resource KVP value owned strictly by `resource`.
    fn set_resource_kvp(
        &self,
        _resource: &str,
        _key: &str,
        _value: KvpValue,
    ) -> Result<(), ScriptError> {
        Ok(())
    }

    /// Deletes a per-resource KVP value owned strictly by `resource`.
    fn delete_resource_kvp(&self, _resource: &str, _key: &str) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Starts a per-resource KVP prefix scan (`StartFindKvp`), returning a handle ID `>= 1`.
    fn start_find_kvp(&self, _resource: &str, _prefix: &str) -> Result<i64, ScriptError> {
        Ok(-1)
    }

    /// Advances a per-resource KVP prefix scan (`FindKvp`), returning the next key or `None`.
    fn find_kvp(&self, _resource: &str, _handle: i64) -> Result<Option<String>, ScriptError> {
        Ok(None)
    }

    /// Closes a per-resource KVP prefix scan handle (`EndFindKvp`).
    fn end_find_kvp(&self, _resource: &str, _handle: i64) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Verifies that `resource` is permitted to invoke capability `cap` under its manifest
    /// (`api_version >= 2`) and server capability policy.
    fn check_capability(
        &self,
        _resource: &str,
        _cap: ResourceCapability,
    ) -> Result<(), ScriptError> {
        Ok(())
    }

    /// Returns the host's server-level [`CapabilityPolicy`].
    fn capability_policy(&self) -> CapabilityPolicy {
        CapabilityPolicy::default()
    }

    /// Optional shared [`AceEngine`] used for live synchronous ACE checks and mutations.
    fn ace_engine(&self) -> Option<Arc<Mutex<AceEngine>>> {
        None
    }

    /// Evaluates whether `player_id` is authorized for ACE `object` via its verified Ed25519 identity.
    fn is_player_ace_allowed(&self, _player_id: PlayerId, _object: &str) -> bool {
        false
    }

    /// Adds a resource-owned ephemeral ACE rule `(principal, object, allow)`.
    fn add_ace(
        &self,
        _resource: &str,
        _principal: &str,
        _object: &str,
        _allow: bool,
    ) -> Result<(), ScriptError> {
        Ok(())
    }

    /// Removes a resource-owned ephemeral ACE rule `(principal, object)`.
    fn remove_ace(
        &self,
        _resource: &str,
        _principal: &str,
        _object: &str,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Adds a resource-owned ephemeral principal link `child -> parent`.
    fn add_principal(
        &self,
        _resource: &str,
        _child: &str,
        _parent: &str,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Removes a resource-owned ephemeral principal link `child -> parent`.
    fn remove_principal(
        &self,
        _resource: &str,
        _child: &str,
        _parent: &str,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    /// Registers a server-side RPC callback endpoint owned by `resource`.
    fn register_server_callback(
        &self,
        _resource: &str,
        _name: &str,
    ) -> Result<OwnedHandle, ScriptError> {
        Ok(OwnedHandle(0))
    }

    /// Enqueues a reserved `__am:rpc:res` reply to `target` for request `req_id`.
    fn invoke_server_callback_reply(
        &self,
        resource: &str,
        target: PlayerId,
        req_id: u32,
        ok: bool,
        payload: ScriptValue,
    ) -> Result<(), ScriptError> {
        self.trigger_client_event(
            resource,
            EVENT_RPC_RESPONSE,
            EventTarget::Player(target),
            vec![
                ScriptValue::Int(i64::from(req_id)),
                ScriptValue::Bool(ok),
                payload,
            ],
        )
    }

    /// Registers a reactive state bag change handler owned by `resource`.
    fn add_state_bag_change_handler(
        &self,
        _resource: &str,
        _watcher_id: u64,
    ) -> Result<OwnedHandle, ScriptError> {
        Ok(OwnedHandle(0))
    }

    /// Removes a previously registered state bag change handler owned by `resource`.
    fn remove_state_bag_change_handler(&self, _resource: &str, _watcher_id: u64) -> bool {
        false
    }

    /// Registers a client-side NUI JavaScript callback endpoint owned by `resource`
    /// (gated by `ResourceCapability::Nui` for `api_version >= 2`).
    fn register_nui_callback(
        &self,
        _resource: &str,
        _name: &str,
    ) -> Result<OwnedHandle, ScriptError> {
        Ok(OwnedHandle(0))
    }

    /// Sends a bounded JSON payload from client Lua to `resource`'s mounted NUI frame
    /// (`SendNUIMessage`, gated by `ResourceCapability::Nui`).
    fn send_nui_message(&self, _resource: &str, _payload_json: &str) -> Result<(), ScriptError> {
        Ok(())
    }

    /// Passes a client script's message or shutdown to the server's loading screen page
    /// (`SendLoadingScreenMessage`, `ShutdownLoadingScreenNui`).
    fn loading_screen_op(
        &self,
        _resource: &str,
        _op: LoadingScreenOp,
    ) -> Result<(), ScriptError> {
        Ok(())
    }

    /// Active and waiting NUI leases at script entry, before queued focus changes.
    fn nui_focus_holders(&self) -> Vec<Arc<str>> {
        Vec::new()
    }

    /// Updates WebView2 NUI keyboard/mouse focus lease for `resource`
    /// (`SetNuiFocus`, gated by `ResourceCapability::Nui`).
    fn set_nui_focus(
        &self,
        _resource: &str,
        _has_focus: bool,
        _has_cursor: bool,
    ) -> Result<(), ScriptError> {
        Ok(())
    }

    /// Updates `SetNuiFocusKeepInput(keepInput)` for `resource`
    /// (gated by `ResourceCapability::Nui`).
    fn set_nui_focus_keep_input(
        &self,
        _resource: &str,
        _keep_input: bool,
    ) -> Result<(), ScriptError> {
        Ok(())
    }

    /// `SetNuiZindex(z)`: the stacking order of `resource`'s page among the resource pages
    /// (gated by `ResourceCapability::Nui`).
    fn set_nui_zindex(&self, _resource: &str, _z_index: u32) -> Result<(), ScriptError> {
        Ok(())
    }

    /// Returns the active resource name if bound by the host (per-VM runtimes bind directly).
    fn get_current_resource_name(&self) -> Option<String> {
        None
    }

    /// Deterministically disposes every host handle, registration, focus lease, and ephemeral ACE
    /// rule owned by `resource` on stop, restart, or watchdog quarantine.
    fn dispose_resource(&self, _resource: &str) -> DisposalReport {
        DisposalReport::default()
    }

    /// Executes a parameterized read-only SQLite query (`SELECT`) inside `resource`'s table namespace.
    fn db_query(
        &self,
        resource: &str,
        sql: &str,
        params: &[DbValue],
    ) -> Result<Vec<DbRow>, ScriptError> {
        self.check_capability(resource, ResourceCapability::Db)?;
        let Some(bridge) = self.db_bridge() else {
            return Err(ScriptError::SandboxViolation(
                "database bridge is not available on this host".to_owned(),
            ));
        };
        validate_resource_sql(resource, sql, params.len(), true)
            .map_err(ScriptError::SandboxViolation)?;
        bridge
            .query(resource, sql, params)
            .map_err(|message| ScriptError::Runtime {
                resource: resource.to_owned(),
                message,
            })
    }

    /// Executes a parameterized SQLite statement (`CREATE TABLE`/`INSERT`/`UPDATE`/`DELETE`/`DROP TABLE`)
    /// inside `resource`'s table namespace, returning affected row count.
    fn db_execute(
        &self,
        resource: &str,
        sql: &str,
        params: &[DbValue],
    ) -> Result<u64, ScriptError> {
        self.check_capability(resource, ResourceCapability::Db)?;
        let Some(bridge) = self.db_bridge() else {
            return Err(ScriptError::SandboxViolation(
                "database bridge is not available on this host".to_owned(),
            ));
        };
        validate_resource_sql(resource, sql, params.len(), false)
            .map_err(ScriptError::SandboxViolation)?;
        bridge
            .execute(resource, sql, params)
            .map_err(|message| ScriptError::Runtime {
                resource: resource.to_owned(),
                message,
            })
    }

    /// Emits a structured log message attributed to `resource`.
    fn log(&self, resource: &str, message: &str);
}

/// Language-agnostic script engine interface (implemented by `americasm-script-lua`,
/// ready for future JS / C# / WASM runtimes).
pub trait ScriptRuntime: Send {
    fn language(&self) -> &'static str;

    fn load_resource(
        &mut self,
        res: &ResourceBundle,
        host: &dyn ScriptHostApi,
    ) -> Result<(), ScriptError>;

    fn unload_resource(&mut self, name: &str) -> Result<(), ScriptError>;

    fn dispatch_event(
        &mut self,
        ev: &ScriptEvent,
        host: &dyn ScriptHostApi,
    ) -> Result<(), ScriptError>;

    /// Dispatches `ev` and returns `true` if any handler invoked `CancelEvent()`.
    fn dispatch_event_cancellable(
        &mut self,
        ev: &ScriptEvent,
        host: &dyn ScriptHostApi,
    ) -> Result<bool, ScriptError> {
        self.dispatch_event(ev, host).map(|()| false)
    }

    fn call_export(
        &mut self,
        resource: &str,
        export: &str,
        args: Vec<ScriptValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<ScriptValue, ScriptError>;

    fn tick(&mut self, dt_ms: u32, host: &dyn ScriptHostApi) -> Result<(), ScriptError>;

    fn metrics(&self, resource: &str) -> Option<ResourceMetrics>;
}
