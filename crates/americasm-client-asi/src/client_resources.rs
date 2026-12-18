//! Client-side LMP2-Authenticated BLAKE3 Resource Sync, PSO-safe `americasm-vfs` Mounting,
//! and Sandboxed Lua 5.4 Script Execution for standalone `americasm.asi`.
//!
//! - Consumes resource file hashes strictly from encrypted LMP2 `ResourceManifest` packets
//!   (`ClientTransport::authenticated_manifests()`), never trusting unauthenticated HTTP `/manifest`.
//! - Downloads asset bytes (`/asset/<blake3>`) on a non-blocking background thread so game FPS
//!   never stalls, verifying every payload against LMP2-authenticated `(blake3, size)`.
//! - Stores verified assets exclusively inside `<data-mp>\resource-cache\<blake3>`.
//! - Feeds live `LocalPlayerSnapshot` directly into `InMemoryHostApi` + `LuaScriptRuntime`
//!   (zero fake Lua prelude shims, real Rust `ScriptBlip` handles, native `__am:rpc:*` RPC,
//!   static `@dep/path` imports, and deterministic `ResourceOwnershipRegistry` teardown).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use americasm_nui::{
    AssetResolver, NuiBackendMode, NuiError, NuiFocusState, NuiManager, VIRTUAL_HOST_PREFIX,
    VirtualHostMapper,
};
use americasm_proto::{
    BagTarget, BagValue, NetEntityId, PlayerId, PlayerState, ServerProfile, ShopZone, StateBagStore,
    VehicleState,
};
use americasm_resources::{
    CapabilitiesManifest, ExportsManifest, FileKind, ImportsManifest, IndexedFile, NuiLayer,
    NuiManifest, ResourceBundle, ResourceManifest, ResourceMeta, ScriptsManifest, StreamManifest,
    parse_resource_toml, private_cache, validate_relative_path,
};
use americasm_script_lua::LuaScriptRuntime;
use americasm_script_lua::sandbox::{DEFAULT_MEMORY_LIMIT_BYTES, LuaSandboxConfig};
use americasm_scripting::{
    CONVAR_STATE_BAG_PREFIX, ClientWorldOp, ConVarScope, EVENT_RPC_RESPONSE, HudNotice,
    InMemoryHostApi, KvpBridge, KvpValue, LocalPlayerSnapshot, MAX_CLIENT_KVP_BYTES_PER_RESOURCE,
    MAX_CLIENT_KVP_KEYS_PER_RESOURCE, MAX_NUI_CALLBACKS_PER_TICK, OutboundEvent, OwnedKind,
    OwnedWeapon, ResourceMetrics, ScriptBlip, ScriptError, ScriptEvent, ScriptHostApi,
    ScriptRuntime, ScriptSide, ScriptValue, ScriptWorldMarker, ScriptWorldText, decode_script_args,
    encode_script_args, validate_kvp_key, validate_kvp_prefix, validate_kvp_resource,
    validate_kvp_value,
};
use americasm_vfs::{
    MountTable, ResourceCacheStore, ResourceVramBudgetTracker, StreamingManifest, vfs_budget_bytes,
};

pub const EVENT_RESOURCE_HOT_RELOAD: &str = "cta:resource_hot_reload";
pub const EVENT_RESOURCE_STOPPED: &str = "cta:resource_stopped";
pub const MAX_TOAST_TEXT_CHARS: usize = 180;
pub const MAX_HELP_TEXT_CHARS: usize = 160;
/// The longest notice title shown, in characters.
pub const MAX_TOAST_TITLE_CHARS: usize = 48;

/// Rounds of local events raised by local event handlers delivered in one flush.
const MAX_LOCAL_EVENT_ROUNDS: usize = 8;
/// The resource whose `ui/theme.js` and fonts the built-in pages load from its own origin.
const SHARED_UI_RESOURCE: &str = "americasm-lib";

#[derive(Clone, Debug)]
pub struct LocalPlayerNativeState {
    /// The local player's server id. The players map handed to the tick also holds remote
    /// players, so its first key is the local player only when it has the lowest id.
    pub player_id: Option<PlayerId>,
    pub pos: [f32; 3],
    pub heading_deg: f32,
    pub health: f32,
    pub in_vehicle: bool,
    pub current_shop: Option<ShopZone>,
    /// What the weapon wheel lists (`GetOwnedWeapons`).
    pub weapons: Vec<OwnedWeapon>,
    /// The item in the hands (0 = empty hands).
    pub held_weapon: u32,
    /// Vehicles players sit in (`GetVehiclePedIsIn` and the like), see [`script_vehicles`].
    pub vehicles: Vec<americasm_scripting::ScriptVehicle>,
    /// The server's clock and weather while it controls them (client `GetWorldTime`).
    pub world_env: Option<americasm_scripting::WorldEnvView>,
    /// The game's pause menu, map or settings screen is up (`IsPauseMenuActive`).
    pub game_paused: bool,
    /// The game's radio for the player (`GetPlayerRadioState`).
    pub radio: americasm_scripting::GameRadioState,
    /// The player's armor bar `0..=100`, `None` without worn armor (`GetPlayerArmour`).
    pub armor: Option<f32>,
}

impl Default for LocalPlayerNativeState {
    fn default() -> Self {
        Self {
            player_id: None,
            pos: [0.0; 3],
            heading_deg: 0.0,
            health: 200.0,
            in_vehicle: false,
            current_shop: None,
            weapons: Vec::new(),
            held_weapon: 0,
            vehicles: Vec::new(),
            world_env: None,
            game_paused: false,
            radio: americasm_scripting::GameRadioState::default(),
            armor: None,
        }
    }
}

pub use americasm_scripting::MAX_SCRIPT_VEHICLES;

/// The vehicles client scripts see (see [`americasm_scripting::script_vehicles`]).
pub fn script_vehicles<'a>(
    world: &'a [(NetEntityId, VehicleState)],
    players: impl IntoIterator<Item = (PlayerId, &'a PlayerState)>,
) -> Vec<americasm_scripting::ScriptVehicle> {
    americasm_scripting::script_vehicles(world.iter().map(|(id, st)| (*id, st)), players)
}

/// The weather preset whose hash the server sends (`joaat` of the lower-case name), named the
/// way server scripts' `GetWorldWeather` names it; other hashes as `0x...`.
pub fn weather_preset_name(hash: u32) -> String {
    const PRESETS: [&str; 10] = [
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
    PRESETS
        .iter()
        .find(|name| crate::metaped_wardrobe::joaat(name) == hash)
        .map_or_else(|| format!("0x{hash:08X}"), |name| (*name).to_owned())
}

/// `env`'s clock after `elapsed` real time at the server's rate (one game minute every two
/// seconds), unless it is frozen.
pub fn clock_after(
    env: &americasm_scripting::WorldEnvView,
    elapsed: std::time::Duration,
) -> americasm_scripting::WorldEnvView {
    if env.frozen {
        return env.clone();
    }
    let start = u64::from(env.hour) * 3600 + u64::from(env.minute) * 60 + u64::from(env.second);
    let t = (start + elapsed.as_secs() * 30 + u64::from(elapsed.subsec_millis()) * 30 / 1000) % 86_400;
    americasm_scripting::WorldEnvView {
        hour: (t / 3600) as u8,
        minute: (t / 60 % 60) as u8,
        second: (t % 60) as u8,
        ..env.clone()
    }
}

pub type AuthenticatedManifestMap = BTreeMap<String, BTreeMap<String, ([u8; 32], u64)>>;

const MAX_ASSET_BYTES: usize = 64 * 1024 * 1024;
/// Same limits as the transport's manifest table (`americasm-proto` client.rs
/// `MAX_MANIFEST_RESOURCES` / `MAX_MANIFEST_FILES_PER_RESOURCE`); `MAX_TOTAL_SYNC_BYTES` still
/// bounds the work per job.
const MAX_SYNC_RESOURCES: usize = 128;
const MAX_FILES_PER_RESOURCE: usize = 1024;
const MAX_TOTAL_SYNC_BYTES: u64 = 256 * 1024 * 1024;

/// Disk budget of the client's resource cache (`<data-mp>\resource-cache`), shared by every
/// server the player joins. Room for several full downloads (`MAX_TOTAL_SYNC_BYTES` each), so
/// files stay cached between joins and servers (#141).
const RESOURCE_CACHE_DISK_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// The resource cache's budget: never below [`RESOURCE_CACHE_DISK_BYTES`]. The profile's VFS
/// budget was meant for mounted stream files; as the disk cap it was smaller than one server's
/// download on `Standard`, so a join dropped its own files and the next join fetched them again.
fn resource_cache_budget(profile: ServerProfile) -> u64 {
    vfs_budget_bytes(profile).max(RESOURCE_CACHE_DISK_BYTES)
}
/// Client scripts run on the game's script thread every frame, like FiveM, so `Wait(0)` means
/// "next frame" and per-frame drawing (`DrawText`, markers, disabled controls) works as written.
/// Above 240 fps frames are skipped so a very high frame rate does not multiply script cost; the
/// draws of the last script tick stay on screen in between.
const CLIENT_LUA_FRAME_MIN_INTERVAL: Duration = Duration::from_micros(4_166);
/// The old fixed 20 Hz client script tick, kept as a fallback a server can switch on with
/// `setr client_script_rate 20` (or a player with `AMERICASM_CLIENT_SCRIPT_RATE=20`).
const CLIENT_LUA_LEGACY_INTERVAL: Duration = Duration::from_millis(50);
/// Work that does not need frame rate (UI theme check, NUI frame status) stays at 20 Hz.
const CLIENT_SLOW_WORK_INTERVAL: Duration = Duration::from_millis(50);

/// Replicated convar `client_script_rate` as it arrives in the global state bag.
const CLIENT_SCRIPT_RATE_BAG: &str = "__convar:client_script_rate";

/// How often client scripts run: every frame (default) or the legacy 20 Hz.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientScriptRate {
    EveryFrame,
    Legacy20Hz,
}

impl ClientScriptRate {
    /// Reads `client_script_rate` (`frame` | `20`); anything else is the default, every frame.
    pub fn parse(value: Option<&str>) -> Self {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("20" | "20hz" | "legacy") => Self::Legacy20Hz,
            _ => Self::EveryFrame,
        }
    }

    /// The player's own override wins over the server's choice, for troubleshooting.
    fn current(state_bags: &StateBagStore) -> Self {
        static PLAYER_OVERRIDE: std::sync::OnceLock<Option<ClientScriptRate>> =
            std::sync::OnceLock::new();
        if let Some(rate) = *PLAYER_OVERRIDE.get_or_init(|| {
            std::env::var("AMERICASM_CLIENT_SCRIPT_RATE")
                .ok()
                .map(|v| Self::parse(Some(&v)))
        }) {
            return rate;
        }
        match state_bags.get(BagTarget::Global, CLIENT_SCRIPT_RATE_BAG) {
            Some(BagValue::Str(s)) => Self::parse(Some(s)),
            _ => Self::EveryFrame,
        }
    }

    fn min_interval(self) -> Duration {
        match self {
            Self::EveryFrame => CLIENT_LUA_FRAME_MIN_INTERVAL,
            Self::Legacy20Hz => CLIENT_LUA_LEGACY_INTERVAL,
        }
    }
}

/// Milliseconds for the script clock from the time since the last tick, carrying the sub-
/// millisecond rest so that 16.7 ms frames add up to real time instead of 16 ms each.
fn script_dt_ms(elapsed: Duration, carry_us: &mut u64) -> u32 {
    let total = (elapsed.as_micros().min(250_000) as u64).saturating_add(*carry_us);
    *carry_us = total % 1_000;
    (total / 1_000) as u32
}
/// Wall-clock budget per Lua tick. 480 us stopped ordinary resources for good the first time
/// the OS preempted the game thread (3.4 ms for a few GetEntityCoords calls on a loaded PC).
/// 4 ms still stopped a busy HUD for good on a fast PC (6.8 ms in one tick at 55 fps while
/// the game was paging in the world). 12 ms stops a runaway loop within one frame, and
/// repeated overruns below it are caught by the strike score in americasm-script-lua.
#[cfg(not(debug_assertions))]
const CLIENT_LUA_HARD_BUDGET_US: u64 = 12_000;
/// Debug builds (and shared 2-vCPU CI runners) run unoptimized Rust and can face
/// 15-25 ms OS scheduling quanta, so they get a wider budget to avoid false quarantines.
#[cfg(debug_assertions)]
const CLIENT_LUA_HARD_BUDGET_US: u64 = 50_000;
const CLIENT_LUA_WARN_BUDGET_US: u64 = 1_000;

// ---------------------------------------------------------------------------
// Live download progress (for the loading screen)
// ---------------------------------------------------------------------------

/// What the running download batch is doing, so a long download shows movement on the loading
/// screen instead of a frozen bar. Written by the resource-sync thread at each file and read by
/// the game thread through [`live_sync_progress`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SyncLiveProgress {
    /// Files and bytes in the batch; files already in the cache count as done at once.
    pub files_total: usize,
    pub files_done: usize,
    pub bytes_total: u64,
    pub bytes_done: u64,
    /// `resource/file` being fetched now and its size; empty between files.
    pub current: String,
    pub current_bytes: u64,
    /// Bytes received from the network in this batch (cached files add nothing), for the speed.
    pub net_bytes: u64,
}

static LIVE_SYNC: Mutex<Option<SyncLiveProgress>> = Mutex::new(None);
/// Generation of the last batch the sync worker finished; `u64::MAX` before the first.
static SYNC_DONE_GENERATION: AtomicU64 = AtomicU64::new(u64::MAX);
/// Bytes of the current file received so far, bumped by the HTTP read loops.
static LIVE_FILE_RECEIVED: AtomicU64 = AtomicU64::new(0);

/// The running batch's progress, with the part of the current file received so far counted in
/// `bytes_done`. `None` before the first batch.
pub fn live_sync_progress() -> Option<SyncLiveProgress> {
    let mut p = LIVE_SYNC.lock().ok()?.clone()?;
    let got = LIVE_FILE_RECEIVED.load(Ordering::Relaxed);
    p.net_bytes = p.net_bytes.saturating_add(got);
    if !p.current.is_empty() {
        p.bytes_done = p
            .bytes_done
            .saturating_add(got.min(p.current_bytes))
            .min(p.bytes_total);
    }
    Some(p)
}

fn live_update(f: impl FnOnce(&mut SyncLiveProgress)) {
    if let Ok(mut guard) = LIVE_SYNC.lock() {
        f(guard.get_or_insert_with(SyncLiveProgress::default));
    }
}

fn live_close_file(p: &mut SyncLiveProgress) {
    if !p.current.is_empty() {
        p.files_done = (p.files_done + 1).min(p.files_total);
        p.bytes_done = p
            .bytes_done
            .saturating_add(p.current_bytes)
            .min(p.bytes_total);
        p.current.clear();
        p.current_bytes = 0;
    }
}

/// Starts a batch of `files` files holding `bytes` bytes.
fn live_begin_batch(files: usize, bytes: u64) {
    LIVE_FILE_RECEIVED.store(0, Ordering::Relaxed);
    live_update(|p| {
        *p = SyncLiveProgress {
            files_total: files,
            bytes_total: bytes,
            ..SyncLiveProgress::default()
        };
    });
}

/// Moves on to the next file; the previous one counts as done.
fn live_begin_file(resource: &str, path: &str, bytes: u64) {
    let got = LIVE_FILE_RECEIVED.swap(0, Ordering::Relaxed);
    live_update(|p| {
        p.net_bytes = p.net_bytes.saturating_add(got);
        live_close_file(p);
        p.current = format!("{resource}/{path}");
        p.current_bytes = bytes;
    });
}

/// Ends the batch: every file counts as handled (failures are reported per resource).
fn live_end_batch() {
    let got = LIVE_FILE_RECEIVED.swap(0, Ordering::Relaxed);
    live_update(|p| {
        p.net_bytes = p.net_bytes.saturating_add(got);
        live_close_file(p);
        p.files_done = p.files_total;
        p.bytes_done = p.bytes_total;
    });
}

pub fn verify_authenticated_asset_bytes(
    auth_manifests: &AuthenticatedManifestMap,
    resource: &str,
    path: &str,
    bytes: &[u8],
) -> bool {
    let Some((expected_hash, expected_size)) = auth_manifests
        .get(resource)
        .and_then(|files| files.get(path))
    else {
        return false;
    };
    if bytes.len() as u64 != *expected_size {
        return false;
    }
    blake3::hash(bytes) == blake3::Hash::from_bytes(*expected_hash)
}

pub fn infer_file_kind_from_path(rel_path: &str) -> FileKind {
    let lower = rel_path.to_ascii_lowercase();
    if lower.starts_with('@') || lower.starts_with("shared/") || lower.ends_with(".shared.lua") {
        FileKind::SharedScript
    } else if lower.starts_with("stream/") {
        FileKind::StreamAsset
    } else if lower.starts_with("ui/")
        || lower.starts_with("nui/")
        || lower.ends_with(".html")
        || lower.ends_with(".css")
        || lower.ends_with(".js")
        || lower.ends_with(".svg")
        || lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".webp")
        || lower.ends_with(".woff2")
    {
        FileKind::NuiFile
    } else if lower.ends_with(".lua") {
        FileKind::ClientScript
    } else {
        FileKind::StreamAsset
    }
}

