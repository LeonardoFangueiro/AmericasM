//! Sandboxed **Lua 5.4** [`ScriptRuntime`] implementation powered by vendored `mlua`.
//!
//! Features:
//! - Isolated Lua 5.4 VM per resource with strict sandbox (`os.execute`/`io`/`package`/`debug`/`loadfile`/`dofile` stripped).
//! - Hard per-VM memory limit (`16 MiB` default) + `LUA_MASKCOUNT` CPU watchdog (`0.5 ms` warn / `2.0 ms` hard abort).
//! - Generational + bounded incremental GC step per tick (zero stop-the-world hitches).
//! - resource-based API: `RegisterNetEvent`, `AddEventHandler`, `TriggerEvent`, `TriggerServerEvent`,
//!   `TriggerClientEvent`, `exports`, `RegisterCommand`, `RegisterKeyMapping`, `GlobalState`,
//!   `GetStateBag`/`SetStateBag`, `GetPlayersCount`, `GetPlayerCoords`, `GetShopZones`, `OnTick`.
//!
//! Contains **zero** unsafe code.

#![forbid(unsafe_code)]

mod audio_lua;
mod blip_lua;
pub mod cfx_syntax;
pub mod hash_literals;
mod natives_lua;
mod discord_lua;
mod gearbox_lua;
mod cfx_host_lua;
pub use cfx_host_lua::{CFX_HOST_NATIVES, CfxArg, CfxDefault, CfxHost, CfxNativeSpec};
mod ped_audio_lua;
pub use gearbox_lua::{GearboxState, MAX_GEAR_RATIO, VehicleGearboxHost};
pub use natives_lua::{
    EntityHandles, NativeArg, NativeHost, NativeLookup, NativeResult, PromptTextHost,
    calling_resource, pack_args, slot_f32, slots_vector,
};
pub mod controls;
mod controls_lua;
pub mod convert;
mod draw_lua;
pub mod language_tag;
pub mod sandbox;
mod dui_lua;
mod func_ref;
mod settings_tab_lua;
mod world_env_lua;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Poison-tolerant locking: a panic while holding a guard must not make every later call panic.
/// Only for plain-data state (maps/vecs/counters); not used for the Lua VM mutex.
trait LockRecover<T> {
    fn lock_recover(&self) -> std::sync::MutexGuard<'_, T>;
}

impl<T> LockRecover<T> for Mutex<T> {
    fn lock_recover(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

use americasm_proto::{
    BagTarget, BagValue, EventTarget, MAX_ACTION_COORD_ABS, NetEntityId, PlayerId,
    ShopAppearanceRequest, ShopKind, ShopZone,
};
use americasm_resources::{EventDirection, ResourceBundle, TypedEventsManifest};
use americasm_scripting::mysql_compat::{self, MYSQL_SHARED_RESOURCE, MySqlParams, MySqlVerb};
use americasm_scripting::settings_tabs;
use americasm_scripting::{
    AceEngine, AppearancePatch, CONVAR_GAMETYPE, CONVAR_MAPNAME, CapabilitiesManifest,
    CapabilityPolicy, ClientWorldOp, ConVarScope, ConVarStore, DEFAULT_RPC_TIMEOUT_MS, DbBridge,
    DbRow, DbValue, DeferralAction, DeferralKind, DisposalReport, EVENT_NOTIFY, EVENT_RPC_REQUEST,
    EVENT_RPC_RESPONSE, EconomyBridge, EntityOrphanMode, HttpBridge, HudNotice, InMemoryKvpStore,
    KvpBridge, KvpFindHandleTable, KvpValue, LocalPlayerSnapshot, MAX_BLIPS_PER_RESOURCE,
    MAX_DB_CELL_BYTES, MAX_DB_PARAMS, MAX_DB_SQL_LEN, MAX_MARKERS_PER_RESOURCE,
    MAX_RPC_TIMEOUT_MS,
    MAX_WORLD_TEXTS_PER_RESOURCE, NoticeKind, OutboundEvent, PersistentTaskBridge,
    RESERVED_SYSTEM_EVENT_PREFIX, ResourceCapability, ResourceMetrics, RoutingBucketOp, ScriptBlip,
    ScriptError, ScriptEvent, ScriptHostApi, ScriptRuntime, ScriptSide, ScriptValue, ServerWorldOp,
    PlaySoundOpts, HttpResponse, WebSocketBridge, WebSocketEvent, SpawnServerPedOpts, SpawnVehicleOpts, SpawnWorldPropOpts,
    TYPED_EVENT_ENVELOPE_FIELDS_KEY,
    TYPED_EVENT_ENVELOPE_VERSION_KEY, TypedEventRegistry, encode_typed_event_envelope,
    normalize_control_name, parse_schedule_job_request, resource_db_table_prefix,
    validate_convar_key, validate_economy_account_name, validate_resource_sql,
    validate_typed_event_args,
};
use mlua::{Function, Lua, MultiValue, RegistryKey, Table, Thread, Value};
use mlua::thread::ThreadStatus;

use crate::convert::{
    bag_to_lua_value, format_bag_target, lua_to_bag_value, lua_to_script_value, parse_bag_target,
    script_to_lua_value,
};
use crate::sandbox::{LuaSandboxConfig, WatchdogState, WatchdogStrikeWindow, create_sandboxed_vm};

pub use sandbox::{
    DEFAULT_HARD_BUDGET_US, DEFAULT_MEMORY_LIMIT_BYTES, DEFAULT_WARN_BUDGET_US,
    DEFAULT_WATCHDOG_STRIKE_LIMIT, DEFAULT_WATCHDOG_STRIKE_WINDOW_SECS,
    WATCHDOG_INSTRUCTION_INTERVAL,
};

/// Maximum queued events/logs buffered inside a single VM execution turn.
const MAX_PENDING_OPS: usize = 512;

/// WebSocket events handed to resources per tick (the rest wait for the next tick).
const MAX_WEBSOCKET_EVENTS_PER_TICK: usize = 256;

/// Most custom handshake headers a script may pass to `WebSocketConnect`.
const MAX_WEBSOCKET_HEADERS: usize = 16;

/// Callback-form `PerformHttpRequest` calls one resource may have waiting for an answer.
const MAX_PENDING_HTTP_CALLBACKS: usize = 32;

/// Internal event that carries a finished HTTP answer to the resource that asked for it.
const EVENT_HTTP_RESPONSE: &str = "__am:http_response";

/// Lua registry table holding a resource's waiting `PerformHttpRequest` callbacks by id.
const HTTP_CALLBACKS_REGISTRY: &str = "__am_http_callbacks";

/// Maximum events queued in one VM execution turn while at least one of them goes over the
/// network: to clients (server VM) or to the server (client VM). A resource that splits a large
/// value into parts sends one event per part (a 1 MiB value is about 1,500 parts), and the
/// sending transport paces them instead of sending them in one burst.
const MAX_PENDING_CLIENT_EVENTS: usize = 8192;

/// Hard cap on concurrent cooperative threads (`CreateThread` + pending `SetTimeout`) per resource VM.
pub const MAX_THREADS_PER_VM: usize = 64;

/// Hard cap on `OnTick` callback registrations per resource VM (`SEC-04`).
pub const MAX_TICK_HANDLERS_PER_VM: usize = 8;

/// Hard cap on `AddEventHandler` / `RegisterNetEvent` handler registrations per resource VM (`SEC-04`).
pub const MAX_EVENT_HANDLERS_PER_VM: usize = 128;

/// Hard recursion guard on cross-resource and self-export call nesting depth.
pub const MAX_EXPORT_CALL_DEPTH: usize = 8;

/// Hard cap on `RegisterServerCallback` endpoints per server resource VM.
pub const MAX_SERVER_CALLBACKS_PER_VM: usize = 64;

/// Hard cap on `RegisterNUICallback` endpoints per client resource VM.
pub const MAX_NUI_CALLBACKS_PER_VM: usize = 64;

/// Hard cap on pending client RPC requests (callback + coroutine await) per resource VM.
pub const MAX_PENDING_RPC_PER_VM: usize = 32;

/// Hard cap on `AddStateBagChangeHandler` listeners per resource VM.
pub const MAX_STATE_BAG_WATCHERS_PER_VM: usize = 64;

/// Hard cap on synchronous `DbQuery` / `DbExecute` calls per resource per execution turn (`SEC-03`).
pub const MAX_DB_CALLS_PER_TURN: usize = 8;

/// Generous startup DB call allowance during `load_resource` (schema init + preload).
const MAX_DB_CALLS_ON_LOAD: usize = 64;

/// Charges one call against the per-turn DB call budget (`MAX_DB_CALLS_PER_TURN`, or
/// `MAX_DB_CALLS_ON_LOAD` while loading). Natives whose blocking time is credited to the
/// watchdog as I/O must be capped like this, or a loop of them would stall the tick unseen.
fn take_db_call(regs: &Mutex<LocalReg>) -> mlua::Result<()> {
    let mut r = regs.lock_recover();
    if r.db_calls_remaining == 0 {
        return Err(mlua::Error::RuntimeError(format!(
            "maximum DB calls per tick ({MAX_DB_CALLS_PER_TURN}) exceeded"
        )));
    }
    r.db_calls_remaining -= 1;
    Ok(())
}

/// Maximum sleep/timeout duration accepted by `Wait(ms)` and `SetTimeout(ms, fn)` (24 hours).
const MAX_WAIT_MS: u64 = 86_400_000;

/// Internal yield sentinel emitted by the `Wait(ms)` Lua shim.
const WAIT_SENTINEL: &str = "__cta_wait__";

/// Internal yield sentinel emitted by the `AwaitServerCallback(name, timeoutMs, ...)` Lua shim.
const RPC_AWAIT_SENTINEL: &str = "__am_rpc_await__";

/// Lua shim for `AwaitServerCallback(name, timeoutMs, ...)` capturing genuine `coroutine.yield`
/// and the hidden native starter closure as upvalues.
const RPC_AWAIT_SHIM_LUA: &str = r#"
local _yield = coroutine.yield
local _running = coroutine.running
local _error = error
local _start = ...
return function(name, timeoutMs, ...)
    local _, is_main = _running()
    if is_main then
        _error("AwaitServerCallback() can only be called inside CreateThread / SetTimeout", 2)
    end
    local req_id, eff_timeout = _start(name, timeoutMs, ...)
    return _yield("__am_rpc_await__", req_id, eff_timeout)
end
"#;

/// Lua shim for `Wait(ms)` capturing genuine `coroutine.yield` & `coroutine.running` as upvalues.
const WAIT_SHIM_LUA: &str = r#"
local _yield = coroutine.yield
local _running = coroutine.running
local _tonumber = tonumber
local _floor = math.floor
local _error = error
return function(ms)
    local _, is_main = _running()
    if is_main then
        _error("Wait() can only be called inside CreateThread / SetTimeout", 2)
    end
    local n = _tonumber(ms) or 0
    if n ~= n or n < 0 then
        n = 0
    elseif n > 86400000 then
        n = 86400000
    end
    _yield("__cta_wait__", _floor(n))
end
"#;

/// Rolling telemetry window size (64 ticks per `performance design guidelines` §3.3).
const METRICS_WINDOW: usize = 64;
/// A single script call this long is a hitch the server console names (`resource X took N ms`).
const HITCH_LOG_US: u64 = 50_000;
/// At most one hitch line per resource in this window.
const HITCH_LOG_INTERVAL: Duration = Duration::from_secs(30);
const METRICS_MASK: usize = METRICS_WINDOW - 1;
const _: () = assert!(METRICS_WINDOW.is_power_of_two());

/// Minimum memory growth (bytes) that triggers an immediate incremental GC step on tick.
const GC_MEM_GROWTH_THRESHOLD: usize = 4_096;

/// Maximum ticks between periodic incremental GC steps even when memory is flat.
const GC_MAX_IDLE_TICKS: u32 = 8;

/// Generous startup budget (50 ms) for initial chunk load while still aborting infinite loops!
const LOAD_BUDGET_MULTIPLIER: u64 = 10;

enum BlipOp {
    Add {
        id: u32,
        resource: Arc<str>,
        pos: [f32; 3],
        label: String,
        sprite: u32,
        color: u32,
    },
    Remove {
        resource: Arc<str>,
        id: u32,
    },
    /// The blip as the setters left it (`blip_lua`).
    Put(ScriptBlip),
}

enum MarkerOp {
    Add {
        id: u32,
        resource: Arc<str>,
        kind: u8,
        pos: [f32; 3],
        scale: [f32; 3],
        color: [u8; 4],
        draw_dist: f32,
    },
    Remove {
        resource: Arc<str>,
        id: u32,
    },
}

enum WorldTextOp {
    Add {
        id: u32,
        resource: Arc<str>,
        pos: [f32; 3],
        text: String,
        max_dist: f32,
    },
    Remove {
        resource: Arc<str>,
        id: u32,
    },
}

enum AceOp {
    AddAce {
        resource: Arc<str>,
        principal: String,
        object: String,
        allow: bool,
    },
    RemoveAce {
        resource: Arc<str>,
        principal: String,
        object: String,
    },
    AddPrincipal {
        resource: Arc<str>,
        child: String,
        parent: String,
    },
    RemovePrincipal {
        resource: Arc<str>,
        child: String,
        parent: String,
    },
}

enum BagWatcherOp {
    Add { resource: Arc<str>, id: u64 },
    Remove { resource: Arc<str>, id: u64 },
}

/// RAII guard enforcing `MAX_EXPORT_CALL_DEPTH` across nested same-VM and cross-VM export calls.
struct ExportDepthGuard {
    counter: Arc<AtomicUsize>,
}

impl ExportDepthGuard {
    fn enter(counter: &Arc<AtomicUsize>) -> mlua::Result<Self> {
        let prev = counter.fetch_add(1, Ordering::AcqRel);
        if prev >= MAX_EXPORT_CALL_DEPTH {
            counter.fetch_sub(1, Ordering::AcqRel);
            return Err(mlua::Error::RuntimeError(format!(
                "maximum cross-resource export call depth ({MAX_EXPORT_CALL_DEPTH}) exceeded"
            )));
        }
        Ok(Self {
            counter: Arc::clone(counter),
        })
    }
}

impl Drop for ExportDepthGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Host probe for the topmost ground surface at `(x, y)` (client `GetGroundZAt`), called on the
/// thread that runs the VM.
pub type GroundProbe = Arc<dyn Fn(f32, f32) -> Option<f32> + Send + Sync>;

/// One running screen effect, as client `GetScreenEffects` lists it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenEffectInfo {
    pub hash: u32,
    pub group: u32,
    pub strength: f32,
    pub stopping: bool,
}

/// Host access to the game's full-screen effects (client `GetScreenEffects`,
/// `StopScreenEffect`, `SetGameDeathScreenEnabled`), called on the thread that runs the VM.
pub trait ScreenEffectHost: Send + Sync {
    /// The effects running now; `None` when the game's list cannot be read.
    fn running(&self) -> Option<Vec<ScreenEffectInfo>>;
    /// Stops the running effects with `hash` (in `group` only, when given); how many it stopped.
    fn stop(&self, hash: u32, group: Option<u32>) -> usize;
    /// Whether the game's own death look (red filter) may play.
    fn set_death_look_wanted(&self, wanted: bool);
}

/// The player state bag key `SetPlayerSeatbelt` writes (a client may write its own `player:custom:*`).
const SEATBELT_BAG_KEY: &str = "player:custom:seatbelt";

/// A resource may inspect only its own accepted spawns. Motion ownership
/// can migrate independently and never implies seat occupancy.
struct ScriptVehicle {
    resource: Arc<str>,
    bucket: u32,
    pos: [f32; 3],
    seats: Vec<(i8, PlayerId)>,
}

/// Server side: a `ServerPed`'s health as `GetPedHealth` / `IsPedDead` read it.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptServerPed {
    pub resource: Arc<str>,
    pub health: f32,
    pub max_health: f32,
    pub dead: bool,
    pub invincible: bool,
}

/// Server side: game volume and mute last set for a player (`GetPlayerGameVolume`).
#[derive(Clone, Copy, Debug, PartialEq)]
struct PlayerAudioView {
    volume: f32,
    muted: bool,
}

struct BridgeState {
    // Snapshot of host state refreshed before every VM entry:
    player_count: usize,
    player_positions: HashMap<PlayerId, [f32; 3]>,
    player_identifiers: HashMap<PlayerId, String>,
    player_federated_identities: HashMap<PlayerId, Vec<String>>,
    player_headings: HashMap<PlayerId, f32>,
    player_healths: HashMap<PlayerId, f32>,
    /// Client side: the local player's armor `0..=100`, `None` without worn armor
    /// (`GetPlayerArmour`).
    local_armour: Option<f32>,
    player_in_vehicle: HashSet<PlayerId>,
    /// Server side: the cars the server knows, with the players' seats (`GetVehicleState`,
    /// `GetPlayerVehicle`, `GetKnownVehicles`). Clients read their snapshot's list instead.
    world_vehicles: Vec<americasm_scripting::ScriptVehicle>,
    player_buckets: HashMap<PlayerId, u32>,
    /// Current owner of each server-tracked entity (net ID -> player), for `NetworkGetEntityOwner`.
    entity_owners: HashMap<u32, PlayerId>,
    spawned_vehicles: HashMap<NetEntityId, ScriptVehicle>,
    seat_revisions: HashMap<Arc<str>, u64>,
    /// Server side: health of every `ServerPed`, refreshed each tick and on `SetPed*` calls.
    server_peds: HashMap<NetEntityId, ScriptServerPed>,
    /// Server side: game volume and mute set by scripts, per connected player.
    player_audio: HashMap<PlayerId, PlayerAudioView>,
    /// Server side: next `PlayPlayerSound` handle (shared by every resource, never `0`).
    next_sound_id: u32,
    local_player: Option<LocalPlayerSnapshot>,
    /// The server's world clock and weather (server side).
    world_env: Option<americasm_scripting::WorldEnvView>,
    shop_zones: Arc<[ShopZone]>,
    shop_zones_version: Option<u64>,
    bag_cache: BTreeMap<BagTarget, HashMap<String, (BagValue, bool)>>,
    /// Source `StateBagStore::mutation_epoch()` matching `bag_cache`, or `None` once Lua writes
    /// to `bag_cache` or an un-epoched sync replaces it.
    bag_cache_epoch: Option<u64>,
    /// Number of full `bag_cache` rebuilds executed (diagnostic/test counter for `SYNC-QA-02`).
    bag_cache_rebuilds: u64,
    convars: ConVarStore,
    blips: BTreeMap<u32, Arc<str>>,
    next_blip_id: u32,
    /// Each blip as scripts set it, for the setters and getters (`blip_lua`).
    blip_looks: BTreeMap<u32, ScriptBlip>,
    world_markers: BTreeMap<u32, Arc<str>>,
    next_marker_id: u32,
    world_texts: BTreeMap<u32, Arc<str>>,
    next_world_text_id: u32,
    pressed_controls: BTreeSet<String>,
    control_input_suppressed: bool,
    next_entity_id: u32,
    db_bridge: Option<Arc<dyn DbBridge>>,
    http_bridge: Option<Arc<dyn HttpBridge>>,
    net_event_limiter: Option<Arc<americasm_scripting::NetEventLimiter>>,
    websocket_bridge: Option<Arc<dyn WebSocketBridge>>,
    /// Finished callback-form `PerformHttpRequest` answers, filled off the tick thread.
    http_results: Arc<Mutex<VecDeque<(Arc<str>, u64, HttpResponse)>>>,
    economy_bridge: Option<Arc<dyn EconomyBridge>>,
    persistent_task_bridge: Option<Arc<dyn PersistentTaskBridge>>,
    presentation_bridge: Option<Arc<dyn americasm_scripting::PresentationBridge>>,
    player_block_query: Option<Arc<dyn americasm_scripting::PlayerBlockQueryBridge>>,
    instance_env_ops: Vec<(Arc<str>, americasm_scripting::instance_world_api::InstanceEnvOp)>,
    instance_var_ops: Vec<(Arc<str>, americasm_scripting::instance_world_api::InstanceVarOp)>,
    instance_vars_cache: BTreeMap<(u32, String), BagValue>,
    kvp_bridge: Arc<dyn KvpBridge>,
    ground_probe: Option<GroundProbe>,
    /// The player's normalized language tag for client `GetPlayerLanguage()`, once the host read it.
    player_language: Option<String>,
    screen_effects: Option<Arc<dyn ScreenEffectHost>>,
    gearbox: Option<Arc<dyn VehicleGearboxHost>>,
    cfx_host: Option<Arc<dyn CfxHost>>,
    native_host: Option<NativeHost>,
    prompt_text_host: Option<PromptTextHost>,
    native_lookup: Option<NativeLookup>,
    native_count: usize,
    entity_handles: EntityHandles,
    kvp_find_handles: KvpFindHandleTable,
    ace_engine: Arc<Mutex<AceEngine>>,
    capability_policy: CapabilityPolicy,
    resource_caps: HashMap<String, (u32, CapabilitiesManifest)>,
    next_rpc_req_id: u32,
    next_watcher_id: u64,
    event_canceled: bool,

    // Outbound queues flushed back into `host: &dyn ScriptHostApi` after VM exit:
    outbound_events: Vec<OutboundEvent>,
    /// Events refused by [`Self::queue_event`] since the last flush, with the first one's
    /// resource and name, reported once by [`Self::flush_to_host`].
    dropped_events: usize,
    first_dropped_event: Option<(String, String)>,
    bag_writes: Vec<(Arc<str>, BagTarget, String, BagValue, bool)>,
    /// `SetPlayerStatePrivate` calls: `(resource, player, key, private)`.
    private_state_ops: Vec<(Arc<str>, PlayerId, String, bool)>,
    pending_bag_changes: Vec<(BagTarget, String, BagValue, bool)>,
    convar_writes: Vec<(Arc<str>, String, String, ConVarScope)>,
    commands: Vec<(Arc<str>, String, bool)>,
    key_mappings: Vec<(Arc<str>, String, String, String, String)>,
    /// Client resources' settings tabs, by (resource, tab id), with the values they hold now.
    settings_tabs: BTreeMap<(Arc<str>, String), settings_tabs::Tab>,
    settings_tab_ops: Vec<(Arc<str>, settings_tabs::TabOp)>,
    blip_ops: Vec<BlipOp>,
    marker_ops: Vec<MarkerOp>,
    world_text_ops: Vec<WorldTextOp>,
    client_world_ops: Vec<(Arc<str>, ClientWorldOp)>,
    hud_notices: Vec<(Arc<str>, HudNotice, bool)>,
    routing_bucket_ops: Vec<(Arc<str>, RoutingBucketOp)>,
    world_ops: Vec<(Arc<str>, ServerWorldOp)>,
    /// Client scripts' DUI changes (`CreateDui` and friends), see [`dui_lua`].
    dui_ops: Vec<(Arc<str>, americasm_scripting::DuiOp)>,
    deferral_actions: Vec<DeferralAction>,
    ace_ops: Vec<AceOp>,
    server_callback_regs: Vec<(Arc<str>, String)>,
    nui_callback_regs: Vec<(Arc<str>, String)>,
    nui_messages: Vec<(Arc<str>, String)>,
    loading_screen_ops: Vec<(Arc<str>, americasm_scripting::LoadingScreenOp)>,
    nui_focus_holders: Vec<Arc<str>>,
    nui_focus_ops: Vec<(Arc<str>, bool, bool)>,
    nui_keep_input_ops: Vec<(Arc<str>, bool)>,
    /// `SetNuiZindex` calls waiting for the flush.
    nui_zindex_ops: Vec<(Arc<str>, u32)>,
    /// The last `SetNuiFocusKeepInput` of each resource (for `IsNuiFocusKeepingInput`).
    nui_keep_input: HashMap<Arc<str>, bool>,
    bag_watcher_ops: Vec<BagWatcherOp>,
    logs: Vec<(Arc<str>, String)>,
}

impl Default for BridgeState {
    fn default() -> Self {
        Self {
            player_count: 0,
            player_positions: HashMap::new(),
            player_identifiers: HashMap::new(),
            player_federated_identities: HashMap::new(),
            player_headings: HashMap::new(),
            player_healths: HashMap::new(),
            local_armour: None,
            player_in_vehicle: HashSet::new(),
            world_vehicles: Vec::new(),
            player_buckets: HashMap::new(),
            entity_owners: HashMap::new(),
            spawned_vehicles: HashMap::new(),
            seat_revisions: HashMap::new(),
            server_peds: HashMap::new(),
            player_audio: HashMap::new(),
            next_sound_id: 1,
            local_player: None,
            world_env: None,
            shop_zones: Arc::from([]),
            shop_zones_version: None,
            bag_cache: BTreeMap::new(),
            bag_cache_epoch: None,
            bag_cache_rebuilds: 0,
            convars: ConVarStore::new(),
            blips: BTreeMap::new(),
            next_blip_id: 1,
            blip_looks: BTreeMap::new(),
            world_markers: BTreeMap::new(),
            next_marker_id: 1,
            world_texts: BTreeMap::new(),
            next_world_text_id: 1,
            pressed_controls: BTreeSet::new(),
            control_input_suppressed: false,
            next_entity_id: 1,
            db_bridge: None,
            http_bridge: None,
            net_event_limiter: None,
            websocket_bridge: None,
            http_results: Arc::new(Mutex::new(VecDeque::new())),
            economy_bridge: None,
            persistent_task_bridge: None,
            presentation_bridge: None,
            player_block_query: None,
            instance_env_ops: Vec::new(),
            instance_var_ops: Vec::new(),
            instance_vars_cache: BTreeMap::new(),
            kvp_bridge: Arc::new(InMemoryKvpStore::default()),
            ground_probe: None,
            player_language: None,
            screen_effects: None,
            gearbox: None,
            cfx_host: None,
            native_host: None,
            prompt_text_host: None,
            native_lookup: None,
            native_count: 0,
            entity_handles: EntityHandles::default(),
            kvp_find_handles: KvpFindHandleTable::new(),
            ace_engine: Arc::new(Mutex::new(AceEngine::new())),
            capability_policy: CapabilityPolicy::default(),
            resource_caps: HashMap::new(),
            next_rpc_req_id: 1,
            next_watcher_id: 1,
            event_canceled: false,
            outbound_events: Vec::new(),
            dropped_events: 0,
            first_dropped_event: None,
            bag_writes: Vec::new(),
            private_state_ops: Vec::new(),
            pending_bag_changes: Vec::new(),
            convar_writes: Vec::new(),
            commands: Vec::new(),
            key_mappings: Vec::new(),
            settings_tabs: BTreeMap::new(),
            settings_tab_ops: Vec::new(),
            blip_ops: Vec::new(),
            marker_ops: Vec::new(),
            world_text_ops: Vec::new(),
            client_world_ops: Vec::new(),
            hud_notices: Vec::new(),
            routing_bucket_ops: Vec::new(),
            world_ops: Vec::new(),
            dui_ops: Vec::new(),
            deferral_actions: Vec::new(),
            ace_ops: Vec::new(),
            server_callback_regs: Vec::new(),
            nui_callback_regs: Vec::new(),
            nui_messages: Vec::new(),
            loading_screen_ops: Vec::new(),
            nui_focus_holders: Vec::new(),
            nui_focus_ops: Vec::new(),
            nui_keep_input_ops: Vec::new(),
            nui_zindex_ops: Vec::new(),
            nui_keep_input: HashMap::new(),
            bag_watcher_ops: Vec::new(),
            logs: Vec::new(),
        }
    }
}

impl BridgeState {
    /// The cars scripts see: the client snapshot's on a client, the server's own on the server.
    fn script_vehicles(&self) -> &[americasm_scripting::ScriptVehicle] {
        match &self.local_player {
            Some(local) => &local.vehicles,
            None => &self.world_vehicles,
        }
    }

    fn check_capability(&self, resource: &str, cap: ResourceCapability) -> mlua::Result<()> {
        let Some(&(api_version, caps)) = self.resource_caps.get(resource) else {
            return Ok(());
        };
        self.capability_policy
            .check(resource, api_version, &caps, cap)
            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))
    }

    /// True when `owner` opted in to other resources reading its KVP (`kvp_shared`).
    fn kvp_shared(&self, owner: &str) -> bool {
        self.resource_caps
            .get(owner)
            .is_some_and(|(_, caps)| caps.kvp_shared)
    }

    fn alloc_rpc_req_id(&mut self) -> u32 {
        let id = self.next_rpc_req_id.max(1);
        self.next_rpc_req_id = id.wrapping_add(1).max(1);
        id
    }

    fn alloc_watcher_id(&mut self) -> u64 {
        let id = self.next_watcher_id.max(1);
        self.next_watcher_id = id.wrapping_add(1).max(1);
        id
    }

    fn record_bag_change(&mut self, target: BagTarget, key: &str, val: BagValue, rep: bool) {
        if key.starts_with("__cta_lp_") {
            return;
        }
        if let Some(existing) = self
            .pending_bag_changes
            .iter_mut()
            .find(|(t, k, _, _)| *t == target && k == key)
        {
            existing.2 = val;
            existing.3 = rep;
        } else if self.pending_bag_changes.len() < MAX_PENDING_OPS {
            self.pending_bag_changes
                .push((target, key.to_owned(), val, rep));
        }
    }

    fn sync_from_host(&mut self, host: &dyn ScriptHostApi) {
        self.nui_focus_holders = host.nui_focus_holders();
        self.player_count = host.player_count();
        self.capability_policy = host.capability_policy();
        if let Some(ace) = host.ace_engine() {
            self.ace_engine = ace;
        }
        self.local_player = host.local_player_snapshot();
        self.world_env = host.world_env();
        if let Some(local) = &self.local_player
            && local.player_id.is_valid()
        {
            self.player_positions.insert(local.player_id, local.pos);
            self.player_headings.insert(local.player_id, local.heading);
            self.player_healths.insert(local.player_id, local.health);
            if local.in_vehicle {
                self.player_in_vehicle.insert(local.player_id);
            } else {
                self.player_in_vehicle.remove(&local.player_id);
            }
        }
        match host.shop_zones_version() {
            Some(ver) if self.shop_zones_version == Some(ver) => {}
            Some(ver) => {
                self.shop_zones = Arc::from(host.shop_zones());
                self.shop_zones_version = Some(ver);
            }
            None => {
                self.shop_zones = Arc::from(host.shop_zones());
                self.shop_zones_version = None;
            }
        }
        if let Some(db) = host.db_bridge() {
            self.db_bridge = Some(db);
        }
        if let Some(kvp) = host.kvp_bridge() {
            self.kvp_bridge = kvp;
        }
        if let Some(http) = host.http_bridge() {
            self.http_bridge = Some(http);
        }
        if let Some(limiter) = host.net_event_limiter() {
            self.net_event_limiter = Some(limiter);
        }
        if let Some(econ) = host.economy_bridge() {
            self.economy_bridge = Some(econ);
        }
        if let Some(tasks) = host.persistent_task_bridge() {
            self.persistent_task_bridge = Some(tasks);
        }
        if let Some(pres) = host.presentation_bridge() {
            self.presentation_bridge = Some(pres);
        }
        if let Some(pb) = host.player_block_query() {
            self.player_block_query = Some(pb);
        }
        self.next_blip_id = self.next_blip_id.max(host.next_blip_id_hint().max(1));
        self.next_marker_id = self
            .next_marker_id
            .max(host.next_world_marker_id_hint().max(1));
        self.next_world_text_id = self
            .next_world_text_id
            .max(host.next_world_text_id_hint().max(1));
        self.next_entity_id = self.next_entity_id.max(host.next_entity_id_hint().max(1));
        let host_bag_epoch = host.synced_state_bags_epoch();
        let bag_cache_fresh =
            host_bag_epoch.is_some() && self.bag_cache_epoch == host_bag_epoch;
        if !bag_cache_fresh
            && let Some(snapshot) = host.synced_state_bags_snapshot()
        {
            LuaScriptRuntime::apply_host_cache_full(self, snapshot);
            self.bag_cache_epoch = host_bag_epoch;
        }
        for (key, val, scope) in host.convars_scoped_snapshot() {
            let _ = self.convars.set_scoped(&key, &val, scope);
        }
        let ids = host.player_identifiers_snapshot();
        if !ids.is_empty() {
            self.player_identifiers.clear();
            for (pid, cta_id) in ids {
                self.player_identifiers.insert(pid, cta_id);
            }
        }
    }

    fn write_convar(
        &mut self,
        res: &Arc<str>,
        name: &str,
        value: &str,
        scope: ConVarScope,
    ) -> Result<(), ScriptError> {
        let norm_key = validate_convar_key(name)?;
        self.convars.set_scoped(&norm_key, value, scope)?;
        if let Some(existing) = self
            .convar_writes
            .iter_mut()
            .find(|(_, k, _, _)| *k == norm_key)
        {
            existing.0 = Arc::clone(res);
            existing.2 = value.to_owned();
            existing.3 = scope;
        } else {
            self.convar_writes
                .push((Arc::clone(res), norm_key, value.to_owned(), scope));
        }
        Ok(())
    }

    #[inline]
    fn get_bag(&self, target: BagTarget, key: &str) -> Option<&BagValue> {
        self.bag_cache
            .get(&target)
            .and_then(|m| m.get(key))
            .map(|(v, _)| v)
    }

    /// Keys this VM's state bag cache holds for `target`, sorted.
    fn bag_keys(&self, target: BagTarget) -> Vec<String> {
        let mut keys: Vec<String> = self
            .bag_cache
            .get(&target)
            .map(|m| m.keys().map(|k| k.to_string()).collect())
            .unwrap_or_default();
        keys.sort();
        keys
    }

    /// Writes a State Bag entry with zero-allocation equality dedup & in-place per-tick coalescing.
    fn write_bag(
        &mut self,
        res: &Arc<str>,
        target: BagTarget,
        key: &str,
        val: BagValue,
        rep: bool,
    ) {
        if matches!(val, BagValue::Null) {
            let existed = self
                .bag_cache
                .get_mut(&target)
                .is_some_and(|map| map.remove(key).is_some());
            if let Some(map) = self.bag_cache.get(&target)
                && map.is_empty()
            {
                self.bag_cache.remove(&target);
            }
            let pending_idx = self
                .bag_writes
                .iter()
                .position(|(_, t, k, _, _)| *t == target && k == key);
            if let Some(idx) = pending_idx {
                self.bag_writes[idx].0 = Arc::clone(res);
                self.bag_writes[idx].3 = BagValue::Null;
                self.bag_writes[idx].4 = rep;
            } else if existed {
                self.bag_writes.push((
                    Arc::clone(res),
                    target,
                    key.to_owned(),
                    BagValue::Null,
                    rep,
                ));
            }
            if existed {
                self.bag_cache_epoch = None;
                self.record_bag_change(target, key, BagValue::Null, rep);
            }
            return;
        }

        let mut value_changed = true;
        if let Some(map) = self.bag_cache.get_mut(&target)
            && let Some(cached) = map.get_mut(key)
        {
            if cached.0 == val && cached.1 == rep {
                // Value and replication flag are unchanged -> pure no-op, 0 allocs!
                return;
            }
            value_changed = cached.0 != val;
            cached.0 = val.clone();
            cached.1 = rep;
        } else {
            self.bag_cache
                .entry(target)
                .or_default()
                .insert(key.to_owned(), (val.clone(), rep));
        }

        self.bag_cache_epoch = None;
        if value_changed {
            self.record_bag_change(target, key, val.clone(), rep);
        }

        // Coalesce repeated writes to the same `(target, key)` within a single tick in place!
        if let Some(existing) = self
            .bag_writes
            .iter_mut()
            .find(|(_, t, k, _, _)| *t == target && k == key)
        {
            existing.0 = Arc::clone(res);
            existing.3 = val;
            existing.4 = rep;
        } else {
            self.bag_writes
                .push((Arc::clone(res), target, key.to_owned(), val, rep));
        }
    }

    /// Queues an event for the host. Past the per-turn limit the event is dropped and counted,
    /// and [`Self::flush_to_host`] logs a warning: a script that sends too much in one call must
    /// not lose events without a trace. Returns whether the event was queued.
    fn queue_event(&mut self, ev: OutboundEvent) -> bool {
        // In a client VM, `Server` events are `TriggerServerEvent` and friends: network events.
        let limit = if matches!(
            ev,
            OutboundEvent::Client { .. } | OutboundEvent::Server { .. }
        ) {
            MAX_PENDING_CLIENT_EVENTS
        } else {
            MAX_PENDING_OPS
        };
        if self.outbound_events.len() < limit {
            self.outbound_events.push(ev);
            return true;
        }
        self.dropped_events += 1;
        if self.first_dropped_event.is_none() {
            let (OutboundEvent::Server { resource, name, .. }
            | OutboundEvent::Client { resource, name, .. }
            | OutboundEvent::Local { resource, name, .. }) = ev;
            self.first_dropped_event = Some((resource, name));
        }
        false
    }

    fn flush_to_host(&mut self, host: &dyn ScriptHostApi) -> Result<(), ScriptError> {
        if self.dropped_events > 0 {
            let (resource, event) = self.first_dropped_event.take().unwrap_or_default();
            tracing::warn!(
                %resource,
                %event,
                dropped = self.dropped_events,
                queued = self.outbound_events.len(),
                "dropped script events: one script call queued more events than the per-call limit"
            );
            self.dropped_events = 0;
        }
        if self.logs.is_empty()
            && self.commands.is_empty()
            && self.key_mappings.is_empty()
            && self.settings_tab_ops.is_empty()
            && self.bag_writes.is_empty()
            && self.private_state_ops.is_empty()
            && self.convar_writes.is_empty()
            && self.blip_ops.is_empty()
            && self.marker_ops.is_empty()
            && self.world_text_ops.is_empty()
            && self.client_world_ops.is_empty()
            && self.hud_notices.is_empty()
            && self.routing_bucket_ops.is_empty()
            && self.instance_env_ops.is_empty()
            && self.instance_var_ops.is_empty()
            && self.dui_ops.is_empty()
            && self.world_ops.is_empty()
            && self.deferral_actions.is_empty()
            && self.ace_ops.is_empty()
            && self.server_callback_regs.is_empty()
            && self.nui_callback_regs.is_empty()
            && self.nui_messages.is_empty()
            && self.loading_screen_ops.is_empty()
            && self.nui_focus_ops.is_empty()
            && self.nui_keep_input_ops.is_empty()
            && self.nui_zindex_ops.is_empty()
            && self.bag_watcher_ops.is_empty()
            && self.outbound_events.is_empty()
        {
            return Ok(());
        }
        for (res, msg) in self.logs.drain(..) {
            host.log(&res, &msg);
        }
        for (res, name, restricted) in self.commands.drain(..) {
            host.register_command(&res, &name, restricted)?;
        }
        for (res, cmd, desc, mapper, key) in self.key_mappings.drain(..) {
            host.register_key_mapping(&res, &cmd, &desc, &mapper, &key)?;
        }
        for (res, op) in self.settings_tab_ops.drain(..) {
            host.settings_tab_op(&res, op)?;
        }
        for (res, player_id, key, private) in self.private_state_ops.drain(..) {
            host.set_player_state_private(&res, player_id, &key, private)?;
        }
        for (res, target, key, val, rep) in self.bag_writes.drain(..) {
            host.set_state_bag(&res, target, &key, val, rep)?;
        }
        for (res, key, val, scope) in self.convar_writes.drain(..) {
            host.set_convar_scoped(&res, &key, &val, scope)?;
        }
        for op in self.blip_ops.drain(..) {
            match op {
                BlipOp::Add {
                    id,
                    resource,
                    pos,
                    label,
                    sprite,
                    color,
                } => {
                    let _ = host.add_blip_for_coord_styled_with_id(
                        &resource, id, pos, &label, sprite, color,
                    )?;
                }
                BlipOp::Remove { resource, id } => {
                    let _ = host.remove_blip(&resource, id);
                }
                BlipOp::Put(blip) => {
                    let _ = host.put_blip(blip);
                }
            }
        }
        for op in self.marker_ops.drain(..) {
            match op {
                MarkerOp::Add {
                    id,
                    resource,
                    kind,
                    pos,
                    scale,
                    color,
                    draw_dist,
                } => {
                    let _ = host.register_world_marker_with_id(
                        &resource, id, kind, pos, scale, color, draw_dist,
                    )?;
                }
                MarkerOp::Remove { resource, id } => {
                    let _ = host.remove_world_marker(&resource, id);
                }
            }
        }
        for op in self.world_text_ops.drain(..) {
            match op {
                WorldTextOp::Add {
                    id,
                    resource,
                    pos,
                    text,
                    max_dist,
                } => {
                    let _ =
                        host.register_world_text_with_id(&resource, id, pos, &text, max_dist)?;
                }
                WorldTextOp::Remove { resource, id } => {
                    let _ = host.remove_world_text(&resource, id);
                }
            }
        }
        for (res, op) in self.client_world_ops.drain(..) {
            match op {
                ClientWorldOp::PlayTaskAnim(anim) => {
                    let _ = host.play_task_anim(&res, anim)?;
                }
                ClientWorldOp::PlayEmote {
                    dict_hash,
                    clip_hash,
                    flags,
                    prop_model,
                } => {
                    let _ = host.play_emote(&res, dict_hash, clip_hash, flags, prop_model)?;
                }
                ClientWorldOp::StopEmote => {
                    let _ = host.stop_emote(&res)?;
                }
                ClientWorldOp::SubmitShopAppearance(req) => {
                    let _ = host.submit_shop_appearance(&res, req)?;
                }
                ClientWorldOp::SelectWeapon { item } => {
                    let _ = host.select_weapon(&res, item)?;
                }
                ClientWorldOp::SetArmour { value } => {
                    let _ = host.set_armour(&res, value)?;
                }
                ClientWorldOp::DiscordPresence(op) => {
                    host.set_discord_presence(&res, op)?;
                }
                ClientWorldOp::AudioStream { op, .. } => {
                    host.audio_stream(&res, op)?;
                }
            }
        }
        for (res, notice, is_help) in self.hud_notices.drain(..) {
            if is_help {
                host.show_help_text(&res, &notice.body)?;
            } else if notice.title.is_empty()
                && notice.kind == NoticeKind::Info
                && notice.duration_ms == americasm_scripting::notice::DEFAULT_NOTICE_MS
            {
                host.show_notification(&res, &notice.body)?;
            } else {
                host.show_notice(&res, &notice)?;
            }
        }
        for (res, op) in self.dui_ops.drain(..) {
            host.dui_op(&res, op);
        }
        for (res, op) in self.routing_bucket_ops.drain(..) {
            match op {
                RoutingBucketOp::Player(pid, bucket) => {
                    host.set_player_routing_bucket(&res, pid, bucket)?;
                }
                RoutingBucketOp::Entity(nid, bucket) => {
                    host.set_entity_routing_bucket(&res, nid, bucket)?;
                }
            }
        }
        for (res, op) in self.instance_env_ops.drain(..) {
            let _ = host.push_instance_env_op(&res, op)?;
        }
        for (res, op) in self.instance_var_ops.drain(..) {
            let _ = host.push_instance_var_op(&res, op)?;
        }
        for (res, op) in self.world_ops.drain(..) {
            match op {
                ServerWorldOp::RevivePlayer { target_id, health } => {
                    let _ = host.revive_player(&res, target_id, health)?;
                }
                ServerWorldOp::TeleportPlayer {
                    target_id,
                    pos,
                    heading,
                } => {
                    let _ = host.teleport_player(&res, target_id, pos, heading)?;
                }
                ServerWorldOp::DropPlayer { target_id, reason } => {
                    let _ = host.drop_player(&res, target_id, &reason)?;
                }
                ServerWorldOp::BanPlayer { target_id, reason } => {
                    let _ = host.ban_player(&res, target_id, &reason)?;
                }
                ServerWorldOp::SetPlayerHealth { target_id, health } => {
                    let _ = host.set_player_health(&res, target_id, health)?;
                }
                ServerWorldOp::SetWorldEnv(patch) => {
                    let _ = host.set_world_env(&res, patch)?;
                }
                ServerWorldOp::GivePlayerWeapon {
                    target_id,
                    weapon_hash,
                    ammo,
                } => {
                    let _ = host.give_player_weapon(&res, target_id, weapon_hash, ammo)?;
                }
                ServerWorldOp::RemovePlayerWeapon {
                    target_id,
                    weapon_hash,
                } => {
                    let _ = host.remove_player_weapon(&res, target_id, weapon_hash)?;
                }
                ServerWorldOp::SpawnServerVehicle {
                    net_id,
                    model_hash,
                    pos,
                    heading,
                    opts,
                    ..
                } => {
                    let _ = host.spawn_server_vehicle_with_id(
                        &res, net_id, model_hash, pos, heading, opts,
                    )?;
                }
                ServerWorldOp::DeleteServerVehicle { net_id } => {
                    let _ = host.delete_server_vehicle(&res, net_id)?;
                }
                ServerWorldOp::SetVehicleDirt { net_id, level } => {
                    let _ = host.set_vehicle_dirt(&res, net_id, level)?;
                }
                ServerWorldOp::SetDoorState {
                    door_hash,
                    locked,
                    open_ratio,
                } => {
                    let _ = host.set_door_state(&res, door_hash, locked, open_ratio)?;
                }
                ServerWorldOp::SpawnWorldProp {
                    net_id,
                    model_hash,
                    pos,
                    heading,
                    opts,
                    ..
                } => {
                    let _ = host
                        .spawn_world_prop_with_id(&res, net_id, model_hash, pos, heading, opts)?;
                }
                ServerWorldOp::DeleteWorldProp { net_id } => {
                    let _ = host.delete_world_prop(&res, net_id)?;
                }
                ServerWorldOp::SpawnServerPed {
                    net_id,
                    model_hash,
                    pos,
                    heading,
                    opts,
                    ..
                } => {
                    let _ = host
                        .spawn_server_ped_with_id(&res, net_id, model_hash, pos, heading, opts)?;
                }
                ServerWorldOp::DeleteServerPed { net_id } => {
                    let _ = host.delete_server_ped(&res, net_id)?;
                }
                ServerWorldOp::SetEntityOrphanMode { net_id, mode } => {
                    host.set_entity_orphan_mode(&res, net_id, mode)?;
                }
                ServerWorldOp::SetPlayerAppearance { target_id, patch } => {
                    let _ = host.set_player_appearance(&res, target_id, patch)?;
                }
                ServerWorldOp::SetServerPedHealth { net_id, health, .. } => {
                    let _ = host.set_server_ped_health(&res, net_id, health)?;
                }
                ServerWorldOp::SetServerPedMaxHealth {
                    net_id, max_health, ..
                } => {
                    let _ = host.set_server_ped_max_health(&res, net_id, max_health)?;
                }
                ServerWorldOp::SetServerPedInvincible {
                    net_id, invincible, ..
                } => {
                    let _ = host.set_server_ped_invincible(&res, net_id, invincible)?;
                }
                ServerWorldOp::SetPlayerGameVolume {
                    target_id, volume, ..
                } => {
                    let _ = host.set_player_game_volume(&res, target_id, volume)?;
                }
                ServerWorldOp::SetPlayerAudioMuted {
                    target_id, muted, ..
                } => {
                    let _ = host.set_player_audio_muted(&res, target_id, muted)?;
                }
                ServerWorldOp::PlayPlayerSound {
                    target_id,
                    sound_id,
                    file,
                    opts,
                    ..
                } => {
                    let _ = host.play_player_sound(&res, target_id, sound_id, &file, opts)?;
                }
                ServerWorldOp::StopPlayerSound {
                    target_id,
                    sound_id,
                    ..
                } => {
                    let _ = host.stop_player_sound(&res, target_id, sound_id)?;
                }
                ServerWorldOp::StopAllPlayerSounds { target_id, .. } => {
                    let _ = host.stop_all_player_sounds(&res, target_id)?;
                }
            }
        }
        for action in self.deferral_actions.drain(..) {
            host.push_deferral_action(action);
        }
        for op in self.ace_ops.drain(..) {
            match op {
                AceOp::AddAce {
                    resource,
                    principal,
                    object,
                    allow,
                } => {
                    host.add_ace(&resource, &principal, &object, allow)?;
                }
                AceOp::RemoveAce {
                    resource,
                    principal,
                    object,
                } => {
                    let _ = host.remove_ace(&resource, &principal, &object)?;
                }
                AceOp::AddPrincipal {
                    resource,
                    child,
                    parent,
                } => {
                    let _ = host.add_principal(&resource, &child, &parent)?;
                }
                AceOp::RemovePrincipal {
                    resource,
                    child,
                    parent,
                } => {
                    let _ = host.remove_principal(&resource, &child, &parent)?;
                }
            }
        }
        for (res, cb_name) in self.server_callback_regs.drain(..) {
            let _ = host.register_server_callback(&res, &cb_name)?;
        }
        for (res, cb_name) in self.nui_callback_regs.drain(..) {
            let _ = host.register_nui_callback(&res, &cb_name)?;
        }
        for (res, payload_json) in self.nui_messages.drain(..) {
            host.send_nui_message(&res, &payload_json)?;
        }
        for (res, op) in self.loading_screen_ops.drain(..) {
            host.loading_screen_op(&res, op)?;
        }
        for (res, has_focus, has_cursor) in self.nui_focus_ops.drain(..) {
            host.set_nui_focus(&res, has_focus, has_cursor)?;
        }
        for (res, keep_input) in self.nui_keep_input_ops.drain(..) {
            host.set_nui_focus_keep_input(&res, keep_input)?;
        }
        for (res, z) in self.nui_zindex_ops.drain(..) {
            host.set_nui_zindex(&res, z)?;
        }
        for op in self.bag_watcher_ops.drain(..) {
            match op {
                BagWatcherOp::Add { resource, id } => {
                    let _ = host.add_state_bag_change_handler(&resource, id)?;
                }
                BagWatcherOp::Remove { resource, id } => {
                    let _ = host.remove_state_bag_change_handler(&resource, id);
                }
            }
        }
        for ev in self.outbound_events.drain(..) {
            match ev {
                OutboundEvent::Server {
                    resource,
                    name,
                    args,
                } => host.trigger_server_event(&resource, &name, args)?,
                OutboundEvent::Client {
                    resource,
                    name,
                    target,
                    args,
                } => host.trigger_client_event(&resource, &name, target, args)?,
                OutboundEvent::Local {
                    resource,
                    name,
                    args,
                } => host.trigger_local_event(&resource, &name, args)?,
            }
        }
        Ok(())
    }

    /// Removes every resource-owned registration, handle, ACE grant, and queued host mutation
    /// emitted by `name` (leaving diagnostic logs intact) so a failed load leaves zero side effects.
    fn purge_resource_pending_ops(&mut self, name: &str) {
        self.resource_caps.remove(name);
        self.blips.retain(|_, owner| owner.as_ref() != name);
        self.nui_keep_input.remove(name);
        self.blip_looks.retain(|_, b| b.resource != name);
        self.world_markers.retain(|_, owner| owner.as_ref() != name);
        self.world_texts.retain(|_, owner| owner.as_ref() != name);
        self.kvp_find_handles.clear_resource(name);
        self.commands.retain(|(res, _, _)| res.as_ref() != name);
        self.key_mappings
            .retain(|(res, _, _, _, _)| res.as_ref() != name);
        self.settings_tabs.retain(|(res, _), _| res.as_ref() != name);
        self.settings_tab_ops.retain(|(res, _)| res.as_ref() != name);
        self.bag_writes
            .retain(|(res, _, _, _, _)| res.as_ref() != name);
        self.private_state_ops
            .retain(|(res, _, _, _)| res.as_ref() != name);
        self.convar_writes
            .retain(|(res, _, _, _)| res.as_ref() != name);
        self.blip_ops.retain(|op| match op {
            BlipOp::Add { resource, .. } | BlipOp::Remove { resource, .. } => {
                resource.as_ref() != name
            }
            BlipOp::Put(blip) => blip.resource != name,
        });
        self.marker_ops.retain(|op| match op {
            MarkerOp::Add { resource, .. } | MarkerOp::Remove { resource, .. } => {
                resource.as_ref() != name
            }
        });
        self.world_text_ops.retain(|op| match op {
            WorldTextOp::Add { resource, .. } | WorldTextOp::Remove { resource, .. } => {
                resource.as_ref() != name
            }
        });
        self.client_world_ops
            .retain(|(res, _)| res.as_ref() != name);
        self.hud_notices.retain(|(res, _, _)| res.as_ref() != name);
        self.routing_bucket_ops
            .retain(|(res, _)| res.as_ref() != name);
        self.world_ops.retain(|(res, _)| res.as_ref() != name);
        self.ace_ops.retain(|op| match op {
            AceOp::AddAce { resource, .. }
            | AceOp::RemoveAce { resource, .. }
            | AceOp::AddPrincipal { resource, .. }
            | AceOp::RemovePrincipal { resource, .. } => resource.as_ref() != name,
        });
        self.server_callback_regs
            .retain(|(res, _)| res.as_ref() != name);
        self.nui_callback_regs
            .retain(|(res, _)| res.as_ref() != name);
        self.nui_messages.retain(|(res, _)| res.as_ref() != name);
        self.loading_screen_ops
            .retain(|(res, _)| res.as_ref() != name);
        self.nui_focus_ops
            .retain(|(res, _, _)| res.as_ref() != name);
        self.nui_keep_input_ops
            .retain(|(res, _)| res.as_ref() != name);
        self.bag_watcher_ops.retain(|op| match op {
            BagWatcherOp::Add { resource, .. } | BagWatcherOp::Remove { resource, .. } => {
                resource.as_ref() != name
            }
        });
        self.outbound_events.retain(|ev| match ev {
            OutboundEvent::Server { resource, .. }
            | OutboundEvent::Client { resource, .. }
            | OutboundEvent::Local { resource, .. } => resource != name,
        });
        let _ = self.ace_engine.lock_recover().revoke_resource(name);
    }
}

struct ResourceVm {
    /// What the [`AssemblyLoader`] keeps for the resource's assemblies; first, so it goes before
    /// the Lua state it uses.
    assemblies: Option<Box<dyn std::any::Any + Send>>,
    name: String,
    /// Sends and receives functions across resources.
    refs: func_ref::FuncRefScope,
    lua: Lua,
    watchdog: Arc<WatchdogState>,
    regs: Arc<Mutex<LocalReg>>,
    recent_ticks_us: [u64; METRICS_WINDOW],
    recent_len: usize,
    recent_head: usize,
    last_source: Option<i64>,
    last_gc_mem: usize,
    ticks_since_gc: u32,
    consecutive_watchdog_strikes: u32,
    watchdog_strikes: WatchdogStrikeWindow,
    metrics: ResourceMetrics,
    /// When this resource's last hitch line was written (rate limit).
    last_hitch_log: Option<Instant>,
}

impl ResourceVm {
    /// Records a single-call hard-watchdog trip in this resource's rolling 60 s strike window.
    ///
    /// Always logs a `WARN` with resource name, entry point, elapsed us, budget us, and strike
    /// count (`k/N`). Returns `Some(strike_history)` when the rolling window reaches the
    /// quarantine threshold (`DEFAULT_WATCHDOG_STRIKE_LIMIT`), signalling the caller to
    /// quarantine this resource.
    fn record_watchdog_strike(
        &mut self,
        entry_point: &str,
        elapsed_us: u64,
        budget_us: u64,
        now: Instant,
    ) -> Option<String> {
        let outcome = self
            .watchdog_strikes
            .record(now, entry_point, elapsed_us, budget_us);
        tracing::warn!(
            resource = %self.name,
            entry_point = %entry_point,
            elapsed_us,
            budget_us,
            strike = outcome.count,
            strike_limit = outcome.limit,
            window_secs = outcome.window_secs,
            "Lua watchdog tripped ({}/{} strikes in {}s)",
            outcome.count,
            outcome.limit,
            outcome.window_secs,
        );
        outcome.quarantine_history
    }
    /// Records one execution timing sample with **zero heap allocations** and zero per-tick sort.
    #[inline]
    fn record_sample(&mut self, what: &str, elapsed_us: u64, warned: bool, tripped: bool) {
        if americasm_scripting::profiler::is_recording() {
            americasm_scripting::profiler::record(&self.name, what, elapsed_us);
        }
        self.metrics.last_tick_us = elapsed_us;
        if self.metrics.tick_ema_us == 0.0 {
            self.metrics.tick_ema_us = elapsed_us as f64;
        } else {
            self.metrics.tick_ema_us = self.metrics.tick_ema_us * 0.85 + (elapsed_us as f64) * 0.15;
        }
        self.recent_ticks_us[self.recent_head] = elapsed_us;
        self.recent_head = (self.recent_head + 1) & METRICS_MASK;
        if self.recent_len < METRICS_WINDOW {
            self.recent_len += 1;
        }
        if warned {
            self.metrics.warnings = self.metrics.warnings.saturating_add(1);
        }
        if elapsed_us >= HITCH_LOG_US
            && self
                .last_hitch_log
                .is_none_or(|at| at.elapsed() >= HITCH_LOG_INTERVAL)
        {
            self.last_hitch_log = Some(Instant::now());
            tracing::warn!(
                resource = %self.name,
                elapsed_ms = elapsed_us / 1000,
                "resource '{}' took {} ms in one script call; the server tick waited for it (resmon shows its tick times)",
                self.name,
                elapsed_us / 1000
            );
        }
        if tripped {
            self.metrics.throttled_ticks = self.metrics.throttled_ticks.saturating_add(1);
        }
    }

    /// Builds a complete [`ResourceMetrics`] snapshot (computing p99 on a stack buffer).
    fn metrics_snapshot(&mut self) -> ResourceMetrics {
        if self.recent_len > 0 {
            let mut buf = [0u64; METRICS_WINDOW];
            let n = self.recent_len;
            buf[..n].copy_from_slice(&self.recent_ticks_us[..n]);
            let idx = ((n * 99) / 100).min(n - 1);
            let (_, nth, _) = buf[..n].select_nth_unstable(idx);
            self.metrics.tick_p99_us = *nth;
        }
        self.metrics.memory_bytes = self.lua.used_memory();
        self.metrics.clone()
    }

    /// `invoker` is the calling resource for cross-resource export calls (`None` when
    /// the host calls the export directly); it backs `GetInvokingResource()`.
    fn call_registered_export(
        &mut self,
        invoker: Option<&str>,
        export_name: &str,
        args: &[ScriptValue],
    ) -> Result<ScriptValue, ScriptError> {
        self.call_registered_export_multi(invoker, export_name, args)
            .map(|mut values| {
                if values.is_empty() {
                    ScriptValue::Null
                } else {
                    values.swap_remove(0)
                }
            })
    }

    /// Like [`Self::call_registered_export`], but keeps every value the export returned
    /// (`return ok, response`), so Lua callers get them all, as in FiveM.
    fn call_registered_export_multi(
        &mut self,
        invoker: Option<&str>,
        export_name: &str,
        args: &[ScriptValue],
    ) -> Result<Vec<ScriptValue>, ScriptError> {
        let func: Function = {
            let reg = self.regs.lock_recover();
            let key = reg
                .exports
                .get(export_name)
                .ok_or_else(|| ScriptError::ExportNotFound {
                    resource: self.name.clone(),
                    export: export_name.to_owned(),
                })?;
            self.lua
                .registry_value(key)
                .map_err(|e| ScriptError::Runtime {
                    resource: self.name.clone(),
                    message: e.to_string(),
                })?
        };
        let mut lua_args = MultiValue::new();
        for a in args {
            let lv = self.refs.to_lua(&self.lua, a).map_err(|e| ScriptError::Runtime {
                resource: self.name.clone(),
                message: e.to_string(),
            })?;
            lua_args.push_back(lv);
        }

        let res = {
            let _invoker = InvokingResourceGuard::enter(&self.regs, invoker);
            let _guard = self.watchdog.arm(None);
            func.call::<MultiValue>(lua_args)
        };
        let elapsed = self.watchdog.last_elapsed_us();
        let warned = self.watchdog.warned();
        let tripped = self.watchdog.tripped();
        self.record_sample("export", elapsed, warned, tripped);

        // A failed export names itself, so the caller (any runtime) sees which call failed.
        let failed = |message: String| ScriptError::Runtime {
            resource: self.name.clone(),
            message: format!("export '{}:{export_name}' failed: {message}", self.name),
        };
        match res {
            Ok(values) => values
                .into_iter()
                .map(|v| self.refs.to_script(&self.lua, v))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| failed(e.to_string())),
            Err(_e) if tripped => Err(ScriptError::WatchdogTimeout {
                resource: self.name.clone(),
                elapsed_us: elapsed,
                budget_us: self.watchdog.hard_us(),
            }),
            Err(e) => Err(match map_lua_error(&self.name, e) {
                ScriptError::Runtime { message, .. } => failed(message),
                other => other,
            }),
        }
    }
}

type SharedVmMap = Arc<Mutex<BTreeMap<String, Arc<Mutex<ResourceVm>>>>>;
/// `provides` aliases of loaded resources: alias -> resource that provides it.
type SharedAliases = Arc<Mutex<HashMap<String, String>>>;
/// Manifest values `GetResourceMetadata` reads: resource -> key -> values in order.
type SharedMetadata = Arc<Mutex<HashMap<String, HashMap<String, Vec<String>>>>>;
/// Names of the commands each resource registered (`GetRegisteredCommands`): resource -> names.
type SharedCommandNames = Arc<Mutex<BTreeMap<String, Vec<String>>>>;

/// The FiveM metadata keys a resource's manifest answers for (`version`, `author`, ...).
fn resource_metadata(res: &ResourceBundle) -> HashMap<String, Vec<String>> {
    let meta = &res.manifest.resource;
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for (key, value) in [
        ("name", &meta.name),
        ("version", &meta.version),
        ("author", &meta.author),
        ("description", &meta.description),
    ] {
        if !value.is_empty() {
            out.insert(key.to_owned(), vec![value.clone()]);
        }
    }
    let deps: Vec<String> = meta.dependencies.iter().map(|d| d.name.clone()).collect();
    if !deps.is_empty() {
        out.insert("dependency".to_owned(), deps.clone());
        out.insert("dependencies".to_owned(), deps);
    }
    if !meta.provides.is_empty() {
        out.insert("provide".to_owned(), meta.provides.clone());
    }
    out.insert("fx_version".to_owned(), vec!["cerulean".to_owned()]);
    out.insert("lua54".to_owned(), vec!["yes".to_owned()]);
    out
}

/// The loaded resource a script means by `name`: the resource of that name, else the one that
/// provides it (a stand-in such as `americasm-target` for `ox_target`).
fn resolve_resource_name(
    vms: &BTreeMap<String, Arc<Mutex<ResourceVm>>>,
    aliases: &SharedAliases,
    name: &str,
) -> String {
    if vms.contains_key(name) {
        return name.to_owned();
    }
    aliases
        .lock_recover()
        .get(name)
        .cloned()
        .unwrap_or_else(|| name.to_owned())
}

/// Sandboxed Lua 5.4 multi-resource runtime implementing [`ScriptRuntime`].
/// Runs the compiled .NET assemblies (`.dll`) a server resource lists among its scripts, over
/// the resource's own Lua state: what they call is its Lua API. Set with
/// [`LuaScriptRuntime::set_assembly_loader`]; without one, a resource listing assemblies does
/// not start.
pub trait AssemblyLoader: Send + Sync {
    /// Loads `dlls` (in order) for `resource` confined to `root_dir`; what it returns is kept
    /// until the resource stops.
    fn load(
        &self,
        resource: &str,
        root_dir: &std::path::Path,
        lua: &Lua,
        dlls: &[std::path::PathBuf],
    ) -> Result<Box<dyn std::any::Any + Send>, String>;
}

/// Runs a resource's client JavaScript files (given as `(path, text)`, in order) over its Lua
/// state; what it returns is kept until the resource stops.
pub trait ScriptSourceLoader: Send + Sync {
    fn load_sources(
        &self,
        resource: &str,
        lua: &Lua,
        sources: &[(String, String)],
    ) -> Result<Box<dyn std::any::Any + Send>, String>;
}

/// A client script that is JavaScript (`.js`, `.mjs`, `.cjs`).
pub fn is_client_js_script(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    [".js", ".mjs", ".cjs"].iter().any(|e| lower.ends_with(e))
}

pub struct LuaScriptRuntime {
    side: ScriptSide,
    assembly_loader: Option<Arc<dyn AssemblyLoader>>,
    /// Runs client JavaScript files over the resource's Lua state (QuickJS on game clients).
    client_js_loader: Option<Arc<dyn ScriptSourceLoader>>,
    /// Runs a server resource's JavaScript files with Node.js (same trait, `.js` paths).
    node_loader: Option<Arc<dyn AssemblyLoader>>,
    config: LuaSandboxConfig,
    vms: SharedVmMap,
    quarantined: Mutex<HashMap<String, ResourceMetrics>>,
    bridge: Arc<Mutex<BridgeState>>,
    export_call_depth: Arc<AtomicUsize>,
    /// Functions passed between this runtime's resources.
    func_refs: func_ref::SharedFuncRefs,
    /// Names loaded resources provide for others (`[resource] provides`).
    aliases: SharedAliases,
    /// Manifest values of loaded resources for `GetResourceMetadata`.
    metadata: SharedMetadata,
    /// Commands registered per resource, for `GetRegisteredCommands`.
    command_names: SharedCommandNames,
    scratch_vms: Vec<Arc<Mutex<ResourceVm>>>,
    /// While set, an event dispatch reaches only this resource (see `settings_changed`).
    event_target: Option<String>,
    /// Optional typed network event registry for F12 schema validation and typed dispatch.
    typed_events: TypedEventRegistry,
    /// FiveM-style control state behind client `IsControlPressed` and friends.
    controls: controls_lua::SharedControls,
    /// Client scripts' per-frame drawing (`DrawText`, `DrawRect`, ...), see [`draw_lua`].
    draw: Arc<Mutex<draw_lua::DrawShared>>,
    /// Monotonic clock source for the rolling single-call watchdog strike window (injectable in tests).
    watchdog_clock: Arc<dyn Fn() -> Instant + Send + Sync>,
    /// NUI callback requests whose handler has not called `cb` yet (it may call it later, e.g.
    /// after a server reply).
    pending_nui: Vec<PendingNuiReply>,
}

/// What a NUI callback request came to ([`LuaScriptRuntime::dispatch_nui_callback_deferred`]).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NuiCallbackOutcome {
    /// Answer now: `json` is the reply body.
    Reply { ok: bool, json: String },
    /// The handler will call `cb` later; the reply comes from
    /// [`LuaScriptRuntime::take_ready_nui_replies`].
    Pending,
    /// No resource registered a callback of that name.
    Unknown,
}

/// A NUI callback still waiting for its handler to call `cb`.
struct PendingNuiReply {
    slot: Arc<Mutex<NuiReplySlot>>,
    reply_to: (String, u64),
    deadline: Instant,
}

#[derive(Default)]
struct NuiReplySlot {
    reply: Option<ScriptValue>,
    /// `cb` was garbage-collected without being called.
    abandoned: bool,
}

/// Owned by a NUI callback's `cb` function: when Lua collects `cb` unused, the request is
/// answered with an empty object instead of waiting for nothing.
struct NuiCbGuard(Arc<Mutex<NuiReplySlot>>);

impl Drop for NuiCbGuard {
    fn drop(&mut self) {
        self.0.lock_recover().abandoned = true;
    }
}

/// A deferred NUI callback reply is dropped after this long (the page gave up long before).
const NUI_DEFERRED_REPLY_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// At most this many NUI callbacks wait for `cb` at once; past it the oldest is forgotten.
const MAX_PENDING_NUI_REPLIES: usize = 1024;

/// The JSON body of a NUI callback reply value (`cb(value)` or `return value`).
fn nui_reply_json(value: ScriptValue) -> String {
    match value {
        ScriptValue::Map(_) | ScriptValue::Array(_) => {
            value.to_json().unwrap_or_else(|_| "{}".to_owned())
        }
        ScriptValue::Null => "{}".to_owned(),
        other => {
            let mut map = BTreeMap::new();
            map.insert("result".to_owned(), other);
            ScriptValue::Map(map)
                .to_json()
                .unwrap_or_else(|_| "{}".to_owned())
        }
    }
}

impl LuaScriptRuntime {
    pub fn new(side: ScriptSide, config: LuaSandboxConfig) -> Self {
        Self {
            side,
            assembly_loader: None,
            client_js_loader: None,
            node_loader: None,
            config,
            vms: Arc::new(Mutex::new(BTreeMap::new())),
            quarantined: Mutex::new(HashMap::new()),
            bridge: Arc::new(Mutex::new(BridgeState::default())),
            export_call_depth: Arc::new(AtomicUsize::new(0)),
            func_refs: Arc::default(),
            aliases: Arc::default(),
            metadata: Arc::default(),
            command_names: Arc::default(),
            scratch_vms: Vec::new(),
            event_target: None,
            typed_events: TypedEventRegistry::new(),
            controls: Default::default(),
            draw: Arc::default(),
            watchdog_clock: Arc::new(Instant::now),
            pending_nui: Vec::new(),
        }
    }

    fn ref_scope(
        &self,
        resource: &str,
        watchdog: &Arc<WatchdogState>,
        regs: &Arc<Mutex<LocalReg>>,
    ) -> func_ref::FuncRefScope {
        func_ref::FuncRefScope {
            refs: Arc::clone(&self.func_refs),
            resource: Arc::from(resource),
            watchdog: Arc::clone(watchdog),
            regs: Arc::clone(regs),
            depth: Arc::clone(&self.export_call_depth),
        }
    }

    /// Runs a full garbage collection in every resource's VM (frees what scripts dropped,
    /// including proxies of functions from other resources).
    pub fn collect_garbage(&self) {
        let vms: Vec<_> = self.vms.lock_recover().values().cloned().collect();
        for vm in vms {
            let vm = vm.lock().expect("vm lock");
            let _ = vm.lua.gc_collect();
            let _ = vm.lua.gc_collect();
        }
    }

    /// Function references alive in this runtime (all resources).
    pub fn function_ref_count(&self) -> usize {
        self.func_refs.lock_recover().len()
    }

    /// Overrides the monotonic clock used by the rolling single-call watchdog strike window
    /// (intended for deterministic tests of strike window expiration without sleeping).
    pub fn set_watchdog_clock(&mut self, clock: Arc<dyn Fn() -> Instant + Send + Sync>) {
        self.watchdog_clock = clock;
    }

    #[inline]
    fn watchdog_now(&self) -> Instant {
        (self.watchdog_clock)()
    }

    /// Returns the number of active single-call watchdog strikes for `resource` within the
    /// rolling 60 s window (`0` if the resource is not currently loaded).
    pub fn watchdog_strike_count(&self, resource: &str) -> usize {
        let now = self.watchdog_now();
        self.vms
            .lock_recover()
            .get(resource)
            .map(|arc| {
                let vm = arc.lock().expect("vm lock");
                vm.watchdog_strikes.active_count(now)
            })
            .unwrap_or(0)
    }

    /// Returns the runtime typed network event schema registry (F12).
    pub fn typed_events(&self) -> &TypedEventRegistry {
        &self.typed_events
    }

    /// Dispatches a local event strictly to a single named resource (used by F13 persistent tasks).
    pub fn dispatch_event_to_resource(
        &mut self,
        resource: &str,
        ev: &ScriptEvent,
        host: &dyn ScriptHostApi,
    ) -> Result<(), ScriptError> {
        self.event_target = Some(resource.to_owned());
        let res = self.dispatch_event_cancellable_detailed(ev, host);
        self.event_target = None;
        let (_, errors) = res?;
        match errors.into_iter().next() {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Lets server resources list compiled assemblies (C#) as scripts, run by `loader`; `None`
    /// (the default) refuses such resources.
    pub fn set_assembly_loader(&mut self, loader: Option<Arc<dyn AssemblyLoader>>) {
        self.assembly_loader = loader;
    }

    /// Sets what runs client JavaScript files (client side only).
    pub fn set_client_js_loader(&mut self, loader: Option<Arc<dyn ScriptSourceLoader>>) {
        self.client_js_loader = loader;
    }

    /// Lets server resources list JavaScript files (`.js`, `.mjs`, `.cjs`) among their server
    /// scripts, run with Node.js by `loader` over the resource's Lua API; `None` (the default)
    /// refuses such resources.
    pub fn set_node_loader(&mut self, loader: Option<Arc<dyn AssemblyLoader>>) {
        self.node_loader = loader;
    }

    /// Attaches (or clears) a host SQLite [`DbBridge`] for server-side `DbQuery` / `DbExecute`.
    pub fn set_db_bridge(&self, bridge: Option<Arc<dyn DbBridge>>) {
        self.bridge.lock_recover().db_bridge = bridge;
    }

    /// Attaches a persistent per-resource [`KvpBridge`] (or resets to [`InMemoryKvpStore`]).
    pub fn set_kvp_bridge(&self, bridge: Option<Arc<dyn KvpBridge>>) {
        self.bridge.lock_recover().kvp_bridge =
            bridge.unwrap_or_else(|| Arc::new(InMemoryKvpStore::default()));
    }

    /// Attaches (or clears) the host's ground probe behind client `GetGroundZAt`.
    pub fn set_ground_probe(&self, probe: Option<GroundProbe>) {
        self.bridge.lock_recover().ground_probe = probe;
    }

    /// Sets the player's language behind client `GetPlayerLanguage()` from the host's raw tag
    /// (such as the system's `pl-PL`). A tag that does not normalize, or `None`, leaves scripts
    /// the `en-US` default.
    pub fn set_player_language(&self, raw: Option<&str>) {
        self.bridge.lock_recover().player_language =
            raw.and_then(language_tag::normalize_language_tag);
    }

    /// Attaches (or clears) the host's screen effects behind client `GetScreenEffects`,
    /// `StopScreenEffect` and `SetGameDeathScreenEnabled`.
    pub fn set_screen_effect_host(&self, host: Option<Arc<dyn ScreenEffectHost>>) {
        self.bridge.lock_recover().screen_effects = host;
    }

    /// Attaches (or clears) an SSRF-safe outbound [`HttpBridge`] for server-side `PerformHttpRequest`.
    pub fn set_http_bridge(&self, bridge: Option<Arc<dyn HttpBridge>>) {
        self.bridge.lock_recover().http_bridge = bridge;
    }

    /// Attaches (or clears) a server-authoritative [`EconomyBridge`] for server-side Lua economy natives.
    pub fn set_economy_bridge(&self, bridge: Option<Arc<dyn EconomyBridge>>) {
        self.bridge.lock_recover().economy_bridge = bridge;
    }

    /// Attaches (or clears) the outbound [`WebSocketBridge`] behind server-side `WebSocketConnect`.
    pub fn set_websocket_bridge(&self, bridge: Option<Arc<dyn WebSocketBridge>>) {
        self.bridge.lock_recover().websocket_bridge = bridge;
    }

    /// Hands finished WebSocket events to their resources as local events (once per tick).
    fn deliver_websocket_events(&mut self, host: &dyn ScriptHostApi) -> Option<ScriptError> {
        let ws = self.bridge.lock_recover().websocket_bridge.clone()?;
        let mut first_err = None;
        for (resource, event) in ws.drain_events(MAX_WEBSOCKET_EVENTS_PER_TICK) {
            if !self.vms.lock_recover().contains_key(&resource) {
                continue;
            }
            let id = |id: u64| ScriptValue::Int(i64::try_from(id).unwrap_or(i64::MAX));
            let (name, args) = match event {
                WebSocketEvent::Open { id: i } => ("onWebSocketOpen", vec![id(i)]),
                WebSocketEvent::Message { id: i, data, binary } => {
                    ("onWebSocketMessage", vec![id(i), ScriptValue::Bytes(data), ScriptValue::Bool(binary)])
                }
                WebSocketEvent::Close { id: i, code, reason } => (
                    "onWebSocketClose",
                    vec![id(i), ScriptValue::Int(i64::from(code)), ScriptValue::Str(reason)],
                ),
                WebSocketEvent::Error { id: i, message } => {
                    ("onWebSocketError", vec![id(i), ScriptValue::Str(message)])
                }
            };
            let ev = ScriptEvent {
                name: name.to_owned(),
                source: None,
                args,
            };
            if let Err(err) = self.dispatch_event_to_resource(&resource, &ev, host)
                && first_err.is_none()
            {
                first_err = Some(err);
            }
        }
        first_err
    }

    /// Hands finished callback-form `PerformHttpRequest` answers to their callbacks.
    fn deliver_http_responses(&mut self, host: &dyn ScriptHostApi) -> Option<ScriptError> {
        let results: Vec<(Arc<str>, u64, HttpResponse)> = {
            let queue = self.bridge.lock_recover().http_results.clone();
            let mut q = queue.lock_recover();
            let n = q.len().min(MAX_WEBSOCKET_EVENTS_PER_TICK);
            q.drain(..n).collect()
        };
        let mut first_err = None;
        for (resource, id, resp) in results {
            if !self.vms.lock_recover().contains_key(resource.as_ref()) {
                continue;
            }
            let headers: BTreeMap<String, ScriptValue> = resp
                .headers
                .into_iter()
                .map(|(k, v)| (k, ScriptValue::Str(v)))
                .collect();
            let ev = ScriptEvent {
                name: EVENT_HTTP_RESPONSE.to_owned(),
                source: None,
                args: vec![
                    ScriptValue::Int(i64::try_from(id).unwrap_or(i64::MAX)),
                    ScriptValue::Int(i64::from(resp.status)),
                    ScriptValue::Bytes(resp.body),
                    ScriptValue::Map(headers),
                    resp.error.map_or(ScriptValue::Null, ScriptValue::Str),
                ],
            };
            if let Err(err) = self.dispatch_event_to_resource(&resource, &ev, host)
                && first_err.is_none()
            {
                first_err = Some(err);
            }
        }
        first_err
    }

    /// Closes every WebSocket a stopped or quarantined resource still holds.
    fn close_resource_websockets(&self, name: &str) {
        let ws = self.bridge.lock_recover().websocket_bridge.clone();
        if let Some(ws) = ws {
            ws.close_resource(name);
        }
    }

    /// Attaches (or clears) a restart-safe [`PersistentTaskBridge`] for server-side F13 tasks.
    pub fn set_persistent_task_bridge(&self, bridge: Option<Arc<dyn PersistentTaskBridge>>) {
        self.bridge.lock_recover().persistent_task_bridge = bridge;
    }

    /// Stops and quarantines a runaway resource after a watchdog abort so it can no longer
    /// consume tick/event CPU until explicitly reloaded, while deterministically disposing
    /// all of its host handles and ephemeral registrations in the same tick.
    fn quarantine_resource_with_host(&self, name: &str, host: Option<&dyn ScriptHostApi>) {
        self.quarantine_resource_with_history(name, host, None);
    }

    fn quarantine_resource_with_history(
        &self,
        name: &str,
        host: Option<&dyn ScriptHostApi>,
        strike_history: Option<&str>,
    ) {
        self.close_resource_websockets(name);
        let removed = self.vms.lock_recover().remove(name);
        func_ref::purge_resource(&self.func_refs, name);
        self.aliases.lock_recover().retain(|_, provider| provider != name);
        self.metadata.lock_recover().remove(name);
        self.command_names.lock_recover().remove(name);
        let final_metrics = removed
            .map(|arc| {
                let mut vm = arc.lock().expect("vm lock");
                drop(vm.assemblies.take());
                // Stop GC before dropping a quarantined VM so unguarded finalizers can never hang (`SEC-04`).
                vm.lua.gc_stop();
                vm.metrics_snapshot()
            })
            .unwrap_or(ResourceMetrics {
                throttled_ticks: 1,
                ..ResourceMetrics::default()
            });
        self.quarantined
            .lock_recover()
            .insert(name.to_owned(), final_metrics);
        {
            let mut br = self.bridge.lock_recover();
            br.blips.retain(|_, owner| owner.as_ref() != name);
            br.blip_looks.retain(|_, b| b.resource != name);
            br.world_markers.retain(|_, owner| owner.as_ref() != name);
            br.world_texts.retain(|_, owner| owner.as_ref() != name);
            br.kvp_find_handles.clear_resource(name);
            br.resource_caps.remove(name);
            br.commands.retain(|(res, _, _)| res.as_ref() != name);
            br.key_mappings
                .retain(|(res, _, _, _, _)| res.as_ref() != name);
            br.settings_tabs.retain(|(res, _), _| res.as_ref() != name);
            br.settings_tab_ops.retain(|(res, _)| res.as_ref() != name);
            br.blip_ops.retain(|op| match op {
                BlipOp::Add { resource, .. } | BlipOp::Remove { resource, .. } => {
                    resource.as_ref() != name
                }
                BlipOp::Put(blip) => blip.resource != name,
            });
            br.marker_ops.retain(|op| match op {
                MarkerOp::Add { resource, .. } | MarkerOp::Remove { resource, .. } => {
                    resource.as_ref() != name
                }
            });
            br.world_text_ops.retain(|op| match op {
                WorldTextOp::Add { resource, .. } | WorldTextOp::Remove { resource, .. } => {
                    resource.as_ref() != name
                }
            });
            br.client_world_ops.retain(|(res, _)| res.as_ref() != name);
            br.ace_ops.retain(|op| match op {
                AceOp::AddAce { resource, .. }
                | AceOp::RemoveAce { resource, .. }
                | AceOp::AddPrincipal { resource, .. }
                | AceOp::RemovePrincipal { resource, .. } => resource.as_ref() != name,
            });
            br.server_callback_regs
                .retain(|(res, _)| res.as_ref() != name);
            br.bag_watcher_ops.retain(|op| match op {
                BagWatcherOp::Add { resource, .. } | BagWatcherOp::Remove { resource, .. } => {
                    resource.as_ref() != name
                }
            });
            let _ = br.ace_engine.lock_recover().revoke_resource(name);
        }
        if let Some(h) = host {
            let _ = h.dispose_resource(name);
        }
        if let Some(history) = strike_history {
            tracing::error!(
                resource = %name,
                strike_history = %history,
                "quarantined runaway Lua resource after watchdog abort and disposed all handles"
            );
        } else {
            tracing::error!(
                resource = %name,
                "quarantined runaway Lua resource after watchdog abort and disposed all handles"
            );
        }
    }

    /// Unloads a running resource VM and deterministically disposes all owned handles via `host`.
    pub fn unload_resource_with_host(
        &mut self,
        name: &str,
        host: &dyn ScriptHostApi,
    ) -> Result<DisposalReport, ScriptError> {
        self.typed_events.unregister_resource(name);
        self.close_resource_websockets(name);
        let removed = self.vms.lock_recover().remove(name);
        func_ref::purge_resource(&self.func_refs, name);
        self.aliases.lock_recover().retain(|_, provider| provider != name);
        self.metadata.lock_recover().remove(name);
        self.command_names.lock_recover().remove(name);
        if let Some(vm_arc) = removed {
            let mut vm = vm_arc.lock().expect("vm lock");
            // The resource's assemblies stop before its Lua state goes.
            drop(vm.assemblies.take());
            vm.lua.gc_stop();
        } else {
            return Err(ScriptError::ResourceNotLoaded(name.to_owned()));
        }
        {
            let mut br = self.bridge.lock_recover();
            br.blips.retain(|_, owner| owner.as_ref() != name);
            br.blip_looks.retain(|_, b| b.resource != name);
            br.world_markers.retain(|_, owner| owner.as_ref() != name);
            br.world_texts.retain(|_, owner| owner.as_ref() != name);
            br.kvp_find_handles.clear_resource(name);
            br.resource_caps.remove(name);
            br.settings_tabs.retain(|(res, _), _| res.as_ref() != name);
            br.settings_tab_ops.retain(|(res, _)| res.as_ref() != name);
            // A restarted resource starts without its old "keep input" choice.
            br.nui_keep_input.remove(name);
            let _ = br.ace_engine.lock_recover().revoke_resource(name);
        }
        Ok(host.dispose_resource(name))
    }

    /// Returns total pending client RPC callbacks + coroutine awaits across all loaded VMs.
    pub fn pending_rpc_count(&self) -> usize {
        let vms = self.vms.lock_recover();
        vms.values()
            .map(|vm_arc| {
                let vm = vm_arc.lock().expect("vm lock");
                let reg = vm.regs.lock_recover();
                reg.pending_rpc_callbacks.len() + reg.pending_rpc_threads.len()
            })
            .sum()
    }

    /// Returns true if `resource` was stopped & quarantined after tripping the CPU watchdog.
    pub fn is_quarantined(&self, resource: &str) -> bool {
        self.quarantined.lock_recover().contains_key(resource)
    }

    /// Returns the sorted list of currently quarantined resource names.
    pub fn quarantined_resources(&self) -> Vec<String> {
        let mut out: Vec<String> = self.quarantined.lock_recover().keys().cloned().collect();
        out.sort();
        out
    }

    fn collect_vms_into_scratch(&mut self) {
        self.scratch_vms.clear();
        let guard = self.vms.lock_recover();
        self.scratch_vms.extend(guard.values().cloned());
    }

    /// Returns `true` if any loaded resource VM has a handler registered for `name`.
    pub fn has_event_handler(&self, name: &str) -> bool {
        let vms: Vec<Arc<Mutex<ResourceVm>>> = self.vms.lock_recover().values().cloned().collect();
        vms.iter().any(|vm_arc| {
            let vm = vm_arc.lock().expect("vm lock");
            let reg = vm.regs.lock_recover();
            reg.event_handlers
                .get(name)
                .is_some_and(|keys| !keys.is_empty())
        })
    }

    /// Pre-populates cached player positions & State Bag entries for synchronous Lua reads.
    ///
    /// Applies incremental upserts and explicitly deletes any key mapped to [`BagValue::Null`],
    /// preserving existing server-private (`replicated == false`) and untouched entries.
    pub fn sync_host_cache(
        &self,
        players: HashMap<PlayerId, [f32; 3]>,
        bags: impl IntoIterator<Item = (BagTarget, String, BagValue)>,
    ) {
        let mut br = self.bridge.lock_recover();
        br.player_count = players.len();
        br.player_positions = players;
        Self::apply_host_cache_bags(&mut br, bags);
        br.bag_cache_epoch = None;
    }

    /// Updates cached player positions every tick, but skips State Bag cache iteration and
    /// allocation whenever `source_epoch` matches the last synced `StateBagStore::mutation_epoch()`
    /// and no Lua script wrote to `bag_cache` since. Returns `true` if bags were refreshed.
    pub fn sync_host_cache_if_changed<I>(
        &self,
        players: HashMap<PlayerId, [f32; 3]>,
        source_epoch: u64,
        bags: impl FnOnce() -> I,
    ) -> bool
    where
        I: IntoIterator<Item = (BagTarget, String, BagValue)>,
    {
        let mut br = self.bridge.lock_recover();
        br.player_count = players.len();
        br.player_positions = players;
        if br.bag_cache_epoch == Some(source_epoch) {
            return false;
        }
        Self::apply_host_cache_bags(&mut br, bags());
        br.bag_cache_epoch = Some(source_epoch);
        true
    }

    fn apply_host_cache_bags(
        br: &mut BridgeState,
        bags: impl IntoIterator<Item = (BagTarget, String, BagValue)>,
    ) {
        for (t, k, v) in bags {
            if matches!(v, BagValue::Null) {
                let removed = br
                    .bag_cache
                    .get_mut(&t)
                    .is_some_and(|map| map.remove(&k).is_some());
                if removed {
                    br.record_bag_change(t, &k, BagValue::Null, true);
                }
            } else {
                let changed = br
                    .bag_cache
                    .get(&t)
                    .and_then(|map| map.get(&k))
                    .is_none_or(|(old_v, _)| old_v != &v);
                if changed {
                    br.record_bag_change(t, &k, v.clone(), true);
                }
                br.bag_cache.entry(t).or_default().insert(k, (v, true));
            }
        }
        br.bag_cache.retain(|_, map| !map.is_empty());
    }

    /// Replaces all replicated entries in the Lua State Bag cache from a full snapshot (pruning
    /// deleted keys) while preserving server-private (`replicated == false`) entries.
    pub fn replace_host_cache(
        &self,
        players: HashMap<PlayerId, [f32; 3]>,
        bags: impl IntoIterator<Item = (BagTarget, String, BagValue)>,
    ) {
        let mut br = self.bridge.lock_recover();
        br.player_count = players.len();
        br.player_positions = players;
        let old_cache = br.bag_cache.clone();
        for map in br.bag_cache.values_mut() {
            map.retain(|_, (_, rep)| !*rep);
        }
        for (t, k, v) in bags {
            if matches!(v, BagValue::Null) {
                if let Some(map) = br.bag_cache.get_mut(&t) {
                    map.remove(&k);
                }
            } else {
                let changed = old_cache
                    .get(&t)
                    .and_then(|m| m.get(&k))
                    .is_none_or(|(old_v, _)| old_v != &v);
                if changed {
                    br.record_bag_change(t, &k, v.clone(), true);
                }
                br.bag_cache.entry(t).or_default().insert(k, (v, true));
            }
        }
        for (target, old_map) in &old_cache {
            for (k, (_, was_rep)) in old_map {
                if *was_rep && !br.bag_cache.get(target).is_some_and(|m| m.contains_key(k)) {
                    br.record_bag_change(*target, k, BagValue::Null, true);
                }
            }
        }
        br.bag_cache.retain(|_, map| !map.is_empty());
        br.bag_cache_epoch = None;
    }

    /// Replaces the entire Lua State Bag cache (both replicated and server-private entries) from
    /// an authoritative full snapshot, pruning deleted keys and departed player targets while
    /// preserving local-player `__cta_lp_*` global keys.
    pub fn replace_host_cache_full(
        &self,
        players: HashMap<PlayerId, [f32; 3]>,
        bags: impl IntoIterator<Item = (BagTarget, String, BagValue, bool)>,
    ) {
        let mut br = self.bridge.lock_recover();
        br.player_count = players.len();
        br.player_positions = players;
        Self::apply_host_cache_full(&mut br, bags);
        br.bag_cache_epoch = None;
    }

    /// Updates cached player positions every tick, but skips cloning and rebuilding the full
    /// `bag_cache` whenever `source_epoch` matches the last synced `StateBagStore::mutation_epoch()`
    /// and no Lua script modified `bag_cache` since. Returns `true` if bags were rebuilt.
    pub fn replace_host_cache_full_if_changed<I>(
        &self,
        players: HashMap<PlayerId, [f32; 3]>,
        source_epoch: u64,
        bags: impl FnOnce() -> I,
    ) -> bool
    where
        I: IntoIterator<Item = (BagTarget, String, BagValue, bool)>,
    {
        let mut br = self.bridge.lock_recover();
        br.player_count = players.len();
        br.player_positions = players;
        if br.bag_cache_epoch == Some(source_epoch) {
            return false;
        }
        Self::apply_host_cache_full(&mut br, bags());
        br.bag_cache_epoch = Some(source_epoch);
        true
    }

    fn apply_host_cache_full(
        br: &mut BridgeState,
        bags: impl IntoIterator<Item = (BagTarget, String, BagValue, bool)>,
    ) {
        let mut next_cache: BTreeMap<BagTarget, HashMap<String, (BagValue, bool)>> =
            BTreeMap::new();
        if let Some(global_map) = br.bag_cache.get(&BagTarget::Global) {
            for (k, v) in global_map {
                if k.starts_with("__cta_lp_") {
                    next_cache
                        .entry(BagTarget::Global)
                        .or_default()
                        .insert(k.clone(), v.clone());
                }
            }
        }
        let mut changed_entries = Vec::new();
        for (t, k, v, rep) in bags {
            if !matches!(v, BagValue::Null) {
                let changed = br
                    .bag_cache
                    .get(&t)
                    .and_then(|m| m.get(&k))
                    .is_none_or(|(old_v, _)| old_v != &v);
                if changed {
                    changed_entries.push((t, k.clone(), v.clone(), rep));
                }
                next_cache.entry(t).or_default().insert(k, (v, rep));
            }
        }
        let mut removed_entries = Vec::new();
        for (&target, old_map) in &br.bag_cache {
            for (old_k, (_, old_rep)) in old_map {
                if old_k.starts_with("__cta_lp_") {
                    continue;
                }
                if !next_cache
                    .get(&target)
                    .is_some_and(|m| m.contains_key(old_k))
                {
                    removed_entries.push((target, old_k.clone(), *old_rep));
                }
            }
        }
        br.bag_cache = next_cache;
        br.bag_cache_rebuilds = br.bag_cache_rebuilds.saturating_add(1);
        for (t, k, v, rep) in changed_entries {
            br.record_bag_change(t, &k, v, rep);
        }
        for (t, k, rep) in removed_entries {
            br.record_bag_change(t, &k, BagValue::Null, rep);
        }
    }

    /// Number of full `bag_cache` rebuilds executed since runtime creation.
    pub fn bag_cache_rebuild_count(&self) -> u64 {
        self.bridge.lock_recover().bag_cache_rebuilds
    }

    /// Number of distinct [`BagTarget`] entries currently held in `BridgeState::bag_cache`.
    pub fn bag_cache_target_count(&self) -> usize {
        self.bridge.lock_recover().bag_cache.len()
    }

    /// Updates the local player's armor read by client `GetPlayerArmour()`: `0..=100`, `None`
    /// when no armor is worn.
    pub fn sync_local_armour(&self, armour: Option<f32>) {
        self.bridge.lock_recover().local_armour = armour.filter(|a| a.is_finite());
    }

    /// Updates the cached server-authoritative player health read by `GetPlayerHealth(id)`.
    pub fn sync_player_healths(&self, healths: HashMap<PlayerId, f32>) {
        self.bridge.lock().expect("bridge lock").player_healths = healths;
    }

    /// Updates cached player routing buckets for synchronous `GetPlayerRoutingBucket` reads.
    pub fn sync_routing_buckets(&self, buckets: HashMap<PlayerId, u32>) {
        let mut br = self.bridge.lock_recover();
        // A player can change worlds before the car or its seat list updates.
        if !br.spawned_vehicles.is_empty() && br.player_buckets != buckets {
            for revision in br.seat_revisions.values_mut() {
                *revision = revision.wrapping_add(1);
            }
        }
        br.player_buckets = buckets;
    }

    /// Server side: the cars the server knows and who sits in them (see
    /// [`americasm_scripting::script_vehicles`]), behind `IsPlayerInVehicle(id)`,
    /// `GetPlayerVehicle(id)`, `GetVehicleState` and `GetKnownVehicles`.
    pub fn sync_world_vehicles(&self, vehicles: Vec<americasm_scripting::ScriptVehicle>) {
        let mut br = self.bridge.lock_recover();
        br.player_in_vehicle.clear();
        for v in &vehicles {
            br.player_in_vehicle
                .extend(v.occupants.iter().map(|&(_, p)| p));
        }
        br.world_vehicles = vehicles;
    }

    /// Register only after the authority accepts a script spawn at its requested ID.
    pub fn track_spawned_vehicle(
        &self,
        resource: &str,
        id: NetEntityId,
        pos: [f32; 3],
        bucket: u32,
    ) {
        let mut br = self.bridge.lock_recover();
        let resource = Arc::<str>::from(resource);
        let revision = br.seat_revisions.entry(Arc::clone(&resource)).or_default();
        *revision = revision.wrapping_add(1);
        br.spawned_vehicles.insert(
            id,
            ScriptVehicle {
                resource,
                bucket,
                pos,
                seats: Vec::new(),
            },
        );
    }

    /// Borrow live cars during snapshot refresh. Unchanged seat lists allocate nothing.
    pub fn sync_spawned_vehicles<'a>(
        &self,
        mut lookup: impl FnMut(NetEntityId) -> Option<(&'a americasm_proto::VehicleState, u32)>,
    ) {
        let mut br = self.bridge.lock_recover();
        let BridgeState {
            spawned_vehicles,
            seat_revisions,
            ..
        } = &mut *br;
        spawned_vehicles.retain(|&id, cached| {
            let current = lookup(id);
            if let Some((car, bucket)) = current {
                cached.pos = car.pos;
                if cached.bucket == bucket && cached.seats == car.seat_occupants {
                    return true;
                }
                cached.bucket = bucket;
                cached.seats.clone_from(&car.seat_occupants);
            }
            if let Some(revision) = seat_revisions.get_mut(&cached.resource) {
                *revision = revision.wrapping_add(1);
            }
            current.is_some()
        });
    }

    /// Server side: replaces the `ServerPed` health cache behind `GetPedHealth` / `IsPedDead`.
    pub fn sync_server_peds(
        &self,
        peds: impl IntoIterator<Item = (NetEntityId, ScriptServerPed)>,
    ) {
        let mut br = self.bridge.lock_recover();
        br.server_peds.clear();
        br.server_peds.extend(peds);
    }

    /// Server side: forgets the game volume and mute of players who left.
    pub fn retain_player_audio(&self, mut connected: impl FnMut(PlayerId) -> bool) {
        self.bridge
            .lock_recover()
            .player_audio
            .retain(|&pid, _| connected(pid));
    }

    /// Updates the cached entity owners (net ID -> player) read by `NetworkGetEntityOwner`.
    pub fn sync_entity_owners(&self, owners: HashMap<u32, PlayerId>) {
        self.bridge.lock_recover().entity_owners = owners;
    }

    /// Updates cached connected player cryptographic `cta:<hex>` identities for `GetPlayerIdentifier`.
    pub fn sync_player_identifiers(&self, identifiers: HashMap<PlayerId, String>) {
        self.bridge.lock_recover().player_identifiers = identifiers;
    }

    /// Updates cached connected player verified federated identity tokens for `GetPlayerIdentifiers`.
    pub fn sync_player_federated_identities(&self, federated: HashMap<PlayerId, Vec<String>>) {
        self.bridge.lock_recover().player_federated_identities = federated;
    }

    /// Pre-populates cached ConVars for synchronous `GetConvar` / `GetConvarInt` reads.
    pub fn sync_convars(&self, convars: impl IntoIterator<Item = (String, String, bool)>) {
        let mut br = self.bridge.lock_recover();
        for (key, val, replicated) in convars {
            let _ = br.convars.set(&key, &val, replicated);
        }
    }

    /// Updates the local client player's live telemetry snapshot for 0-arg client Lua natives.
    pub fn sync_local_player_snapshot(&self, snapshot: LocalPlayerSnapshot) {
        let mut br = self.bridge.lock_recover();
        if snapshot.player_id.is_valid() {
            br.player_positions.insert(snapshot.player_id, snapshot.pos);
            br.player_headings
                .insert(snapshot.player_id, snapshot.heading);
            br.player_healths
                .insert(snapshot.player_id, snapshot.health);
            if snapshot.in_vehicle {
                br.player_in_vehicle.insert(snapshot.player_id);
            } else {
                br.player_in_vehicle.remove(&snapshot.player_id);
            }
        }
        br.local_player = Some(snapshot);
    }

    /// Updates the current tick's edge-triggered gameplay control state and focus suppression flag
    /// consulted synchronously by client Lua `IsControlJustPressed(controlName)`.
    pub fn sync_control_input_state(&self, pressed: BTreeSet<String>, suppressed: bool) {
        let mut br = self.bridge.lock_recover();
        br.pressed_controls = pressed
            .into_iter()
            .map(|k| normalize_control_name(&k))
            .filter(|k| !k.is_empty())
            .collect();
        br.control_input_suppressed = suppressed;
    }

    /// One game frame of input for client `IsControlPressed(group, control)` and friends.
    pub fn feed_control_frame(&self, frame: &controls::ControlFrame) {
        self.controls.lock_recover().feed(frame);
    }

    /// Keys and pad inputs of the controls the scripts disabled in their last tick.
    pub fn control_block_masks(&self, now: std::time::Instant) -> controls::BlockMasks {
        self.controls.lock_recover().block_masks(now)
    }

    /// Clears live control input and disabled-control state (e.g. on disconnect / unload).
    pub fn reset_controls(&self) {
        self.controls.lock_recover().reset();
    }

    /// Returns names of all currently loaded Lua resources.
    pub fn loaded_resources(&self) -> Vec<String> {
        self.vms.lock_recover().keys().cloned().collect()
    }

    /// Invokes a Lua command handler registered via `RegisterCommand`, enforcing `restricted = true`
    /// fail-closed (only `PlayerId::SERVER` passes restricted checks; use [`Self::dispatch_command_checked`]
    /// to pass an explicit `is_admin` authorization flag).
    pub fn dispatch_command(
        &mut self,
        source: PlayerId,
        command: &str,
        args: &[String],
        raw: &str,
        host: &dyn ScriptHostApi,
    ) -> Result<bool, ScriptError> {
        self.dispatch_command_checked(source, source == PlayerId::SERVER, command, args, raw, host)
    }

    /// Invokes a Lua command handler registered via `RegisterCommand`, rejecting `restricted = true`
    /// commands with [`ScriptError::PermissionDenied`] when `source != PlayerId::SERVER && !is_admin` (`SEC-07`).
    pub fn dispatch_command_checked(
        &mut self,
        source: PlayerId,
        is_admin: bool,
        command: &str,
        args: &[String],
        raw: &str,
        host: &dyn ScriptHostApi,
    ) -> Result<bool, ScriptError> {
        self.bridge.lock_recover().sync_from_host(host);
        let cmd_key = command.trim().to_ascii_lowercase();
        self.collect_vms_into_scratch();

        let mut handled = false;
        let mut first_err: Option<ScriptError> = None;
        let mut to_quarantine: Vec<(String, String)> = Vec::new();
        let now = self.watchdog_now();
        for idx in 0..self.scratch_vms.len() {
            let vm_arc = self.scratch_vms[idx].clone();
            let mut vm = vm_arc.lock().expect("vm lock");
            let entry: Option<(Function, bool)> = {
                let mut reg = vm.regs.lock_recover();
                reg.db_calls_remaining = MAX_DB_CALLS_PER_TURN;
                match reg.command_handlers.get(&cmd_key) {
                    Some((reg_key, restricted)) => vm
                        .lua
                        .registry_value::<Function>(reg_key)
                        .ok()
                        .map(|f| (f, *restricted)),
                    None => None,
                }
            };
            let Some((func, restricted)) = entry else {
                continue;
            };
            let allowed = !restricted
                || source == PlayerId::SERVER
                || is_admin
                || host.is_player_ace_allowed(source, &format!("command.{cmd_key}"));
            if !allowed {
                if first_err.is_none() {
                    first_err = Some(ScriptError::PermissionDenied(format!(
                        "command '/{cmd_key}' in resource '{}' requires administrator or ACE 'command.{cmd_key}' privilege",
                        vm.name
                    )));
                }
                continue;
            }
            let Ok(args_tbl) = vm.lua.create_table() else {
                continue;
            };
            for (i, a) in args.iter().enumerate() {
                let _ = args_tbl.set(i + 1, a.as_str());
            }
            let res = {
                let _guard = vm.watchdog.arm(None);
                func.call::<()>((i64::from(source.0), args_tbl, raw))
            };
            let elapsed = vm.watchdog.last_elapsed_us();
            let warned = vm.watchdog.warned();
            let tripped = vm.watchdog.tripped();
            vm.record_sample("command", elapsed, warned, tripped);
            handled = true;
            if let Err(e) = res {
                let name = vm.name.clone();
                let budget = vm.watchdog.hard_us();
                let err = if tripped {
                    if let Some(history) = vm.record_watchdog_strike(
                        &format!("command:/{cmd_key}"),
                        elapsed,
                        budget,
                        now,
                    ) {
                        to_quarantine.push((name.clone(), history));
                    }
                    ScriptError::WatchdogTimeout {
                        resource: name,
                        elapsed_us: elapsed,
                        budget_us: budget,
                    }
                } else {
                    map_lua_error(&name, e)
                };
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
        self.scratch_vms.clear();
        for (q, history) in to_quarantine {
            self.quarantine_resource_with_history(&q, Some(host), Some(&history));
        }
        self.bridge.lock_recover().flush_to_host(host)?;
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(handled)
    }

    /// `AddSettingsTab(id, label, sections)`, `RemoveSettingsTab(id)`,
    /// `GetSettingsValue(tab, row)` and `SetSettingsValue(tab, row, value)` for `res`.
    fn install_settings_tabs(
        &self,
        globals: &Table,
        lua: &Lua,
        res: &Arc<str>,
    ) -> Result<(), mlua::Error> {
        {
            let res = Arc::clone(res);
            let bridge = self.bridge.clone();
            globals.set(
                "AddSettingsTab",
                lua.create_function(move |_, (id, label, sections): (String, String, Table)| {
                    let tab = settings_tab_lua::tab_from_lua(&id, &label, &sections)?;
                    let mut br = bridge.lock_recover();
                    let key = (Arc::clone(&res), id);
                    let owned = br.settings_tabs.keys().filter(|(r, _)| *r == res).count();
                    if !br.settings_tabs.contains_key(&key) && owned >= settings_tabs::TABS_MAX {
                        return Err(mlua::Error::RuntimeError(format!(
                            "a resource has at most {} settings tabs",
                            settings_tabs::TABS_MAX
                        )));
                    }
                    br.settings_tabs.insert(key, tab.clone());
                    br.settings_tab_ops
                        .push((Arc::clone(&res), settings_tabs::TabOp::Set(tab)));
                    Ok(())
                })?,
            )?;
        }
        {
            let res = Arc::clone(res);
            let bridge = self.bridge.clone();
            globals.set(
                "RemoveSettingsTab",
                lua.create_function(move |_, id: String| {
                    let mut br = bridge.lock_recover();
                    if br
                        .settings_tabs
                        .remove(&(Arc::clone(&res), id.clone()))
                        .is_some()
                    {
                        br.settings_tab_ops
                            .push((Arc::clone(&res), settings_tabs::TabOp::Remove { tab: id }));
                    }
                    Ok(())
                })?,
            )?;
        }
        {
            let res = Arc::clone(res);
            let bridge = self.bridge.clone();
            globals.set(
                "GetSettingsValue",
                lua.create_function(move |_, (tab, row): (String, String)| {
                    let br = bridge.lock_recover();
                    Ok(br
                        .settings_tabs
                        .get(&(Arc::clone(&res), tab))
                        .and_then(|t| t.row(&row))
                        .map_or(Value::Nil, |r| {
                            settings_tab_lua::value_to_lua(&r.kind, r.value)
                        }))
                })?,
            )?;
        }
        {
            let res = Arc::clone(res);
            let bridge = self.bridge.clone();
            globals.set(
                "SetSettingsValue",
                lua.create_function(move |_, (tab, row, v): (String, String, Value)| {
                    let mut br = bridge.lock_recover();
                    let t = br
                        .settings_tabs
                        .get_mut(&(Arc::clone(&res), tab.clone()))
                        .ok_or_else(|| {
                            mlua::Error::RuntimeError(format!("no settings tab {tab:?}"))
                        })?;
                    let kind = t
                        .row(&row)
                        .ok_or_else(|| {
                            mlua::Error::RuntimeError(format!("no row {row:?} in {tab:?}"))
                        })?
                        .kind
                        .clone();
                    let value = settings_tab_lua::value_from_lua(&kind, &v)?;
                    if t.set(&row, value) {
                        br.settings_tab_ops.push((
                            Arc::clone(&res),
                            settings_tabs::TabOp::Value { tab, row, value },
                        ));
                    }
                    Ok(())
                })?,
            )?;
        }
        Ok(())
    }

    /// Installs F12 typed network event helpers (`RegisterTypedNetEvent`,
    /// `TriggerTypedServerEvent`, `TriggerTypedClientEvent`) and server-only F13 restart-safe
    /// persistent scheduled task bindings (`SchedulePersistentTask`, `AckPersistentTask`,
    /// `CancelPersistentTask`, `GetPersistentTask`, `ListPersistentTasks`).
    fn install_typed_events_and_scheduler(
        &self,
        globals: &Table,
        lua: &Lua,
        res_arc: &Arc<str>,
        local_handlers: &Arc<Mutex<LocalReg>>,
        watchdog: &Arc<WatchdogState>,
        manifest_events: Arc<TypedEventsManifest>,
    ) -> Result<(), mlua::Error> {
        let normalize_lua_table_to_map = |val: Value, ctx: &str| -> mlua::Result<BTreeMap<String, ScriptValue>> {
            if matches!(val, Value::Nil) {
                return Ok(BTreeMap::new());
            }
            match lua_to_script_value(val, 0)? {
                ScriptValue::Map(map) => Ok(map),
                ScriptValue::Array(arr) if arr.is_empty() => Ok(BTreeMap::new()),
                _ => Err(mlua::Error::RuntimeError(format!(
                    "{ctx} must be a key-value table"
                ))),
            }
        };

        // F12: `RegisterTypedNetEvent(name, handler)` (network-only; never triggered by local TriggerEvent)
        {
            let regs = local_handlers.clone();
            globals.set(
                "RegisterTypedNetEvent",
                lua.create_function(move |lua, (name, handler): (String, Function)| {
                    if name.starts_with(RESERVED_SYSTEM_EVENT_PREFIX) {
                        return Err(mlua::Error::RuntimeError(format!(
                            "cannot register reserved system event '{name}'"
                        )));
                    }
                    let mut r = regs.lock_recover();
                    if r.total_event_handlers >= MAX_EVENT_HANDLERS_PER_VM {
                        return Err(mlua::Error::RuntimeError(format!(
                            "maximum event handlers per resource ({MAX_EVENT_HANDLERS_PER_VM}) exceeded"
                        )));
                    }
                    let key = lua.create_registry_value(handler)?;
                    r.typed_net_events.entry(name).or_default().push(key);
                    r.total_event_handlers += 1;
                    Ok(())
                })?,
            )?;
        }

        // F12: `TriggerTypedServerEvent(name, payloadTable)`
        {
            let res = Arc::clone(res_arc);
            let bridge = self.bridge.clone();
            let manifest = Arc::clone(&manifest_events);
            globals.set(
                "TriggerTypedServerEvent",
                lua.create_function(move |_, (name, payload): (String, Value)| {
                    if name.starts_with(RESERVED_SYSTEM_EVENT_PREFIX) {
                        return Err(mlua::Error::RuntimeError(format!(
                            "cannot emit reserved system event '{name}'"
                        )));
                    }
                    let fields = normalize_lua_table_to_map(
                        payload,
                        &format!("TriggerTypedServerEvent('{name}') payload"),
                    )?;
                    let envelope = if let Some(spec) = manifest.get(&name) {
                        let candidate = encode_typed_event_envelope(spec.version, fields);
                        let validated = validate_typed_event_args(
                            &res,
                            spec,
                            EventDirection::C2S,
                            &[candidate],
                        )
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        validated.to_wire_envelope()
                    } else if manifest.strict {
                        return Err(mlua::Error::RuntimeError(format!(
                            "strict typed-events resource '{res}' cannot emit undeclared c2s event '{name}'"
                        )));
                    } else {
                        encode_typed_event_envelope(1, fields)
                    };
                    let mut br = bridge.lock_recover();
                    br.queue_event(OutboundEvent::Server {
                        resource: res.to_string(),
                        name,
                        args: vec![envelope],
                    });
                    Ok(())
                })?,
            )?;
        }

        // F12: `TriggerTypedClientEvent(name, target, payloadTable)`
        {
            let res = Arc::clone(res_arc);
            let bridge = self.bridge.clone();
            let manifest = Arc::clone(&manifest_events);
            globals.set(
                "TriggerTypedClientEvent",
                lua.create_function(move |_, (name, target, payload): (String, i64, Value)| {
                    if name.starts_with(RESERVED_SYSTEM_EVENT_PREFIX) {
                        return Err(mlua::Error::RuntimeError(format!(
                            "cannot emit reserved system event '{name}'"
                        )));
                    }
                    let ev_target = if target < 0 {
                        EventTarget::Broadcast
                    } else if target > 0 && target <= i64::from(u16::MAX) {
                        EventTarget::Player(PlayerId(target as u16))
                    } else {
                        return Err(mlua::Error::RuntimeError(
                            "TriggerTypedClientEvent target must be -1 (broadcast) or player id > 0"
                                .to_owned(),
                        ));
                    };
                    let fields = normalize_lua_table_to_map(
                        payload,
                        &format!("TriggerTypedClientEvent('{name}') payload"),
                    )?;
                    let envelope = if let Some(spec) = manifest.get(&name) {
                        let candidate = encode_typed_event_envelope(spec.version, fields);
                        let validated = validate_typed_event_args(
                            &res,
                            spec,
                            EventDirection::S2C,
                            &[candidate],
                        )
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        validated.to_wire_envelope()
                    } else if manifest.strict {
                        return Err(mlua::Error::RuntimeError(format!(
                            "strict typed-events resource '{res}' cannot emit undeclared s2c event '{name}'"
                        )));
                    } else {
                        encode_typed_event_envelope(1, fields)
                    };
                    let mut br = bridge.lock_recover();
                    br.queue_event(OutboundEvent::Client {
                        resource: res.to_string(),
                        name,
                        target: ev_target,
                        args: vec![envelope],
                    });
                    Ok(())
                })?,
            )?;
        }

        // F13: Server-only restart-safe persistent scheduled task bindings.
        if self.side == ScriptSide::Server {
            {
                let res = Arc::clone(res_arc);
                let bridge = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                let regs = local_handlers.clone();
                globals.set(
                    "SchedulePersistentTask",
                    lua.create_function(
                        move |lua,
                              (job_name, schedule_val, handler_export, payload_val, options_val): (
                            String,
                            Value,
                            String,
                            Option<Value>,
                            Option<Value>,
                        )| {
                            wd.check_budget()?;
                            let task_bridge = bridge
                                .lock_recover()
                                .persistent_task_bridge
                                .clone()
                                .ok_or_else(|| {
                                    mlua::Error::RuntimeError(
                                        "persistent task scheduler bridge is not available on this server"
                                            .to_owned(),
                                    )
                                })?;
                            let schedule_sv = match lua_to_script_value(schedule_val, 0)? {
                                ScriptValue::Array(arr) if arr.is_empty() => {
                                    ScriptValue::Map(BTreeMap::new())
                                }
                                other => other,
                            };
                            let payload_sv = match payload_val {
                                None | Some(Value::Nil) => ScriptValue::Null,
                                Some(v) => lua_to_script_value(v, 0)?,
                            };
                            let options_sv = match options_val {
                                None | Some(Value::Nil) => None,
                                Some(v) => Some(match lua_to_script_value(v, 0)? {
                                    ScriptValue::Array(arr) if arr.is_empty() => {
                                        ScriptValue::Map(BTreeMap::new())
                                    }
                                    other => other,
                                }),
                            };
                            let now_utc_ms = task_bridge.now_utc_ms();
                            let req = parse_schedule_job_request(
                                &res,
                                &job_name,
                                &schedule_sv,
                                &handler_export,
                                payload_sv,
                                options_sv.as_ref(),
                                now_utc_ms,
                            )
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                            let job = {
                                // A SQLite write: like the other DB natives, its time is I/O and
                                // not script CPU (a slow disk tripped the 20 ms load budget).
                                take_db_call(&regs)?;
                                let _io = crate::sandbox::pause_watchdog_for_io();
                                task_bridge.schedule_job(req)
                            }
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                            wd.check_budget()?;
                            script_to_lua_value(lua, &job.inspection_view().to_script_value())
                        },
                    )?,
                )?;
            }

            {
                let res = Arc::clone(res_arc);
                let bridge = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                let regs = local_handlers.clone();
                globals.set(
                    "AckPersistentTask",
                    lua.create_function(
                        move |_,
                              (target, ok_opt, err_opt): (
                            Value,
                            Option<bool>,
                            Option<String>,
                        )| {
                            wd.check_budget()?;
                            let task_bridge = bridge
                                .lock_recover()
                                .persistent_task_bridge
                                .clone()
                                .ok_or_else(|| {
                                    mlua::Error::RuntimeError(
                                        "persistent task scheduler bridge is not available on this server"
                                            .to_owned(),
                                    )
                                })?;
                            let dispatch_id = match target {
                                Value::Integer(n) if n > 0 => n as u64,
                                Value::Number(f) if f.is_finite() && f >= 1.0 && f.fract() == 0.0 => {
                                    f as u64
                                }
                                Value::String(s) => {
                                    let job_name = s.to_str()?;
                                    match task_bridge
                                        .get_job(&res, &job_name)
                                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?
                                    {
                                        Some(view) => match view.active_dispatch_id {
                                            Some(did) => did,
                                            None => return Ok(false),
                                        },
                                        None => return Ok(false),
                                    }
                                }
                                _ => {
                                    return Err(mlua::Error::RuntimeError(
                                        "AckPersistentTask requires positive dispatch_id or job_name"
                                            .to_owned(),
                                    ));
                                }
                            };
                            let ok = ok_opt.unwrap_or(true);
                            let acked = {
                                take_db_call(&regs)?;
                                let _io = crate::sandbox::pause_watchdog_for_io();
                                task_bridge.ack_job(&res, dispatch_id, ok, err_opt.as_deref())
                            }
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                            wd.check_budget()?;
                            Ok(acked)
                        },
                    )?,
                )?;
            }

            {
                let res = Arc::clone(res_arc);
                let bridge = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                let regs = local_handlers.clone();
                globals.set(
                    "CancelPersistentTask",
                    lua.create_function(
                        move |_, (job_name, reason): (String, Option<String>)| {
                            wd.check_budget()?;
                            let task_bridge = bridge
                                .lock_recover()
                                .persistent_task_bridge
                                .clone()
                                .ok_or_else(|| {
                                    mlua::Error::RuntimeError(
                                        "persistent task scheduler bridge is not available on this server"
                                            .to_owned(),
                                    )
                                })?;
                            let cancelled = {
                                take_db_call(&regs)?;
                                let _io = crate::sandbox::pause_watchdog_for_io();
                                task_bridge.cancel_job(
                                    &res,
                                    &job_name,
                                    reason.as_deref().unwrap_or("cancelled by script"),
                                )
                            }
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                            wd.check_budget()?;
                            Ok(cancelled)
                        },
                    )?,
                )?;
            }

            {
                let res = Arc::clone(res_arc);
                let bridge = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "GetPersistentTask",
                    lua.create_function(move |lua, job_name: String| {
                        wd.check_budget()?;
                        let task_bridge = bridge
                            .lock_recover()
                            .persistent_task_bridge
                            .clone()
                            .ok_or_else(|| {
                                mlua::Error::RuntimeError(
                                    "persistent task scheduler bridge is not available on this server"
                                        .to_owned(),
                                )
                            })?;
                        let view = task_bridge
                            .get_job(&res, &job_name)
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        wd.check_budget()?;
                        match view {
                            Some(v) => script_to_lua_value(lua, &v.to_script_value()),
                            None => Ok(Value::Nil),
                        }
                    })?,
                )?;
            }

            {
                let res = Arc::clone(res_arc);
                let bridge = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "ListPersistentTasks",
                    lua.create_function(move |lua, ()| {
                        wd.check_budget()?;
                        let task_bridge = bridge
                            .lock_recover()
                            .persistent_task_bridge
                            .clone()
                            .ok_or_else(|| {
                                mlua::Error::RuntimeError(
                                    "persistent task scheduler bridge is not available on this server"
                                        .to_owned(),
                                )
                            })?;
                        let views = task_bridge
                            .list_jobs(&res)
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        wd.check_budget()?;
                        let arr: Vec<ScriptValue> = views
                            .iter()
                            .map(americasm_scripting::JobInspectionView::to_script_value)
                            .collect();
                        script_to_lua_value(lua, &ScriptValue::Array(arr))
                    })?,
                )?;
            }

            // F09: Per-instance environment overrides (SetInstanceWeather/Time/Clock/Scale/Reset/Destroy).
            {
                let res = Arc::clone(res_arc);
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "SetInstanceWeather",
                    lua.create_function(
                        move |_, (bucket, weather, transition_secs): (u32, String, Option<f32>)| {
                            wd.check_budget()?;
                            let hash = americasm_proto::instance_state::canonical_weather_hash(&weather)
                                .ok_or_else(|| {
                                    mlua::Error::RuntimeError(format!("unknown weather '{weather}'"))
                                })?;
                            let secs = transition_secs.unwrap_or(0.0).clamp(0.0, 3600.0);
                            let mut g = br.lock_recover();
                            if g.instance_env_ops.len() < MAX_PENDING_OPS {
                                g.instance_env_ops.push((
                                    Arc::clone(&res),
                                    americasm_scripting::instance_world_api::InstanceEnvOp::SetWeather {
                                        bucket,
                                        weather_hash: hash,
                                        transition_secs: secs,
                                    },
                                ));
                            }
                            Ok(true)
                        },
                    )?,
                )?;
            }
            {
                let res = Arc::clone(res_arc);
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "ClearInstanceWeather",
                    lua.create_function(move |_, bucket: u32| {
                        wd.check_budget()?;
                        let mut g = br.lock_recover();
                        if g.instance_env_ops.len() < MAX_PENDING_OPS {
                            g.instance_env_ops.push((
                                Arc::clone(&res),
                                americasm_scripting::instance_world_api::InstanceEnvOp::ClearWeather { bucket },
                            ));
                        }
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(res_arc);
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "SetInstanceTime",
                    lua.create_function(
                        move |_, (bucket, hour, minute, second): (u32, u8, u8, Option<u8>)| {
                            wd.check_budget()?;
                            if hour > 23 || minute > 59 || second.unwrap_or(0) > 59 {
                                return Err(mlua::Error::RuntimeError(
                                    "invalid time (expected 0..23, 0..59, 0..59)".to_owned(),
                                ));
                            }
                            let mut g = br.lock_recover();
                            if g.instance_env_ops.len() < MAX_PENDING_OPS {
                                g.instance_env_ops.push((
                                    Arc::clone(&res),
                                    americasm_scripting::instance_world_api::InstanceEnvOp::SetTime {
                                        bucket,
                                        hour,
                                        minute,
                                        second: second.unwrap_or(0),
                                    },
                                ));
                            }
                            Ok(true)
                        },
                    )?,
                )?;
            }
            {
                let res = Arc::clone(res_arc);
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "ClearInstanceTime",
                    lua.create_function(move |_, bucket: u32| {
                        wd.check_budget()?;
                        let mut g = br.lock_recover();
                        if g.instance_env_ops.len() < MAX_PENDING_OPS {
                            g.instance_env_ops.push((
                                Arc::clone(&res),
                                americasm_scripting::instance_world_api::InstanceEnvOp::ClearTime { bucket },
                            ));
                        }
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(res_arc);
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "SetInstanceClockFrozen",
                    lua.create_function(move |_, (bucket, frozen): (u32, bool)| {
                        wd.check_budget()?;
                        let mut g = br.lock_recover();
                        if g.instance_env_ops.len() < MAX_PENDING_OPS {
                            g.instance_env_ops.push((
                                Arc::clone(&res),
                                americasm_scripting::instance_world_api::InstanceEnvOp::SetFreezeClock {
                                    bucket,
                                    frozen,
                                },
                            ));
                        }
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(res_arc);
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "ClearInstanceClockFrozen",
                    lua.create_function(move |_, bucket: u32| {
                        wd.check_budget()?;
                        let mut g = br.lock_recover();
                        if g.instance_env_ops.len() < MAX_PENDING_OPS {
                            g.instance_env_ops.push((
                                Arc::clone(&res),
                                americasm_scripting::instance_world_api::InstanceEnvOp::ClearFreezeClock {
                                    bucket,
                                },
                            ));
                        }
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(res_arc);
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "SetInstanceTimeScale",
                    lua.create_function(move |_, (bucket, scale): (u32, f32)| {
                        wd.check_budget()?;
                        if !scale.is_finite() || !(0.0..=60.0).contains(&scale) {
                            return Err(mlua::Error::RuntimeError(
                                "time scale must be finite in 0.0..=60.0".to_owned(),
                            ));
                        }
                        let mut g = br.lock_recover();
                        if g.instance_env_ops.len() < MAX_PENDING_OPS {
                            g.instance_env_ops.push((
                                Arc::clone(&res),
                                americasm_scripting::instance_world_api::InstanceEnvOp::SetTimeScale {
                                    bucket,
                                    scale,
                                },
                            ));
                        }
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(res_arc);
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "ResetInstanceEnvironment",
                    lua.create_function(move |_, bucket: u32| {
                        wd.check_budget()?;
                        let mut g = br.lock_recover();
                        if g.instance_env_ops.len() < MAX_PENDING_OPS {
                            g.instance_env_ops.push((
                                Arc::clone(&res),
                                americasm_scripting::instance_world_api::InstanceEnvOp::ResetEnvironment {
                                    bucket,
                                },
                            ));
                        }
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(res_arc);
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "DestroyInstance",
                    lua.create_function(move |_, bucket: u32| {
                        wd.check_budget()?;
                        let mut g = br.lock_recover();
                        if g.instance_env_ops.len() < MAX_PENDING_OPS {
                            g.instance_env_ops.push((
                                Arc::clone(&res),
                                americasm_scripting::instance_world_api::InstanceEnvOp::DestroyInstance {
                                    bucket,
                                },
                            ));
                        }
                        Ok(true)
                    })?,
                )?;
            }

            // F10: Per-instance shared variables (GetInstanceVar/SetInstanceVar/RemoveInstanceVar/ClearInstanceVars).
            {
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "GetInstanceVar",
                    lua.create_function(move |lua, (bucket, key): (u32, String)| {
                        wd.check_budget()?;
                        let val = br
                            .lock_recover()
                            .instance_vars_cache
                            .get(&(bucket, key))
                            .cloned();
                        match val {
                            Some(v) => bag_to_lua_value(lua, &v),
                            None => Ok(Value::Nil),
                        }
                    })?,
                )?;
            }
            {
                let res = Arc::clone(res_arc);
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "SetInstanceVar",
                    lua.create_function(move |_, (bucket, key, val): (u32, String, Value)| {
                        wd.check_budget()?;
                        let bv = lua_to_bag_value(val)?;
                        let mut g = br.lock_recover();
                        if matches!(bv, BagValue::Null) {
                            g.instance_vars_cache.remove(&(bucket, key.clone()));
                        } else {
                            g.instance_vars_cache
                                .insert((bucket, key.clone()), bv.clone());
                        }
                        if g.instance_var_ops.len() < MAX_PENDING_OPS {
                            g.instance_var_ops.push((
                                Arc::clone(&res),
                                americasm_scripting::instance_world_api::InstanceVarOp::Set {
                                    bucket,
                                    key,
                                    value: bv,
                                },
                            ));
                        }
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(res_arc);
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "RemoveInstanceVar",
                    lua.create_function(move |_, (bucket, key): (u32, String)| {
                        wd.check_budget()?;
                        let mut g = br.lock_recover();
                        g.instance_vars_cache.remove(&(bucket, key.clone()));
                        if g.instance_var_ops.len() < MAX_PENDING_OPS {
                            g.instance_var_ops.push((
                                Arc::clone(&res),
                                americasm_scripting::instance_world_api::InstanceVarOp::Remove {
                                    bucket,
                                    key,
                                },
                            ));
                        }
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(res_arc);
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "ClearInstanceVars",
                    lua.create_function(move |_, bucket: u32| {
                        wd.check_budget()?;
                        let mut g = br.lock_recover();
                        g.instance_vars_cache.retain(|(b, _), _| *b != bucket);
                        if g.instance_var_ops.len() < MAX_PENDING_OPS {
                            g.instance_var_ops.push((
                                Arc::clone(&res),
                                americasm_scripting::instance_world_api::InstanceVarOp::ClearBucket {
                                    bucket,
                                },
                            ));
                        }
                        Ok(true)
                    })?,
                )?;
            }

            // F11: Synchronized Presentation Events (Schedule/Pause/Resume/Seek/Cancel).
            {
                let res = Arc::clone(res_arc);
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "SchedulePresentationEvent",
                    lua.create_function(
                        move |_,
                              (cue_id, duration_ms, start_delay_ms, bucket): (
                            String,
                            u32,
                            Option<u64>,
                            Option<u32>,
                        )| {
                            wd.check_budget()?;
                            let pbridge = br
                                .lock_recover()
                                .presentation_bridge
                                .clone()
                                .ok_or_else(|| {
                                    mlua::Error::RuntimeError(
                                        "presentation bridge unavailable".to_owned(),
                                    )
                                })?;
                            let target = match bucket {
                                Some(b) => americasm_scripting::ScriptPresentationTarget::Bucket(b),
                                None => americasm_scripting::ScriptPresentationTarget::All,
                            };
                            let id = pbridge
                                .schedule_presentation(
                                    &res,
                                    start_delay_ms.unwrap_or(0),
                                    duration_ms,
                                    americasm_proto::PresentationKind::CinematicCue {
                                        cue_tag: cue_id,
                                        metadata: Vec::new(),
                                    },
                                    americasm_proto::LateArrivalPolicy::SeekToLive,
                                    target,
                                )
                                .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                            Ok(id)
                        },
                    )?,
                )?;
            }
            {
                let res = Arc::clone(res_arc);
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "PausePresentationEvent",
                    lua.create_function(move |_, event_id: u64| {
                        wd.check_budget()?;
                        let pbridge = br
                            .lock_recover()
                            .presentation_bridge
                            .clone()
                            .ok_or_else(|| {
                                mlua::Error::RuntimeError(
                                    "presentation bridge unavailable".to_owned(),
                                )
                            })?;
                        pbridge
                            .pause_presentation(&res, event_id)
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(res_arc);
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "ResumePresentationEvent",
                    lua.create_function(move |_, (event_id, start_delay_ms): (u64, Option<u64>)| {
                        wd.check_budget()?;
                        let pbridge = br
                            .lock_recover()
                            .presentation_bridge
                            .clone()
                            .ok_or_else(|| {
                                mlua::Error::RuntimeError(
                                    "presentation bridge unavailable".to_owned(),
                                )
                            })?;
                        pbridge
                            .resume_presentation(&res, event_id, start_delay_ms.unwrap_or(0))
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(res_arc);
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "SeekPresentationEvent",
                    lua.create_function(move |_, (event_id, target_media_ms): (u64, u32)| {
                        wd.check_budget()?;
                        let pbridge = br
                            .lock_recover()
                            .presentation_bridge
                            .clone()
                            .ok_or_else(|| {
                                mlua::Error::RuntimeError(
                                    "presentation bridge unavailable".to_owned(),
                                )
                            })?;
                        pbridge
                            .seek_presentation(&res, event_id, target_media_ms)
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(res_arc);
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "CancelPresentationEvent",
                    lua.create_function(move |_, event_id: u64| {
                        wd.check_budget()?;
                        let pbridge = br
                            .lock_recover()
                            .presentation_bridge
                            .clone()
                            .ok_or_else(|| {
                                mlua::Error::RuntimeError(
                                    "presentation bridge unavailable".to_owned(),
                                )
                            })?;
                        pbridge
                            .cancel_presentation(&res, event_id)
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        Ok(true)
                    })?,
                )?;
            }

            // F06: Read-only player-blocking query helpers.
            {
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "IsPlayerVoiceBlocked",
                    lua.create_function(move |_, (listener, speaker): (u16, u16)| {
                        wd.check_budget()?;
                        let blocked = br
                            .lock_recover()
                            .player_block_query
                            .as_ref()
                            .is_some_and(|q| q.is_voice_blocked(PlayerId(listener), PlayerId(speaker)));
                        Ok(blocked)
                    })?,
                )?;
            }
            {
                let br = self.bridge.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "IsPlayerTextBlocked",
                    lua.create_function(move |_, (listener, sender): (u16, u16)| {
                        wd.check_budget()?;
                        let blocked = br
                            .lock_recover()
                            .player_block_query
                            .as_ref()
                            .is_some_and(|q| {
                                q.is_text_blocked(
                                    PlayerId(listener),
                                    americasm_proto::MessageOrigin::Player(PlayerId(sender)),
                                )
                            });
                        Ok(blocked)
                    })?,
                )?;
            }
        }

        Ok(())
    }

    /// The player changed a row of `resource`'s settings tab (`value`; `None`: picked a
    /// button): the tab keeps the value and only `resource` hears
    /// `americasm:settingChanged(tab, row, value)`. Returns the value as scripts see it, or
    /// `None` when nothing changed (an unknown row, a value the row cannot hold, the value it
    /// already has).
    pub fn settings_changed(
        &mut self,
        resource: &str,
        tab: &str,
        row: &str,
        value: Option<u32>,
        host: &dyn ScriptHostApi,
    ) -> Result<Option<ScriptValue>, ScriptError> {
        let arg = {
            let mut br = self.bridge.lock_recover();
            let Some(t) = br
                .settings_tabs
                .get_mut(&(Arc::from(resource), tab.to_owned()))
            else {
                return Ok(None);
            };
            let Some(kind) = t.row(row).map(|r| r.kind.clone()) else {
                return Ok(None);
            };
            match (value, &kind) {
                (None, settings_tabs::RowKind::Button) => {}
                (Some(v), k) if !matches!(k, settings_tabs::RowKind::Button) => {
                    if !t.set(row, v) {
                        return Ok(None);
                    }
                }
                _ => return Ok(None),
            }
            settings_tabs::value_to_script(&kind, value)
        };
        let ev = ScriptEvent {
            name: settings_tabs::CHANGED_EVENT.to_owned(),
            source: None,
            args: vec![
                ScriptValue::Str(tab.to_owned()),
                ScriptValue::Str(row.to_owned()),
                arg.clone(),
            ],
        };
        self.event_target = Some(resource.to_owned());
        let res = self.dispatch_event_cancellable_detailed(&ev, host);
        self.event_target = None;
        let (_, errors) = res?;
        match errors.into_iter().next() {
            Some(err) => Err(err),
            None => Ok(Some(arg)),
        }
    }

    fn install_bindings(
        &self,
        resource_name: &str,
        lua: &Lua,
        local_handlers: Arc<Mutex<LocalReg>>,
        watchdog: &Arc<WatchdogState>,
        manifest_events: Arc<TypedEventsManifest>,
    ) -> Result<(), mlua::Error> {
        let globals = lua.globals();
        let res_arc: Arc<str> = Arc::from(resource_name);

        // 0. `GetCurrentResourceName()` -> returns owning resource's canonical name.
        {
            let res = resource_name.to_owned();
            globals.set(
                "GetCurrentResourceName",
                lua.create_function(move |_, ()| Ok(res.clone()))?,
            )?;
        }

        // 0b. `GetInvokingResource()` -> name of the resource whose export call is running
        //     in this VM, or `nil` outside a cross-resource export call.
        {
            let regs = local_handlers.clone();
            globals.set(
                "GetInvokingResource",
                lua.create_function(move |_, ()| {
                    Ok(regs.lock_recover().invoking_resource.clone())
                })?,
            )?;
        }

        // 1. `print(...)` -> host.log(resource, line)
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "print",
                lua.create_function(move |_, args: MultiValue| {
                    let parts: Vec<String> = args.into_iter().map(format_lua_val).collect();
                    let mut br = bridge.lock_recover();
                    if br.logs.len() < MAX_PENDING_OPS {
                        br.logs.push((Arc::clone(&res), parts.join("\t")));
                    }
                    Ok(())
                })?,
            )?;
        }

        // 2. `RegisterNetEvent(name, [handler])` (rejects reserved `__am:*` system events!)
        {
            let regs = local_handlers.clone();
            globals.set(
                "RegisterNetEvent",
                lua.create_function(move |lua, (name, handler): (String, Option<Function>)| {
                    if is_reserved_system_event(&name) {
                        return Err(mlua::Error::RuntimeError(format!(
                            "cannot register NetEvent '{name}' on reserved system prefix '{RESERVED_SYSTEM_EVENT_PREFIX}'"
                        )));
                    }
                    let mut r = regs.lock_recover();
                    r.net_events.insert(name.clone());
                    if let Some(f) = handler {
                        if r.total_event_handlers >= MAX_EVENT_HANDLERS_PER_VM {
                            return Err(mlua::Error::RuntimeError(format!(
                                "maximum event handlers per resource ({MAX_EVENT_HANDLERS_PER_VM}) exceeded"
                            )));
                        }
                        let key = lua.create_registry_value(f)?;
                        r.event_handlers.entry(name).or_default().push(key);
                        r.total_event_handlers += 1;
                    }
                    Ok(())
                })?,
            )?;
        }

        // 2b. `SetNetEventRateLimit(name, count, windowMs)`
        if self.side == ScriptSide::Server {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "SetNetEventRateLimit",
                lua.create_function(move |_, (name, count, window): (Value, Value, Value)| {
                    let integer = |what: &str, v: &Value| match v {
                        Value::Integer(n) => Ok(*n),
                        Value::Number(f) if f.is_finite() && f.fract() == 0.0 => Ok(*f as i64),
                        _ => Err(mlua::Error::RuntimeError(format!(
                            "SetNetEventRateLimit: {what} must be a whole number"
                        ))),
                    };
                    let Value::String(name) = &name else {
                        return Err(mlua::Error::RuntimeError(
                            "SetNetEventRateLimit: the event name must be a string".to_owned(),
                        ));
                    };
                    let (count, window) =
                        (integer("count", &count)?, integer("windowMs", &window)?);
                    let Some(limiter) = bridge.lock_recover().net_event_limiter.clone() else {
                        return Ok(());
                    };
                    limiter
                        .set(&res, &name.to_str()?, count, window)
                        .map_err(mlua::Error::RuntimeError)
                })?,
            )?;
        }

        // 3. `AddEventHandler(name, handler)` (rejects reserved `__am:*` system events!)
        {
            let regs = local_handlers.clone();
            globals.set(
                "AddEventHandler",
                lua.create_function(move |lua, (name, handler): (String, Function)| {
                    if is_reserved_system_event(&name) {
                        return Err(mlua::Error::RuntimeError(format!(
                            "cannot register event handler '{name}' on reserved system prefix '{RESERVED_SYSTEM_EVENT_PREFIX}'"
                        )));
                    }
                    let mut r = regs.lock_recover();
                    if r.total_event_handlers >= MAX_EVENT_HANDLERS_PER_VM {
                        return Err(mlua::Error::RuntimeError(format!(
                            "maximum event handlers per resource ({MAX_EVENT_HANDLERS_PER_VM}) exceeded"
                        )));
                    }
                    let key = lua.create_registry_value(handler)?;
                    r.event_handlers.entry(name).or_default().push(key);
                    r.total_event_handlers += 1;
                    Ok(())
                })?,
            )?;
        }

        // 4. `TriggerEvent(name, ...)`
        {
            let res = resource_name.to_owned();
            let bridge = self.bridge.clone();
            let scope = self.ref_scope(resource_name, watchdog, &local_handlers);
            globals.set(
                "TriggerEvent",
                lua.create_function(move |lua, (name, args): (String, MultiValue)| {
                    // Backend answers and socket events only ever come from the server itself.
                    if name == EVENT_HTTP_RESPONSE || name.starts_with("onWebSocket") {
                        return Err(mlua::Error::RuntimeError(format!(
                            "cannot TriggerEvent '{name}': it is raised by the server only"
                        )));
                    }
                    // Local events stay in this process: functions may go along.
                    let mut svs = Vec::with_capacity(args.len());
                    for a in args {
                        svs.push(scope.to_script(lua, a)?);
                    }
                    let mut br = bridge.lock_recover();
                    br.queue_event(OutboundEvent::Local {
                        resource: res.clone(),
                        name,
                        args: svs,
                    });
                    Ok(())
                })?,
            )?;
        }

        // 5. `TriggerServerEvent(name, ...)` (rejects direct Lua spoofing of `__am:*`)
        {
            let res = resource_name.to_owned();
            let bridge = self.bridge.clone();
            globals.set(
                "TriggerServerEvent",
                lua.create_function(move |_, (name, args): (String, MultiValue)| {
                    if is_reserved_system_event(&name) {
                        return Err(mlua::Error::RuntimeError(format!(
                            "cannot TriggerServerEvent on reserved system prefix '{RESERVED_SYSTEM_EVENT_PREFIX}'"
                        )));
                    }
                    let mut svs = Vec::with_capacity(args.len());
                    for a in args {
                        svs.push(lua_to_script_value(a, 0)?);
                    }
                    let mut br = bridge.lock_recover();
                    br.queue_event(OutboundEvent::Server {
                        resource: res.clone(),
                        name,
                        args: svs,
                    });
                    Ok(())
                })?,
            )?;
        }

        // 6. `TriggerClientEvent(name, target, ...)` (rejects direct Lua spoofing of `__am:*`)
        {
            let res = resource_name.to_owned();
            let bridge = self.bridge.clone();
            globals.set(
                "TriggerClientEvent",
                lua.create_function(
                    move |_, (name, target_id, args): (String, i64, MultiValue)| {
                        if is_reserved_system_event(&name) {
                            return Err(mlua::Error::RuntimeError(format!(
                                "cannot TriggerClientEvent on reserved system prefix '{RESERVED_SYSTEM_EVENT_PREFIX}'"
                            )));
                        }
                        let target = if target_id < 0 {
                            EventTarget::Broadcast
                        } else {
                            let pid = u16::try_from(target_id).map_err(|_| {
                                mlua::Error::RuntimeError(format!(
                                    "invalid player target '{target_id}'"
                                ))
                            })?;
                            EventTarget::Player(PlayerId(pid))
                        };
                        let mut svs = Vec::with_capacity(args.len());
                        for a in args {
                            svs.push(lua_to_script_value(a, 0)?);
                        }
                        let mut br = bridge.lock_recover();
                        br.queue_event(OutboundEvent::Client {
                            resource: res.clone(),
                            name,
                            target,
                            args: svs,
                        });
                        Ok(())
                    },
                )?,
            )?;
        }

        // 7. `RegisterCommand(name, handler, [restricted])`
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            let regs = local_handlers.clone();
            let command_names = self.command_names.clone();
            globals.set(
                "RegisterCommand",
                lua.create_function(
                    move |lua, (name, handler, restricted): (String, Function, Option<bool>)| {
                        let key = lua.create_registry_value(handler)?;
                        {
                            let mut all = command_names.lock_recover();
                            let mine = all.entry(res.to_string()).or_default();
                            if !mine.contains(&name) && mine.len() < 4096 {
                                mine.push(name.clone());
                            }
                        }
                        let cmd_lc = name.trim().to_ascii_lowercase();
                        let is_restricted = restricted.unwrap_or(false);
                        regs.lock_recover()
                            .command_handlers
                            .insert(cmd_lc, (key, is_restricted));
                        bridge.lock_recover().commands.push((
                            Arc::clone(&res),
                            name,
                            is_restricted,
                        ));
                        Ok(())
                    },
                )?,
            )?;
        }

        // 8. `RegisterKeyMapping(cmd, description, mapper, key)`
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "RegisterKeyMapping",
                lua.create_function(
                    move |_, (cmd, desc, mapper, key): (String, String, String, String)| {
                        bridge.lock_recover().key_mappings.push((
                            Arc::clone(&res),
                            cmd,
                            desc,
                            mapper,
                            key,
                        ));
                        Ok(())
                    },
                )?,
            )?;
        }

        // 8b. Settings tabs on the game's settings screen (client only): `AddSettingsTab`,
        //     `RemoveSettingsTab`, `GetSettingsValue`, `SetSettingsValue`.
        if self.side == ScriptSide::Client {
            self.install_settings_tabs(&globals, lua, &res_arc)?;
            // 8c. DUI pages (client only): `CreateDui`, `SendDuiMessage`, `DrawSprite` of a DUI
            //     texture, and the world quad extension.
            self.install_dui(&globals, lua, &res_arc)?;
            // 8d. Every game native by hash: `InvokeNative` and friends.
            self.install_natives(&globals, lua, &res_arc)?;
            // 8e. Discord Rich Presence: `SetDiscordAppId`, `SetRichPresence` and friends.
            self.install_discord_presence(&globals, lua, &res_arc)?;
            // 8f. Audio streams and the game's radio: `PlayAudioStream`, `GetPlayerRadioState`.
            self.install_audio_streams(&globals, lua, &res_arc)?;
            // 8f. A car's gearbox: `GetVehicleGear`, `SetVehicleGearRatio` and friends.
            self.install_gearbox(&globals, lua)?;
            // 8g. FiveM client natives the client answers from the game: `CFX_HOST_NATIVES`.
            self.install_cfx_host(&globals, lua)?;
        }
        // 8c. The world clock and weather: `SetWorldTime`, `SetWorldWeather`, `FreezeWorldTime`
        //     (server only), `GetWorldTime`, `GetWorldWeather` (both sides).
        if self.side == ScriptSide::Server {
            self.install_world_env(&globals, lua, &res_arc)?;
        }
        self.install_world_env_reads(&globals, lua)?;

        // 8c. F12 typed network event helpers + server-only F13 persistent scheduled tasks.
        self.install_typed_events_and_scheduler(
            &globals,
            lua,
            &res_arc,
            &local_handlers,
            watchdog,
            manifest_events,
        )?;

        // 9. `OnTick(handler)` (hard-capped at `MAX_TICK_HANDLERS_PER_VM` per resource)
        {
            let regs = local_handlers.clone();
            globals.set(
                "OnTick",
                lua.create_function(move |lua, handler: Function| {
                    let mut r = regs.lock_recover();
                    if r.tick_handlers.len() >= MAX_TICK_HANDLERS_PER_VM {
                        return Err(mlua::Error::RuntimeError(format!(
                            "maximum OnTick handlers per resource ({MAX_TICK_HANDLERS_PER_VM}) exceeded"
                        )));
                    }
                    let key = lua.create_registry_value(handler)?;
                    r.tick_handlers.push(key);
                    Ok(())
                })?,
            )?;
        }

        // 9a. Run-time helpers for CfxLua syntax (`?.` and `in` unpacking), see `cfx_syntax`.
        lua.load(crate::cfx_syntax::HELPERS_LUA)
            .set_name("=@cfx_syntax_helpers")
            .set_mode(mlua::chunk::ChunkMode::Text)
            .exec()?;

        // 9a2. FiveM's script profiler scopes: `ProfilerEnterScope(name)`, `ProfilerExitScope()`,
        //      `ProfilerIsRecording()`. Scopes show inside the resource's row of a recording.
        {
            let stack: Arc<Mutex<Vec<(String, Instant)>>> = Arc::new(Mutex::new(Vec::new()));
            let enter_stack = stack.clone();
            globals.set(
                "ProfilerEnterScope",
                lua.create_function(move |_, name: Option<String>| {
                    let mut st = enter_stack.lock_recover();
                    // Unbalanced scopes must not grow without end.
                    if st.len() < 64 {
                        let mut name = name.unwrap_or_default();
                        name.truncate(128);
                        st.push((name, Instant::now()));
                    }
                    Ok(())
                })?,
            )?;
            let exit_res = res_arc.clone();
            globals.set(
                "ProfilerExitScope",
                lua.create_function(move |_, ()| {
                    if let Some((name, at)) = stack.lock_recover().pop()
                        && americasm_scripting::profiler::is_recording()
                    {
                        americasm_scripting::profiler::record_span(
                            &exit_res,
                            &format!("scope:{name}"),
                            at,
                            at.elapsed().as_micros() as u64,
                        );
                    }
                    Ok(())
                })?,
            )?;
            globals.set(
                "ProfilerIsRecording",
                lua.create_function(|_, ()| Ok(americasm_scripting::profiler::is_recording()))?,
            )?;
        }

        // 9b. Cooperative Lua 5.4 coroutine scheduler:
        //     `CreateThread(fn)`, `Wait(ms)`, `SetTimeout(ms, fn)` + `Citizen.*` aliases.
        {
            let wait_fn: Function = lua
                .load(WAIT_SHIM_LUA)
                .set_name("=@cta_wait_shim")
                .set_mode(mlua::chunk::ChunkMode::Text)
                .eval()?;
            globals.set("Wait", wait_fn.clone())?;

            let create_thread_fn = {
                let regs = local_handlers.clone();
                lua.create_function(move |lua, func: Function| {
                    let mut r = regs.lock_recover();
                    if r.active_thread_count() >= MAX_THREADS_PER_VM {
                        return Err(mlua::Error::RuntimeError(format!(
                            "maximum active threads per resource ({MAX_THREADS_PER_VM}) exceeded"
                        )));
                    }
                    // Hooked when the scheduler resumes it (`resume_hooked`), not here.
                    let thread = lua.create_thread(func)?;
                    let key = lua.create_registry_value(thread)?;
                    let seq = r.alloc_seq();
                    let wake_at_ms = r.now_ms;
                    r.threads.push(ScheduledThread {
                        key,
                        wake_at_ms,
                        seq,
                    });
                    Ok(())
                })?
            };
            globals.set("CreateThread", create_thread_fn.clone())?;

            let set_timeout_fn = {
                let regs = local_handlers.clone();
                lua.create_function(move |lua, (raw_ms, func): (Value, Function)| {
                    let delay_ms = parse_lua_delay_ms(raw_ms)?;
                    let mut r = regs.lock_recover();
                    if r.active_thread_count() >= MAX_THREADS_PER_VM {
                        return Err(mlua::Error::RuntimeError(format!(
                            "maximum active threads per resource ({MAX_THREADS_PER_VM}) exceeded"
                        )));
                    }
                    // Hooked when the scheduler resumes it (`resume_hooked`), not here.
                    let thread = lua.create_thread(func)?;
                    let key = lua.create_registry_value(thread)?;
                    let seq = r.alloc_seq();
                    let wake_at_ms = r.now_ms.saturating_add(delay_ms);
                    r.threads.push(ScheduledThread {
                        key,
                        wake_at_ms,
                        seq,
                    });
                    Ok(())
                })?
            };
            globals.set("SetTimeout", set_timeout_fn.clone())?;

            let citizen_tbl = lua.create_table_with_capacity(0, 4)?;
            if self.side == ScriptSide::Client {
                citizen_tbl.set("InvokeNative", globals.get::<Function>("InvokeNative")?)?;
            }
            citizen_tbl.set("CreateThread", create_thread_fn)?;
            citizen_tbl.set("Wait", wait_fn)?;
            citizen_tbl.set("SetTimeout", set_timeout_fn)?;
            globals.set("Citizen", citizen_tbl)?;
        }

        // 9c. ConVars API:
        //     `GetConvar(name, default)` & `GetConvarInt(name, default)` (shared)
        //     `SetConvar`, `SetConvarReplicated`, `SetConvarServerInfo` (server-only; nil on client!)
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetConvar",
                lua.create_function(move |_, (name, default): (String, Option<Value>)| {
                    let fallback = parse_lua_default_str(default);
                    let br = bridge.lock_recover();
                    Ok(br.convars.get(&name).map_or(fallback, str::to_owned))
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetConvarInt",
                lua.create_function(move |_, (name, default): (String, Option<Value>)| {
                    let fallback = parse_lua_default_int(default);
                    let br = bridge.lock_recover();
                    Ok(br.convars.get_int(&name).unwrap_or(fallback))
                })?,
            )?;
        }
        if self.side == ScriptSide::Server {
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetConvar",
                    lua.create_function(move |_, (name, raw_val): (String, Value)| {
                        let val_str = parse_lua_convar_value(raw_val)?;
                        bridge
                            .lock_recover()
                            .write_convar(&res, &name, &val_str, ConVarScope::ServerOnly)
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        Ok(())
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetConvarReplicated",
                    lua.create_function(move |_, (name, raw_val): (String, Value)| {
                        let val_str = parse_lua_convar_value(raw_val)?;
                        bridge
                            .lock_recover()
                            .write_convar(&res, &name, &val_str, ConVarScope::Replicated)
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        Ok(())
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetConvarServerInfo",
                    lua.create_function(move |_, (name, raw_val): (String, Value)| {
                        let val_str = parse_lua_convar_value(raw_val)?;
                        bridge
                            .lock_recover()
                            .write_convar(&res, &name, &val_str, ConVarScope::ServerInfo)
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        Ok(())
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetGameType",
                    lua.create_function(move |_, raw_name: Value| {
                        let val_str = parse_lua_convar_value(raw_name)?;
                        bridge
                            .lock_recover()
                            .write_convar(&res, CONVAR_GAMETYPE, &val_str, ConVarScope::ServerInfo)
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        Ok(())
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetMapName",
                    lua.create_function(move |_, raw_name: Value| {
                        let val_str = parse_lua_convar_value(raw_name)?;
                        bridge
                            .lock_recover()
                            .write_convar(&res, CONVAR_MAPNAME, &val_str, ConVarScope::ServerInfo)
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        Ok(())
                    })?,
                )?;
            }
        }

        // 9d. Per-Resource Persistent KVP API (Server SQLite WAL + Client Isolated JSON):
        //     Strictly namespaced by `res_arc` (Resource A can NEVER access Resource B's KVP!).
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            let wd = Arc::clone(watchdog);
            globals.set(
                "GetResourceKvpString",
                lua.create_function(move |_, key: String| {
                    wd.check_budget()?;
                    let kvp = bridge.lock_recover().kvp_bridge.clone();
                    let val = {
                        let _io = crate::sandbox::pause_watchdog_for_io();
                        kvp.get_kvp(&res, &key)
                    }
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    wd.check_budget()?;
                    Ok(val.map(|v| v.as_string()))
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            let wd = Arc::clone(watchdog);
            globals.set(
                "GetResourceKvpInt",
                lua.create_function(move |_, key: String| {
                    wd.check_budget()?;
                    let kvp = bridge.lock_recover().kvp_bridge.clone();
                    let val = {
                        let _io = crate::sandbox::pause_watchdog_for_io();
                        kvp.get_kvp(&res, &key)
                    }
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    wd.check_budget()?;
                    Ok(val.map_or(0_i64, |v| v.as_int()))
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            let wd = Arc::clone(watchdog);
            globals.set(
                "GetResourceKvpFloat",
                lua.create_function(move |_, key: String| {
                    wd.check_budget()?;
                    let kvp = bridge.lock_recover().kvp_bridge.clone();
                    let val = {
                        let _io = crate::sandbox::pause_watchdog_for_io();
                        kvp.get_kvp(&res, &key)
                    }
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    wd.check_budget()?;
                    Ok(val.map_or(0.0_f64, |v| v.as_float()))
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            let wd = Arc::clone(watchdog);
            globals.set(
                "SetResourceKvp",
                lua.create_function(move |_, (key, raw_val): (String, Value)| {
                    wd.check_budget()?;
                    let val_str = parse_lua_convar_value(raw_val)?;
                    let kvp = bridge.lock_recover().kvp_bridge.clone();
                    {
                        let _io = crate::sandbox::pause_watchdog_for_io();
                        kvp.set_kvp(&res, &key, KvpValue::String(val_str))
                    }
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    wd.check_budget()?;
                    Ok(())
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            let wd = Arc::clone(watchdog);
            globals.set(
                "SetResourceKvpInt",
                lua.create_function(move |_, (key, raw_val): (String, i64)| {
                    wd.check_budget()?;
                    let kvp = bridge.lock_recover().kvp_bridge.clone();
                    {
                        let _io = crate::sandbox::pause_watchdog_for_io();
                        kvp.set_kvp(&res, &key, KvpValue::Int(raw_val))
                    }
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    wd.check_budget()?;
                    Ok(())
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            let wd = Arc::clone(watchdog);
            globals.set(
                "SetResourceKvpFloat",
                lua.create_function(move |_, (key, raw_val): (String, f64)| {
                    wd.check_budget()?;
                    let kvp = bridge.lock_recover().kvp_bridge.clone();
                    {
                        let _io = crate::sandbox::pause_watchdog_for_io();
                        kvp.set_kvp(&res, &key, KvpValue::Float(raw_val))
                    }
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    wd.check_budget()?;
                    Ok(())
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            let wd = Arc::clone(watchdog);
            globals.set(
                "DeleteResourceKvp",
                lua.create_function(move |_, key: String| {
                    wd.check_budget()?;
                    let kvp = bridge.lock_recover().kvp_bridge.clone();
                    let deleted = {
                        let _io = crate::sandbox::pause_watchdog_for_io();
                        kvp.delete_kvp(&res, &key)
                    }
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    wd.check_budget()?;
                    Ok(deleted)
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            let wd = Arc::clone(watchdog);
            globals.set(
                "StartFindKvp",
                lua.create_function(move |_, prefix: Option<String>| {
                    wd.check_budget()?;
                    let pref = prefix.unwrap_or_default();
                    let kvp = bridge.lock_recover().kvp_bridge.clone();
                    let keys = {
                        let _io = crate::sandbox::pause_watchdog_for_io();
                        kvp.list_kvp_keys(&res, &pref)
                    }
                    .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    wd.check_budget()?;
                    bridge
                        .lock_recover()
                        .kvp_find_handles
                        .start_find(&res, keys)
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "FindKvp",
                lua.create_function(move |_, handle: i64| {
                    Ok(bridge
                        .lock_recover()
                        .kvp_find_handles
                        .next_key(&res, handle))
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "EndFindKvp",
                lua.create_function(move |_, handle: i64| {
                    Ok(bridge
                        .lock_recover()
                        .kvp_find_handles
                        .end_find(&res, handle))
                })?,
            )?;
        }

        // `GetExternalKvp*` / `StartFindExternalKvp`: read-only look at another resource's KVP,
        // only when that resource set `kvp_shared`; otherwise it looks unset (nil / 0).
        {
            let bridge = self.bridge.clone();
            let wd = Arc::clone(watchdog);
            let read_external = move |owner: &str, key: &str| -> mlua::Result<Option<crate::KvpValue>> {
                wd.check_budget()?;
                let kvp = {
                    let br = bridge.lock_recover();
                    if !br.kvp_shared(owner) {
                        return Ok(None);
                    }
                    br.kvp_bridge.clone()
                };
                let val = {
                    let _io = crate::sandbox::pause_watchdog_for_io();
                    kvp.get_kvp(owner, key)
                }
                .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                wd.check_budget()?;
                Ok(val)
            };
            let r1 = read_external.clone();
            globals.set(
                "GetExternalKvpString",
                lua.create_function(move |_, (owner, key): (String, String)| {
                    Ok(r1(&owner, &key)?.map(|v| v.as_string()))
                })?,
            )?;
            let r2 = read_external.clone();
            globals.set(
                "GetExternalKvpInt",
                lua.create_function(move |_, (owner, key): (String, String)| {
                    Ok(r2(&owner, &key)?.map_or(0_i64, |v| v.as_int()))
                })?,
            )?;
            let r3 = read_external;
            globals.set(
                "GetExternalKvpFloat",
                lua.create_function(move |_, (owner, key): (String, String)| {
                    Ok(r3(&owner, &key)?.map_or(0.0_f64, |v| v.as_float()))
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            let wd = Arc::clone(watchdog);
            globals.set(
                "StartFindExternalKvp",
                lua.create_function(move |_, (owner, prefix): (String, Option<String>)| {
                    wd.check_budget()?;
                    let pref = prefix.unwrap_or_default();
                    let kvp = {
                        let br = bridge.lock_recover();
                        if !br.kvp_shared(&owner) {
                            None
                        } else {
                            Some(br.kvp_bridge.clone())
                        }
                    };
                    let keys = match kvp {
                        None => Vec::new(),
                        Some(kvp) => {
                            let _io = crate::sandbox::pause_watchdog_for_io();
                            kvp.list_kvp_keys(&owner, &pref)
                                .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?
                        }
                    };
                    wd.check_budget()?;
                    bridge
                        .lock_recover()
                        .kvp_find_handles
                        .start_find(&res, keys)
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))
                })?,
            )?;
        }

        // 10. `GetStateBag(bagName, key)` & `SetStateBag(bagName, key, val, [replicated])` + `GlobalState` proxy
        //     Uses borrowed `mlua::LuaString` so reads and unchanged writes allocate ZERO Rust `String`s!
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetStateBag",
                lua.create_function(move |lua, (bag_spec, key): (mlua::LuaString, mlua::LuaString)| {
                    let bag_s = bag_spec.to_str()?;
                    let key_s = key.to_str()?;
                    let target = parse_bag_target(&bag_s)
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    let br = bridge.lock_recover();
                    match br.get_bag(target, &key_s) {
                        None | Some(BagValue::Null) => Ok(Value::Nil),
                        Some(BagValue::Bool(b)) => Ok(Value::Boolean(*b)),
                        Some(BagValue::Int(i)) => Ok(Value::Integer(*i)),
                        Some(BagValue::Float(f)) => Ok(Value::Number(*f)),
                        Some(v) => {
                            let owned = v.clone();
                            drop(br);
                            bag_to_lua_value(lua, &owned)
                        }
                    }
                })?,
            )?;
        }
        // `GetStateBagKeys(bagName)` -> sorted list of the keys the bag holds.
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetStateBagKeys",
                lua.create_function(move |lua, bag_spec: mlua::LuaString| {
                    let target = parse_bag_target(&bag_spec.to_str()?)
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    let keys = bridge.lock_recover().bag_keys(target);
                    let out = lua.create_table()?;
                    for (i, k) in keys.iter().enumerate() {
                        out.set(i + 1, k.as_str())?;
                    }
                    Ok(out)
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "SetStateBag",
                lua.create_function(
                    move |_,
                          (bag_spec, key, val, replicated): (
                        mlua::LuaString,
                        mlua::LuaString,
                        Value,
                        Option<bool>,
                    )| {
                        let bag_s = bag_spec.to_str()?;
                        let key_s = key.to_str()?;
                        let target = parse_bag_target(&bag_s)
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        let bv = lua_to_bag_value(val)?;
                        let rep = replicated.unwrap_or(true);
                        bridge
                            .lock_recover()
                            .write_bag(&res, target, &key_s, bv, rep);
                        Ok(())
                    },
                )?,
            )?;
        }
        // `SetPlayerSpawnHold(playerId, held)` and `SetPlayerInvincible(playerId, on)`
        // (server-only): the player's own state bags, which only the server may write. The client
        // keeps whatever ped the player has frozen and/or free of damage (also after a model
        // swap) and the server refuses the hits. A bad player id raises.
        if self.side == ScriptSide::Server {
            for (name, key) in [
                (
                    "SetPlayerSpawnHold",
                    americasm_proto::spawn_control::SPAWN_HOLD_BAG_KEY,
                ),
                (
                    "SetPlayerInvincible",
                    americasm_proto::spawn_control::INVINCIBLE_BAG_KEY,
                ),
            ] {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    name,
                    lua.create_function(move |_, (raw_player, on): (Value, bool)| {
                        let player_id =
                            parse_lua_player_id(raw_player).map_err(mlua::Error::RuntimeError)?;
                        bridge.lock_recover().write_bag(
                            &res,
                            BagTarget::Player(player_id),
                            key,
                            BagValue::Bool(on),
                            true,
                        );
                        Ok(())
                    })?,
                )?;
            }
        }
        // `IsPlayerSpawnHeld(playerId?)` and `IsPlayerInvincible(playerId?)` (shared; the local
        // player on a client when no id is given).
        for (name, key) in [
            (
                "IsPlayerSpawnHeld",
                americasm_proto::spawn_control::SPAWN_HOLD_BAG_KEY,
            ),
            (
                "IsPlayerInvincible",
                americasm_proto::spawn_control::INVINCIBLE_BAG_KEY,
            ),
        ] {
            let bridge = self.bridge.clone();
            globals.set(
                name,
                lua.create_function(move |_, pid: Option<i64>| {
                    let br = bridge.lock_recover();
                    let id = match pid {
                        Some(raw) => match u16::try_from(raw) {
                            Ok(id) => PlayerId(id),
                            Err(_) => return Ok(false),
                        },
                        None => match br.local_player.as_ref() {
                            Some(local) => local.player_id,
                            None => return Ok(false),
                        },
                    };
                    Ok(matches!(
                        br.get_bag(BagTarget::Player(id), key),
                        Some(BagValue::Bool(true))
                    ))
                })?,
            )?;
        }
        // `SetPlayerStatePrivate(playerId, key[, private])` (server-only; nil on client). A bad
        // argument raises, so the script stops before it writes a value everyone would get.
        if self.side == ScriptSide::Server {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "SetPlayerStatePrivate",
                lua.create_function(
                    move |_, (raw_player, key, private): (Value, String, Option<bool>)| {
                        let player_id =
                            parse_lua_player_id(raw_player).map_err(mlua::Error::RuntimeError)?;
                        if key.is_empty() || key.len() > americasm_proto::MAX_BAG_KEY_LEN {
                            return Err(mlua::Error::RuntimeError(format!(
                                "state bag key must be 1 to {} bytes",
                                americasm_proto::MAX_BAG_KEY_LEN
                            )));
                        }
                        let private = private.unwrap_or(true);
                        let mut br = bridge.lock_recover();
                        if let Some(op) = br
                            .private_state_ops
                            .iter_mut()
                            .find(|(_, p, k, _)| *p == player_id && *k == key)
                        {
                            op.0 = Arc::clone(&res);
                            op.3 = private;
                        } else {
                            br.private_state_ops
                                .push((Arc::clone(&res), player_id, key, private));
                        }
                        Ok(())
                    },
                )?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge_r = self.bridge.clone();
            let bridge_w = self.bridge.clone();
            let gs = lua.create_table()?;
            let gs_mt = lua.create_table()?;
            gs_mt.set(
                "__index",
                lua.create_function(move |lua, (_t, key): (Table, mlua::LuaString)| {
                    let key_s = key.to_str()?;
                    let br = bridge_r.lock_recover();
                    match br.get_bag(BagTarget::Global, &key_s) {
                        None | Some(BagValue::Null) => Ok(Value::Nil),
                        Some(BagValue::Bool(b)) => Ok(Value::Boolean(*b)),
                        Some(BagValue::Int(i)) => Ok(Value::Integer(*i)),
                        Some(BagValue::Float(f)) => Ok(Value::Number(*f)),
                        Some(v) => {
                            let owned = v.clone();
                            drop(br);
                            bag_to_lua_value(lua, &owned)
                        }
                    }
                })?,
            )?;
            gs_mt.set(
                "__newindex",
                lua.create_function(move |_, (_t, key, val): (Table, mlua::LuaString, Value)| {
                    let key_s = key.to_str()?;
                    let bv = lua_to_bag_value(val)?;
                    bridge_w
                        .lock_recover()
                        .write_bag(&res, BagTarget::Global, &key_s, bv, true);
                    Ok(())
                })?,
            )?;
            gs_mt.set("__metatable", "protected")?;
            gs.set_metatable(Some(gs_mt))?;
            globals.set("GlobalState", gs)?;
        }

        // 10a. `GetStorySwitch(name)`: the server's `[story]` switch `name` (for example
        //      `"disable_native_weapon_wheel"`), or `nil` for a name that is not a switch.
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetStorySwitch",
                lua.create_function(move |_, name: mlua::LuaString| {
                    let name = name.to_str()?;
                    let mut switches = americasm_proto::SpDisableSwitches::default();
                    let br = bridge.lock_recover();
                    if let Some(BagValue::Str(bits)) =
                        br.get_bag(BagTarget::Global, americasm_proto::STORY_SWITCHES_BAG_KEY)
                    {
                        switches.apply_bits(bits);
                    }
                    Ok(switches.get(&name))
                })?,
            )?;
        }

        // 10b. Reactive State Bag watchers (`AddStateBagChangeHandler`, `RemoveStateBagChangeHandler`).
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            let regs = local_handlers.clone();
            globals.set(
                "AddStateBagChangeHandler",
                lua.create_function(
                    move |lua,
                          (key_filter, bag_filter, handler): (
                        Option<String>,
                        Option<String>,
                        Function,
                    )| {
                        let mut r = regs.lock_recover();
                        if r.bag_watchers.len() >= MAX_STATE_BAG_WATCHERS_PER_VM {
                            return Err(mlua::Error::RuntimeError(format!(
                                "maximum state bag change handlers per resource ({MAX_STATE_BAG_WATCHERS_PER_VM}) exceeded"
                            )));
                        }
                        let id = {
                            let mut br = bridge.lock_recover();
                            let id = br.alloc_watcher_id();
                            if br.bag_watcher_ops.len() < MAX_PENDING_OPS {
                                br.bag_watcher_ops.push(BagWatcherOp::Add {
                                    resource: Arc::clone(&res),
                                    id,
                                });
                            }
                            id
                        };
                        let key = lua.create_registry_value(handler)?;
                        r.bag_watchers.push(StateBagWatcher {
                            id,
                            key_filter: key_filter.filter(|s| !s.is_empty()),
                            bag_filter: bag_filter.filter(|s| !s.is_empty()),
                            key,
                        });
                        Ok(i64::try_from(id).unwrap_or(i64::MAX))
                    },
                )?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            let regs = local_handlers.clone();
            globals.set(
                "RemoveStateBagChangeHandler",
                lua.create_function(move |lua, raw_id: i64| {
                    let Ok(id) = u64::try_from(raw_id) else {
                        return Ok(false);
                    };
                    let removed_key = {
                        let mut r = regs.lock_recover();
                        r.bag_watchers
                            .iter()
                            .position(|w| w.id == id)
                            .map(|idx| r.bag_watchers.swap_remove(idx).key)
                    };
                    let Some(reg_key) = removed_key else {
                        return Ok(false);
                    };
                    let _ = lua.remove_registry_value(reg_key);
                    let mut br = bridge.lock_recover();
                    if br.bag_watcher_ops.len() < MAX_PENDING_OPS {
                        br.bag_watcher_ops.push(BagWatcherOp::Remove {
                            resource: Arc::clone(&res),
                            id,
                        });
                    }
                    Ok(true)
                })?,
            )?;
        }

        // 11. `GetPlayersCount()`, `GetPlayerCoords([id])`, `GetPlayerHeading([id])`,
        //     `GetPlayerHealth([id])`, `IsPlayerInVehicle([id])`, `GetShopZones()`,
        //     `GetCurrentShopZone()`, `AddBlipForCoord(...)`, `RemoveBlip(id)`,
        //     `ShowNotification(text)`, `ShowHelpText(text)`
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetPlayersCount",
                lua.create_function(move |_, ()| Ok(bridge.lock_recover().player_count as i64))?,
            )?;
        }
        // `GetPlayers()` -> FiveM-style array of player id strings, ascending.
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetPlayers",
                lua.create_function(move |lua, ()| {
                    let mut ids: Vec<u16> = {
                        let br = bridge.lock_recover();
                        let mut ids: Vec<u16> = br.player_positions.keys().map(|p| p.0).collect();
                        if let Some(local) = &br.local_player
                            && !ids.contains(&local.player_id.0)
                        {
                            ids.push(local.player_id.0);
                        }
                        ids
                    };
                    ids.retain(|&id| PlayerId(id).is_valid());
                    ids.sort_unstable();
                    let tbl = lua.create_table_with_capacity(ids.len(), 0)?;
                    for (idx, id) in ids.iter().enumerate() {
                        tbl.set(idx + 1, id.to_string())?;
                    }
                    Ok(tbl)
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetPlayerCharacterName",
                lua.create_function(move |_, raw: u16| {
                    let appearance = {
                        let br = bridge.lock_recover();
                        match br.get_bag(BagTarget::Player(PlayerId(raw)), "character:appearance") {
                            Some(BagValue::Str(json)) => json.clone(),
                            _ => return Ok(None),
                        }
                    };
                    let Ok(ScriptValue::Map(fields)) = ScriptValue::from_json(&appearance) else {
                        return Ok(None);
                    };
                    let part = |key: &str| match fields.get(key) {
                        Some(ScriptValue::Str(s)) => s.as_str(),
                        _ => "",
                    };
                    Ok(americasm_proto::sync::character_display_name(
                        part("first"),
                        part("last"),
                    ))
                })?,
            )?;
        }
        // `GetLocalPlayerServerId()` -> this client's server player id (nil before join).
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetLocalPlayerServerId",
                lua.create_function(move |_, ()| {
                    Ok(bridge
                        .lock_recover()
                        .local_player
                        .as_ref()
                        .map(|l| i64::from(l.player_id.0)))
                })?,
            )?;
        }
        // `GetResourceState(name)` -> "started" for loaded resources, else "missing".
        {
            let vms = self.vms.clone();
            let aliases = self.aliases.clone();
            let own = resource_name.to_owned();
            globals.set(
                "GetResourceState",
                lua.create_function(move |_, name: String| {
                    let loaded = name == own
                        || vms.lock_recover().contains_key(&name)
                        || aliases.lock_recover().contains_key(&name);
                    Ok(if loaded { "started" } else { "missing" })
                })?,
            )?;
        }
        // `GetResourceMetadata(resource, key[, index])` / `GetNumResourceMetadata(resource, key)`:
        // the manifest's name, version, author, description, dependency and provide entries.
        {
            let vms = self.vms.clone();
            let aliases = self.aliases.clone();
            let metadata = self.metadata.clone();
            globals.set(
                "GetResourceMetadata",
                lua.create_function(
                    move |_, (res, key, index): (String, String, Option<i64>)| {
                        let name = resolve_resource_name(&vms.lock_recover(), &aliases, &res);
                        let index = usize::try_from(index.unwrap_or(0)).ok();
                        Ok(metadata.lock_recover().get(&name).and_then(|m| {
                            m.get(&key).and_then(|v| index.and_then(|i| v.get(i).cloned()))
                        }))
                    },
                )?,
            )?;
            let vms = self.vms.clone();
            let aliases = self.aliases.clone();
            let metadata = self.metadata.clone();
            globals.set(
                "GetNumResourceMetadata",
                lua.create_function(move |_, (res, key): (String, String)| {
                    let name = resolve_resource_name(&vms.lock_recover(), &aliases, &res);
                    Ok(metadata
                        .lock_recover()
                        .get(&name)
                        .and_then(|m| m.get(&key))
                        .map_or(0, Vec::len))
                })?,
            )?;
        }
        // `GetRegisteredCommands()` -> `{ {resource=, name=}, ... }`, `GetResourceCommands(res)` ->
        // `{ name, ... }`: the commands loaded resources registered with `RegisterCommand`.
        {
            let command_names = self.command_names.clone();
            globals.set(
                "GetRegisteredCommands",
                lua.create_function(move |lua, ()| {
                    let out = lua.create_table()?;
                    let mut n = 1;
                    for (res, names) in command_names.lock_recover().iter() {
                        for name in names {
                            let row = lua.create_table()?;
                            row.set("resource", res.as_str())?;
                            row.set("name", name.as_str())?;
                            out.set(n, row)?;
                            n += 1;
                        }
                    }
                    Ok(out)
                })?,
            )?;
            let command_names = self.command_names.clone();
            globals.set(
                "GetResourceCommands",
                lua.create_function(move |lua, res: String| {
                    let out = lua.create_table()?;
                    if let Some(names) = command_names.lock_recover().get(&res) {
                        for (i, name) in names.iter().enumerate() {
                            out.set(i + 1, name.as_str())?;
                        }
                    }
                    Ok(out)
                })?,
            )?;
        }
        // `GetNumResources()` / `GetResourceByFindIndex(i)`: the loaded resources, sorted by name,
        // counting the calling resource (its VM is not in the map while its script first runs).
        {
            let vms = self.vms.clone();
            let own = resource_name.to_owned();
            let names = move || -> Vec<String> {
                let mut all: Vec<String> = vms.lock_recover().keys().cloned().collect();
                if !all.contains(&own) {
                    all.push(own.clone());
                    all.sort();
                }
                all
            };
            let list = names.clone();
            globals.set(
                "GetNumResources",
                lua.create_function(move |_, ()| Ok(list().len()))?,
            )?;
            globals.set(
                "GetResourceByFindIndex",
                lua.create_function(move |_, index: i64| {
                    Ok(usize::try_from(index)
                        .ok()
                        .and_then(|i| names().into_iter().nth(i)))
                })?,
            )?;
        }
        // `GetGroundZAt(x, y)` -> the topmost ground surface's z (indoors: the roof), or nil
        // where the world is not loaded or no probe is attached (server side).
        // A point outside the world's coordinate range is refused before the probe is called.
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetGroundZAt",
                lua.create_function(move |_, (x, y): (f64, f64)| {
                    // Check Lua numbers before rounding to the engine's f32 coordinates.
                    let limit = f64::from(MAX_ACTION_COORD_ABS);
                    let bounds = -limit..=limit;
                    if !bounds.contains(&x) || !bounds.contains(&y) {
                        return Ok(None);
                    }
                    let probe = bridge.lock_recover().ground_probe.clone();
                    Ok(probe.and_then(|f| f(x as f32, y as f32)).map(f64::from))
                })?,
            )?;
        }
        // `GetScreenEffects()` -> `{ {hash, group, strength, stopping}, ... }` for the game's
        // running full-screen effects, or nil where they cannot be read (or server side).
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetScreenEffects",
                lua.create_function(move |lua, ()| {
                    let host = bridge.lock_recover().screen_effects.clone();
                    let Some(list) = host.and_then(|h| h.running()) else {
                        return Ok(None);
                    };
                    let tbl = lua.create_table_with_capacity(list.len(), 0)?;
                    for (idx, e) in list.iter().enumerate() {
                        let row = lua.create_table_with_capacity(0, 4)?;
                        row.set("hash", i64::from(e.hash))?;
                        row.set("group", i64::from(e.group))?;
                        row.set("strength", f64::from(e.strength))?;
                        row.set("stopping", e.stopping)?;
                        tbl.set(idx + 1, row)?;
                    }
                    Ok(Some(tbl))
                })?,
            )?;
        }
        // `StopScreenEffect(hash, group?)` -> how many running effects were stopped.
        {
            let bridge = self.bridge.clone();
            globals.set(
                "StopScreenEffect",
                lua.create_function(move |_, (raw, group): (Value, Option<i64>)| {
                    let Some(hash) = parse_lua_hash_u32(raw) else {
                        return Ok(0i64);
                    };
                    let group = match group {
                        Some(g) => match u32::try_from(g) {
                            Ok(g) => Some(g),
                            Err(_) => return Ok(0),
                        },
                        None => None,
                    };
                    let host = bridge.lock_recover().screen_effects.clone();
                    Ok(host.map_or(0, |h| h.stop(hash, group) as i64))
                })?,
            )?;
        }
        // `SetGameDeathScreenEnabled(enabled)`: let the game's own death look (red filter)
        // play; by default the client stops it while the player is dead or downed.
        {
            let bridge = self.bridge.clone();
            globals.set(
                "SetGameDeathScreenEnabled",
                lua.create_function(move |_, enabled: bool| {
                    let host = bridge.lock_recover().screen_effects.clone();
                    if let Some(h) = host {
                        h.set_death_look_wanted(enabled);
                    }
                    Ok(())
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetPlayerCoords",
                lua.create_function(move |_, pid: Option<i64>| {
                    let br = bridge.lock_recover();
                    let pos = match pid {
                        Some(raw) => u16::try_from(raw).ok().and_then(|id| {
                            let p = PlayerId(id);
                            br.player_positions.get(&p).copied().or_else(|| {
                                br.local_player
                                    .as_ref()
                                    .filter(|l| l.player_id == p)
                                    .map(|l| l.pos)
                            })
                        }),
                        None => br.local_player.as_ref().map(|l| l.pos),
                    };
                    let mut out = MultiValue::new();
                    if let Some([x, y, z]) = pos {
                        out.push_back(Value::Number(f64::from(x)));
                        out.push_back(Value::Number(f64::from(y)));
                        out.push_back(Value::Number(f64::from(z)));
                    }
                    Ok(out)
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetPlayerHeading",
                lua.create_function(move |_, pid: Option<i64>| {
                    let br = bridge.lock_recover();
                    let hdg = match pid {
                        Some(raw) => u16::try_from(raw).ok().and_then(|id| {
                            let p = PlayerId(id);
                            br.player_headings.get(&p).copied().or_else(|| {
                                br.local_player
                                    .as_ref()
                                    .filter(|l| l.player_id == p)
                                    .map(|l| l.heading)
                            })
                        }),
                        None => br.local_player.as_ref().map(|l| l.heading),
                    };
                    Ok(hdg.map(f64::from))
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetPlayerHealth",
                lua.create_function(move |_, pid: Option<i64>| {
                    let br = bridge.lock_recover();
                    let hp = match pid {
                        Some(raw) => u16::try_from(raw).ok().and_then(|id| {
                            let p = PlayerId(id);
                            br.player_healths.get(&p).copied().or_else(|| {
                                br.local_player
                                    .as_ref()
                                    .filter(|l| l.player_id == p)
                                    .map(|l| l.health)
                            })
                        }),
                        None => br.local_player.as_ref().map(|l| l.health),
                    };
                    Ok(hp.map(f64::from))
                })?,
            )?;
        }
        // Armor of the local player's worn armor pieces, `0..=100` (0 without armor). Other
        // players' armor is their `player:<id>` state bag `ped:armor`. Client only.
        if self.side == ScriptSide::Client {
            let bridge = self.bridge.clone();
            globals.set(
                "GetPlayerArmour",
                lua.create_function(move |_, ()| {
                    let br = bridge.lock_recover();
                    Ok(f64::from(br.local_armour.unwrap_or(0.0)))
                })?,
            )?;
        }
        if self.side == ScriptSide::Client {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "SetPlayerArmour",
                lua.create_function(move |_, raw: Value| {
                    let value = match raw {
                        Value::Integer(i) => i as f64,
                        Value::Number(n) => n,
                        _ => return Ok(false),
                    };
                    if !value.is_finite() {
                        return Ok(false);
                    }
                    let mut br = bridge.lock_recover();
                    // Only worn armor holds a value: without it there is nothing to fill.
                    if br.local_armour.is_none() || br.client_world_ops.len() >= MAX_PENDING_OPS {
                        return Ok(false);
                    }
                    let value = value.clamp(0.0, 100.0) as f32;
                    br.local_armour = Some(value);
                    br.client_world_ops
                        .push((Arc::clone(&res), ClientWorldOp::SetArmour { value }));
                    Ok(true)
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "IsPlayerInVehicle",
                lua.create_function(move |_, pid: Option<i64>| {
                    let br = bridge.lock_recover();
                    let in_veh = match pid {
                        Some(raw) => u16::try_from(raw).ok().is_some_and(|id| {
                            let p = PlayerId(id);
                            br.player_in_vehicle.contains(&p)
                                || br
                                    .local_player
                                    .as_ref()
                                    .is_some_and(|l| l.player_id == p && l.in_vehicle)
                        }),
                        None => br.local_player.as_ref().is_some_and(|l| l.in_vehicle),
                    };
                    Ok(in_veh)
                })?,
            )?;
        }
        // Vehicles players sit in (the client snapshot's `vehicles`), by network id.
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetPlayerVehicle",
                lua.create_function(move |_, pid: Option<i64>| {
                    let br = bridge.lock_recover();
                    let who = match pid {
                        Some(raw) => match u16::try_from(raw) {
                            Ok(id) => PlayerId(id),
                            Err(_) => return Ok((0, -1)),
                        },
                        None => match br.local_player.as_ref() {
                            Some(local) => local.player_id,
                            None => return Ok((0i64, -1i64)),
                        },
                    };
                    Ok(br
                        .script_vehicles()
                        .iter()
                        .find_map(|v| {
                            v.occupants
                                .iter()
                                .find(|(_, p)| *p == who)
                                .map(|(seat, _)| (i64::from(v.net_id), i64::from(*seat)))
                        })
                        .unwrap_or((0, -1)))
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetVehicleState",
                lua.create_function(move |lua, net_id: i64| {
                    let br = bridge.lock_recover();
                    let Some(v) = br
                        .script_vehicles()
                        .iter()
                        .find(|v| i64::from(v.net_id) == net_id)
                    else {
                        return Ok(Value::Nil);
                    };
                    let t = lua.create_table_with_capacity(0, 12)?;
                    // Model keys are 64-bit; the bits pass through as one integer.
                    t.set("model", v.model as i64)?;
                    t.set("x", f64::from(v.pos[0]))?;
                    t.set("y", f64::from(v.pos[1]))?;
                    t.set("z", f64::from(v.pos[2]))?;
                    t.set("heading", f64::from(v.heading))?;
                    t.set("speed", f64::from(v.speed))?;
                    let seats = lua.create_table()?;
                    for (seat, p) in &v.occupants {
                        seats.set(i64::from(*seat), i64::from(p.0))?;
                    }
                    t.set("occupants", seats)?;
                    // Lights, indicators and engine, from the flags the driver's client sends. A
                    // car known only from a player's report has none, so the keys stay nil.
                    if let Some(flags) = v.flags {
                        use americasm_proto::vehicle_flags as f;
                        let lights = if flags & f::HIGHBEAMS != 0 {
                            2
                        } else {
                            i64::from(flags & f::HEADLIGHTS != 0)
                        };
                        t.set("lights", lights)?;
                        let indicators = lua.create_table_with_capacity(0, 2)?;
                        indicators.set("left", flags & f::INDICATOR_LEFT != 0)?;
                        indicators.set("right", flags & f::INDICATOR_RIGHT != 0)?;
                        t.set("indicators", indicators)?;
                        t.set("engine_on", flags & f::ENGINE_ON != 0)?;
                    }
                    // The gear, as `GetVehicleGear` reads it (client only, and only for a car the
                    // game shows with a woken gearbox).
                    let gearbox = br
                        .gearbox
                        .clone()
                        .zip(br.entity_handles.vehicles.get(&v.net_id).copied());
                    drop(br);
                    if let Some((host, handle)) = gearbox
                        && let Some(state) = host.read(handle)
                    {
                        t.set("gear", i64::from(state.gear))?;
                    }
                    Ok(Value::Table(t))
                })?,
            )?;
        }
        // `SetPlayerSeatbelt(on)` (client) and `GetPlayerSeatbelt([playerId])`: a flag on the
        // player's own state bag, for dashboards and scripts. The game has no seatbelt physics.
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            if self.side == ScriptSide::Client {
                globals.set(
                    "SetPlayerSeatbelt",
                    lua.create_function(move |_, on: bool| {
                        let mut br = bridge.lock_recover();
                        let Some(id) = br.local_player.as_ref().map(|l| l.player_id) else {
                            return Ok(false);
                        };
                        br.write_bag(
                            &res,
                            BagTarget::Player(id),
                            SEATBELT_BAG_KEY,
                            BagValue::Bool(on),
                            true,
                        );
                        Ok(true)
                    })?,
                )?;
            }
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetPlayerSeatbelt",
                lua.create_function(move |_, pid: Option<i64>| {
                    let br = bridge.lock_recover();
                    let id = match pid {
                        Some(raw) => match u16::try_from(raw) {
                            Ok(id) => PlayerId(id),
                            Err(_) => return Ok(false),
                        },
                        None => match br.local_player.as_ref() {
                            Some(local) => local.player_id,
                            None => return Ok(false),
                        },
                    };
                    Ok(match br.get_bag(BagTarget::Player(id), SEATBELT_BAG_KEY) {
                        Some(BagValue::Bool(b)) => *b,
                        Some(BagValue::Int(i)) => *i != 0,
                        _ => false,
                    })
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetKnownVehicles",
                lua.create_function(move |lua, ()| {
                    let br = bridge.lock_recover();
                    let ids: Vec<i64> = br
                        .script_vehicles()
                        .iter()
                        .map(|v| i64::from(v.net_id))
                        .collect();
                    lua.create_sequence_from(ids)
                })?,
            )?;
        }
        globals.set(
            "GetModelKey",
            lua.create_function(|_, raw: Value| {
                Ok(parse_lua_hash_u64(raw).map_or(0, |key| key as i64))
            })?,
        )?;
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetShopZones",
                lua.create_function(move |lua, ()| {
                    let zones = Arc::clone(&bridge.lock_recover().shop_zones);
                    let tbl = lua.create_table_with_capacity(zones.len(), 0)?;
                    for (idx, z) in zones.iter().enumerate() {
                        let entry = lua.create_table_with_capacity(0, 7)?;
                        entry.set("id", z.id.as_str())?;
                        entry.set("name", z.name.as_str())?;
                        entry.set("kind", z.kind.as_str())?;
                        entry.set("x", f64::from(z.pos[0]))?;
                        entry.set("y", f64::from(z.pos[1]))?;
                        entry.set("z", f64::from(z.pos[2]))?;
                        entry.set("radius", f64::from(z.radius))?;
                        tbl.set(idx + 1, entry)?;
                    }
                    Ok(tbl)
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetOwnedWeapons",
                lua.create_function(move |lua, ()| {
                    let (weapons, held) = bridge
                        .lock_recover()
                        .local_player
                        .as_ref()
                        .map(|l| (l.weapons.clone(), l.held_weapon))
                        .unwrap_or_default();
                    let tbl = lua.create_table_with_capacity(weapons.len(), 0)?;
                    for (idx, w) in weapons.iter().enumerate() {
                        let entry = lua.create_table_with_capacity(0, 4)?;
                        entry.set("hash", i64::from(w.hash))?;
                        entry.set("group", w.group.as_str())?;
                        entry.set("label", w.label.as_str())?;
                        entry.set("held", held != 0 && w.hash == held)?;
                        tbl.set(idx + 1, entry)?;
                    }
                    Ok(tbl)
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetSelectedWeapon",
                lua.create_function(move |_, ()| {
                    Ok(i64::from(
                        bridge
                            .lock_recover()
                            .local_player
                            .as_ref()
                            .map_or(0, |l| l.held_weapon),
                    ))
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "SelectWeapon",
                lua.create_function(move |_, raw: Value| {
                    let item = match raw {
                        Value::Nil => 0,
                        other => match parse_lua_hash_u32(other) {
                            Some(h) => h,
                            None => return Ok(false),
                        },
                    };
                    let mut br = bridge.lock_recover();
                    // Only what the snapshot lists (or 0, empty hands) can be drawn.
                    let listed = item == 0
                        || br
                            .local_player
                            .as_ref()
                            .is_some_and(|l| l.weapons.iter().any(|w| w.hash == item));
                    if !listed || br.client_world_ops.len() >= MAX_PENDING_OPS {
                        return Ok(false);
                    }
                    br.client_world_ops
                        .push((Arc::clone(&res), ClientWorldOp::SelectWeapon { item }));
                    Ok(true)
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetCurrentShopZone",
                lua.create_function(move |lua, ()| {
                    let zone = bridge
                        .lock_recover()
                        .local_player
                        .as_ref()
                        .and_then(|l| l.current_shop_zone.clone());
                    let Some(z) = zone else {
                        return Ok(Value::Nil);
                    };
                    let entry = lua.create_table_with_capacity(0, 7)?;
                    entry.set("id", z.id.as_str())?;
                    entry.set("name", z.name.as_str())?;
                    entry.set("kind", z.kind.as_str())?;
                    entry.set("x", f64::from(z.pos[0]))?;
                    entry.set("y", f64::from(z.pos[1]))?;
                    entry.set("z", f64::from(z.pos[2]))?;
                    entry.set("radius", f64::from(z.radius))?;
                    Ok(Value::Table(entry))
                })?,
            )?;
        }
        // Map blips: `AddBlipForCoord`, `RemoveBlip` and the FiveM blip setters (`blip_lua`).
        blip_lua::install(lua, &globals, &res_arc, &self.bridge)?;
        // Per-frame drawing natives (client only, see `draw_lua`). After the blips: its text
        // components also feed a blip name command that is open.
        if self.side == ScriptSide::Client {
            draw_lua::install(&globals, lua, &res_arc, &self.draw)?;
            // `GetPlayerLanguage()` -> the player's language tag (`pl-PL`, `pt-BR`), or `en-US`
            // when the host could not read it. Client only: servers have no player language.
            let bridge = self.bridge.clone();
            globals.set(
                "GetPlayerLanguage",
                lua.create_function(move |_, ()| {
                    let br = bridge.lock_recover();
                    Ok(br
                        .player_language
                        .clone()
                        .unwrap_or_else(|| language_tag::DEFAULT_PLAYER_LANGUAGE.to_owned()))
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "ShowNotification",
                lua.create_function(move |_, text: String| {
                    let mut br = bridge.lock_recover();
                    if br.hud_notices.len() < MAX_PENDING_OPS {
                        br.hud_notices
                            .push((Arc::clone(&res), HudNotice::text(&text), false));
                    }
                    Ok(())
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "Notify",
                lua.create_function(move |_, v: Value| {
                    let Some(notice) = lua_notice(&v) else {
                        return Ok(());
                    };
                    let mut br = bridge.lock_recover();
                    if br.hud_notices.len() < MAX_PENDING_OPS {
                        br.hud_notices.push((Arc::clone(&res), notice, false));
                    }
                    Ok(())
                })?,
            )?;
        }
        {
            let res = Arc::clone(&res_arc);
            let bridge = self.bridge.clone();
            globals.set(
                "ShowHelpText",
                lua.create_function(move |_, text: String| {
                    let mut br = bridge.lock_recover();
                    if br.hud_notices.len() < MAX_PENDING_OPS {
                        br.hud_notices
                            .push((Arc::clone(&res), HudNotice::text(&text), true));
                    }
                    Ok(())
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetPlayerRoutingBucket",
                lua.create_function(move |_, raw_pid: i64| {
                    let Ok(pid) = u16::try_from(raw_pid) else {
                        return Ok(0i64);
                    };
                    let bucket = bridge
                        .lock_recover()
                        .player_buckets
                        .get(&PlayerId(pid))
                        .copied()
                        .unwrap_or(0);
                    Ok(i64::from(bucket))
                })?,
            )?;
        }

        // 11b. Server-only bindings: routing bucket mutations (`SEC-25`), verified player identity
        //      (`SEC-05`), parameterized SQLite (`SEC-03`), webhooks, and server-authoritative economy.
        if self.side == ScriptSide::Server {
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "NotifyPlayer",
                    lua.create_function(move |_, (target, v): (Value, Value)| {
                        // -1 (or nothing) is every player, as TriggerClientEvent counts.
                        let Some(target) = notice_target(&target) else {
                            return Ok(false);
                        };
                        let Some(notice) = lua_notice(&v) else {
                            return Ok(false);
                        };
                        let mut br = bridge.lock_recover();
                        Ok(br.queue_event(OutboundEvent::Client {
                            resource: res.to_string(),
                            name: EVENT_NOTIFY.to_owned(),
                            target,
                            args: notice.to_args(),
                        }))
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetPlayerRoutingBucket",
                    lua.create_function(move |_, (raw_pid, raw_bucket): (i64, i64)| {
                        let Ok(pid) = u16::try_from(raw_pid) else {
                            return Ok(());
                        };
                        let Ok(bucket) = u32::try_from(raw_bucket) else {
                            return Ok(());
                        };
                        let player_id = PlayerId(pid);
                        if !player_id.is_valid() {
                            return Ok(());
                        }
                        let mut br = bridge.lock_recover();
                        br.check_capability(&res, ResourceCapability::RoutingBuckets)?;
                        br.player_buckets.insert(player_id, bucket);
                        if br.routing_bucket_ops.len() < MAX_PENDING_OPS {
                            br.routing_bucket_ops.push((
                                Arc::clone(&res),
                                RoutingBucketOp::Player(player_id, bucket),
                            ));
                        }
                        Ok(())
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetEntityRoutingBucket",
                    lua.create_function(move |_, (raw_nid, raw_bucket): (i64, i64)| {
                        let Ok(nid) = u32::try_from(raw_nid) else {
                            return Ok(());
                        };
                        let Ok(bucket) = u32::try_from(raw_bucket) else {
                            return Ok(());
                        };
                        let net_id = NetEntityId(nid);
                        if !net_id.is_valid() {
                            return Ok(());
                        }
                        let mut br = bridge.lock_recover();
                        br.check_capability(&res, ResourceCapability::RoutingBuckets)?;
                        if br.routing_bucket_ops.len() < MAX_PENDING_OPS {
                            br.routing_bucket_ops
                                .push((Arc::clone(&res), RoutingBucketOp::Entity(net_id, bucket)));
                        }
                        Ok(())
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetEntityOrphanMode",
                    lua.create_function(move |_, (raw_nid, raw_mode): (i64, i64)| {
                        let Ok(nid) = u32::try_from(raw_nid) else {
                            return Ok(());
                        };
                        let Some(mode) = EntityOrphanMode::from_i64(raw_mode) else {
                            return Err(mlua::Error::RuntimeError(format!(
                                "SetEntityOrphanMode: invalid orphan mode {raw_mode} (expected 0, 1, or 2)"
                            )));
                        };
                        let net_id = NetEntityId(nid);
                        if !net_id.is_valid() {
                            return Ok(());
                        }
                        let mut br = bridge.lock_recover();
                        if br.world_ops.len() < MAX_PENDING_OPS {
                            br.world_ops.push((
                                Arc::clone(&res),
                                ServerWorldOp::SetEntityOrphanMode { net_id, mode },
                            ));
                        }
                        Ok(())
                    })?,
                )?;
            }
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "GetPlayerIdentifier",
                    lua.create_function(move |lua, (raw_pid, index): (Value, Option<Value>)| {
                        let Some(pid) = identifier_player(raw_pid) else {
                            return Ok(Value::Nil);
                        };
                        // FiveM's `GetPlayerIdentifier(src, i)` counts from 0; without `i` it is
                        // the first, the `cta:<hex>` identity.
                        let index = match index {
                            None | Some(Value::Nil) => 0,
                            Some(v) => match lua_whole(&v) {
                                Some(i) if i >= 0 => i as usize,
                                _ => return Ok(Value::Nil),
                            },
                        };
                        let id = identifiers_of(&bridge.lock_recover(), pid)
                            .into_iter()
                            .nth(index);
                        match id {
                            Some(id) => Ok(Value::String(lua.create_string(id)?)),
                            None => Ok(Value::Nil),
                        }
                    })?,
                )?;
            }
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "GetPlayerIdentifiers",
                    lua.create_function(move |lua, raw_pid: Value| {
                        let tbl = lua.create_table()?;
                        let Some(pid) = identifier_player(raw_pid) else {
                            return Ok(tbl);
                        };
                        let ids = identifiers_of(&bridge.lock_recover(), pid);
                        for (idx, id) in ids.into_iter().enumerate() {
                            tbl.set(idx + 1, id)?;
                        }
                        Ok(tbl)
                    })?,
                )?;
            }
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "GetNumPlayerIdentifiers",
                    lua.create_function(move |_, raw_pid: Value| {
                        let Some(pid) = identifier_player(raw_pid) else {
                            return Ok(0i64);
                        };
                        Ok(identifiers_of(&bridge.lock_recover(), pid).len() as i64)
                    })?,
                )?;
            }
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "GetPlayerIdentifierByType",
                    lua.create_function(move |lua, (raw_pid, kind): (Value, Option<String>)| {
                        let (Some(pid), Some(kind)) = (identifier_player(raw_pid), kind) else {
                            return Ok(Value::Nil);
                        };
                        let kind = kind.trim().trim_end_matches(':').to_ascii_lowercase();
                        if kind.is_empty() {
                            return Ok(Value::Nil);
                        }
                        let ids = identifiers_of(&bridge.lock_recover(), pid);
                        let of = |t: &str| {
                            ids.iter()
                                .find(|id| {
                                    id.split_once(':')
                                        .is_some_and(|(k, _)| k.eq_ignore_ascii_case(t))
                                })
                                .cloned()
                        };
                        // FiveM's `license`/`license2` (Rockstar licence) is, here, the player's
                        // stable `cta:` identity under that name, as the compat resource gives it.
                        let id = of(&kind).or_else(|| {
                            matches!(kind.as_str(), "license" | "license2").then(|| {
                                of("cta").map(|c| {
                                    let rest = c
                                        .split_once(':')
                                        .map_or(c.as_str(), |(_, v)| v);
                                    format!("{kind}:{rest}")
                                })
                            })?
                        });
                        match id {
                            Some(id) => Ok(Value::String(lua.create_string(id)?)),
                            None => Ok(Value::Nil),
                        }
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                let regs = local_handlers.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "DbQuery",
                    lua.create_function(move |lua, (sql, params): (String, Option<Table>)| {
                        wd.check_budget()?;
                        {
                            let br = bridge.lock_recover();
                            br.check_capability(&res, ResourceCapability::Db)?;
                        }
                        {
                            let mut r = regs.lock_recover();
                            if r.db_calls_remaining == 0 {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "maximum DB calls per tick ({MAX_DB_CALLS_PER_TURN}) exceeded"
                                )));
                            }
                            r.db_calls_remaining -= 1;
                        }
                        let bound = lua_table_to_db_params(params)?;
                        validate_resource_sql(&res, &sql, bound.len(), true)
                            .map_err(mlua::Error::RuntimeError)?;
                        let db = bridge.lock_recover().db_bridge.clone().ok_or_else(|| {
                            mlua::Error::RuntimeError(
                                "database bridge is not available on this server".to_owned(),
                            )
                        })?;
                        let rows = {
                            let _io = crate::sandbox::pause_watchdog_for_io();
                            db.query(&res, &sql, &bound)
                        };
                        let rows = rows.map_err(mlua::Error::RuntimeError)?;
                        wd.check_budget()?;
                        db_rows_to_lua_table(lua, rows)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                let regs = local_handlers.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "DbExecute",
                    lua.create_function(move |_, (sql, params): (String, Option<Table>)| {
                        wd.check_budget()?;
                        {
                            let br = bridge.lock_recover();
                            br.check_capability(&res, ResourceCapability::Db)?;
                        }
                        {
                            let mut r = regs.lock_recover();
                            if r.db_calls_remaining == 0 {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "maximum DB calls per tick ({MAX_DB_CALLS_PER_TURN}) exceeded"
                                )));
                            }
                            r.db_calls_remaining -= 1;
                        }
                        let bound = lua_table_to_db_params(params)?;
                        validate_resource_sql(&res, &sql, bound.len(), false)
                            .map_err(mlua::Error::RuntimeError)?;
                        let db = bridge.lock_recover().db_bridge.clone().ok_or_else(|| {
                            mlua::Error::RuntimeError(
                                "database bridge is not available on this server".to_owned(),
                            )
                        })?;
                        let affected = {
                            let _io = crate::sandbox::pause_watchdog_for_io();
                            db.execute(&res, &sql, &bound)
                        };
                        let affected = affected.map_err(mlua::Error::RuntimeError)?;
                        wd.check_budget()?;
                        Ok(i64::try_from(affected).unwrap_or(i64::MAX))
                    })?,
                )?;
            }
            {
                // Atomic multi-statement SQLite transaction confined to this resource's own
                // `res_<sanitized>__*` namespace: either every statement commits or none does.
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                let regs = local_handlers.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "DbTransaction",
                    lua.create_function(move |lua, list: Table| {
                        const MAX_TRANSACTION_STATEMENTS: usize = 64;
                        wd.check_budget()?;
                        {
                            let br = bridge.lock_recover();
                            br.check_capability(&res, ResourceCapability::Db)?;
                        }
                        {
                            let mut r = regs.lock_recover();
                            if r.db_calls_remaining == 0 {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "maximum DB calls per tick ({MAX_DB_CALLS_PER_TURN}) exceeded"
                                )));
                            }
                            r.db_calls_remaining -= 1;
                        }
                        let mut steps = Vec::new();
                        for entry in list.sequence_values::<Table>() {
                            let entry = entry?;
                            if steps.len() >= MAX_TRANSACTION_STATEMENTS {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "DbTransaction holds at most {MAX_TRANSACTION_STATEMENTS} statements"
                                )));
                            }
                            let sql: String = entry.raw_get(1)?;
                            let bound = lua_table_to_db_params(entry.raw_get::<Option<Table>>(2)?)?;
                            validate_resource_sql(&res, &sql, bound.len(), false)
                                .map_err(mlua::Error::RuntimeError)?;
                            steps.push((sql, bound, false));
                        }
                        if steps.is_empty() {
                            return lua.create_table();
                        }
                        let db = bridge.lock_recover().db_bridge.clone().ok_or_else(|| {
                            mlua::Error::RuntimeError(
                                "database bridge is not available on this server".to_owned(),
                            )
                        })?;
                        let outcome = {
                            let _io = crate::sandbox::pause_watchdog_for_io();
                            db.execute_transaction(&res, steps)
                        };
                        let results = outcome.map_err(mlua::Error::RuntimeError)?;
                        wd.check_budget()?;
                        let out = lua.create_table()?;
                        for (idx, (affected, _rowid)) in results.into_iter().enumerate() {
                            out.raw_set(idx + 1, i64::try_from(affected).unwrap_or(i64::MAX))?;
                        }
                        Ok(out)
                    })?,
                )?;
            }
            {
                // FiveM-style MySQL calls (oxmysql / mysql-async / ghmattimysql shapes, used by
                // `@americasm-mysql/lib/MySQL.lua`): MySQL dialect in, shared `res_mysql__*`
                // tables, the same validation, budget and capability as DbQuery / DbExecute.
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                let regs = local_handlers.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "MySqlExecute",
                    lua.create_function(move |lua, (sql, params): (String, Option<Table>)| {
                        wd.check_budget()?;
                        {
                            let br = bridge.lock_recover();
                            br.check_capability(&res, ResourceCapability::Db)?;
                        }
                        {
                            let mut r = regs.lock_recover();
                            if r.db_calls_remaining == 0 {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "maximum DB calls per tick ({MAX_DB_CALLS_PER_TURN}) exceeded"
                                )));
                            }
                            r.db_calls_remaining -= 1;
                        }
                        if sql.len() > MAX_DB_SQL_LEN {
                            return Err(mlua::Error::RuntimeError(format!(
                                "MySQL: SQL statement length {} exceeds limit {MAX_DB_SQL_LEN}",
                                sql.len()
                            )));
                        }
                        let params = lua_table_to_mysql_params(params)?;
                        // `ALTER TABLE ... MODIFY / CHANGE`: the bridge rebuilds the table in one
                        // transaction (every statement validated there).
                        if let Some(change) = mysql_compat::translate_mysql_column_change(&sql) {
                            let change = change
                                .map_err(|e| mlua::Error::RuntimeError(format!("MySQL: {e}")))?;
                            let db = bridge.lock_recover().db_bridge.clone().ok_or_else(|| {
                                mlua::Error::RuntimeError(
                                    "database bridge is not available on this server".to_owned(),
                                )
                            })?;
                            let outcome = {
                                let _io = crate::sandbox::pause_watchdog_for_io();
                                db.change_column(MYSQL_SHARED_RESOURCE, &change)
                            };
                            outcome
                                .map_err(|e| mlua::Error::RuntimeError(format!("MySQL: {e}")))?;
                            wd.check_budget()?;
                            return mysql_outcome_to_lua(lua, MySqlOutcome::Changed(0));
                        }
                        let t = mysql_compat::translate_mysql(&sql, &params)
                            .map_err(|e| mlua::Error::RuntimeError(format!("MySQL: {e}")))?;
                        validate_resource_sql(
                            MYSQL_SHARED_RESOURCE,
                            &t.sql,
                            t.params.len(),
                            t.verb.is_query(),
                        )
                        .map_err(|e| mlua::Error::RuntimeError(format!("MySQL: {e}")))?;
                        let db = bridge.lock_recover().db_bridge.clone().ok_or_else(|| {
                            mlua::Error::RuntimeError(
                                "database bridge is not available on this server".to_owned(),
                            )
                        })?;
                        let outcome = {
                            let _io = crate::sandbox::pause_watchdog_for_io();
                            match t.verb {
                                MySqlVerb::Select => db
                                    .query(MYSQL_SHARED_RESOURCE, &t.sql, &t.params)
                                    .map(MySqlOutcome::Rows),
                                MySqlVerb::Insert => db
                                    .execute_insert(
                                        MYSQL_SHARED_RESOURCE,
                                        &t.sql,
                                        &t.params,
                                        t.main_table.as_deref().unwrap_or_default(),
                                    )
                                    .map(|(affected, id)| MySqlOutcome::Inserted(affected, id)),
                                _ => db
                                    .execute(MYSQL_SHARED_RESOURCE, &t.sql, &t.params)
                                    .map(MySqlOutcome::Changed),
                            }
                        };
                        let outcome = outcome
                            .map_err(|e| mlua::Error::RuntimeError(format!("MySQL: {e}")))?;
                        wd.check_budget()?;
                        mysql_outcome_to_lua(lua, outcome)
                    })?,
                )?;
            }
            {
                // `MySQL.transaction`: every statement commits or none does. One DB call per
                // transaction, translated and validated whole before the first statement runs.
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                let regs = local_handlers.clone();
                let wd = Arc::clone(watchdog);
                globals.set(
                    "MySqlTransaction",
                    lua.create_function(move |_, list: Table| {
                        const MAX_TRANSACTION_STATEMENTS: usize = 64;
                        wd.check_budget()?;
                        {
                            let br = bridge.lock_recover();
                            br.check_capability(&res, ResourceCapability::Db)?;
                        }
                        {
                            let mut r = regs.lock_recover();
                            if r.db_calls_remaining == 0 {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "maximum DB calls per tick ({MAX_DB_CALLS_PER_TURN}) exceeded"
                                )));
                            }
                            r.db_calls_remaining -= 1;
                        }
                        let mut steps = Vec::new();
                        for entry in list.sequence_values::<Table>() {
                            let entry = entry?;
                            if steps.len() >= MAX_TRANSACTION_STATEMENTS {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "MySQL: a transaction holds at most {MAX_TRANSACTION_STATEMENTS} statements"
                                )));
                            }
                            let sql: String = entry.raw_get(1)?;
                            if sql.len() > MAX_DB_SQL_LEN {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "MySQL: SQL statement length {} exceeds limit {MAX_DB_SQL_LEN}",
                                    sql.len()
                                )));
                            }
                            let params = lua_table_to_mysql_params(entry.raw_get::<Option<Table>>(2)?)?;
                            steps.push((sql, params));
                        }
                        if steps.is_empty() {
                            return Ok(true);
                        }
                        let translated = mysql_compat::translate_mysql_transaction(&steps)
                            .map_err(|e| mlua::Error::RuntimeError(format!("MySQL: {e}")))?;
                        for t in &translated {
                            validate_resource_sql(
                                MYSQL_SHARED_RESOURCE,
                                &t.sql,
                                t.params.len(),
                                t.verb.is_query(),
                            )
                            .map_err(|e| mlua::Error::RuntimeError(format!("MySQL: {e}")))?;
                        }
                        let db = bridge
                            .lock_recover()
                            .db_bridge
                            .clone()
                            .ok_or_else(|| {
                                mlua::Error::RuntimeError(
                                    "database bridge is not available on this server".to_owned(),
                                )
                            })?;
                        let outcome = {
                            let _io = crate::sandbox::pause_watchdog_for_io();
                            db.execute_transaction(
                                MYSQL_SHARED_RESOURCE,
                                translated
                                    .into_iter()
                                    .map(|t| {
                                        let query = t.verb.is_query();
                                        (t.sql, t.params, query)
                                    })
                                    .collect(),
                            )
                        };
                        outcome.map_err(|e| mlua::Error::RuntimeError(format!("MySQL: {e}")))?;
                        wd.check_budget()?;
                        Ok(true)
                    })?,
                )?;
            }
            {
                // `.sql` files shipped by FiveM resources, split and made safe to run again.
                let wd = Arc::clone(watchdog);
                globals.set(
                    "MySqlPrepareDump",
                    lua.create_function(move |lua, text: mlua::LuaString| {
                        wd.check_budget()?;
                        let bytes = text.as_bytes();
                        let dump =
                            mysql_compat::prepare_mysql_dump(&String::from_utf8_lossy(&bytes));
                        wd.check_budget()?;
                        let statements =
                            lua.create_table_with_capacity(dump.statements.len(), 0)?;
                        for (idx, s) in dump.statements.into_iter().enumerate() {
                            statements.raw_set(idx + 1, s)?;
                        }
                        let notes = lua.create_table_with_capacity(dump.notes.len(), 0)?;
                        for (idx, n) in dump.notes.into_iter().enumerate() {
                            notes.raw_set(idx + 1, n)?;
                        }
                        Ok((statements, notes))
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                let results = self.bridge.lock_recover().http_results.clone();
                let next_cb_id = Arc::new(std::sync::atomic::AtomicU64::new(1));
                // Internal handler that runs the waiting callback when its answer arrives.
                {
                    let handler = lua.create_function(
                        |lua,
                         (id, status, body, headers, err): (
                            i64,
                            i64,
                            Value,
                            Value,
                            Value,
                        )| {
                            let Ok(cbs) = lua.named_registry_value::<Table>(HTTP_CALLBACKS_REGISTRY)
                            else {
                                return Ok(());
                            };
                            let Ok(cb) = cbs.raw_get::<Function>(id) else {
                                return Ok(());
                            };
                            cbs.raw_set(id, Value::Nil)?;
                            cb.call::<()>((status, body, headers, err))
                        },
                    )?;
                    let key = lua.create_registry_value(handler)?;
                    local_handlers
                        .lock_recover()
                        .event_handlers
                        .entry(EVENT_HTTP_RESPONSE.to_owned())
                        .or_default()
                        .push(key);
                }
                globals.set(
                    "PerformHttpRequest",
                    lua.create_function(
                        move |lua,
                              (url, a2, a3, a4, a5): (String, Value, Value, Value, Value)| {
                            let http = {
                                let br = bridge.lock_recover();
                                br.check_capability(&res, ResourceCapability::Http)?;
                                br.http_bridge.clone()
                            };
                            let disabled = "outbound webhooks are disabled on this server";
                            // FiveM form `PerformHttpRequest(url, cb, method, data, headers)`
                            // when the second argument is a function, else the queued form
                            // `PerformHttpRequest(url, method, body, headers)`.
                            let (callback, method, body, headers) = match a2 {
                                Value::Function(f) => (Some(f), a3, a4, a5),
                                other => (None, other, a3, a4),
                            };
                            let opt_str = |v: Value, what: &str| -> mlua::Result<Option<String>> {
                                match v {
                                    Value::Nil => Ok(None),
                                    Value::String(s) => Ok(Some(s.to_str()?.to_owned())),
                                    Value::Integer(i) => Ok(Some(i.to_string())),
                                    Value::Number(n) => Ok(Some(n.to_string())),
                                    _ => Err(mlua::Error::RuntimeError(format!(
                                        "PerformHttpRequest {what} must be a string"
                                    ))),
                                }
                            };
                            let method_arg = opt_str(method, "method")?;
                            let body_str = opt_str(body, "body")?.unwrap_or_default();
                            let mut hdrs: Vec<(String, String)> = Vec::new();
                            let header_err = match headers {
                                Value::Nil => None,
                                Value::Table(tbl) => {
                                    let mut err = None;
                                    for pair in tbl.pairs::<String, String>() {
                                        if hdrs.len() >= 16 {
                                            err = Some("too many webhook headers (max 16)");
                                            break;
                                        }
                                        match pair {
                                            Ok(kv) => hdrs.push(kv),
                                            Err(_) => {
                                                err = Some(
                                                    "webhook headers must be string key/value pairs",
                                                );
                                                break;
                                            }
                                        }
                                    }
                                    err
                                }
                                _ => Some("webhook headers must be a table"),
                            };
                            let Some(cb) = callback else {
                                let Some(http) = http else {
                                    return Ok((Value::Boolean(false), Value::String(lua.create_string(disabled)?)));
                                };
                                if let Some(err) = header_err {
                                    return Ok((Value::Boolean(false), Value::String(lua.create_string(err)?)));
                                }
                                let method_str = method_arg.unwrap_or_else(|| "POST".to_owned());
                                return match http.perform_request(&res, &url, &method_str, &body_str, &hdrs) {
                                    Ok(msg) => Ok((Value::Boolean(true), Value::String(lua.create_string(msg)?))),
                                    Err(err) => Ok((Value::Boolean(false), Value::String(lua.create_string(err)?))),
                                };
                            };
                            let fail = |msg: &str| -> mlua::Result<(Value, Value)> {
                                Ok((Value::Nil, Value::String(lua.create_string(msg)?)))
                            };
                            let Some(http) = http else {
                                return fail(disabled);
                            };
                            if let Some(err) = header_err {
                                return fail(err);
                            }
                            let cbs: Table = match lua.named_registry_value::<Table>(HTTP_CALLBACKS_REGISTRY) {
                                Ok(t) => t,
                                Err(_) => {
                                    let t = lua.create_table()?;
                                    lua.set_named_registry_value(HTTP_CALLBACKS_REGISTRY, &t)?;
                                    t
                                }
                            };
                            let pending = cbs.pairs::<Value, Value>().count();
                            if pending >= MAX_PENDING_HTTP_CALLBACKS {
                                return fail("too many HTTP requests waiting for an answer (max 32)");
                            }
                            let id = next_cb_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Ok(lua_id) = i64::try_from(id) else {
                                return fail("HTTP request id overflow");
                            };
                            let method_str = method_arg.unwrap_or_else(|| "GET".to_owned());
                            let sink = Arc::clone(&results);
                            let owner = Arc::clone(&res);
                            let done = Box::new(move |resp: HttpResponse| {
                                sink.lock_recover().push_back((owner, id, resp));
                            });
                            match http.request(&res, &url, &method_str, &body_str, &hdrs, done) {
                                Ok(()) => {
                                    cbs.raw_set(lua_id, cb)?;
                                    Ok((Value::Integer(lua_id), Value::Nil))
                                }
                                Err(err) => fail(&err),
                            }
                        },
                    )?,
                )?;
            }
            // Server-only outbound WebSocket client: `WebSocketConnect(url, headers)`,
            // `WebSocketSend(id, data, isBinary)` and `WebSocketClose(id, code, reason)`.
            // Same opt-in as `PerformHttpRequest` (http capability) plus `websocket_allowed_hosts`.
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "WebSocketConnect",
                    lua.create_function(move |lua, (url, headers): (String, Option<Table>)| {
                        let ws = {
                            let br = bridge.lock_recover();
                            br.check_capability(&res, ResourceCapability::Http)?;
                            br.websocket_bridge.clone()
                        };
                        let fail = |msg: &str| -> mlua::Result<(Value, Value)> {
                            Ok((Value::Nil, Value::String(lua.create_string(msg)?)))
                        };
                        let Some(ws) = ws else {
                            return fail("outbound WebSockets are disabled on this server");
                        };
                        let mut hdrs: Vec<(String, String)> = Vec::new();
                        if let Some(tbl) = headers {
                            for pair in tbl.pairs::<String, String>() {
                                if hdrs.len() >= MAX_WEBSOCKET_HEADERS {
                                    return fail("too many WebSocket headers (max 16)");
                                }
                                match pair {
                                    Ok(kv) => hdrs.push(kv),
                                    Err(_) => {
                                        return fail(
                                            "WebSocket headers must be string key/value pairs",
                                        );
                                    }
                                }
                            }
                        }
                        match ws.connect(&res, &url, &hdrs) {
                            Ok(id) => Ok((
                                Value::Integer(i64::try_from(id).unwrap_or(i64::MAX)),
                                Value::Nil,
                            )),
                            Err(err) => fail(&err),
                        }
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "WebSocketSend",
                    lua.create_function(
                        move |_, (id, data, binary): (i64, mlua::LuaString, Option<bool>)| {
                            let ws = bridge.lock_recover().websocket_bridge.clone();
                            let Some(ws) = ws else {
                                return Ok((
                                    false,
                                    Some("outbound WebSockets are disabled on this server".to_owned()),
                                ));
                            };
                            let Ok(id) = u64::try_from(id) else {
                                return Ok((false, Some("unknown WebSocket id".to_owned())));
                            };
                            let bytes = data.as_bytes();
                            let binary = binary.unwrap_or(false);
                            if !binary && std::str::from_utf8(&bytes).is_err() {
                                return Ok((
                                    false,
                                    Some("text messages must be valid UTF-8 (pass isBinary = true)".to_owned()),
                                ));
                            }
                            match ws.send(&res, id, &bytes, binary) {
                                Ok(()) => Ok((true, None)),
                                Err(err) => Ok((false, Some(err))),
                            }
                        },
                    )?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "WebSocketClose",
                    lua.create_function(
                        move |_, (id, code, reason): (i64, Option<i64>, Option<String>)| {
                            let ws = bridge.lock_recover().websocket_bridge.clone();
                            let Some(ws) = ws else {
                                return Ok((
                                    false,
                                    Some("outbound WebSockets are disabled on this server".to_owned()),
                                ));
                            };
                            let Ok(id) = u64::try_from(id) else {
                                return Ok((false, Some("unknown WebSocket id".to_owned())));
                            };
                            let code = code.unwrap_or(1000);
                            let code = match u16::try_from(code) {
                                Ok(c) if c == 1000 || (3000..=4999).contains(&c) => c,
                                _ => {
                                    return Ok((
                                        false,
                                        Some("close code must be 1000 or 3000-4999".to_owned()),
                                    ));
                                }
                            };
                            let reason = reason.unwrap_or_default();
                            match ws.close(&res, id, code, &reason) {
                                Ok(()) => Ok((true, None)),
                                Err(err) => Ok((false, Some(err))),
                            }
                        },
                    )?,
                )?;
            }
            // Server-only native Economy bindings (`GetPlayerMoney`, `SetPlayerMoney`,
            // `AddPlayerMoney`, `RemovePlayerMoney`, `TransferPlayerMoney`).
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "GetPlayerMoney",
                    lua.create_function(move |lua, (raw_src, account): (Value, String)| {
                        let pid = match parse_lua_player_id(raw_src) {
                            Ok(p) => p,
                            Err(err) => {
                                return Ok((Value::Nil, Value::String(lua.create_string(err)?)));
                            }
                        };
                        let acct = match validate_economy_account_name(&account) {
                            Ok(a) => a,
                            Err(err) => {
                                return Ok((Value::Nil, Value::String(lua.create_string(err)?)));
                            }
                        };
                        let Some(econ) = bridge.lock_recover().economy_bridge.clone() else {
                            return Ok((
                                Value::Nil,
                                Value::String(lua.create_string(
                                    "economy bridge is not available on this server",
                                )?),
                            ));
                        };
                        match econ.get_money(pid, &acct) {
                            Ok(bal) => Ok((Value::Integer(bal), Value::Nil)),
                            Err(err) => Ok((Value::Nil, Value::String(lua.create_string(err)?))),
                        }
                    })?,
                )?;
            }
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "SetPlayerMoney",
                    lua.create_function(
                        move |lua, (raw_src, account, raw_amt): (Value, String, Value)| {
                            let pid = match parse_lua_player_id(raw_src) {
                                Ok(p) => p,
                                Err(err) => {
                                    return Ok((false, Value::String(lua.create_string(err)?)));
                                }
                            };
                            let acct = match validate_economy_account_name(&account) {
                                Ok(a) => a,
                                Err(err) => {
                                    return Ok((false, Value::String(lua.create_string(err)?)));
                                }
                            };
                            let amt = match parse_lua_non_neg_int(raw_amt) {
                                Ok(v) => v,
                                Err(err) => {
                                    return Ok((false, Value::String(lua.create_string(err)?)));
                                }
                            };
                            let Some(econ) = bridge.lock_recover().economy_bridge.clone() else {
                                return Ok((
                                    false,
                                    Value::String(lua.create_string(
                                        "economy bridge is not available on this server",
                                    )?),
                                ));
                            };
                            match econ.set_money(pid, &acct, amt) {
                                Ok(bal) => Ok((true, Value::Integer(bal))),
                                Err(err) => Ok((false, Value::String(lua.create_string(err)?))),
                            }
                        },
                    )?,
                )?;
            }
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "AddPlayerMoney",
                    lua.create_function(
                        move |lua, (raw_src, account, raw_delta): (Value, String, Value)| {
                            let pid = match parse_lua_player_id(raw_src) {
                                Ok(p) => p,
                                Err(err) => {
                                    return Ok((false, Value::String(lua.create_string(err)?)));
                                }
                            };
                            let acct = match validate_economy_account_name(&account) {
                                Ok(a) => a,
                                Err(err) => {
                                    return Ok((false, Value::String(lua.create_string(err)?)));
                                }
                            };
                            let delta = match parse_lua_non_neg_int(raw_delta) {
                                Ok(v) => v,
                                Err(err) => {
                                    return Ok((false, Value::String(lua.create_string(err)?)));
                                }
                            };
                            let Some(econ) = bridge.lock_recover().economy_bridge.clone() else {
                                return Ok((
                                    false,
                                    Value::String(lua.create_string(
                                        "economy bridge is not available on this server",
                                    )?),
                                ));
                            };
                            match econ.add_money(pid, &acct, delta) {
                                Ok(bal) => Ok((true, Value::Integer(bal))),
                                Err(err) => Ok((false, Value::String(lua.create_string(err)?))),
                            }
                        },
                    )?,
                )?;
            }
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "RemovePlayerMoney",
                    lua.create_function(
                        move |lua, (raw_src, account, raw_delta): (Value, String, Value)| {
                            let pid = match parse_lua_player_id(raw_src) {
                                Ok(p) => p,
                                Err(err) => {
                                    return Ok((false, Value::String(lua.create_string(err)?)));
                                }
                            };
                            let acct = match validate_economy_account_name(&account) {
                                Ok(a) => a,
                                Err(err) => {
                                    return Ok((false, Value::String(lua.create_string(err)?)));
                                }
                            };
                            let delta = match parse_lua_non_neg_int(raw_delta) {
                                Ok(v) => v,
                                Err(err) => {
                                    return Ok((false, Value::String(lua.create_string(err)?)));
                                }
                            };
                            let Some(econ) = bridge.lock_recover().economy_bridge.clone() else {
                                return Ok((
                                    false,
                                    Value::String(lua.create_string(
                                        "economy bridge is not available on this server",
                                    )?),
                                ));
                            };
                            match econ.remove_money(pid, &acct, delta) {
                                Ok(bal) => Ok((true, Value::Integer(bal))),
                                Err(err) => Ok((false, Value::String(lua.create_string(err)?))),
                            }
                        },
                    )?,
                )?;
            }
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "TransferPlayerMoney",
                    lua.create_function(
                        move |lua,
                              (raw_from, raw_to, account, raw_amt): (
                            Value,
                            Value,
                            String,
                            Value,
                        )| {
                            let from = match parse_lua_player_id(raw_from) {
                                Ok(p) => p,
                                Err(err) => {
                                    return Ok((
                                        false,
                                        Value::String(lua.create_string(err)?),
                                        Value::Nil,
                                    ));
                                }
                            };
                            let to = match parse_lua_player_id(raw_to) {
                                Ok(p) => p,
                                Err(err) => {
                                    return Ok((
                                        false,
                                        Value::String(lua.create_string(err)?),
                                        Value::Nil,
                                    ));
                                }
                            };
                            let acct = match validate_economy_account_name(&account) {
                                Ok(a) => a,
                                Err(err) => {
                                    return Ok((
                                        false,
                                        Value::String(lua.create_string(err)?),
                                        Value::Nil,
                                    ));
                                }
                            };
                            let amt = match parse_lua_non_neg_int(raw_amt) {
                                Ok(v) if v > 0 => v,
                                Ok(_) => {
                                    return Ok((
                                        false,
                                        Value::String(
                                            lua.create_string("transfer amount must be positive")?,
                                        ),
                                        Value::Nil,
                                    ));
                                }
                                Err(err) => {
                                    return Ok((
                                        false,
                                        Value::String(lua.create_string(err)?),
                                        Value::Nil,
                                    ));
                                }
                            };
                            let Some(econ) = bridge.lock_recover().economy_bridge.clone() else {
                                return Ok((
                                    false,
                                    Value::String(lua.create_string(
                                        "economy bridge is not available on this server",
                                    )?),
                                    Value::Nil,
                                ));
                            };
                            match econ.transfer_money(from, to, &acct, amt) {
                                Ok((from_bal, to_bal)) => {
                                    Ok((true, Value::Integer(from_bal), Value::Integer(to_bal)))
                                }
                                Err(err) => {
                                    Ok((false, Value::String(lua.create_string(err)?), Value::Nil))
                                }
                            }
                        },
                    )?,
                )?;
            }
            // `IsPrincipalAceAllowed(principal, object)`: the ACE check for a principal such as
            // `group.admin` or `identifier.cta:<hex>` instead of a connected player.
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "IsPrincipalAceAllowed",
                    lua.create_function(move |_, (principal, object): (String, String)| {
                        let principal = principal.trim();
                        let object = object.trim();
                        if principal.is_empty()
                            || object.is_empty()
                            || principal.len() > 256
                            || object.len() > 256
                        {
                            return Ok(false);
                        }
                        let ace_arc = bridge.lock_recover().ace_engine.clone();
                        Ok(ace_arc
                            .lock_recover()
                            .is_principal_allowed(principal, object))
                    })?,
                )?;
            }
            // `NetworkGetEntityOwner(entity)`: the player whose client simulates the entity (a
            // vehicle's driver, the spawner of a prop), the player for a player ped handle, else -1.
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "NetworkGetEntityOwner",
                    lua.create_function(move |_, raw: Value| {
                        let id = match raw {
                            Value::Integer(i) => i,
                            Value::Number(f) if f.is_finite() => f as i64,
                            _ => return Ok(-1i64),
                        };
                        let Ok(id32) = u32::try_from(id) else {
                            return Ok(-1i64);
                        };
                        let br = bridge.lock_recover();
                        if let Some(owner) = br.entity_owners.get(&id32) {
                            return Ok(if owner.is_valid() {
                                i64::from(owner.0)
                            } else {
                                -1
                            });
                        }
                        if let Ok(pid16) = u16::try_from(id32)
                            && br.player_positions.contains_key(&PlayerId(pid16))
                        {
                            return Ok(i64::from(pid16));
                        }
                        Ok(-1i64)
                    })?,
                )?;
            }
            // `SetPlayerAppearance(playerId, { model, hair, hairColor, beard, eyebrows, top, pants,
            // shoes, accessories })`: changes a player's saved character. Fields left out keep
            // their value; `model` takes a model name or hash.
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetPlayerAppearance",
                    lua.create_function(move |_, (raw_pid, patch): (Value, Table)| {
                        let Ok(target_id) = parse_lua_player_id(raw_pid) else {
                            return Ok(false);
                        };
                        let patch = parse_lua_appearance_patch(&patch);
                        if !target_id.is_valid() || patch.is_empty() {
                            return Ok(false);
                        }
                        let mut br = bridge.lock_recover();
                        if br.world_ops.len() >= MAX_PENDING_OPS {
                            return Ok(false);
                        }
                        br.world_ops.push((
                            Arc::clone(&res),
                            ServerWorldOp::SetPlayerAppearance { target_id, patch },
                        ));
                        Ok(true)
                    })?,
                )?;
            }
            // Server-only V2.0 Native ACE bindings (`IsPlayerAceAllowed`, `AddAce`, `RemoveAce`,
            // `AddPrincipal`, `RemovePrincipal`) and `RegisterServerCallback`.
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "IsPlayerAceAllowed",
                    lua.create_function(move |_, (raw_src, object): (Value, String)| {
                        let pid = match raw_src {
                            Value::Integer(0) => PlayerId::SERVER,
                            Value::Number(0.0) => PlayerId::SERVER,
                            other => match parse_lua_player_id(other) {
                                Ok(p) => p,
                                Err(_) => return Ok(false),
                            },
                        };
                        if pid == PlayerId::SERVER {
                            return Ok(true);
                        }
                        let (cta_id, ace_arc) = {
                            let br = bridge.lock_recover();
                            (
                                br.player_identifiers.get(&pid).cloned(),
                                br.ace_engine.clone(),
                            )
                        };
                        let Some(id) = cta_id else {
                            return Ok(false);
                        };
                        Ok(ace_arc.lock_recover().is_identity_allowed(&id, &object))
                    })?,
                )?;
            }
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "IsPlayerAceDenied",
                    lua.create_function(move |_, (raw_src, object): (Value, String)| {
                        let pid = match raw_src {
                            Value::Integer(0) => PlayerId::SERVER,
                            Value::Number(0.0) => PlayerId::SERVER,
                            other => match parse_lua_player_id(other) {
                                Ok(p) => p,
                                Err(_) => return Ok(false),
                            },
                        };
                        if pid == PlayerId::SERVER {
                            return Ok(false);
                        }
                        let (cta_id, ace_arc) = {
                            let br = bridge.lock_recover();
                            (
                                br.player_identifiers.get(&pid).cloned(),
                                br.ace_engine.clone(),
                            )
                        };
                        let Some(id) = cta_id else {
                            return Ok(false);
                        };
                        Ok(ace_arc
                            .lock_recover()
                            .is_identity_explicitly_denied(&id, &object))
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "AddAce",
                    lua.create_function(
                        move |_, (principal, object, allow): (String, String, bool)| {
                            let mut br = bridge.lock_recover();
                            br.check_capability(&res, ResourceCapability::AceMutate)?;
                            br.ace_engine
                                .lock_recover()
                                .add_ace(&principal, &object, allow, Some(&res))
                                .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                            if br.ace_ops.len() < MAX_PENDING_OPS {
                                br.ace_ops.push(AceOp::AddAce {
                                    resource: Arc::clone(&res),
                                    principal,
                                    object,
                                    allow,
                                });
                            }
                            Ok(true)
                        },
                    )?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "RemoveAce",
                    lua.create_function(move |_, (principal, object): (String, String)| {
                        let mut br = bridge.lock_recover();
                        br.check_capability(&res, ResourceCapability::AceMutate)?;
                        let removed = br.ace_engine.lock_recover().remove_ace(
                            &principal,
                            &object,
                            Some(&res),
                        );
                        if br.ace_ops.len() < MAX_PENDING_OPS {
                            br.ace_ops.push(AceOp::RemoveAce {
                                resource: Arc::clone(&res),
                                principal,
                                object,
                            });
                        }
                        Ok(removed)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "AddPrincipal",
                    lua.create_function(move |_, (child, parent): (String, String)| {
                        let mut br = bridge.lock_recover();
                        br.check_capability(&res, ResourceCapability::AceMutate)?;
                        let added = br
                            .ace_engine
                            .lock_recover()
                            .add_principal(&child, &parent, Some(&res))
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        if br.ace_ops.len() < MAX_PENDING_OPS {
                            br.ace_ops.push(AceOp::AddPrincipal {
                                resource: Arc::clone(&res),
                                child,
                                parent,
                            });
                        }
                        Ok(added)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "RemovePrincipal",
                    lua.create_function(move |_, (child, parent): (String, String)| {
                        let mut br = bridge.lock_recover();
                        br.check_capability(&res, ResourceCapability::AceMutate)?;
                        let removed = br.ace_engine.lock_recover().remove_principal(
                            &child,
                            &parent,
                            Some(&res),
                        );
                        if br.ace_ops.len() < MAX_PENDING_OPS {
                            br.ace_ops.push(AceOp::RemovePrincipal {
                                resource: Arc::clone(&res),
                                child,
                                parent,
                            });
                        }
                        Ok(removed)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                let regs = local_handlers.clone();
                globals.set(
                    "RegisterServerCallback",
                    lua.create_function(move |lua, (name, handler): (String, Function)| {
                        let trimmed = name.trim();
                        if trimmed.is_empty()
                            || trimmed.len() > 64
                            || trimmed.chars().any(char::is_control)
                        {
                            return Err(mlua::Error::RuntimeError(format!(
                                "invalid server callback name '{name}'"
                            )));
                        }
                        let mut r = regs.lock_recover();
                        if !r.server_callbacks.contains_key(trimmed)
                            && r.server_callbacks.len() >= MAX_SERVER_CALLBACKS_PER_VM
                        {
                            return Err(mlua::Error::RuntimeError(format!(
                                "maximum server callbacks per resource ({MAX_SERVER_CALLBACKS_PER_VM}) exceeded"
                            )));
                        }
                        let key = lua.create_registry_value(handler)?;
                        if let Some(old_key) = r.server_callbacks.insert(trimmed.to_owned(), key) {
                            let _ = lua.remove_registry_value(old_key);
                        }
                        let mut br = bridge.lock_recover();
                        if br.server_callback_regs.len() < MAX_PENDING_OPS {
                            br.server_callback_regs
                                .push((Arc::clone(&res), trimmed.to_owned()));
                        }
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "GetSpawnedVehicleState",
                    lua.create_function(move |lua, id: u32| {
                        let br = bridge.lock_recover();
                        br.check_capability(&res, ResourceCapability::EntitySpawn)?;
                        let Some(car) = br.spawned_vehicles.get(&NetEntityId(id)) else {
                            return Ok(None);
                        };
                        if car.resource != res {
                            return Ok(None);
                        }
                        let state = lua.create_table_with_capacity(0, 3)?;
                        let pos = lua.create_table_with_capacity(0, 3)?;
                        pos.set("x", car.pos[0])?;
                        pos.set("y", car.pos[1])?;
                        pos.set("z", car.pos[2])?;
                        state.set("pos", pos)?;
                        state.set("bucket", car.bucket)?;
                        let seats = lua.create_table_with_capacity(0, car.seats.len())?;
                        for &(seat, pid) in &car.seats {
                            seats.set(seat, pid.raw())?;
                        }
                        state.set("seats", seats)?;
                        Ok(Some(state))
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "GetVehicleSeatRevision",
                    lua.create_function(move |_, ()| {
                        let br = bridge.lock_recover();
                        br.check_capability(&res, ResourceCapability::EntitySpawn)?;
                        Ok(br.seat_revisions.get(&res).copied().unwrap_or_default())
                    })?,
                )?;
            }
            // Server-only V2.2 Combat, Weapons, Vehicles & World Door natives:
            // `RevivePlayer`, `SetPlayerHealth`, `GivePlayerWeapon`, `RemovePlayerWeapon`,
            // `SpawnServerVehicle`, `DeleteServerVehicle`, `SetDoorState`.
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "RevivePlayer",
                    lua.create_function(
                        move |_, (raw_target, raw_health): (Value, Option<f64>)| {
                            let Ok(target_id) = parse_lua_player_id(raw_target) else {
                                return Ok(false);
                            };
                            let health = match raw_health {
                                Some(h) if h.is_finite() => (h as f32).clamp(1.0, 200.0),
                                Some(_) => return Ok(false),
                                None => 100.0,
                            };
                            let mut br = bridge.lock_recover();
                            br.player_healths.insert(target_id, health);
                            if br.world_ops.len() < MAX_PENDING_OPS {
                                br.world_ops.push((
                                    Arc::clone(&res),
                                    ServerWorldOp::RevivePlayer { target_id, health },
                                ));
                            }
                            Ok(true)
                        },
                    )?,
                )?;
            }
            // `SetPlayerCoords(playerId, x, y, z[, headingDegrees])`: server-authoritative teleport.
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetPlayerCoords",
                    lua.create_function(
                        move |_,
                              (raw_target, x, y, z, heading_deg): (
                            Value,
                            f64,
                            f64,
                            f64,
                            Option<f64>,
                        )| {
                            let Ok(target_id) = parse_lua_player_id(raw_target) else {
                                return Ok(false);
                            };
                            let pos = [x as f32, y as f32, z as f32];
                            let heading = heading_deg.map(|d| (d as f32).to_radians());
                            if !americasm_scripting::valid_teleport_target(pos, heading) {
                                return Ok(false);
                            }
                            let mut br = bridge.lock_recover();
                            if br.world_ops.len() < MAX_PENDING_OPS {
                                br.world_ops.push((
                                    Arc::clone(&res),
                                    ServerWorldOp::TeleportPlayer {
                                        target_id,
                                        pos,
                                        heading,
                                    },
                                ));
                            }
                            Ok(true)
                        },
                    )?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "DropPlayer",
                    lua.create_function(
                        move |_, (raw_target, raw_reason): (Value, Option<String>)| {
                            let Ok(target_id) = parse_lua_player_id(raw_target) else {
                                return Ok(false);
                            };
                            let clean: String = raw_reason
                                .unwrap_or_default()
                                .chars()
                                .filter(|c| !c.is_control())
                                .take(160)
                                .collect();
                            let reason = if clean.trim().is_empty() {
                                "Disconnected by server".to_owned()
                            } else {
                                clean.trim().to_owned()
                            };
                            let mut br = bridge.lock_recover();
                            if br.world_ops.len() < MAX_PENDING_OPS {
                                br.world_ops.push((
                                    Arc::clone(&res),
                                    ServerWorldOp::DropPlayer { target_id, reason },
                                ));
                            }
                            Ok(true)
                        },
                    )?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "BanPlayer",
                    lua.create_function(
                        move |_, (raw_target, raw_reason): (Value, Option<String>)| {
                            let Ok(target_id) = parse_lua_player_id(raw_target) else {
                                return Ok(false);
                            };
                            let clean: String = raw_reason
                                .unwrap_or_default()
                                .chars()
                                .filter(|c| !c.is_control())
                                .take(160)
                                .collect();
                            let reason = if clean.trim().is_empty() {
                                "Banned by administrator".to_owned()
                            } else {
                                clean.trim().to_owned()
                            };
                            let mut br = bridge.lock_recover();
                            if br.world_ops.len() < MAX_PENDING_OPS {
                                br.world_ops.push((
                                    Arc::clone(&res),
                                    ServerWorldOp::BanPlayer { target_id, reason },
                                ));
                            }
                            Ok(true)
                        },
                    )?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetPlayerHealth",
                    lua.create_function(move |_, (raw_target, raw_health): (Value, f64)| {
                        let Ok(target_id) = parse_lua_player_id(raw_target) else {
                            return Ok(false);
                        };
                        if !raw_health.is_finite() {
                            return Ok(false);
                        }
                        let health = (raw_health as f32).clamp(0.0, 200.0);
                        let mut br = bridge.lock_recover();
                        br.player_healths.insert(target_id, health);
                        if br.world_ops.len() < MAX_PENDING_OPS {
                            br.world_ops.push((
                                Arc::clone(&res),
                                ServerWorldOp::SetPlayerHealth { target_id, health },
                            ));
                        }
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "GivePlayerWeapon",
                    lua.create_function(
                        move |_, (raw_target, raw_weapon, raw_ammo): (Value, Value, Option<Value>)| {
                            let Ok(target_id) = parse_lua_player_id(raw_target) else {
                                return Ok(false);
                            };
                            let Some(weapon_hash) = parse_lua_hash_u32(raw_weapon) else {
                                return Ok(false);
                            };
                            if weapon_hash == 0 {
                                return Ok(false);
                            }
                            let ammo = match raw_ammo {
                                Some(v) => parse_lua_non_neg_int(v).unwrap_or(0).clamp(0, 9999) as u32,
                                None => 0,
                            };
                            let mut br = bridge.lock_recover();
                            if br.world_ops.len() < MAX_PENDING_OPS {
                                br.world_ops.push((
                                    Arc::clone(&res),
                                    ServerWorldOp::GivePlayerWeapon {
                                        target_id,
                                        weapon_hash,
                                        ammo,
                                    },
                                ));
                            }
                            Ok(true)
                        },
                    )?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "RemovePlayerWeapon",
                    lua.create_function(move |_, (raw_target, raw_weapon): (Value, Value)| {
                        let Ok(target_id) = parse_lua_player_id(raw_target) else {
                            return Ok(false);
                        };
                        let Some(weapon_hash) = parse_lua_hash_u32(raw_weapon) else {
                            return Ok(false);
                        };
                        if weapon_hash == 0 {
                            return Ok(false);
                        }
                        let mut br = bridge.lock_recover();
                        if br.world_ops.len() < MAX_PENDING_OPS {
                            br.world_ops.push((
                                Arc::clone(&res),
                                ServerWorldOp::RemovePlayerWeapon {
                                    target_id,
                                    weapon_hash,
                                },
                            ));
                        }
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SpawnServerVehicle",
                    lua.create_function(
                        move |_,
                              (raw_model, x, y, z, heading, raw_opts): (
                            Value,
                            f64,
                            f64,
                            f64,
                            Option<f64>,
                            Option<Table>,
                        )| {
                            let Some(model_hash) = parse_lua_hash_u64(raw_model) else {
                                return Err(mlua::Error::RuntimeError(
                                    "SpawnServerVehicle requires a valid modelHash".to_owned(),
                                ));
                            };
                            let hdg = heading.unwrap_or(0.0);
                            if model_hash == 0
                                || !x.is_finite()
                                || !y.is_finite()
                                || !z.is_finite()
                                || !hdg.is_finite()
                            {
                                return Err(mlua::Error::RuntimeError(
                                    "SpawnServerVehicle requires non-zero modelHash and finite coordinates"
                                        .to_owned(),
                                ));
                            }
                            let opts = parse_lua_spawn_vehicle_opts(raw_opts)?;
                            let mut br = bridge.lock_recover();
                            br.check_capability(&res, ResourceCapability::EntitySpawn)?;
                            let raw_id = br.next_entity_id.max(1);
                            br.next_entity_id = raw_id.wrapping_add(1).max(1);
                            let net_id = NetEntityId(raw_id);
                            // A full queue drops the spawn: say so (0) instead of handing out an
                            // id for a car that will never exist (a garage would mark it "out").
                            if br.world_ops.len() >= MAX_PENDING_OPS {
                                return Ok(0);
                            }
                            br.world_ops.push((
                                Arc::clone(&res),
                                ServerWorldOp::SpawnServerVehicle {
                                    resource: res.to_string(),
                                    net_id,
                                    model_hash,
                                    pos: [x as f32, y as f32, z as f32],
                                    heading: hdg as f32,
                                    opts,
                                },
                            ));
                            Ok(i64::from(raw_id))
                        },
                    )?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "DeleteServerVehicle",
                    lua.create_function(move |_, raw_net_id: Value| {
                        let Ok(id_i64) = parse_lua_non_neg_int(raw_net_id) else {
                            return Ok(false);
                        };
                        let Ok(id_u32) = u32::try_from(id_i64) else {
                            return Ok(false);
                        };
                        if id_u32 == 0 {
                            return Ok(false);
                        }
                        let mut br = bridge.lock_recover();
                        br.check_capability(&res, ResourceCapability::EntitySpawn)?;
                        // Only a queued delete is a delete: callers mark the car stored on true.
                        if br.world_ops.len() >= MAX_PENDING_OPS {
                            return Ok(false);
                        }
                        br.world_ops.push((
                            Arc::clone(&res),
                            ServerWorldOp::DeleteServerVehicle {
                                net_id: NetEntityId(id_u32),
                            },
                        ));
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetVehicleDirt",
                    lua.create_function(move |_, (raw_net_id, level): (Value, f64)| {
                        let Ok(id_u32) = parse_lua_non_neg_int(raw_net_id)
                            .map_err(|_| ())
                            .and_then(|v| u32::try_from(v).map_err(|_| ()))
                        else {
                            return Ok(false);
                        };
                        if id_u32 == 0 || !level.is_finite() {
                            return Ok(false);
                        }
                        let mut br = bridge.lock_recover();
                        br.check_capability(&res, ResourceCapability::EntitySpawn)?;
                        if br.world_ops.len() >= MAX_PENDING_OPS {
                            return Ok(false);
                        }
                        br.world_ops.push((
                            Arc::clone(&res),
                            ServerWorldOp::SetVehicleDirt {
                                net_id: NetEntityId(id_u32),
                                level: (level as f32).clamp(0.0, 15.0),
                            },
                        ));
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetDoorState",
                    lua.create_function(
                        move |_, (raw_door, locked, open_ratio): (Value, bool, Option<f64>)| {
                            let Some(door_hash) = parse_lua_hash_u32(raw_door) else {
                                return Ok(false);
                            };
                            if door_hash == 0 {
                                return Ok(false);
                            }
                            let ratio = match open_ratio {
                                Some(v) if v.is_finite() => (v as f32).clamp(0.0, 1.0),
                                _ => 0.0,
                            };
                            let mut br = bridge.lock_recover();
                            if br.world_ops.len() < MAX_PENDING_OPS {
                                br.world_ops.push((
                                    Arc::clone(&res),
                                    ServerWorldOp::SetDoorState {
                                        door_hash,
                                        locked,
                                        open_ratio: ratio,
                                    },
                                ));
                            }
                            Ok(true)
                        },
                    )?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SpawnWorldProp",
                    lua.create_function(
                        move |_,
                              (raw_model, x, y, z, heading, raw_opts): (
                            Value,
                            f64,
                            f64,
                            f64,
                            Option<f64>,
                            Option<Table>,
                        )| {
                            let Some(model_hash) = parse_lua_hash_u64(raw_model) else {
                                return Err(mlua::Error::RuntimeError(
                                    "SpawnWorldProp requires a valid modelHash".to_owned(),
                                ));
                            };
                            let hdg = heading.unwrap_or(0.0);
                            if model_hash == 0
                                || !x.is_finite()
                                || !y.is_finite()
                                || !z.is_finite()
                                || !hdg.is_finite()
                            {
                                return Err(mlua::Error::RuntimeError(
                                    "SpawnWorldProp requires non-zero modelHash and finite coordinates"
                                        .to_owned(),
                                ));
                            }
                            let opts = parse_lua_spawn_world_prop_opts(raw_opts)?;
                            let mut br = bridge.lock_recover();
                            br.check_capability(&res, ResourceCapability::EntitySpawn)?;
                            let raw_id = br.next_entity_id.max(1);
                            br.next_entity_id = raw_id.wrapping_add(1).max(1);
                            let net_id = NetEntityId(raw_id);
                            if br.world_ops.len() < MAX_PENDING_OPS {
                                br.world_ops.push((
                                    Arc::clone(&res),
                                    ServerWorldOp::SpawnWorldProp {
                                        resource: res.to_string(),
                                        net_id,
                                        model_hash,
                                        pos: [x as f32, y as f32, z as f32],
                                        heading: hdg as f32,
                                        opts,
                                    },
                                ));
                            }
                            Ok(i64::from(raw_id))
                        },
                    )?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "DeleteWorldProp",
                    lua.create_function(move |_, raw_net_id: Value| {
                        let Ok(id_i64) = parse_lua_non_neg_int(raw_net_id) else {
                            return Ok(false);
                        };
                        let Ok(id_u32) = u32::try_from(id_i64) else {
                            return Ok(false);
                        };
                        if id_u32 == 0 {
                            return Ok(false);
                        }
                        let mut br = bridge.lock_recover();
                        br.check_capability(&res, ResourceCapability::EntitySpawn)?;
                        if br.world_ops.len() < MAX_PENDING_OPS {
                            br.world_ops.push((
                                Arc::clone(&res),
                                ServerWorldOp::DeleteWorldProp {
                                    net_id: NetEntityId(id_u32),
                                },
                            ));
                        }
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SpawnServerPed",
                    lua.create_function(
                        move |_,
                              (raw_model, x, y, z, heading, raw_opts): (
                            Value,
                            f64,
                            f64,
                            f64,
                            Option<f64>,
                            Option<Table>,
                        )| {
                            let Some(model_hash) = parse_lua_hash_u64(raw_model) else {
                                return Err(mlua::Error::RuntimeError(
                                    "SpawnServerPed requires a valid modelHash".to_owned(),
                                ));
                            };
                            let hdg = heading.unwrap_or(0.0);
                            if model_hash == 0
                                || !x.is_finite()
                                || !y.is_finite()
                                || !z.is_finite()
                                || !hdg.is_finite()
                            {
                                return Err(mlua::Error::RuntimeError(
                                    "SpawnServerPed requires non-zero modelHash and finite coordinates"
                                        .to_owned(),
                                ));
                            }
                            let opts = parse_lua_spawn_server_ped_opts(raw_opts)?;
                            let mut br = bridge.lock_recover();
                            br.check_capability(&res, ResourceCapability::EntitySpawn)?;
                            let raw_id = br.next_entity_id.max(1);
                            br.next_entity_id = raw_id.wrapping_add(1).max(1);
                            let net_id = NetEntityId(raw_id);
                            if br.world_ops.len() < MAX_PENDING_OPS {
                                br.world_ops.push((
                                    Arc::clone(&res),
                                    ServerWorldOp::SpawnServerPed {
                                        resource: res.to_string(),
                                        net_id,
                                        model_hash,
                                        pos: [x as f32, y as f32, z as f32],
                                        heading: hdg as f32,
                                        opts,
                                    },
                                ));
                            }
                            Ok(i64::from(raw_id))
                        },
                    )?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "DeleteServerPed",
                    lua.create_function(move |_, raw_net_id: Value| {
                        let Ok(id_i64) = parse_lua_non_neg_int(raw_net_id) else {
                            return Ok(false);
                        };
                        let Ok(id_u32) = u32::try_from(id_i64) else {
                            return Ok(false);
                        };
                        if id_u32 == 0 {
                            return Ok(false);
                        }
                        let mut br = bridge.lock_recover();
                        br.check_capability(&res, ResourceCapability::EntitySpawn)?;
                        if br.world_ops.len() < MAX_PENDING_OPS {
                            br.world_ops.push((
                                Arc::clone(&res),
                                ServerWorldOp::DeleteServerPed {
                                    net_id: NetEntityId(id_u32),
                                },
                            ));
                        }
                        Ok(true)
                    })?,
                )?;
            }
            self.install_ped_health_natives(lua, &globals, &res_arc)?;
            self.install_audio_natives(lua, &globals, &res_arc)?;
        } else {
            // Client-only V2.3 3D World Interaction, Emotes, Shop Appearance & Control Natives.
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "RegisterWorldMarker",
                    lua.create_function(move |_, opts: Table| {
                        let x: f64 = opts.get("x").unwrap_or(f64::NAN);
                        let y: f64 = opts.get("y").unwrap_or(f64::NAN);
                        let z: f64 = opts.get("z").unwrap_or(f64::NAN);
                        if !x.is_finite() || !y.is_finite() || !z.is_finite() {
                            return Ok(0i64);
                        }
                        let kind = opts
                            .get::<Option<i64>>("kind")
                            .ok()
                            .flatten()
                            .or_else(|| opts.get::<Option<i64>>("type").ok().flatten())
                            .unwrap_or(0)
                            .clamp(0, 255) as u8;
                        let draw_dist = opts
                            .get::<Option<f64>>("drawDist")
                            .ok()
                            .flatten()
                            .or_else(|| opts.get::<Option<f64>>("draw_dist").ok().flatten())
                            .unwrap_or(40.0);
                        if !draw_dist.is_finite() {
                            return Ok(0i64);
                        }
                        let scale = parse_lua_marker_scale(&opts);
                        let color = parse_lua_marker_color(&opts);
                        let mut br = bridge.lock_recover();
                        let count = br
                            .world_markers
                            .values()
                            .filter(|owner| **owner == res)
                            .count();
                        if count >= MAX_MARKERS_PER_RESOURCE {
                            return Ok(0i64);
                        }
                        let id = br.next_marker_id.max(1);
                        br.next_marker_id = id.wrapping_add(1).max(1);
                        br.world_markers.insert(id, Arc::clone(&res));
                        if br.marker_ops.len() < MAX_PENDING_OPS {
                            br.marker_ops.push(MarkerOp::Add {
                                id,
                                resource: Arc::clone(&res),
                                kind,
                                pos: [x as f32, y as f32, z as f32],
                                scale,
                                color,
                                draw_dist: (draw_dist as f32).clamp(1.0, 500.0),
                            });
                        }
                        Ok(i64::from(id))
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "RemoveWorldMarker",
                    lua.create_function(move |_, raw_id: i64| {
                        let Ok(id) = u32::try_from(raw_id) else {
                            return Ok(false);
                        };
                        let mut br = bridge.lock_recover();
                        let owned = br.world_markers.get(&id).is_some_and(|owner| *owner == res);
                        if !owned {
                            return Ok(false);
                        }
                        br.world_markers.remove(&id);
                        if br.marker_ops.len() < MAX_PENDING_OPS {
                            br.marker_ops.push(MarkerOp::Remove {
                                resource: Arc::clone(&res),
                                id,
                            });
                        }
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "RegisterWorldText",
                    lua.create_function(
                        move |_,
                              (x, y, z, text, max_dist): (
                            f64,
                            f64,
                            f64,
                            String,
                            Option<f64>,
                        )| {
                            let md = max_dist.unwrap_or(15.0);
                            if !x.is_finite()
                                || !y.is_finite()
                                || !z.is_finite()
                                || !md.is_finite()
                                || text.trim().is_empty()
                            {
                                return Ok(0i64);
                            }
                            let mut br = bridge.lock_recover();
                            let count = br
                                .world_texts
                                .values()
                                .filter(|owner| **owner == res)
                                .count();
                            if count >= MAX_WORLD_TEXTS_PER_RESOURCE {
                                return Ok(0i64);
                            }
                            let id = br.next_world_text_id.max(1);
                            br.next_world_text_id = id.wrapping_add(1).max(1);
                            br.world_texts.insert(id, Arc::clone(&res));
                            if br.world_text_ops.len() < MAX_PENDING_OPS {
                                br.world_text_ops.push(WorldTextOp::Add {
                                    id,
                                    resource: Arc::clone(&res),
                                    pos: [x as f32, y as f32, z as f32],
                                    text,
                                    max_dist: (md as f32).clamp(1.0, 250.0),
                                });
                            }
                            Ok(i64::from(id))
                        },
                    )?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "RemoveWorldText",
                    lua.create_function(move |_, raw_id: i64| {
                        let Ok(id) = u32::try_from(raw_id) else {
                            return Ok(false);
                        };
                        let mut br = bridge.lock_recover();
                        let owned = br.world_texts.get(&id).is_some_and(|owner| *owner == res);
                        if !owned {
                            return Ok(false);
                        }
                        br.world_texts.remove(&id);
                        if br.world_text_ops.len() < MAX_PENDING_OPS {
                            br.world_text_ops.push(WorldTextOp::Remove {
                                resource: Arc::clone(&res),
                                id,
                            });
                        }
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "PlayEmote",
                    lua.create_function(
                        move |_,
                              (raw_dict, raw_clip, flags, prop_spec, duration, blend_in): (
                            Value,
                            Value,
                            Option<i64>,
                            Option<Value>,
                            Option<i32>,
                            Option<f32>,
                        )| {
                            if let Some(duration_ms) = duration {
                                let (Some(dict), Some(clip)) =
                                    (task_anim_name(&raw_dict), task_anim_name(&raw_clip))
                                else {
                                    return Ok(false);
                                };
                                let blend_in = blend_in.unwrap_or(4.0);
                                if duration_ms < -1 || !blend_in.is_finite() {
                                    return Ok(false);
                                }
                                let Ok(flags) = u32::try_from(flags.unwrap_or(1)) else {
                                    return Ok(false);
                                };
                                let anim = americasm_proto::facet::PedAnim {
                                    dict,
                                    clip,
                                    flags,
                                    duration_ms,
                                    blend_in,
                                };
                                let mut br = bridge.lock_recover();
                                if br.client_world_ops.len() >= MAX_PENDING_OPS {
                                    return Ok(false);
                                }
                                br.client_world_ops
                                    .push((Arc::clone(&res), ClientWorldOp::PlayTaskAnim(anim)));
                                return Ok(true);
                            }
                            let Some(dict_hash) = parse_lua_hash_u32(raw_dict) else {
                                return Ok(false);
                            };
                            let Some(clip_hash) = parse_lua_hash_u32(raw_clip) else {
                                return Ok(false);
                            };
                            if dict_hash == 0 || clip_hash == 0 {
                                return Ok(false);
                            }
                            let flags_u32 = flags.unwrap_or(1).max(0) as u32;
                            let prop_model = match prop_spec {
                                Some(Value::Table(t)) => t
                                    .get::<Value>("model")
                                    .ok()
                                    .and_then(parse_lua_hash_u64)
                                    .unwrap_or(0),
                                Some(other) => parse_lua_hash_u64(other).unwrap_or(0),
                                None => 0,
                            };
                            let mut br = bridge.lock_recover();
                            if br.client_world_ops.len() < MAX_PENDING_OPS {
                                br.client_world_ops.push((
                                    Arc::clone(&res),
                                    ClientWorldOp::PlayEmote {
                                        dict_hash,
                                        clip_hash,
                                        flags: flags_u32,
                                        prop_model,
                                    },
                                ));
                            }
                            Ok(true)
                        },
                    )?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "StopEmote",
                    lua.create_function(move |_, ()| {
                        let mut br = bridge.lock_recover();
                        if br.client_world_ops.len() < MAX_PENDING_OPS {
                            br.client_world_ops
                                .push((Arc::clone(&res), ClientWorldOp::StopEmote));
                        }
                        Ok(true)
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SubmitShopAppearance",
                    lua.create_function(
                        move |_, (shop_id, raw_kind, patch): (String, Value, Table)| {
                            let sid = shop_id.trim();
                            if sid.is_empty() || sid.len() > 64 {
                                return Ok(false);
                            }
                            let kind = match raw_kind {
                                Value::Integer(0) => ShopKind::Clothing,
                                Value::Integer(1) => ShopKind::Barber,
                                Value::String(s) => {
                                    let txt = s.to_string_lossy().to_ascii_lowercase();
                                    match txt.as_str() {
                                        "clothing" => ShopKind::Clothing,
                                        "barber" => ShopKind::Barber,
                                        _ => return Ok(false),
                                    }
                                }
                                _ => return Ok(false),
                            };
                            let req = parse_lua_shop_appearance_patch(sid, kind, &patch);
                            let mut br = bridge.lock_recover();
                            if br.client_world_ops.len() < MAX_PENDING_OPS {
                                br.client_world_ops.push((
                                    Arc::clone(&res),
                                    ClientWorldOp::SubmitShopAppearance(req),
                                ));
                            }
                            Ok(true)
                        },
                    )?,
                )?;
            }
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "IsControlJustPressed",
                    lua.create_function(move |_, control_name: String| {
                        let key = normalize_control_name(&control_name);
                        if key.is_empty() {
                            return Ok(false);
                        }
                        let br = bridge.lock_recover();
                        if br.control_input_suppressed {
                            return Ok(false);
                        }
                        Ok(br.pressed_controls.contains(&key))
                    })?,
                )?;
            }
            // Client-only V2.0 Native Async RPC (`TriggerServerCallback`, `AwaitServerCallback`).
            {
                let res = resource_name.to_owned();
                let bridge = self.bridge.clone();
                let regs = local_handlers.clone();
                globals.set(
                    "TriggerServerCallback",
                    lua.create_function(
                        move |lua, (name, cb, args): (String, Function, MultiValue)| {
                            let trimmed = name.trim();
                            if trimmed.is_empty()
                                || trimmed.len() > 64
                                || trimmed.chars().any(char::is_control)
                            {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "invalid server callback name '{name}'"
                                )));
                            }
                            let mut sv_args = Vec::with_capacity(args.len());
                            for a in args {
                                sv_args.push(lua_to_script_value(a, 0)?);
                            }
                            let mut r = regs.lock_recover();
                            if r.pending_rpc_callbacks.len() + r.pending_rpc_threads.len()
                                >= MAX_PENDING_RPC_PER_VM
                            {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "maximum pending server callbacks per resource ({MAX_PENDING_RPC_PER_VM}) exceeded"
                                )));
                            }
                            let req_id = {
                                let mut br = bridge.lock_recover();
                                let id = br.alloc_rpc_req_id();
                                br.queue_event(OutboundEvent::Server {
                                    resource: res.clone(),
                                    name: EVENT_RPC_REQUEST.to_owned(),
                                    args: vec![
                                        ScriptValue::Int(i64::from(id)),
                                        ScriptValue::Str(trimmed.to_owned()),
                                        ScriptValue::Array(sv_args),
                                    ],
                                });
                                id
                            };
                            let key = lua.create_registry_value(cb)?;
                            let expires_at_ms = r.now_ms.saturating_add(DEFAULT_RPC_TIMEOUT_MS);
                            r.pending_rpc_callbacks.insert(
                                req_id,
                                PendingRpcCallback {
                                    key,
                                    expires_at_ms,
                                },
                            );
                            Ok(i64::from(req_id))
                        },
                    )?,
                )?;
            }
            {
                let res = resource_name.to_owned();
                let bridge = self.bridge.clone();
                let regs = local_handlers.clone();
                let starter = lua.create_function(
                    move |_, (name, raw_timeout, args): (String, Option<Value>, MultiValue)| {
                        let trimmed = name.trim();
                        if trimmed.is_empty()
                            || trimmed.len() > 64
                            || trimmed.chars().any(char::is_control)
                        {
                            return Err(mlua::Error::RuntimeError(format!(
                                "invalid server callback name '{name}'"
                            )));
                        }
                        let timeout_ms = match raw_timeout {
                            None | Some(Value::Nil) => DEFAULT_RPC_TIMEOUT_MS,
                            Some(v) => {
                                let parsed = parse_lua_delay_ms(v)?;
                                if parsed == 0 {
                                    DEFAULT_RPC_TIMEOUT_MS
                                } else {
                                    parsed.min(MAX_RPC_TIMEOUT_MS)
                                }
                            }
                        };
                        let mut sv_args = Vec::with_capacity(args.len());
                        for a in args {
                            sv_args.push(lua_to_script_value(a, 0)?);
                        }
                        {
                            let r = regs.lock_recover();
                            if r.pending_rpc_callbacks.len() + r.pending_rpc_threads.len()
                                >= MAX_PENDING_RPC_PER_VM
                            {
                                return Err(mlua::Error::RuntimeError(format!(
                                    "maximum pending server callbacks per resource ({MAX_PENDING_RPC_PER_VM}) exceeded"
                                )));
                            }
                        }
                        let mut br = bridge.lock_recover();
                        let req_id = br.alloc_rpc_req_id();
                        br.queue_event(OutboundEvent::Server {
                            resource: res.clone(),
                            name: EVENT_RPC_REQUEST.to_owned(),
                            args: vec![
                                ScriptValue::Int(i64::from(req_id)),
                                ScriptValue::Str(trimmed.to_owned()),
                                ScriptValue::Array(sv_args),
                            ],
                        });
                        Ok((i64::from(req_id), i64::try_from(timeout_ms).unwrap_or(10_000)))
                    },
                )?;
                let await_fn: Function = lua
                    .load(RPC_AWAIT_SHIM_LUA)
                    .set_name("=@am_rpc_await_shim")
                    .set_mode(mlua::chunk::ChunkMode::Text)
                    .call(starter)?;
                globals.set("AwaitServerCallback", await_fn)?;
            }

            // Client-only V2.1 Bidirectional WebView2 NUI Bridge:
            // `SendNUIMessage(table|json)`, `SetNuiFocus(hasFocus, hasCursor)`,
            // `SetNuiFocusKeepInput(keepInput)`, `RegisterNUICallback(name, handlerFn)`.
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SendNUIMessage",
                    lua.create_function(move |_, payload: Value| {
                        let json = match payload {
                            Value::String(s) => {
                                let raw = s.to_str()?.trim().to_owned();
                                if !((raw.starts_with('{') && raw.ends_with('}'))
                                    || (raw.starts_with('[') && raw.ends_with(']')))
                                {
                                    return Err(mlua::Error::RuntimeError(
                                        "SendNUIMessage string payload must be a JSON object or array"
                                            .to_owned(),
                                    ));
                                }
                                raw
                            }
                            other => {
                                let sv = lua_to_script_value(other, 0)?;
                                match sv {
                                    ScriptValue::Map(_) | ScriptValue::Array(_) => sv
                                        .to_json()
                                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?,
                                    _ => {
                                        return Err(mlua::Error::RuntimeError(
                                            "SendNUIMessage expects a Lua table or JSON string"
                                                .to_owned(),
                                        ));
                                    }
                                }
                            }
                        };
                        if json.len() > americasm_scripting::MAX_NUI_JSON_BYTES {
                            return Err(mlua::Error::RuntimeError(format!(
                                "SendNUIMessage payload exceeds {} bytes",
                                americasm_scripting::MAX_NUI_JSON_BYTES
                            )));
                        }
                        let mut br = bridge.lock_recover();
                        br.check_capability(&res, ResourceCapability::Nui)?;
                        if br.nui_messages.len() < MAX_PENDING_OPS {
                            br.nui_messages.push((Arc::clone(&res), json));
                        }
                        Ok(true)
                    })?,
                )?;
            }
            // The server's loading screen page (a resource's `[nui].loadscreen`): any client
            // script may message it or let a manual-shutdown page close, as it may not own it.
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SendLoadingScreenMessage",
                    lua.create_function(move |_, payload: Value| {
                        let json = match payload {
                            Value::String(s) => s.to_str()?.trim().to_owned(),
                            other => lua_to_script_value(other, 0)?
                                .to_json()
                                .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?,
                        };
                        let shaped = (json.starts_with('{') && json.ends_with('}'))
                            || (json.starts_with('[') && json.ends_with(']'));
                        if !shaped || json.len() > americasm_scripting::MAX_NUI_JSON_BYTES {
                            return Err(mlua::Error::RuntimeError(
                                "SendLoadingScreenMessage takes a table or a JSON object/array string"
                                    .to_owned(),
                            ));
                        }
                        let mut br = bridge.lock_recover();
                        if br.loading_screen_ops.len() >= americasm_scripting::MAX_LOADING_SCREEN_OPS {
                            return Ok(false);
                        }
                        br.loading_screen_ops.push((
                            Arc::clone(&res),
                            americasm_scripting::LoadingScreenOp::Message(json),
                        ));
                        Ok(true)
                    })?,
                )?;
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                let shutdown = lua.create_function(move |_, ()| {
                    let mut br = bridge.lock_recover();
                    if br.loading_screen_ops.len() < americasm_scripting::MAX_LOADING_SCREEN_OPS {
                        br.loading_screen_ops.push((
                            Arc::clone(&res),
                            americasm_scripting::LoadingScreenOp::Shutdown,
                        ));
                    }
                    Ok(())
                })?;
                globals.set("ShutdownLoadingScreenNui", shutdown)?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetManualShutdownLoadingScreenNui",
                    lua.create_function(move |_, manual: bool| {
                        let mut br = bridge.lock_recover();
                        if br.loading_screen_ops.len()
                            < americasm_scripting::MAX_LOADING_SCREEN_OPS
                        {
                            br.loading_screen_ops.push((
                                Arc::clone(&res),
                                americasm_scripting::LoadingScreenOp::SetManual(manual),
                            ));
                        }
                        Ok(())
                    })?,
                )?;
            }
            {
                let bridge = self.bridge.clone();
                globals.set(
                    "IsNuiFocused",
                    lua.create_function(move |_, ()| {
                        let br = bridge.lock_recover();
                        // SetNuiFocus is flushed after the callback. Apply queued changes in
                        // order so releasing one UI still reports any waiting UI as focused.
                        if br.nui_focus_ops.is_empty() {
                            return Ok(!br.nui_focus_holders.is_empty());
                        }
                        let mut holders = br.nui_focus_holders.clone();
                        for (res, focus, cursor) in &br.nui_focus_ops {
                            holders.retain(|owner| owner != res);
                            if *focus || *cursor {
                                holders.push(Arc::clone(res));
                            }
                        }
                        Ok(!holders.is_empty())
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetNuiFocus",
                    lua.create_function(move |_, (has_focus, has_cursor): (bool, bool)| {
                        let mut br = bridge.lock_recover();
                        br.check_capability(&res, ResourceCapability::Nui)?;
                        if br.nui_focus_ops.len() < MAX_PENDING_OPS {
                            br.nui_focus_ops
                                .push((Arc::clone(&res), has_focus, has_cursor));
                        }
                        Ok(())
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetNuiFocusKeepInput",
                    lua.create_function(move |_, keep_input: bool| {
                        let mut br = bridge.lock_recover();
                        br.check_capability(&res, ResourceCapability::Nui)?;
                        if br.nui_keep_input_ops.len() < MAX_PENDING_OPS {
                            br.nui_keep_input_ops.push((Arc::clone(&res), keep_input));
                        }
                        br.nui_keep_input.insert(Arc::clone(&res), keep_input);
                        Ok(())
                    })?,
                )?;
            }
            {
                // `IsNuiFocusKeepingInput()`: a resource that holds NUI focus (or asked for it
                // this tick) last called `SetNuiFocusKeepInput(true)`.
                let bridge = self.bridge.clone();
                globals.set(
                    "IsNuiFocusKeepingInput",
                    lua.create_function(move |_, ()| {
                        let br = bridge.lock_recover();
                        let mut holders = br.nui_focus_holders.clone();
                        for (res, focus, cursor) in &br.nui_focus_ops {
                            holders.retain(|owner| owner != res);
                            if *focus || *cursor {
                                holders.push(Arc::clone(res));
                            }
                        }
                        Ok(holders
                            .iter()
                            .any(|h| br.nui_keep_input.get(h).copied().unwrap_or(false)))
                    })?,
                )?;
            }
            {
                // `SetNuiZindex(z)`: this resource's page in the stacking order of the
                // resource pages (higher is in front).
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                globals.set(
                    "SetNuiZindex",
                    lua.create_function(move |_, z: i64| {
                        let mut br = bridge.lock_recover();
                        br.check_capability(&res, ResourceCapability::Nui)?;
                        let z = u32::try_from(z.max(0)).unwrap_or(u32::MAX);
                        br.nui_zindex_ops.retain(|(r, _)| r != &res);
                        if br.nui_zindex_ops.len() < MAX_PENDING_OPS {
                            br.nui_zindex_ops.push((Arc::clone(&res), z));
                        }
                        Ok(())
                    })?,
                )?;
            }
            {
                let res = Arc::clone(&res_arc);
                let bridge = self.bridge.clone();
                let regs = local_handlers.clone();
                globals.set(
                    "RegisterNUICallback",
                    lua.create_function(move |lua, (name, handler): (String, Function)| {
                        let trimmed = name.trim();
                        if trimmed.is_empty()
                            || trimmed.len() > 64
                            || !trimmed.bytes().all(|b| {
                                b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':')
                            })
                        {
                            return Err(mlua::Error::RuntimeError(format!(
                                "invalid NUI callback name '{name}'"
                            )));
                        }
                        {
                            let br = bridge.lock_recover();
                            br.check_capability(&res, ResourceCapability::Nui)?;
                        }
                        let mut r = regs.lock_recover();
                        if !r.nui_callbacks.contains_key(trimmed)
                            && r.nui_callbacks.len() >= MAX_NUI_CALLBACKS_PER_VM
                        {
                            return Err(mlua::Error::RuntimeError(format!(
                                "maximum NUI callbacks per resource ({MAX_NUI_CALLBACKS_PER_VM}) exceeded"
                            )));
                        }
                        let key = lua.create_registry_value(handler)?;
                        if let Some(old_key) = r.nui_callbacks.insert(trimmed.to_owned(), key) {
                            let _ = lua.remove_registry_value(old_key);
                        }
                        let mut br = bridge.lock_recover();
                        if br.nui_callback_regs.len() < MAX_PENDING_OPS {
                            br.nui_callback_regs
                                .push((Arc::clone(&res), trimmed.to_owned()));
                        }
                        Ok(true)
                    })?,
                )?;
            }
        }

        // 11c. Cancellable event hooks (`CancelEvent`, `WasEventCanceled`).
        {
            let bridge = self.bridge.clone();
            globals.set(
                "CancelEvent",
                lua.create_function(move |_, ()| {
                    bridge.lock_recover().event_canceled = true;
                    Ok(())
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "WasEventCanceled",
                lua.create_function(move |_, ()| Ok(bridge.lock_recover().event_canceled))?,
            )?;
        }

        // 12. resource-based `exports`:
        //     - `exports("myFn", function(...) ... end)` registers an export on this resource.
        //     - `exports["other_res"]:fn(...)` or `exports.other_res.fn(...)` calls another resource!
        {
            let self_res = resource_name.to_owned();
            let vms_ref = self.vms.clone();
            let aliases_ref = self.aliases.clone();
            let regs_for_call = local_handlers.clone();
            let regs_for_self_export = local_handlers;
            let caller_wd = Arc::clone(watchdog);
            let export_depth = Arc::clone(&self.export_call_depth);
            let scope_outer = self.ref_scope(resource_name, watchdog, &regs_for_self_export);

            let exports_tbl = lua.create_table()?;
            let exports_mt = lua.create_table()?;

            // `exports(name, fn)`
            exports_mt.set(
                "__call",
                lua.create_function(
                    move |lua, (_self_tbl, name, func): (Table, String, Function)| {
                        let key = lua.create_registry_value(func)?;
                        regs_for_call.lock_recover().exports.insert(name, key);
                        Ok(())
                    },
                )?,
            )?;

            // `exports["target_resource"]` -> proxy table supporting both `.fn(...)` and `:fn(...)`!
            exports_mt.set(
                "__index",
                lua.create_function(move |lua, (_tbl, target_res): (Table, String)| {
                    let proxy = lua.create_table()?;
                    let proxy_mt = lua.create_table()?;
                    let self_res_inner = self_res.clone();
                    let vms_inner = vms_ref.clone();
                    let aliases_inner = aliases_ref.clone();
                    let self_regs_inner = regs_for_self_export.clone();
                    let wd_outer = Arc::clone(&caller_wd);
                    let depth_outer = Arc::clone(&export_depth);
                    let scope_mid = scope_outer.clone();
                    proxy_mt.set(
                        "__index",
                        lua.create_function(move |lua, (proxy_tbl, export_name): (Table, String)| {
                            let self_res = self_res_inner.clone();
                            let vms = vms_inner.clone();
                            let target_res = resolve_resource_name(
                                &vms.lock_recover(),
                                &aliases_inner,
                                &target_res,
                            );
                            let self_regs = self_regs_inner.clone();
                            let wd_call = Arc::clone(&wd_outer);
                            let depth_call = Arc::clone(&depth_outer);
                            let scope = scope_mid.clone();
                            let proxy_ptr = proxy_tbl.to_pointer() as usize;
                            lua.create_function(move |lua, args: MultiValue| {
                                wd_call.check_budget()?;
                                let _depth_guard = ExportDepthGuard::enter(&depth_call)?;
                                let mut iter = args.into_iter().peekable();
                                // Support colon syntax `exports["res"]:fn(a, b)` by dropping leading `self` proxy!
                                if let Some(Value::Table(t)) = iter.peek()
                                    && (t.to_pointer() as usize) == proxy_ptr
                                {
                                    let _ = iter.next();
                                }
                                let mut sv_args = Vec::new();
                                for a in iter {
                                    sv_args.push(scope.to_script(lua, a)?);
                                }

                                if target_res == self_res {
                                    // Same-resource export call executes directly on active Lua state.
                                    let func: Function = {
                                        let r = self_regs.lock_recover();
                                        let key = r.exports.get(&export_name).ok_or_else(|| {
                                            mlua::Error::RuntimeError(format!(
                                                "export '{target_res}:{export_name}' not found"
                                            ))
                                        })?;
                                        lua.registry_value(key)?
                                    };
                                    let mut mv = MultiValue::new();
                                    for a in &sv_args {
                                        mv.push_back(scope.to_lua(lua, a)?);
                                    }
                                    let out = func.call::<MultiValue>(mv)?;
                                    wd_call.check_budget()?;
                                    return Ok(out);
                                }

                                let target_vm = {
                                    let guard = vms.lock_recover();
                                    guard.get(&target_res).cloned()
                                }
                                .ok_or_else(|| {
                                    mlua::Error::RuntimeError(format!(
                                        "export target resource '{target_res}' is not loaded"
                                    ))
                                })?;

                                let mut locked = target_vm.try_lock().map_err(|_| {
                                    mlua::Error::RuntimeError(format!(
                                        "re-entrant cross-resource export cycle calling '{target_res}:{export_name}'"
                                    ))
                                })?;
                                let result = {
                                    let _export_wait = wd_call.pause_for_export();
                                    locked.call_registered_export_multi(
                                        Some(&self_res),
                                        &export_name,
                                        &sv_args,
                                    )
                                }
                                .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                                drop(locked);
                                wd_call.check_budget()?;
                                let mut out = MultiValue::new();
                                for v in &result {
                                    out.push_back(scope.to_lua(lua, v)?);
                                }
                                Ok(out)
                            })
                        })?,
                    )?;
                    proxy_mt.set("__metatable", "protected")?;
                    proxy.set_metatable(Some(proxy_mt))?;
                    Ok(proxy)
                })?,
            )?;
            exports_mt.set("__metatable", "protected")?;
            exports_tbl.set_metatable(Some(exports_mt))?;
            globals.set("exports", exports_tbl)?;
        }

        Ok(())
    }
}

struct ScheduledThread {
    key: RegistryKey,
    wake_at_ms: u64,
    seq: u64,
}

struct PendingRpcCallback {
    key: RegistryKey,
    expires_at_ms: u64,
}

struct PendingRpcThread {
    key: RegistryKey,
    expires_at_ms: u64,
}

struct StateBagWatcher {
    id: u64,
    key_filter: Option<String>,
    bag_filter: Option<String>,
    key: RegistryKey,
}

#[derive(Default)]
struct LocalReg {
    net_events: HashSet<String>,
    typed_net_events: HashMap<String, Vec<RegistryKey>>,
    event_handlers: HashMap<String, Vec<RegistryKey>>,
    total_event_handlers: usize,
    command_handlers: HashMap<String, (RegistryKey, bool)>,
    exports: HashMap<String, RegistryKey>,
    server_callbacks: HashMap<String, RegistryKey>,
    nui_callbacks: HashMap<String, RegistryKey>,
    pending_rpc_callbacks: HashMap<u32, PendingRpcCallback>,
    pending_rpc_threads: HashMap<u32, PendingRpcThread>,
    bag_watchers: Vec<StateBagWatcher>,
    tick_handlers: Vec<RegistryKey>,
    threads: Vec<ScheduledThread>,
    now_ms: u64,
    next_thread_seq: u64,
    in_flight_threads: usize,
    db_calls_remaining: usize,
    /// Resource whose cross-resource export call is currently running in this VM
    /// (`GetInvokingResource()`); host-side only, so Lua code can never forge it.
    invoking_resource: Option<String>,
}

/// Sets `LocalReg::invoking_resource` for one export call and restores the previous
/// value on drop, so Lua errors and Rust unwinds can never leave a stale caller behind.
struct InvokingResourceGuard {
    regs: Arc<Mutex<LocalReg>>,
    prev: Option<String>,
}

impl InvokingResourceGuard {
    fn enter(regs: &Arc<Mutex<LocalReg>>, invoker: Option<&str>) -> Self {
        let prev = std::mem::replace(
            &mut regs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .invoking_resource,
            invoker.map(str::to_owned),
        );
        Self {
            regs: Arc::clone(regs),
            prev,
        }
    }
}

impl Drop for InvokingResourceGuard {
    fn drop(&mut self) {
        self.regs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invoking_resource = self.prev.take();
    }
}

impl LocalReg {
    #[inline]
    fn active_thread_count(&self) -> usize {
        self.threads
            .len()
            .saturating_add(self.in_flight_threads)
            .saturating_add(self.pending_rpc_threads.len())
    }

    #[inline]
    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_thread_seq;
        self.next_thread_seq = self.next_thread_seq.wrapping_add(1);
        seq
    }
}

impl LuaScriptRuntime {
    /// Invokes a server-side callback registered via `RegisterServerCallback(name, handler)`
    /// under the owning VM's CPU watchdog and returns `(ok, ScriptValue)`.
    pub fn dispatch_server_callback(
        &mut self,
        sender: PlayerId,
        _req_id: u32,
        name: &str,
        args: Vec<ScriptValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<(bool, ScriptValue), ScriptError> {
        self.bridge.lock_recover().sync_from_host(host);
        self.collect_vms_into_scratch();

        let mut target_vm: Option<Arc<Mutex<ResourceVm>>> = None;
        for idx in 0..self.scratch_vms.len() {
            let vm_arc = self.scratch_vms[idx].clone();
            let has_cb = {
                let vm = vm_arc.lock().expect("vm lock");
                let reg = vm.regs.lock_recover();
                reg.server_callbacks.contains_key(name)
            };
            if has_cb {
                target_vm = Some(vm_arc);
                break;
            }
        }
        self.scratch_vms.clear();

        let Some(vm_arc) = target_vm else {
            return Ok((
                false,
                ScriptValue::Str(format!("unknown server callback '{name}'")),
            ));
        };

        let mut to_quarantine: Option<(String, String)> = None;
        let now = self.watchdog_now();
        let outcome: (bool, ScriptValue) = {
            let mut vm = vm_arc.lock().expect("vm lock");
            let func_opt: Option<Function> = {
                let mut reg = vm.regs.lock_recover();
                reg.db_calls_remaining = MAX_DB_CALLS_PER_TURN;
                reg.server_callbacks
                    .get(name)
                    .and_then(|k| vm.lua.registry_value::<Function>(k).ok())
            };
            let Some(func) = func_opt else {
                return Ok((
                    false,
                    ScriptValue::Str(format!("unknown server callback '{name}'")),
                ));
            };
            let src_int = i64::from(sender.0);
            if vm.last_source != Some(src_int) {
                let _ = vm.lua.globals().set("source", src_int);
                vm.last_source = Some(src_int);
            }
            let mut mv = MultiValue::new();
            mv.push_back(Value::Integer(src_int));
            for a in &args {
                match script_to_lua_value(&vm.lua, a) {
                    Ok(lv) => mv.push_back(lv),
                    Err(e) => return Ok((false, ScriptValue::Str(e.to_string()))),
                }
            }
            let res = {
                let _guard = vm.watchdog.arm(None);
                func.call::<Value>(mv)
            };
            let elapsed = vm.watchdog.last_elapsed_us();
            let warned = vm.watchdog.warned();
            let tripped = vm.watchdog.tripped();
            vm.record_sample("callback", elapsed, warned, tripped);
            match res {
                Ok(v) => match lua_to_script_value(v, 0) {
                    Ok(sv) => (true, sv),
                    Err(e) => (false, ScriptValue::Str(e.to_string())),
                },
                Err(_) if tripped => {
                    let budget = vm.watchdog.hard_us();
                    if let Some(history) = vm.record_watchdog_strike(
                        &format!("server_callback:{name}"),
                        elapsed,
                        budget,
                        now,
                    ) {
                        to_quarantine = Some((vm.name.clone(), history));
                    }
                    (
                        false,
                        ScriptValue::Str("server callback watchdog timeout".to_owned()),
                    )
                }
                Err(e) => (false, ScriptValue::Str(e.to_string())),
            }
        };

        if let Some((q, history)) = to_quarantine {
            self.quarantine_resource_with_history(&q, Some(host), Some(&history));
        }
        self.bridge.lock_recover().flush_to_host(host)?;
        Ok(outcome)
    }

    /// Invokes a client-side `RegisterNUICallback(name, handler)` endpoint under the owning VM's
    /// strict 480 us CPU watchdog and returns `(ok, reply_json)`.
    ///
    /// Supports both FiveM-style `handler(data, cb)` (`cb(replyTable)`) and direct `return replyTable`.
    pub fn dispatch_nui_callback(
        &mut self,
        resource: Option<&str>,
        name: &str,
        payload_json: &str,
        host: &dyn ScriptHostApi,
    ) -> Result<(bool, String), ScriptError> {
        Ok(
            match self.dispatch_nui_callback_inner(resource, name, payload_json, host, None)? {
                NuiCallbackOutcome::Reply { ok, json } => (ok, json),
                NuiCallbackOutcome::Pending => (true, "{}".to_owned()),
                NuiCallbackOutcome::Unknown => (
                    false,
                    r#"{"ok":false,"error":"unknown_nui_callback"}"#.to_owned(),
                ),
            },
        )
    }

    /// Like [`Self::dispatch_nui_callback`], the way pages expect it: a handler that neither
    /// calls `cb` nor returns a value answers later, when it calls `cb` (after a server reply,
    /// a timer, ...). Such requests come back from [`Self::take_ready_nui_replies`] tagged with
    /// `reply_to`.
    pub fn dispatch_nui_callback_deferred(
        &mut self,
        resource: Option<&str>,
        name: &str,
        payload_json: &str,
        host: &dyn ScriptHostApi,
        reply_to: (String, u64),
    ) -> Result<NuiCallbackOutcome, ScriptError> {
        self.dispatch_nui_callback_inner(resource, name, payload_json, host, Some(reply_to))
    }

    /// Replies of deferred NUI callbacks that are ready: `(reply_to, ok, json)`. A handler's
    /// `cb` collected unused answers `{}`; one never called is dropped after a minute.
    pub fn take_ready_nui_replies(&mut self) -> Vec<((String, u64), bool, String)> {
        if self.pending_nui.is_empty() {
            return Vec::new();
        }
        let now = self.watchdog_now();
        let mut ready = Vec::new();
        self.pending_nui.retain(|p| {
            let mut slot = p.slot.lock_recover();
            if let Some(reply) = slot.reply.take() {
                ready.push((p.reply_to.clone(), true, nui_reply_json(reply)));
                return false;
            }
            if slot.abandoned {
                ready.push((p.reply_to.clone(), true, "{}".to_owned()));
                return false;
            }
            now < p.deadline
        });
        ready
    }

    /// NUI callbacks still waiting for their handler to call `cb`.
    pub fn pending_nui_replies(&self) -> usize {
        self.pending_nui.len()
    }

    fn dispatch_nui_callback_inner(
        &mut self,
        resource: Option<&str>,
        name: &str,
        payload_json: &str,
        host: &dyn ScriptHostApi,
        reply_to: Option<(String, u64)>,
    ) -> Result<NuiCallbackOutcome, ScriptError> {
        let payload_val = ScriptValue::from_json(payload_json)?;
        self.bridge.lock_recover().sync_from_host(host);
        self.collect_vms_into_scratch();

        let mut target_vm: Option<Arc<Mutex<ResourceVm>>> = None;
        for idx in 0..self.scratch_vms.len() {
            let vm_arc = self.scratch_vms[idx].clone();
            let matches = {
                let vm = vm_arc.lock().expect("vm lock");
                let res_ok = resource.is_none_or(|r| r.is_empty() || vm.name == r);
                if !res_ok {
                    false
                } else {
                    let reg = vm.regs.lock_recover();
                    reg.nui_callbacks.contains_key(name)
                }
            };
            if matches {
                target_vm = Some(vm_arc);
                break;
            }
        }
        self.scratch_vms.clear();

        let Some(vm_arc) = target_vm else {
            return Ok(NuiCallbackOutcome::Unknown);
        };

        let mut to_quarantine: Option<(String, String)> = None;
        let mut deferred: Option<Arc<Mutex<NuiReplySlot>>> = None;
        let now = self.watchdog_now();
        let outcome: (bool, String) = {
            let mut vm = vm_arc.lock().expect("vm lock");
            let func_opt: Option<Function> = {
                let reg = vm.regs.lock_recover();
                reg.nui_callbacks
                    .get(name)
                    .and_then(|k| vm.lua.registry_value::<Function>(k).ok())
            };
            let Some(func) = func_opt else {
                return Ok(NuiCallbackOutcome::Unknown);
            };

            let data_lua = match script_to_lua_value(&vm.lua, &payload_val) {
                Ok(v) => v,
                Err(_) => {
                    return Ok(NuiCallbackOutcome::Reply {
                        ok: false,
                        json: r#"{"ok":false,"error":"invalid_payload"}"#.to_owned(),
                    });
                }
            };

            let reply_slot: Arc<Mutex<NuiReplySlot>> = Arc::default();
            let guard = NuiCbGuard(Arc::clone(&reply_slot));
            let cb_fn = match vm.lua.create_function(move |_, reply: Option<Value>| {
                let sv = match reply {
                    Some(v) => lua_to_script_value(v, 0)?,
                    None => ScriptValue::Null,
                };
                // The first call answers; later calls are ignored.
                let mut slot = guard.0.lock_recover();
                if slot.reply.is_none() {
                    slot.reply = Some(sv);
                }
                Ok(())
            }) {
                Ok(f) => f,
                Err(_) => {
                    return Ok(NuiCallbackOutcome::Reply {
                        ok: false,
                        json: r#"{"ok":false,"error":"callback_setup_failed"}"#.to_owned(),
                    });
                }
            };

            let res = {
                let _guard = vm.watchdog.arm(None);
                func.call::<Value>((data_lua, cb_fn))
            };
            let elapsed = vm.watchdog.last_elapsed_us();
            let warned = vm.watchdog.warned();
            let tripped = vm.watchdog.tripped();
            vm.record_sample("nui callback", elapsed, warned, tripped);

            match res {
                Ok(ret_val) => {
                    let captured = reply_slot.lock_recover().reply.take();
                    if let Some(sv) = captured {
                        (true, nui_reply_json(sv))
                    } else if !matches!(ret_val, Value::Nil) {
                        (
                            true,
                            nui_reply_json(
                                lua_to_script_value(ret_val, 0).unwrap_or(ScriptValue::Null),
                            ),
                        )
                    } else if reply_to.is_some() {
                        // No answer yet: the handler may call `cb` later.
                        deferred = Some(Arc::clone(&reply_slot));
                        (true, String::new())
                    } else {
                        (true, "{}".to_owned())
                    }
                }
                Err(_) if tripped => {
                    let budget = vm.watchdog.hard_us();
                    if let Some(history) = vm.record_watchdog_strike(
                        &format!("nui_callback:{name}"),
                        elapsed,
                        budget,
                        now,
                    ) {
                        to_quarantine = Some((vm.name.clone(), history));
                    }
                    (
                        false,
                        r#"{"ok":false,"error":"nui_callback_watchdog_timeout"}"#.to_owned(),
                    )
                }
                Err(_) => (
                    false,
                    r#"{"ok":false,"error":"nui_callback_runtime_error"}"#.to_owned(),
                ),
            }
        };

        if let Some((q, history)) = to_quarantine {
            self.quarantine_resource_with_history(&q, Some(host), Some(&history));
        }
        self.bridge.lock_recover().flush_to_host(host)?;
        if let (Some(slot), Some(reply_to)) = (deferred, reply_to) {
            if self.pending_nui.len() >= MAX_PENDING_NUI_REPLIES {
                // A full backlog: the oldest request's page gave up long ago; forget it.
                self.pending_nui.remove(0);
            }
            self.pending_nui.push(PendingNuiReply {
                slot,
                reply_to,
                deadline: now + NUI_DEFERRED_REPLY_TTL,
            });
            return Ok(NuiCallbackOutcome::Pending);
        }
        Ok(NuiCallbackOutcome::Reply {
            ok: outcome.0,
            json: outcome.1,
        })
    }

    /// Delivers a server `__am:rpc:res` reply `(req_id, ok, payload)` to the waiting client
    /// callback (`TriggerServerCallback`) or suspended coroutine (`AwaitServerCallback`).
    pub fn dispatch_server_callback_response(
        &mut self,
        req_id: u32,
        ok: bool,
        payload: ScriptValue,
        host: &dyn ScriptHostApi,
    ) -> Result<bool, ScriptError> {
        self.bridge.lock_recover().sync_from_host(host);
        self.collect_vms_into_scratch();

        let mut handled = false;
        let mut first_err: Option<ScriptError> = None;
        let mut to_quarantine: Vec<(String, String)> = Vec::new();
        let now = self.watchdog_now();

        for idx in 0..self.scratch_vms.len() {
            let vm_arc = self.scratch_vms[idx].clone();
            let mut vm = vm_arc.lock().expect("vm lock");

            // 1. Check callback-style waiters (`TriggerServerCallback`).
            let cb_entry = {
                let mut reg = vm.regs.lock_recover();
                reg.pending_rpc_callbacks.remove(&req_id)
            };
            if let Some(pending) = cb_entry {
                handled = true;
                let func_res = vm.lua.registry_value::<Function>(&pending.key);
                let _ = vm.lua.remove_registry_value(pending.key);
                if let Ok(func) = func_res {
                    let lv = script_to_lua_value(&vm.lua, &payload).unwrap_or(Value::Nil);
                    let res = {
                        let _guard = vm.watchdog.arm(None);
                        func.call::<()>((ok, lv))
                    };
                    let elapsed = vm.watchdog.last_elapsed_us();
                    let warned = vm.watchdog.warned();
                    let tripped = vm.watchdog.tripped();
                    vm.record_sample("callback reply", elapsed, warned, tripped);
                    if let Err(e) = res {
                        let err = if tripped {
                            let budget = vm.watchdog.hard_us();
                            if let Some(history) = vm.record_watchdog_strike(
                                &format!("rpc_callback:{req_id}"),
                                elapsed,
                                budget,
                                now,
                            ) {
                                to_quarantine.push((vm.name.clone(), history));
                            }
                            ScriptError::WatchdogTimeout {
                                resource: vm.name.clone(),
                                elapsed_us: elapsed,
                                budget_us: budget,
                            }
                        } else {
                            map_lua_error(&vm.name, e)
                        };
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
                break;
            }

            // 2. Check coroutine-await waiters (`AwaitServerCallback`).
            let thread_entry = {
                let mut reg = vm.regs.lock_recover();
                reg.pending_rpc_threads.remove(&req_id)
            };
            if let Some(pending) = thread_entry {
                handled = true;
                if let Ok(thread) = vm.lua.registry_value::<Thread>(&pending.key) {
                    let lv = script_to_lua_value(&vm.lua, &payload).unwrap_or(Value::Nil);
                    let resume_res = {
                        let _guard = vm.watchdog.arm(None);
                        resume_hooked(&vm.lua, &thread, &vm.watchdog, (ok, lv))
                    };
                    let elapsed = vm.watchdog.last_elapsed_us();
                    let warned = vm.watchdog.warned();
                    let tripped = vm.watchdog.tripped();
                    vm.record_sample("callback reply", elapsed, warned, tripped);
                    if tripped {
                        let _ = vm.lua.remove_registry_value(pending.key);
                        let budget = vm.watchdog.hard_us();
                        if let Some(history) = vm.record_watchdog_strike(
                            &format!("rpc_await:{req_id}"),
                            elapsed,
                            budget,
                            now,
                        ) {
                            to_quarantine.push((vm.name.clone(), history));
                        }
                        if first_err.is_none() {
                            first_err = Some(ScriptError::WatchdogTimeout {
                                resource: vm.name.clone(),
                                elapsed_us: elapsed,
                                budget_us: budget,
                            });
                        }
                    } else {
                        match resume_res {
                            Ok(yielded) => {
                                if thread.status() == ThreadStatus::Resumable {
                                    let mut reg = vm.regs.lock_recover();
                                    let now_ms = reg.now_ms;
                                    if let Some((next_req, timeout_ms)) =
                                        extract_rpc_await(&yielded)
                                    {
                                        reg.pending_rpc_threads.insert(
                                            next_req,
                                            PendingRpcThread {
                                                key: pending.key,
                                                expires_at_ms: now_ms.saturating_add(timeout_ms),
                                            },
                                        );
                                    } else {
                                        let delay_ms = extract_wait_delay_ms(&yielded);
                                        let seq = reg.alloc_seq();
                                        reg.threads.push(ScheduledThread {
                                            key: pending.key,
                                            wake_at_ms: now_ms.saturating_add(delay_ms),
                                            seq,
                                        });
                                    }
                                } else {
                                    let _ = vm.lua.remove_registry_value(pending.key);
                                }
                            }
                            Err(e) => {
                                let _ = vm.lua.remove_registry_value(pending.key);
                                if first_err.is_none() {
                                    first_err = Some(map_lua_error(&vm.name, e));
                                }
                            }
                        }
                    }
                } else {
                    let _ = vm.lua.remove_registry_value(pending.key);
                }
                break;
            }
        }

        self.scratch_vms.clear();
        for (q, history) in to_quarantine {
            self.quarantine_resource_with_history(&q, Some(host), Some(&history));
        }
        self.bridge.lock_recover().flush_to_host(host)?;
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(handled)
    }

    /// Immediately fails all pending client RPC waiters across loaded VMs with `(false, reason)`
    /// (e.g. `"resource_restarted"` on hot-reload or disconnect), leaving zero leaked waiters.
    pub fn fail_pending_callbacks(
        &mut self,
        reason: &str,
        host: &dyn ScriptHostApi,
    ) -> Result<usize, ScriptError> {
        let pending_ids: Vec<u32> = {
            let vms = self.vms.lock_recover();
            let mut ids = Vec::new();
            for vm_arc in vms.values() {
                let vm = vm_arc.lock().expect("vm lock");
                let reg = vm.regs.lock_recover();
                ids.extend(reg.pending_rpc_callbacks.keys().copied());
                ids.extend(reg.pending_rpc_threads.keys().copied());
            }
            ids
        };
        let mut count = 0usize;
        for id in pending_ids {
            if self.dispatch_server_callback_response(
                id,
                false,
                ScriptValue::Str(reason.to_owned()),
                host,
            )? {
                count += 1;
            }
        }
        Ok(count)
    }

    /// Fires all registered `AddStateBagChangeHandler` listeners for any State Bag changes
    /// observed since the last dispatch.
    pub fn dispatch_state_bag_changes(
        &mut self,
        host: &dyn ScriptHostApi,
    ) -> Result<(), ScriptError> {
        let changes = {
            let mut br = self.bridge.lock_recover();
            std::mem::take(&mut br.pending_bag_changes)
        };
        if changes.is_empty() {
            return Ok(());
        }
        self.collect_vms_into_scratch();
        let mut first_err: Option<ScriptError> = None;
        let mut to_quarantine: Vec<(String, String)> = Vec::new();
        let now = self.watchdog_now();

        for idx in 0..self.scratch_vms.len() {
            let vm_arc = self.scratch_vms[idx].clone();
            let mut vm = vm_arc.lock().expect("vm lock");

            let matching_calls: Vec<(Function, String, String, BagValue, bool)> = {
                let reg = vm.regs.lock_recover();
                if reg.bag_watchers.is_empty() {
                    Vec::new()
                } else {
                    let mut out = Vec::new();
                    for (target, key, val, rep) in &changes {
                        let bag_name = format_bag_target(*target);
                        for w in &reg.bag_watchers {
                            let key_ok = w.key_filter.as_deref().is_none_or(|f| f == key.as_str());
                            let bag_ok = bag_filter_matches(w.bag_filter.as_deref(), &bag_name);
                            if key_ok
                                && bag_ok
                                && let Ok(func) = vm.lua.registry_value::<Function>(&w.key)
                            {
                                out.push((func, bag_name.clone(), key.clone(), val.clone(), *rep));
                            }
                        }
                    }
                    out
                }
            };

            for (func, bag_name, key, val, rep) in matching_calls {
                let lv = bag_to_lua_value(&vm.lua, &val).unwrap_or(Value::Nil);
                let res = {
                    let _guard = vm.watchdog.arm(None);
                    func.call::<()>((bag_name.as_str(), key.as_str(), lv, 0i64, rep))
                };
                let elapsed = vm.watchdog.last_elapsed_us();
                let warned = vm.watchdog.warned();
                let tripped = vm.watchdog.tripped();
                vm.record_sample("state bag handler", elapsed, warned, tripped);
                if let Err(e) = res {
                    let err = if tripped {
                        let budget = vm.watchdog.hard_us();
                        if let Some(history) = vm.record_watchdog_strike(
                            &format!("state_bag:{bag_name}:{key}"),
                            elapsed,
                            budget,
                            now,
                        ) {
                            to_quarantine.push((vm.name.clone(), history));
                        }
                        ScriptError::WatchdogTimeout {
                            resource: vm.name.clone(),
                            elapsed_us: elapsed,
                            budget_us: budget,
                        }
                    } else {
                        map_lua_error(&vm.name, e)
                    };
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    if tripped {
                        break;
                    }
                }
            }
        }
        self.scratch_vms.clear();
        for (q, history) in to_quarantine {
            self.quarantine_resource_with_history(&q, Some(host), Some(&history));
        }
        self.bridge.lock_recover().flush_to_host(host)?;
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }

    /// Dispatches an event to all matching Lua VMs and returns BOTH `(canceled, errors)` so a
    /// failing sibling resource can never hide or discard `CancelEvent()` from another resource.
    pub fn dispatch_event_cancellable_detailed(
        &mut self,
        ev: &ScriptEvent,
        host: &dyn ScriptHostApi,
    ) -> Result<(bool, Vec<ScriptError>), ScriptError> {
        // Intercept reserved client RPC response events before ordinary Lua event dispatch.
        if self.side == ScriptSide::Client
            && ev.name == EVENT_RPC_RESPONSE
            && (ev.source.is_none() || ev.source == Some(PlayerId::SERVER))
            && ev.args.len() >= 2
            && let (ScriptValue::Int(req_i64), ScriptValue::Bool(ok)) = (&ev.args[0], &ev.args[1])
            && let Ok(req_id) = u32::try_from(*req_i64)
        {
            let payload = ev.args.get(2).cloned().unwrap_or(ScriptValue::Null);
            let res = self.dispatch_server_callback_response(req_id, *ok, payload, host);
            return match res {
                Ok(_) => Ok((false, Vec::new())),
                Err(err) => Ok((false, vec![err])),
            };
        }
        // F12: Validate inbound typed network events before executing any Lua handler.
        // - Client side: validates all inbound S2C typed events.
        // - Server side: when invoked directly with a versioned typed envelope (standalone runtime),
        //   validates C2S + ACE; when invoked via `ResourceManager::dispatch_client_net_event`,
        //   validation already ran and positional args are passed directly.
        let mut validated_positional: Option<Vec<ScriptValue>> = None;
        let mut validated_named: Option<BTreeMap<String, ScriptValue>> = None;
        if ev.source.is_some() {
            if self.side == ScriptSide::Client {
                match self.typed_events.validate_inbound_s2c(&ev.name, &ev.args) {
                    Ok(Some(v)) => {
                        validated_positional = Some(v.positional_args);
                        validated_named = Some(v.named_fields);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        host.log(&err.resource, &err.to_string());
                        return Ok((false, vec![err.to_script_error()]));
                    }
                }
            } else if ev.args.len() == 1
                && matches!(
                    &ev.args[0],
                    ScriptValue::Map(m) if m.contains_key(TYPED_EVENT_ENVELOPE_VERSION_KEY)
                )
            {
                match self
                    .typed_events
                    .validate_inbound_c2s(&ev.name, &ev.args, |perm| {
                        ev.source
                            .is_some_and(|src| host.is_player_ace_allowed(src, perm))
                    }) {
                    Ok(Some(v)) => {
                        validated_positional = Some(v.positional_args);
                        validated_named = Some(v.named_fields);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        host.log(&err.resource, &err.to_string());
                        return Ok((false, vec![err.to_script_error()]));
                    }
                }
            }
        }
        let effective_args: &[ScriptValue] = validated_positional.as_deref().unwrap_or(&ev.args);
        {
            let mut br = self.bridge.lock_recover();
            br.sync_from_host(host);
            br.event_canceled = false;
        }
        self.collect_vms_into_scratch();
        // Built lazily (first VM with a typed handler): cloning the payload map per network event
        // was wasted work when no resource registered a typed handler.
        let build_typed_payload =
            |validated_named: Option<BTreeMap<String, ScriptValue>>| -> Option<ScriptValue> {
                if ev.source.is_some() {
                    if let Some(named) = validated_named {
                        Some(ScriptValue::Map(named))
                    } else if ev.args.len() == 1
                        && let ScriptValue::Map(m) = &ev.args[0]
                        && m.contains_key(TYPED_EVENT_ENVELOPE_VERSION_KEY)
                        && let Some(ScriptValue::Map(fields)) =
                            m.get(TYPED_EVENT_ENVELOPE_FIELDS_KEY)
                    {
                        Some(ScriptValue::Map(fields.clone()))
                    } else if let Some((_, spec)) = self.typed_events.get(&ev.name) {
                        let mut fields = BTreeMap::new();
                        for (i, fspec) in spec.args.iter().enumerate() {
                            if let Some(val) = effective_args.get(i)
                                && !matches!(val, ScriptValue::Null)
                            {
                                fields.insert(fspec.name.clone(), val.clone());
                            }
                        }
                        Some(ScriptValue::Map(fields))
                    } else if effective_args.len() == 1
                        && matches!(effective_args[0], ScriptValue::Map(_))
                    {
                        Some(effective_args[0].clone())
                    } else {
                        Some(ScriptValue::Map(BTreeMap::new()))
                    }
                } else {
                    None
                }
            };
        let mut typed_payload_cache: Option<Option<ScriptValue>> = None;

        let is_network = ev.source.is_some();
        let source_int = match ev.source {
            Some(p) => i64::from(p.0),
            // FiveM-style handlers read the subject player from `source` in these local server
            // hooks; the event itself stays local (`is_network == false`).
            None if self.side == ScriptSide::Server
                && matches!(
                    ev.name.as_str(),
                    "playerJoining"
                        | "playerDropped"
                        | americasm_proto::spawn_control::PLAYER_READY_EVENT
                ) =>
            {
                match ev.args.first() {
                    Some(ScriptValue::Int(id)) => *id,
                    _ => 0,
                }
            }
            None => 0,
        };
        // Only local server-originated (`!is_network`) `playerConnecting` events receive deferral
        // callbacks so untrusted remote clients can NEVER spoof `playerConnecting` (`SEC-25`).
        let connecting_deferral = if self.side == ScriptSide::Server
            && !is_network
            && ev.name == "playerConnecting"
            && ev.args.len() == 3
            && let (
                ScriptValue::Str(player_name),
                ScriptValue::Str(cta_id),
                ScriptValue::Int(token_i64),
            ) = (&ev.args[0], &ev.args[1], &ev.args[2])
            && let Ok(token) = u64::try_from(*token_i64)
        {
            Some((player_name.clone(), cta_id.clone(), token))
        } else {
            None
        };

        let mut errors: Vec<ScriptError> = Vec::new();
        let mut to_quarantine: Vec<(String, String)> = Vec::new();
        let now = self.watchdog_now();
        let only = self.event_target.clone();
        for idx in 0..self.scratch_vms.len() {
            let vm_arc = self.scratch_vms[idx].clone();
            let mut vm = vm_arc.lock().expect("vm lock");
            if only.as_deref().is_some_and(|r| vm.name != r) {
                continue;
            }

            // Fast-path 0 or 1 registered event handler without heap-allocating a `Vec<Function>`!
            enum EventFuncs {
                None,
                One(Function),
                Many(Vec<Function>),
            }
            let (funcs, typed_funcs) = {
                let mut reg = vm.regs.lock_recover();
                reg.db_calls_remaining = MAX_DB_CALLS_PER_TURN;
                let regular = if is_network && !reg.net_events.contains(&ev.name) {
                    EventFuncs::None
                } else if let Some(keys) = reg.event_handlers.get(&ev.name) {
                    match keys.as_slice() {
                        [] => EventFuncs::None,
                        [single] => match vm.lua.registry_value::<Function>(single) {
                            Ok(f) => EventFuncs::One(f),
                            Err(_) => EventFuncs::None,
                        },
                        many => EventFuncs::Many(
                            many.iter()
                                .filter_map(|k| vm.lua.registry_value::<Function>(k).ok())
                                .collect(),
                        ),
                    }
                } else {
                    EventFuncs::None
                };
                let typed = if is_network {
                    if let Some(keys) = reg.typed_net_events.get(&ev.name) {
                        match keys.as_slice() {
                            [] => EventFuncs::None,
                            [single] => match vm.lua.registry_value::<Function>(single) {
                                Ok(f) => EventFuncs::One(f),
                                Err(_) => EventFuncs::None,
                            },
                            many => EventFuncs::Many(
                                many.iter()
                                    .filter_map(|k| vm.lua.registry_value::<Function>(k).ok())
                                    .collect(),
                            ),
                        }
                    } else {
                        EventFuncs::None
                    }
                } else {
                    EventFuncs::None
                };
                (regular, typed)
            };
            if matches!(funcs, EventFuncs::None) && matches!(typed_funcs, EventFuncs::None) {
                continue;
            }

            if typed_payload_cache.is_none() && !matches!(typed_funcs, EventFuncs::None) {
                typed_payload_cache = Some(build_typed_payload(validated_named.take()));
            }
            if vm.last_source != Some(source_int) {
                let _ = vm.lua.globals().set("source", source_int);
                vm.last_source = Some(source_int);
            }

            let bridge_ref = self.bridge.clone();
            let call_one = |vm: &mut ResourceVm, func: Function| -> Result<(), ScriptError> {
                let res = if let Some((ref player_name, ref cta_id, token)) = connecting_deferral {
                    let mv = build_connecting_deferral_args(
                        &vm.lua,
                        player_name,
                        cta_id,
                        token,
                        &bridge_ref,
                    )
                    .map_err(|e| ScriptError::Runtime {
                        resource: vm.name.clone(),
                        message: e.to_string(),
                    })?;
                    let _guard = vm.watchdog.arm(None);
                    func.call::<()>(mv)
                } else if effective_args.is_empty() {
                    let _guard = vm.watchdog.arm(None);
                    func.call::<()>(())
                } else {
                    let mut mv = MultiValue::new();
                    for arg in effective_args {
                        // Functions only arrive with local events (never from the network).
                        let lv = if is_network {
                            script_to_lua_value(&vm.lua, arg)
                        } else {
                            vm.refs.to_lua(&vm.lua, arg)
                        };
                        let lv = lv.map_err(|e| {
                            ScriptError::Runtime {
                                resource: vm.name.clone(),
                                message: e.to_string(),
                            }
                        })?;
                        mv.push_back(lv);
                    }
                    let _guard = vm.watchdog.arm(None);
                    func.call::<()>(mv)
                };
                let elapsed = vm.watchdog.last_elapsed_us();
                let warned = vm.watchdog.warned();
                let tripped = vm.watchdog.tripped();
                vm.record_sample(&ev.name, elapsed, warned, tripped);
                if let Err(e) = res {
                    if tripped {
                        return Err(ScriptError::WatchdogTimeout {
                            resource: vm.name.clone(),
                            elapsed_us: elapsed,
                            budget_us: vm.watchdog.hard_us(),
                        });
                    }
                    return Err(map_lua_error(&vm.name, e));
                }
                Ok(())
            };

            let side = self.side;
            let call_one_typed = |vm: &mut ResourceVm, func: Function| -> Result<(), ScriptError> {
                let payload_val = typed_payload_cache
                    .as_ref()
                    .and_then(Option::as_ref)
                    .map(|sv| script_to_lua_value(&vm.lua, sv))
                    .transpose()
                    .map_err(|e| ScriptError::Runtime {
                        resource: vm.name.clone(),
                        message: e.to_string(),
                    })?
                    .unwrap_or(Value::Nil);
                let mut mv = MultiValue::new();
                mv.push_back(payload_val);
                if side == ScriptSide::Server {
                    mv.push_back(Value::Integer(source_int));
                }
                let res = {
                    let _guard = vm.watchdog.arm(None);
                    func.call::<()>(mv)
                };
                let elapsed = vm.watchdog.last_elapsed_us();
                let warned = vm.watchdog.warned();
                let tripped = vm.watchdog.tripped();
                vm.record_sample(&ev.name, elapsed, warned, tripped);
                if let Err(e) = res {
                    if tripped {
                        return Err(ScriptError::WatchdogTimeout {
                            resource: vm.name.clone(),
                            elapsed_us: elapsed,
                            budget_us: vm.watchdog.hard_us(),
                        });
                    }
                    return Err(map_lua_error(&vm.name, e));
                }
                Ok(())
            };

            let mut dispatch_res = match funcs {
                EventFuncs::None => Ok(()),
                EventFuncs::One(f) => call_one(&mut vm, f),
                EventFuncs::Many(list) => {
                    let mut r = Ok(());
                    for f in list {
                        if let Err(err) = call_one(&mut vm, f) {
                            r = Err(err);
                            break;
                        }
                    }
                    r
                }
            };
            if dispatch_res.is_ok() {
                dispatch_res = match typed_funcs {
                    EventFuncs::None => Ok(()),
                    EventFuncs::One(f) => call_one_typed(&mut vm, f),
                    EventFuncs::Many(list) => {
                        let mut r = Ok(());
                        for f in list {
                            if let Err(err) = call_one_typed(&mut vm, f) {
                                r = Err(err);
                                break;
                            }
                        }
                        r
                    }
                };
            }
            if let Err(err) = dispatch_res {
                if let ScriptError::WatchdogTimeout {
                    elapsed_us,
                    budget_us,
                    ..
                } = &err
                {
                    let entry_point = if is_network {
                        format!("net_event:{}", ev.name)
                    } else {
                        format!("event:{}", ev.name)
                    };
                    if let Some(history) =
                        vm.record_watchdog_strike(&entry_point, *elapsed_us, *budget_us, now)
                    {
                        to_quarantine.push((vm.name.clone(), history));
                    }
                }
                tracing::warn!(resource = %vm.name, event = %ev.name, %err, "isolated Lua dispatch_event error");
                errors.push(err);
                // Isolate failing VM: continue delivering the event to ALL remaining healthy VMs!
            }
        }
        self.scratch_vms.clear();
        for (q, history) in to_quarantine {
            self.quarantine_resource_with_history(&q, Some(host), Some(&history));
        }
        let canceled = {
            let mut br = self.bridge.lock_recover();
            let c = br.event_canceled;
            br.flush_to_host(host)?;
            c
        };
        Ok((canceled, errors))
    }
}

/// Largest Lua module `LoadResourceModule` runs.
const MAX_MODULE_BYTES: usize = 4 * 1024 * 1024;

/// `LoadResourceModule(path[, resource])`: runs a Lua file of this resource (one indexed with
/// it, so a signed resource only runs verified bytes) and returns its result. What
/// `lib.require` / `require` of ox_lib-style scripts use; only the resource's own files.
fn install_module_loader(lua: &Lua, res: &ResourceBundle) -> mlua::Result<()> {
    let bundle = Arc::new(res.clone());
    let own = res.name().to_owned();
    let f = lua.create_function(move |lua, (path, resource): (String, Option<String>)| {
        if resource.as_deref().is_some_and(|r| r != own) {
            return Err(mlua::Error::RuntimeError(format!(
                "LoadResourceModule: '{own}' can only load its own files"
            )));
        }
        if !path.to_ascii_lowercase().ends_with(".lua") {
            return Err(mlua::Error::RuntimeError(format!(
                "LoadResourceModule: '{path}' is not a .lua file"
            )));
        }
        let bytes = bundle.read_verified_file(&path).map_err(|e| {
            mlua::Error::RuntimeError(format!("module '{path}' not found in '{own}': {e}"))
        })?;
        if bytes.len() > MAX_MODULE_BYTES {
            return Err(mlua::Error::RuntimeError(format!(
                "module '{path}' is larger than {MAX_MODULE_BYTES} bytes"
            )));
        }
        let src = String::from_utf8_lossy(&bytes);
        let src = crate::hash_literals::rewrite_backtick_hashes(&src);
        crate::sandbox::reject_to_be_closed_syntax(&src)
            .map_err(|m| mlua::Error::RuntimeError(format!("{own}/{path}: {m}")))?;
        lua.load(&*src)
            .set_name(format!("@{own}/{path}"))
            .set_mode(mlua::chunk::ChunkMode::Text)
            .call::<Value>(())
    })?;
    lua.globals().set("LoadResourceModule", f)
}

/// Resumes a scheduler-owned coroutine with the CPU watchdog hooked on it, then moves the hook
/// back to the main thread (mlua keeps a single hooked thread; see `attach_watchdog_hook`).
fn resume_hooked(
    lua: &Lua,
    thread: &Thread,
    watchdog: &Arc<WatchdogState>,
    args: impl mlua::IntoLuaMulti,
) -> mlua::Result<MultiValue> {
    crate::sandbox::attach_watchdog_hook(thread, watchdog);
    let res = thread.resume::<MultiValue>(args);
    crate::sandbox::hook_current_thread(lua, watchdog);
    res
}

impl LuaScriptRuntime {
    /// Like [`ScriptRuntime::call_export`], but records `invoker` as the caller so the export
    /// sees it through `GetInvokingResource()`. The JS/WASM export bridges use this so a
    /// non-Lua resource is never mistaken for the host.
    pub fn call_export_from(
        &mut self,
        invoker: Option<&str>,
        resource: &str,
        export: &str,
        args: Vec<ScriptValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<ScriptValue, ScriptError> {
        self.bridge.lock_recover().sync_from_host(host);
        let vm_arc = {
            let vms = self.vms.lock_recover();
            let name = resolve_resource_name(&vms, &self.aliases, resource);
            vms.get(&name).cloned()
        }
        .ok_or_else(|| ScriptError::ResourceNotLoaded(resource.to_owned()))?;
        let now = self.watchdog_now();
        let (res, quarantine_history) = {
            let mut vm = vm_arc.lock().expect("vm lock");
            vm.regs.lock_recover().db_calls_remaining = MAX_DB_CALLS_PER_TURN;
            let res = vm.call_registered_export(invoker, export, &args);
            let quarantine_history = if let Err(ScriptError::WatchdogTimeout {
                elapsed_us,
                budget_us,
                ..
            }) = &res
            {
                vm.record_watchdog_strike(
                    &format!("export:{export}"),
                    *elapsed_us,
                    *budget_us,
                    now,
                )
            } else {
                None
            };
            (res, quarantine_history)
        };
        if let Some(history) = quarantine_history {
            self.quarantine_resource_with_history(resource, Some(host), Some(&history));
        }
        self.bridge.lock_recover().flush_to_host(host)?;
        res
    }
}

/// OnTick soft-budget overruns allowed in a row before quarantine.
const WATCHDOG_QUARANTINE_STRIKES: u32 = 3;
/// Score added per overrun; one clean tick removes 1 (audit lua-03). A resource that overruns on
/// more than one tick in `WATCHDOG_STRIKE_WEIGHT + 1` keeps climbing until it is quarantined.
const WATCHDOG_STRIKE_WEIGHT: u32 = 4;

fn next_watchdog_strike_score(score: u32, overran: bool) -> u32 {
    if overran {
        score.saturating_add(WATCHDOG_STRIKE_WEIGHT)
    } else {
        score.saturating_sub(1)
    }
}

fn watchdog_strikes_exhausted(score: u32) -> bool {
    score >= WATCHDOG_QUARANTINE_STRIKES * WATCHDOG_STRIKE_WEIGHT
}
impl ScriptRuntime for LuaScriptRuntime {
    fn language(&self) -> &'static str {
        "lua"
    }

    fn load_resource(
        &mut self,
        res: &ResourceBundle,
        host: &dyn ScriptHostApi,
    ) -> Result<(), ScriptError> {
        let name = res.name().to_owned();
        self.metadata
            .lock_recover()
            .insert(name.clone(), resource_metadata(res));
        // Two names that normalise to the same `res_<clean>__` DB prefix (e.g. `a-b`, `a_b`,
        // `A--B`) would share each other's SQL tables; the first one loaded keeps the namespace.
        let db_prefix = resource_db_table_prefix(&name);
        if let Some(owner) = self
            .vms
            .lock_recover()
            .keys()
            .find(|k| **k != name && resource_db_table_prefix(k) == db_prefix)
        {
            return Err(ScriptError::PermissionDenied(format!(
                "resource '{name}' shares DB table namespace '{db_prefix}' with loaded resource '{owner}'; rename one of them"
            )));
        }
        let sources = match self.side {
            ScriptSide::Server => res.load_server_script_sources()?,
            ScriptSide::Client => res.load_client_script_sources()?,
        };
        // Client `.js` scripts go to the JavaScript loader after the Lua ones.
        let (js_sources, sources): (Vec<(String, String)>, Vec<(String, String)>) =
            if self.side == ScriptSide::Client {
                sources
                    .into_iter()
                    .partition(|(rel, _)| is_client_js_script(rel))
            } else {
                (Vec::new(), sources)
            };
        self.typed_events
            .register_resource(&name, &res.manifest.events)?;

        {
            let mut br = self.bridge.lock_recover();
            br.sync_from_host(host);
            br.resource_caps.insert(
                name.clone(),
                (res.manifest.resource.api_version, res.manifest.capabilities),
            );
        }

        let (lua, watchdog) =
            create_sandboxed_vm(self.config).map_err(|e| ScriptError::Runtime {
                resource: name.clone(),
                message: e.to_string(),
            })?;
        let local_reg = Arc::new(Mutex::new(LocalReg {
            db_calls_remaining: MAX_DB_CALLS_ON_LOAD,
            ..LocalReg::default()
        }));
        let manifest_events = Arc::new(res.manifest.events.clone());
        if let Err(e) = self
            .install_bindings(
                &name,
                &lua,
                local_reg.clone(),
                &watchdog,
                manifest_events,
            )
            .and_then(|()| controls_lua::install(&lua, self.side, &self.controls))
        {
            self.typed_events.unregister_resource(&name);
            return Err(ScriptError::Runtime {
                resource: name.clone(),
                message: e.to_string(),
            });
        }

        if let Err(e) = install_module_loader(&lua, res) {
            self.typed_events.unregister_resource(&name);
            return Err(ScriptError::Runtime {
                resource: name.clone(),
                message: e.to_string(),
            });
        }

        let load_budget = self
            .config
            .hard_budget_us
            .saturating_mul(LOAD_BUDGET_MULTIPLIER);

        for (rel_path, src) in sources {
            // Many mod scripts write model and weapon hashes as `` `name` `` literals.
            let src = crate::hash_literals::rewrite_backtick_hashes(&src);
            // CfxLua additions (`+=`, `?.`, `in` unpacking, `{ .a }`, `/* */`) become plain Lua.
            let src = crate::cfx_syntax::rewrite_cfx_syntax(&src).into_owned();
            let exec_res = if let Err(message) = crate::sandbox::reject_to_be_closed_syntax(&src) {
                Err(mlua::Error::RuntimeError(format!(
                    "{name}/{rel_path}: {message}"
                )))
            } else {
                let _guard = watchdog.arm(Some(load_budget));
                // Force text-only mode (`set_mode(ChunkMode::Text)`) so compiled binary Lua
                // bytecode can NEVER bypass source inspection or exploit the Lua VM!
                lua.load(&*src)
                    .set_name(format!("@{name}/{rel_path}"))
                    .set_mode(mlua::chunk::ChunkMode::Text)
                    .exec()
            };
            let tripped = watchdog.tripped();
            let elapsed = watchdog.last_elapsed_us();
            if let Err(e) = exec_res {
                let _ = self.bridge.lock_recover().flush_to_host(host);
                self.typed_events.unregister_resource(&name);
                if tripped {
                    self.quarantine_resource_with_host(&name, Some(host));
                    return Err(ScriptError::WatchdogTimeout {
                        resource: name,
                        elapsed_us: elapsed,
                        budget_us: load_budget,
                    });
                }
                {
                    let mut br = self.bridge.lock_recover();
                    br.resource_caps.remove(&name);
                    br.blips.retain(|_, owner| owner.as_ref() != name.as_str());
                    br.blip_looks.retain(|_, b| b.resource != name.as_str());
                    br.world_markers
                        .retain(|_, owner| owner.as_ref() != name.as_str());
                    br.world_texts
                        .retain(|_, owner| owner.as_ref() != name.as_str());
                    let _ = br.ace_engine.lock_recover().revoke_resource(&name);
                }
                let _ = host.dispose_resource(&name);
                return Err(map_lua_error(&name, e));
            }
        }

        // Compiled assemblies (C#), then JavaScript for Node.js, run after the Lua scripts, over
        // the same state.
        let mut assemblies = None;
        let mut kept_all: Vec<Box<dyn std::any::Any + Send>> = Vec::new();
        let mut failure: Option<String> = None;
        if self.side == ScriptSide::Server {
            let hosted = [
                (
                    res.server_assemblies()?,
                    &self.assembly_loader,
                    "compiled assemblies (C#), which this server does not run",
                ),
                (
                    res.server_node_scripts()?,
                    &self.node_loader,
                    "JavaScript server scripts for Node.js, which this server does not run \
                     (list the resource in allow_node_resources to run them)",
                ),
            ];
            for (files, loader, refused) in hosted {
                if files.is_empty() {
                    continue;
                }
                let loaded = match loader {
                    Some(loader) => {
                        let _guard = watchdog.arm(Some(load_budget));
                        loader.load(&name, &res.root_dir, &lua, &files)
                    }
                    None => Err(format!("{} {refused}", files.len())),
                };
                match loaded {
                    Ok(kept) => kept_all.push(kept),
                    Err(message) => {
                        failure = Some(message);
                        break;
                    }
                }
            }
        } else if !js_sources.is_empty() {
            // Client JavaScript runs after the Lua scripts, over the same state, so a resource
            // may mix both like on FiveM.
            let loaded = match &self.client_js_loader {
                Some(loader) => {
                    let _guard = watchdog.arm(Some(load_budget));
                    loader.load_sources(&name, &lua, &js_sources)
                }
                None => Err(format!(
                    "{} client JavaScript file(s), which this client does not run",
                    js_sources.len()
                )),
            };
            match loaded {
                Ok(kept) => kept_all.push(kept),
                Err(message) => failure = Some(message),
            }
        }
        if let Some(message) = failure {
            // What already started (C#) stops first.
            drop(std::mem::take(&mut kept_all));
            // Roll back every command, event, export, callback, ACE rule, and queued
            // side effect registered by the Lua scripts before the `.dll`/`.js` failed
            // (matching `5657575` transactional rollback; closes PR53-04).
            {
                let mut reg = local_reg.lock_recover();
                reg.net_events.clear();
                reg.event_handlers.clear();
                reg.total_event_handlers = 0;
                reg.command_handlers.clear();
                reg.exports.clear();
                reg.server_callbacks.clear();
                reg.nui_callbacks.clear();
                reg.tick_handlers.clear();
                reg.threads.clear();
            }
            {
                let mut br = self.bridge.lock_recover();
                br.purge_resource_pending_ops(&name);
                let _ = br.flush_to_host(host);
            }
            let _ = host.dispose_resource(&name);
            return Err(ScriptError::Runtime {
                resource: name,
                message,
            });
        }
        if !kept_all.is_empty() {
            assemblies = Some(Box::new(kept_all) as Box<dyn std::any::Any + Send>);
        }

        let memory_bytes = lua.used_memory();
        let vm = ResourceVm {
            assemblies,
            name: name.clone(),
            refs: self.ref_scope(&name, &watchdog, &local_reg),
            lua,
            watchdog,
            regs: local_reg,
            recent_ticks_us: [0; METRICS_WINDOW],
            recent_len: 0,
            recent_head: 0,
            last_source: None,
            last_gc_mem: memory_bytes,
            ticks_since_gc: 0,
            consecutive_watchdog_strikes: 0,
            watchdog_strikes: WatchdogStrikeWindow::default(),
            last_hitch_log: None,
            metrics: ResourceMetrics {
                memory_bytes,
                ..ResourceMetrics::default()
            },
        };
        self.quarantined.lock_recover().remove(&name);
        {
            let mut aliases = self.aliases.lock_recover();
            for alias in &res.manifest.resource.provides {
                aliases.entry(alias.clone()).or_insert_with(|| name.clone());
            }
        }
        self.vms
            .lock_recover()
            .insert(name, Arc::new(Mutex::new(vm)));
        self.bridge.lock_recover().flush_to_host(host)?;
        Ok(())
    }

    fn unload_resource(&mut self, name: &str) -> Result<(), ScriptError> {
        self.typed_events.unregister_resource(name);
        let removed = self.vms.lock_recover().remove(name);
        func_ref::purge_resource(&self.func_refs, name);
        self.aliases.lock_recover().retain(|_, provider| provider != name);
        self.metadata.lock_recover().remove(name);
        self.command_names.lock_recover().remove(name);
        let Some(vm_arc) = removed else {
            return Err(ScriptError::ResourceNotLoaded(name.to_owned()));
        };
        {
            let mut vm = vm_arc.lock().expect("vm lock");
            // The resource's assemblies stop before its Lua state goes.
            drop(vm.assemblies.take());
            // Stop GC before dropping the VM so unguarded finalizers can never hang host teardown (`SEC-04`).
            vm.lua.gc_stop();
        }
        let mut br = self.bridge.lock_recover();
        br.blips.retain(|_, owner| owner.as_ref() != name);
        br.blip_looks.retain(|_, b| b.resource != name);
        br.world_markers.retain(|_, owner| owner.as_ref() != name);
        br.world_texts.retain(|_, owner| owner.as_ref() != name);
        br.kvp_find_handles.clear_resource(name);
        br.resource_caps.remove(name);
        let _ = br.ace_engine.lock_recover().revoke_resource(name);
        Ok(())
    }

    fn dispatch_event(
        &mut self,
        ev: &ScriptEvent,
        host: &dyn ScriptHostApi,
    ) -> Result<(), ScriptError> {
        let (_canceled, errors) = self.dispatch_event_cancellable_detailed(ev, host)?;
        match errors.into_iter().next() {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn dispatch_event_cancellable(
        &mut self,
        ev: &ScriptEvent,
        host: &dyn ScriptHostApi,
    ) -> Result<bool, ScriptError> {
        let (canceled, errors) = self.dispatch_event_cancellable_detailed(ev, host)?;
        if canceled {
            // Never allow a sibling resource's isolated error to swallow `CancelEvent()`!
            return Ok(true);
        }
        match errors.into_iter().next() {
            Some(err) => Err(err),
            None => Ok(false),
        }
    }

    fn call_export(
        &mut self,
        resource: &str,
        export: &str,
        args: Vec<ScriptValue>,
        host: &dyn ScriptHostApi,
    ) -> Result<ScriptValue, ScriptError> {
        self.call_export_from(None, resource, export, args, host)
    }

    fn tick(&mut self, dt_ms: u32, host: &dyn ScriptHostApi) -> Result<(), ScriptError> {
        self.controls
            .lock_recover()
            .begin_tick(std::time::Instant::now());
        self.bridge.lock_recover().sync_from_host(host);
        let mut first_err: Option<ScriptError> = None;
        if let Err(err) = self.dispatch_state_bag_changes(host) {
            first_err = Some(err);
        }
        if let Some(err) = self.deliver_websocket_events(host)
            && first_err.is_none()
        {
            first_err = Some(err);
        }
        if let Some(err) = self.deliver_http_responses(host)
            && first_err.is_none()
        {
            first_err = Some(err);
        }
        self.collect_vms_into_scratch();

        let mut to_quarantine: Vec<(String, Option<String>)> = Vec::new();
        let tick_now = self.watchdog_now();
        for idx in 0..self.scratch_vms.len() {
            let vm_arc = self.scratch_vms[idx].clone();
            let mut vm = vm_arc.lock().expect("vm lock");

            // Fast-path 0 or 1 tick handler without allocating a `Vec<Function>` per VM per tick!
            enum TickFuncs {
                None,
                One(Function),
                Many(Vec<Function>),
            }
            let funcs = {
                let mut reg = vm.regs.lock_recover();
                reg.db_calls_remaining = MAX_DB_CALLS_PER_TURN;
                match reg.tick_handlers.as_slice() {
                    [] => TickFuncs::None,
                    [single] => match vm.lua.registry_value::<Function>(single) {
                        Ok(f) => TickFuncs::One(f),
                        Err(_) => TickFuncs::None,
                    },
                    many => TickFuncs::Many(
                        many.iter()
                            .filter_map(|k| vm.lua.registry_value::<Function>(k).ok())
                            .collect(),
                    ),
                }
            };

            // Single cumulative per-tick CPU budget shared across ALL OnTick callbacks,
            // ALL CreateThread/SetTimeout resumes, and incremental GC (`SEC-04`).
            let hard_budget_us = vm.watchdog.hard_us();
            let mut spent_us: u64 = 0;

            let run_one =
                |vm: &mut ResourceVm, func: Function, spent: &mut u64| -> Option<ScriptError> {
                    let remaining = hard_budget_us.saturating_sub(*spent).max(1);
                    let res = {
                        let _guard = vm.watchdog.arm(Some(remaining));
                        func.call::<()>(i64::from(dt_ms))
                    };
                    let elapsed = vm.watchdog.last_elapsed_us();
                    *spent = spent.saturating_add(elapsed);
                    let warned = vm.watchdog.warned();
                    let hook_tripped = vm.watchdog.tripped();
                    let budget_exceeded = *spent >= hard_budget_us;
                    let tripped = hook_tripped || budget_exceeded;
                    vm.record_sample("tick", elapsed, warned, tripped);
                    if warned {
                        tracing::warn!(
                            resource = %vm.name,
                            elapsed_us = elapsed,
                            cumulative_us = *spent,
                            "Lua resource exceeded 0.5 ms tick warning budget"
                        );
                    }
                    if let Err(e) = res {
                        let err = if tripped {
                            ScriptError::WatchdogTimeout {
                                resource: vm.name.clone(),
                                elapsed_us: *spent,
                                budget_us: hard_budget_us,
                            }
                        } else {
                            ScriptError::Runtime {
                                resource: vm.name.clone(),
                                message: e.to_string(),
                            }
                        };
                        tracing::warn!(resource = %vm.name, %err, "isolated Lua tick error");
                        return Some(err);
                    }
                    if tripped {
                        vm.consecutive_watchdog_strikes =
                            next_watchdog_strike_score(vm.consecutive_watchdog_strikes, true);
                        let should_quarantine = hook_tripped
                            || watchdog_strikes_exhausted(vm.consecutive_watchdog_strikes);
                        if should_quarantine {
                            let err = ScriptError::WatchdogTimeout {
                                resource: vm.name.clone(),
                                elapsed_us: *spent,
                                budget_us: hard_budget_us,
                            };
                            tracing::warn!(
                                resource = %vm.name,
                                strikes = vm.consecutive_watchdog_strikes,
                                %err,
                                "isolated Lua cumulative tick watchdog abort"
                            );
                            return Some(err);
                        }
                        tracing::warn!(
                            resource = %vm.name,
                            elapsed_us = *spent,
                            budget_us = hard_budget_us,
                            strike_score = vm.consecutive_watchdog_strikes,
                            quarantine_score = WATCHDOG_QUARANTINE_STRIKES * WATCHDOG_STRIKE_WEIGHT,
                            "Lua tick exceeded soft budget (transient spike; not quarantining yet)"
                        );
                    }
                    None
                };

            let mut vm_quarantined = false;
            match funcs {
                TickFuncs::None => {}
                TickFuncs::One(f) => {
                    if let Some(err) = run_one(&mut vm, f, &mut spent_us) {
                        if matches!(err, ScriptError::WatchdogTimeout { .. }) {
                            to_quarantine.push((vm.name.clone(), None));
                            vm_quarantined = true;
                        }
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
                TickFuncs::Many(list) => {
                    for f in list {
                        if spent_us >= hard_budget_us {
                            break;
                        }
                        if let Some(err) = run_one(&mut vm, f, &mut spent_us) {
                            if matches!(err, ScriptError::WatchdogTimeout { .. }) {
                                to_quarantine.push((vm.name.clone(), None));
                                vm_quarantined = true;
                            }
                            if first_err.is_none() {
                                first_err = Some(err);
                            }
                            // Isolate rogue resource: break out of THIS VM's tick, keep ticking healthy VMs!
                            break;
                        }
                    }
                }
            }

            // Advance cooperative scheduler clock, expire timed-out RPC waiters, and step due
            // `CreateThread` / `SetTimeout` coroutines.
            // Anti-spin invariant: each due thread resumes AT MOST ONCE per `tick()` call, sharing the
            // same cumulative per-tick `hard_budget_us` deadline (`SEC-04`).
            if !vm_quarantined {
                let (now_ms, mut due, expired_cbs, expired_rpc_threads) = {
                    let mut reg = vm.regs.lock_recover();
                    reg.now_ms = reg.now_ms.saturating_add(u64::from(dt_ms));
                    let now = reg.now_ms;
                    let mut ready = Vec::new();
                    let mut i = 0;
                    while i < reg.threads.len() {
                        if reg.threads[i].wake_at_ms <= now {
                            ready.push(reg.threads.swap_remove(i));
                        } else {
                            i += 1;
                        }
                    }
                    let exp_cb_ids: Vec<u32> = reg
                        .pending_rpc_callbacks
                        .iter()
                        .filter_map(|(&id, p)| (p.expires_at_ms <= now).then_some(id))
                        .collect();
                    let mut exp_cbs = Vec::with_capacity(exp_cb_ids.len());
                    for id in exp_cb_ids {
                        if let Some(p) = reg.pending_rpc_callbacks.remove(&id) {
                            exp_cbs.push((id, p));
                        }
                    }
                    let exp_th_ids: Vec<u32> = reg
                        .pending_rpc_threads
                        .iter()
                        .filter_map(|(&id, p)| (p.expires_at_ms <= now).then_some(id))
                        .collect();
                    let mut exp_ths = Vec::with_capacity(exp_th_ids.len());
                    for id in exp_th_ids {
                        if let Some(p) = reg.pending_rpc_threads.remove(&id) {
                            exp_ths.push((id, p));
                        }
                    }
                    reg.in_flight_threads = ready.len().saturating_add(exp_ths.len());
                    (now, ready, exp_cbs, exp_ths)
                };

                // Expire timed-out callback-style RPC waiters (`TriggerServerCallback`) with zero leak!
                let mut exp_cbs_iter = expired_cbs.into_iter();
                while let Some((req_id, pending)) = exp_cbs_iter.next() {
                    let func_res = vm.lua.registry_value::<Function>(&pending.key);
                    let _ = vm.lua.remove_registry_value(pending.key);
                    if let Ok(func) = func_res {
                        let remaining = hard_budget_us.saturating_sub(spent_us).max(1);
                        let res = {
                            let _guard = vm.watchdog.arm(Some(remaining));
                            func.call::<()>((false, "timeout"))
                        };
                        let elapsed = vm.watchdog.last_elapsed_us();
                        spent_us = spent_us.saturating_add(elapsed);
                        let warned = vm.watchdog.warned();
                        let tripped = vm.watchdog.tripped() || spent_us >= hard_budget_us;
                        vm.record_sample("rpc timeout", elapsed, warned, tripped);
                        if tripped {
                            if let Some(history) = vm.record_watchdog_strike(
                                &format!("rpc_timeout_callback:{req_id}"),
                                spent_us,
                                hard_budget_us,
                                tick_now,
                            ) {
                                to_quarantine.push((vm.name.clone(), Some(history)));
                                vm_quarantined = true;
                            } else {
                                // Re-queue remaining expired callbacks for the next tick without leaking registry keys.
                                let mut reg = vm.regs.lock_recover();
                                for (rem_id, rem_cb) in exp_cbs_iter {
                                    reg.pending_rpc_callbacks.insert(rem_id, rem_cb);
                                }
                            }
                            if first_err.is_none() {
                                first_err = Some(ScriptError::WatchdogTimeout {
                                    resource: vm.name.clone(),
                                    elapsed_us: spent_us,
                                    budget_us: hard_budget_us,
                                });
                            }
                            break;
                        } else if let Err(e) = res
                            && first_err.is_none()
                        {
                            first_err = Some(map_lua_error(&vm.name, e));
                        }
                    }
                }

                // Expire timed-out coroutine-await RPC waiters (`AwaitServerCallback`) with `(false, "timeout")`!
                if !vm_quarantined {
                    let mut exp_ths_iter = expired_rpc_threads.into_iter();
                    while let Some((req_id, pending)) = exp_ths_iter.next() {
                        if let Ok(thread) = vm.lua.registry_value::<Thread>(&pending.key) {
                            let remaining = hard_budget_us.saturating_sub(spent_us).max(1);
                            let resume_res = {
                                let _guard = vm.watchdog.arm(Some(remaining));
                                resume_hooked(&vm.lua, &thread, &vm.watchdog, (false, "timeout"))
                            };
                            let elapsed = vm.watchdog.last_elapsed_us();
                            spent_us = spent_us.saturating_add(elapsed);
                            let warned = vm.watchdog.warned();
                            let tripped = vm.watchdog.tripped() || spent_us >= hard_budget_us;
                            vm.record_sample("rpc timeout", elapsed, warned, tripped);
                            if tripped {
                                let _ = vm.lua.remove_registry_value(pending.key);
                                if let Some(history) = vm.record_watchdog_strike(
                                    &format!("rpc_timeout_await:{req_id}"),
                                    spent_us,
                                    hard_budget_us,
                                    tick_now,
                                ) {
                                    vm.regs.lock_recover().in_flight_threads = 0;
                                    to_quarantine.push((vm.name.clone(), Some(history)));
                                    vm_quarantined = true;
                                } else {
                                    let mut reg = vm.regs.lock_recover();
                                    reg.in_flight_threads = reg.in_flight_threads.saturating_sub(1);
                                    for (rem_id, rem_th) in exp_ths_iter {
                                        reg.in_flight_threads =
                                            reg.in_flight_threads.saturating_sub(1);
                                        reg.pending_rpc_threads.insert(rem_id, rem_th);
                                    }
                                }
                                if first_err.is_none() {
                                    first_err = Some(ScriptError::WatchdogTimeout {
                                        resource: vm.name.clone(),
                                        elapsed_us: spent_us,
                                        budget_us: hard_budget_us,
                                    });
                                }
                                break;
                            }
                            match resume_res {
                                Ok(yielded) => {
                                    if thread.status() == ThreadStatus::Resumable {
                                        let mut reg = vm.regs.lock_recover();
                                        reg.in_flight_threads =
                                            reg.in_flight_threads.saturating_sub(1);
                                        if let Some((next_req, timeout_ms)) =
                                            extract_rpc_await(&yielded)
                                        {
                                            reg.pending_rpc_threads.insert(
                                                next_req,
                                                PendingRpcThread {
                                                    key: pending.key,
                                                    expires_at_ms: now_ms
                                                        .saturating_add(timeout_ms),
                                                },
                                            );
                                        } else {
                                            let delay_ms = extract_wait_delay_ms(&yielded);
                                            let seq = reg.alloc_seq();
                                            reg.threads.push(ScheduledThread {
                                                key: pending.key,
                                                wake_at_ms: now_ms.saturating_add(delay_ms),
                                                seq,
                                            });
                                        }
                                    } else {
                                        let _ = vm.lua.remove_registry_value(pending.key);
                                        let mut reg = vm.regs.lock_recover();
                                        reg.in_flight_threads =
                                            reg.in_flight_threads.saturating_sub(1);
                                    }
                                }
                                Err(e) => {
                                    let _ = vm.lua.remove_registry_value(pending.key);
                                    let mut reg = vm.regs.lock_recover();
                                    reg.in_flight_threads = reg.in_flight_threads.saturating_sub(1);
                                    if first_err.is_none() {
                                        first_err = Some(map_lua_error(&vm.name, e));
                                    }
                                }
                            }
                        } else {
                            let _ = vm.lua.remove_registry_value(pending.key);
                            let mut reg = vm.regs.lock_recover();
                            reg.in_flight_threads = reg.in_flight_threads.saturating_sub(1);
                        }
                    }
                }

                if !vm_quarantined && !due.is_empty() {
                    due.sort_by_key(|t| (t.wake_at_ms, t.seq));
                    // A resume that overruns the tick's budget without the hook stopping it
                    // (a short loop body caught by an OS preemption or a slow host call) counts
                    // as one strike per tick, like an `OnTick` overrun: a `Wait(0)` drawing loop
                    // survives a one-off spike, and keeps overrunning resources still quarantined.
                    let mut struck_this_tick = false;
                    for st in due {
                        if vm_quarantined {
                            let _ = vm.lua.remove_registry_value(st.key);
                            continue;
                        }
                        if spent_us >= hard_budget_us {
                            // The tick's budget is used: the thread runs next tick, first in line
                            // (it keeps its wake time). The overrun itself was counted where it
                            // happened.
                            let mut reg = vm.regs.lock_recover();
                            reg.in_flight_threads = reg.in_flight_threads.saturating_sub(1);
                            reg.threads.push(st);
                            continue;
                        }

                        let thread_res = vm.lua.registry_value::<Thread>(&st.key);
                        let Ok(thread) = thread_res else {
                            let _ = vm.lua.remove_registry_value(st.key);
                            let mut reg = vm.regs.lock_recover();
                            reg.in_flight_threads = reg.in_flight_threads.saturating_sub(1);
                            continue;
                        };

                        let remaining = hard_budget_us.saturating_sub(spent_us).max(1);
                        let resume_res = {
                            let _guard = vm.watchdog.arm(Some(remaining));
                            resume_hooked(&vm.lua, &thread, &vm.watchdog, ())
                        };
                        let elapsed = vm.watchdog.last_elapsed_us();
                        spent_us = spent_us.saturating_add(elapsed);
                        let warned = vm.watchdog.warned();
                        let hook_tripped = vm.watchdog.tripped();
                        let over = spent_us >= hard_budget_us;
                        let tripped = hook_tripped || over;
                        vm.record_sample("thread", elapsed, warned, tripped);
                        if warned {
                            tracing::warn!(
                                resource = %vm.name,
                                elapsed_us = elapsed,
                                cumulative_us = spent_us,
                                "Lua coroutine thread exceeded 0.5 ms tick warning budget"
                            );
                        }

                        let mut stop = hook_tripped;
                        if tripped && !stop && !struck_this_tick {
                            struck_this_tick = true;
                            vm.consecutive_watchdog_strikes =
                                next_watchdog_strike_score(vm.consecutive_watchdog_strikes, true);
                            stop = watchdog_strikes_exhausted(vm.consecutive_watchdog_strikes);
                        }

                        if stop {
                            let _ = vm.lua.remove_registry_value(st.key);
                            vm.regs.lock_recover().in_flight_threads = 0;
                            let err = ScriptError::WatchdogTimeout {
                                resource: vm.name.clone(),
                                elapsed_us: spent_us,
                                budget_us: hard_budget_us,
                            };
                            tracing::warn!(resource = %vm.name, %err, "isolated Lua coroutine watchdog abort");
                            to_quarantine.push((vm.name.clone(), None));
                            vm_quarantined = true;
                            if first_err.is_none() {
                                first_err = Some(err);
                            }
                            continue;
                        }
                        if over {
                            tracing::warn!(
                                resource = %vm.name,
                                elapsed_us = spent_us,
                                budget_us = hard_budget_us,
                                strike_score = vm.consecutive_watchdog_strikes,
                                "Lua coroutine exceeded the tick budget (strike, not stopped)"
                            );
                        }

                        match resume_res {
                            Ok(yielded) => {
                                if thread.status() == ThreadStatus::Resumable {
                                    let mut reg = vm.regs.lock_recover();
                                    reg.in_flight_threads = reg.in_flight_threads.saturating_sub(1);
                                    if let Some((req_id, timeout_ms)) = extract_rpc_await(&yielded)
                                    {
                                        reg.pending_rpc_threads.insert(
                                            req_id,
                                            PendingRpcThread {
                                                key: st.key,
                                                expires_at_ms: now_ms.saturating_add(timeout_ms),
                                            },
                                        );
                                    } else {
                                        let delay_ms = extract_wait_delay_ms(&yielded);
                                        let seq = reg.alloc_seq();
                                        reg.threads.push(ScheduledThread {
                                            key: st.key,
                                            wake_at_ms: now_ms.saturating_add(delay_ms),
                                            seq,
                                        });
                                    }
                                } else {
                                    let _ = vm.lua.remove_registry_value(st.key);
                                    let mut reg = vm.regs.lock_recover();
                                    reg.in_flight_threads = reg.in_flight_threads.saturating_sub(1);
                                }
                            }
                            Err(e) => {
                                let _ = vm.lua.remove_registry_value(st.key);
                                let mut reg = vm.regs.lock_recover();
                                reg.in_flight_threads = reg.in_flight_threads.saturating_sub(1);
                                let err = map_lua_error(&vm.name, e);
                                tracing::warn!(resource = %vm.name, %err, "isolated Lua coroutine runtime error");
                                if first_err.is_none() {
                                    first_err = Some(err);
                                }
                            }
                        }
                    }
                }
            }

            // Audit lua-03 & P2-2: one healthy-tick decay step per tick, applied AFTER OnTick,
            // RPC timeout handlers, and due coroutines all finish under budget, so a resource
            // without OnTick handlers cannot drain strikes before its coroutine runs.
            if !vm_quarantined && spent_us < hard_budget_us {
                vm.consecutive_watchdog_strikes =
                    next_watchdog_strike_score(vm.consecutive_watchdog_strikes, false);
            }

            // Bounded incremental GC step guarded by the CPU watchdog (`SEC-04`): triggers on
            // >=4 KiB allocation growth or every `GC_MAX_IDLE_TICKS` ticks (skipped if quarantined).
            if !vm_quarantined {
                vm.ticks_since_gc = vm.ticks_since_gc.saturating_add(1);
                let used = vm.lua.used_memory();
                if used >= vm.last_gc_mem.saturating_add(GC_MEM_GROWTH_THRESHOLD)
                    || vm.ticks_since_gc >= GC_MAX_IDLE_TICKS
                {
                    let gc_budget = hard_budget_us.saturating_sub(spent_us).max(250);
                    let _guard = vm.watchdog.arm(Some(gc_budget));
                    let _ = vm.lua.gc_step();
                    drop(_guard);
                    if vm.watchdog.tripped() {
                        let elapsed = vm.watchdog.last_elapsed_us();
                        let warned = vm.watchdog.warned();
                        vm.record_sample("thread", elapsed, warned, true);
                        if let Some(history) =
                            vm.record_watchdog_strike("gc_step", elapsed, gc_budget, tick_now)
                        {
                            to_quarantine.push((vm.name.clone(), Some(history)));
                        }
                    }
                    vm.last_gc_mem = vm.lua.used_memory();
                    vm.ticks_since_gc = 0;
                }
            }
        }

        self.scratch_vms.clear();
        for (q, history) in to_quarantine {
            self.quarantine_resource_with_history(&q, Some(host), history.as_deref());
        }
        self.bridge.lock_recover().flush_to_host(host)?;
        if let Err(err) = self.dispatch_state_bag_changes(host)
            && first_err.is_none()
        {
            first_err = Some(err);
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn metrics(&self, resource: &str) -> Option<ResourceMetrics> {
        if let Some(vm_arc) = self.vms.lock_recover().get(resource).cloned() {
            let m = vm_arc.lock().expect("vm lock").metrics_snapshot();
            return Some(m);
        }
        self.quarantined.lock_recover().get(resource).cloned()
    }
}

fn format_lua_val(v: Value) -> String {
    match v {
        Value::Nil => "nil".to_owned(),
        Value::Boolean(b) => b.to_string(),
        Value::Integer(i) => i.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.to_string_lossy().to_string(),
        _ => format!("{v:?}"),
    }
}

/// One Lua value as an SQL parameter.
fn lua_value_to_db_value(v: Value) -> mlua::Result<DbValue> {
    let db_v = match v {
        Value::Nil => DbValue::Null,
        Value::Boolean(b) => DbValue::Int(i64::from(b)),
        Value::Integer(n) => DbValue::Int(n),
        Value::Number(f) => {
            if !f.is_finite() {
                return Err(mlua::Error::RuntimeError(
                    "non-finite float SQL parameter is forbidden".to_owned(),
                ));
            }
            DbValue::Float(f)
        }
        Value::String(s) => {
            let bytes = s.as_bytes();
            if bytes.len() > MAX_DB_CELL_BYTES {
                return Err(mlua::Error::RuntimeError(format!(
                    "SQL parameter byte length {} exceeds limit {MAX_DB_CELL_BYTES}",
                    bytes.len()
                )));
            }
            match std::str::from_utf8(&bytes) {
                Ok(text) => DbValue::Text(text.to_owned()),
                Err(_) => DbValue::Blob(bytes.to_vec()),
            }
        }
        _ => {
            return Err(mlua::Error::RuntimeError(
                "unsupported Lua value type in SQL params".to_owned(),
            ));
        }
    };
    Ok(db_v)
}

fn lua_table_to_db_params(params: Option<Table>) -> mlua::Result<Vec<DbValue>> {
    let Some(tbl) = params else {
        return Ok(Vec::new());
    };
    let mut max_idx = tbl.raw_len();
    for pair in tbl.pairs::<Value, Value>() {
        let (k, _) = pair?;
        let idx = match k {
            Value::Integer(i) if i >= 1 => usize::try_from(i).unwrap_or(usize::MAX),
            _ => {
                return Err(mlua::Error::RuntimeError(
                    "DbQuery/DbExecute params must be a 1-indexed positional array".to_owned(),
                ));
            }
        };
        if idx > MAX_DB_PARAMS {
            return Err(mlua::Error::RuntimeError(format!(
                "too many SQL parameters ({idx} > {MAX_DB_PARAMS})"
            )));
        }
        if idx > max_idx {
            max_idx = idx;
        }
    }
    if max_idx > MAX_DB_PARAMS {
        return Err(mlua::Error::RuntimeError(format!(
            "too many SQL parameters ({max_idx} > {MAX_DB_PARAMS})"
        )));
    }
    let mut out = Vec::with_capacity(max_idx);
    for i in 1..=max_idx {
        let v: Value = tbl.raw_get(i)?;
        let db_v = lua_value_to_db_value(v)?;
        out.push(db_v);
    }
    Ok(out)
}

/// Result of one `MySqlExecute` call.
enum MySqlOutcome {
    Rows(Vec<DbRow>),
    Inserted(u64, i64),
    Changed(u64),
}

/// Rows as an array of tables (column names as the script wrote them) plus the column names in
/// order, or a result table with `affectedRows` / `insertId` / `changedRows` like a MySQL driver
/// returns for writes (and `nil` for the columns).
fn mysql_outcome_to_lua(lua: &Lua, outcome: MySqlOutcome) -> mlua::Result<(Value, Value)> {
    let count = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
    match outcome {
        MySqlOutcome::Rows(rows) => {
            let columns = lua.create_table()?;
            if let Some(first) = rows.first() {
                for (idx, (col, _)) in first.iter().enumerate() {
                    columns.raw_set(idx + 1, mysql_compat::restore_column_name(col))?;
                }
            }
            let rows = rows
                .into_iter()
                .map(|row| {
                    row.into_iter()
                        .map(|(col, v)| (mysql_compat::restore_column_name(&col).to_owned(), v))
                        .collect()
                })
                .collect();
            Ok((
                Value::Table(db_rows_to_lua_table(lua, rows)?),
                Value::Table(columns),
            ))
        }
        MySqlOutcome::Inserted(affected, id) => {
            let t = lua.create_table_with_capacity(0, 3)?;
            t.raw_set("affectedRows", count(affected))?;
            t.raw_set("insertId", id)?;
            t.raw_set("changedRows", 0)?;
            Ok((Value::Table(t), Value::Nil))
        }
        MySqlOutcome::Changed(affected) => {
            let t = lua.create_table_with_capacity(0, 3)?;
            t.raw_set("affectedRows", count(affected))?;
            t.raw_set("changedRows", count(affected))?;
            t.raw_set("insertId", 0)?;
            Ok((Value::Table(t), Value::Nil))
        }
    }
}

/// MySQL-style parameters: an array for `?`, or a map for `@name` / `:name` (keys with or
/// without the sigil).
fn lua_table_to_mysql_params(params: Option<Table>) -> mlua::Result<MySqlParams> {
    let Some(tbl) = params else {
        return Ok(MySqlParams::None);
    };
    let mut named = HashMap::new();
    let mut has_index = false;
    for pair in tbl.clone().pairs::<Value, Value>() {
        let (k, v) = pair?;
        match k {
            Value::String(key) => {
                if named.len() >= MAX_DB_PARAMS {
                    return Err(mlua::Error::RuntimeError(format!(
                        "too many SQL parameters (more than {MAX_DB_PARAMS})"
                    )));
                }
                let key = key.to_str()?.to_owned();
                named.insert(key, lua_value_to_db_value(v)?);
            }
            Value::Integer(_) => has_index = true,
            _ => {
                return Err(mlua::Error::RuntimeError(
                    "MySQL parameters must be a list or a table of named values".to_owned(),
                ));
            }
        }
    }
    match (has_index, named.is_empty()) {
        (true, false) => Err(mlua::Error::RuntimeError(
            "MySQL parameters mix a list with named values; use one or the other".to_owned(),
        )),
        (false, false) => Ok(MySqlParams::Named(named)),
        _ => Ok(MySqlParams::Positional(lua_table_to_db_params(Some(tbl))?)),
    }
}
fn db_rows_to_lua_table(lua: &Lua, rows: Vec<DbRow>) -> mlua::Result<Table> {
    let out = lua.create_table_with_capacity(rows.len(), 0)?;
    for (idx, row) in rows.into_iter().enumerate() {
        let row_tbl = lua.create_table_with_capacity(0, row.len())?;
        for (col, val) in row {
            let lv = match val {
                DbValue::Null => Value::Nil,
                DbValue::Int(i) => Value::Integer(i),
                DbValue::Float(f) => Value::Number(f),
                DbValue::Text(s) => Value::String(lua.create_string(s.as_bytes())?),
                DbValue::Blob(b) => Value::String(lua.create_string(&b)?),
            };
            row_tbl.raw_set(col, lv)?;
        }
        out.raw_set(idx + 1, row_tbl)?;
    }
    Ok(out)
}

fn build_connecting_deferral_args(
    lua: &Lua,
    player_name: &str,
    cta_id: &str,
    token: u64,
    bridge: &Arc<Mutex<BridgeState>>,
) -> mlua::Result<MultiValue> {
    let mut mv = MultiValue::new();
    mv.push_back(Value::String(lua.create_string(player_name.as_bytes())?));

    // Arg 2: `setKickReason(reason)`
    let br_kick = Arc::clone(bridge);
    let set_kick_reason = lua.create_function(move |_, reason: String| {
        let mut br = br_kick.lock_recover();
        if br.deferral_actions.len() < MAX_PENDING_OPS {
            let trimmed = truncate_str_bytes(&reason, 512).to_owned();
            br.deferral_actions.push(DeferralAction {
                token,
                kind: DeferralKind::Done(Some(trimmed)),
            });
        }
        Ok(())
    })?;
    mv.push_back(Value::Function(set_kick_reason));

    // Arg 3: `deferrals` table (`defer()`, `update(msg)`, `done(reason?)`)
    let def_tbl = lua.create_table_with_capacity(0, 3)?;
    {
        let br = Arc::clone(bridge);
        def_tbl.set(
            "defer",
            lua.create_function(move |_, ()| {
                let mut st = br.lock_recover();
                if st.deferral_actions.len() < MAX_PENDING_OPS {
                    st.deferral_actions.push(DeferralAction {
                        token,
                        kind: DeferralKind::Defer,
                    });
                }
                Ok(())
            })?,
        )?;
    }
    {
        let br = Arc::clone(bridge);
        def_tbl.set(
            "update",
            lua.create_function(move |_, msg: String| {
                let mut st = br.lock_recover();
                if st.deferral_actions.len() < MAX_PENDING_OPS {
                    let trimmed = truncate_str_bytes(&msg, 512).to_owned();
                    st.deferral_actions.push(DeferralAction {
                        token,
                        kind: DeferralKind::Update(trimmed),
                    });
                }
                Ok(())
            })?,
        )?;
    }
    {
        let br = Arc::clone(bridge);
        def_tbl.set(
            "done",
            lua.create_function(move |_, reason: Option<String>| {
                let mut st = br.lock_recover();
                if st.deferral_actions.len() < MAX_PENDING_OPS {
                    let clean = reason
                        .map(|r| truncate_str_bytes(r.trim(), 512).to_owned())
                        .filter(|r| !r.is_empty());
                    st.deferral_actions.push(DeferralAction {
                        token,
                        kind: DeferralKind::Done(clean),
                    });
                }
                Ok(())
            })?,
        )?;
    }
    mv.push_back(Value::Table(def_tbl));

    // Arg 4: verified Ed25519 `cta:...` identity string
    mv.push_back(Value::String(lua.create_string(cta_id.as_bytes())?));
    Ok(mv)
}

fn truncate_str_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Every identifier of a connected player, as `GetPlayerIdentifiers` lists them: the
/// `cta:<hex>` identity first, then the server's others (verified `discord:`/`steam:`/...
/// tokens, `ip:`), each once.
fn identifiers_of(br: &BridgeState, pid: PlayerId) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(primary) = br.player_identifiers.get(&pid)
        && !primary.is_empty()
    {
        out.push(primary.clone());
    }
    if let Some(extra) = br.player_federated_identities.get(&pid) {
        for tok in extra {
            if !tok.is_empty() && !out.contains(tok) {
                out.push(tok.clone());
            }
        }
    }
    out
}

/// A whole number from Lua: an integer, an integral float, or a string of one.
fn lua_whole(v: &Value) -> Option<i64> {
    match v {
        Value::Integer(n) => Some(*n),
        Value::Number(f) if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.0e15 => {
            Some(*f as i64)
        }
        Value::String(s) => s.to_str().ok()?.trim().parse().ok(),
        _ => None,
    }
}

/// The player an identifier native is asked about: FiveM scripts pass `source` as a number or
/// as a string of one.
fn identifier_player(v: Value) -> Option<PlayerId> {
    let n = lua_whole(&v)?;
    parse_lua_player_id(Value::Integer(n)).ok()
}

/// Who `NotifyPlayer` is for: a player id (a number or a string of one), or -1 / nil for every
/// player, as `TriggerClientEvent` counts.
fn notice_target(v: &Value) -> Option<EventTarget> {
    let n = match v {
        Value::Nil => return Some(EventTarget::Broadcast),
        Value::Integer(n) => *n,
        Value::Number(f) if f.is_finite() && f.fract() == 0.0 => *f as i64,
        Value::String(s) => s.to_str().ok()?.trim().parse().ok()?,
        _ => return None,
    };
    if n < 0 {
        return Some(EventTarget::Broadcast);
    }
    u16::try_from(n)
        .ok()
        .filter(|&p| p > 0)
        .map(|p| EventTarget::Player(PlayerId(p)))
}

/// A notice from `Notify` / `NotifyPlayer`: a text, or a table like ox_lib's
/// `{ title = ..., description = ..., type = 'success', duration = 5000 }` (`text` / `message`
/// for the body as other notify scripts name it). `None` when there is nothing to show.
fn lua_notice(v: &Value) -> Option<HudNotice> {
    let text = |v: Value| match v {
        Value::String(s) => s.to_str().ok().map(|s| s.to_string()),
        Value::Integer(n) => Some(n.to_string()),
        Value::Number(f) => Some(f.to_string()),
        _ => None,
    };
    let notice = match v {
        Value::Table(t) => {
            let field = |k: &str| t.raw_get::<Value>(k).ok().and_then(text);
            let body = field("description")
                .or_else(|| field("text"))
                .or_else(|| field("message"))
                .unwrap_or_default();
            let ms = t
                .raw_get::<Value>("duration")
                .ok()
                .and_then(|d| match d {
                    Value::Integer(n) => Some(n),
                    Value::Number(f) if f.is_finite() => Some(f as i64),
                    _ => None,
                })
                .map_or(americasm_scripting::notice::DEFAULT_NOTICE_MS, |d| {
                    u32::try_from(d.max(0)).unwrap_or(u32::MAX)
                });
            HudNotice::new(
                &field("title").unwrap_or_default(),
                &body,
                NoticeKind::from_word(&field("type").unwrap_or_default()),
                ms,
            )
        }
        other => HudNotice::text(&text(other.clone())?),
    };
    (!notice.is_empty()).then_some(notice)
}

fn parse_lua_player_id(v: Value) -> Result<PlayerId, String> {
    match v {
        Value::Integer(n) => u16::try_from(n)
            .ok()
            .filter(|&p| p > 0)
            .map(PlayerId)
            .ok_or_else(|| "player ID must be an integer in 1..=65535".to_owned()),
        Value::Number(f) => {
            if f.is_finite() && f.fract() == 0.0 && (1.0..=65535.0).contains(&f) {
                Ok(PlayerId(f as u16))
            } else {
                Err("player ID must be a finite integer in 1..=65535".to_owned())
            }
        }
        _ => Err("player ID must be an integer in 1..=65535".to_owned()),
    }
}

fn parse_lua_non_neg_int(v: Value) -> Result<i64, String> {
    const MAX_SAFE_F64_INT: f64 = 9_007_199_254_740_991.0; // 2^53 - 1
    match v {
        Value::Integer(n) if n >= 0 => Ok(n),
        Value::Integer(_) => Err("amount must be a non-negative integer".to_owned()),
        Value::Number(f) => {
            if f.is_finite() && f.fract() == 0.0 && (0.0..=MAX_SAFE_F64_INT).contains(&f) {
                Ok(f as i64)
            } else {
                Err("amount must be a finite non-negative integer".to_owned())
            }
        }
        _ => Err("amount must be a finite non-negative integer".to_owned()),
    }
}

fn parse_lua_delay_ms(v: Value) -> mlua::Result<u64> {
    match v {
        Value::Nil => Ok(0),
        Value::Integer(n) => Ok(if n <= 0 {
            0
        } else {
            (n as u64).min(MAX_WAIT_MS)
        }),
        Value::Number(f) => {
            if !f.is_finite() || f <= 0.0 {
                Ok(0)
            } else {
                Ok((f.floor() as u64).min(MAX_WAIT_MS))
            }
        }
        _ => Err(mlua::Error::RuntimeError(
            "delay milliseconds must be a number".to_owned(),
        )),
    }
}

fn extract_wait_delay_ms(yielded: &MultiValue) -> u64 {
    let mut iter = yielded.iter();
    let Some(Value::String(tag)) = iter.next() else {
        return 0;
    };
    if tag.as_bytes() != WAIT_SENTINEL.as_bytes() {
        return 0;
    }
    match iter.next() {
        Some(Value::Integer(n)) if *n > 0 => (*n as u64).min(MAX_WAIT_MS),
        Some(Value::Number(f)) if f.is_finite() && *f > 0.0 => (f.floor() as u64).min(MAX_WAIT_MS),
        _ => 0,
    }
}

fn extract_rpc_await(yielded: &MultiValue) -> Option<(u32, u64)> {
    let mut iter = yielded.iter();
    let Value::String(tag) = iter.next()? else {
        return None;
    };
    if tag.as_bytes() != RPC_AWAIT_SENTINEL.as_bytes() {
        return None;
    }
    let req_id = match iter.next()? {
        Value::Integer(n) => u32::try_from(*n).ok()?,
        Value::Number(f) if f.is_finite() && *f >= 1.0 => *f as u32,
        _ => return None,
    };
    let timeout_ms = match iter.next() {
        Some(Value::Integer(n)) if *n > 0 => (*n as u64).min(MAX_RPC_TIMEOUT_MS),
        Some(Value::Number(f)) if f.is_finite() && *f > 0.0 => {
            (f.floor() as u64).min(MAX_RPC_TIMEOUT_MS)
        }
        _ => DEFAULT_RPC_TIMEOUT_MS,
    };
    Some((req_id, timeout_ms))
}

/// Engine LMP3 negotiation events keep their historic `__americasm:` names for wire
/// compatibility but are reserved like `__am:*` (wire-07).
const RESERVED_LMP3_EVENT_PREFIX: &str = "__americasm:lmp3:";

fn is_reserved_system_event(name: &str) -> bool {
    let trimmed = name.trim();
    [RESERVED_SYSTEM_EVENT_PREFIX, RESERVED_LMP3_EVENT_PREFIX]
        .iter()
        .any(|prefix| {
            trimmed
                .get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        })
}

fn map_lua_error(resource: &str, err: mlua::Error) -> ScriptError {
    let msg = err.to_string();
    if msg.to_ascii_lowercase().contains("permission denied:") {
        ScriptError::PermissionDenied(msg)
    } else {
        ScriptError::Runtime {
            resource: resource.to_owned(),
            message: msg,
        }
    }
}

fn bag_filter_matches(filter: Option<&str>, bag_name: &str) -> bool {
    let Some(f) = filter else {
        return true;
    };
    if f.is_empty() {
        return true;
    }
    if f.eq_ignore_ascii_case(bag_name) {
        return true;
    }
    if f.ends_with(':') {
        return bag_name.len() >= f.len() && bag_name[..f.len()].eq_ignore_ascii_case(f);
    }
    if let Some(prefix) = f.strip_suffix('*') {
        return bag_name.len() >= prefix.len()
            && bag_name[..prefix.len()].eq_ignore_ascii_case(prefix);
    }
    false
}

fn parse_lua_convar_value(v: Value) -> mlua::Result<String> {
    match v {
        Value::String(s) => Ok(s.to_str()?.to_owned()),
        Value::Integer(i) => Ok(i.to_string()),
        Value::Number(f) if f.is_finite() => Ok(f.to_string()),
        Value::Boolean(b) => Ok(if b { "true" } else { "false" }.to_owned()),
        _ => Err(mlua::Error::RuntimeError(
            "convar value must be a string, finite number, or boolean".to_owned(),
        )),
    }
}

fn parse_lua_default_str(v: Option<Value>) -> String {
    match v {
        Some(Value::String(s)) => s.to_string_lossy().to_string(),
        Some(Value::Integer(i)) => i.to_string(),
        Some(Value::Number(f)) if f.is_finite() => f.to_string(),
        Some(Value::Boolean(b)) => if b { "true" } else { "false" }.to_owned(),
        _ => String::new(),
    }
}

fn parse_lua_default_int(v: Option<Value>) -> i64 {
    match v {
        Some(Value::Integer(i)) => i,
        Some(Value::Number(f))
            if f.is_finite() && f >= (i64::MIN as f64) && f <= (i64::MAX as f64) =>
        {
            f.trunc() as i64
        }
        Some(Value::String(s)) => s
            .to_str()
            .ok()
            .and_then(|txt| txt.trim().parse::<i64>().ok())
            .unwrap_or(0),
        _ => 0,
    }
}

fn joaat_hash_u32(name: &str) -> u32 {
    let mut hash: u32 = 0;
    for b in name.bytes() {
        hash = hash.wrapping_add(u32::from(b.to_ascii_lowercase()));
        hash = hash.wrapping_add(hash << 10);
        hash ^= hash >> 6;
    }
    hash = hash.wrapping_add(hash << 3);
    hash ^= hash >> 11;
    hash = hash.wrapping_add(hash << 15);
    hash
}

fn task_anim_name(value: &Value) -> Option<String> {
    let name = value.as_string()?.to_str().ok()?;
    ((1..=americasm_proto::facet::ANIM_NAME_MAX).contains(&name.len())
        && name.bytes().all(|byte| byte.is_ascii_graphic()))
    .then(|| name.to_string())
}

fn parse_lua_hash_u32(v: Value) -> Option<u32> {
    match v {
        Value::Integer(i) => Some(i as u32),
        Value::Number(f) if f.is_finite() => Some(f as i64 as u32),
        Value::String(s) => {
            let txt = s.to_str().ok()?;
            let trimmed = txt.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Some(hex) = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
            {
                u32::from_str_radix(hex, 16).ok()
            } else if let Ok(num) = trimmed.parse::<u32>() {
                Some(num)
            } else {
                Some(joaat_hash_u32(trimmed))
            }
        }
        _ => None,
    }
}

/// Computes RAGE9's 64-bit model key: the low 64 bits (`h1 + h2` after finalization) of
/// `MurmurHash3_x64_128(name.to_ascii_lowercase(), seed = 0)`.
pub fn rage9_model_key_u64(name: &str) -> u64 {
    const C1: u64 = 0x87c3_7b91_1142_53d5;
    const C2: u64 = 0x4cf5_ad43_2745_937f;

    #[inline]
    fn fmix64(mut k: u64) -> u64 {
        k ^= k >> 33;
        k = k.wrapping_mul(0xff51_afd7_ed55_8ccd);
        k ^= k >> 33;
        k = k.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        k ^ (k >> 33)
    }

    let bytes = name.as_bytes();
    let len = bytes.len();
    let nblocks = len / 16;
    let mut h1: u64 = 0;
    let mut h2: u64 = 0;

    for i in 0..nblocks {
        let base = i * 16;
        let mut b1 = [0u8; 8];
        let mut b2 = [0u8; 8];
        for j in 0..8 {
            b1[j] = bytes[base + j].to_ascii_lowercase();
            b2[j] = bytes[base + 8 + j].to_ascii_lowercase();
        }
        let mut k1 = u64::from_le_bytes(b1);
        let mut k2 = u64::from_le_bytes(b2);

        k1 = k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        h1 ^= k1;
        h1 = h1
            .rotate_left(27)
            .wrapping_add(h2)
            .wrapping_mul(5)
            .wrapping_add(0x52dc_e729);

        k2 = k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        h2 ^= k2;
        h2 = h2
            .rotate_left(31)
            .wrapping_add(h1)
            .wrapping_mul(5)
            .wrapping_add(0x3849_5ab5);
    }

    let tail = &bytes[nblocks * 16..];
    let mut k1: u64 = 0;
    let mut k2: u64 = 0;
    let rem = tail.len();
    if rem > 8 {
        for idx in (8..rem).rev() {
            k2 = (k2 << 8) | u64::from(tail[idx].to_ascii_lowercase());
        }
        k2 = k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        h2 ^= k2;
    }
    if rem > 0 {
        for idx in (0..rem.min(8)).rev() {
            k1 = (k1 << 8) | u64::from(tail[idx].to_ascii_lowercase());
        }
        k1 = k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        h1 ^= k1;
    }

    h1 ^= len as u64;
    h2 ^= len as u64;
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    h1 = fmix64(h1);
    h2 = fmix64(h2);
    h1.wrapping_add(h2)
}

/// Maps friendly/resource vehicle names (e.g. `police`, `patrol_cruiser`, `delivery_van`,
/// `ambulance_unit`, `cheetah`, `granger`) to canonical RAGE9 64-bit vehicle model names so
/// `/veh`, `/car`, `/garage`, and `/jobveh` all spawn real verified GTA VI vehicles.
pub fn resolve_rage9_model_alias(name: &str) -> &str {
    match name {
        "police" | "patrol_cruiser" | "police_cruiser" => "stanierg2",
        "cruiser" | "police2" | "interceptor" => "buffalo6",
        "delivery_van" | "delivery" => "bison",
        "ambulance_unit" | "ems" => "ambulance",
        "cheetah" => "cheetah2",
        "infernus" => "infernus2",
        "granger" => "granger3600lx",
        "comet" => "comet7",
        "dominator" => "dominator9",
        "coquette" => "coquette4",
        // FiveM's freemode player peds map to the two player bases the Creator uses.
        "mp_m_freemode_01" => "ag_beu_player01_m_00",
        "mp_f_freemode_01" => "ag_tss_player02_f_00",
        other => other,
    }
}

/// Parses a `SetPlayerAppearance` table. Wardrobe values are slot indices (`0` = none); negative,
/// NaN and non-number values are ignored.
fn parse_lua_appearance_patch(t: &Table) -> AppearancePatch {
    let num = |key: &str| -> Option<f64> {
        t.get::<Option<f64>>(key)
            .ok()
            .flatten()
            .filter(|v| v.is_finite() && *v >= 0.0)
    };
    let slot16 = |key: &str| num(key).map(|v| v.min(f64::from(u16::MAX)) as u16);
    let slot8 = |key: &str| num(key).map(|v| v.min(f64::from(u8::MAX)) as u8);
    AppearancePatch {
        ped_model: t
            .get::<Value>("model")
            .ok()
            .and_then(parse_lua_hash_u64)
            .filter(|h| *h != 0),
        hair_style: slot16("hair"),
        hair_color: slot8("hairColor"),
        beard_style: slot16("beard"),
        eyebrows: slot8("eyebrows"),
        top: slot16("top"),
        pants: slot16("pants"),
        shoes: slot16("shoes"),
        accessories: slot16("accessories"),
        hat: slot16("hat"),
        glasses: slot16("glasses"),
        undershirt: slot16("undershirt"),
    }
}

fn parse_lua_hash_u64(v: Value) -> Option<u64> {
    match v {
        Value::Integer(i) => Some(i as u64),
        Value::Number(f) if f.is_finite() => Some(f as i64 as u64),
        Value::String(s) => {
            let txt = s.to_str().ok()?;
            let trimmed = txt.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Some(hex) = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
            {
                u64::from_str_radix(hex, 16).ok()
            } else if let Ok(num) = trimmed.parse::<u64>() {
                Some(num)
            } else {
                let lower = trimmed.to_ascii_lowercase();
                let canonical = resolve_rage9_model_alias(&lower);
                Some(rage9_model_key_u64(canonical))
            }
        }
        _ => None,
    }
}

fn parse_lua_spawn_vehicle_opts(opts: Option<Table>) -> mlua::Result<SpawnVehicleOpts> {
    let mut out = SpawnVehicleOpts::default();
    let Some(tbl) = opts else {
        return Ok(out);
    };
    if let Ok(Value::String(s)) = tbl.get::<Value>("plate") {
        out.plate = s.to_string_lossy().trim().chars().take(16).collect();
    }
    if let Ok(v) = tbl.get::<Value>("color_primary")
        && !matches!(v, Value::Nil)
    {
        out.color_primary = parse_lua_default_int(Some(v)).clamp(0, 0x00ff_ffff) as i32;
    }
    if let Ok(v) = tbl.get::<Value>("color_secondary")
        && !matches!(v, Value::Nil)
    {
        out.color_secondary = parse_lua_default_int(Some(v)).clamp(0, 0x00ff_ffff) as i32;
    }
    if let Ok(Value::Number(f)) = tbl.get::<Value>("body_health")
        && f.is_finite()
    {
        out.body_health = (f as f32).clamp(0.0, 1000.0);
    } else if let Ok(Value::Integer(i)) = tbl.get::<Value>("body_health") {
        out.body_health = (i as f32).clamp(0.0, 1000.0);
    }
    if let Ok(Value::Number(f)) = tbl.get::<Value>("engine_health")
        && f.is_finite()
    {
        out.engine_health = (f as f32).clamp(0.0, 1000.0);
    } else if let Ok(Value::Integer(i)) = tbl.get::<Value>("engine_health") {
        out.engine_health = (i as f32).clamp(0.0, 1000.0);
    }
    if let Ok(Value::Boolean(b)) = tbl.get::<Value>("locked") {
        out.locked = b;
    }
    if let Ok(Value::String(s)) = tbl.get::<Value>("owner_identity") {
        out.owner_identity = s.to_string_lossy().trim().chars().take(96).collect();
    }
    if let Ok(v) = tbl.get::<Value>("routing_bucket")
        && !matches!(v, Value::Nil)
    {
        out.routing_bucket = parse_lua_default_int(Some(v))
            .max(0)
            .min(i64::from(u32::MAX)) as u32;
    }
    if let Ok(Value::Boolean(b)) = tbl.get::<Value>("persist") {
        out.persist = b;
    }
    Ok(out)
}

fn parse_lua_spawn_world_prop_opts(opts: Option<Table>) -> mlua::Result<SpawnWorldPropOpts> {
    let mut out = SpawnWorldPropOpts::default();
    let Some(tbl) = opts else {
        return Ok(out);
    };
    if let Ok(Value::Boolean(b)) = tbl.get::<Value>("frozen") {
        out.frozen = b;
    }
    if let Ok(v) = tbl.get::<Value>("routing_bucket")
        && !matches!(v, Value::Nil)
    {
        out.routing_bucket = parse_lua_default_int(Some(v))
            .max(0)
            .min(i64::from(u32::MAX)) as u32;
    }
    if let Ok(Value::Boolean(b)) = tbl.get::<Value>("persist") {
        out.persist = b;
    }
    if let Ok(Value::String(s)) = tbl.get::<Value>("meta_json") {
        out.meta_json = s.to_string_lossy().trim().chars().take(1024).collect();
    } else if let Ok(Value::String(s)) = tbl.get::<Value>("meta") {
        out.meta_json = s.to_string_lossy().trim().chars().take(1024).collect();
    }
    Ok(out)
}

fn parse_lua_spawn_server_ped_opts(opts: Option<Table>) -> mlua::Result<SpawnServerPedOpts> {
    let mut out = SpawnServerPedOpts::default();
    let Some(tbl) = opts else {
        return Ok(out);
    };
    if let Ok(v) = tbl.get::<Value>("routing_bucket")
        && !matches!(v, Value::Nil)
    {
        out.routing_bucket = parse_lua_default_int(Some(v))
            .max(0)
            .min(i64::from(u32::MAX)) as u32;
    }
    if let Ok(Value::Boolean(b)) = tbl.get::<Value>("frozen") {
        out.frozen = b;
    }
    if let Ok(Value::Boolean(b)) = tbl.get::<Value>("invincible") {
        out.invincible = b;
    }
    if let Ok(Value::String(s)) = tbl.get::<Value>("scenario") {
        out.scenario = s.to_string_lossy().trim().chars().take(96).collect();
    }
    if let Ok(Value::String(s)) = tbl.get::<Value>("meta_json") {
        out.meta_json = s.to_string_lossy().trim().chars().take(1024).collect();
    } else if let Ok(Value::String(s)) = tbl.get::<Value>("meta") {
        out.meta_json = s.to_string_lossy().trim().chars().take(1024).collect();
    }
    let number = |keys: &[&str]| {
        keys.iter().find_map(|k| match tbl.get::<Value>(*k) {
            Ok(Value::Integer(i)) => Some(i as f64),
            Ok(Value::Number(n)) if n.is_finite() => Some(n),
            _ => None,
        })
    };
    out.max_health = number(&["max_health", "maxHealth"]).map(|v| v as f32);
    out.health = number(&["health"]).map(|v| v as f32);
    out.death_seconds = number(&["death_seconds", "deathSeconds"])
        .map(|v| v.clamp(0.0, f64::from(u32::MAX)) as u32);
    Ok(out)
}

/// Reads `PlayPlayerSound`'s `{ volume, loop, fadeIn }` options.
fn parse_lua_play_sound_opts(opts: Option<Table>) -> PlaySoundOpts {
    let mut out = PlaySoundOpts::default();
    let Some(tbl) = opts else {
        return out;
    };
    let number = |key: &str| match tbl.get::<Value>(key) {
        Ok(Value::Integer(i)) => Some(i as f32),
        Ok(Value::Number(n)) if n.is_finite() => Some(n as f32),
        _ => None,
    };
    if let Some(v) = number("volume") {
        out.volume = v.clamp(0.0, 1.0);
    }
    if let Some(v) = number("fadeIn").or_else(|| number("fade_in")) {
        out.fade_in = v.clamp(0.0, americasm_scripting::MAX_SOUND_FADE_IN_SECS);
    }
    if let Ok(Value::Boolean(b)) = tbl.get::<Value>("loop") {
        out.looped = b;
    }
    out
}

fn parse_lua_marker_scale(opts: &Table) -> [f32; 3] {
    if let Ok(Value::Table(t)) = opts.get::<Value>("scale") {
        let sx = t
            .get::<Option<f64>>("x")
            .ok()
            .flatten()
            .or_else(|| t.get::<Option<f64>>(1).ok().flatten())
            .unwrap_or(1.0);
        let sy = t
            .get::<Option<f64>>("y")
            .ok()
            .flatten()
            .or_else(|| t.get::<Option<f64>>(2).ok().flatten())
            .unwrap_or(sx);
        let sz = t
            .get::<Option<f64>>("z")
            .ok()
            .flatten()
            .or_else(|| t.get::<Option<f64>>(3).ok().flatten())
            .unwrap_or(1.0);
        if sx.is_finite() && sy.is_finite() && sz.is_finite() {
            return [
                (sx as f32).clamp(0.15, 25.0),
                (sy as f32).clamp(0.15, 25.0),
                (sz as f32).clamp(0.15, 25.0),
            ];
        }
    } else if let Ok(Value::Number(r)) = opts.get::<Value>("radius")
        && r.is_finite()
    {
        let rad = (r as f32).clamp(0.15, 25.0);
        return [rad, rad, 1.0];
    }
    [1.0, 1.0, 1.0]
}

fn parse_lua_marker_color(opts: &Table) -> [u8; 4] {
    if let Ok(Value::Table(t)) = opts.get::<Value>("color") {
        let r = t
            .get::<Option<i64>>("r")
            .ok()
            .flatten()
            .or_else(|| t.get::<Option<i64>>(1).ok().flatten())
            .unwrap_or(0x4C)
            .clamp(0, 255) as u8;
        let g = t
            .get::<Option<i64>>("g")
            .ok()
            .flatten()
            .or_else(|| t.get::<Option<i64>>(2).ok().flatten())
            .unwrap_or(0xA3)
            .clamp(0, 255) as u8;
        let b = t
            .get::<Option<i64>>("b")
            .ok()
            .flatten()
            .or_else(|| t.get::<Option<i64>>(3).ok().flatten())
            .unwrap_or(0xE8)
            .clamp(0, 255) as u8;
        let a = t
            .get::<Option<i64>>("a")
            .ok()
            .flatten()
            .or_else(|| t.get::<Option<i64>>(4).ok().flatten())
            .unwrap_or(0xFF)
            .clamp(0, 255) as u8;
        return [r, g, b, a];
    }
    [0x4C, 0xA3, 0xE8, 0xFF]
}

fn parse_lua_shop_appearance_patch(
    shop_id: &str,
    kind: ShopKind,
    patch: &Table,
) -> ShopAppearanceRequest {
    let mut req = match kind {
        ShopKind::Clothing => ShopAppearanceRequest::clothing(shop_id),
        ShopKind::Barber => ShopAppearanceRequest::barber(shop_id),
    };
    let get_u16 = |k: &str| -> Option<u16> {
        patch
            .get::<Option<i64>>(k)
            .ok()
            .flatten()
            .and_then(|v| u16::try_from(v).ok())
    };
    let get_u8 = |k: &str| -> Option<u8> {
        patch
            .get::<Option<i64>>(k)
            .ok()
            .flatten()
            .and_then(|v| u8::try_from(v).ok())
    };
    req.hair_style = get_u16("hair_style");
    req.hair_color = get_u8("hair_color");
    req.beard_style = get_u16("beard_style");
    req.top_drawable = get_u16("top_drawable");
    req.top_texture = get_u8("top_texture");
    req.pants_drawable = get_u16("pants_drawable");
    req.pants_texture = get_u8("pants_texture");
    req.shoes_drawable = get_u16("shoes_drawable");
    req.shoes_texture = get_u8("shoes_texture");
    req.accessories_drawable = get_u16("accessories_drawable");
    req.accessories_texture = get_u8("accessories_texture");
    req.hat = get_u16("hat");
    req.glasses = get_u16("glasses");
    req.undershirt = get_u16("undershirt");
    // A game character's outfit hash (see `CharacterAppearance::outfit`).
    req.outfit = patch
        .get::<Option<i64>>("outfit")
        .ok()
        .flatten()
        .and_then(|v| u32::try_from(v).ok());
    req
}

#[cfg(test)]
mod watchdog_strike_tests {
    use super::*;

    #[test]
    fn watchdog_counts_completed_slow_steps_once_per_tick() {
        let host = americasm_scripting::InMemoryHostApi::new();
        let dir = std::env::temp_dir().join(format!("watchdog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("resource.toml"),
            "[resource]\nname = 'slow-step'\nversion = '1.0.0'\n[scripts]\nserver = ['main.lua']\n",
        )
        .unwrap();
        for script in [
            "OnTick(function() delay() end)",
            "OnTick(function() delay() end) OnTick(function() error('budget spent') end)",
            "CreateThread(function() while true do delay() Wait(0) end end)",
        ] {
            std::fs::write(dir.join("main.lua"), script).unwrap();
            let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
            let mut rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
            rt.load_resource(&bundle, &host).unwrap();
            {
                let vm = rt.vms.lock_recover()["slow-step"].clone();
                let vm = vm.lock_recover();
                let delay = vm
                    .lua
                    .create_function(|_, ()| {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        Ok(())
                    })
                    .unwrap();
                vm.lua.globals().set("delay", delay).unwrap();
            }
            for _ in 0..2 {
                rt.tick(40, &host).unwrap();
                assert!(!rt.is_quarantined("slow-step"), "{script}");
            }
            assert!(matches!(
                rt.tick(40, &host),
                Err(ScriptError::WatchdogTimeout { .. })
            ));
            assert!(rt.is_quarantined("slow-step"), "{script}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn overrun_every_other_tick_reaches_quarantine() {
        let mut score = 0;
        let mut quarantined = false;
        for tick in 0..64u32 {
            score = next_watchdog_strike_score(score, tick % 2 == 0);
            if watchdog_strikes_exhausted(score) {
                quarantined = true;
                break;
            }
        }
        assert!(
            quarantined,
            "a resource that stalls every other tick must be quarantined"
        );
    }

    #[test]
    fn three_in_a_row_quarantine_and_rare_spikes_do_not() {
        let mut score = 0;
        for _ in 0..2 {
            score = next_watchdog_strike_score(score, true);
            assert!(!watchdog_strikes_exhausted(score));
        }
        score = next_watchdog_strike_score(score, true);
        assert!(watchdog_strikes_exhausted(score));

        let mut score = 0;
        for tick in 0..1_000u32 {
            score = next_watchdog_strike_score(score, tick % 8 == 0);
            assert!(!watchdog_strikes_exhausted(score), "tick {tick}");
        }
    }

    #[test]
    fn rage9_model_key_u64_matches_verified_anchors() {
        let anchors = [
            ("coquette4", 0x96F7_9E5E_3405_B7E9u64),
            ("COQUETTE4", 0x96F7_9E5E_3405_B7E9u64),
            ("tempesta", 0xC5DF_EB18_0225_A12Au64),
            ("buffalo", 0x4A10_7770_FE63_D53Au64),
            ("granger3600lx", 0xEAA6_3C6E_490A_96D5u64),
            ("stockade", 0xBD61_21AD_5672_9DC4u64),
            ("stanierg2", 0xBF0A_70C5_2349_C98Fu64),
            ("buffalo6", 0x006F_B871_5D52_8CAEu64),
            ("player_story000_00", 0x6B13_B6B4_3F95_9856u64),
            ("cheetah2", 0xA7F6_AF9F_0637_077Cu64),
            ("sultan", 0x17E4_7FD6_41C9_4862u64),
        ];
        for (name, expected) in anchors {
            assert_eq!(
                rage9_model_key_u64(name),
                expected,
                "mismatch for model name {name}"
            );
        }
        assert_eq!(resolve_rage9_model_alias("police"), "stanierg2");
        assert_eq!(resolve_rage9_model_alias("patrol_cruiser"), "stanierg2");
        assert_eq!(resolve_rage9_model_alias("delivery_van"), "bison");
        assert_eq!(resolve_rage9_model_alias("ambulance_unit"), "ambulance");
        assert_eq!(resolve_rage9_model_alias("cheetah"), "cheetah2");
        assert_eq!(resolve_rage9_model_alias("granger"), "granger3600lx");
    }
    #[test]
    fn poisoned_bridge_lock_does_not_break_later_calls() {
        let rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
        let bridge = rt.bridge.clone();
        let _ = std::thread::spawn(move || {
            let _g = bridge.lock().unwrap();
            panic!("poison");
        })
        .join();
        assert!(rt.bridge.is_poisoned());
        rt.set_db_bridge(None);
        rt.set_kvp_bridge(None);
    }

    #[test]
    fn replace_host_cache_full_prunes_departed_targets_and_preserves_flags_and_lp() {
        let rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
        {
            let mut br = rt.bridge.lock_recover();
            br.bag_cache.entry(BagTarget::Global).or_default().insert(
                "__cta_lp_health".to_owned(),
                (BagValue::Int(100), false),
            );
        }
        for cycle in 1..=1_200u16 {
            let pid = PlayerId(cycle);
            rt.replace_host_cache_full(
                HashMap::from([(pid, [0.0, 0.0, 30.0])]),
                vec![
                    (
                        BagTarget::Global,
                        "srv:secret".to_owned(),
                        BagValue::Str("keep".to_owned()),
                        false,
                    ),
                    (
                        BagTarget::Player(pid),
                        "economy:balance".to_owned(),
                        BagValue::Int(250),
                        true,
                    ),
                    (
                        BagTarget::Player(pid),
                        "srv:priv".to_owned(),
                        BagValue::Bool(true),
                        false,
                    ),
                ],
            );
            assert_eq!(rt.bag_cache_target_count(), 2);
            // Departed player absent from next full snapshot must be completely pruned.
            rt.replace_host_cache_full(
                HashMap::new(),
                vec![(
                    BagTarget::Global,
                    "srv:secret".to_owned(),
                    BagValue::Str("keep".to_owned()),
                    false,
                )],
            );
            assert_eq!(rt.bag_cache_target_count(), 1);
        }
        let br = rt.bridge.lock_recover();
        let global = br.bag_cache.get(&BagTarget::Global).unwrap();
        assert_eq!(
            global.get("__cta_lp_health"),
            Some(&(BagValue::Int(100), false))
        );
        assert_eq!(
            global.get("srv:secret"),
            Some(&(BagValue::Str("keep".to_owned()), false))
        );
    }

    #[test]
    fn epoch_gated_host_cache_sync_skips_unchanged_and_rebuilds_on_any_mutation() {
        let rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
        let mut calls = 0usize;
        assert!(rt.replace_host_cache_full_if_changed(
            HashMap::from([(PlayerId(1), [1.0, 2.0, 3.0])]),
            10,
            || {
                calls += 1;
                vec![(
                    BagTarget::Global,
                    "world:weather".to_owned(),
                    BagValue::Str("CLEAR".to_owned()),
                    true,
                )]
            },
        ));
        assert_eq!(calls, 1);

        // Same epoch: updates player positions without invoking the bag snapshot closure.
        assert!(!rt.replace_host_cache_full_if_changed(
            HashMap::from([(PlayerId(1), [9.0, 8.0, 7.0])]),
            10,
            || {
                calls += 1;
                Vec::new()
            },
        ));
        assert_eq!(calls, 1);
        assert_eq!(
            rt.bridge.lock_recover().player_positions.get(&PlayerId(1)),
            Some(&[9.0, 8.0, 7.0])
        );

        // Lua write invalidates the cached epoch, forcing a rebuild even on the same source epoch.
        {
            let mut br = rt.bridge.lock_recover();
            br.write_bag(
                &Arc::from("res"),
                BagTarget::Global,
                "world:weather",
                BagValue::Str("RAIN".to_owned()),
                true,
            );
        }
        assert!(rt.replace_host_cache_full_if_changed(HashMap::new(), 10, || {
            calls += 1;
            vec![(
                BagTarget::Global,
                "world:weather".to_owned(),
                BagValue::Str("CLEAR".to_owned()),
                true,
            )]
        }));
        assert_eq!(calls, 2);
        assert_eq!(
            rt.bridge
                .lock_recover()
                .get_bag(BagTarget::Global, "world:weather"),
            Some(&BagValue::Str("CLEAR".to_owned()))
        );
    }

    #[test]
    fn sync_qa_02_tick_loop_preserves_bag_cache_epoch_and_prunes_deleted_keys() {
        use americasm_proto::StateBagStore;
        use americasm_scripting::{InMemoryHostApi, ScriptRuntime};

        let mut store = StateBagStore::new();
        store.apply_authoritative(
            BagTarget::Global,
            "world:weather",
            BagValue::Str("CLEAR".to_owned()),
            true,
        );
        store.apply_authoritative(
            BagTarget::Player(PlayerId(1)),
            "player:temp",
            BagValue::Int(42),
            true,
        );

        let host = InMemoryHostApi::new();
        let mut rt = LuaScriptRuntime::new(ScriptSide::Server, LuaSandboxConfig::default());
        let players = HashMap::from([(PlayerId(1), [1.0, 2.0, 3.0])]);

        // Tick 1: initial population builds bag_cache exactly once; subsequent runtime.tick()
        // MUST see the matching host epoch and skip rebuilding!
        host.sync_state_bags_from(&store);
        assert!(rt.replace_host_cache_full_if_changed(
            players.clone(),
            store.mutation_epoch(),
            || store
                .iter_entries()
                .map(|(t, k, v, _, rep)| (t, k.to_owned(), v.clone(), rep))
                .collect::<Vec<_>>(),
        ));
        rt.tick(40, &host).expect("tick 1");
        assert_eq!(
            rt.bag_cache_rebuild_count(),
            1,
            "SYNC-QA-02: sync_from_host inside tick() must hit matching epoch (0 extra rebuilds)"
        );

        // Ticks 2..=10 with unchanged bags: 0 rebuilds across both sync_snapshot and tick()!
        for _ in 0..9 {
            host.sync_state_bags_from(&store);
            assert!(!rt.replace_host_cache_full_if_changed(
                players.clone(),
                store.mutation_epoch(),
                || -> Vec<(BagTarget, String, BagValue, bool)> {
                    panic!("bag snapshot closure must not run when epoch is unchanged")
                },
            ));
            rt.tick(40, &host).expect("unchanged tick");
        }
        assert_eq!(rt.bag_cache_rebuild_count(), 1);
        assert_eq!(
            rt.bridge
                .lock_recover()
                .get_bag(BagTarget::Player(PlayerId(1)), "player:temp"),
            Some(&BagValue::Int(42))
        );

        // Delete a key from the authoritative store: next sync prunes it cleanly in 1 rebuild!
        store.apply_authoritative(
            BagTarget::Player(PlayerId(1)),
            "player:temp",
            BagValue::Null,
            true,
        );
        host.sync_state_bags_from(&store);
        assert!(rt.replace_host_cache_full_if_changed(
            players.clone(),
            store.mutation_epoch(),
            || store
                .iter_entries()
                .map(|(t, k, v, _, rep)| (t, k.to_owned(), v.clone(), rep))
                .collect::<Vec<_>>(),
        ));
        rt.tick(40, &host).expect("tick after delete");
        assert_eq!(rt.bag_cache_rebuild_count(), 2);
        assert_eq!(
            rt.bridge
                .lock_recover()
                .get_bag(BagTarget::Player(PlayerId(1)), "player:temp"),
            None,
            "SYNC-QA-02: deleted bag key must be pruned from bag_cache"
        );
        assert_eq!(
            rt.bridge
                .lock_recover()
                .get_bag(BagTarget::Global, "world:weather"),
            Some(&BagValue::Str("CLEAR".to_owned()))
        );
    }
}

#[cfg(test)]
mod queue_event_tests {
    use super::*;

    fn client_part(i: i64) -> OutboundEvent {
        OutboundEvent::Client {
            resource: "bigpush".to_owned(),
            name: "big:part".to_owned(),
            target: EventTarget::Player(PlayerId(1)),
            args: vec![ScriptValue::Int(i)],
        }
    }

    /// A resource that splits a large value sends one client event per part: far more than the
    /// 512 other queued operations may take. Past its own limit an event is counted, reported
    /// by the next flush and never dropped without a trace.
    #[test]
    fn client_events_get_their_own_limit_and_overflow_is_reported() {
        let mut br = BridgeState::default();
        for i in 0..2_000 {
            assert!(br.queue_event(client_part(i)), "part {i} is queued");
        }
        // Local events keep the old per-call limit.
        assert!(!br.queue_event(OutboundEvent::Local {
            resource: "bigpush".to_owned(),
            name: "done".to_owned(),
            args: Vec::new(),
        }));
        for i in 2_000..MAX_PENDING_CLIENT_EVENTS as i64 {
            assert!(br.queue_event(client_part(i)));
        }
        assert!(!br.queue_event(client_part(-1)));
        assert_eq!(br.dropped_events, 2);
        assert_eq!(
            br.first_dropped_event,
            Some(("bigpush".to_owned(), "done".to_owned()))
        );

        let host = americasm_scripting::InMemoryHostApi::new();
        br.flush_to_host(&host).expect("flush");
        assert_eq!(br.dropped_events, 0);
        assert_eq!(br.first_dropped_event, None);
        let sent = host.drain_outbound_events();
        assert_eq!(sent.len(), MAX_PENDING_CLIENT_EVENTS);
        for (i, ev) in sent.iter().enumerate() {
            let OutboundEvent::Client { args, .. } = ev else {
                panic!("only client events were queued");
            };
            assert_eq!(
                args,
                &vec![ScriptValue::Int(i as i64)],
                "parts keep their order"
            );
        }
    }

    /// A client script that splits a value sends one `TriggerServerEvent` per part, like a
    /// server resource does with client events.
    #[test]
    fn server_bound_parts_from_a_client_script_share_the_network_limit() {
        let mut br = BridgeState::default();
        for i in 0..MAX_PENDING_CLIENT_EVENTS as i64 {
            assert!(br.queue_event(OutboundEvent::Server {
                resource: "bigsend".to_owned(),
                name: "up:part".to_owned(),
                args: vec![ScriptValue::Int(i)],
            }));
        }
        assert!(!br.queue_event(OutboundEvent::Server {
            resource: "bigsend".to_owned(),
            name: "up:part".to_owned(),
            args: Vec::new(),
        }));
        assert_eq!(br.dropped_events, 1);
    }
}