fn is_symlink_or_reparse_point(meta: &std::fs::Metadata) -> bool {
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

struct SyncJob {
    asset_addr: SocketAddr,
    cache_dir: PathBuf,
    profile: ServerProfile,
    generation: u64,
    auth_manifests: AuthenticatedManifestMap,
    /// BLAKE3 hashes of files used by running resources; the worker never evicts them.
    keep_hashes: Vec<String>,
}

struct SyncBatchResult {
    generation: u64,
    verified_auth: AuthenticatedManifestMap,
    bundles: Vec<ResourceBundle>,
    downloaded_files: usize,
    cached_hits: usize,
    errors: Vec<String>,
}

#[derive(Default, Debug)]
pub struct ClientScriptFlush {
    pub server_events: Vec<(String, Vec<u8>)>,
    pub state_bag_writes: Vec<(BagTarget, String, BagValue, bool)>,
    pub logs: Vec<(String, String)>,
    pub notifications: Vec<HudNotice>,
    pub proximity_chat: Option<String>,
    pub help_text: Option<String>,
    pub nui_focus: Option<NuiFocusState>,
    pub nui_callbacks_processed: usize,
    /// Core F06 scoreboard NUI callbacks (`blocks:toggleVoice`, `blocks:toggleText`, etc.)
    /// intercepted from WebView2 for direct runtime dispatch (`ClientBlockManager`).
    pub player_block_nui_callbacks: Vec<(String, PlayerId)>,
    pub client_world_ops: Vec<ClientWorldOp>,
}

pub struct ClientResourceManager {
    runtime: LuaScriptRuntime,
    host: InMemoryHostApi,
    /// Which engine ground probe `GetGroundZAt` uses (see `ensure_ground_probe`).
    ground_probe_key: Option<(usize, usize)>,
    /// Whether client scripts got the game native caller (`InvokeNative`).
    native_host_set: bool,
    /// Which game screen effects `GetScreenEffects` and `StopScreenEffect` use.
    screen_effects_key: Option<crate::screen_effects::ScreenEffectAddrs>,
    /// Which game gearbox access the gearbox functions use (see `ensure_gearbox`).
    gearbox_key: Option<crate::vehicle_gearbox::GearboxAddrs>,
    vfs: MountTable,
    vfs_cache: Option<ResourceCacheStore>,
    nui: NuiManager,
    /// Last `ui:theme` sent to the web UIs and how many frames were mounted then: a new frame
    /// or a changed server theme sends it again.
    theme_sent: Option<(String, usize)>,
    /// The server's loading page (a resource's `[nui].loadscreen`) while it is up.
    loadscreen: Option<crate::loadscreen::LoadScreen>,
    /// A loading page already closed this session: resources started later do not open one.
    loadscreen_done: bool,
    /// Client scripts' DUIs (`CreateDui`) and where they are placed.
    duis: crate::dui_place::DuiPlacer,
    nui_attached_hwnd: usize,
    nui_attached_dir: Option<PathBuf>,
    /// The last failed attach (window, profile dir, when to try again, failures so far). Only a
    /// live attachment is cached in `nui_attached_*`; a failure is retried with backoff.
    nui_attach_retry: Option<(usize, PathBuf, Instant, u32)>,
    shared_bundles: Arc<RwLock<BTreeMap<String, ResourceBundle>>>,
    active_bundles: BTreeMap<String, ResourceBundle>,
    last_auth_manifest: AuthenticatedManifestMap,
    asset_http_addr: Option<SocketAddr>,
    /// The game server this session's resources come from (for the advertised asset port).
    server_udp_addr: Option<SocketAddr>,
    cache_dir: PathBuf,
    profile: ServerProfile,
    generation: u64,
    // A newer worker job replaces the previous one, even if it targeted another resource.
    pending_sync: BTreeSet<String>,
    sync_job_tx: Option<Sender<SyncJob>>,
    sync_rx: Option<Receiver<SyncBatchResult>>,
    /// A finished download batch taken off `sync_rx` and not applied yet: the transport poll
    /// receives it while the world loads, the next script tick loads its resources.
    ready_batch: Option<SyncBatchResult>,
    syncing: bool,
    last_lua_tick: Option<Instant>,
    /// Sub-millisecond rest of the script clock between ticks (see [`script_dt_ms`]).
    lua_dt_carry_us: u64,
    /// Last run of the work that stays at 20 Hz (see [`CLIENT_SLOW_WORK_INTERVAL`]).
    last_slow_work: Option<Instant>,
    downloaded_count: usize,
    cached_hit_count: usize,
    pending_notifications: Vec<HudNotice>,
    /// Script errors, watchdog stops and start-time `print` lines, sent with the next flush.
    pending_script_lines: Vec<(String, String)>,
    script_errors: crate::script_log::ScriptErrorLog,
    pending_help_text: Option<String>,
    /// An owner or browser changed outside a script flush. Refresh input routing next time.
    nui_focus_dirty: bool,
    /// Server events a resource sent from its start handlers, sent with the next flush.
    pending_server_events: Vec<(String, Vec<u8>)>,
    /// Engine-loadable stream files of loaded resources, for [`crate::engine_stream`].
    pending_stream_plans: Vec<crate::engine_stream::StreamPlan>,
    /// Resources of this connection that did not download or start, with the first reason.
    failed_resources: BTreeMap<String, String>,
    /// The player's picks on resources' settings tabs for this server, and their file.
    settings_saved: americasm_scripting::settings_tabs::SavedValues,
    settings_saved_path: Option<PathBuf>,
    /// Tracks `host.commands().len()` so lazily registered Lua commands sync into F01 Palette.
    last_synced_command_count: usize,
    /// What client scripts drew in the last tick (`DrawText`, `DrawRect`), shown until the next.
    script_draws: Arc<americasm_scripting::draw::DrawFrame>,
}

impl Default for ClientResourceManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientResourceManager {
    pub fn new() -> Self {
        let sandbox = LuaSandboxConfig {
            memory_limit_bytes: DEFAULT_MEMORY_LIMIT_BYTES,
            warn_budget_us: CLIENT_LUA_WARN_BUDGET_US,
            hard_budget_us: CLIENT_LUA_HARD_BUDGET_US,
            gc_step_kb: 8,
        };
        let mut runtime = LuaScriptRuntime::new(ScriptSide::Client, sandbox);
        runtime.set_draw_host(Some(Arc::new(crate::script_draw::GameDrawHost::default())));
        runtime.set_cfx_host(Some(Arc::new(crate::cfx_natives::GameCfx)));
        runtime.set_player_language(crate::system_language::read().as_deref());
        runtime.set_client_js_loader(Some(Arc::new(americasm_script_qjs::QuickJsLoader::new())));
        Self {
            runtime,
            host: InMemoryHostApi::new(),
            ground_probe_key: None,
            native_host_set: false,
            screen_effects_key: None,
            gearbox_key: None,
            vfs: MountTable::new(),
            vfs_cache: None,
            nui: NuiManager::new_headless(),
            theme_sent: None,
            loadscreen: None,
            loadscreen_done: false,
            duis: Default::default(),
            nui_attached_hwnd: 0,
            nui_attached_dir: None,
            nui_attach_retry: None,
            shared_bundles: Arc::new(RwLock::new(BTreeMap::new())),
            active_bundles: BTreeMap::new(),
            last_auth_manifest: BTreeMap::new(),
            asset_http_addr: None,
            server_udp_addr: None,
            cache_dir: PathBuf::new(),
            profile: ServerProfile::default(),
            generation: 0,
            pending_sync: BTreeSet::new(),
            sync_job_tx: None,
            sync_rx: None,
            ready_batch: None,
            syncing: false,
            last_lua_tick: None,
            lua_dt_carry_us: 0,
            last_slow_work: None,
            pending_script_lines: Vec::new(),
            script_errors: crate::script_log::ScriptErrorLog::default(),
            downloaded_count: 0,
            cached_hit_count: 0,
            pending_notifications: Vec::new(),
            pending_help_text: None,
            nui_focus_dirty: false,
            pending_server_events: Vec::new(),
            pending_stream_plans: Vec::new(),
            failed_resources: BTreeMap::new(),
            settings_saved: Default::default(),
            settings_saved_path: None,
            last_synced_command_count: 0,
            script_draws: Arc::default(),
        }
    }

    /// What client scripts drew in the last tick, for the HUD snapshot.
    pub fn script_draws(&self) -> Arc<americasm_scripting::draw::DrawFrame> {
        Arc::clone(&self.script_draws)
    }

    /// Takes the tick's drawing from the scripts; logs when scripts start or stop drawing.
    fn swap_script_draws(&mut self) {
        let frame = self.runtime.take_draw_frame();
        if frame.is_empty() != self.script_draws.is_empty() {
            crate::diag_log::log(
                "script_draw",
                &format!(
                    "items={} anchored={}",
                    frame.items.len(),
                    frame.items.iter().filter(|i| i.anchor().is_some()).count()
                ),
            );
        }
        if !(frame.is_empty() && self.script_draws.is_empty()) {
            self.script_draws = Arc::new(frame);
        }
    }

    /// Carries out the resources' settings tab requests (`AddSettingsTab` and the rest) and tells
    /// each resource what the player changed on its tabs (`americasm:settingChanged`). `saved` is
    /// the file of this server's picks: a tab added again gets the player's saved picks, told to
    /// its resource as changes.
    pub fn tick_settings_tabs(&mut self, saved: Option<PathBuf>) -> ClientScriptFlush {
        use crate::settings_tabs::server_tabs;
        use americasm_scripting::settings_tabs::{SavedValues, TabOp};
        if saved != self.settings_saved_path {
            self.settings_saved = saved
                .as_deref()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .map(|t| SavedValues::parse(&t))
                .unwrap_or_default();
            self.settings_saved_path = saved;
        }
        let ops = self.host.drain_settings_tab_ops();
        let installed = crate::settings_tabs::installed();
        let mut tell: Vec<(String, String, String, Option<u32>)> = Vec::new();
        for (resource, op) in ops {
            if !installed {
                continue;
            }
            match op {
                TabOp::Set(mut tab) => {
                    let picks: Vec<(String, u32)> = tab
                        .sections
                        .iter()
                        .flat_map(|s| &s.rows)
                        .filter_map(|r| {
                            self.settings_saved
                                .get(&resource, &tab.id, &r.id)
                                .map(|v| (r.id.clone(), v))
                        })
                        .collect();
                    for (row, v) in picks {
                        if tab.set(&row, v) {
                            tell.push((resource.clone(), tab.id.clone(), row, Some(v)));
                        }
                    }
                    server_tabs::apply(&resource, &TabOp::Set(tab));
                }
                op => server_tabs::apply(&resource, &op),
            }
        }
        if installed {
            for (resource, tab, row, v) in server_tabs::poll() {
                if let Some(v) = v {
                    self.settings_saved.set(&resource, &tab, &row, v);
                }
                tell.push((resource, tab, row, v));
            }
        }
        if tell.is_empty() {
            return ClientScriptFlush::default();
        }
        for (resource, tab, row, v) in tell {
            if let Err(e) = self
                .runtime
                .settings_changed(&resource, &tab, &row, v, &self.host)
            {
                crate::diag_log::log(
                    "settings_tabs_resource",
                    &format!("{resource} {tab}.{row}: {e}"),
                );
            }
        }
        if self.settings_saved.take_dirty()
            && let Some(path) = &self.settings_saved_path
        {
            let text = self.settings_saved.to_text();
            let res = crate::sp_isolation::guard_mp_write_path_io(path).and_then(|p| {
                if let Some(dir) = p.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                std::fs::write(p, text)
            });
            if let Err(e) = res {
                crate::diag_log::log("settings_tabs_resource", &format!("picks not saved: {e}"));
            }
        }
        self.drain_flush()
    }

    /// Stream files of resources loaded since the last call (engine registration happens on the
    /// main thread once the world is up; see [`crate::engine_stream`]).
    pub fn take_stream_plans(&mut self) -> Vec<crate::engine_stream::StreamPlan> {
        std::mem::take(&mut self.pending_stream_plans)
    }

    pub fn loaded_count(&self) -> usize {
        self.active_bundles.len()
    }

    /// The game-engine stream files in the server's resource list (what the player is asked
    /// about before any of them is mounted).
    pub fn stream_prompt(&self) -> crate::stream_consent::Prompt {
        crate::stream_consent::summarize(
            self.last_auth_manifest
                .values()
                .flat_map(|files| files.iter().map(|(path, (_, size))| (path.as_str(), *size))),
        )
    }

    /// Returns `(synced_resources, total_authenticated_resources)` for the loading progress screen.
    pub fn sync_progress(&self) -> (usize, usize) {
        (self.active_bundles.len(), self.last_auth_manifest.len())
    }

    /// Returns `true` while a background BLAKE3 resource sync batch is actively downloading.
    pub fn is_syncing(&self) -> bool {
        self.syncing
    }

    /// The running batch has finished downloading and waits to be applied: that happens on the
    /// next in-world tick (`poll_and_tick`), which does not run on the loading screen.
    pub fn sync_downloaded(&self) -> bool {
        self.syncing && SYNC_DONE_GENERATION.load(Ordering::Acquire) == self.generation
    }

    /// Files across the server's resource list (with the resource count, a change means the list
    /// is still arriving).
    pub fn manifest_file_count(&self) -> usize {
        self.last_auth_manifest.values().map(BTreeMap::len).sum()
    }

    /// Resources in the server's list that are not running, with why (`"did not start"` when no
    /// download error was seen). Only meaningful while nothing is downloading.
    pub fn failed_resources(&self) -> Vec<(String, String)> {
        self.last_auth_manifest
            .keys()
            .filter(|name| !self.active_bundles.contains_key(*name))
            .map(|name| {
                let why = self
                    .failed_resources
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| "did not start".to_owned());
                (name.clone(), why)
            })
            .collect()
    }

    /// Fetches every resource that is not running again on the next sync (the loading screen's
    /// Retry). Running resources are left alone.
    pub fn retry_failed(&mut self) {
        let missing: Vec<String> = self
            .last_auth_manifest
            .keys()
            .filter(|name| !self.active_bundles.contains_key(*name))
            .cloned()
            .collect();
        for name in &missing {
            self.last_auth_manifest.remove(name);
        }
        self.failed_resources.clear();
        crate::diag_log::log(
            "resource_sync_retry",
            &format!("resources={}", missing.join(",")),
        );
    }

    pub fn loaded_resources(&self) -> Vec<String> {
        self.runtime.loaded_resources()
    }

    /// Returns a read-only reference to the PSO-safe `stream/` VFS [`MountTable`].
    pub fn vfs(&self) -> &MountTable {
        &self.vfs
    }

    /// Returns the number of currently mounted PSO-safe `stream/` VFS assets.
    pub fn vfs_mounted_count(&self) -> usize {
        self.vfs.len()
    }

    /// Returns the deterministic `CStreaming` manifest of all mounted `stream/` assets.
    pub fn vfs_streaming_manifest(&self) -> StreamingManifest {
        self.vfs.streaming_manifest()
    }

    /// The size of the `stream/` files each resource has mounted.
    pub fn stream_bytes_by_resource(&self) -> BTreeMap<String, u64> {
        self.vfs.stream_bytes_by_resource()
    }

    /// Returns live per-resource client Lua metrics `(name, metrics, owned_handles)` for `F8 resmon`.
    pub fn resource_metrics_snapshot(&self) -> Vec<(String, ResourceMetrics, usize)> {
        let mut names: Vec<String> = self.active_bundles.keys().cloned().collect();
        for loaded in self.runtime.loaded_resources() {
            if !names.contains(&loaded) {
                names.push(loaded);
            }
        }
        names.sort();
        names
            .into_iter()
            .map(|name| {
                let metrics = self.runtime.metrics(&name).unwrap_or_default();
                let handles = self.host.owned_handle_count(&name);
                (name, metrics, handles)
            })
            .collect()
    }

    /// Returns all active resource-owned coordinate blips registered via native `AddBlipForCoord`.
    pub fn active_blips(&self) -> Vec<ScriptBlip> {
        self.host.blips()
    }

    /// Returns all active resource-owned 3D ground markers registered via `RegisterWorldMarker`.
    pub fn active_world_markers(&self) -> Vec<ScriptWorldMarker> {
        self.host.world_markers()
    }

    /// Returns all active resource-owned floating 3D world prompts registered via `RegisterWorldText`.
    pub fn active_world_texts(&self) -> Vec<ScriptWorldText> {
        self.host.world_texts()
    }

    /// Returns the `RegisterKeyMapping` entries of the loaded client resources.
    pub fn script_key_mappings(&self) -> Vec<americasm_scripting::ScriptKeyMapping> {
        self.host.key_mappings()
    }

    /// Updates the current tick's edge-triggered gameplay control state and focus suppression flag
    /// consulted by client Lua `IsControlJustPressed(controlName)`.
    pub fn set_control_input_state(&self, pressed: BTreeSet<String>, suppressed: bool) {
        self.host
            .set_control_input_state(pressed.clone(), suppressed);
        self.runtime.sync_control_input_state(pressed, suppressed);
    }

    /// One game frame of input for client Lua `IsControlPressed(group, control)` and friends.
    pub fn feed_control_frame(&self, frame: &americasm_script_lua::controls::ControlFrame) {
        self.runtime.feed_control_frame(frame);
    }

    /// Keys and pad inputs of the controls client scripts disabled in their last tick.
    pub fn control_block_masks(&self, now: Instant) -> americasm_script_lua::controls::BlockMasks {
        self.runtime.control_block_masks(now)
    }

    /// Returns active owned handle count for `resource` in the client `ResourceOwnershipRegistry`.
    pub fn owned_handle_count(&self, resource: &str) -> usize {
        self.host.owned_handle_count(resource)
    }

    /// Returns total pending client RPC waiters across loaded VMs.
    pub fn pending_rpc_count(&self) -> usize {
        self.runtime.pending_rpc_count()
    }

    /// Reads a State Bag entry from the client's host snapshot (useful for diagnostics & tests).
    pub fn get_state_bag(&self, target: BagTarget, key: &str) -> Option<BagValue> {
        self.host.get_state_bag(target, key)
    }

    /// Returns a read-only reference to the client's [`NuiManager`].
    pub fn nui(&self) -> &NuiManager {
        &self.nui
    }

    /// Returns a mutable reference to the client's [`NuiManager`].
    pub fn nui_mut(&mut self) -> &mut NuiManager {
        &mut self.nui
    }

    /// Attaches the live WebView2 NUI compositor to `parent_hwnd` with isolated profile directory
    /// `<data-mp>\nui-cache\` (never touching Singleplayer `data\`). Automatically degrades to
    /// `HeadlessFallback` if WebView2 runtime is absent.
    pub fn attach_nui_hwnd(&mut self, parent_hwnd: usize, nui_cache_dir: PathBuf) -> bool {
        self.attach_nui_hwnd_with_dir(parent_hwnd, nui_cache_dir, None)
    }

    /// Attaches the live WebView2 NUI compositor to `parent_hwnd`, also checking `asi_dll_dir`
    /// for a bundled `WebView2Loader.dll` before direct Edge WebView2 Runtime discovery.
    pub fn attach_nui_hwnd_with_dir(
        &mut self,
        parent_hwnd: usize,
        nui_cache_dir: PathBuf,
        asi_dll_dir: Option<PathBuf>,
    ) -> bool {
        self.attach_nui_profile(parent_hwnd, &nui_cache_dir, asi_dll_dir.as_deref())
    }

    pub(crate) fn attach_nui_profile(
        &mut self,
        parent_hwnd: usize,
        nui_cache_dir: &Path,
        asi_dll_dir: Option<&Path>,
    ) -> bool {
        if parent_hwnd == 0
            || (self.nui_attached_hwnd == parent_hwnd
                && self.nui_attached_dir.as_deref() == Some(nui_cache_dir))
        {
            return self.nui_attached_hwnd != 0;
        }
        let now = Instant::now();
        if let Some((hwnd, dir, retry_at, _)) = &self.nui_attach_retry
            && *hwnd == parent_hwnd
            && dir == nui_cache_dir
            && now < *retry_at
        {
            return false;
        }
        // A retry can make an already requested panel visible. If attachment
        // fails, release input even when its resource has not sent another update.
        self.nui_focus_dirty = true;
        if self.nui_attached_hwnd != 0
            && self.nui_attached_dir.as_deref() != Some(nui_cache_dir)
        {
            // Another server's profile: close the old browser before opening the new one.
            self.nui.detach_live_webview2();
            self.nui_attached_hwnd = 0;
            self.nui_attached_dir = None;
        }
        let requested_dir = nui_cache_dir.to_owned();
        // The WebView2 user-data folder receives a full browser profile: SP-isolation guard it.
        let nui_cache_dir = match crate::sp_isolation::guard_mp_write_path(nui_cache_dir) {
            Ok(p) => p,
            Err(e) => {
                crate::diag_log::log("nui_attach", &format!("nui-cache path rejected: {e}"));
                self.note_nui_attach_failure(parent_hwnd, requested_dir, now);
                return false;
            }
        };
        let bundles_arc = Arc::clone(&self.shared_bundles);
        // A refused file reaches the page as a bare 403, so the log is the only place a server
        // owner can see why a page stays blank (an inline <script>, say). Once per URL.
        let refused = Arc::new(std::sync::Mutex::new(std::collections::HashSet::<String>::new()));
        let resolver: AssetResolver = Arc::new(move |url: &str| {
            let guard = bundles_arc
                .read()
                .map_err(|_| NuiError::AssetNotFound(url.to_owned()))?;
            let res = VirtualHostMapper::resolve_bundle_map(&guard, url);
            if let Err(e) = &res
                && let mut seen = refused
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                && seen.len() < 256
                && seen.insert(url.to_owned())
            {
                crate::diag_log::log("nui_asset_refused", &format!("url={url} err={e}"));
            }
            res
        });
        let attached = self.nui.try_attach_live_webview2_with_dir(
            parent_hwnd,
            nui_cache_dir,
            asi_dll_dir.map(Path::to_owned),
            resolver,
        );
        crate::diag_log::log(
            "nui_attach",
            &format!(
                "hwnd=0x{parent_hwnd:x} live={attached} mode={:?} detail={}",
                self.nui.backend_mode(),
                self.nui.last_attach_detail(),
            ),
        );
        if attached {
            self.nui_attached_hwnd = parent_hwnd;
            self.nui_attached_dir = Some(requested_dir);
            self.nui_attach_retry = None;
        } else {
            self.note_nui_attach_failure(parent_hwnd, requested_dir, now);
        }
        attached
    }

    /// Schedules the next attach attempt for a window and profile that just failed: 2 s, then
    /// doubling up to a minute, so a transient WebView2 fault heals without retrying every tick.
    fn note_nui_attach_failure(&mut self, hwnd: usize, dir: PathBuf, now: Instant) {
        let failures = match &self.nui_attach_retry {
            Some((h, d, _, n)) if *h == hwnd && *d == dir => n.saturating_add(1),
            _ => 1,
        };
        let backoff = Duration::from_secs(2)
            .saturating_mul(1 << failures.saturating_sub(1).min(5))
            .min(Duration::from_secs(60));
        self.nui_attach_retry = Some((hwnd, dir, now + backoff, failures));
    }

    /// Forwards `WM_SIZE` / `WM_MOVE` dimensions to [`NuiManager::resize`].
    pub fn resize_nui(&mut self, width: u32, height: u32) {
        self.nui.resize(width, height);
    }

    /// Executes the unblockable `Shift+Esc` emergency escape hatch releasing NUI focus & cursor.
    pub fn emergency_release_nui_focus(&mut self) {
        // Releasing the owner hands focus to the next waiting lease, so release them all.
        for _ in 0..64 {
            let Some(owner) = self.host.nui_focus_owner() else {
                break;
            };
            let _ = self.host.release_nui_focus(&owner);
        }
        self.nui.user_emergency_release_focus_at(Instant::now());
    }

    /// Unloads a single client resource cleanly: fires `onClientResourceStop`, disposes all
    /// `ResourceOwnershipRegistry` handles, unmounts VFS, and unregisters its NUI frame/focus lease.
    pub fn unload_resource(&mut self, name: &str) {
        for cmd in self.duis.drop_resource(name) {
            self.nui.send_dui_cmd(cmd);
        }
        if let Err(e) = self.runtime.dispatch_event(
            &ScriptEvent {
                name: "onClientResourceStop".to_owned(),
                source: None,
                args: vec![ScriptValue::Str(name.to_owned())],
            },
            &self.host,
        ) {
            self.note_script_error(&e);
        }
        if self
            .runtime
            .unload_resource_with_host(name, &self.host)
            .is_err()
        {
            let _ = self.host.dispose_resource(name);
        }
        crate::settings_tabs::server_tabs::resource_stopped(name);
        crate::script_audio::resource_stopped(name);
        crate::native_prompts::resource_stopped(name);
        crate::custom_radio::resource_stopped(name);
        crate::script_cameras::resource_stopped(name);
        crate::overlay_d3d12::on_palette_resource_stopped(name);
        crate::overlay_d3d12::unregister_resource_hud_widgets(name);
        if self.loadscreen.as_ref().is_some_and(|ls| ls.resource == name) {
            self.loadscreen = None;
        }
        let focus_released = self.nui.unregister_resource(name);
        if let Some(cache) = &mut self.vfs_cache {
            self.vfs.unmount_resource_with_cache(name, cache);
        } else {
            self.vfs.unmount_resource(name);
        }
        self.active_bundles.remove(name);
        if let Ok(mut guard) = self.shared_bundles.write() {
            guard.remove(name);
        }
        let _ = self.drain_flush();
        self.nui_focus_dirty |= focus_released;
    }

    /// The verified local copy of `file` from loaded `resource`, when the resource ships it as a
    /// page file or streamed asset (the files `PlayPlayerSound` may play).
    pub fn resource_sound_path(&self, resource: &str, file: &str) -> Option<PathBuf> {
        let f = self.active_bundles.get(resource)?.files.get(file)?;
        matches!(f.kind, FileKind::NuiFile | FileKind::StreamAsset).then(|| f.disk_path.clone())
    }

    /// Handles a server-originated `cta:resource_stopped` event by deterministically stopping and
    /// disposing ONLY `resource` without disconnecting or disturbing other running resources.
    pub fn handle_resource_stopped(&mut self, resource: &str) -> bool {
        let was_tracked = self.last_auth_manifest.remove(resource).is_some()
            || self.active_bundles.contains_key(resource)
            || self
                .runtime
                .loaded_resources()
                .iter()
                .any(|r| r == resource);
        if was_tracked {
            self.pending_sync.remove(resource);
            self.failed_resources.remove(resource);
            self.unload_resource(resource);
            crate::diag_log::log("resource_stopped_live", &format!("resource={resource}"));
        }
        was_tracked
    }

    /// Handles a server-originated `cta:resource_hot_reload` event by unloading ONLY `resource`
    /// and queueing it alongside any pending downloads. Other running VMs stay live.
    pub fn handle_resource_hot_reload(
        &mut self,
        resource: &str,
        auth_manifests: &AuthenticatedManifestMap,
    ) -> bool {
        let Some(files) = auth_manifests.get(resource) else {
            return false;
        };
        let Some(asset_addr) = self.asset_http_addr else {
            return false;
        };
        if self.cache_dir.as_os_str().is_empty() {
            return false;
        }
        if self.active_bundles.contains_key(resource) {
            self.unload_resource(resource);
        }
        self.last_auth_manifest
            .insert(resource.to_owned(), files.clone());
        self.pending_sync.insert(resource.to_owned());
        if self.queue_pending_sync(asset_addr) {
            crate::diag_log::log(
                "resource_hot_reload_start",
                &format!("resource={resource} files={}", files.len()),
            );
            return true;
        }
        false
    }

    pub fn start_connect_sync(
        &mut self,
        server_udp_addr: SocketAddr,
        cache_dir: PathBuf,
        profile: ServerProfile,
    ) {
        self.unload_all();
        let asset_addr = resolve_asset_http_addr(server_udp_addr);
        self.asset_http_addr = Some(asset_addr);
        self.server_udp_addr = Some(server_udp_addr);
        // SP-isolation guard: a rejected path leaves `cache_dir` empty, which disables resource
        // sync and every later `ResourceCacheStore::open` on it.
        let cache_dir = match crate::sp_isolation::guard_mp_write_path(&cache_dir) {
            Ok(p) => p,
            Err(e) => {
                crate::diag_log::log("resource_sync_arm", &format!("cache path rejected: {e}"));
                PathBuf::new()
            }
        };
        self.vfs_cache = if cache_dir.as_os_str().is_empty() {
            None
        } else {
            ResourceCacheStore::open(&cache_dir, resource_cache_budget(profile)).ok()
        };
        if !cache_dir.as_os_str().is_empty() {
            // One key per install for the private cache, kept next to the caches in data-mp.
            let key_path = cache_dir.with_file_name("resource-cache.key");
            match crate::sp_isolation::guard_mp_write_path(&key_path)
                .ok()
                .and_then(|p| load_or_create_install_key(&p))
            {
                Some(key) => private_cache::set_install_key(key),
                None => crate::diag_log::log(
                    "resource_sync_arm",
                    "no cache key: scripts and page files are cached plain",
                ),
            }
            let kvp_dir = cache_dir
                .parent()
                .map(|p| p.join("kvp"))
                .unwrap_or_else(|| cache_dir.join("kvp"));
            self.configure_kvp_dir(kvp_dir);
        }
        self.cache_dir = cache_dir;
        self.profile = profile;
        self.last_auth_manifest.clear();
        self.failed_resources.clear();
        self.generation = self.generation.wrapping_add(1);
        self.ready_batch = None;
        crate::diag_log::log("resource_sync_arm", &format!("asset_http={asset_addr}"));
    }

    /// Configures the isolated per-resource client KVP directory (`<data-mp>\kvp\`).
    ///
    /// Every write is strictly validated through `crate::sp_isolation::guard_mp_write_path`
    /// so SP `data\` can NEVER be touched.
    /// Attaches the engine's ground probe behind client `GetGroundZAt` once (`key` identifies it:
    /// the game base and the probe's address).
    /// Gives client scripts the game native caller once the native table is built.
    pub fn ensure_native_host(&mut self) {
        if self.native_host_set {
            return;
        }
        let Some(count) = crate::native_table::active_count() else {
            return;
        };
        self.native_host_set = true;
        self.runtime.set_native_host(
            Some(Arc::new(crate::native_table::invoke)),
            Some(Arc::new(|hash| {
                crate::native_table::active_count().map(|_| crate::native_table::lookup(hash).is_some())
            })),
            count,
        );
        self.runtime
            .set_prompt_text_host(Some(Arc::new(crate::native_prompts::set_text)));
    }

    pub fn ensure_ground_probe(
        &mut self,
        key: (usize, usize),
        probe: impl Fn(f32, f32) -> Option<f32> + Send + Sync + 'static,
    ) {
        if self.ground_probe_key == Some(key) {
            return;
        }
        self.ground_probe_key = Some(key);
        self.runtime.set_ground_probe(Some(Arc::new(probe)));
    }

    /// Replaces the game handles client scripts see for synced cars and characters.
    pub fn set_entity_handles(&self, handles: americasm_script_lua::EntityHandles) {
        self.runtime.set_entity_handles(handles);
    }

    /// Attaches the game's screen effects behind client `GetScreenEffects`, `StopScreenEffect`
    /// and `SetGameDeathScreenEnabled` once per set of addresses.
    pub fn ensure_screen_effects(&mut self, addrs: crate::screen_effects::ScreenEffectAddrs) {
        if self.screen_effects_key == Some(addrs) {
            return;
        }
        self.screen_effects_key = Some(addrs);
        self.runtime.set_screen_effect_host(Some(Arc::new(
            crate::screen_effects::GameScreenEffects(addrs),
        )));
    }

    /// Attaches the game's gearbox access behind client `GetVehicleGear` and friends once per
    /// set of addresses.
    pub fn ensure_gearbox(&mut self, addrs: crate::vehicle_gearbox::GearboxAddrs) {
        if self.gearbox_key == Some(addrs) {
            return;
        }
        self.gearbox_key = Some(addrs);
        crate::vehicle_gearbox::set_native_check_addrs(addrs);
        self.runtime
            .set_gearbox_host(Some(Arc::new(crate::vehicle_gearbox::GameGearbox(addrs))));
    }

    pub fn configure_kvp_dir(&mut self, kvp_dir: PathBuf) {
        let store: Arc<dyn KvpBridge> = Arc::new(ClientJsonKvpStore::new(kvp_dir));
        self.host.set_kvp_bridge(Some(store.clone()));
        self.runtime.set_kvp_bridge(Some(store));
    }

    /// Uses the resource HTTP port the server advertised (custom `asset_http_bind`) instead of
    /// the UDP port + 2 guess. The `AMERICASM_ASSET_HTTP` override still wins.
    pub fn note_advertised_asset_port(&mut self, advertised: Option<&BagValue>) {
        let Some(server) = self.server_udp_addr else {
            return;
        };
        if asset_http_env_override().is_some() {
            return;
        }
        let Some(addr) = advertised_asset_http_addr(server, advertised) else {
            return;
        };
        if self.asset_http_addr != Some(addr) {
            crate::diag_log::log("resource_sync_arm", &format!("asset_http={addr} (advertised)"));
            self.asset_http_addr = Some(addr);
        }
    }

    pub fn sync_from_authenticated_manifests(&mut self, auth_manifests: &AuthenticatedManifestMap) {
        if self.cache_dir.as_os_str().is_empty() {
            return;
        }
        let Some(asset_addr) = self.asset_http_addr else {
            return;
        };
        // 1. Unload any resource removed from the authenticated manifest table without touching others.
        let removed: Vec<String> = self
            .last_auth_manifest
            .keys()
            .filter(|name| !auth_manifests.contains_key(*name))
            .cloned()
            .collect();
        for name in removed {
            self.handle_resource_stopped(&name);
        }
        if auth_manifests.is_empty() || auth_manifests == &self.last_auth_manifest {
            return;
        }
        // 2. Compute strictly the changed/new resources so unchanged VMs & NUI frames stay live!
        let mut changed = false;
        for (name, files) in auth_manifests {
            let unchanged = self.last_auth_manifest.get(name) == Some(files)
                && self.active_bundles.contains_key(name);
            if !unchanged {
                self.pending_sync.insert(name.clone());
                changed = true;
            }
        }
        self.last_auth_manifest = auth_manifests.clone();
        if changed && self.queue_pending_sync(asset_addr) {
            crate::diag_log::log(
                "resource_sync_start",
                &format!(
                    "resources={} total={} asset_http={asset_addr}",
                    self.pending_sync.len(),
                    auth_manifests.len()
                ),
            );
        }
    }

    fn queue_pending_sync(&mut self, asset_addr: SocketAddr) -> bool {
        // Only the newest generation can be applied. Carry forward unapplied resources
        // using the current authenticated files, never a superseded manifest.
        let auth_manifests = self
            .pending_sync
            .iter()
            .filter_map(|name| {
                self.last_auth_manifest
                    .get(name)
                    .map(|files| (name.clone(), files.clone()))
            })
            .collect();
        self.generation = self.generation.wrapping_add(1);
        self.ready_batch = None;
        let job = SyncJob {
            asset_addr,
            cache_dir: self.cache_dir.clone(),
            profile: self.profile,
            generation: self.generation,
            auth_manifests,
            keep_hashes: bundle_file_hashes(self.active_bundles.values()),
        };
        if let Some(tx) = self.ensure_sync_worker()
            && tx.send(job).is_ok()
        {
            self.syncing = true;
            return true;
        }
        self.sync_job_tx = None;
        self.sync_rx = None;
        self.syncing = false;
        false
    }

    fn ensure_sync_worker(&mut self) -> Option<&Sender<SyncJob>> {
        if self.sync_job_tx.is_some() && self.sync_rx.is_some() {
            return self.sync_job_tx.as_ref();
        }
        let (job_tx, job_rx): (Sender<SyncJob>, Receiver<SyncJob>) = mpsc::channel();
        let (res_tx, res_rx): (Sender<SyncBatchResult>, Receiver<SyncBatchResult>) =
            mpsc::channel();
        let spawned = thread::Builder::new()
            .name("asi-resource-sync".to_owned())
            .spawn(move || {
                while let Ok(mut job) = job_rx.recv() {
                    while let Ok(newer) = job_rx.try_recv() {
                        job = newer;
                    }
                    let generation = job.generation;
                    let res = run_sync_job(
                        job.asset_addr,
                        job.cache_dir,
                        job.profile,
                        job.generation,
                        job.auth_manifests,
                        job.keep_hashes,
                    );
                    SYNC_DONE_GENERATION.store(generation, Ordering::Release);
                    if res_tx.send(res).is_err() {
                        break;
                    }
                }
            });
        if spawned.is_ok() {
            self.sync_job_tx = Some(job_tx);
            self.sync_rx = Some(res_rx);
            self.sync_job_tx.as_ref()
        } else {
            None
        }
    }

    /// Places the DUIs for this tick (see [`crate::dui_place`]) with the live camera, if any.
    pub fn place_duis(&mut self, camera: Option<&crate::overlay_ui::CameraProjectionSnapshot>) {
        let cmds = self
            .duis
            .place_with_transitions(|p| camera.and_then(|c| crate::dui_place::project_with(c, p)));
        for (cmd, visibility_changed) in cmds {
            if visibility_changed
                && let americasm_nui::NuiHostCmd::PlaceDui { id, matrix } = &cmd
            {
                crate::diag_log::log(
                    "nui_dui_place",
                    &format!("id={id} shown={} camera={}", matrix.is_some(), camera.is_some()),
                );
            }
            self.nui.send_dui_cmd(cmd);
        }
        for status in americasm_nui::drain_dui_status() {
            let size = status
                .size
                .map(|(w, h)| format!(" size={w}x{h}"))
                .unwrap_or_default();
            crate::diag_log::log(
                "nui_dui_status",
                &format!("id={} event={}{size}", status.id, status.event),
            );
        }
    }

    /// Feeds the server's loading page the join's progress and closes it once the player is in
    /// the world (see [`crate::loadscreen`]). Returns whether a server page is up.
    pub(crate) fn tick_loading_screen(
        &mut self,
        stage: crate::loadscreen::Stage,
        in_world: bool,
        now: Instant,
    ) -> bool {
        let Some(ls) = self.loadscreen.as_mut() else {
            return false;
        };
        let stage = if in_world {
            crate::loadscreen::Stage::Done
        } else {
            stage
        };
        if let Some(messages) = ls.messages(stage, now) {
            for json in messages {
                let _ = self.nui.send_nui_message_to(&ls.resource, &json);
            }
        }
        if !ls.should_close(in_world, now) {
            return true;
        }
        let Some(ls) = self.loadscreen.take() else {
            return false;
        };
        self.loadscreen_done = true;
        self.nui.unmount_frame(&ls.resource);
        if let Some((url, layer)) = ls.page_after
            && let Err(e) = self.nui.mount_frame(&ls.resource, &url, layer)
        {
            crate::diag_log::log(
                "nui_mount_err",
                &format!("resource={} url={url} err={e}", ls.resource),
            );
        }
        crate::diag_log::log(
            "loadscreen_closed",
            &format!("resource={} in_world={in_world}", ls.resource),
        );
        false
    }

    pub fn unload_all(&mut self) {
        for cmd in self.duis.drop_all() {
            self.nui.send_dui_cmd(cmd);
        }
        self.pending_sync.clear();
        self.generation = self.generation.wrapping_add(1);
        self.ready_batch = None;
        self.syncing = false;
        let _ = self
            .runtime
            .fail_pending_callbacks("disconnected", &self.host);
        let names: Vec<String> = self.active_bundles.keys().cloned().collect();
        for name in names {
            self.unload_resource(&name);
        }
        self.nui.emergency_release_focus();
        self.loadscreen = None;
        self.loadscreen_done = false;
        crate::settings_tabs::server_tabs::all_stopped();
        self.active_bundles.clear();
        if let Ok(mut guard) = self.shared_bundles.write() {
            guard.clear();
        }
        self.last_auth_manifest.clear();
        self.failed_resources.clear();
        self.last_lua_tick = None;
        self.lua_dt_carry_us = 0;
        self.last_slow_work = None;
        self.host.clear_world_env_snapshot();
        self.runtime.reset_controls();
        crate::script_controls::publish_blocks(
            &americasm_script_lua::controls::BlockMasks::default(),
        );
        self.swap_script_draws();
    }

    /// Takes a finished download batch off the sync job without starting anything. The
    /// transport poll calls this while the world loads: the script tick that runs
    /// [`Self::poll_and_tick`] only starts once the game's own scripts do, which on a cold
    /// start is minutes after the downloads end. A resource of the batch with a loading page
    /// shows it now, so the page covers the world and the spawn.
    pub(crate) fn receive_sync_batch(&mut self) {
        let mut disconnected = false;
        if let Some(rx) = &self.sync_rx {
            loop {
                match rx.try_recv() {
                    Ok(batch) => {
                        // `syncing` stays set until the script tick applies the batch: the
                        // join reads "downloaded, waiting to load" from it.
                        if batch.generation == self.generation {
                            self.ready_batch = Some(batch);
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.sync_job_tx = None;
            self.sync_rx = None;
            self.syncing = false;
        }
        self.open_loading_screen_early();
    }

    /// A loading page is up but the NUI browser is not attached yet to show it.
    pub(crate) fn loading_screen_waits_for_nui(&self) -> bool {
        self.loadscreen.is_some() && self.nui_attached_hwnd == 0
    }

    /// Mounts the loading page of the first resource in the received batch that has one,
    /// before its scripts can run. [`Self::load_verified_bundle`] takes the page over.
    fn open_loading_screen_early(&mut self) {
        if self.loadscreen.is_some() || self.loadscreen_done {
            return;
        }
        let Some(batch) = &self.ready_batch else {
            return;
        };
        let found = batch.bundles.iter().find(|bundle| {
            let nui_allowed =
                bundle.manifest.resource.api_version < 2 || bundle.manifest.capabilities.nui;
            nui_allowed
                && bundle.manifest.nui.loadscreen.is_some()
                && self.bundle_matches_manifest(bundle)
        });
        let Some(bundle) = found.cloned() else {
            return;
        };
        let name = bundle.name().to_owned();
        let Some(ls) = bundle.manifest.nui.loadscreen.clone() else {
            return;
        };
        let manual = bundle.manifest.nui.loadscreen_manual_shutdown;
        // Shared page files the loading page pulls in (theme.js and the fonts of
        // americasm-lib, plus its declared dependencies) come from other resources of the
        // batch that have not started yet: serve their verified files now too, or the
        // early page loads without them.
        let wanted: Vec<String> = std::iter::once(SHARED_UI_RESOURCE.to_owned())
            .chain(bundle.manifest.resource.dependencies.iter().map(|d| d.name.clone()))
            .collect();
        let extra: Vec<ResourceBundle> = self
            .ready_batch
            .iter()
            .flat_map(|batch| batch.bundles.iter())
            .filter(|b| {
                b.name() != name
                    && wanted.iter().any(|w| w == b.name())
                    && (b.manifest.resource.api_version < 2 || b.manifest.capabilities.nui)
                    && self.bundle_matches_manifest(b)
            })
            .cloned()
            .collect();
        // The page's files are served from the bundle map.
        if let Ok(mut guard) = self.shared_bundles.write() {
            for b in extra {
                guard.entry(b.name().to_owned()).or_insert(b);
            }
            guard.insert(name.clone(), bundle);
        }
        let url = format!("{VIRTUAL_HOST_PREFIX}{name}/{ls}");
        if let Err(e) = self.nui.mount_frame(&name, &url, crate::loadscreen::LAYER) {
            crate::diag_log::log("nui_mount_err", &format!("resource={name} url={url} err={e}"));
            return;
        }
        self.loadscreen = Some(crate::loadscreen::LoadScreen::new(
            &name,
            manual,
            None,
            Instant::now(),
        ));
        crate::diag_log::log(
            "loadscreen_open",
            &format!("resource={name} manual={manual} early=true"),
        );
    }

    /// Whether every file of `bundle` matches the server's authenticated manifest.
    fn bundle_matches_manifest(&self, bundle: &ResourceBundle) -> bool {
        let Some(expected) = self.last_auth_manifest.get(bundle.name()) else {
            return false;
        };
        bundle
            .files
            .iter()
            .chain(bundle.resolved_imports.iter())
            .all(|(rel, idx)| {
                expected.get(rel).is_some_and(|&(exp_hash, exp_size)| {
                    exp_size == idx.size_bytes
                        && blake3::Hash::from_bytes(exp_hash).to_hex().as_str() == idx.blake3_hex
                })
            })
    }

    pub fn poll_and_tick(
        &mut self,
        now: Instant,
        players: BTreeMap<PlayerId, [f32; 3]>,
        state_bags: &StateBagStore,
        shop_zones: &[ShopZone],
        local_native: Option<&LocalPlayerNativeState>,
    ) -> ClientScriptFlush {
        // P1-4: Reset per-resource `InvokeNative*` per-tick call & watchdog-credit budgets once
        // at the start of every client script tick.
        self.runtime.reset_native_tick_budget();
        // Script prompts: those of stopped resources go, the rest are shown this frame.
        crate::native_prompts::tick();
        self.receive_sync_batch();
        if let Some(batch) = self.ready_batch.take() {
            self.syncing = false;
            self.pending_sync.clear();
            self.apply_sync_batch(batch);
        }

        if self.active_bundles.is_empty() {
            if !self.script_draws.is_empty() {
                self.swap_script_draws();
            }
            let (block_cbs, processed) = self.drain_standalone_block_nui_callbacks();
            if self.pending_notifications.is_empty()
                && self.pending_help_text.is_none()
                && block_cbs.is_empty()
            {
                return ClientScriptFlush::default();
            }
            let mut flush = self.drain_flush();
            flush.nui_callbacks_processed = processed;
            flush.player_block_nui_callbacks = block_cbs;
            return flush;
        }

        let interval = ClientScriptRate::current(state_bags).min_interval();
        let should_tick = self
            .last_lua_tick
            .is_none_or(|last| now.duration_since(last) >= interval);
        if !should_tick {
            if self.pending_notifications.is_empty() && self.pending_help_text.is_none() {
                return ClientScriptFlush::default();
            }
            return self.drain_flush();
        }
        let dt_ms = match self.last_lua_tick {
            Some(last) => script_dt_ms(now.duration_since(last), &mut self.lua_dt_carry_us),
            None => 50,
        };
        self.last_lua_tick = Some(now);
        let slow_work = self
            .last_slow_work
            .is_none_or(|last| now.duration_since(last) >= CLIENT_SLOW_WORK_INTERVAL);
        if slow_work {
            self.last_slow_work = Some(now);
        }

        self.sync_host_snapshot(players, state_bags, shop_zones, local_native);

        // Per-server UI theme (`ui_*` ConVars): the overlay draws with it and every web UI frame
        // gets it, again whenever a frame mounts.
        if slow_work {
            let theme = crate::ui_theme::UiTheme::from_state_bags(state_bags);
            let json = theme.to_nui_json();
            let frames = self.nui.mounted_frame_count();
            if self.theme_sent.as_ref() != Some(&(json.clone(), frames)) {
                crate::ui_theme::set_current(theme);
                if frames > 0 {
                    let _ = self.nui.send_nui_message(&json);
                }
                self.theme_sent = Some((json, frames));
            }
        }

        // Drain up to MAX_NUI_CALLBACKS_PER_TICK (8) inbound JS->Lua NUI callbacks per 20 Hz tick,
        // each executed inside the client Lua watchdog budget so excess traffic backpressures cleanly.
        let inbound_nui = self.nui.drain_inbound_callbacks(MAX_NUI_CALLBACKS_PER_TICK);
        let nui_callbacks_processed = inbound_nui.len();
        let mut player_block_nui_callbacks = Vec::new();
        for req in inbound_nui {
            if req.callback == americasm_nui::BUG_JS_CALLBACK {
                log_nui_js_error(&req.resource, &req.payload_json);
                let _ = self.nui.reply_to_callback(&req.resource, req.req_id, true, "{}");
                continue;
            }
            if is_player_block_nui_callback(&req.callback) {
                let (ok, reply_json) = if req.resource != "americasm-core-ui" {
                    (
                        false,
                        r#"{"ok":false,"error":"forbidden_resource"}"#.to_owned(),
                    )
                } else {
                    match parse_nui_player_id(&req.payload_json) {
                        Some(pid) => {
                            player_block_nui_callbacks.push((req.callback.clone(), pid));
                            (true, r#"{"ok":true}"#.to_owned())
                        }
                        None => (
                            false,
                            r#"{"ok":false,"error":"invalid_player_id"}"#.to_owned(),
                        ),
                    }
                };
                let _ = self
                    .nui
                    .reply_to_callback(&req.resource, req.req_id, ok, &reply_json);
                continue;
            }
            // A page calls its own resource's callbacks; another resource's only where that
            // resource turned the callback strict mode off.
            let bundles = &self.active_bundles;
            let route = self.nui.route_callback(&req, |name| {
                bundles
                    .keys()
                    .find(|k| k.eq_ignore_ascii_case(name))
                    .cloned()
            });
            let target = match route {
                americasm_nui::NuiCallbackRoute::Dispatch { resource } => resource,
                americasm_nui::NuiCallbackRoute::Refused { status, log } => {
                    crate::overlay_d3d12::push_console_log(format!("WARNING: {log}"));
                    crate::diag_log::log("nui_callback_refused", &log);
                    self.nui.refuse_callback(&req.resource, req.req_id, status);
                    continue;
                }
            };
            match self.runtime.dispatch_nui_callback_deferred(
                Some(target.as_str()),
                &req.callback,
                &req.payload_json,
                &self.host,
                (req.resource.clone(), req.req_id),
            ) {
                Ok(americasm_script_lua::NuiCallbackOutcome::Reply { ok, json }) => {
                    let _ = self
                        .nui
                        .reply_to_callback(&req.resource, req.req_id, ok, &json);
                }
                // The handler calls `cb` later; see `take_ready_nui_replies` below.
                Ok(americasm_script_lua::NuiCallbackOutcome::Pending) => {}
                Ok(americasm_script_lua::NuiCallbackOutcome::Unknown) => {
                    self.nui.refuse_callback(&req.resource, req.req_id, 404);
                }
                Err(e) => {
                    self.note_script_error(&e);
                    let _ = self.nui.reply_to_callback(
                        &req.resource,
                        req.req_id,
                        false,
                        r#"{"ok":false,"error":"dispatch_failed"}"#,
                    );
                }
            }
        }
        self.flush_deferred_nui_replies();
        let frame_status = if slow_work {
            self.nui.poll_frame_status()
        } else {
            Vec::new()
        };
        for status in frame_status {
            if matches!(status.event.as_str(), "loaded" | "slow" | "crashed") {
                crate::diag_log::log(
                    "nui_frame",
                    &format!(
                        "resource={} event={} ms={} rev={}",
                        status.resource, status.event, status.ms, status.rev
                    ),
                );
            }
        }

        if let Err(e) = self.runtime.tick(dt_ms, &self.host) {
            self.note_script_error(&e);
        }
        self.swap_script_draws();
        let mut flush = self.drain_flush();
        flush.nui_callbacks_processed = nui_callbacks_processed;
        flush.player_block_nui_callbacks = player_block_nui_callbacks;
        flush
    }

    /// Answers NUI callbacks whose handler called `cb` after returning (or dropped it).
    fn flush_deferred_nui_replies(&mut self) {
        for ((resource, req_id), ok, json) in self.runtime.take_ready_nui_replies() {
            if self.nui.reply_to_callback(&resource, req_id, ok, &json).is_err() {
                // Too large or not JSON: the page still gets an answer.
                let _ = self.nui.reply_to_callback(
                    &resource,
                    req_id,
                    false,
                    r#"{"ok":false,"error":"invalid_reply"}"#,
                );
            }
        }
    }

    fn drain_standalone_block_nui_callbacks(&mut self) -> (Vec<(String, PlayerId)>, usize) {
        let inbound_nui = self.nui.drain_inbound_callbacks(MAX_NUI_CALLBACKS_PER_TICK);
        let processed = inbound_nui.len();
        let mut block_cbs = Vec::new();
        for req in inbound_nui {
            if req.callback == americasm_nui::BUG_JS_CALLBACK {
                log_nui_js_error(&req.resource, &req.payload_json);
                let _ = self.nui.reply_to_callback(&req.resource, req.req_id, true, "{}");
                continue;
            }
            let (ok, reply_json) = if is_player_block_nui_callback(&req.callback) {
                if req.resource != "americasm-core-ui" {
                    (
                        false,
                        r#"{"ok":false,"error":"forbidden_resource"}"#.to_owned(),
                    )
                } else {
                    match parse_nui_player_id(&req.payload_json) {
                        Some(pid) => {
                            block_cbs.push((req.callback.clone(), pid));
                            (true, r#"{"ok":true}"#.to_owned())
                        }
                        None => (
                            false,
                            r#"{"ok":false,"error":"invalid_player_id"}"#.to_owned(),
                        ),
                    }
                }
            } else {
                (
                    false,
                    r#"{"ok":false,"error":"no_active_resources"}"#.to_owned(),
                )
            };
            let _ = self
                .nui
                .reply_to_callback(&req.resource, req.req_id, ok, &reply_json);
        }
        (block_cbs, processed)
    }

    /// Fires a client-local event (no source player) at one client resource only.
    pub fn dispatch_resource_event(
        &mut self,
        resource: &str,
        name: &str,
        args: Vec<ScriptValue>,
    ) -> ClientScriptFlush {
        if !self.active_bundles.contains_key(resource) {
            return ClientScriptFlush::default();
        }
        let ev = ScriptEvent {
            name: name.to_owned(),
            source: None,
            args,
        };
        if let Err(e) = self.runtime.dispatch_event_to_resource(resource, &ev, &self.host) {
            self.note_script_error(&e);
        }
        self.drain_flush()
    }

    /// Fires a client-local event (no source player) at every loaded client resource, for
    /// built-in client state changes such as `americasm:photoMode`.
    pub fn dispatch_local_event(
        &mut self,
        name: &str,
        args: Vec<ScriptValue>,
    ) -> ClientScriptFlush {
        if self.active_bundles.is_empty() {
            return ClientScriptFlush::default();
        }
        let ev = ScriptEvent {
            name: name.to_owned(),
            source: None,
            args,
        };
        if let Err(e) = self.runtime.dispatch_event(&ev, &self.host) {
            self.note_script_error(&e);
        }
        self.drain_flush()
    }

    pub fn dispatch_server_net_event(
        &mut self,
        sender_id: PlayerId,
        name: &str,
        payload: &[u8],
    ) -> ClientScriptFlush {
        if sender_id == PlayerId::SERVER && name == EVENT_RESOURCE_STOPPED {
            if let Some(res_name) = parse_resource_event_name(payload) {
                self.handle_resource_stopped(&res_name);
            }
            return self.drain_flush();
        }
        let proximity = sender_id == PlayerId::SERVER && name == "cta:chat:proximity";
        let chat = sender_id == PlayerId::SERVER && name.starts_with("chat:");
        if self.active_bundles.is_empty() && !proximity && !chat {
            return ClientScriptFlush::default();
        }
        let mut args = match decode_script_args(payload) {
            Ok(decoded) => decoded,
            Err(_) => {
                if payload.is_empty() {
                    Vec::new()
                } else if let Ok(s) = std::str::from_utf8(payload) {
                    vec![ScriptValue::Str(s.to_owned())]
                } else {
                    vec![ScriptValue::Bytes(payload.to_vec())]
                }
            }
        };
        if chat {
            handle_chat_event("server", name, &args);
        }
        if name == EVENT_RPC_RESPONSE && sender_id == PlayerId::SERVER {
            if args.len() >= 2
                && let (ScriptValue::Int(req_i64), ScriptValue::Bool(ok)) = (&args[0], &args[1])
                && let Ok(req_id) = u32::try_from(*req_i64)
            {
                let res_val = args.get(2).cloned().unwrap_or(ScriptValue::Null);
                let _ = self
                    .runtime
                    .dispatch_server_callback_response(req_id, *ok, res_val, &self.host);
            }
            return self.drain_flush();
        }
        // The server already checked range and formatted the sender. A
        // notification loses the end at the HUD byte or character limit.
        let proximity_chat = if proximity
            && args.len() == 7
            && let Some(ScriptValue::Str(line)) = args.get(2)
            && !line.trim().is_empty()
        {
            let full = line.clone();
            // Local-only optional argument. The same Lua bundle must still
            // show a notification on clients without native proximity chat.
            args.push(ScriptValue::Bool(true));
            Some(full)
        } else {
            None
        };
        if self.active_bundles.is_empty() {
            return ClientScriptFlush {
                proximity_chat,
                ..Default::default()
            };
        }
        let sent = self.runtime.dispatch_event(
            &ScriptEvent {
                name: name.to_owned(),
                source: Some(sender_id),
                args,
            },
            &self.host,
        );
        if let Err(e) = sent {
            self.note_script_error(&e);
        }
        let mut flush = self.drain_flush_except_proximity(proximity_chat.as_deref());
        flush.proximity_chat = proximity_chat;
        flush
    }

    pub fn dispatch_chat_command(
        &mut self,
        local_player: PlayerId,
        cmd: &str,
        args: &[String],
        raw: &str,
    ) -> (bool, ClientScriptFlush) {
        if self.active_bundles.is_empty() {
            return (false, ClientScriptFlush::default());
        }
        match self
            .runtime
            .dispatch_command(local_player, cmd, args, raw, &self.host)
        {
            Ok(handled) => (handled, self.drain_flush()),
            Err(e) => {
                self.note_script_error(&e);
                (true, self.drain_flush())
            }
        }
    }

    fn apply_sync_batch(&mut self, batch: SyncBatchResult) {
        self.downloaded_count = self.downloaded_count.saturating_add(batch.downloaded_files);
        self.cached_hit_count = self.cached_hit_count.saturating_add(batch.cached_hits);
        // Why each resource of the batch failed, for the loading screen ("res: why"; an error
        // without a resource name applies to all of them).
        let mut failed: BTreeMap<String, String> = BTreeMap::new();
        for err in &batch.errors {
            crate::diag_log::log("resource_sync_warn", err);
            match err.split_once(": ") {
                Some((res, why)) if batch.verified_auth.contains_key(res) => {
                    failed
                        .entry(res.to_owned())
                        .or_insert_with(|| why.to_owned());
                }
                _ => {
                    for res in batch.verified_auth.keys() {
                        failed.entry(res.clone()).or_insert_with(|| err.clone());
                    }
                }
            }
        }
        let mut loaded_names = Vec::new();
        for bundle in batch.bundles {
            let name = bundle.name().to_owned();
            // Stop can arrive while a batch is downloading, even for its last resource.
            if !self.bundle_matches_manifest(&bundle) {
                continue;
            }
            match self.load_verified_bundle(bundle) {
                Ok(()) => loaded_names.push(name),
                Err(e) => {
                    failed.entry(name).or_insert(e);
                }
            }
        }
        for name in batch.verified_auth.keys() {
            if !self.last_auth_manifest.contains_key(name) {
                continue;
            }
            if self.active_bundles.contains_key(name) {
                self.failed_resources.remove(name);
            } else if let Some(why) = failed.remove(name) {
                self.failed_resources.insert(name.clone(), why);
            }
        }
        crate::diag_log::log(
            "resource_sync_ready",
            &format!(
                "loaded={} downloaded={} cached={} nui_frames={} names=[{}]",
                self.active_bundles.len(),
                batch.downloaded_files,
                batch.cached_hits,
                self.nui.mounted_frames().len(),
                loaded_names.join(",")
            ),
        );
    }

    /// Loads a verified [`ResourceBundle`] directly into the client runtime (resolving any static
    /// `@<dep>/<path>` imports against already-loaded client bundles and verifying BLAKE3 hashes).
    pub fn load_verified_bundle(&mut self, mut bundle: ResourceBundle) -> Result<(), String> {
        let name = bundle.name().to_owned();
        let version = bundle.manifest.resource.version.clone();
        if self.active_bundles.contains_key(&name) {
            self.unload_resource(&name);
        }

        // Resolve any manifest `[imports]` that were not already embedded in `bundle.resolved_imports`
        // strictly against already-active verified dependency bundles.
        let needs_import_resolve = !bundle.manifest.imports.shared.is_empty()
            || !bundle.manifest.imports.client.is_empty();
        if needs_import_resolve {
            let missing_any = bundle
                .manifest
                .imports
                .shared
                .iter()
                .chain(bundle.manifest.imports.client.iter())
                .any(|spec| !bundle.resolved_imports.contains_key(spec));
            if missing_any {
                bundle
                    .resolve_imports_from(&self.active_bundles)
                    .map_err(|e| e.to_string())?;
            }
        }

        let stream_allowed =
            bundle.manifest.resource.api_version < 2 || bundle.manifest.capabilities.stream;
        if stream_allowed {
            if self.vfs_cache.is_none() && !self.cache_dir.as_os_str().is_empty() {
                self.vfs_cache =
                    ResourceCacheStore::open(&self.cache_dir, resource_cache_budget(self.profile)).ok();
            }
            for file in bundle.files.values() {
                if file.kind == FileKind::StreamAsset && is_vfs_stream_path(&file.rel_path) {
                    let res = if let Some(cache) = &mut self.vfs_cache {
                        self.vfs.mount_file_pinned(
                            &name,
                            &file.rel_path,
                            &file.blake3_hex,
                            file.size_bytes,
                            file.disk_path.clone(),
                            cache,
                        )
                    } else if !self.cache_dir.as_os_str().is_empty() {
                        self.vfs.mount_file_in_root(
                            &name,
                            &file.rel_path,
                            &file.blake3_hex,
                            file.size_bytes,
                            file.disk_path.clone(),
                            &self.cache_dir,
                        )
                    } else {
                        self.vfs.mount_file(
                            &name,
                            &file.rel_path,
                            &file.blake3_hex,
                            file.size_bytes,
                            file.disk_path.clone(),
                        )
                    };
                    if let Err(err) = res {
                        crate::diag_log::log(
                            "vfs_mount_rejected",
                            &format!("resource={name} path={} err={err}", file.rel_path),
                        );
                    }
                }
            }
            let mut engine_files: Vec<crate::engine_stream::StreamFile> = bundle
                .files
                .values()
                .filter(|f| f.kind == FileKind::StreamAsset)
                .filter(|f| {
                    let base = f.rel_path.rsplit('/').next().unwrap_or(&f.rel_path);
                    crate::engine_stream::is_engine_stream_file(base)
                        || crate::engine_stream::is_gta5_stream_file(base)
                })
                .map(|f| crate::engine_stream::StreamFile {
                    rel_path: f.rel_path.clone(),
                    source: f.disk_path.clone(),
                    blake3_hex: f.blake3_hex.clone(),
                    size_bytes: f.size_bytes,
                })
                .collect();
            if !engine_files.is_empty() {
                engine_files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
                self.pending_stream_plans.retain(|p| p.resource != name);
                self.pending_stream_plans
                    .push(crate::engine_stream::StreamPlan {
                        resource: name.clone(),
                        files: engine_files,
                    });
            }
        }

        let has_scripts = !bundle.manifest.scripts.shared.is_empty()
            || !bundle.manifest.scripts.client.is_empty()
            || !bundle.manifest.imports.shared.is_empty()
            || !bundle.manifest.imports.client.is_empty();
        if has_scripts {
            for file in bundle
                .files
                .values()
                .chain(bundle.resolved_imports.values())
            {
                if !matches!(file.kind, FileKind::ClientScript | FileKind::SharedScript) {
                    continue;
                }
                let meta = std::fs::symlink_metadata(&file.disk_path)
                    .map_err(|e| format!("stat failed: {e}"))?;
                if is_symlink_or_reparse_point(&meta) || !meta.is_file() {
                    return Err("symlink rejected".to_owned());
                }
                let bytes = private_cache::read(&file.disk_path)
                    .map_err(|e| format!("read failed: {e}"))?;
                let actual = blake3::hash(&bytes).to_hex().to_string();
                if actual != file.blake3_hex || bytes.len() as u64 != file.size_bytes {
                    return Err("hash mismatch".to_owned());
                }
            }
            self.host.register_resource_capabilities(
                &name,
                bundle.manifest.resource.api_version,
                bundle.manifest.capabilities,
            );
            self.script_errors.restarted(&name);
            self.runtime
                .load_resource(&bundle, &self.host)
                .map_err(|e| {
                    let _ = self.host.dispose_resource(&name);
                    e.to_string()
                })?;
        }
        let nui_allowed =
            bundle.manifest.resource.api_version < 2 || bundle.manifest.capabilities.nui;
        let mut nui_mount_spec = if nui_allowed {
            bundle.manifest.nui.page.as_ref().map(|page| {
                (
                    format!("{VIRTUAL_HOST_PREFIX}{name}/{page}"),
                    bundle.manifest.nui.layer,
                )
            })
        } else {
            None
        };
        // A loading page mounted early, from the download batch: it stays, and the resource's
        // own page waits for it to close.
        if let Some(ls) = self.loadscreen.as_mut()
            && ls.resource == name
        {
            ls.page_after = nui_mount_spec.take();
        }
        // The first running resource with a loading page shows it over the world and spawn;
        // its own page (one frame per resource) waits until the loading page closes.
        if nui_allowed
            && self.loadscreen.is_none()
            && !self.loadscreen_done
            && let Some(ls) = &bundle.manifest.nui.loadscreen
        {
            let page_after = nui_mount_spec.take();
            nui_mount_spec = Some((
                format!("{VIRTUAL_HOST_PREFIX}{name}/{ls}"),
                crate::loadscreen::LAYER,
            ));
            self.loadscreen = Some(crate::loadscreen::LoadScreen::new(
                &name,
                bundle.manifest.nui.loadscreen_manual_shutdown,
                page_after,
                Instant::now(),
            ));
            crate::diag_log::log(
                "loadscreen_open",
                &format!(
                    "resource={name} manual={}",
                    bundle.manifest.nui.loadscreen_manual_shutdown
                ),
            );
        }

        let nui_privacy = bundle.manifest.nui.privacy;
        // How the page loads (`[nui] lazy`) and who may call its NUI callbacks
        // (`callback_strict_mode`), set before the page is mounted.
        self.nui.set_frame_options(
            &name,
            americasm_nui::NuiFrameOptions {
                lazy: bundle.manifest.nui.lazy,
                callback_strict_mode: bundle.manifest.nui.strict_callbacks(),
            },
        );
        let hud_widgets = bundle.manifest.hud.widgets.clone();
        if let Ok(mut guard) = self.shared_bundles.write() {
            guard.insert(name.clone(), bundle.clone());
        }
        self.active_bundles.insert(name.clone(), bundle);
        crate::overlay_d3d12::register_manifest_hud_widgets(&name, &hud_widgets);

        if let Some((url, layer)) = nui_mount_spec {
            // F07: register manifest [nui].privacy class before mounting so Streamer Mode
            // hides unclassified/sensitive NUI frames fail-closed with zero visible flash.
            crate::overlay_d3d12::register_nui_resource_privacy(&name, nui_privacy);
            let hide_now = crate::overlay_d3d12::should_hide_nui_resource(&name);
            self.set_nui_frame_hidden(&name, hide_now);
            let _ = self
                .host
                .register_owned_handle(&name, OwnedKind::NuiFrame(name.clone()));
            if let Err(e) = self.nui.mount_frame(&name, &url, layer) {
                crate::diag_log::log(
                    "nui_mount_err",
                    &format!("resource={name} url={url} err={e}"),
                );
                if let americasm_nui::NuiError::FrameLimitExceeded { max } = e {
                    crate::overlay_d3d12::push_console_log(crate::dev_console::format_line(
                        crate::dev_console::LogLevel::Warning,
                        &name,
                        &format!(
                            "no NUI page: this server allows {max} NUI pages at once. \
                             The server owner can raise it with `setr nui_max_frames <1-256>` \
                             or remove that setting for no limit."
                        ),
                    ));
                }
            }
        }

        // Start events run after the resource's NUI frame exists so start-time `SendNUIMessage`
        // calls reach it. Bundled client scripts listen for the shared `onResourceStart` name
        // (same as the server side); `onClientResourceStart` is kept for FiveM-style scripts.
        if has_scripts {
            for event in ["onClientResourceStart", "onResourceStart"] {
                let sent = self.runtime.dispatch_event(
                    &ScriptEvent {
                        name: event.to_owned(),
                        source: None,
                        args: vec![ScriptValue::Str(name.clone())],
                    },
                    &self.host,
                );
                if let Err(e) = sent {
                    self.note_script_error(&e);
                }
            }
            // Sync F01 client commands BEFORE draining local events so start-time
            // `RegisterCommandMetadata` enriches the freshly registered entries immediately.
            self.sync_palette_commands_for_resource(&name);
            let startup = self.drain_flush();
            self.pending_script_lines.extend(startup.logs);
            self.pending_notifications.extend(startup.notifications);
            self.pending_server_events.extend(startup.server_events);
            if let Some(h) = startup.help_text {
                self.pending_help_text = Some(h);
            }
        }
        crate::diag_log::log(
            "resource_loaded",
            &format!("resource={name} version={}", version.replace(' ', "_")),
        );
        Ok(())
    }

    /// Synchronizes all mounted WebView2 NUI frames and active DUIs against live F07 Streamer Mode
    /// privacy policy, hiding `Unclassified` (by default) and `Sensitive` frames/DUIs and restoring
    /// them cleanly when Streamer Mode turns off. Returns `true` if any frame/DUI visibility changed.
    pub fn sync_streamer_nui_visibility(&mut self) -> bool {
        self.sync_streamer_nui_visibility_with(
            crate::overlay_d3d12::is_streamer_mode_enabled(),
            crate::overlay_d3d12::should_hide_nui_resource,
        )
    }

    fn set_nui_frame_hidden(&mut self, resource: &str, hidden: bool) -> bool {
        let changed = self.nui.set_frame_hidden(resource, hidden);
        if changed && hidden {
            self.host.release_nui_focus(resource);
        }
        changed
    }

    fn sync_streamer_nui_visibility_with(
        &mut self,
        streamer_enabled: bool,
        should_hide: impl Fn(&str) -> bool,
    ) -> bool {
        let frames = self.nui.mounted_frames();
        let mut changed = false;
        for frame in frames {
            let hide = should_hide(&frame.resource);
            if self.set_nui_frame_hidden(&frame.resource, hide) {
                changed = true;
            }
        }
        // P1-6: also enforce F07 Streamer Mode hiding on active `.dui-frame` elements, checking
        // BOTH the owning resource AND the target resource in the DUI's URL so no resource can
        // expose a Sensitive/Unclassified page via `CreateDui` during Streamer Mode.
        for (id, owner_res, target_res) in self.duis.active_duis() {
            let hide =
                should_hide(&owner_res) || target_res.as_deref().is_some_and(&should_hide);
            if self.nui.set_dui_hidden(id, hide) {
                changed = true;
            }
        }
        // Mute NUI & DUI WebView2 page audio while F07 Streamer Mode is active (PR #63),
        // alongside L9 car-radio suppression, leaving game SFX and voice chat 100% live.
        let _ = self.nui.set_audio_muted(streamer_enabled);
        if changed {
            self.nui_focus_dirty = true;
        }
        changed
    }

    /// Returns `true` if DUI `id` is currently hidden by F07 Streamer Mode.
    pub fn is_nui_dui_hidden(&self, id: u32) -> bool {
        self.nui.is_dui_hidden(id)
    }

    /// Returns `true` if WebView2 NUI/DUI page sound is currently muted (e.g. under Streamer Mode).
    pub fn is_nui_audio_muted(&self) -> bool {
        self.nui.is_audio_muted()
    }

    /// Returns `true` if `resource`'s mounted NUI frame is currently hidden by F07 Streamer Mode.
    pub fn is_nui_frame_hidden(&self, resource: &str) -> bool {
        self.nui.is_frame_hidden(resource)
    }

    fn sync_palette_commands_for_resource(&mut self, resource: &str) {
        let all = self.host.commands();
        self.last_synced_command_count = all.len();
        let res_cmds: Vec<_> = all
            .into_iter()
            .filter(|c| c.resource.eq_ignore_ascii_case(resource))
            .collect();
        if !res_cmds.is_empty() {
            crate::overlay_d3d12::sync_palette_resource_commands(resource, res_cmds);
        }
    }

    fn sync_all_palette_commands_if_changed(&mut self) {
        let all = self.host.commands();
        if all.len() == self.last_synced_command_count {
            return;
        }
        self.last_synced_command_count = all.len();
        let mut by_res: BTreeMap<String, Vec<americasm_scripting::ScriptCommand>> = BTreeMap::new();
        for cmd in all {
            by_res.entry(cmd.resource.clone()).or_default().push(cmd);
        }
        for (res, cmds) in by_res {
            crate::overlay_d3d12::sync_palette_resource_commands(&res, cmds);
        }
    }

    fn sync_host_snapshot(
        &self,
        players: BTreeMap<PlayerId, [f32; 3]>,
        state_bags: &StateBagStore,
        shop_zones: &[ShopZone],
        local_native: Option<&LocalPlayerNativeState>,
    ) {
        let local_pid = local_native
            .and_then(|l| l.player_id)
            .or_else(|| players.keys().next().copied())
            .unwrap_or(PlayerId::SERVER);
        let player_map: HashMap<PlayerId, [f32; 3]> =
            players.iter().map(|(&id, &p)| (id, p)).collect();
        self.host.set_player_snapshot(players);
        self.host.set_shop_zones(shop_zones.to_vec());
        self.host.sync_state_bags_from(state_bags);

        // Sync replicated ConVars from GlobalState (`__convar:<key>`, with V2 `convar:<key>` fallback)
        // into the read-only client ConVar cache so client Lua `GetConvar` / `GetConvarInt` stays live.
        for (key, value) in state_bags.target_entries(BagTarget::Global) {
            let BagValue::Str(val) = value else {
                continue;
            };
            if let Some(cv_key) = key.strip_prefix(CONVAR_STATE_BAG_PREFIX) {
                let _ = self
                    .host
                    .set_convar_scoped_value(cv_key, val, ConVarScope::Replicated);
            } else if let Some(cv_key) = key.strip_prefix("convar:") {
                let _ = self
                    .host
                    .set_convar_scoped_value(cv_key, val, ConVarScope::Replicated);
            }
        }

        if let Some(lp) = local_native {
            let snap = LocalPlayerSnapshot {
                player_id: local_pid,
                pos: lp.pos,
                heading: lp.heading_deg.to_radians(),
                health: lp.health,
                in_vehicle: lp.in_vehicle,
                current_shop_zone: lp.current_shop.clone(),
                weapons: lp.weapons.clone(),
                held_weapon: lp.held_weapon,
                vehicles: lp.vehicles.clone(),
                game_paused: lp.game_paused,
                radio: lp.radio,
            };
            crate::script_audio::update_places(
                &crate::script_audio::Listener {
                    pos: lp.pos,
                    heading_deg: lp.heading_deg,
                    player: local_pid,
                },
                &lp.vehicles,
                &player_map,
            );
            match &lp.world_env {
                Some(env) => self.host.set_world_env_snapshot(env.clone()),
                None => self.host.clear_world_env_snapshot(),
            }
            self.host.set_local_player_snapshot(snap.clone());
            self.runtime.sync_local_player_snapshot(snap);
            self.runtime.sync_local_armour(lp.armor);
        }

        // SYNC-QA-02: replace the full replicated bag cache when the store epoch changes so
        // deleted keys are pruned cleanly even while `sync_from_host` skips unchanged ticks.
        self.runtime.replace_host_cache_full_if_changed(
            player_map,
            state_bags.mutation_epoch(),
            || {
                state_bags
                    .iter_entries()
                    .filter(|&(_, _, _, _, rep)| rep)
                    .map(|(t, k, v, _, rep)| (t, k.to_owned(), v.clone(), rep))
                    .collect::<Vec<_>>()
            },
        );
    }

    /// Delivers one batch of script events: server events into `flush`, local events to every
    /// client resource (except a chat echo of `line` and the core UI bridge events).
    fn deliver_outbound_events(
        &mut self,
        events: Vec<OutboundEvent>,
        line: Option<&str>,
        flush: &mut ClientScriptFlush,
    ) {
        for ev in events {
            match ev {
                OutboundEvent::Server { name, args, .. } => {
                    if let Ok(encoded) = encode_script_args(&args) {
                        flush.server_events.push((name, encoded));
                    }
                }
                OutboundEvent::Local {
                    resource,
                    name,
                    args,
                } => {
                    if let Some(line) = line
                        && resource == "americasm-chat"
                        && name == "americasm:lib:nui:send"
                        && let [ScriptValue::Str(action), ScriptValue::Map(options)] =
                            args.as_slice()
                        && action == "notify"
                        && matches!(options.get("description"), Some(ScriptValue::Str(text)) if text == line)
                    {
                        continue;
                    }
                    handle_chat_event(&resource, &name, &args);
                    if handle_core_ui_local_bridge_event(&resource, &name, &args) {
                        continue;
                    }
                    if let Err(e) = self.runtime.dispatch_event(
                        &ScriptEvent {
                            name,
                            source: None,
                            args,
                        },
                        &self.host,
                    ) {
                        self.note_script_error(&e);
                    }
                }
                OutboundEvent::Client { .. } => {}
            }
        }
    }

    fn note_script_error(&mut self, err: &ScriptError) {
        let stopped = self.runtime.quarantined_resources();
        self.pending_script_lines
            .extend(self.script_errors.lines(err, &stopped, Instant::now()));
    }

    fn drain_flush(&mut self) -> ClientScriptFlush {
        self.drain_flush_except_proximity(None)
    }

    // Older servers still deliver Lua that calls lib.notify for this line.
    // It emits both a short HUD notice and a local event for the web view.
    // Filter only that resource's matching outputs during this dispatch.
    fn drain_flush_except_proximity(&mut self, line: Option<&str>) -> ClientScriptFlush {
        let mut flush = ClientScriptFlush {
            logs: std::mem::take(&mut self.pending_script_lines),
            notifications: std::mem::take(&mut self.pending_notifications),
            help_text: self.pending_help_text.take(),
            server_events: std::mem::take(&mut self.pending_server_events),
            ..Default::default()
        };
        flush.logs.extend(self.host.drain_logs());
        for notice in self.host.drain_hud_notices() {
            if !notice.is_help
                && notice.resource == "americasm-chat"
                && line.is_some_and(|text| notice.matches_text(text))
            {
                continue;
            }
            let limit = if notice.is_help {
                MAX_HELP_TEXT_CHARS
            } else {
                MAX_TOAST_TEXT_CHARS
            };
            let clean = sanitize_hud_text(&notice.text, limit);
            if notice.is_help {
                if !clean.is_empty() {
                    flush.help_text = Some(clean);
                }
            } else {
                let n = HudNotice::new(
                    &sanitize_hud_text(&notice.title, MAX_TOAST_TITLE_CHARS),
                    &clean,
                    notice.kind,
                    notice.duration_ms,
                );
                if !n.is_empty() {
                    flush.notifications.push(n);
                }
            }
        }
        // A handler of a local event can raise local events of its own (a lib UI reply that
        // opens another lib UI): deliver those too, in rounds, up to `MAX_LOCAL_EVENT_ROUNDS` and
        // `MAX_LOCAL_EVENTS_PER_FLUSH` total local dispatches per tick (P2-6 / #73).
        const MAX_LOCAL_EVENTS_PER_FLUSH: usize = 128;
        let mut local_dispatched = 0usize;
        let mut local_dropped = false;
        for _round in 0..MAX_LOCAL_EVENT_ROUNDS {
            let events = self.host.drain_outbound_events();
            if events.is_empty() {
                break;
            }
            let mut bounded = Vec::with_capacity(events.len());
            for ev in events {
                if matches!(ev, OutboundEvent::Local { .. }) {
                    if local_dispatched < MAX_LOCAL_EVENTS_PER_FLUSH {
                        local_dispatched += 1;
                        bounded.push(ev);
                    } else {
                        local_dropped = true;
                    }
                } else {
                    bounded.push(ev);
                }
            }
            if !bounded.is_empty() {
                self.deliver_outbound_events(bounded, line, &mut flush);
            }
            if local_dropped {
                break;
            }
        }
        for notice in self.host.drain_hud_notices() {
            let limit = if notice.is_help {
                MAX_HELP_TEXT_CHARS
            } else {
                MAX_TOAST_TEXT_CHARS
            };
            let clean = sanitize_hud_text(&notice.text, limit);
            if notice.is_help {
                if !clean.is_empty() {
                    flush.help_text = Some(clean);
                }
            } else {
                let n = HudNotice::new(
                    &sanitize_hud_text(&notice.title, MAX_TOAST_TITLE_CHARS),
                    &clean,
                    notice.kind,
                    notice.duration_ms,
                );
                if !n.is_empty() {
                    flush.notifications.push(n);
                }
            }
        }
        for ev in self.host.drain_outbound_events() {
            match ev {
                OutboundEvent::Server { name, args, .. } => {
                    if let Ok(encoded) = encode_script_args(&args) {
                        flush.server_events.push((name, encoded));
                    }
                }
                OutboundEvent::Local { .. } => {
                    local_dropped = true;
                }
                OutboundEvent::Client { .. } => {}
            }
        }
        if local_dropped {
            crate::diag_log::log(
                "local_event_rounds",
                &format!(
                    "local events exceeded flush cap (dispatched={local_dispatched}, max={MAX_LOCAL_EVENTS_PER_FLUSH}, rounds={MAX_LOCAL_EVENT_ROUNDS}); trailing local events dropped"
                ),
            );
        }
        flush.state_bag_writes = self.host.drain_dirty_state_bags();
        flush.client_world_ops = self.host.drain_client_world_ops();
        flush.logs.extend(self.host.drain_logs());

        // Sync any lazily registered Lua commands into F01 Command Palette.
        self.sync_all_palette_commands_if_changed();

        // Enforce live F07 Streamer Mode NUI hiding before forwarding any outbound NUI traffic
        // or focus grants so unclassified/sensitive frames stay hidden fail-closed.
        self.sync_streamer_nui_visibility();

        // Script DUI changes (`CreateDui` and friends) go to the NUI host; placement follows in
        // `place_duis`. Enforce F07 Streamer Mode immediately on newly created/re-targeted DUIs.
        let mut dui_changed = false;
        for (res, op) in self.host.drain_dui_ops() {
            for cmd in self.duis.apply(&res, op) {
                if matches!(
                    cmd,
                    americasm_nui::NuiHostCmd::MountDui { .. }
                        | americasm_nui::NuiHostCmd::SetDuiUrl { .. }
                ) {
                    dui_changed = true;
                }
                self.nui.send_dui_cmd(cmd);
            }
        }
        if dui_changed {
            self.sync_streamer_nui_visibility();
        }
        // Forward Lua NUI outbound messages, focus lease updates, and keep-input flags to NuiManager.
        for (_from, op) in self.host.drain_loading_screen_ops() {
            let Some(ls) = self.loadscreen.as_mut() else {
                continue;
            };
            match op {
                americasm_scripting::LoadingScreenOp::Message(json) => {
                    let _ = self.nui.send_nui_message_to(&ls.resource, &json);
                }
                americasm_scripting::LoadingScreenOp::Shutdown => ls.shutdown(),
                americasm_scripting::LoadingScreenOp::SetManual(manual) => ls.set_manual(manual),
            }
        }
        for msg in self.host.drain_nui_messages() {
            if crate::overlay_d3d12::should_hide_nui_resource(&msg.resource) {
                continue;
            }
            let _ = self
                .nui
                .send_nui_message_to(&msg.resource, &msg.payload_json);
        }
        let mut focus_changed = std::mem::take(&mut self.nui_focus_dirty);
        for upd in self.host.drain_nui_focus_updates() {
            if (upd.has_focus || upd.has_cursor)
                && crate::overlay_d3d12::should_hide_nui_resource(&upd.resource)
            {
                self.host.release_nui_focus(&upd.resource);
                continue;
            }
            self.nui
                .set_nui_focus_for(&upd.resource, upd.has_focus, upd.has_cursor);
            // Hidden frames and grants during the Shift+Esc lockout are rejected.
            if (upd.has_focus || upd.has_cursor)
                && self.nui.focus_owner() != Some(upd.resource.as_str())
            {
                self.host.release_nui_focus(&upd.resource);
            }
            focus_changed = true;
        }
        for (resource, z) in self.host.drain_nui_zindex_updates() {
            self.nui.set_frame_z_index(&resource, z);
        }
        for ki in self.host.drain_nui_keep_input_updates() {
            self.nui
                .set_nui_focus_keep_input_for(&ki.resource, ki.keep_input);
            focus_changed = true;
        }
        if focus_changed {
            // Preserve the resource's request for a future successful attach.
            // A headless surface cannot receive keyboard or pointer events.
            flush.nui_focus = Some(match self.nui.backend_mode() {
                NuiBackendMode::WebView2DirectComposition => self.nui.focus(),
                NuiBackendMode::HeadlessFallback => NuiFocusState::default(),
            });
        }
        flush
    }
}

fn sv_str(map: &BTreeMap<String, ScriptValue>, key: &str) -> Option<String> {
    match map.get(key) {
        Some(ScriptValue::Str(s)) => Some(s.clone()),
        _ => None,
    }
}

fn sv_i32(map: &BTreeMap<String, ScriptValue>, key: &str, default: i32) -> i32 {
    match map.get(key) {
        Some(ScriptValue::Int(v)) => (*v).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        Some(ScriptValue::Float(f)) if f.is_finite() => {
            f.round().clamp(i32::MIN as f64, i32::MAX as f64) as i32
        }
        _ => default,
    }
}

fn sv_bool(map: &BTreeMap<String, ScriptValue>, key: &str, default: bool) -> bool {
    match map.get(key) {
        Some(ScriptValue::Bool(b)) => *b,
        _ => default,
    }
}

fn sv_string_list(map: &BTreeMap<String, ScriptValue>, key: &str) -> Option<Vec<String>> {
    let ScriptValue::Array(items) = map.get(key)? else {
        return None;
    };
    let out: Vec<String> = items
        .iter()
        .filter_map(|v| match v {
            ScriptValue::Str(s) if !s.trim().is_empty() => Some(s.clone()),
            _ => None,
        })
        .collect();
    Some(out)
}

fn parse_palette_metadata_from_lua(
    fallback_resource: &str,
    map: &BTreeMap<String, ScriptValue>,
) -> Option<(String, String, crate::command_palette::CommandMetadataPatch)> {
    use crate::command_palette::{ArgKind, ArgSpec, CommandMetadataPatch};

    let command = sv_str(map, "command")?;
    if command.trim().is_empty() {
        return None;
    }
    let requested_res = sv_str(map, "resource")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| fallback_resource.to_owned());
    let resource = if fallback_resource == "americasm-core-ui" {
        requested_res
    } else {
        // Untrusted third-party resources may only enrich their own commands.
        fallback_resource.to_owned()
    };

    let args = match map.get("args") {
        Some(ScriptValue::Array(items)) => {
            let mut parsed = Vec::new();
            for item in items {
                let ScriptValue::Map(amap) = item else {
                    continue;
                };
                let Some(arg_name) = sv_str(amap, "name").filter(|s| !s.trim().is_empty()) else {
                    continue;
                };
                let kind_str = sv_str(amap, "kind").unwrap_or_else(|| "text".to_owned());
                let kind = match kind_str.trim().to_ascii_lowercase().as_str() {
                    "player" | "player_id" | "playerid" => ArgKind::PlayerId,
                    "int" | "integer" => ArgKind::Integer {
                        min: None,
                        max: None,
                    },
                    "float" | "number" => ArgKind::Float {
                        min: None,
                        max: None,
                    },
                    "bool" | "boolean" => ArgKind::Bool,
                    "resource" | "resource_name" => ArgKind::ResourceName,
                    "coord" | "coordinate" | "vec3" => ArgKind::Coordinate,
                    "enum" | "choice" => {
                        ArgKind::Enum(sv_string_list(amap, "values").unwrap_or_default())
                    }
                    _ => ArgKind::Text,
                };
                let desc = sv_str(amap, "description").unwrap_or_default();
                let mut spec = if sv_bool(amap, "required", true) {
                    ArgSpec::required(arg_name, kind, desc)
                } else {
                    ArgSpec::optional(arg_name, kind, desc)
                };
                if let Some(def) = sv_str(amap, "default") {
                    spec = spec.with_default(def);
                }
                parsed.push(spec);
            }
            Some(parsed)
        }
        _ => None,
    };

    let patch = CommandMetadataPatch {
        category: sv_str(map, "category"),
        description: sv_str(map, "description"),
        usage: sv_str(map, "usage"),
        examples: sv_string_list(map, "examples"),
        aliases: sv_string_list(map, "aliases"),
        args,
        required_ace: sv_str(map, "required_ace"),
    };
    Some((resource, command, patch))
}

fn parse_hud_widget_spec_from_lua(
    fallback_resource: &str,
    map: &BTreeMap<String, ScriptValue>,
) -> Option<crate::hud_layout::HudWidgetSpec> {
    use crate::hud_layout::{CollapsePolicy, HudAnchor, HudWidgetSpec};

    let id = sv_str(map, "id")?;
    if id.trim().is_empty() {
        return None;
    }
    let requested_res = sv_str(map, "resource")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| fallback_resource.to_owned());
    let resource = if fallback_resource == "americasm-core-ui" {
        requested_res
    } else {
        // Untrusted third-party resources may only register widgets owned by themselves.
        fallback_resource.to_owned()
    };
    let label = sv_str(map, "label").unwrap_or_else(|| id.clone());
    let anchor = match sv_str(map, "anchor")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "top-center" => HudAnchor::TopCenter,
        "top-right" => HudAnchor::TopRight,
        "middle-left" => HudAnchor::MiddleLeft,
        "center" => HudAnchor::Center,
        "middle-right" => HudAnchor::MiddleRight,
        "bottom-left" => HudAnchor::BottomLeft,
        "bottom-center" => HudAnchor::BottomCenter,
        "bottom-right" => HudAnchor::BottomRight,
        _ => HudAnchor::TopLeft,
    };
    let collapse_policy = match sv_str(map, "collapsePolicy")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "collapse-on-pause" => CollapsePolicy::CollapseOnPause,
        "collapse-on-creator" => CollapsePolicy::CollapseOnCreator,
        "collapse-on-low-space" => CollapsePolicy::CollapseOnLowSpace,
        "auto-hide-when-idle" => CollapsePolicy::AutoHideWhenIdle,
        _ => CollapsePolicy::Never,
    };
    Some(HudWidgetSpec {
        id,
        resource,
        label,
        anchor,
        default_offset_x: sv_i32(map, "offsetX", 0),
        default_offset_y: sv_i32(map, "offsetY", 0),
        default_w: sv_i32(map, "width", 220).max(48),
        default_h: sv_i32(map, "height", 56).max(20),
        min_w: sv_i32(map, "minWidth", 140).max(48),
        min_h: sv_i32(map, "minHeight", 32).max(20),
        max_w: sv_i32(map, "maxWidth", 640).max(120),
        max_h: sv_i32(map, "maxHeight", 360).max(40),
        resizable: sv_bool(map, "resizable", true),
        allow_hide: sv_bool(map, "allowHide", true),
        collapse_policy,
        priority: sv_i32(map, "priority", 50).clamp(0, 200) as u8,
        avoid_collisions: true,
    })
}

fn handle_chat_event(resource: &str, name: &str, args: &[ScriptValue]) {
    use crate::overlay_d3d12::{push_incoming_chat, update_chat_suggestion};
    match (name, args) {
        ("chat:addMessage", [ScriptValue::Str(text), ..]) => {
            push_incoming_chat(text.chars().take(512).collect());
        }
        ("chat:addMessage", [ScriptValue::Map(message), ..]) => {
            let Some(ScriptValue::Array(parts)) = message.get("args") else {
                return;
            };
            let mut fields = parts.iter().filter_map(|value| match value {
                ScriptValue::Str(text) => Some(text.as_str()),
                _ => None,
            });
            let Some(first) = fields.next() else { return };
            let mut line = first.to_owned();
            for (index, field) in fields.enumerate() {
                line.push_str(if index == 0 { ": " } else { " " });
                line.push_str(field);
            }
            push_incoming_chat(line.chars().take(512).collect());
        }
        ("chat:addSuggestion", [ScriptValue::Str(command), ScriptValue::Str(help), ..]) => {
            update_chat_suggestion(resource, command, Some(help));
        }
        ("chat:removeSuggestion", [ScriptValue::Str(command), ..]) => {
            update_chat_suggestion(resource, command, None);
        }
        _ => {}
    }
}

/// Routes `americasm-core-ui` local Lua bridge events (F01 Palette, F03 Notifications,
/// F04 HUD Editor, F07 Streamer Mode) directly into live `overlay_d3d12` handlers.
/// Returns `true` for internal Rust-only bridge events that do not need Lua re-dispatch.
fn handle_core_ui_local_bridge_event(resource: &str, name: &str, args: &[ScriptValue]) -> bool {
    let is_core_ui = resource == "americasm-core-ui";
    match name {
        crate::voice_listen::EVENT_VOICE_LISTEN => {
            crate::voice_listen::note_request(args);
            true
        }
        "am:palette:toggle" => {
            if is_core_ui {
                crate::overlay_d3d12::toggle_command_palette();
            }
            true
        }
        "am:palette:register_meta" => {
            if let Some(ScriptValue::Map(map)) = args.first()
                && let Some((res, cmd, patch)) = parse_palette_metadata_from_lua(resource, map)
            {
                crate::overlay_d3d12::apply_palette_command_metadata(&res, &cmd, patch);
            }
            true
        }
        "am:palette:resource_stopped" => {
            if let Some(ScriptValue::Str(res)) = args.first()
                && (is_core_ui || res.eq_ignore_ascii_case(resource))
            {
                crate::overlay_d3d12::on_palette_resource_stopped(res);
            }
            true
        }
        "americasm:notifications:internal" => {
            if let Some(ScriptValue::Str(action)) = args.first() {
                let empty = ScriptValue::Map(BTreeMap::new());
                let payload = args.get(1).unwrap_or(&empty);
                let in_creator = crate::overlay_d3d12::is_creator_open();
                if let Ok(cmd) = crate::notification_center::parse_script_command(
                    resource, action, payload, in_creator,
                ) {
                    let allowed = is_core_ui
                        || matches!(
                            cmd,
                            crate::notification_center::ScriptNotificationCommand::Push(_)
                        );
                    if allowed {
                        crate::overlay_d3d12::apply_notification_command(cmd);
                    }
                }
            }
            true
        }
        "americasm:streamer:internal" => {
            if let Some(ScriptValue::Str(action)) = args.first() {
                let empty = ScriptValue::Map(BTreeMap::new());
                let payload = args.get(1).unwrap_or(&empty);
                if let Ok(cmd) =
                    crate::streamer_mode::parse_streamer_script_command(resource, action, payload)
                {
                    // Single-owner Streamer Mode toggle: untrusted third-party resources can NEVER
                    // disable/toggle Streamer Mode to leak the player's identity on stream!
                    let allowed = is_core_ui
                        || !matches!(
                            cmd,
                            crate::streamer_mode::StreamerScriptCommand::SetEnabled(_)
                        );
                    if allowed {
                        crate::overlay_d3d12::apply_streamer_command(cmd);
                    }
                }
            }
            true
        }
        "americasm:hud:internal" => {
            if is_core_ui && let Some(ScriptValue::Str(action)) = args.first() {
                let explicit = match action.trim().to_ascii_lowercase().as_str() {
                    "open" => Some(true),
                    "close" => Some(false),
                    _ => None,
                };
                crate::overlay_d3d12::set_hud_editor_open(explicit);
            }
            true
        }
        "americasm:hud:widgetRegistered" => {
            if let Some(ScriptValue::Map(map)) = args.first()
                && let Some(spec) = parse_hud_widget_spec_from_lua(resource, map)
            {
                crate::overlay_d3d12::register_dynamic_hud_widget(spec);
            }
            false
        }
        "americasm:hud:widgetUnregistered" => {
            if let Some(ScriptValue::Str(id)) = args.first() {
                // Non-core resources may only unregister widgets scoped to their own prefix (`<res>:`).
                let prefix = format!("{}:", resource.to_ascii_lowercase());
                if is_core_ui || id.to_ascii_lowercase().starts_with(&prefix) {
                    crate::overlay_d3d12::unregister_dynamic_hud_widget(id);
                }
            }
            false
        }
        _ => false,
    }
}

pub fn parse_resource_event_name(payload: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(payload).ok()?;
    let key = "\"resource\":\"";
    let start = text.find(key)? + key.len();
    let rest = &text[start..];
    let end = rest.find('"')?;
    let name = rest[..end].trim();
    if name.is_empty() || name.len() > 64 {
        return None;
    }
    Some(name.to_owned())
}

pub fn sanitize_hud_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars));
    let mut count = 0usize;
    let mut prev_space = false;
    for ch in raw.trim().chars() {
        let mapped = match ch {
            '\n' | '\r' | '\t' => ' ',
            c if c.is_control() => continue,
            c => c,
        };
        if mapped == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if count >= max_chars {
            break;
        }
        out.push(mapped);
        count += 1;
    }
    out.trim().to_owned()
}

pub fn resolve_asset_http_addr(server_udp_addr: SocketAddr) -> SocketAddr {
    asset_http_env_override().unwrap_or_else(|| {
        SocketAddr::new(
            server_udp_addr.ip(),
            server_udp_addr.port().saturating_add(2),
        )
    })
}

/// Global bag in which the server advertises the port its resource HTTP server is bound to.
pub const ASSET_HTTP_PORT_BAG: &str = "__americasm:asset_http_port";

fn asset_http_env_override() -> Option<SocketAddr> {
    let raw = std::env::var("AMERICASM_ASSET_HTTP")
        .or_else(|_| std::env::var("LARP_MP_ASSET_HTTP"))
        .ok()?;
    raw.trim().parse::<SocketAddr>().ok()
}

/// The resource HTTP address a server advertises in [`ASSET_HTTP_PORT_BAG`]: its own address
/// with the advertised port. `None` (keep the default, UDP port + 2) when the bag is missing,
/// malformed or 0 (the server runs no resource HTTP server).
pub fn advertised_asset_http_addr(
    server_udp_addr: SocketAddr,
    advertised: Option<&BagValue>,
) -> Option<SocketAddr> {
    match advertised {
        Some(BagValue::Int(p)) if (1..=65_535).contains(p) => {
            Some(SocketAddr::new(server_udp_addr.ip(), *p as u16))
        }
        _ => None,
    }
}

/// BLAKE3 hashes of every file (own files and resolved imports) of `bundles`.
fn bundle_file_hashes<'a>(bundles: impl IntoIterator<Item = &'a ResourceBundle>) -> Vec<String> {
    bundles
        .into_iter()
        .flat_map(|b| b.files.values().chain(b.resolved_imports.values()))
        .map(|f| f.blake3_hex.clone())
        .collect()
}

/// The private cache next to the shared one: `<data-mp>\resource-cache-priv` for
/// `<data-mp>\resource-cache`. Scripts and page files live there, scrambled with the install key
/// ([`private_cache`]); stream assets and audio stay in the shared cache, plain.
pub fn private_cache_dir(cache_dir: &Path) -> PathBuf {
    match cache_dir.file_name() {
        Some(name) => cache_dir.with_file_name(format!("{}-priv", name.to_string_lossy())),
        None => cache_dir.join("priv"),
    }
}

/// Loads this install's cache key from `key_path`, or makes and saves a new one. Without a key
/// (no randomness, or the file can't be written) private files are kept plain.
pub fn load_or_create_install_key(key_path: &Path) -> Option<[u8; 32]> {
    if let Ok(bytes) = std::fs::read(key_path)
        && let Ok(key) = <[u8; 32]>::try_from(bytes.as_slice())
    {
        return Some(key);
    }
    let mut key = [0u8; 32];
    for chunk in key.chunks_mut(8) {
        chunk.copy_from_slice(&americasm_proto::crypto::generate_random_8().ok()?);
    }
    // A key that can't be saved would leave files no later start can read.
    std::fs::write(key_path, key).ok()?;
    Some(key)
}

/// A verified cached copy of a file. Private files come from the private cache; one an older
/// version left plain in the shared cache is moved over, scrambled, and the plain copy deleted.
fn cached_asset(
    cache: &mut ResourceCacheStore,
    priv_cache: &mut ResourceCacheStore,
    private: bool,
    hex: &str,
    verify: impl Fn(&[u8]) -> bool,
) -> Option<(PathBuf, Vec<u8>)> {
    let read = |store: &mut ResourceCacheStore| -> Option<(PathBuf, Vec<u8>)> {
        if !store.contains(hex) {
            return None;
        }
        let p = store.get_path(hex).ok()?;
        let bytes = private_cache::read(&p).ok()?;
        verify(&bytes).then_some((p, bytes))
    };
    if !private {
        return read(cache);
    }
    if let Some(hit) = read(priv_cache) {
        return Some(hit);
    }
    let (_, bytes) = read(cache)?;
    let p = priv_cache.put_verified_as(hex, &bytes, true).ok()?;
    cache.remove_unpinned(hex);
    Some((p, bytes))
}

fn run_sync_job(
    asset_addr: SocketAddr,
    cache_dir: PathBuf,
    profile: ServerProfile,
    generation: u64,
    auth_manifests: AuthenticatedManifestMap,
    keep_hashes: Vec<String>,
) -> SyncBatchResult {
    let mut result = SyncBatchResult {
        generation,
        verified_auth: auth_manifests.clone(),
        bundles: Vec::new(),
        downloaded_files: 0,
        cached_hits: 0,
        errors: Vec::new(),
    };
    if auth_manifests.is_empty() {
        return result;
    }
    if auth_manifests.len() > MAX_SYNC_RESOURCES {
        result.errors.push(format!(
            "too many resources: {} (client limit {MAX_SYNC_RESOURCES})",
            auth_manifests.len()
        ));
        return result;
    }
    let safe_cache_dir = match crate::sp_isolation::guard_mp_write_path(&cache_dir) {
        Ok(p) => p,
        Err(e) => {
            result.errors.push(format!("cache path rejected: {e}"));
            return result;
        }
    };
    let mut cache = match ResourceCacheStore::open(&safe_cache_dir, resource_cache_budget(profile)) {
        Ok(c) => c,
        Err(e) => {
            result.errors.push(format!("cache open failed: {e}"));
            return result;
        }
    };
    // Scripts and page files go to the private cache, scrambled with this install's key.
    let mut priv_cache = match crate::sp_isolation::guard_mp_write_path(&private_cache_dir(
        &safe_cache_dir,
    ))
    .map_err(|e| e.to_string())
    .and_then(|dir| {
        ResourceCacheStore::open(dir, resource_cache_budget(profile)).map_err(|e| e.to_string())
    }) {
        Ok(c) => c,
        Err(e) => {
            result
                .errors
                .push(format!("private cache open failed: {e}"));
            return result;
        }
    };
    // Never evict files of resources that are running now: their stream files are mounted, and
    // the manager's own store instance does not see this instance's evictions (cache-pin-instances-01).
    for hash in &keep_hashes {
        cache.pin(hash);
        priv_cache.pin(hash);
    }
    let mut cumulative_bytes: u64 = 0;
    let mut vram_budget = ResourceVramBudgetTracker::default();
    live_begin_batch(
        auth_manifests.values().map(BTreeMap::len).sum(),
        auth_manifests
            .values()
            .flat_map(BTreeMap::values)
            .fold(0u64, |acc, &(_, size)| acc.saturating_add(size)),
    );
    let prefetched =
        prefetch_missing_assets(asset_addr, &auth_manifests, &mut cache, &mut priv_cache);
    // Files in a row whose download failed even after its retries.
    let mut failed_in_a_row = 0usize;

    for (res_name, auth_files) in &auth_manifests {
        if auth_files.len() > MAX_FILES_PER_RESOURCE {
            result.errors.push(format!(
                "{res_name}: too many files: {} (client limit {MAX_FILES_PER_RESOURCE})",
                auth_files.len()
            ));
            continue;
        }
        let mut files = BTreeMap::new();
        let mut resolved_imports = BTreeMap::new();
        let mut import_shared = Vec::new();
        let mut shared = Vec::new();
        let mut client = Vec::new();
        let mut nui_files = Vec::new();
        let mut stream_assets = Vec::new();
        let mut parsed_toml: Option<ResourceManifest> = None;
        let mut res_ok = true;

        for (raw_path, &(expected_blake3, expected_size)) in auth_files {
            live_begin_file(res_name, raw_path, expected_size);
            if cumulative_bytes.saturating_add(expected_size) > MAX_TOTAL_SYNC_BYTES {
                result.errors.push(format!(
                    "{res_name}: over the {} MB download limit",
                    MAX_TOTAL_SYNC_BYTES / (1024 * 1024)
                ));
                res_ok = false;
                break;
            }
            cumulative_bytes = cumulative_bytes.saturating_add(expected_size);
            let Ok(norm_path) = validate_relative_path(raw_path) else {
                result
                    .errors
                    .push(format!("{res_name}: file path not allowed: {raw_path}"));
                res_ok = false;
                continue;
            };
            if expected_size as usize > MAX_ASSET_BYTES {
                result.errors.push(format!(
                    "{res_name}: {norm_path} is over the {} MB file limit",
                    MAX_ASSET_BYTES / (1024 * 1024)
                ));
                res_ok = false;
                continue;
            }
            let expected_hex = blake3::Hash::from_bytes(expected_blake3)
                .to_hex()
                .to_string();
            let is_toml = norm_path.eq_ignore_ascii_case("resource.toml");
            let kind = infer_file_kind_from_path(&norm_path);

            let is_stream_asset = matches!(kind, FileKind::StreamAsset);
            let private = private_cache::scramble_at_rest(&norm_path, is_stream_asset);
            // Stream assets live in the resource cache too, so `load_verified_bundle` can mount
            // and pin them against that cache's root (vfs-cache-roots-01).
            let cached = cached_asset(&mut cache, &mut priv_cache, private, &expected_hex, |b| {
                verify_authenticated_asset_bytes(&auth_manifests, res_name, raw_path, b)
            });

            let (disk_path, verified_bytes) = if let Some((p, bytes)) = cached {
                result.cached_hits += 1;
                (p, bytes)
            } else if failed_in_a_row >= MAX_FAILED_FETCHES_IN_A_ROW {
                // The server stopped answering: don't spend the retries on every file left.
                result.errors.push(format!(
                    "{res_name}: {norm_path} skipped, the server stopped answering"
                ));
                res_ok = false;
                continue;
            } else {
                let url_path = format!("/asset/{expected_hex}");
                let fetch = fetch_with_throttle_retry(
                    || {
                        if is_stream_asset {
                            http_get_with_range_resume(
                                asset_addr,
                                &url_path,
                                expected_size as usize,
                                MAX_ASSET_BYTES,
                            )
                        } else {
                            http_get_bounded(asset_addr, &url_path, MAX_ASSET_BYTES)
                        }
                    },
                    std::thread::sleep,
                );
                match fetch {
                    Ok((200 | 206, bytes))
                        if verify_authenticated_asset_bytes(
                            &auth_manifests,
                            res_name,
                            raw_path,
                            &bytes,
                        ) =>
                    {
                        let store = if private { &mut priv_cache } else { &mut cache };
                        let stored = store
                            .put_verified_as(&expected_hex, &bytes, private)
                            .map_err(|e| e.to_string());
                        failed_in_a_row = 0;
                        match stored {
                            Ok(p) => {
                                result.downloaded_files += 1;
                                (p, bytes)
                            }
                            Err(e) => {
                                result
                                    .errors
                                    .push(format!("{res_name}: cache write failed: {e}"));
                                res_ok = false;
                                continue;
                            }
                        }
                    }
                    Ok((200 | 206, _)) => {
                        result.errors.push(format!(
                            "{res_name}: {norm_path} did not match the server's checksum"
                        ));
                        res_ok = false;
                        continue;
                    }
                    Ok((status, _)) => {
                        result
                            .errors
                            .push(format!("{res_name}: HTTP {status} for {norm_path}"));
                        res_ok = false;
                        continue;
                    }
                    Err(e) => {
                        failed_in_a_row += 1;
                        result
                            .errors
                            .push(format!("{res_name}: download error for {norm_path}: {e}"));
                        res_ok = false;
                        continue;
                    }
                }
            };

            // Content check (path, forbidden magic, DDS/OGG/WAV headers, per-resource VRAM budget)
            // for every stream asset, cached or freshly downloaded, before it can reach a mount.
            if is_stream_asset
                && let Err(e) =
                    vram_budget.validate_and_reserve(res_name, &norm_path, &verified_bytes)
            {
                result.errors.push(format!(
                    "{res_name}: stream asset {norm_path} rejected: {e}"
                ));
                res_ok = false;
                continue;
            }

            // Keep this job's own files: a later file of the same job must not evict them before
            // `load_verified_bundle` reads or mounts them (cache-pin-instances-01).
            if private {
                priv_cache.pin(&expected_hex);
            } else {
                cache.pin(&expected_hex);
            }
            if is_toml {
                if let Ok(text) = std::str::from_utf8(&verified_bytes)
                    && let Ok(parsed) = parse_resource_toml(text)
                {
                    parsed_toml = Some(parsed);
                }
                continue;
            }
            if norm_path.starts_with('@') {
                import_shared.push(norm_path.clone());
                resolved_imports.insert(
                    norm_path.clone(),
                    IndexedFile {
                        rel_path: norm_path,
                        blake3_hex: expected_hex,
                        size_bytes: expected_size,
                        kind: FileKind::SharedScript,
                        disk_path,
                    },
                );
                continue;
            }
            match kind {
                FileKind::SharedScript => shared.push(norm_path.clone()),
                FileKind::ClientScript => client.push(norm_path.clone()),
                FileKind::NuiFile => nui_files.push(norm_path.clone()),
                FileKind::StreamAsset => stream_assets.push(norm_path.clone()),
                FileKind::ServerScript | FileKind::Manifest => continue,
            }
            files.insert(
                norm_path.clone(),
                IndexedFile {
                    rel_path: norm_path,
                    blake3_hex: expected_hex,
                    size_bytes: expected_size,
                    kind,
                    disk_path,
                },
            );
        }

        if res_ok {
            let manifest = if let Some(decl) = parsed_toml {
                let keep_declared = |decl_list: &[String], fallback: &[String]| -> Vec<String> {
                    let mut out = Vec::new();
                    for p in decl_list {
                        if let Ok(norm) = validate_relative_path(p)
                            && files.contains_key(&norm)
                            && !out.contains(&norm)
                        {
                            out.push(norm);
                        }
                    }
                    for p in fallback {
                        if !out.contains(p) {
                            out.push(p.clone());
                        }
                    }
                    out
                };
                let mut ordered_import_shared = decl.imports.shared.clone();
                for imp in &import_shared {
                    if !ordered_import_shared.contains(imp) && !decl.imports.client.contains(imp) {
                        ordered_import_shared.push(imp.clone());
                    }
                }
                ResourceManifest {
                    resource: ResourceMeta {
                        api_version: decl.resource.api_version,
                        name: res_name.clone(),
                        version: decl.resource.version,
                        author: decl.resource.author,
                        description: decl.resource.description,
                        dependencies: decl.resource.dependencies,
                        provides: decl.resource.provides,
                    },
                    capabilities: decl.capabilities,
                    imports: ImportsManifest {
                        shared: ordered_import_shared,
                        server: Vec::new(),
                        client: decl.imports.client,
                    },
                    scripts: ScriptsManifest {
                        shared: keep_declared(&decl.scripts.shared, &shared),
                        server: Vec::new(),
                        client: keep_declared(&decl.scripts.client, &client),
                    },
                    nui: NuiManifest {
                        page: decl.nui.page,
                        loadscreen: decl.nui.loadscreen,
                        loadscreen_manual_shutdown: decl.nui.loadscreen_manual_shutdown,
                        layer: decl.nui.layer,
                        cursor_allowed: decl.nui.cursor_allowed,
                        privacy: decl.nui.privacy,
                        files: nui_files,
                        lazy: decl.nui.lazy,
                        callback_strict_mode: decl.nui.callback_strict_mode,
                    },
                    hud: decl.hud,
                    stream: StreamManifest {
                        assets: stream_assets,
                        dirs: Vec::new(),
                    },
                    exports: decl.exports,
                    events: decl.events,
                    typescript: decl.typescript,
                }
            } else {
                ResourceManifest {
                    resource: ResourceMeta {
                        api_version: 1,
                        name: res_name.clone(),
                        version: "1.0.0".to_owned(),
                        author: String::new(),
                        description: String::new(),
                        dependencies: Vec::new(),
                        provides: Vec::new(),
                    },
                    capabilities: CapabilitiesManifest::default(),
                    imports: ImportsManifest {
                        shared: import_shared,
                        server: Vec::new(),
                        client: Vec::new(),
                    },
                    scripts: ScriptsManifest {
                        shared,
                        server: Vec::new(),
                        client,
                    },
                    nui: NuiManifest {
                        page: None,
                        loadscreen: None,
                        loadscreen_manual_shutdown: false,
                        layer: NuiLayer::Modal,
                        cursor_allowed: false,
                        privacy: americasm_resources::manifest::NuiPrivacyClass::Unclassified,
                        files: nui_files,
                        ..NuiManifest::default()
                    },
                    hud: americasm_resources::manifest::HudManifest::default(),
                    stream: StreamManifest {
                        assets: stream_assets,
                        dirs: Vec::new(),
                    },
                    exports: ExportsManifest::default(),
                    events: Default::default(),
                    typescript: Default::default(),
                }
            };
            result.bundles.push(ResourceBundle {
                root_dir: cache_dir.clone(),
                manifest,
                files,
                resolved_imports,
                compiled: None,
            });
        }
    }

    if result.bundles.len() > 1 {
        let mut remaining = std::mem::take(&mut result.bundles);
        let mut loaded_names: HashSet<String> = HashSet::new();
        while !remaining.is_empty() {
            let mut progressed = false;
            let mut next_round = Vec::new();
            for b in remaining {
                if b.manifest
                    .resource
                    .dependencies
                    .iter()
                    .all(|d| loaded_names.contains(&d.name))
                {
                    loaded_names.insert(b.name().to_owned());
                    result.bundles.push(b);
                    progressed = true;
                } else {
                    next_round.push(b);
                }
            }
            if !progressed {
                result.bundles.extend(next_round);
                break;
            }
            remaining = next_round;
        }
    }
    // The sequential pass found the prefetched files in the cache: count them as downloads.
    result.downloaded_files += prefetched;
    result.cached_hits = result.cached_hits.saturating_sub(prefetched);
    live_end_batch();
    result
}

/// Connections used at once to fetch the files the cache lacks. The asset server holds up to 8
/// open connections per IP; 4 leaves room for a second client behind the same address.
const PREFETCH_WORKERS: usize = 4;

/// One file the cache lacks: its authenticated hash and size, and whether it is a stream asset
/// (fetched with range resume).
struct MissingAsset {
    hash: [u8; 32],
    size: u64,
    stream: bool,
    /// Kept scrambled in the private cache.
    private: bool,
}

/// The files of `auth_manifests` the cache lacks, each hash once, within the limits the
/// sequential pass enforces (it reports what is skipped here).
fn missing_assets(
    auth_manifests: &AuthenticatedManifestMap,
    cache: &ResourceCacheStore,
    priv_cache: &ResourceCacheStore,
) -> Vec<MissingAsset> {
    let mut seen = HashSet::new();
    let mut total: u64 = 0;
    let mut missing = Vec::new();
    for auth_files in auth_manifests.values() {
        if auth_files.len() > MAX_FILES_PER_RESOURCE {
            continue;
        }
        for (raw_path, &(hash, size)) in auth_files {
            total = total.saturating_add(size);
            if total > MAX_TOTAL_SYNC_BYTES {
                return missing;
            }
            if size as usize > MAX_ASSET_BYTES || !seen.insert(hash) {
                continue;
            }
            let Ok(norm) = validate_relative_path(raw_path) else {
                continue;
            };
            let stream = matches!(infer_file_kind_from_path(&norm), FileKind::StreamAsset);
            let private = private_cache::scramble_at_rest(&norm, stream);
            let hex = blake3::Hash::from_bytes(hash).to_hex();
            // A private file still in the shared cache (from an older version) moves over in
            // the sequential pass instead of downloading again.
            if cache.contains(hex.as_str()) || (private && priv_cache.contains(hex.as_str())) {
                continue;
            }
            missing.push(MissingAsset {
                hash,
                size,
                stream,
                private,
            });
        }
    }
    missing
}

/// Downloads the files the cache lacks over [`PREFETCH_WORKERS`] connections at once, so a first
/// join waits about one round trip per [`PREFETCH_WORKERS`] files instead of one per file. Every
/// file is checked against its authenticated BLAKE3 hash and size before it is stored, and kept
/// (pinned) for the rest of this batch. Whatever fails here is left to the sequential pass that
/// follows, which fetches it again and reports the error; the first connection error stops the
/// prefetch so an unreachable server costs no extra waiting. Returns the files stored.
fn prefetch_missing_assets(
    asset_addr: SocketAddr,
    auth_manifests: &AuthenticatedManifestMap,
    cache: &mut ResourceCacheStore,
    priv_cache: &mut ResourceCacheStore,
) -> usize {
    let missing = missing_assets(auth_manifests, cache, priv_cache);
    if missing.len() < 2 {
        return 0;
    }
    let missing_bytes = missing
        .iter()
        .fold(0u64, |acc, m| acc.saturating_add(m.size));
    LIVE_FILE_RECEIVED.store(0, Ordering::Relaxed);
    live_update(|p| {
        p.current = format!("{} files", missing.len());
        p.current_bytes = missing_bytes;
    });

    let next = std::sync::atomic::AtomicUsize::new(0);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut stored = 0;
    thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel::<(usize, Vec<u8>)>(PREFETCH_WORKERS);
        for _ in 0..PREFETCH_WORKERS.min(missing.len()) {
            let tx = tx.clone();
            let (next, stop, missing) = (&next, &stop, &missing);
            scope.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    let Some(m) = missing.get(idx) else { break };
                    let url_path = format!("/asset/{}", blake3::Hash::from_bytes(m.hash).to_hex());
                    let fetch = fetch_with_throttle_retry(
                        || {
                            if m.stream {
                                http_get_with_range_resume(
                                    asset_addr,
                                    &url_path,
                                    m.size as usize,
                                    MAX_ASSET_BYTES,
                                )
                            } else {
                                http_get_bounded(asset_addr, &url_path, MAX_ASSET_BYTES)
                            }
                        },
                        std::thread::sleep,
                    );
                    match fetch {
                        Ok((200 | 206, bytes)) => {
                            if tx.send((idx, bytes)).is_err() {
                                break;
                            }
                        }
                        Ok(_) => {}
                        Err(_) => stop.store(true, Ordering::Relaxed),
                    }
                }
            });
        }
        drop(tx);
        for (idx, bytes) in rx {
            let m = &missing[idx];
            if bytes.len() as u64 != m.size || *blake3::hash(&bytes).as_bytes() != m.hash {
                continue;
            }
            let hex = blake3::Hash::from_bytes(m.hash).to_hex();
            let store = if m.private {
                &mut *priv_cache
            } else {
                &mut *cache
            };
            if store.put_verified_as(hex.as_str(), &bytes, m.private).is_ok() {
                store.pin(hex.as_str());
                stored += 1;
            }
        }
    });

    // Keep the bar where the downloads left it: the sequential pass then counts every file as
    // done (bytes are capped at the batch total), so it never moves backwards.
    let got = LIVE_FILE_RECEIVED.swap(0, Ordering::Relaxed);
    live_update(|p| {
        p.net_bytes = p.net_bytes.saturating_add(got);
        p.bytes_done = p
            .bytes_done
            .saturating_add(got.min(p.current_bytes))
            .min(p.bytes_total);
        p.current.clear();
        p.current_bytes = 0;
    });
    stored
}

/// Waits between retries of an asset fetch the server throttled. A first join asks for every
/// file of every resource at once, past the asset server's per-IP burst (60 requests, 30 a
/// second after that), and a file given up on leaves its resource half-loaded: the NUI pages
/// then show as raw, unstyled HTML over the game.
const THROTTLE_RETRY_DELAYS_MS: [u64; 6] = [250, 500, 1000, 1500, 2000, 3000];

/// Waits between retries of an asset fetch whose connection failed (timed out, reset, closed
/// before an answer). On a far or busy server one such hiccup used to end the parallel
/// download, and every file after it then came one at a time with no second try: a first join
/// took minutes and resources failed to load (#160).
const IO_RETRY_DELAYS_MS: [u64; 2] = [500, 1500];

/// After this many files in a row fail all their retries, the rest of a join's downloads are
/// skipped instead of each waiting out its own timeouts and retries.
const MAX_FAILED_FETCHES_IN_A_ROW: usize = 3;

/// A connection failure worth another try: the server may answer the next connection.
fn is_transient_fetch_error(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::TimedOut
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::Interrupted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
    )
}

/// Runs `fetch`, again after a short wait while the server answers `429` (throttled) or `503`
/// (busy), up to [`THROTTLE_RETRY_DELAYS_MS`], and after a failed connection, up to
/// [`IO_RETRY_DELAYS_MS`]. Runs on the resource-sync thread, never the game's.
fn fetch_with_throttle_retry(
    mut fetch: impl FnMut() -> io::Result<(u16, Vec<u8>)>,
    mut sleep: impl FnMut(Duration),
) -> io::Result<(u16, Vec<u8>)> {
    let mut delays = THROTTLE_RETRY_DELAYS_MS.iter();
    let mut io_delays = IO_RETRY_DELAYS_MS.iter();
    loop {
        let answer = fetch();
        let wait = match &answer {
            Ok((429 | 503, _)) => delays.next(),
            Err(e) if is_transient_fetch_error(e) => io_delays.next(),
            _ => None,
        };
        match wait {
            Some(ms) => sleep(Duration::from_millis(*ms)),
            None => return answer,
        }
    }
}

/// Connect timeout of one asset request.
const ASSET_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest wait for the next bytes of an asset answer. A busy server queues new connections
/// for a few seconds before it reads them, and 3 s failed those requests on far servers (#160).
const ASSET_READ_TIMEOUT: Duration = Duration::from_secs(10);

fn http_get_bounded(
    addr: SocketAddr,
    path: &str,
    max_body_bytes: usize,
) -> io::Result<(u16, Vec<u8>)> {
    let mut stream = TcpStream::connect_timeout(&addr, ASSET_CONNECT_TIMEOUT)?;
    let _ = stream.set_read_timeout(Some(ASSET_READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(ASSET_READ_TIMEOUT));
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let max_total = max_body_bytes.saturating_add(16 * 1024);
    let mut resp = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if resp.len().saturating_add(n) > max_total {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "response too large",
                    ));
                }
                resp.extend_from_slice(&chunk[..n]);
                LIVE_FILE_RECEIVED.fetch_add(n as u64, Ordering::Relaxed);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    if resp.is_empty() {
        // Closed before any answer, as a busy server does: worth another try.
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "connection closed before an answer",
        ));
    }
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP response"))?;
    let header_str = std::str::from_utf8(&resp[..split])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let status = header_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing HTTP status"))?;
    let body = resp[split + 4..].to_vec();
    if body.len() > max_body_bytes {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "body too large"));
    }
    Ok((status, body))
}

/// Fetches `path` from `addr` with RFC 9110 `Range: bytes=<offset>-` resume fallback when an
/// initial transfer is truncated short of `expected_size` (bounded to 4 resume attempts and
/// `max_body_bytes`).
pub fn http_get_with_range_resume(
    addr: SocketAddr,
    path: &str,
    expected_size: usize,
    max_body_bytes: usize,
) -> io::Result<(u16, Vec<u8>)> {
    let (status, mut body) = http_get_bounded(addr, path, max_body_bytes)?;
    if (status != 200 && status != 206) || body.len() >= expected_size {
        return Ok((status, body));
    }
    for _ in 0..4 {
        let offset = body.len();
        if offset >= expected_size || offset >= max_body_bytes {
            break;
        }
        let mut stream = TcpStream::connect_timeout(&addr, ASSET_CONNECT_TIMEOUT)?;
        let _ = stream.set_read_timeout(Some(ASSET_READ_TIMEOUT));
        let _ = stream.set_write_timeout(Some(ASSET_READ_TIMEOUT));
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nRange: bytes={offset}-\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes())?;
        stream.flush()?;

        let max_total = max_body_bytes
            .saturating_sub(offset)
            .saturating_add(16 * 1024);
        let mut resp = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if resp.len().saturating_add(n) > max_total {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "range response too large",
                        ));
                    }
                    resp.extend_from_slice(&chunk[..n]);
                    LIVE_FILE_RECEIVED.fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        let Some(split) = resp.windows(4).position(|w| w == b"\r\n\r\n") else {
            break;
        };
        let header_str = std::str::from_utf8(&resp[..split])
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let part_status = header_str
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);
        let part_body = &resp[split + 4..];
        if part_status == 206 && !part_body.is_empty() {
            if body.len().saturating_add(part_body.len()) > max_body_bytes {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "body too large"));
            }
            body.extend_from_slice(part_body);
            if body.len() >= expected_size {
                return Ok((200, body));
            }
        } else if part_status == 200 && part_body.len() == expected_size {
            return Ok((200, part_body.to_vec()));
        } else {
            break;
        }
    }
    Ok((status, body))
}

// ============================================================================
// Client-Side Isolated Per-Resource Persistent KVP Store (<data-mp>\kvp\<res>.json)
// ============================================================================

/// Sanitizes a resource name into a flat, traversal-proof `<name>.json` filename.
pub fn sanitize_client_kvp_filename(resource: &str) -> Result<String, ScriptError> {
    let valid = validate_kvp_resource(resource)?;
    let mut out = String::with_capacity(valid.len().min(64) + 5);
    for ch in valid.chars().take(64) {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('_');
        }
    }
    if out.is_empty() || out.chars().all(|c| c == '_') {
        return Err(ScriptError::InvalidPayload(format!(
            "invalid resource name for client KVP filename: '{resource}'"
        )));
    }
    out.push_str(".json");
    Ok(out)
}

/// Persistent per-resource client KVP store backed by `<data-mp>\kvp\<sanitized_resource>.json`.
///
/// - Every write is validated through `crate::sp_isolation::guard_mp_write_path` (NEVER touches SP `data\`).
/// - Strictly bounded to [`MAX_CLIENT_KVP_KEYS_PER_RESOURCE`] (512) keys and
///   [`MAX_CLIENT_KVP_BYTES_PER_RESOURCE`] (512 KiB) serialized JSON per resource.
/// - Writes atomically via temp file + rename.
pub struct ClientJsonKvpStore {
    kvp_dir: PathBuf,
    cache: std::sync::Mutex<HashMap<String, BTreeMap<String, KvpValue>>>,
}

impl ClientJsonKvpStore {
    pub fn new(kvp_dir: PathBuf) -> Self {
        Self {
            kvp_dir,
            cache: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn resource_path(&self, resource: &str) -> Result<PathBuf, ScriptError> {
        let fname = sanitize_client_kvp_filename(resource)?;
        Ok(self.kvp_dir.join(fname))
    }

    fn load_resource_from_disk(
        &self,
        resource: &str,
    ) -> Result<BTreeMap<String, KvpValue>, ScriptError> {
        let path = self.resource_path(resource)?;
        if !path.is_file() {
            return Ok(BTreeMap::new());
        }
        let meta = std::fs::symlink_metadata(&path).map_err(|e| ScriptError::Runtime {
            resource: resource.to_owned(),
            message: format!("failed to stat client KVP file: {e}"),
        })?;
        if is_symlink_or_reparse_point(&meta) {
            return Err(ScriptError::SandboxViolation(
                "refusing to read client KVP through symlink/reparse point".to_owned(),
            ));
        }
        if meta.len() as usize > MAX_CLIENT_KVP_BYTES_PER_RESOURCE {
            return Err(ScriptError::PayloadTooLarge {
                got: meta.len() as usize,
                max: MAX_CLIENT_KVP_BYTES_PER_RESOURCE,
            });
        }
        let text = std::fs::read_to_string(&path).map_err(|e| ScriptError::Runtime {
            resource: resource.to_owned(),
            message: format!("failed to read client KVP file: {e}"),
        })?;
        Ok(parse_client_kvp_json(&text))
    }

    fn save_resource_to_disk(
        &self,
        resource: &str,
        entries: &BTreeMap<String, KvpValue>,
    ) -> Result<(), ScriptError> {
        if entries.len() > MAX_CLIENT_KVP_KEYS_PER_RESOURCE {
            return Err(ScriptError::SandboxViolation(format!(
                "client KVP key limit ({MAX_CLIENT_KVP_KEYS_PER_RESOURCE}) reached for '{resource}'"
            )));
        }
        let json = serialize_client_kvp_json(entries);
        if json.len() > MAX_CLIENT_KVP_BYTES_PER_RESOURCE {
            return Err(ScriptError::PayloadTooLarge {
                got: json.len(),
                max: MAX_CLIENT_KVP_BYTES_PER_RESOURCE,
            });
        }

        let safe_dir = crate::sp_isolation::guard_mp_write_path(&self.kvp_dir)
            .map_err(ScriptError::PermissionDenied)?;
        std::fs::create_dir_all(&safe_dir).map_err(|e| ScriptError::Runtime {
            resource: resource.to_owned(),
            message: format!("failed to create client KVP directory: {e}"),
        })?;

        let raw_target = self.resource_path(resource)?;
        let safe_target = crate::sp_isolation::guard_mp_write_path(&raw_target)
            .map_err(ScriptError::PermissionDenied)?;
        let raw_tmp = safe_target.with_extension("json.tmp");
        let safe_tmp = crate::sp_isolation::guard_mp_write_path(&raw_tmp)
            .map_err(ScriptError::PermissionDenied)?;

        {
            let mut f = std::fs::File::create(&safe_tmp).map_err(|e| ScriptError::Runtime {
                resource: resource.to_owned(),
                message: format!("failed to create client KVP temp file: {e}"),
            })?;
            f.write_all(json.as_bytes())
                .map_err(|e| ScriptError::Runtime {
                    resource: resource.to_owned(),
                    message: format!("failed to write client KVP temp file: {e}"),
                })?;
            f.sync_all().map_err(|e| ScriptError::Runtime {
                resource: resource.to_owned(),
                message: format!("failed to sync client KVP temp file: {e}"),
            })?;
        }
        // Atomic temp + rename (on Windows, remove existing target only if rename fails with AlreadyExists).
        if let Err(err) = std::fs::rename(&safe_tmp, &safe_target) {
            if safe_target.exists() {
                let _ = std::fs::remove_file(&safe_target);
                std::fs::rename(&safe_tmp, &safe_target).map_err(|e| ScriptError::Runtime {
                    resource: resource.to_owned(),
                    message: format!("failed to atomically replace client KVP file: {e}"),
                })?;
            } else {
                return Err(ScriptError::Runtime {
                    resource: resource.to_owned(),
                    message: format!("failed to rename client KVP temp file: {err}"),
                });
            }
        }
        Ok(())
    }

    fn with_resource_map<T>(
        &self,
        resource: &str,
        f: impl FnOnce(&mut BTreeMap<String, KvpValue>) -> Result<T, ScriptError>,
    ) -> Result<T, ScriptError> {
        let res = validate_kvp_resource(resource)?;
        let mut guard = self.cache.lock().expect("client kvp lock");
        if !guard.contains_key(&res) {
            let loaded = self.load_resource_from_disk(&res)?;
            guard.insert(res.clone(), loaded);
        }
        let map = guard.get_mut(&res).expect("resource map inserted");
        f(map)
    }
}

impl KvpBridge for ClientJsonKvpStore {
    fn get_kvp(&self, resource: &str, key: &str) -> Result<Option<KvpValue>, ScriptError> {
        let k = validate_kvp_key(key)?;
        self.with_resource_map(resource, |map| Ok(map.get(&k).cloned()))
    }

    fn set_kvp(&self, resource: &str, key: &str, value: KvpValue) -> Result<(), ScriptError> {
        let k = validate_kvp_key(key)?;
        validate_kvp_value(&value)?;
        self.with_resource_map(resource, |map| {
            if !map.contains_key(&k) && map.len() >= MAX_CLIENT_KVP_KEYS_PER_RESOURCE {
                return Err(ScriptError::SandboxViolation(format!(
                    "client KVP key limit ({MAX_CLIENT_KVP_KEYS_PER_RESOURCE}) reached for '{resource}'"
                )));
            }
            let prev = map.insert(k.clone(), value);
            if let Err(err) = self.save_resource_to_disk(resource, map) {
                match prev {
                    Some(old) => {
                        map.insert(k, old);
                    }
                    None => {
                        map.remove(&k);
                    }
                }
                return Err(err);
            }
            Ok(())
        })
    }

    fn delete_kvp(&self, resource: &str, key: &str) -> Result<bool, ScriptError> {
        let k = validate_kvp_key(key)?;
        self.with_resource_map(resource, |map| {
            let Some(prev) = map.remove(&k) else {
                return Ok(false);
            };
            if let Err(err) = self.save_resource_to_disk(resource, map) {
                map.insert(k, prev);
                return Err(err);
            }
            Ok(true)
        })
    }

    fn list_kvp_keys(&self, resource: &str, prefix: &str) -> Result<Vec<String>, ScriptError> {
        let pref = validate_kvp_prefix(prefix)?;
        self.with_resource_map(resource, |map| {
            Ok(map
                .keys()
                .filter(|k| k.starts_with(pref.as_str()))
                .cloned()
                .collect())
        })
    }
}

fn escape_kvp_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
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
    out
}

fn serialize_client_kvp_json(entries: &BTreeMap<String, KvpValue>) -> String {
    let mut out = String::from("{\"entries\":[");
    for (idx, (k, v)) in entries.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str("{\"k\":\"");
        out.push_str(&escape_kvp_json_str(k));
        out.push_str("\",\"kind\":\"");
        out.push_str(v.kind().as_str());
        out.push_str("\",\"v\":\"");
        out.push_str(&escape_kvp_json_str(&v.to_storage_string()));
        out.push_str("\"}");
    }
    out.push_str("]}");
    out
}

fn parse_json_string_at(bytes: &[u8], start: usize) -> Option<(String, usize)> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    let mut out = String::new();
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some((out, i + 1)),
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    return None;
                }
                match bytes[i] {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'u' if i + 4 < bytes.len() => {
                        let hex = std::str::from_utf8(&bytes[i + 1..i + 5]).ok()?;
                        let code = u32::from_str_radix(hex, 16).ok()?;
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                        i += 4;
                    }
                    other => out.push(other as char),
                }
                i += 1;
            }
            _ => {
                let rest = std::str::from_utf8(&bytes[i..]).ok()?;
                let ch = rest.chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    None
}

fn parse_client_kvp_json(text: &str) -> BTreeMap<String, KvpValue> {
    let mut map = BTreeMap::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let mut k: Option<String> = None;
            let mut kind: Option<String> = None;
            let mut v: Option<String> = None;
            i += 1;
            while i < bytes.len() && bytes[i] != b'}' {
                if bytes[i] == b'"' {
                    let Some((field, next_i)) = parse_json_string_at(bytes, i) else {
                        break;
                    };
                    i = next_i;
                    while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b':') {
                        i += 1;
                    }
                    if bytes.get(i) == Some(&b'"') {
                        let Some((val, after_val)) = parse_json_string_at(bytes, i) else {
                            break;
                        };
                        i = after_val;
                        match field.as_str() {
                            "k" => k = Some(val),
                            "kind" => kind = Some(val),
                            "v" => v = Some(val),
                            _ => {}
                        }
                        continue;
                    }
                }
                i += 1;
            }
            if let (Some(key), Some(kind_s), Some(raw_v)) = (k, kind, v)
                && let Some(parsed) = KvpValue::from_storage(&kind_s, &raw_v)
                && map.len() < MAX_CLIENT_KVP_KEYS_PER_RESOURCE
            {
                map.insert(key, parsed);
            }
        }
        i += 1;
    }
    map
}

/// Returns `true` when `callback` is one of the core F06 scoreboard block NUI callbacks.
#[inline]
pub(crate) fn is_player_block_nui_callback(callback: &str) -> bool {
    matches!(
        callback,
        "blocks:toggleVoice" | "blocks:toggleText" | "blocks:toggleBoth" | "blocks:unblock"
    )
}

/// Parses a non-zero `playerId` / `player_id` integer (or numeric string) from a bounded NUI
/// callback JSON payload such as `{"playerId":7}`.
pub(crate) fn parse_nui_player_id(payload_json: &str) -> Option<PlayerId> {
    if payload_json.len() > 2048 {
        return None;
    }
    for key in ["\"playerId\"", "\"player_id\""] {
        let Some(key_pos) = payload_json.find(key) else {
            continue;
        };
        let rest = &payload_json[key_pos + key.len()..];
        let colon = rest.find(':')?;
        let after = rest[colon + 1..].trim_start();
        let digits_src = after.strip_prefix('"').unwrap_or(after);
        let digits: String = digits_src
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if digits.is_empty() {
            return None;
        }
        let raw = digits.parse::<u16>().ok()?;
        let pid = PlayerId(raw);
        return pid.is_valid().then_some(pid);
    }
    None
}

#[cfg(test)]
mod asset_port_tests {
    use super::*;

    #[test]
    fn the_advertised_resource_port_replaces_the_guess() {
        let server: SocketAddr = "10.0.0.5:30120".parse().unwrap();
        assert_eq!(
            advertised_asset_http_addr(server, Some(&BagValue::Int(8080))),
            Some("10.0.0.5:8080".parse().unwrap())
        );
        // No resource HTTP server, a missing bag or junk: keep the default (UDP port + 2).
        assert_eq!(advertised_asset_http_addr(server, Some(&BagValue::Int(0))), None);
        assert_eq!(advertised_asset_http_addr(server, Some(&BagValue::Int(70_000))), None);
        assert_eq!(advertised_asset_http_addr(server, None), None);
        assert_eq!(
            advertised_asset_http_addr(server, Some(&BagValue::Str("8080".into()))),
            None
        );
    }
}

#[cfg(test)]
mod proximity_chat_tests {
    use super::*;

    #[test]
    fn legacy_proximity_handler_keeps_history_without_extra_hud_or_nui_alerts() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources");
        let mut manager = ClientResourceManager::new();
        manager
            .load_verified_bundle(
                ResourceBundle::load_from_dir(&root.join("americasm-lib")).unwrap(),
            )
            .unwrap();
        // Exercise the seven-argument receiver shipped in 1.5.1. Observe the
        // NUI bridge independently of whether a WebView is attached.
        let temp = std::env::temp_dir().join(format!(
            "am_legacy_chat_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&temp).unwrap();
        std::fs::write(
            temp.join("resource.toml"),
            r#"
[resource]
api_version = 2
name = "americasm-chat"
version = "2.0.0"
dependencies = ["americasm-lib"]
[imports]
shared = ["@americasm-lib/init.lua"]
[scripts]
client = ["main.lua"]
"#,
        )
        .unwrap();
        std::fs::write(
            temp.join("main.lua"),
            r#"
local n = 0
RegisterNetEvent("cta:chat:proximity", function(sender, kind, text, x, y, z, radius)
    n = n + 1
    lib.notify({description=text, type="info"})
    lib.notify({description="other", type="info"})
    ShowNotification("history " .. n)
end)
AddEventHandler("americasm:lib:nui:send", function(action, data)
    if action == "notify" then ShowNotification("web " .. data.description) end
end)
"#,
        )
        .unwrap();
        manager
            .load_verified_bundle(ResourceBundle::load_from_dir(&temp).unwrap())
            .unwrap();
        let _ = manager.drain_flush();
        let mut results = Vec::new();
        for (i, line) in [
            "* waves".into(),
            "* waves".into(),
            format!("* {} end", "界".repeat(89)),
        ]
        .into_iter()
        .enumerate()
        {
            let payload = encode_script_args(&[
                ScriptValue::Int(7),
                ScriptValue::Str("me".into()),
                ScriptValue::Str(line.clone()),
                ScriptValue::Float(0.0),
                ScriptValue::Float(0.0),
                ScriptValue::Float(0.0),
                ScriptValue::Float(25.0),
            ])
            .unwrap();
            let out =
                manager.dispatch_server_net_event(PlayerId::SERVER, "cta:chat:proximity", &payload);
            assert_eq!(out.proximity_chat, Some(line));
            results.push((i, out.notifications));
        }
        std::fs::remove_dir_all(&temp).unwrap();
        for (i, notices) in results {
            assert_eq!(
                notices,
                [
                    HudNotice::text("other"),
                    HudNotice::text(&format!("history {}", i + 1)),
                    HudNotice::text("web other"),
                ]
            );
        }
    }

    fn load_temp_client_resource(
        manager: &mut ClientResourceManager,
        name: &str,
        lua: &str,
    ) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("amtest-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("resource.toml"),
            format!(
                "[resource]\napi_version = 2\nname = \"{name}\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"main.lua\"]\n"
            ),
        )
        .unwrap();
        std::fs::write(dir.join("main.lua"), lua).unwrap();
        manager
            .load_verified_bundle(ResourceBundle::load_from_dir(&dir).unwrap())
            .unwrap();
        dir
    }

    #[test]
    fn local_events_raised_by_local_event_handlers_are_delivered() {
        let mut manager = ClientResourceManager::new();
        let a = load_temp_client_resource(
            &mut manager,
            "evchain-a",
            r#"
AddEventHandler("t:first", function() TriggerEvent("t:second") end)
AddEventHandler("t:third", function() ShowNotification("third") end)
"#,
        );
        let b = load_temp_client_resource(
            &mut manager,
            "evchain-b",
            r#"
AddEventHandler("t:second", function() ShowNotification("second"); TriggerEvent("t:third") end)
"#,
        );
        let _ = manager.drain_flush();
        let out = manager.dispatch_local_event("t:first", Vec::new());
        std::fs::remove_dir_all(&a).unwrap();
        std::fs::remove_dir_all(&b).unwrap();
        assert_eq!(
            out.notifications,
            [HudNotice::text("second"), HudNotice::text("third")]
        );
    }

    #[test]
    fn a_local_event_loop_stops_after_the_last_round() {
        let mut manager = ClientResourceManager::new();
        let dir = load_temp_client_resource(
            &mut manager,
            "evloop",
            r#"
local n = 0
AddEventHandler("t:loop", function() n = n + 1; ShowNotification("n" .. n); TriggerEvent("t:loop") end)
"#,
        );
        let _ = manager.drain_flush();
        let out = manager.dispatch_local_event("t:loop", Vec::new());
        std::fs::remove_dir_all(&dir).unwrap();
        // The first run plus one per round, then the loop is cut.
        assert_eq!(out.notifications.len(), MAX_LOCAL_EVENT_ROUNDS + 1);
    }

    #[test]
    fn native_proximity_keeps_the_whole_line_without_a_second_short_toast() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources");
        let mut manager = ClientResourceManager::new();
        for name in ["americasm-lib", "americasm-chat"] {
            manager
                .load_verified_bundle(ResourceBundle::load_from_dir(&root.join(name)).unwrap())
                .unwrap();
        }
        let _ = manager.drain_flush();
        let body = format!("{}{}!", "Å".repeat(76), "W".repeat(99));
        assert_eq!(body.len() + "/me ".len(), americasm_proto::MAX_STRING_LEN);
        for (kind, line) in [
            ("me", format!("* Linn Åström {body}")),
            ("do", format!("** {body} (( Linn Åström ))")),
        ] {
            assert!(line.len() > americasm_scripting::MAX_HUD_TEXT_BYTES);
            let payload = encode_script_args(&[
                ScriptValue::Int(7),
                ScriptValue::Str(kind.into()),
                ScriptValue::Str(line.clone()),
                ScriptValue::Float(0.0),
                ScriptValue::Float(0.0),
                ScriptValue::Float(0.0),
                ScriptValue::Float(25.0),
            ])
            .unwrap();
            let event = "cta:chat:proximity";
            let out = manager.dispatch_server_net_event(PlayerId::SERVER, event, &payload);
            assert_eq!(
                out.proximity_chat,
                Some(line),
                "toasts={:?}",
                out.notifications
            );
            assert!(out.notifications.is_empty());
            assert!(
                manager
                    .dispatch_server_net_event(PlayerId(7), event, &payload)
                    .proximity_chat
                    .is_none()
            );
            let mut loading = ClientResourceManager::new();
            assert_eq!(
                loading
                    .dispatch_server_net_event(PlayerId::SERVER, event, &payload)
                    .proximity_chat,
                out.proximity_chat
            );
        }
        let payload = encode_script_args(&[ScriptValue::Str("invalid appearance".into())]).unwrap();
        let warning = manager.dispatch_server_net_event(
            PlayerId::SERVER,
            "cta:chat:appearanceRejected",
            &payload,
        );
        assert!(warning.proximity_chat.is_none());
        assert_eq!(
            warning.notifications,
            [HudNotice::text("[RP-LOCK] invalid appearance")]
        );
        // Old clients invoke this Lua bundle without a native-render flag.
        // Leave the original alert in place for them.
        let old = manager.dispatch_local_event(
            "cta:chat:proximity",
            vec![
                ScriptValue::Int(7),
                ScriptValue::Str("me".into()),
                ScriptValue::Str("* legacy".into()),
                ScriptValue::Float(0.0),
                ScriptValue::Float(0.0),
                ScriptValue::Float(0.0),
                ScriptValue::Float(25.0),
            ],
        );
        assert_eq!(old.notifications, [HudNotice::text("* legacy")]);
    }
}

#[cfg(test)]
mod nui_attach_tests {
    use super::*;

    #[test]
    fn hiding_a_frame_hands_script_and_surface_focus_back_together() {
        let mut mgr = ClientResourceManager::new();
        for name in ["selector", "welcome"] {
            mgr.nui
                .mount_frame(
                    name,
                    &format!("https://americasm-nui.local/{name}/ui/index.html"),
                    NuiLayer::Modal,
                )
                .unwrap();
            mgr.host.set_nui_focus(name, true, true).unwrap();
        }
        mgr.drain_flush();
        assert!(mgr.sync_streamer_nui_visibility_with(true, |r| r == "welcome"));
        assert_eq!(mgr.nui.focus_owner(), Some("selector"));
        assert_eq!(mgr.host.nui_focus_owner().as_deref(), Some("selector"));
        mgr.host.set_nui_focus("selector", false, false).unwrap();
        mgr.drain_flush();
        assert_eq!(mgr.nui.focus_owner(), None);
        assert_eq!(mgr.host.nui_focus_owner(), None);
    }

    #[test]
    fn hiding_a_waiting_frame_removes_its_script_lease_too() {
        let mut mgr = ClientResourceManager::new();
        for name in ["selector", "welcome"] {
            mgr.nui
                .mount_frame(
                    name,
                    &format!("https://americasm-nui.local/{name}/ui/index.html"),
                    NuiLayer::Modal,
                )
                .unwrap();
            mgr.host.set_nui_focus(name, true, true).unwrap();
        }
        mgr.drain_flush();
        assert!(mgr.sync_streamer_nui_visibility_with(true, |r| r == "selector"));
        assert_eq!(mgr.nui.focus_owner(), Some("welcome"));
        mgr.host.set_nui_focus("welcome", false, false).unwrap();
        mgr.drain_flush();
        assert_eq!(mgr.nui.focus_owner(), None);
        assert_eq!(mgr.host.nui_focus_owner(), None);
    }

    #[test]
    fn emergency_focus_lockout_drops_rejected_script_claims() {
        let mut mgr = ClientResourceManager::new();
        mgr.host.set_nui_focus("selector", true, true).unwrap();
        mgr.host.set_nui_focus("welcome", true, true).unwrap();
        mgr.drain_flush();
        mgr.emergency_release_nui_focus();
        mgr.host.set_nui_focus("welcome", true, true).unwrap();
        mgr.drain_flush();
        assert_eq!(mgr.nui.focus_owner(), None);
        assert_eq!(mgr.host.nui_focus_owner(), None);

        // Model an expired lockout without making this test sleep for ten seconds.
        mgr.nui.user_emergency_release_focus_at(
            Instant::now() - americasm_nui::EMERGENCY_FOCUS_LOCKOUT,
        );
        mgr.host.set_nui_focus("welcome", true, true).unwrap();
        mgr.drain_flush();
        assert_eq!(mgr.nui.focus_owner(), Some("welcome"));
        assert_eq!(mgr.host.nui_focus_owner().as_deref(), Some("welcome"));
    }

    #[test]
    fn headless_welcome_keeps_the_request_but_never_captures_input() {
        let mut mgr = ClientResourceManager::new();
        mgr.host
            .set_nui_focus("americasm-welcome", true, true)
            .unwrap();
        let flush = mgr.drain_flush();
        assert_eq!(mgr.nui.focus_owner(), Some("americasm-welcome"));
        assert!(
            mgr.nui.focus().has_focus,
            "a later live attachment needs the pending request"
        );
        assert_eq!(
            flush.nui_focus,
            Some(NuiFocusState::default()),
            "an invisible page cannot accept clicks or keys"
        );
        assert!(mgr.drain_flush().nui_focus.is_none());
        mgr.host
            .set_nui_focus("americasm-welcome", false, false)
            .unwrap();
        assert_eq!(mgr.drain_flush().nui_focus, Some(NuiFocusState::default()));
        assert!(!mgr.nui.focus().has_focus);
    }

    #[test]
    fn a_failed_nui_attach_is_not_reported_as_attached_and_backs_off() {
        let mut mgr = ClientResourceManager::new();
        // The isolation guard rejects the singleplayer data folder before any WebView2 work.
        let sp_dir = PathBuf::from(r"K:\Larp Game\data\nui-cache");
        assert!(!mgr.attach_nui_hwnd(0x1234, sp_dir.clone()));
        // Before the fix the second call found the window cached and answered "attached".
        assert!(!mgr.attach_nui_hwnd(0x1234, sp_dir.clone()));
        let (hwnd, dir, retry_at, failures) = mgr.nui_attach_retry.clone().unwrap();
        assert_eq!((hwnd, dir.as_path(), failures), (0x1234, sp_dir.as_path(), 1));
        assert!(retry_at > Instant::now());
        assert_eq!(mgr.nui_attached_hwnd, 0);
        // Backoff doubles per failure and stops at a minute.
        let now = Instant::now();
        for _ in 0..10 {
            mgr.note_nui_attach_failure(0x1234, sp_dir.clone(), now);
        }
        let (_, _, retry_at, failures) = mgr.nui_attach_retry.clone().unwrap();
        assert_eq!(failures, 11);
        assert_eq!(retry_at - now, Duration::from_secs(60));
    }
}

#[cfg(test)]
mod kvp_tests {
    use super::*;

    #[test]
    fn client_json_kvp_persists_isolates_and_rejects_sp_data() {
        let tmp =
            std::env::temp_dir().join(format!("americasm_client_kvp_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let kvp_dir = tmp.join("data-mp").join("kvp");

        {
            let store = ClientJsonKvpStore::new(kvp_dir.clone());
            store
                .set_kvp(
                    "hud_res",
                    "theme",
                    KvpValue::String("dark\n\"pro\"".to_owned()),
                )
                .unwrap();
            store
                .set_kvp("hud_res", "scale_int", KvpValue::Int(125))
                .unwrap();
            store
                .set_kvp("hud_res", "alpha", KvpValue::Float(0.85))
                .unwrap();
            store
                .set_kvp("other_res", "theme", KvpValue::String("light".to_owned()))
                .unwrap();

            // Resource A vs Resource B isolation
            assert_eq!(
                store.get_kvp("hud_res", "theme").unwrap(),
                Some(KvpValue::String("dark\n\"pro\"".to_owned()))
            );
            assert_eq!(
                store.get_kvp("other_res", "theme").unwrap(),
                Some(KvpValue::String("light".to_owned()))
            );
            assert_eq!(store.get_kvp("other_res", "scale_int").unwrap(), None);
        }

        // Re-open from disk to verify persistence across restarts
        {
            let reopened = ClientJsonKvpStore::new(kvp_dir.clone());
            assert_eq!(
                reopened.get_kvp("hud_res", "theme").unwrap(),
                Some(KvpValue::String("dark\n\"pro\"".to_owned()))
            );
            assert_eq!(
                reopened.get_kvp("hud_res", "scale_int").unwrap(),
                Some(KvpValue::Int(125))
            );
            assert_eq!(
                reopened.get_kvp("hud_res", "alpha").unwrap(),
                Some(KvpValue::Float(0.85))
            );
            assert_eq!(
                reopened.list_kvp_keys("hud_res", "s").unwrap(),
                vec!["scale_int".to_owned()]
            );
            assert!(reopened.delete_kvp("hud_res", "scale_int").unwrap());
            assert_eq!(reopened.get_kvp("hud_res", "scale_int").unwrap(), None);
        }

        // SP `data\` path MUST be rejected by guard_mp_write_path!
        let sp_bad_dir = tmp.join("Larp Game").join("data").join("kvp");
        let bad_store = ClientJsonKvpStore::new(sp_bad_dir);
        let err = bad_store
            .set_kvp("hud_res", "x", KvpValue::Int(1))
            .unwrap_err();
        assert!(matches!(err, ScriptError::PermissionDenied(_)));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sync_rejects_stream_asset_failing_content_validation() {
        let root = std::env::temp_dir().join(format!(
            "am_sync_validator_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let cache_dir = root.join("resource-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        // PE executable smuggled under a texture name.
        let mut bytes = b"MZ".to_vec();
        bytes.resize(256, 0);
        let hash = blake3::hash(&bytes);
        ResourceCacheStore::open(&cache_dir, vfs_budget_bytes(ServerProfile::default()))
            .unwrap()
            .put_verified(&hash.to_hex(), &bytes)
            .unwrap();

        let mut files = BTreeMap::new();
        files.insert(
            "stream/evil.dds".to_owned(),
            (*hash.as_bytes(), bytes.len() as u64),
        );
        let mut auth = AuthenticatedManifestMap::new();
        auth.insert("evilres".to_owned(), files);

        let res = run_sync_job(
            "127.0.0.1:1".parse().unwrap(),
            cache_dir,
            ServerProfile::default(),
            1,
            auth,
            Vec::new(),
        );
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(res.cached_hits, 1, "errors: {:?}", res.errors);
        assert!(
            res.bundles.is_empty(),
            "invalid stream asset must fail the resource"
        );
        assert!(
            res.errors
                .iter()
                .any(|e| e.contains("stream/evil.dds rejected")),
            "errors: {:?}",
            res.errors
        );
    }
}

#[cfg(test)]
mod audit_sync_tests {
    use super::*;

    fn unique_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "am_audit_sync_{label}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ))
    }

    // Use the real cache, job and VM paths. Hold the worker channels so the two
    // restarts always arrive before the first result can be applied.
    fn overlapping_reloads(stop_all: bool) -> Vec<String> {
        let root = unique_dir("reload");
        let cache_dir = root.join("resource-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let mut manager = ClientResourceManager::new();
        manager.cache_dir = cache_dir.clone();
        manager.asset_http_addr = Some("127.0.0.1:1".parse().unwrap());
        let (jobs, queued) = mpsc::channel();
        let (results, done) = mpsc::channel();
        manager.sync_job_tx = Some(jobs);
        manager.sync_rx = Some(done);

        let lua = b"RegisterCommand(GetCurrentResourceName(), function() end, false)";
        let hash = blake3::hash(lua);
        ResourceCacheStore::open(&cache_dir, vfs_budget_bytes(ServerProfile::default()))
            .unwrap()
            .put_verified(&hash.to_hex(), lua)
            .unwrap();
        let files = BTreeMap::from([(
            "client.lua".to_owned(),
            (*hash.as_bytes(), lua.len() as u64),
        )]);
        let auth = BTreeMap::from([("one".to_owned(), files.clone()), ("two".to_owned(), files)]);
        for name in auth.keys() {
            assert!(manager.handle_resource_hot_reload(name, &auth));
        }
        let job = queued.try_iter().last().unwrap();
        let batch = run_sync_job(
            job.asset_addr,
            job.cache_dir,
            job.profile,
            job.generation,
            job.auth_manifests,
            job.keep_hashes,
        );
        assert!(batch.errors.is_empty(), "{:?}", batch.errors);
        if stop_all {
            for name in auth.keys() {
                assert!(manager.handle_resource_stopped(name));
            }
        }
        results.send(batch).unwrap();
        manager.poll_and_tick(
            Instant::now(),
            BTreeMap::new(),
            &StateBagStore::default(),
            &[],
            None,
        );
        let names = manager.active_bundles.keys().cloned().collect();
        drop(manager);
        std::fs::remove_dir_all(root).unwrap();
        names
    }

    #[test]
    fn overlapping_reloads_keep_both_resources_running() {
        assert_eq!(overlapping_reloads(false), ["one", "two"]);
    }

    #[test]
    fn overlapping_reloads_cannot_restart_a_stopped_resource() {
        assert!(overlapping_reloads(true).is_empty());
    }

    #[test]
    fn sync_reports_resources_and_files_over_the_client_limit() {
        let root = unique_dir("limits");
        let cache_dir = root.join("resource-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();

        let mut too_many_resources = AuthenticatedManifestMap::new();
        for i in 0..=MAX_SYNC_RESOURCES {
            let mut files = BTreeMap::new();
            files.insert("client.lua".to_owned(), ([0u8; 32], 1u64));
            too_many_resources.insert(format!("res{i}"), files);
        }
        let res = run_sync_job(
            "127.0.0.1:1".parse().unwrap(),
            cache_dir.clone(),
            ServerProfile::default(),
            1,
            too_many_resources,
            Vec::new(),
        );
        assert!(res.bundles.is_empty());
        assert!(
            res.errors.iter().any(|e| e.contains("too many resources")),
            "errors: {:?}",
            res.errors
        );

        let mut files = BTreeMap::new();
        for i in 0..=MAX_FILES_PER_RESOURCE {
            files.insert(format!("f{i}.lua"), ([0u8; 32], 1u64));
        }
        let mut too_many_files = AuthenticatedManifestMap::new();
        too_many_files.insert("bigres".to_owned(), files);
        let res = run_sync_job(
            "127.0.0.1:1".parse().unwrap(),
            cache_dir,
            ServerProfile::default(),
            2,
            too_many_files,
            Vec::new(),
        );
        let _ = std::fs::remove_dir_all(&root);
        assert!(res.bundles.is_empty());
        assert!(
            res.errors
                .iter()
                .any(|e| e.contains("bigres: too many files")),
            "errors: {:?}",
            res.errors
        );
    }

    #[test]
    fn sync_job_keeps_files_of_active_bundles() {
        let dir = unique_dir("keep_hashes");
        std::fs::create_dir_all(dir.join("client")).unwrap();
        let manifest = "[resource]\nname = \"keep-test\"\nversion = \"1.0.0\"\n\n[scripts]\nclient = [\"client/main.lua\"]\n";
        std::fs::write(dir.join("resource.toml"), manifest).unwrap();
        std::fs::write(dir.join("client/main.lua"), "print('keep')\n").unwrap();
        let bundle = ResourceBundle::load_from_dir(&dir).unwrap();
        let hashes = bundle_file_hashes([&bundle]);
        let _ = std::fs::remove_dir_all(&dir);
        // The client downloads the resource's own manifest too (for its NUI page, script order
        // and capabilities), so it is kept alongside the script.
        assert_eq!(
            hashes,
            vec![
                blake3::hash(b"print('keep')\n").to_hex().to_string(),
                blake3::hash(manifest.as_bytes()).to_hex().to_string(),
            ]
        );
    }

    #[test]
    fn stream_asset_is_stored_in_resource_cache_and_mounts() {
        let root = unique_dir("stream_mount");
        let cache_dir = root.join("resource-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let bytes = vec![0x11u8; 512];
        let hash = blake3::hash(&bytes);
        ResourceCacheStore::open(&cache_dir, vfs_budget_bytes(ServerProfile::default()))
            .unwrap()
            .put_verified(&hash.to_hex(), &bytes)
            .unwrap();
        let mut files = BTreeMap::new();
        files.insert(
            "stream/car.yft".to_owned(),
            (*hash.as_bytes(), bytes.len() as u64),
        );
        let mut auth = AuthenticatedManifestMap::new();
        auth.insert("carres".to_owned(), files);

        let res = run_sync_job(
            "127.0.0.1:1".parse().unwrap(),
            cache_dir.clone(),
            ServerProfile::default(),
            1,
            auth,
            Vec::new(),
        );
        assert_eq!(res.bundles.len(), 1, "errors: {:?}", res.errors);
        let file = &res.bundles[0].files["stream/car.yft"];
        let mut cache =
            ResourceCacheStore::open(&cache_dir, vfs_budget_bytes(ServerProfile::default()))
                .unwrap();
        let mount = MountTable::new();
        let mounted = mount.mount_file_pinned(
            "carres",
            &file.rel_path,
            &file.blake3_hex,
            file.size_bytes,
            file.disk_path.clone(),
            &mut cache,
        );
        let pinned = cache.is_pinned(&file.blake3_hex);
        drop(cache);
        let _ = std::fs::remove_dir_all(&root);
        assert!(mounted.is_ok(), "mount failed: {:?}", mounted.err());
        assert!(pinned);
    }
}

#[cfg(test)]
mod throttle_retry_tests {
    use super::*;

    #[test]
    fn throttled_asset_fetches_are_retried_then_given_up() {
        let mut calls = 0;
        let mut waited = Vec::new();
        let got = fetch_with_throttle_retry(
            || {
                calls += 1;
                Ok(if calls < 3 {
                    (429, Vec::new())
                } else {
                    (200, b"ok".to_vec())
                })
            },
            |d| waited.push(d.as_millis()),
        );
        assert_eq!(got.unwrap(), (200, b"ok".to_vec()));
        assert_eq!(waited, vec![250, 500]);

        let mut calls = 0;
        let got = fetch_with_throttle_retry(
            || {
                calls += 1;
                Ok((429, Vec::new()))
            },
            |_| {},
        );
        assert_eq!(got.unwrap().0, 429);
        assert_eq!(calls, THROTTLE_RETRY_DELAYS_MS.len() + 1);

        let mut calls = 0;
        let got = fetch_with_throttle_retry(
            || {
                calls += 1;
                Ok((404, Vec::new()))
            },
            |_| panic!("no wait for a final answer"),
        );
        assert_eq!((got.unwrap().0, calls), (404, 1));
    }

    /// #160: a dropped or timed-out connection gets two more tries before the file counts as
    /// failed, and an error that is no hiccup is final at once.
    #[test]
    fn failed_asset_connections_are_retried_then_given_up() {
        let mut calls = 0;
        let mut waited = Vec::new();
        let got = fetch_with_throttle_retry(
            || {
                calls += 1;
                if calls < 3 {
                    Err(io::Error::new(io::ErrorKind::ConnectionReset, "reset"))
                } else {
                    Ok((200, b"ok".to_vec()))
                }
            },
            |d| waited.push(d.as_millis()),
        );
        assert_eq!(got.unwrap(), (200, b"ok".to_vec()));
        assert_eq!(waited, vec![500, 1500]);

        let mut calls = 0;
        let got = fetch_with_throttle_retry(
            || {
                calls += 1;
                Err(io::Error::new(io::ErrorKind::TimedOut, "slow"))
            },
            |_| {},
        );
        assert_eq!(got.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(calls, IO_RETRY_DELAYS_MS.len() + 1);

        let mut calls = 0;
        let got = fetch_with_throttle_retry(
            || {
                calls += 1;
                Err(io::Error::new(io::ErrorKind::InvalidData, "too large"))
            },
            |_| panic!("no wait for a final error"),
        );
        assert!(got.is_err());
        assert_eq!(calls, 1);
    }

    #[test]
    fn sync_qa_02_client_runtime_prunes_deleted_bags_and_hits_cache_across_ticks() {
        let mut mgr = ClientResourceManager::new();
        let mut bags = StateBagStore::new();
        bags.apply_authoritative(
            BagTarget::Global,
            "world:weather",
            BagValue::Str("SUNNY".to_owned()),
            true,
        );
        bags.apply_authoritative(
            BagTarget::Player(PlayerId(7)),
            "player:job",
            BagValue::Str("ems".to_owned()),
            true,
        );
        let players = BTreeMap::from([(PlayerId(7), [10.0, 20.0, 30.0])]);

        // Tick 1 populates host + Lua bag cache once.
        mgr.sync_host_snapshot(players.clone(), &bags, &[], None);
        let _ = mgr.runtime.tick(50, &mgr.host);
        assert_eq!(mgr.runtime.bag_cache_rebuild_count(), 1);
        assert_eq!(mgr.runtime.bag_cache_target_count(), 2);

        // Repeated unchanged ticks hit the epoch cache (0 additional rebuilds).
        for _ in 0..8 {
            mgr.sync_host_snapshot(players.clone(), &bags, &[], None);
            let _ = mgr.runtime.tick(50, &mgr.host);
        }
        assert_eq!(mgr.runtime.bag_cache_rebuild_count(), 1);

        // Deleting the player bag prunes the target from the client Lua cache cleanly.
        bags.apply_authoritative(BagTarget::Player(PlayerId(7)), "player:job", BagValue::Null, true);
        mgr.sync_host_snapshot(players, &bags, &[], None);
        let _ = mgr.runtime.tick(50, &mgr.host);
        assert_eq!(mgr.runtime.bag_cache_rebuild_count(), 2);
        assert_eq!(mgr.runtime.bag_cache_target_count(), 1);
    }

    #[test]
    fn unload_all_clears_control_state_and_block_masks() {
        let mut mgr = ClientResourceManager::new();
        let mut frame = americasm_script_lua::controls::ControlFrame::default();
        frame.set_key(0x51); // Q
        mgr.feed_control_frame(&frame);
        let _ = mgr.runtime.tick(50, &mgr.host);
        // Simulate a published script block on Q (0x51), then disconnect (`unload_all`).
        let mut masks = americasm_script_lua::controls::BlockMasks::default();
        masks.vks[0x51 / 64] |= 1 << (0x51 % 64);
        crate::script_controls::publish_blocks(&masks);
        mgr.unload_all();
        assert!(mgr.control_block_masks(Instant::now()).is_empty());
    }

    #[test]
    fn script_prints_errors_and_stops_reach_the_flush() {
        let root = std::env::temp_dir().join(format!("am_script_log_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("resource.toml"),
            "[resource]\napi_version = 2\nname = \"logdemo\"\nversion = \"1.0.0\"\n\n[scripts]\nclient = [\"main.lua\"]\n",
        )
        .unwrap();
        let script = r#"
print("hello", 7)
AddEventHandler("t:fail", function() error("boom") end)
AddEventHandler("t:spin", function() while true do end end)
"#;
        let mut mgr = ClientResourceManager::new();
        std::fs::write(root.join("main.lua"), script).unwrap();
        mgr.load_verified_bundle(ResourceBundle::load_from_dir(&root).unwrap())
            .unwrap();
        let flush = mgr.dispatch_local_event("t:fail", Vec::new());
        let texts: Vec<&str> = flush.logs.iter().map(|(_, t)| t.as_str()).collect();
        assert!(texts.contains(&"hello\t7"), "{texts:?}");
        assert!(
            texts.iter().any(|t| t.starts_with("ERROR: ") && t.contains("boom")),
            "{texts:?}"
        );
        let mut texts = Vec::new();
        for _ in 0..16 {
            let flush = mgr.dispatch_local_event("t:spin", Vec::new());
            texts.extend(flush.logs.into_iter().map(|(_, t)| t));
        }
        assert_eq!(
            texts.iter().filter(|t| t.starts_with("STOPPED: ")).count(),
            1,
            "{texts:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Counts how often a `Wait(0)` loop runs during one second of 60 fps frames.
    fn wait0_loops_per_second(bags: &StateBagStore) -> usize {
        let root = std::env::temp_dir().join(format!(
            "am_frame_tick_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("resource.toml"),
            "[resource]\napi_version = 2\nname = \"frametick\"\nversion = \"1.0.0\"\n\n[scripts]\nclient = [\"main.lua\"]\n",
        )
        .unwrap();
        std::fs::write(
            root.join("main.lua"),
            "local n = 0\nCreateThread(function() while true do n = n + 1; Wait(0) end end)\nCreateThread(function() Wait(1000); print('loops', n) end)\n",
        )
        .unwrap();
        let mut mgr = ClientResourceManager::new();
        mgr.load_verified_bundle(ResourceBundle::load_from_dir(&root).unwrap())
            .unwrap();
        let t0 = Instant::now();
        let mut logs = Vec::new();
        for frame in 0..=64u64 {
            let now = t0 + Duration::from_micros(frame * 16_667);
            let flush = mgr.poll_and_tick(now, BTreeMap::new(), bags, &[], None);
            logs.extend(flush.logs.into_iter().map(|(_, t)| t));
        }
        let _ = std::fs::remove_dir_all(root);
        logs.iter()
            .find_map(|t| t.strip_prefix("loops\t"))
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no loop count in {logs:?}"))
    }

    #[test]
    fn wait_zero_runs_every_frame_and_the_server_can_pick_20_hz() {
        let every_frame = wait0_loops_per_second(&StateBagStore::new());
        assert!((58..=62).contains(&every_frame), "{every_frame} loops at 60 fps");

        let mut bags = StateBagStore::new();
        bags.apply_authoritative(
            BagTarget::Global,
            CLIENT_SCRIPT_RATE_BAG,
            BagValue::Str("20".to_owned()),
            true,
        );
        let legacy = wait0_loops_per_second(&bags);
        assert!((19..=21).contains(&legacy), "{legacy} loops at 20 Hz");
    }

    #[test]
    fn script_clock_keeps_sub_millisecond_time() {
        let mut carry = 0;
        let total: u32 = (0..60)
            .map(|_| script_dt_ms(Duration::from_micros(16_667), &mut carry))
            .sum();
        assert_eq!(total, 1000);
        assert_eq!(
            CLIENT_SCRIPT_RATE_BAG,
            format!("{CONVAR_STATE_BAG_PREFIX}client_script_rate")
        );
        assert_eq!(ClientScriptRate::parse(Some(" 20Hz ")), ClientScriptRate::Legacy20Hz);
        assert_eq!(ClientScriptRate::parse(Some("frame")), ClientScriptRate::EveryFrame);
        assert_eq!(ClientScriptRate::parse(None), ClientScriptRate::EveryFrame);
    }
}

#[cfg(test)]
mod script_problem_tests {
    use super::*;

    #[test]
    fn lua_errors_and_watchdog_stops_reach_the_console_lines() {
        let temp = std::env::temp_dir().join(format!(
            "am_script_problems_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&temp).unwrap();
        std::fs::write(
            temp.join("resource.toml"),
            "[resource]\napi_version = 2\nname = \"broken\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"main.lua\"]\n",
        )
        .unwrap();
        std::fs::write(
            temp.join("main.lua"),
            r#"
RegisterCommand("boom", function() error("kaboom") end, false)
RegisterCommand("spin", function() CreateThread(function() while true do end end) end, false)
"#,
        )
        .unwrap();
        let mut manager = ClientResourceManager::new();
        manager
            .load_verified_bundle(ResourceBundle::load_from_dir(&temp).unwrap())
            .unwrap();
        std::fs::remove_dir_all(&temp).unwrap();
        let _ = manager.drain_flush();

        let (handled, flush) = manager.dispatch_chat_command(PlayerId(1), "boom", &[], "boom");
        assert!(handled);
        assert!(
            flush.logs.iter().any(|(res, line)| res == "broken"
                && line.contains("ERROR:")
                && line.contains("kaboom")),
            "{:?}",
            flush.logs
        );

        let _ = manager.dispatch_chat_command(PlayerId(1), "spin", &[], "spin");
        let flush = manager.poll_and_tick(
            Instant::now(),
            BTreeMap::new(),
            &StateBagStore::new(),
            &[],
            None,
        );
        assert!(
            flush
                .logs
                .iter()
                .any(|(res, line)| res == "broken"
                    && line.contains("STOPPED:")
                    && line.contains("ran too long")),
            "{:?}",
            flush.logs
        );
        // Reported once.
        let flush = manager.drain_flush();
        assert!(!flush.logs.iter().any(|(_, l)| l.contains("STOPPED:")));
    }
}

/// Whether a downloaded `[stream]` file belongs in the engine's virtual file table. Only files
/// under `stream/` with a game asset type go there; anything else a resource streams, such as
/// the `.ogg` / `.wav` files `PlayPlayerSound` and the music `PlayAudioStream` read straight
/// from the download cache, stays a plain downloaded file instead of being refused as an unsafe
/// mount.
fn is_vfs_stream_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    if !lower.starts_with("stream/") {
        return false;
    }
    let is_sound = [".ogg", ".wav", ".mp3", ".m4a", ".aac"]
        .iter()
        .any(|ext| lower.ends_with(ext));
    !is_sound || americasm_vfs::AssetCategory::classify_path(rel_path).is_ok()
}

#[cfg(test)]
mod vfs_stream_path_tests {
    use super::is_vfs_stream_path;

    #[test]
    fn only_game_assets_under_stream_are_mounted() {
        assert!(is_vfs_stream_path("stream/car.zft"));
        assert!(is_vfs_stream_path("stream/audio/horn.ogg"));
        assert!(!is_vfs_stream_path("sounds/ding.wav"));
        assert!(!is_vfs_stream_path("sounds/loop.ogg"));
        assert!(!is_vfs_stream_path("stream/sounds/ding.wav"));
        assert!(!is_vfs_stream_path("stream/music/song.mp3"));
    }
}

#[cfg(test)]
mod weather_name_tests {
    #[test]
    fn the_clock_runs_on_at_the_servers_rate_unless_frozen() {
        use std::time::Duration;
        let env = americasm_scripting::WorldEnvView {
            hour: 23,
            minute: 59,
            second: 0,
            weather: "CLEAR".to_owned(),
            frozen: false,
        };
        let at = |ms: u64| {
            let v = super::clock_after(&env, Duration::from_millis(ms));
            (v.hour, v.minute, v.second)
        };
        assert_eq!(at(0), (23, 59, 0));
        assert_eq!(at(1000), (23, 59, 30));
        assert_eq!(at(2000), (0, 0, 0), "midnight wraps to hour 0");
        assert_eq!(at(2_000 * 61), (1, 0, 0), "61 game minutes later");
        let frozen = americasm_scripting::WorldEnvView {
            frozen: true,
            ..env.clone()
        };
        assert_eq!(
            super::clock_after(&frozen, Duration::from_secs(600)),
            frozen
        );
    }

    #[test]
    fn the_servers_weather_hash_names_its_preset() {
        assert_eq!(
            super::weather_preset_name(crate::metaped_wardrobe::joaat("rain")),
            "RAIN"
        );
        assert_eq!(
            super::weather_preset_name(crate::metaped_wardrobe::joaat("extrasunny")),
            "EXTRASUNNY"
        );
        assert_eq!(super::weather_preset_name(0x1234_ABCD), "0x1234ABCD");
    }
}

#[cfg(test)]
mod script_vehicle_tests {
    use super::*;
    use americasm_proto::player_flags;

    fn rider(veh: u32, seat: i8, pos: [f32; 3]) -> PlayerState {
        PlayerState {
            flags: player_flags::IN_VEHICLE,
            veh_net_id: NetEntityId(veh),
            veh_model: 0xAB,
            veh_pos: pos,
            veh_heading: 1.0,
            seat_idx: seat,
            ..PlayerState::default()
        }
    }

    #[test]
    fn world_vehicles_come_first_and_drivers_place_their_own() {
        let parked = VehicleState {
            net_id: NetEntityId(5),
            model: 0x55,
            pos: [1.0, 2.0, 3.0],
            vel: [3.0, 4.0, 0.0],
            ..VehicleState::default()
        };
        let driven = VehicleState {
            model: 0x77,
            pos: [100.0, 0.0, 0.0],
            seat_occupants: vec![(0, PlayerId(9)), (1, PlayerId(8))],
            ..VehicleState::default()
        };
        let world = [(NetEntityId(5), parked), (NetEntityId(7), driven)];
        let me = rider(7, 0, [101.0, 0.0, 0.0]);
        let unknown = rider(12, 1, [50.0, 0.0, 0.0]);
        let on_foot = PlayerState::default();
        let v = script_vehicles(
            &world,
            [(PlayerId(9), &me), (PlayerId(3), &unknown), (PlayerId(4), &on_foot)],
        );
        assert_eq!(v.iter().map(|v| v.net_id).collect::<Vec<_>>(), [5, 7, 12]);
        // A parked car: the server's place, speed from its own velocity, nobody in it.
        assert_eq!((v[0].model, v[0].pos, v[0].speed), (0x55, [1.0, 2.0, 3.0], 5.0));
        assert!(v[0].occupants.is_empty());
        // The local driver's report places the car; the server's passenger stays.
        assert_eq!(v[1].pos, [101.0, 0.0, 0.0]);
        let mut seats = v[1].occupants.clone();
        seats.sort();
        assert_eq!(seats, [(0, PlayerId(9)), (1, PlayerId(8))]);
        // A car the server has not sent yet comes from its passenger's report.
        assert_eq!((v[2].model, v[2].occupants.as_slice()), (0xAB, &[(1, PlayerId(3))][..]));
    }

    #[test]
    fn p1_6_streamer_mode_hides_sensitive_and_cross_resource_dui_frames() {
        let mut mgr = ClientResourceManager::new();
        // 1. Safe resource owns a DUI showing its own safe page -> stays visible.
        for cmd in mgr.duis.apply(
            "safe_hud",
            americasm_scripting::DuiOp::Create {
                id: 1,
                url: "https://americasm-nui.local/safe_hud/sign.html".to_owned(),
                w: 512,
                h: 256,
            },
        ) {
            mgr.nui.send_dui_cmd(cmd);
        }
        // 2. Sensitive resource owns a DUI -> hidden when Streamer Mode is on.
        for cmd in mgr.duis.apply(
            "bank_phone",
            americasm_scripting::DuiOp::Create {
                id: 2,
                url: "https://americasm-nui.local/bank_phone/pin.html".to_owned(),
                w: 512,
                h: 256,
            },
        ) {
            mgr.nui.send_dui_cmd(cmd);
        }
        // 3. Safe resource creates a DUI pointing at a Sensitive resource's page -> ALSO hidden!
        for cmd in mgr.duis.apply(
            "safe_hud",
            americasm_scripting::DuiOp::Create {
                id: 3,
                url: "https://americasm-nui.local/bank_phone/leak.html".to_owned(),
                w: 512,
                h: 256,
            },
        ) {
            mgr.nui.send_dui_cmd(cmd);
        }

        let changed = mgr.sync_streamer_nui_visibility_with(true, |res| res == "bank_phone");
        assert!(changed);
        assert!(mgr.is_nui_audio_muted());
        assert!(!mgr.is_nui_dui_hidden(1), "safe DUI must remain visible");
        assert!(mgr.is_nui_dui_hidden(2), "sensitive-owned DUI must be hidden");
        assert!(
            mgr.is_nui_dui_hidden(3),
            "safe-owned DUI targeting sensitive URL must be hidden"
        );

        // Turning Streamer Mode off restores visibility and unmutes audio.
        let restored = mgr.sync_streamer_nui_visibility_with(false, |_| false);
        assert!(restored);
        assert!(!mgr.is_nui_audio_muted());
        assert!(!mgr.is_nui_dui_hidden(1));
        assert!(!mgr.is_nui_dui_hidden(2));
        assert!(!mgr.is_nui_dui_hidden(3));
    }

    #[test]
    fn p2_2_unload_all_and_none_world_env_clear_stale_clock_and_weather() {
        let mut mgr = ClientResourceManager::new();
        mgr.host
            .set_world_env_snapshot(americasm_scripting::WorldEnvView {
                hour: 22,
                minute: 30,
                second: 0,
                weather: "RAIN".to_owned(),
                frozen: true,
            });
        assert!(americasm_scripting::ScriptHostApi::world_env(&mgr.host).is_some());

        // Disconnect / unload_all clears stale Server A world_env immediately.
        mgr.unload_all();
        assert!(
            americasm_scripting::ScriptHostApi::world_env(&mgr.host).is_none(),
            "unload_all must clear stale world_env snapshot"
        );

        // Re-populate and sync with `world_env: None` (Server B without server_controls_time_weather).
        mgr.host
            .set_world_env_snapshot(americasm_scripting::WorldEnvView {
                hour: 14,
                minute: 0,
                second: 0,
                weather: "CLEAR".to_owned(),
                frozen: false,
            });
        let lp = LocalPlayerNativeState {
            world_env: None,
            ..LocalPlayerNativeState::default()
        };
        mgr.sync_host_snapshot(BTreeMap::new(), &StateBagStore::new(), &[], Some(&lp));
        assert!(
            americasm_scripting::ScriptHostApi::world_env(&mgr.host).is_none(),
            "sync_host_snapshot with world_env=None must clear stale world_env"
        );
    }

    #[test]
    fn local_snapshot_uses_the_local_id_not_the_lowest_player_id() {
        // A remote player with a lower id than ours: scripts must still see us as local
        // (GetVehiclePedIsIn was 0 for the second player in a car).
        let mgr = ClientResourceManager::new();
        let mut players = BTreeMap::new();
        players.insert(PlayerId(1), [0.0; 3]);
        players.insert(PlayerId(2), [5.0; 3]);
        let lp = LocalPlayerNativeState {
            player_id: Some(PlayerId(2)),
            ..LocalPlayerNativeState::default()
        };
        mgr.sync_host_snapshot(players, &StateBagStore::new(), &[], Some(&lp));
        let snap = americasm_scripting::ScriptHostApi::local_player_snapshot(&mgr.host).unwrap();
        assert_eq!(snap.player_id, PlayerId(2));
    }
}

#[cfg(test)]
mod prefetch_tests {
    use super::*;
    use std::net::TcpListener;

    /// #141: a server may send up to `MAX_TOTAL_SYNC_BYTES`, and players join several servers.
    /// A cache smaller than that drops its own files during a download, so every join starts
    /// the download again.
    #[test]
    fn the_cache_keeps_several_full_server_downloads() {
        for profile in [ServerProfile::Standard, ServerProfile::High] {
            assert!(
                resource_cache_budget(profile) >= 4 * MAX_TOTAL_SYNC_BYTES,
                "{profile:?}: {} bytes",
                resource_cache_budget(profile)
            );
        }
    }

    /// #141: joining again downloads nothing that is already in the cache.
    #[test]
    fn a_second_join_downloads_nothing() {
        let (auth, served) = manifest(12);
        let (addr, hits) = serve_assets(served, Duration::ZERO);
        let root = unique_dir("rejoin");
        let cache_dir = root.join("resource-cache");
        let first = run_sync_job(
            addr,
            cache_dir.clone(),
            ServerProfile::default(),
            1,
            auth.clone(),
            Vec::new(),
        );
        let after_first = hits.load(Ordering::Relaxed);
        let second = run_sync_job(addr, cache_dir, ServerProfile::default(), 2, auth, Vec::new());
        let after_second = hits.load(Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(&root);
        assert!(first.errors.is_empty(), "{:?}", first.errors);
        assert_eq!(after_first, 12);
        assert!(second.errors.is_empty(), "{:?}", second.errors);
        assert_eq!(after_second, after_first, "the second join asked the server again");
        assert_eq!(second.cached_hits, 12);
        assert_eq!(second.downloaded_files, 0);
    }

    /// The same key in every test of this binary: tests run at once and share it.
    const TEST_INSTALL_KEY: [u8; 32] = [0x5A; 32];

    fn files_in(dir: &Path) -> Vec<Vec<u8>> {
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.path().is_file())
                    .filter_map(|e| std::fs::read(e.path()).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Scripts and page files land scrambled in the private cache, stream assets and audio plain
    /// in the shared one, and a second join still downloads nothing.
    #[test]
    fn scripts_and_pages_are_cached_scrambled_and_assets_plain() {
        private_cache::set_install_key(TEST_INSTALL_KEY);
        let bodies: [(&str, &[u8]); 4] = [
            ("client/secret.lua", b"local token = 'only-in-memory'\nprint(token)\n"),
            ("html/index.html", b"<html><body>only-in-memory page</body></html>"),
            ("ui/beep.mp3", b"ID3 plain page audio bytes"),
            ("stream/car.yft", b"plain stream asset bytes"),
        ];
        let mut files = BTreeMap::new();
        let mut served = HashMap::new();
        for (path, body) in bodies {
            let hash = blake3::hash(body);
            files.insert(path.to_owned(), (*hash.as_bytes(), body.len() as u64));
            served.insert(hash.to_hex().to_string(), body.to_vec());
        }
        let auth = BTreeMap::from([("res".to_owned(), files)]);
        let (addr, hits) = serve_assets(served, Duration::ZERO);
        let root = unique_dir("private");
        let cache_dir = root.join("resource-cache");
        let first = run_sync_job(
            addr,
            cache_dir.clone(),
            ServerProfile::default(),
            1,
            auth.clone(),
            Vec::new(),
        );
        let shared = files_in(&cache_dir);
        let private = files_in(&private_cache_dir(&cache_dir));
        let script_back = first
            .bundles
            .first()
            .and_then(|bundle| bundle.files.get("client/secret.lua"))
            .and_then(|f| private_cache::read(&f.disk_path).ok())
            .unwrap_or_default();
        let second = run_sync_job(addr, cache_dir, ServerProfile::default(), 2, auth, Vec::new());
        let requests = hits.load(Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(&root);

        assert!(first.errors.is_empty(), "{:?}", first.errors);
        assert_eq!(private.len(), 2, "the script and the page");
        for file in &private {
            assert!(private_cache::is_scrambled(file));
            assert!(
                !file.windows(14).any(|w| w == b"only-in-memory"),
                "a private file is readable on disk"
            );
        }
        assert_eq!(shared.len(), 2, "the audio and the stream asset");
        for file in &shared {
            assert!(!private_cache::is_scrambled(file), "a file opened by path is scrambled");
        }
        // Loaded resources still see the original bytes.
        assert_eq!(script_back, bodies[0].1, "the script reads back unchanged");
        assert!(second.errors.is_empty(), "{:?}", second.errors);
        assert_eq!(second.downloaded_files, 0);
        assert_eq!(second.cached_hits, 4);
        assert_eq!(requests, 4, "the second join asked the server again");
    }

    /// A script an older version left plain in the shared cache moves to the private cache,
    /// scrambled, without a download, and the plain copy is gone.
    #[test]
    fn a_plain_script_from_an_older_cache_moves_to_the_private_cache() {
        private_cache::set_install_key(TEST_INSTALL_KEY);
        let (auth, served) = manifest(3);
        let (addr, hits) = serve_assets(served.clone(), Duration::ZERO);
        let root = unique_dir("migrate");
        let cache_dir = root.join("resource-cache");
        {
            let mut old = ResourceCacheStore::open(&cache_dir, RESOURCE_CACHE_DISK_BYTES).unwrap();
            for (hex, body) in &served {
                old.put_verified(hex, body).unwrap();
            }
        }
        let res = run_sync_job(addr, cache_dir.clone(), ServerProfile::default(), 1, auth, Vec::new());
        let shared = files_in(&cache_dir);
        let private = files_in(&private_cache_dir(&cache_dir));
        let _ = std::fs::remove_dir_all(&root);
        assert!(res.errors.is_empty(), "{:?}", res.errors);
        assert_eq!(hits.load(Ordering::Relaxed), 0, "nothing is downloaded again");
        assert_eq!(res.cached_hits, 3);
        assert!(shared.is_empty(), "plain copies stay behind");
        assert_eq!(private.len(), 3);
        assert!(private.iter().all(|f| private_cache::is_scrambled(f)));
    }

    fn unique_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "am_prefetch_{label}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ))
    }

    /// Serves `/asset/<hex>` from `files`, one request per connection, each answer `delay` late
    /// (the round trip to a remote server). Returns the address and the number of requests seen.
    fn serve_assets(
        files: HashMap<String, Vec<u8>>,
        delay: Duration,
    ) -> (SocketAddr, Arc<AtomicU64>) {
        let (addr, hits, _peak) = serve_assets_gated(files, delay, None);
        (addr, hits)
    }

    /// What [`serve_assets_gated`] measures about the requests in flight at once.
    struct Overlap {
        /// Most requests the server has held open at the same moment.
        peak: AtomicU64,
    }

    /// Like [`serve_assets`], and also records the most requests held open at once. With
    /// `rendezvous = Some((n, give_up))` the server holds each request until `n` are open
    /// together (then answers all of them, and every later request at once), or until `give_up`
    /// has passed since the first one arrived. A client that really fetches `n` files in parallel
    /// therefore reaches `peak == n` however slow or stalled the machine is, with no timing
    /// involved; a serial client cannot, and only costs one `give_up`.
    fn serve_assets_gated(
        files: HashMap<String, Vec<u8>>,
        delay: Duration,
        rendezvous: Option<(u64, Duration)>,
    ) -> (SocketAddr, Arc<AtomicU64>, Arc<Overlap>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicU64::new(0));
        let overlap = Arc::new(Overlap {
            peak: AtomicU64::new(0),
        });
        let open = Arc::new(AtomicU64::new(0));
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let files = Arc::new(files);
        let seen = hits.clone();
        let tracked = overlap.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (files, seen) = (files.clone(), seen.clone());
                let (open, released, tracked) = (open.clone(), released.clone(), tracked.clone());
                thread::spawn(move || {
                    let mut req = [0u8; 1024];
                    let n = stream.read(&mut req).unwrap_or(0);
                    let line = String::from_utf8_lossy(&req[..n]);
                    let path = line.split_whitespace().nth(1).unwrap_or("");
                    seen.fetch_add(1, Ordering::Relaxed);
                    let now_open = open.fetch_add(1, Ordering::SeqCst) + 1;
                    tracked.peak.fetch_max(now_open, Ordering::SeqCst);
                    if let Some((want, give_up)) = rendezvous {
                        let deadline = Instant::now() + give_up;
                        while !released.load(Ordering::SeqCst) {
                            if open.load(Ordering::SeqCst) >= want {
                                released.store(true, Ordering::SeqCst);
                            } else if Instant::now() >= deadline {
                                break;
                            } else {
                                thread::sleep(Duration::from_millis(1));
                            }
                        }
                    }
                    thread::sleep(delay);
                    let hex = path.strip_prefix("/asset/").unwrap_or("");
                    let resp = match files.get(hex) {
                        Some(body) => {
                            let mut r = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            )
                            .into_bytes();
                            r.extend_from_slice(body);
                            r
                        }
                        None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
                    };
                    let _ = stream.write_all(&resp);
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        (addr, hits, overlap)
    }

    fn manifest(count: usize) -> (AuthenticatedManifestMap, HashMap<String, Vec<u8>>) {
        let mut served = HashMap::new();
        let mut files = BTreeMap::new();
        for i in 0..count {
            let body = format!("-- file {i}\nprint({i})\n").into_bytes();
            let hash = blake3::hash(&body);
            files.insert(
                format!("client/f{i}.lua"),
                (*hash.as_bytes(), body.len() as u64),
            );
            served.insert(hash.to_hex().to_string(), body);
        }
        (BTreeMap::from([("res".to_owned(), files)]), served)
    }

    /// The prefetch fetches [`PREFETCH_WORKERS`] files at once. The server holds every request
    /// until that many are open together, so the test passes only if the client really opened
    /// them in parallel, and it does so on a loaded or stalled machine too: it measures how many
    /// requests overlapped, never how long anything took. A serial client leaves the peak at 1.
    #[test]
    fn prefetch_stores_every_missing_file_in_parallel() {
        let (auth, served) = manifest(16);
        // A hang guard, not a speed bound: a parallel client is released as soon as its
        // workers have all connected, however long that takes within this window.
        let give_up = Duration::from_secs(5);
        let (addr, hits, overlap) = serve_assets_gated(
            served,
            Duration::ZERO,
            Some((PREFETCH_WORKERS as u64, give_up)),
        );
        let root = unique_dir("parallel");
        let mut cache =
            ResourceCacheStore::open(root.join("c"), vfs_budget_bytes(ServerProfile::default()))
                .unwrap();
        let mut priv_cache =
            ResourceCacheStore::open(root.join("p"), vfs_budget_bytes(ServerProfile::default()))
                .unwrap();
        let stored = prefetch_missing_assets(addr, &auth, &mut cache, &mut priv_cache);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(stored, 16);
        assert_eq!(hits.load(Ordering::Relaxed), 16);
        let peak = overlap.peak.load(Ordering::SeqCst);
        assert!(
            peak >= PREFETCH_WORKERS as u64,
            "at most {peak} downloads were open at once, expected {PREFETCH_WORKERS}"
        );
        assert!(missing_assets(&auth, &cache, &priv_cache).is_empty());
    }

    #[test]
    fn prefetch_rejects_bytes_that_do_not_match_the_manifest() {
        let (auth, mut served) = manifest(3);
        for body in served.values_mut() {
            body[0] = b'X';
        }
        let (addr, _) = serve_assets(served, Duration::ZERO);
        let root = unique_dir("tampered");
        let mut cache =
            ResourceCacheStore::open(root.join("c"), vfs_budget_bytes(ServerProfile::default()))
                .unwrap();
        let mut priv_cache =
            ResourceCacheStore::open(root.join("p"), vfs_budget_bytes(ServerProfile::default()))
                .unwrap();
        let stored = prefetch_missing_assets(addr, &auth, &mut cache, &mut priv_cache);
        let left = missing_assets(&auth, &cache, &priv_cache).len();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(stored, 0);
        assert_eq!(left, 3);
    }

    #[test]
    fn prefetch_skips_cached_files_and_stops_when_the_server_is_down() {
        let (auth, served) = manifest(8);
        let root = unique_dir("down");
        let mut cache =
            ResourceCacheStore::open(root.join("c"), vfs_budget_bytes(ServerProfile::default()))
                .unwrap();
        let mut priv_cache =
            ResourceCacheStore::open(root.join("p"), vfs_budget_bytes(ServerProfile::default()))
                .unwrap();
        let (hex, body) = served.iter().next().unwrap();
        cache.put_verified(hex, body).unwrap();
        assert_eq!(missing_assets(&auth, &cache, &priv_cache).len(), 7);
        // A server that hangs up on every connection: each worker's first file that fails all
        // its retries ends the prefetch, so the 7 missing files cost at most one file's
        // attempts per worker. Counting
        // attempts instead of timing a refused connection keeps this independent of how long
        // the OS takes to refuse one (about 2 s on Windows).
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicU64::new(0));
        let seen = attempts.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                seen.fetch_add(1, Ordering::Relaxed);
                drop(stream);
            }
        });
        let stored = prefetch_missing_assets(addr, &auth, &mut cache, &mut priv_cache);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(stored, 0);
        let attempts = attempts.load(Ordering::Relaxed);
        assert!(
            attempts <= (PREFETCH_WORKERS * (IO_RETRY_DELAYS_MS.len() + 1)) as u64,
            "{attempts} attempts after the server failed"
        );
    }
}

#[cfg(test)]
mod loadscreen_tests {
    use super::*;
    use crate::loadscreen::{LINGER, Stage};

    fn write_resource(root: &Path, name: &str, manual: bool) -> ResourceBundle {
        let dir = root.join(name);
        std::fs::create_dir_all(dir.join("ui")).unwrap();
        std::fs::write(
            dir.join("resource.toml"),
            format!(
                "[resource]\napi_version = 2\nname = \"{name}\"\nversion = \"1.0.0\"\n[capabilities]\nnui = true\n[scripts]\nclient = [\"client.lua\"]\n[nui]\npage = \"ui/menu.html\"\nloadscreen = \"ui/load.html\"\nloadscreen_manual_shutdown = {manual}\nfiles = [\"ui/menu.html\", \"ui/load.html\"]\n"
            ),
        )
        .unwrap();
        std::fs::write(dir.join("ui/menu.html"), "<html>menu</html>").unwrap();
        std::fs::write(dir.join("ui/load.html"), "<html>loading</html>").unwrap();
        std::fs::write(
            dir.join("client.lua"),
            "SendLoadingScreenMessage({ tip = 'Press F8 for the console' })\nShutdownLoadingScreenNui()\n",
        )
        .unwrap();
        ResourceBundle::load_from_dir(&dir).unwrap()
    }

    fn frame(mgr: &ClientResourceManager, name: &str) -> Option<americasm_nui::MountedNuiFrame> {
        mgr.nui().mounted_frames().into_iter().find(|f| f.resource == name)
    }

    #[test]
    fn a_downloaded_loading_page_shows_before_the_script_tick_starts() {
        let root = std::env::temp_dir().join(format!(
            "am_loadscreen_early_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let cache_dir = root.join("resource-cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let mut mgr = ClientResourceManager::new();
        mgr.cache_dir = cache_dir.clone();
        mgr.asset_http_addr = Some("127.0.0.1:1".parse().unwrap());
        let (jobs, queued) = mpsc::channel();
        let (results, done) = mpsc::channel();
        mgr.sync_job_tx = Some(jobs);
        mgr.sync_rx = Some(done);

        let files: [(&str, &[u8]); 4] = [
            (
                "resource.toml",
                b"[resource]\napi_version = 2\nname = \"early-load\"\nversion = \"1.0.0\"\n[capabilities]\nnui = true\n[scripts]\nclient = [\"client.lua\"]\n[nui]\npage = \"ui/menu.html\"\nloadscreen = \"ui/load.html\"\nfiles = [\"ui/menu.html\", \"ui/load.html\"]\n",
            ),
            ("client.lua", b"-- nothing"),
            ("ui/menu.html", b"<html>menu</html>"),
            ("ui/load.html", b"<html>loading</html>"),
        ];
        let mut store =
            ResourceCacheStore::open(&cache_dir, vfs_budget_bytes(ServerProfile::default()))
                .unwrap();
        let mut manifest = BTreeMap::new();
        for (rel, bytes) in files {
            let hash = blake3::hash(bytes);
            store.put_verified(&hash.to_hex(), bytes).unwrap();
            manifest.insert(rel.to_owned(), (*hash.as_bytes(), bytes.len() as u64));
        }
        let auth = BTreeMap::from([("early-load".to_owned(), manifest)]);
        assert!(mgr.handle_resource_hot_reload("early-load", &auth));
        let job = queued.try_iter().last().unwrap();
        let batch = run_sync_job(
            job.asset_addr,
            job.cache_dir,
            job.profile,
            job.generation,
            job.auth_manifests,
            job.keep_hashes,
        );
        assert!(batch.errors.is_empty(), "{:?}", batch.errors);
        results.send(batch).unwrap();

        // The transport poll receives the batch while the world loads: the page shows, and
        // nothing of the resource runs yet.
        mgr.receive_sync_batch();
        let f = frame(&mgr, "early-load").expect("loading page mounted before the script tick");
        assert_eq!(f.layer, NuiLayer::Loading);
        assert!(f.url.ends_with("/early-load/ui/load.html"), "{}", f.url);
        assert!(mgr.active_bundles.is_empty());
        // Still syncing until the script tick loads the batch: the join must not read the
        // received batch as a failed download and fetch it again.
        assert!(mgr.is_syncing());
        assert!(mgr.tick_loading_screen(Stage::World, false, Instant::now()));

        // The first script tick loads the resource; its loading page stays up and its own page
        // waits for it to close.
        mgr.poll_and_tick(Instant::now(), BTreeMap::new(), &StateBagStore::new(), &[], None);
        assert!(mgr.active_bundles.contains_key("early-load"));
        assert!(!mgr.is_syncing());
        let f = frame(&mgr, "early-load").unwrap();
        assert!(f.url.ends_with("/early-load/ui/load.html"), "{}", f.url);
        let after = mgr.loadscreen.as_ref().and_then(|ls| ls.page_after.clone());
        assert!(after.is_some_and(|(url, _)| url.ends_with("/early-load/ui/menu.html")));
        drop(mgr);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn server_loading_page_covers_the_world_then_gives_way_to_the_resources_page() {
        let root = std::env::temp_dir().join(format!(
            "am_loadscreen_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let mut mgr = ClientResourceManager::new();
        mgr.load_verified_bundle(write_resource(&root, "my-load", true))
            .unwrap();
        let f = frame(&mgr, "my-load").expect("loading page mounted");
        assert_eq!(f.layer, NuiLayer::Loading);
        assert!(f.url.ends_with("/my-load/ui/load.html"), "{}", f.url);

        // A second resource with a loading page keeps its normal page: the first one shows.
        mgr.load_verified_bundle(write_resource(&root, "other-load", false))
            .unwrap();
        assert!(frame(&mgr, "other-load").unwrap().url.ends_with("ui/menu.html"));

        // The script's message reaches the loading page; its shutdown waits for the world.
        let t0 = Instant::now();
        let _ = mgr.poll_and_tick(t0, BTreeMap::new(), &StateBagStore::new(), &[], None);
        assert!(mgr.tick_loading_screen(Stage::World, false, t0));
        let sent = mgr.nui_mut().drain_outbound_resource_messages();
        let to_page: Vec<&str> = sent
            .iter()
            .filter(|(res, _)| res == "my-load")
            .map(|(_, json)| json.as_str())
            .collect();
        assert!(to_page.iter().any(|j| j.contains("Press F8")), "{sent:?}");
        assert!(
            to_page.iter().any(|j| j.contains("\"stage\":\"world\"")),
            "{sent:?}"
        );
        assert!(to_page.iter().any(|j| j.contains("loadProgress")), "{sent:?}");

        // In the world: a short fade, then the resource's own page replaces the loading page.
        assert!(mgr.tick_loading_screen(Stage::Spawn, true, t0 + Duration::from_secs(5)));
        assert!(!mgr.tick_loading_screen(
            Stage::Spawn,
            true,
            t0 + Duration::from_secs(5) + LINGER
        ));
        let f = frame(&mgr, "my-load").expect("own page mounted");
        assert_eq!(f.layer, NuiLayer::Modal);
        assert!(f.url.ends_with("/my-load/ui/menu.html"), "{}", f.url);

        // The session's loading page is over: restarting the resource does not bring it back.
        mgr.unload_resource("my-load");
        mgr.load_verified_bundle(write_resource(&root, "my-load", true))
            .unwrap();
        assert_eq!(frame(&mgr, "my-load").unwrap().layer, NuiLayer::Modal);
        assert!(!mgr.tick_loading_screen(Stage::World, false, t0));

        // A new session (after a disconnect) shows it again.
        mgr.unload_all();
        mgr.load_verified_bundle(write_resource(&root, "my-load", true))
            .unwrap();
        assert_eq!(frame(&mgr, "my-load").unwrap().layer, NuiLayer::Loading);
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Writes one in-game page (NUI) error to `americasm.log` as `[nui_js_error]`. At most 20 lines a
/// minute so a page stuck in an error loop can't flood the log.
fn log_nui_js_error(resource: &str, payload_json: &str) {
    use std::sync::Mutex;
    static WINDOW: Mutex<(Option<Instant>, u32)> = Mutex::new((None, 0));
    if let Ok(mut w) = WINDOW.lock() {
        let now = Instant::now();
        if w.0.is_none_or(|t| now.duration_since(t) >= std::time::Duration::from_secs(60)) {
            *w = (Some(now), 0);
        }
        if w.1 >= 20 {
            return;
        }
        w.1 += 1;
    }
    let text: String = payload_json
        .chars()
        .filter(|c| !c.is_control())
        .take(2000)
        .collect();
    crate::diag_log::log("nui_js_error", &format!("[{resource}] {text}"));
}
