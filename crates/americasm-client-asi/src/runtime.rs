//! Self-contained multiplayer runtime core for `americasm.asi`.
//!
//! Uses ONLY `americasm_aob`, `americasm_hook`, and `americasm_proto` (zero dependency on `larp-hle` or
//! `larp-loader`). Installs AOB-resolved `CTheScripts::UpdateAll` + `scrThread::CreateThread`
//! hooks, streams local player state over LMP2 encrypted UDP, sweeps story blips on
//! `g_BlipPool`, and unhooks cleanly on `DLL_PROCESS_DETACH`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

mod state_send;

use americasm_hook::{CallSiteHook, EntryDetour, HookRegs, ffi_guard};
use americasm_nui::NuiBackendMode;
use americasm_proto::client::LifeEvent;
use americasm_proto::spawn_control::{PLAYER_READY_EVENT, SpawnGuard};
use americasm_proto::combat_sync::{EVENT_REMOTE_SHOT, EVENT_VITALS, RemoteShot, Vitals};
use americasm_proto::{
    AnimSync, BagTarget, BagValue, CharacterAppearance, CharacterCreateRequest, ClientEvent,
    ClientTransport, ConnectionStatus, EVENT_WEAPON_DROP_REMOVE, EVENT_WEAPON_DROP_REQUEST,
    EVENT_WEAPON_DROP_SPAWN, EVENT_WEAPON_DROP_SYNC, EVENT_WEAPON_PICKUP_REQUEST, ForceTeleport,
    KnownServersStore, Lmp3Capabilities, MpConfig, NetEntityId, PlayerDied, PlayerId, PlayerState,
    ProtocolNegotiation, ServerRespawn, VehicleState, VoiceRange, WeaponDrop, WeaponDropRemove,
    WeaponDropSyncChunk, WeaponFireEvent, WorldSyncEvent, angular_velocity_between,
    decode_capability_tlv, negotiate_capabilities, normalize_server_endpoint, player_flags,
    quat_from_rotation_columns, vehicle_flags,
};
use americasm_scripting::{ClientWorldOp, ScriptValue, decode_script_args};
use americasm_voice::{
    AudioBackendMode, CabinAcousticState, CameraListenerPose, LiveAudioConfig, LiveAudioEngine,
};

use crate::boot_spawn::{
    DEFAULT_SAVEFREE_SPAWN_POS, EngineBootOps, JustNoScriptHooks, SaveFreeBootMachine,
};
use crate::client_resources::{
    ClientResourceManager, ClientScriptFlush, EVENT_RESOURCE_HOT_RELOAD, EVENT_RESOURCE_STOPPED,
    LocalPlayerNativeState, parse_resource_event_name,
};
use crate::discovery::{
    DiscoveredTitle, DiscoverySource, ResolvedCombatVehicleSync, ResolvedExtendedSync,
    default_masterlist_url, is_readable_range, is_writable_range,
};
use crate::host_abi::{ValidatedHostAbi, ValidatedHostAbiV2, is_host_ui_active};
use crate::isolation::{is_mp_enabled, resolve_config_path, resolve_identity_key_path_for};
use crate::keybinds::KeybindRegistry;
use crate::netdump::{ClientNetdumpRecorder, NetdumpDirection};
use crate::overlay_ui::{
    CameraProjectionSnapshot, CreatorAppearanceDraft, DEFAULT_RP_PED_MODEL, InWorldHudSnapshot,
    LoadingScreenTheme, LoadingStage, NametagRender, OverlayCommand, ResmonEntryRender,
    WorldMarkerRender, WorldTextRender,
};
use crate::pause_ui::{PauseUiHooks, pause_ui_hooks_enabled};
use crate::stability_hooks::StabilityHooks;
use crate::story_purge::StoryPurgeHooks;
use crate::world_sync::{
    ENTITY_HANDLE_OFF, ENTITY_TYPE_OFF, ENTITY_TYPE_VEHICLE, PED_COMP_PHYSICS_SLOT,
    PED_PHYSICS_VEL_OFF, ParsedAppearance, StandaloneWorldSync, build_vehicle_seat_occupants,
    compute_local_player_flags, detect_seat_with_driver, engine_equip_ped_weapon,
    engine_is_ped_dead_or_fatal, engine_is_ped_dead_or_fatal_with_ecs, engine_read_ped_health,
    engine_read_ped_weapon_hash, engine_remove_native_blip, engine_set_ped_downed,
    engine_set_ped_health, is_valid_world_pos, normalize_weapon_hash, read_vehicle_steer_angle,
};

/// Failed tries to put the local player's full health back to 100, per ped. A fix that holds
/// costs none: the engine's stat callback can undo it later, and it is put back again then.
const HEALTH_MAX_FIX_TRIES: u8 = 3;
/// How long the game's own death plays on the body before it is brought back on the spot and
/// held downed. Every respawn revived an engine-dead body 3 s in without a crash; a server
/// without the downed state respawns at 3 s, before this.
const ENGINE_DEATH_SETTLE: Duration = Duration::from_millis(3500);
/// Revives of one downed spell after engine deaths: a body the game keeps killing is left to it.
const ENGINE_DEATH_MAX_REVIVES: u8 = 3;
/// How long a downed body the game itself brought back must stay alive before it is held down
/// again (1.2.0: after the engine's own revive the player walked and shot while still downed).
const ENGINE_SELF_REVIVE_CONFIRM: Duration = Duration::from_millis(400);
/// A held-down player moving faster than this on foot is up and walking: the ragdoll did not hold.
const DOWNED_WALK_SPEED: f32 = 1.2;
/// How long that walking may last before the body is frozen where it is instead.
const DOWNED_WALK_GRACE: Duration = Duration::from_millis(1500);
/// How often the downed hold writes its state to the log.
const DOWNED_WATCH_EVERY: Duration = Duration::from_secs(2);

/// Full health on the server's scale (`lag_comp::DEFAULT_MAX_HEALTH`).
const SERVER_FULL_HEALTH: f32 = 100.0;

#[derive(Debug, PartialEq, Eq)]
enum LocalVehicleReport {
    Drive {
        veh_net_id: NetEntityId,
        cur_ptr: usize,
    },
    Park,
    Skip,
}

use crate::world_sync::vehicle_seats::LocalSeatYield;

/// host engine world sector scale (`32.0f` per sector).
const WORLD_SECTOR_SCALE: f32 = 32.0;
/// Emote clip flag: the clip plays on the upper body only.
const EMOTE_UPPER_BODY: u32 = 0x20_0000;
/// A death this soon after a server respawn means the ped never came back (see the tick).
const DEATH_LOOP_WINDOW: Duration = Duration::from_millis(1500);
/// How long after a model swap the new ped's health is put back when it reads dead. Some game
/// characters start at their dead line (health 80, line 80), which read as a death: the server
/// downed the player and the revive that followed crashed the game (2026-12-11 16:05Z, 16:29Z).
const LOCAL_SWAP_HEALTH_WINDOW: Duration = Duration::from_millis(1500);
/// The most the Creator lifts its anchor onto ground found under it after it opened (collision
/// that streamed in late sits a little above where the ped was put).
const CREATOR_ANCHOR_MAX_LIFT: f32 = 1.5;
/// Give up on recreating the ped after this long and let the normal death flow run.
const DEATH_LOOP_FIX_TIMEOUT: Duration = Duration::from_secs(6);

/// Compass N/S/E/W blip hash preserved by the story-blip sweeper.
const BLIP_COMPASS_HASH: u32 = 0xd981_9535;
const BLIP_STRIDE: usize = 0x150;

/// Minimum occupied entries in `PED_POOL` before considering the world loaded (avoids
/// triggering story-block on loading screens per `#77`).
const WORLD_READY_MIN_PEDS: u32 = 4;

/// Continuous in-play settle duration required before enabling story purge, script blocking,
/// and `world_create_player` model swaps (prevents deadlocking native loading-screen fade-out).
/// `camGameplayDirector` u32: milliseconds since the last input (the idle zoom starts past a limit).
const GAMEPLAY_DIR_IDLE_MS_OFF: usize = 0xA7C;
const WORLD_READY_SETTLE: Duration = Duration::from_secs(5);
/// How long after the world is ready (the `world_ready` log line) the story's boot intro may
/// still run. A swap 48 s in left the story alone; one at 1 s made it play the player's death
/// (#162, #189).
const STORY_INTRO_HOLD: Duration = Duration::from_secs(50);

/// Brake input (0-255) from which the driver's brake lights count as on.
const BRAKE_LIGHT_MIN: u8 = 32;

/// How long the question about a server's own game files waits before the join goes on without
/// them (#189).
const STREAM_CONSENT_TIMEOUT: Duration = Duration::from_secs(60);

fn stream_consent_timed_out(asked_since: Option<Instant>, now: Instant) -> bool {
    asked_since.is_some_and(|t| now.saturating_duration_since(t) >= STREAM_CONSENT_TIMEOUT)
}

/// Whether the player's first character swap waits, because the story's boot intro that started
/// at `world_ready_at` may still be running. Only the first swap of the game's run waits: the
/// Creator (its auto-swap and previews) and the death fixes recreate the ped at once.
fn story_intro_holds_swap(
    world_ready_at: Option<Instant>,
    first_swap_done: bool,
    creator_open: bool,
    death_fix_pending: bool,
    now: Instant,
) -> bool {
    !first_swap_done
        && !creator_open
        && !death_fix_pending
        && world_ready_at.is_some_and(|t| now.saturating_duration_since(t) < STORY_INTRO_HOLD)
}

/// How often the ragdoll holding a downed player on the floor is renewed; shorter than
/// [`DOWNED_RAGDOLL_MIN_MS`] so the ragdoll never settles into a get-up.
const DOWNED_RAGDOLL_RENEW: Duration = Duration::from_millis(1500);
/// Minimum duration of each downed ragdoll request.
const DOWNED_RAGDOLL_MIN_MS: i32 = 4000;

/// Default story/mission script program hashes blocked once `world_ready` is true and
/// `switches.disable_story_missions` is enabled.
///
/// NOTE: `0xb5dd_d565` is intentionally excluded because suppressing it on fresh/Prologue saves
/// deadlocks the native loading screen before the 3D world finishes fading in.
pub const STORY_DENY_HASHES: &[u32] = &[
    0xf024_c932,
    0x71bd_9cf7,
    0x2163_727e,
    0xf7ca_b3c1,
    0x72e7_3a29,
    0x41b6_3fe9,
    0x010a_7b89,
    0x074c_5c69,
    0x4f92_9213,
    0xc665_60e7,
];

/// Story script the main story script ([`crate::boot_spawn::STORY_MAIN_SCRIPT`]) starts over
/// and over while the world loads. `JustNoScript` ends each copy on its first run, and every
/// restart takes the main script's script call stack deeper until the game's own assert stops
/// the game (`title+0x3de5d72`, startup crash N5). Refused at `CreateThread` from boot instead.
pub const STORY_RESTARTED_SCRIPT: u32 = 0xf024_c932;

/// Whether `scrThread::CreateThread` refuses `prog_hash`. `block_story` is the story mission
/// switch (on once the world is ready), `story_script_on` whether the main story script was let
/// in, and `extra` the test list from `AMERICASM_SCRIPT_DENY`.
pub fn refuse_script_thread(
    prog_hash: u32,
    block_story: bool,
    story_script_on: bool,
    extra: &[u32],
) -> bool {
    (story_script_on && prog_hash == STORY_RESTARTED_SCRIPT)
        || (block_story && (STORY_DENY_HASHES.contains(&prog_hash) || extra.contains(&prog_hash)))
}

/// Strips low 4-bit host engine pointer tags (`ptr & !0x0f`).
#[inline]
pub const fn untag_ptr(ptr: u64) -> usize {
    (ptr & !0x0f) as usize
}

/// Fast-path lock-free flag checked by `scrThread::CreateThread` detour.
static BLOCK_STORY_SCRIPTS: AtomicBool = AtomicBool::new(false);

/// How many game script threads were asked for so far, and how many of those were refused.
static SCRIPT_THREADS_ASKED: AtomicU64 = AtomicU64::new(0);
static SCRIPT_THREADS_REFUSED: AtomicU64 = AtomicU64::new(0);
/// The first refused [`STORY_RESTARTED_SCRIPT`] start is logged, so a test run can see the fix.
static STORY_RESTART_REFUSAL_LOGGED: AtomicBool = AtomicBool::new(false);

/// Game script threads asked for so far, and how many of those the story filter refused.
pub fn script_thread_counts() -> (u64, u64) {
    (
        SCRIPT_THREADS_ASKED.load(Ordering::Relaxed),
        SCRIPT_THREADS_REFUSED.load(Ordering::Relaxed),
    )
}

/// Test setting `AMERICASM_SCRIPT_DENY=<hex list>`: more programs the thread filter refuses.
fn extra_denied_scripts() -> &'static [u32] {
    static EXTRA: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    EXTRA.get_or_init(|| {
        let list = crate::boot_spawn::parse_script_hash_list(
            &std::env::var("AMERICASM_SCRIPT_DENY").unwrap_or_default(),
        );
        if !list.is_empty() {
            crate::diag_log::log("story_scripts", &format!("test_deny={list:08x?}"));
        }
        list
    })
}

/// The `scrThread::CreateThread` detour is installed, so [`SCRIPT_THREAD_SEEN`] can be trusted (PR #45).
static SCRIPT_THREAD_HOOKED: AtomicBool = AtomicBool::new(false);
/// The title has started at least one script thread: its script engine is running (PR #45).
static SCRIPT_THREAD_SEEN: AtomicBool = AtomicBool::new(false);

/// Captures `CTheScripts::UpdateAll`'s `cl` argument (`cl != 0` = active/unpaused gameplay tick,
/// `cl == 0` = paused/loading) in the `before` callback so the `after` callback never reads a
/// callee-clobbered volatile `rcx` register!
static ACTIVE_SCRIPT_TICK: AtomicBool = AtomicBool::new(true);

#[allow(dead_code)]
const PROTAGONIST_JASON_HASH: u64 = 0xfbf1_dae4_1545_b75d;
#[allow(dead_code)]
const PROTAGONIST_LUCIA_HASH: u64 = 0x6b13_b6b4_3f95_9856;

/// Lock-free counter bumped by the optional AOB-resolved `weapon_fire_event_site` hook.
static PENDING_LOCAL_SHOTS: AtomicU32 = AtomicU32::new(0);
/// The local player's ped, for the fire hook: the fire call runs for every armed ped and
/// vehicle in the world, and only our own shots count.
static LOCAL_PED_FOR_FIRE: AtomicUsize = AtomicUsize::new(0);
/// The weapon of the last counted local shot (for the clip ammo log).
static LAST_LOCAL_FIRE_WEAPON: AtomicUsize = AtomicUsize::new(0);
/// Fire calls seen by the hook (all peds), and how many fired nothing.
static FIRE_HOOK_CALLS: AtomicU32 = AtomicU32::new(0);
static FIRE_HOOK_DRY: AtomicU32 = AtomicU32::new(0);

thread_local! {
    /// The firer of the fire call now running on this thread (set before the call, read after).
    static FIRE_CALL_FIRER: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// Server script events that arrive in pieces (`event_fragments`), being put back together.
static SCRIPT_EVENT_PIECES: std::sync::LazyLock<
    Mutex<americasm_scripting::event_fragments::Reassembler>,
> = std::sync::LazyLock::new(Mutex::default);

/// Fast-path gate for the Character Creator front-facing studio camera override in `cam_commit_site`.
static CREATOR_CAM_ACTIVE: AtomicBool = AtomicBool::new(false);
static CREATOR_CAM_FRAME: OnceLock<Mutex<Option<[[f32; 4]; 4]>>> = OnceLock::new();
/// QA only: the camera frame's fields after the matrix (`+0x40..+0x100`) as the engine filled
/// them, read in the commit hook while the Creator camera is on.
static CREATOR_CAM_DUMP: Mutex<Option<[u32; 48]>> = Mutex::new(None);
/// Set once the QA folder exists, so the commit hook only copies the dump in QA runs.
static CREATOR_CAM_DEBUG: AtomicBool = AtomicBool::new(false);
/// Focus distance for the Creator camera (`f32` bits): the distance to what it looks at.
static CREATOR_CAM_FOCUS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Camera frame field the depth of field focuses at, in metres. The engine leaves the gameplay
/// camera's value there (about 2.4 m), which blurred the Creator's face close-up at 0.9 m.
/// Found live on 2026-12-11 by writing it while the face zoom was on.
const CAM_FRAME_FOCUS_DISTANCE: usize = 0x74;
/// QA only: `(offset, value)` writes into the camera frame while the Creator camera is on, read
/// from `creator_cam_patch.txt` in the QA folder (lines `0x58=0.5`), to find the focus fields.
static CREATOR_CAM_PATCH: Mutex<Vec<(usize, f32)>> = Mutex::new(Vec::new());

fn set_creator_camera_override(frame: Option<[[f32; 4]; 4]>) {
    if frame.is_none() {
        CREATOR_CAM_FOCUS.store(0, Ordering::Relaxed);
    }
    let cell = CREATOR_CAM_FRAME.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cell.lock() {
        *guard = frame;
    }
    CREATOR_CAM_ACTIVE.store(frame.is_some(), Ordering::Release);
}

fn draft_to_parsed_appearance(d: CreatorAppearanceDraft) -> ParsedAppearance {
    ParsedAppearance {
        ped_model: d.ped_model,
        hair_style: d.hair_style,
        hair_color: d.hair_color,
        beard_style: d.beard_style,
        top_drawable: d.top_drawable,
        top_texture: d.top_texture,
        pants_drawable: d.pants_drawable,
        pants_texture: d.pants_texture,
        shoes_drawable: d.shoes_drawable,
        shoes_texture: d.shoes_texture,
        accessories_drawable: d.accessories_drawable,
        accessories_texture: d.accessories_texture,
        hair_item_hash: d.hair_item_hash,
        hair_color_item_hash: d.hair_color_item_hash,
        beard_item_hash: d.beard_item_hash,
        eyebrows_item_hash: d.eyebrows_item_hash,
        top_item_hash: d.top_item_hash,
        pants_item_hash: d.pants_item_hash,
        shoes_item_hash: d.shoes_item_hash,
        accessory_item_hash: d.accessory_item_hash,
        hat: d.hat,
        glasses: d.glasses,
        hat_item_hash: d.hat_item_hash,
        glasses_item_hash: d.glasses_item_hash,
        undershirt: d.undershirt,
        undershirt_item_hash: d.undershirt_item_hash,
        body_chest: d.body_chest,
        body_belly: d.body_belly,
        body_muscle: d.body_muscle,
        body_hip: d.body_hip,
        body_shoulder: d.body_shoulder,
        outfit: d.outfit,
        settings: d.body_settings(),
    }
}

/// Heading the Character Creator turns the ped (and its camera) to. New characters open the
/// Creator at the default spawn, where the spawn heading (0, facing north) puts the camera
/// behind a palm tree; facing south puts it in the open motel courtyard instead.
pub fn creator_view_heading(pos: [f32; 3], spawn_heading: f32) -> f32 {
    let dx = pos[0] - DEFAULT_SAVEFREE_SPAWN_POS[0];
    let dy = pos[1] - DEFAULT_SAVEFREE_SPAWN_POS[1];
    if dx * dx + dy * dy <= 8.0 * 8.0 {
        std::f32::consts::PI
    } else {
        spawn_heading
    }
}

/// Computes a RAGE9 `camFrame` (`[Right, Forward, Up, Pos(w=0)]`) positioned directly in front
/// of the standing Character Creator ped and offset slightly left in camera space so the character
/// stands cleanly framed on the right two-thirds of the viewport (clear of the left creator panel).
/// Runs the QA wardrobe sweep in the open Creator: starts one when a request file appears in the
/// QA folder, then puts each catalog item on the Creator ped in turn.
fn tick_wardrobe_sweep(
    rt: &mut AsiRuntime,
    title: DiscoveredTitle,
    local_ped: usize,
    ped_model: u64,
) {
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    let Some(dir) = DIR.get_or_init(crate::wardrobe_sweep::qa_dir).as_ref() else {
        return;
    };
    let now = Instant::now();
    if rt.wardrobe_sweep.is_none() {
        if now < rt.wardrobe_sweep_poll {
            return;
        }
        rt.wardrobe_sweep_poll = now + std::time::Duration::from_secs(1);
        let Some(req) = crate::wardrobe_sweep::take_request(dir) else {
            return;
        };
        let mut base = rt.creator_preview_appearance.clone().unwrap_or_default();
        if base.ped_model == 0 {
            base.ped_model = ped_model;
        }
        let mut delay = std::time::Duration::ZERO;
        if let Some(model) = req.model
            && model != base.ped_model
        {
            if crate::metaped_wardrobe::model_gender(model)
                != crate::metaped_wardrobe::model_gender(base.ped_model)
            {
                // The other gender's items would be put on the new body (a male T-shirt on the
                // female body): keep the slot picks and let them resolve for the new gender.
                base.hair_item_hash = 0;
                base.hair_color_item_hash = 0;
                base.beard_item_hash = 0;
                base.eyebrows_item_hash = 0;
                base.top_item_hash = 0;
                base.pants_item_hash = 0;
                base.shoes_item_hash = 0;
                base.accessory_item_hash = 0;
            }
            base.ped_model = model;
            rt.world_sync.queue_local_model_swap(model);
            delay = std::time::Duration::from_secs(5);
        }
        let gender = crate::metaped_wardrobe::model_gender(base.ped_model);
        rt.creator_preview_appearance = Some(base.clone());
        rt.creator_preview_dirty = true;
        rt.wardrobe_sweep_base = base;
        rt.wardrobe_sweep = Some(crate::wardrobe_sweep::WardrobeSweep::start(
            dir, &req, gender, delay,
        ));
    }
    let base = rt.wardrobe_sweep_base.clone();
    let Some(sweep) = rt.wardrobe_sweep.as_mut() else {
        return;
    };
    let action = sweep.tick(&base, || {
        crate::metaped_wardrobe::inspect_worn_components(
            title.base,
            &title.world_3d_sync.metaped_wardrobe,
            local_ped,
        )
    });
    match action {
        crate::wardrobe_sweep::SweepAction::Idle => {}
        crate::wardrobe_sweep::SweepAction::Wear {
            appearance,
            face_zoom,
        } => {
            if std::env::var_os("AMERICASM_WORN_DUMP").is_some() {
                let dump = crate::metaped_wardrobe::dump_worn_entries(
                    title.base,
                    &title.world_3d_sync.metaped_wardrobe,
                    local_ped,
                );
                // One line per piece: a log line holds 512 characters.
                for chunk in dump.split(',').collect::<Vec<_>>().chunks(5) {
                    crate::diag_log::log("wardrobe_worn_entries", &chunk.join(","));
                }
            }
            rt.creator_preview_appearance = Some(appearance);
            rt.creator_preview_dirty = true;
            rt.creator_face_zoom = face_zoom;
        }
        crate::wardrobe_sweep::SweepAction::Finished { .. } => {
            let worn = crate::metaped_wardrobe::inspect_worn_components(
                title.base,
                &title.world_3d_sync.metaped_wardrobe,
                local_ped,
            );
            let list: Vec<String> = worn
                .iter()
                .map(|c| format!("{:08x}:{:08x}", c.category_hash, c.item_hash))
                .collect();
            crate::diag_log::log(
                "wardrobe_sweep_worn",
                &format!("model=0x{ped_model:016x} cat:item={}", list.join(",")),
            );
            rt.creator_preview_appearance = Some(rt.wardrobe_sweep_base.clone());
            rt.creator_preview_dirty = true;
            rt.creator_face_zoom = false;
            rt.wardrobe_sweep = None;
        }
    }
}

/// QA only (with `AMERICASM_QA_CAPTURE_DIR`): tries Creator stage spots. `stage.req` lines:
/// `x y z heading` moves the Creator's ped (and its camera) there; `probe cx cy half step` writes
/// the ground height on a grid around (cx, cy) to `stage_probe.csv` (streamed area only).
fn tick_stage_scout(rt: &mut AsiRuntime, title: DiscoveredTitle) {
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    static POLL: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
    let Some(dir) = DIR.get_or_init(crate::wardrobe_sweep::qa_dir).as_ref() else {
        return;
    };
    let now = Instant::now();
    {
        let Ok(mut poll) = POLL.lock() else {
            return;
        };
        if poll.is_some_and(|t| now < t) {
            return;
        }
        *poll = Some(now + Duration::from_millis(500));
    }
    let path = dir.join("stage.req");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let _ = std::fs::remove_file(&path);
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        let nums: Vec<f32> = parts
            .iter()
            .skip(usize::from(parts.first() == Some(&"probe")))
            .filter_map(|p| p.parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .collect();
        if parts.first() == Some(&"probe") && nums.len() == 4 {
            let Some(rva) = title.save_free_boot.world_find_ground_z else {
                continue;
            };
            type FindGroundZFn = unsafe extern "C" fn(f32, f32) -> f32;
            let find: FindGroundZFn = unsafe { std::mem::transmute(title.base + rva) };
            let (cx, cy, half, step) = (nums[0], nums[1], nums[2].min(600.0), nums[3].max(2.0));
            let mut out = String::new();
            let mut y = cy - half;
            while y <= cy + half {
                let mut x = cx - half;
                while x <= cx + half {
                    let gz = unsafe { find(x, y) };
                    out.push_str(&format!("{x:.1},{y:.1},{gz:.2}\n"));
                    x += step;
                }
                y += step;
            }
            let _ = std::fs::write(dir.join("stage_probe.csv"), out);
            crate::diag_log::log("stage_scout", &format!("probe at [{cx:.1},{cy:.1}] done"));
        } else if nums.len() == 4 {
            let pos = [nums[0], nums[1], nums[2]];
            rt.creator_anchor = Some((pos, nums[3]));
            rt.creator_ped_yaw = nums[3];
            rt.creator_frozen_ped = 0;
            crate::diag_log::log(
                "stage_scout",
                &format!(
                    "stage [{:.1},{:.1},{:.1}] hdg={:.2}",
                    pos[0], pos[1], pos[2], nums[3]
                ),
            );
        }
    }
}

/// Runs the QA ped model sweep in the open Creator: starts one when `model_sweep.req` appears in
/// the QA folder, then makes the player each listed model in turn (see `model_sweep.rs`).
fn tick_model_sweep(rt: &mut AsiRuntime, title: DiscoveredTitle, local_ped: usize, ped_model: u64) {
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    let Some(dir) = DIR.get_or_init(crate::wardrobe_sweep::qa_dir).as_ref() else {
        return;
    };
    let now = Instant::now();
    if rt.model_sweep.is_none() {
        if rt.wardrobe_sweep.is_some() || now < rt.model_sweep_poll {
            return;
        }
        rt.model_sweep_poll = now + std::time::Duration::from_secs(1);
        let Some(req) = crate::model_sweep::take_request(dir) else {
            return;
        };
        rt.model_sweep = crate::model_sweep::ModelSweep::start(dir, &req);
        if rt.model_sweep.is_none() {
            crate::diag_log::log("model_sweep", "request without a readable list");
            return;
        }
    }
    let Some(sweep) = rt.model_sweep.as_mut() else {
        return;
    };
    let action = sweep.tick(
        ped_model,
        |key| unsafe { crate::world_sync::probe_ped_model(title, key) },
        || {
            crate::metaped_wardrobe::inspect_worn_components(
                title.base,
                &title.world_3d_sync.metaped_wardrobe,
                local_ped,
            )
        },
    );
    match action {
        crate::model_sweep::ModelSweepAction::Idle => {}
        crate::model_sweep::ModelSweepAction::Swap { model, appearance } => {
            rt.world_sync.queue_local_model_swap(model);
            rt.creator_preview_appearance = Some(appearance);
            rt.creator_preview_dirty = true;
            rt.creator_face_zoom = false;
        }
        crate::model_sweep::ModelSweepAction::Wear { appearance } => {
            rt.creator_preview_appearance = Some(appearance);
            rt.creator_preview_dirty = true;
        }
        crate::model_sweep::ModelSweepAction::Finished { .. } => {
            rt.model_sweep = None;
        }
    }
}

/// How much lower the face close-up aims on the female body (metres).
const CREATOR_FEMALE_FACE_DROP: f32 = 0.09;

/// Creator camera placement: `(distance in front, camera height, look-at height, side shift)`.
fn creator_camera_offsets(face_zoom: bool) -> (f32, f32, f32, f32) {
    if face_zoom {
        (0.90, 0.64, 0.62, -0.14)
    } else {
        (2.30, 0.30, 0.12, -0.38)
    }
}

/// Distance from the Creator camera to the point it looks at: where it should be in focus.
pub fn creator_camera_focus_distance(face_zoom: bool) -> f32 {
    let (dist, cam_z, look_z, _) = creator_camera_offsets(face_zoom);
    (dist * dist + (cam_z - look_z) * (cam_z - look_z)).sqrt()
}

pub fn build_creator_camera_frame(
    ped_pos: [f32; 3],
    cam_heading: f32,
    face_zoom: bool,
) -> [[f32; 4]; 4] {
    let h = if cam_heading.is_finite() {
        cam_heading
    } else {
        0.0
    };
    let (s, c) = h.sin_cos();
    // Ped faces `[-sin(h), cos(h), 0]` in RAGE9 (`Mat34V::from_pos_heading`).
    let ped_fwd = [-s, c, 0.0f32];
    // Camera faces opposite `ped_fwd` (looking straight at the character's front).
    let cam_fwd_xy = [-ped_fwd[0], -ped_fwd[1], 0.0f32];
    // `cam_right = normalize(cross(cam_fwd_xy, world_up))`.
    let cam_right = [cam_fwd_xy[1], -cam_fwd_xy[0], 0.0f32];

    let (dist, cam_z, look_z, side_shift) = creator_camera_offsets(face_zoom);

    let cam_pos = [
        ped_pos[0] + ped_fwd[0] * dist + cam_right[0] * side_shift,
        ped_pos[1] + ped_fwd[1] * dist + cam_right[1] * side_shift,
        ped_pos[2] + cam_z,
    ];
    let target = [
        ped_pos[0] + cam_right[0] * side_shift,
        ped_pos[1] + cam_right[1] * side_shift,
        ped_pos[2] + look_z,
    ];

    let mut fwd = [
        target[0] - cam_pos[0],
        target[1] - cam_pos[1],
        target[2] - cam_pos[2],
    ];
    let flen = (fwd[0] * fwd[0] + fwd[1] * fwd[1] + fwd[2] * fwd[2]).sqrt();
    if flen > 1e-4 && flen.is_finite() {
        fwd[0] /= flen;
        fwd[1] /= flen;
        fwd[2] /= flen;
    } else {
        fwd = [0.0, -1.0, 0.0];
    }

    // `right = normalize(cross(fwd, [0, 0, 1]))`
    let mut right = [fwd[1], -fwd[0], 0.0f32];
    let rlen = (right[0] * right[0] + right[1] * right[1]).sqrt();
    if rlen > 1e-4 && rlen.is_finite() {
        right[0] /= rlen;
        right[1] /= rlen;
    } else {
        right = [1.0, 0.0, 0.0];
    }

    // `up = cross(right, fwd)`
    let up = [
        right[1] * fwd[2] - right[2] * fwd[1],
        right[2] * fwd[0] - right[0] * fwd[2],
        right[0] * fwd[1] - right[1] * fwd[0],
    ];

    [
        [right[0], right[1], right[2], 0.0],
        [fwd[0], fwd[1], fwd[2], 0.0],
        [up[0], up[1], up[2], 0.0],
        // `w = 0.0` sets RAGE9 high-precision cell sector `(0, 0)` so world pos equals `[x, y, z]`.
        [cam_pos[0], cam_pos[1], cam_pos[2], 0.0],
    ]
}

/// Fast-path lock-free stop signal for the background discovery thread.
static DETACHING: AtomicBool = AtomicBool::new(false);

/// Raw `HINSTANCE` captured atomically inside `DllMain(DLL_PROCESS_ATTACH)` without touching
/// the filesystem, heap, or mutexes under the Windows Loader Lock.
static DLL_HINST: AtomicUsize = AtomicUsize::new(0);

/// Ensures lazy `DLL_HINST` -> `dll_dir` resolution runs at most once outside `DllMain`.
static HINST_RESOLVED: AtomicBool = AtomicBool::new(false);

/// Diagnostic milestone log written inside isolated `<data-mp>/americasm_asi.log` (zero secrets).
pub const ASI_DIAG_LOG_FILENAME: &str = "americasm_asi.log";
/// Maximum size of `americasm_asi.log` in bytes before further appends are suppressed.
const MAX_DIAG_LOG_BYTES: u64 = 64 * 1024;

/// Ensures background discovery thread is spawned at most once outside `DllMain`.
static DISCOVERY_STARTED: AtomicBool = AtomicBool::new(false);

/// Ensures the 50 Hz fallback transport poll thread is spawned at most once.
static TRANSPORT_POLL_STARTED: AtomicBool = AtomicBool::new(false);

/// Appends a single timestamped milestone line to `<data-mp>/americasm_asi.log` (bounded, zero secrets).
pub fn append_diag_log(path: &Path, milestone: &str, detail: &str) {
    let Ok(safe_path) = crate::sp_isolation::guard_mp_write_path(path) else {
        return;
    };
    if let Some(parent) = safe_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(meta) = fs::metadata(&safe_path)
        && meta.len() >= MAX_DIAG_LOG_BYTES
    {
        return;
    }
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&safe_path)
    {
        let _ = writeln!(f, "[americasm.asi] {milestone}: {detail}");
    }
}

/// Truncates `<data-mp>/americasm_asi.log` cleanly on attach and writes the opening milestone.
pub fn reset_diag_log(path: &Path, detail: &str) {
    let Ok(safe_path) = crate::sp_isolation::guard_mp_write_path(path) else {
        return;
    };
    if let Some(parent) = safe_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&safe_path)
    {
        let _ = writeln!(f, "[americasm.asi] attach_begin: {detail}");
    }
}

/// Applies optional `CTA_SERVER` / `CTA_NICKNAME` environment overrides onto `cfg` so drop-in
/// cross-fork launches can specify a target server without editing `multiplayer.ini`.
pub fn apply_env_connect_overrides(
    cfg: &mut MpConfig,
    cta_server_env: Option<&str>,
    cta_nick_env: Option<&str>,
) {
    if let Some(raw) = cta_server_env {
        let norm = normalize_server_endpoint(raw);
        if !norm.is_empty() {
            cfg.server = norm;
            cfg.auto_connect = true;
        }
    }
    if let Some(raw_nick) = cta_nick_env {
        let trimmed = raw_nick.trim();
        if !trimmed.is_empty() {
            cfg.nickname = trimmed.to_owned();
        }
    }
}

/// Total SP story blips swept across the session.
static BLIPS_SWEPT: AtomicU64 = AtomicU64::new(0);

static RUNTIME: OnceLock<Mutex<AsiRuntime>> = OnceLock::new();
/// Explicit allowlist of native MP script blip handles (`[CBlip + 0x140]`) that the 1 Hz
/// story-blip sweeper (`sweep_story_blips_at`) must NEVER hide.
static MP_BLIP_ALLOWLIST: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();

fn mp_blip_allowlist_lock() -> &'static Mutex<HashSet<u32>> {
    MP_BLIP_ALLOWLIST.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Adds a native MP blip handle to [`MP_BLIP_ALLOWLIST`] so story-blip sweep preserves it.
pub fn mp_blip_allowlist_insert(handle: u32) {
    if handle == 0 {
        return;
    }
    if let Ok(mut set) = mp_blip_allowlist_lock().lock() {
        set.insert(handle);
    }
}

/// Removes a native MP blip handle from [`MP_BLIP_ALLOWLIST`].
pub fn mp_blip_allowlist_remove(handle: u32) {
    if let Ok(mut set) = mp_blip_allowlist_lock().lock() {
        set.remove(&handle);
    }
}

/// Clears all handles from [`MP_BLIP_ALLOWLIST`] (called on disconnect / detach).
pub fn mp_blip_allowlist_clear() {
    if let Ok(mut set) = mp_blip_allowlist_lock().lock() {
        set.clear();
    }
}

/// Returns `true` if `handle` is protected inside [`MP_BLIP_ALLOWLIST`].
pub fn mp_blip_allowlist_contains(handle: u32) -> bool {
    mp_blip_allowlist_lock()
        .lock()
        .is_ok_and(|set| set.contains(&handle))
}

/// Canonical gameplay controls tracked by client Lua `IsControlJustPressed(controlName)`.
pub const TRACKED_GAMEPLAY_CONTROLS: &[(&str, i32)] = &[
    ("E", 0x45),
    ("G", 0x47),
    ("L", 0x4C),
    ("TAB", 0x09),
    ("I", 0x49),
    ("M", 0x4D),
    ("ALT", 0x12),
];

/// Pure edge-detector for [`TRACKED_GAMEPLAY_CONTROLS`]: returns newly pressed controls when
/// `suppressed == false` and ALWAYS returns an empty set when `suppressed == true` (chat / F8 / NUI).
pub fn compute_control_edges_from_mask(
    prev_mask: &mut u16,
    cur_mask: u16,
    suppressed: bool,
) -> BTreeSet<String> {
    let rising = cur_mask & !*prev_mask;
    *prev_mask = cur_mask;
    let mut out = BTreeSet::new();
    if suppressed {
        return out;
    }
    for (idx, &(name, _)) in TRACKED_GAMEPLAY_CONTROLS.iter().enumerate() {
        if (rising & (1u16 << idx)) != 0 {
            out.insert(name.to_owned());
        }
    }
    out
}

fn poll_gameplay_control_edges(prev_mask: &mut u16, suppressed: bool) -> BTreeSet<String> {
    let mut cur_mask = 0u16;
    #[cfg(windows)]
    if game_window_is_foreground() {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
        for (idx, &(_, vk)) in TRACKED_GAMEPLAY_CONTROLS.iter().enumerate() {
            // SAFETY: Win32 `GetAsyncKeyState` is safe to poll from any thread.
            let down = unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 };
            if down {
                cur_mask |= 1u16 << idx;
            }
        }
    }
    compute_control_edges_from_mask(prev_mask, cur_mask, suppressed)
}

/// Stages, mounts and registers queued resource stream files, and runs the F8 `streamproof`
/// check. Main script thread only.
fn process_engine_stream(rt: &mut AsiRuntime, title: &DiscoveredTitle) {
    let other_server_mounted = crate::stream_consent::restart_needed_for(
        rt.stream_mounted_from.as_ref(),
        &rt.last_connected_endpoint,
    )
    .is_some();
    for plan in rt.resources.take_stream_plans() {
        // Nothing is handed to the game's loader unless the player allowed it for this server,
        // and never on top of another server's files.
        if other_server_mounted {
            crate::diag_log::log(
                "stream_skipped",
                &format!("resource={} (another server's files are loaded; restart needed)", plan.resource),
            );
        } else if rt.stream_answer_for_session() == Some(crate::stream_consent::Choice::Allow) {
            rt.engine_stream.queue(plan);
        } else {
            crate::diag_log::log(
                "stream_skipped",
                &format!(
                    "resource={} files={} (not allowed by the player for this server)",
                    plan.resource,
                    plan.files.len()
                ),
            );
        }
    }
    let proof = rt.stream_proof_requested.take();
    if proof.is_none() && !rt.engine_stream.has_pending() {
        return;
    }
    let data_mp = rt.data_mp_dir();
    if let Some(engine_path) = proof {
        // SAFETY: main script thread, live discovered title.
        let lines = unsafe {
            rt.engine_stream
                .run_proof(title, &data_mp, engine_path.as_deref())
        };
        for line in lines {
            crate::diag_log::log("stream_proof", &line);
            crate::overlay_d3d12::push_console_log(format!("STREAMPROOF {line}"));
        }
    }
    if !rt.engine_stream.has_pending() {
        return;
    }
    if !title.stream_content.has_mount_and_register() {
        let dropped = rt.engine_stream.take_pending();
        if !rt.stream_signatures_warned {
            rt.stream_signatures_warned = true;
            crate::diag_log::log(
                "stream_unavailable",
                &format!(
                    "custom content signatures missing; stream files of {} resource(s) not loaded",
                    dropped.len()
                ),
            );
        }
        return;
    }
    for plan in rt.engine_stream.take_pending() {
        let staged = match crate::engine_stream::stage_plan(&data_mp, &plan) {
            Ok(staged) => staged,
            Err(err) => {
                crate::diag_log::log(
                    "stream_stage_failed",
                    &format!("resource={} err={err}", plan.resource),
                );
                continue;
            }
        };
        for (rel, why) in &staged.skipped {
            crate::diag_log::log(
                "stream_skipped",
                &format!("resource={} file={rel} reason={why}", plan.resource),
            );
        }
        if staged.files.is_empty() {
            continue;
        }
        // SAFETY: main script thread, live discovered title.
        let report = unsafe { rt.engine_stream.apply(title, &staged) };
        crate::diag_log::log("stream_registered", &report.summary());
        if crate::dev_console::flags() & crate::dev_console::FLAG_STREAM_DEBUG != 0 {
            crate::overlay_d3d12::push_console_log(format!("[stream] {}", report.summary()));
            for (name, err) in &report.failed {
                crate::overlay_d3d12::push_console_log(format!(
                    "[stream] ERROR: {name} could not be registered: {err}"
                ));
            }
        }
        for (name, err) in &report.failed {
            crate::diag_log::log(
                "stream_register_failed",
                &format!("resource={} file={name} err={err}", report.resource),
            );
        }
        if !report.registered.is_empty() && rt.stream_mounted_from.is_none() {
            let name = if rt.last_connected_server_name.is_empty() {
                rt.last_connected_endpoint.clone()
            } else {
                rt.last_connected_server_name.clone()
            };
            rt.stream_mounted_from = Some((
                crate::stream_consent::server_key(&rt.last_connected_endpoint),
                name,
            ));
        }
        if !report.registered.is_empty() || !report.failed.is_empty() {
            crate::overlay_d3d12::push_console_log(format!(
                "CUSTOM CONTENT {}: {} file(s) registered, {} failed",
                report.resource,
                report.registered.len(),
                report.failed.len()
            ));
        }
    }
}

/// How often the weapon wheel's list (owned items, item in the hands) is read.
const OWNED_WEAPONS_READ_EVERY: Duration = Duration::from_millis(400);
/// Ammo for a weapon added with the give request when the server sent no count (the engine's
/// own equip call adds 100 too), and the most one give may carry.
const LOCAL_WEAPON_DEFAULT_AMMO: i32 = 100;
const LOCAL_WEAPON_MAX_AMMO: i32 = 9999;

/// How long the photo-mode key legend stays on screen after entering.
const PHOTO_HINT_SECS: u64 = 6;
/// Built-in photo mode key when the keybind registry has no entry (F6).
const VK_PHOTO_DEFAULT: u32 = 0x75;
const VK_ESCAPE: i32 = 0x1B;
static PHOTO_KEY_SHARED_LOGGED: AtomicBool = AtomicBool::new(false);

/// Photo mode in progress: the ped it froze and the free camera.
struct PhotoSession {
    cam: crate::photo_mode::PhotoCamera,
    frozen_ped: usize,
    started: Instant,
    last_step: Instant,
}

#[cfg(windows)]
fn photo_key_down(vk: i32) -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    // SAFETY: Win32 `GetAsyncKeyState` is safe to poll from any thread. Our own import, so the
    // input gate (which only rewrites the game's imports) never hides keys from us.
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}

#[cfg(not(windows))]
fn photo_key_down(_vk: i32) -> bool {
    false
}

/// Test framing: with `AMERICASM_PHOTO_CAM_FILE=<path>` holding `dx,dy,dz,yaw_deg,pitch_deg`
/// (offset from the ped), photo mode puts its camera there whenever the file changes, so the
/// same shot can be taken again exactly.
fn place_photo_cam_from_file(session: &mut PhotoSession, now: Instant) {
    static LAST: Mutex<(Option<Instant>, String)> = Mutex::new((None, String::new()));
    let Some(path) = std::env::var_os("AMERICASM_PHOTO_CAM_FILE") else {
        return;
    };
    let Ok(mut last) = LAST.try_lock() else {
        return;
    };
    if last
        .0
        .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(500))
    {
        return;
    }
    last.0 = Some(now);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let text = text.trim().to_owned();
    if text == last.1 {
        return;
    }
    let v: Vec<f32> = text
        .split(',')
        .filter_map(|p| p.trim().parse::<f32>().ok())
        .collect();
    if let &[dx, dy, dz, yaw, pitch] = v.as_slice() {
        session
            .cam
            .place([dx, dy, dz], yaw.to_radians(), pitch.to_radians());
        crate::diag_log::log("photo_cam_file", &format!("placed={text}"));
    }
    last.1 = text;
}

/// F9 (unless a resource maps it): log one capture of nearby players and cars.
const VK_CAPTURE: i32 = 0x78;

fn tick_capture_key(rt: &mut AsiRuntime, title: DiscoveredTitle, local: Option<&PlayerState>) {
    #[cfg(windows)]
    let foreground = game_window_is_foreground();
    #[cfg(not(windows))]
    let foreground = false;
    let pressed = rt
        .capture_key_edge
        .pressed(foreground && photo_key_down(VK_CAPTURE));
    let key = pressed
        && !crate::overlay_d3d12::is_gameplay_input_suppressed()
        && !rt.keybinds.any_action_on_vk(VK_CAPTURE as u32);
    if !key && !std::mem::take(&mut rt.capture_requested) {
        return;
    }
    // SAFETY: script tick, attached title.
    let lines = unsafe {
        rt.world_sync
            .log_capture(title.base, &title.combat_veh_sync, local.map(|s| s.pos))
    };
    crate::diag_log::log("capture", &format!("end lines={lines}"));
}

fn set_photo_overlay(active: bool, hint: bool) {
    crate::overlay_d3d12::set_photo_mode(active, hint);
}

fn notify_photo_mode(rt: &mut AsiRuntime, active: bool) {
    let flush = rt
        .resources
        .dispatch_local_event("americasm:photoMode", vec![ScriptValue::Bool(active)]);
    apply_client_script_flush(rt, flush);
}

fn stop_photo_mode(
    rt: &mut AsiRuntime,
    title: DiscoveredTitle,
    reason: &str,
    release_vk: Option<i32>,
) {
    let Some(session) = rt.photo.take() else {
        return;
    };
    let creator_open = crate::overlay_d3d12::is_creator_open();
    // The Creator owns the ped freeze and the camera while it is open; leave both to it.
    if !creator_open {
        if session.frozen_ped != 0 {
            let _ = unsafe {
                StandaloneWorldSync::set_local_ped_frozen(title, session.frozen_ped, false)
            };
        }
        set_creator_camera_override(None);
    }
    set_photo_overlay(false, false);
    rt.photo_release_vk = release_vk;
    notify_photo_mode(rt, false);
    crate::diag_log::log("photo_mode", &format!("active=false reason={reason}"));
    crate::overlay_d3d12::push_console_log(format!("PHOTO MODE OFF ({reason})"));
}

/// Ground weapon drops: reconciles world props via `EnginePropMirror`, prunes expired entries,
/// and dispatches debounced C2S drop (`drop` keybind, default `G`) and pickup (`E` within 1.5 m).
fn tick_weapon_drops(
    rt: &mut AsiRuntime,
    title: DiscoveredTitle,
    local_ped: usize,
    local_state: Option<&PlayerState>,
    now: Instant,
) {
    rt.weapon_drops.prune_expired(now);

    let Some(lp) = local_state else {
        return;
    };
    let local_bucket = rt.world_sync.current_routing_bucket();
    if !rt.weapon_drops.is_empty() || rt.world_sync.weapon_drop_prop_count() > 0 {
        let drop_props = rt.weapon_drops.cached_world_props(local_bucket);
        unsafe {
            rt.world_sync
                .tick_weapon_drop_props(title, local_ped, lp.pos, drop_props, now);
        }
    }

    #[cfg(windows)]
    let foreground = game_window_is_foreground();
    #[cfg(not(windows))]
    let foreground = false;
    let ui_busy = crate::overlay_d3d12::is_gameplay_input_suppressed();
    let creator_open = crate::overlay_d3d12::is_creator_open();

    let drop_vk = rt
        .keybinds
        .vk_for_action(crate::keybinds::ACTION_DROP_WEAPON)
        .and_then(|v| i32::try_from(v).ok())
        .unwrap_or(crate::weapon_drops::VK_DROP_WEAPON_DEFAULT);
    let drop_key_shared = rt
        .keybinds
        .other_action_on_same_key(crate::keybinds::ACTION_DROP_WEAPON)
        .is_some();

    let drop_pressed = rt
        .weapon_drop_key_edge
        .pressed(foreground && photo_key_down(drop_vk));
    let pickup_pressed = rt
        .weapon_pickup_key_edge
        .pressed(foreground && photo_key_down(crate::weapon_drops::VK_WEAPON_PICKUP));

    let can_interact = rt.world_ready
        && !ui_busy
        && !creator_open
        && rt.photo.is_none()
        && !rt.local_downed
        && (lp.flags & (player_flags::DEAD | player_flags::IN_VEHICLE)) == 0;
    if !can_interact {
        return;
    }

    if drop_pressed && !drop_key_shared {
        let mut held = normalize_weapon_hash(lp.weapon_hash);
        if held == 0 {
            held = normalize_weapon_hash(rt.held_weapon);
        }
        if held != 0 {
            let item = americasm_proto::game_weapons::game_item_for(held);
            let ammo_i32 = rt
                .weapon_ammo_ledger
                .get(&item)
                .copied()
                .unwrap_or(rt.local_weapon_ammo)
                .max(0);
            let ammo = u32::try_from(ammo_i32).unwrap_or(0);
            if let Some(req) = rt
                .weapon_drops
                .try_build_drop_request(held, ammo, Vec::new(), now)
            {
                let _ = rt
                    .transport
                    .send_net_event(EVENT_WEAPON_DROP_REQUEST, &req.encode());
            }
        }
    }

    if pickup_pressed
        && let Some(req) = rt.weapon_drops.try_build_pickup_request(lp.pos, now)
    {
        let _ = rt
            .transport
            .send_net_event(EVENT_WEAPON_PICKUP_REQUEST, &req.encode());
    }
}

/// Photo mode: `F6` / F8 `photo` / chat `/photo` toggles a free camera around the frozen local
/// ped with our HUD hidden. Runs after the Creator block so its camera override wins this tick.
fn tick_photo_mode(
    rt: &mut AsiRuntime,
    title: DiscoveredTitle,
    local_ped: usize,
    local_state: Option<&PlayerState>,
    now: Instant,
) {
    use crate::photo_mode::{PhotoCamera, PhotoInput, keys};

    #[cfg(windows)]
    let foreground = game_window_is_foreground();
    #[cfg(not(windows))]
    let foreground = false;
    let ui_busy = crate::overlay_d3d12::is_gameplay_input_suppressed();
    let creator_open = crate::overlay_d3d12::is_creator_open();

    let photo_vk = rt
        .keybinds
        .vk_for_action(crate::keybinds::ACTION_PHOTO_MODE)
        .unwrap_or(VK_PHOTO_DEFAULT);
    let photo_vk = i32::try_from(photo_vk).unwrap_or(0x75);
    let mut toggle = std::mem::take(&mut rt.photo_toggle_requested);
    // A resource key mapping on the same key wins (F6 is a common job-menu key); `/photo` and
    // F8 `photo` still work, and players can move photo mode with F8 `bind photo_mode <key>`.
    let key_shared = rt
        .keybinds
        .other_action_on_same_key(crate::keybinds::ACTION_PHOTO_MODE)
        .map(|m| m.resource.clone());
    if let Some(ref owner) = key_shared
        && !PHOTO_KEY_SHARED_LOGGED.swap(true, Ordering::Relaxed)
    {
        crate::diag_log::log(
            "photo_mode",
            &format!("key_shared_with={owner} key_ignored=true"),
        );
    }
    // Edges track the raw key so a key that closed chat or the console does not fire here once
    // that UI is gone.
    if rt
        .photo_key_edge
        .pressed(foreground && photo_key_down(photo_vk))
        && !ui_busy
        && key_shared.is_none()
    {
        toggle = true;
    }
    let exit_vk = if photo_key_down(VK_ESCAPE) {
        Some(VK_ESCAPE)
    } else if photo_key_down(keys::BACKSPACE) {
        Some(keys::BACKSPACE)
    } else {
        None
    };
    let exit_pressed = rt.photo_exit_edge.pressed(foreground && exit_vk.is_some()) && !ui_busy;

    if let Some(session) = rt.photo.as_ref() {
        let dead = local_state
            .is_none_or(|lp| lp.flags & (player_flags::DEAD | player_flags::IN_VEHICLE) != 0);
        let stop_reason = if toggle {
            Some(("toggle", Some(photo_vk)))
        } else if exit_pressed {
            Some(("exit key", exit_vk))
        } else if creator_open {
            Some(("character creator opened", None))
        } else if dead || rt.local_downed {
            Some(("player not on foot", None))
        } else if local_ped == 0 || local_ped != session.frozen_ped {
            Some(("player ped changed", None))
        } else if !rt.world_ready {
            Some(("left the world", None))
        } else {
            None
        };
        if let Some((reason, release)) = stop_reason {
            stop_photo_mode(rt, title, reason, release);
            return;
        }
    } else if toggle {
        let refuse = if !rt.world_ready || local_ped == 0 {
            Some("not in the world yet")
        } else if creator_open {
            Some("close the character creator first")
        } else if rt.staff.owns_camera() {
            Some("staff noclip or spectate is on")
        } else if rt.local_downed {
            Some("not while downed")
        } else {
            match local_state {
                None => Some("not in the world yet"),
                Some(lp) if lp.flags & player_flags::DEAD != 0 => Some("not while dead"),
                Some(lp) if lp.flags & player_flags::IN_VEHICLE != 0 => {
                    Some("leave the vehicle first")
                }
                Some(_) => None,
            }
        };
        if let Some(why) = refuse {
            crate::overlay_d3d12::push_console_log(format!("PHOTO MODE: {why}"));
            crate::diag_log::log("photo_mode", &format!("refused={why}"));
            return;
        }
        let Some(lp) = local_state else {
            return;
        };
        let live = crate::overlay_d3d12::read_live_camera_snapshot(
            title.base,
            &title.world_3d_sync,
            false,
        )
        .map(|c| (c.cam_pos, c.cam_fwd));
        let cam = PhotoCamera::start(lp.pos, lp.heading, live);
        let frozen = unsafe { StandaloneWorldSync::set_local_ped_frozen(title, local_ped, true) };
        StandaloneWorldSync::zero_local_ped_velocity(title, local_ped);
        rt.photo = Some(PhotoSession {
            cam,
            frozen_ped: local_ped,
            started: now,
            last_step: now,
        });
        set_creator_camera_override(Some(cam.frame()));
        set_photo_overlay(true, true);
        notify_photo_mode(rt, true);
        let p = cam.pos();
        crate::diag_log::log(
            "photo_mode",
            &format!(
                "active=true frozen={frozen} live_cam={} cam=[{:.1},{:.1},{:.1}]",
                live.is_some(),
                p[0],
                p[1],
                p[2]
            ),
        );
        crate::overlay_d3d12::push_console_log(
            "PHOTO MODE ON: WASD move, Q/E down/up, arrows look, Shift fast, Ctrl slow, F6 or Esc to exit"
                .to_owned(),
        );
        return;
    }

    let Some(session) = rt.photo.as_mut() else {
        return;
    };
    let dt = now
        .saturating_duration_since(session.last_step)
        .as_secs_f32();
    session.last_step = now;
    let input = if foreground && !ui_busy {
        PhotoInput::from_keys(photo_key_down)
    } else {
        PhotoInput::default()
    };
    session.cam.step(input, dt);
    place_photo_cam_from_file(session, now);
    let frame = session.cam.frame();
    let hint =
        now.saturating_duration_since(session.started) < Duration::from_secs(PHOTO_HINT_SECS);
    StandaloneWorldSync::zero_local_ped_velocity(title, local_ped);
    set_creator_camera_override(Some(frame));
    set_photo_overlay(true, hint);
}

/// What the staff bags have the local player doing right now.
#[derive(Clone, Copy, Debug, Default)]
enum StaffCamera {
    #[default]
    Off,
    Noclip(crate::staff_modes::Noclip),
    Spectate {
        target: PlayerId,
        orbit: crate::staff_modes::Orbit,
        /// Where the hidden staff ped was last put under the target.
        ped_spot: Option<[f32; 3]>,
    },
}

/// Staff freeze / noclip / spectate in progress (`admin:*` bags, see [`crate::staff_modes`]).
#[derive(Debug, Default)]
struct StaffSession {
    camera: StaffCamera,
    /// The ped we froze (0 when none).
    frozen_ped: usize,
    last_step: Option<Instant>,
    /// Freeze is applied again now and then: photo mode or a respawn can lift it.
    last_freeze: Option<Instant>,
    last_teleport: Option<Instant>,
    /// Where `admin:frozen` holds the ped (freeze without a staff camera).
    freeze_anchor: Option<([f32; 3], f32)>,
    /// Health is topped up while a staff camera is on: traffic can't kill a hovering admin.
    last_heal: Option<Instant>,
}

/// Which staff camera (and which spectate target), to spot a change of mode.
fn staff_camera_kind(c: StaffCamera) -> (u8, u16) {
    match c {
        StaffCamera::Off => (0, 0),
        StaffCamera::Noclip(_) => (1, 0),
        StaffCamera::Spectate { target, .. } => (2, target.raw()),
    }
}

impl StaffSession {
    fn owns_camera(&self) -> bool {
        !matches!(self.camera, StaffCamera::Off)
    }
}

/// Re-apply the staff freeze this often (photo mode, a respawn or a ped swap can lift it).
const STAFF_REFREEZE_EVERY: Duration = Duration::from_secs(1);
/// Noclip moves the ped at most this often (the camera itself moves every frame).
const STAFF_NOCLIP_TELEPORT_EVERY: Duration = Duration::from_millis(33);
/// A frozen player who drifted further than this from the freeze spot is put back.
const STAFF_FREEZE_DRIFT_M: f32 = 0.3;
const STAFF_FREEZE_SNAP_EVERY: Duration = Duration::from_millis(100);
const STAFF_HEAL_EVERY: Duration = Duration::from_millis(500);

fn staff_release(rt: &mut AsiRuntime, title: DiscoveredTitle, local_ped: usize, reason: &str) {
    let had_camera = rt.staff.owns_camera();
    let frozen = rt.staff.frozen_ped;
    rt.staff = StaffSession::default();
    if had_camera && !crate::overlay_d3d12::is_creator_open() && rt.photo.is_none() {
        set_creator_camera_override(None);
    }
    // Leave the freeze to whoever else holds it (Creator, photo mode, downed).
    if frozen != 0
        && frozen == local_ped
        && rt.photo.is_none()
        && rt.downed_frozen_ped == 0
        && !crate::overlay_d3d12::is_creator_open()
    {
        let _ = unsafe { StandaloneWorldSync::set_local_ped_frozen(title, local_ped, false) };
    }
    if had_camera || frozen != 0 {
        crate::diag_log::log("staff_mode", &format!("off reason={reason}"));
    }
}

/// Staff modes from the server's `admin:frozen` / `admin:noclip` / `admin:spectate` bags
/// (americasm-admin `/freeze`, americasm-admin-menu noclip and spectate). Runs after photo
/// mode so its camera override wins this tick.
fn tick_staff_modes(
    rt: &mut AsiRuntime,
    title: DiscoveredTitle,
    local_ped: usize,
    local_state: Option<&PlayerState>,
    now: Instant,
) {
    use crate::staff_modes::{Noclip, Orbit, spectate_needs_follow, spectate_ped_spot};

    let bags = rt
        .transport
        .local_player_id()
        .filter(|_| rt.transport.status() == ConnectionStatus::Connected)
        .map(|me| americasm_proto::staff::staff_bags(rt.transport.state_bags(), me))
        .unwrap_or_default();
    let creator_open = crate::overlay_d3d12::is_creator_open();
    let lp = local_state.filter(|_| rt.world_ready && local_ped != 0 && !creator_open);
    let Some(lp) = lp else {
        if rt.staff.owns_camera() || rt.staff.frozen_ped != 0 {
            staff_release(rt, title, local_ped, "not in the world");
        }
        return;
    };
    if lp.flags & player_flags::DEAD != 0 || rt.local_downed {
        if rt.staff.owns_camera() || rt.staff.frozen_ped != 0 {
            staff_release(rt, title, local_ped, "dead or downed");
        }
        return;
    }
    if !bags.frozen && !bags.camera_active() {
        if rt.staff.owns_camera() || rt.staff.frozen_ped != 0 {
            staff_release(rt, title, local_ped, "server");
        }
        return;
    }
    if rt.staff.frozen_ped != 0 && rt.staff.frozen_ped != local_ped {
        // The ped was swapped (model change): the new one is frozen below.
        rt.staff.frozen_ped = 0;
    }

    // The camera mode the bags ask for, keeping the current one's state.
    let wanted = match (bags.spectate, rt.staff.camera) {
        (Some(t), StaffCamera::Spectate { target, .. }) if t == target => rt.staff.camera,
        (Some(t), _) => StaffCamera::Spectate {
            target: t,
            orbit: Orbit::new(lp.heading),
            ped_spot: None,
        },
        (None, StaffCamera::Noclip(n)) if bags.noclip => StaffCamera::Noclip(n),
        (None, _) if bags.noclip => StaffCamera::Noclip(Noclip::new(lp.pos, lp.heading)),
        (None, _) => StaffCamera::Off,
    };
    let entering = staff_camera_kind(rt.staff.camera) != staff_camera_kind(wanted);
    // Freeze without a camera holds the ped on the spot where the freeze began; the physics
    // freeze alone does not stop scripted or pad movement.
    if matches!(wanted, StaffCamera::Off) && bags.frozen {
        if rt.staff.freeze_anchor.is_none() {
            rt.staff.freeze_anchor = Some((lp.pos, lp.heading));
            crate::diag_log::log(
                "staff_mode",
                &format!("on=frozen pos=[{:.1},{:.1},{:.1}]", lp.pos[0], lp.pos[1], lp.pos[2]),
            );
        }
    } else {
        rt.staff.freeze_anchor = None;
    }
    if entering {
        if !matches!(wanted, StaffCamera::Off) && rt.photo.is_some() {
            stop_photo_mode(rt, title, "staff camera", None);
        }
        if matches!(wanted, StaffCamera::Off) && rt.photo.is_none() {
            set_creator_camera_override(None);
        }
        let what = match wanted {
            StaffCamera::Off => "frozen".to_owned(),
            StaffCamera::Noclip(_) => "noclip".to_owned(),
            StaffCamera::Spectate { target, .. } => format!("spectate #{}", target.raw()),
        };
        crate::diag_log::log("staff_mode", &format!("on={what}"));
        if !matches!(wanted, StaffCamera::Off) {
            crate::overlay_d3d12::push_console_log(match wanted {
                StaffCamera::Noclip(_) => "NOCLIP ON: WASD fly, Q/E down/up, arrows look, Shift fast, Ctrl slow".to_owned(),
                _ => "SPECTATE ON: arrows turn the camera, W/S zoom".to_owned(),
            });
        }
        rt.staff.last_step = None;
    }
    rt.staff.camera = wanted;

    // Every staff mode holds the ped still; noclip and spectate move it themselves.
    let refreeze = rt.staff.frozen_ped == 0
        || rt
            .staff
            .last_freeze
            .is_none_or(|t| now.saturating_duration_since(t) >= STAFF_REFREEZE_EVERY);
    if refreeze && rt.photo.is_none() {
        if unsafe { StandaloneWorldSync::set_local_ped_frozen(title, local_ped, true) } {
            rt.staff.frozen_ped = local_ped;
        }
        rt.staff.last_freeze = Some(now);
    }
    StandaloneWorldSync::zero_local_ped_velocity(title, local_ped);

    let dt = rt
        .staff
        .last_step
        .map_or(0.0, |t| now.saturating_duration_since(t).as_secs_f32());
    rt.staff.last_step = Some(now);
    #[cfg(windows)]
    let foreground = game_window_is_foreground();
    #[cfg(not(windows))]
    let foreground = false;
    let ui_busy = crate::overlay_d3d12::is_gameplay_input_suppressed();
    let input = if foreground && !ui_busy {
        crate::photo_mode::PhotoInput::from_keys(photo_key_down)
    } else {
        crate::photo_mode::PhotoInput::default()
    };

    if rt.staff.owns_camera()
        && rt
            .staff
            .last_heal
            .is_none_or(|t| now.saturating_duration_since(t) >= STAFF_HEAL_EVERY)
    {
        rt.staff.last_heal = Some(now);
        let _ = unsafe {
            engine_set_ped_health(
                title.base,
                &title.combat_veh_sync,
                local_ped,
                SERVER_FULL_HEALTH,
                false,
            )
        };
    }

    match &mut rt.staff.camera {
        StaffCamera::Off => {
            if let Some((anchor, heading)) = rt.staff.freeze_anchor {
                let drift = (lp.pos[0] - anchor[0]).hypot(lp.pos[1] - anchor[1]);
                if drift > STAFF_FREEZE_DRIFT_M
                    && lp.flags & player_flags::IN_VEHICLE == 0
                    && rt.staff.last_teleport.is_none_or(|t| {
                        now.saturating_duration_since(t) >= STAFF_FREEZE_SNAP_EVERY
                    })
                {
                    rt.staff.last_teleport = Some(now);
                    let _ = unsafe {
                        StandaloneWorldSync::teleport_local_ped(title, local_ped, anchor, heading)
                    };
                    let _ = unsafe {
                        StandaloneWorldSync::set_local_ped_frozen(title, local_ped, true)
                    };
                }
            }
        }
        StaffCamera::Noclip(n) => {
            let moved = n.step(input, dt);
            let (pos, yaw, frame) = (n.pos, n.yaw, n.camera_frame());
            if moved
                && rt.staff.last_teleport.is_none_or(|t| {
                    now.saturating_duration_since(t) >= STAFF_NOCLIP_TELEPORT_EVERY
                })
            {
                rt.staff.last_teleport = Some(now);
                let _ = unsafe { StandaloneWorldSync::teleport_local_ped(title, local_ped, pos, yaw) };
                let _ = unsafe { StandaloneWorldSync::set_local_ped_frozen(title, local_ped, true) };
            }
            set_creator_camera_override(Some(frame));
        }
        StaffCamera::Spectate {
            target,
            orbit,
            ped_spot,
        } => {
            orbit.step(input, dt);
            let render_ms = rt.transport.render_server_time_ms();
            let target_pos = rt.transport.remote_player(*target).and_then(|p| {
                render_ms
                    .and_then(|ms| p.sample_rendered(ms).map(|s| s.pos))
                    .or_else(|| p.latest_state().map(|s| s.pos))
            });
            if let Some(tp) = target_pos
                && let Some(frame) = orbit.camera_frame(tp)
            {
                let spot = spectate_ped_spot(tp);
                if spectate_needs_follow(*ped_spot, spot) {
                    *ped_spot = Some(spot);
                    let _ = unsafe {
                        StandaloneWorldSync::teleport_local_ped(title, local_ped, spot, lp.heading)
                    };
                    let _ =
                        unsafe { StandaloneWorldSync::set_local_ped_frozen(title, local_ped, true) };
                }
                set_creator_camera_override(Some(frame));
            }
            // Target not streamed in yet: the server moved us there; keep the last camera.
        }
    }
}

/// The three turn indicator keys: a fresh press counts for the car the player drives.
fn poll_indicator_keys(rt: &mut AsiRuntime, input_suppressed: bool) {
    #[cfg(windows)]
    let foreground = game_window_is_foreground();
    #[cfg(not(windows))]
    let foreground = false;
    use crate::vehicle_lights::IndicatorKey;
    for (i, (action, key)) in [
        (crate::keybinds::ACTION_INDICATOR_LEFT, IndicatorKey::Left),
        (crate::keybinds::ACTION_INDICATOR_RIGHT, IndicatorKey::Right),
        (crate::keybinds::ACTION_HAZARD_LIGHTS, IndicatorKey::Hazard),
    ]
    .into_iter()
    .enumerate()
    {
        let down = foreground
            && !input_suppressed
            && rt
                .keybinds
                .vk_for_action(action)
                .and_then(|v| i32::try_from(v).ok())
                .is_some_and(photo_key_down);
        if rt.indicator_key_edges[i].pressed(down) {
            crate::vehicle_lights::note_indicator_press(key);
        }
    }
}

/// Runs client resource commands bound with `RegisterKeyMapping` (`+cmd` / `-cmd` on hold).
fn run_script_key_mappings(
    rt: &mut AsiRuntime,
    suppress_new_presses: bool,
    force_release_holds: bool,
) {
    let mappings = rt.resources.script_key_mappings();
    if rt.script_keys.sync(&mappings, &mut rt.keybinds) {
        crate::diag_log::log(
            "script_keys_synced",
            &format!("bindings={}", rt.script_keys.binding_count()),
        );
    }
    #[cfg(windows)]
    let foreground = game_window_is_foreground();
    #[cfg(not(windows))]
    let foreground = false;
    let commands = rt.script_keys.poll_with_hold_policy(
        |vk| {
            #[cfg(windows)]
            {
                use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
                let Ok(vk) = i32::try_from(vk) else {
                    return false;
                };
                // SAFETY: Win32 `GetAsyncKeyState` is safe to poll from any thread.
                foreground && unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
            }
            #[cfg(not(windows))]
            {
                let _ = (vk, foreground);
                false
            }
        },
        suppress_new_presses,
        force_release_holds,
    );
    if commands.is_empty() {
        return;
    }
    let local_pid = rt.transport.local_player_id().unwrap_or(PlayerId::NONE);
    for command in commands {
        let (handled, flush) =
            rt.resources
                .dispatch_chat_command(local_pid, &command, &[], &command);
        apply_client_script_flush(rt, flush);
        crate::diag_log::log(
            "script_key_command",
            &format!("{command} handled={handled}"),
        );
    }
}

/// Lock-free `HINSTANCE` recorder called strictly inside `DllMain(DLL_PROCESS_ATTACH)`.
#[inline]
pub fn record_dll_hinst(hinst: *mut core::ffi::c_void) {
    DLL_HINST.store(hinst as usize, Ordering::Release);
}

/// The folder the mod was loaded from. Call outside `DllMain` only.
pub fn loaded_dll_dir() -> Option<PathBuf> {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let raw = DLL_HINST.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: `raw` is this module's own `HINSTANCE`, recorded in `DllMain`.
            return unsafe { dll_dir_from_hmodule(raw as *mut core::ffi::c_void) };
        }
    }
    None
}

/// Resolves `dll_dir` lazily from the recorded `HINSTANCE` safely outside the Windows Loader Lock.
pub fn ensure_initialized_from_hinst() {
    if HINST_RESOLVED.swap(true, Ordering::AcqRel) {
        return;
    }
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let raw = DLL_HINST.load(Ordering::Acquire);
        if raw != 0 {
            let dll_dir = unsafe { dll_dir_from_hmodule(raw as *mut core::ffi::c_void) };
            let _ = init_isolation(dll_dir);
        }
    }
}

/// Starts the background PEB/VAD title discovery thread safely outside `DllMain` (no-op in SP).
pub fn start_discovery_thread() -> bool {
    ensure_initialized_from_hinst();
    let (enabled, dll_dir, masterlist_url) = {
        let Ok(mut rt) = runtime_lock().lock() else {
            return false;
        };
        if !rt.enabled {
            rt.enabled = is_mp_enabled(rt.dll_dir.as_deref());
        }
        (rt.enabled, rt.dll_dir.clone(), rt.masterlist_url.clone())
    };
    if !enabled {
        return false;
    }
    pin_self_module();
    crate::diag_log::init_session(dll_dir.as_deref(), is_host_ui_active(), &masterlist_url);
    if DISCOVERY_STARTED.swap(true, Ordering::AcqRel) {
        return true;
    }
    let spawned = std::thread::Builder::new()
        .name("cta-mp-discovery".to_owned())
        .spawn(|| {
            crate::diag_log::log("autostart", "background PEB/VAD discovery thread started");
            if let Ok(rt) = runtime_lock().lock() {
                let log_path = rt.diag_log_path();
                append_diag_log(
                    &log_path,
                    "autostart",
                    "background PEB/VAD discovery thread started",
                );
            }
            while !is_detaching() {
                if let Ok(rt) = runtime_lock().lock()
                    && rt.is_attached()
                {
                    break;
                }
                if let Some(title) = crate::discovery::discover_title_in_process() {
                    let _ = attach_discovered(title);
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        });
    spawned.is_ok()
}

/// How long resource downloads wait for the server's advertised resource HTTP port.
const ASSET_PORT_BAG_WAIT: Duration = Duration::from_millis(1500);

/// How often the resource monitor's per-resource metrics are re-collected on the game thread.
const RESMON_SAMPLE_EVERY: Duration = Duration::from_millis(250);

/// Maximum ticks to retry a failed local health/downed/revive native write before giving up (S13).
const MAX_LOCAL_HEALTH_RETRIES: u8 = 15;

/// Cold-start fallback budget when `scrThread::CreateThread` is not hooked (PR #45).
const NO_GAME_TICK_GIVE_UP: Duration = Duration::from_secs(240);

/// With the `scrThread::CreateThread` detour in place, how long the title may run scripts
/// without our tick hook firing before the hook counts as broken (PR #45).
const SCRIPTS_WITHOUT_TICK_GIVE_UP: Duration = Duration::from_secs(90);

/// Last resort while the title has not started its scripts at all (cold pipeline cache on
/// VODKA 0.6.3 took 762 s / ~12.7 min for ~81,000 pipelines — PR #45 / Issue #39).
const NO_SCRIPTS_GIVE_UP: Duration = Duration::from_secs(45 * 60);

/// What a connected session that has had no script tick yet does now (PR #45).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoTickWait {
    /// Keep waiting.
    Wait,
    /// Keep waiting: the title has not started its scripts yet (still compiling pipelines/loading).
    GameStillLoading,
    /// The tick is not coming: leave with a clear reason.
    GiveUp,
}

/// Decides [`NoTickWait`] from the time since connect/attach, the time since the title started
/// its first script thread, and whether that start can be observed via `scrThread::CreateThread`.
fn no_tick_wait(
    since_connect: Duration,
    since_scripts: Option<Duration>,
    thread_hooked: bool,
) -> NoTickWait {
    if !thread_hooked {
        // No way to tell a slow load from a broken hook: bounded fallback.
        return if since_connect >= NO_GAME_TICK_GIVE_UP {
            NoTickWait::GiveUp
        } else {
            NoTickWait::Wait
        };
    }
    match since_scripts {
        Some(running) if running >= SCRIPTS_WITHOUT_TICK_GIVE_UP => NoTickWait::GiveUp,
        Some(_) => NoTickWait::Wait,
        None if since_connect >= NO_SCRIPTS_GIVE_UP => NoTickWait::GiveUp,
        None if since_connect >= NO_GAME_TICK_GIVE_UP => NoTickWait::GameStillLoading,
        None => NoTickWait::Wait,
    }
}

/// Grace period after connect + live script ticks before bypassing an unrendered D3D12 overlay
/// so `runtime.rs` never freezes a player in an invisible Character Creator (`M3-35-01`).
const OVERLAY_PRESENT_BYPASS_AFTER: Duration = Duration::from_secs(5);

/// Grace period after Save-Free Boot reaches `Ready` with streaming enabled before retrying a
/// missing `LOCAL_PLAYER` ped (Issue #35 — AMD 7900 GRE stationary no-character load).
const LOCAL_PED_STALL_GRACE: Duration = Duration::from_millis(1_500);
const LOCAL_PED_RETRY_INTERVAL: Duration = Duration::from_secs(2);
const MAX_LOCAL_PED_RETRIES: u32 = 12;

/// Decision for opening the modal Character Creator relative to D3D12 overlay readiness (`M3-35-01`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CreatorOverlayGate {
    /// Overlay has actually rendered a frame / captured the game HWND: safe to open Creator.
    Ready,
    /// Overlay hooks installed, still waiting briefly for first Present frame: hold opening.
    WaitForPresent,
    /// Overlay is disabled OR never rendered a frame after 5 s of live script ticks: bypass
    /// the modal studio freeze so the player is never trapped with 0 HUD and 0 input.
    BypassUnrendered,
}

fn evaluate_creator_overlay_gate(
    overlay_active: bool,
    has_rendered_frame: bool,
    _captured_hwnd: usize,
    _overlay_fps: u32,
    connected_elapsed: Option<Duration>,
    has_script_tick: bool,
) -> CreatorOverlayGate {
    if !overlay_active {
        return CreatorOverlayGate::BypassUnrendered;
    }
    // M3-35-01 / SYNC-QA-01: require an actual rendered overlay frame. `CAPTURED_GAME_HWND`
    // and `MEASURED_FPS` are recorded earlier in Present() before queue resolution, compositor
    // creation, and ExecuteCommandLists, so trusting them can freeze players in an invisible
    // Character Creator when queue resolution or compositor init fails.
    if has_rendered_frame {
        return CreatorOverlayGate::Ready;
    }
    if has_script_tick
        && connected_elapsed.is_some_and(|elapsed| elapsed >= OVERLAY_PRESENT_BYPASS_AFTER)
    {
        CreatorOverlayGate::BypassUnrendered
    } else {
        CreatorOverlayGate::WaitForPresent
    }
}

/// Returns `true` when ending a session should mute process audio (`V04` / `SND-03`).
/// Only sessions that actually entered the live world may mute; failed initial connects
/// from the Startup Server Browser must never mute Windows Volume Mixer.
#[inline]
fn should_mute_audio_on_session_end(entered_world_notified: bool) -> bool {
    entered_world_notified
}

/// Returns `true` only when the local ped state may be transmitted to the active server.
/// Suppresses stale Server-A coords/weapons/vehicle sends while `pending_despawn_all` or
/// `pending_local_session_reset` is still pending after `end_session_state()` (Bug #2).
#[inline]
const fn should_send_local_state(
    world_ready: bool,
    status: ConnectionStatus,
    pending_despawn_all: bool,
    pending_local_session_reset: bool,
) -> bool {
    world_ready
        && matches!(status, ConnectionStatus::Connected)
        && !pending_despawn_all
        && !pending_local_session_reset
}

/// Resolves fallback weapon ammo for `local_weapon_check`, preferring the weapon's
/// authoritative ledger entry over the last-given `local_weapon_ammo`.
#[inline]
fn resolve_local_weapon_fallback_ammo(
    weapon_ammo_ledger: &HashMap<u32, i32>,
    local_weapon_ammo: i32,
    weapon_hash: u32,
) -> i32 {
    let item = americasm_proto::game_weapons::game_item_for(weapon_hash);
    weapon_ammo_ledger
        .get(&item)
        .copied()
        .unwrap_or(local_weapon_ammo)
}

fn armed_fallback_timeout() -> Duration {
    std::env::var("AMERICASM_FIRST_TICK_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&secs| secs >= 60)
        .map_or(NO_GAME_TICK_GIVE_UP, |secs| {
            Duration::from_secs(secs.min(45 * 60))
        })
}

/// The longest a join waits for a first start that is still building its graphics cache.
/// Some AMD cards take about 3 hours (3.0 patch notes); past this the game counts as hung.
const GRAPHICS_CACHE_BUILD_CAP: Duration = Duration::from_secs(8 * 60 * 60);

/// Share of one core the game must use, over the last [`CPU_SAMPLE_WINDOW`], to count as busy.
const BUSY_CPU_SHARE: f64 = 0.25;
const CPU_SAMPLE_WINDOW: Duration = Duration::from_secs(30);

/// The game has not started its scripts at all: the case where a first start is building its
/// graphics cache. A broken tick hook (scripts run, no tick) or an unhooked title is not this.
fn no_scripts_yet(
    source: FirstTickSource,
    since_scripts: Option<Duration>,
    thread_hooked: bool,
) -> bool {
    since_scripts.is_none()
        && match source {
            FirstTickSource::AwaitingTitleAttach => true,
            FirstTickSource::HookInstalled => thread_hooked,
            FirstTickSource::HookFailed => false,
        }
}

/// Past the 45 minute no-scripts limit, a game that is still working (building its graphics
/// cache uses the CPU hard) keeps waiting instead of being disconnected: AMD players were
/// dropped in the middle of a build that takes hours. A game that has gone quiet is hung and
/// still gives up.
fn hold_while_building(
    outcome: FirstTickWaitOutcome,
    still_building: bool,
) -> FirstTickWaitOutcome {
    match outcome {
        FirstTickWaitOutcome::GiveUp(_) if still_building => FirstTickWaitOutcome::GameStillLoading,
        other => other,
    }
}

/// Whether this process used at least [`BUSY_CPU_SHARE`] of a core over the last completed
/// [`CPU_SAMPLE_WINDOW`]. Counts as busy until the first window completes.
fn game_cpu_busy() -> bool {
    static SAMPLE: Mutex<Option<(Instant, Duration, bool)>> = Mutex::new(None);
    let Some(cpu) = process_cpu_time() else {
        return true;
    };
    let now = Instant::now();
    let Ok(mut last) = SAMPLE.lock() else {
        return true;
    };
    match *last {
        Some((at, prev_cpu, busy)) => {
            let wall = now.saturating_duration_since(at);
            if wall < CPU_SAMPLE_WINDOW {
                return busy;
            }
            let used = cpu.saturating_sub(prev_cpu).as_secs_f64();
            let busy = used >= wall.as_secs_f64() * BUSY_CPU_SHARE;
            *last = Some((now, cpu, busy));
            busy
        }
        None => {
            *last = Some((now, cpu, true));
            true
        }
    }
}

/// Kernel plus user CPU time of this process so far.
#[cfg(windows)]
fn process_cpu_time() -> Option<Duration> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: the pseudo handle is always valid and every out pointer is a live local.
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    };
    if ok == 0 {
        return None;
    }
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    // FILETIME counts 100 ns units.
    Some(Duration::from_nanos(
        ticks(kernel)
            .saturating_add(ticks(user))
            .saturating_mul(100),
    ))
}

#[cfg(not(windows))]
fn process_cpu_time() -> Option<Duration> {
    None
}

/// Classifies why no script tick has fired yet during join (Issue #39 / PR #45 + M3-39-01).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FirstTickSource {
    /// Title module has not even attached yet (e.g., Vodka/AMD shader/pipeline compilation).
    AwaitingTitleAttach,
    /// Script-tick hook or host ABI callback is installed; waiting for game startup/shaders.
    HookInstalled,
    /// Title attached, but script-tick hook installation genuinely failed.
    HookFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FirstTickWaitOutcome {
    KeepWaiting,
    GameStillLoading,
    GiveUp(&'static str),
}

fn evaluate_first_tick_wait(
    source: FirstTickSource,
    since_connected: Duration,
    since_attached: Option<Duration>,
    since_scripts: Option<Duration>,
    thread_hooked: bool,
) -> FirstTickWaitOutcome {
    match source {
        FirstTickSource::AwaitingTitleAttach => {
            if since_connected >= NO_SCRIPTS_GIVE_UP {
                FirstTickWaitOutcome::GiveUp(
                    "The game is still compiling shaders or starting up. Wait until it finishes loading, then reconnect.",
                )
            } else if since_connected >= NO_GAME_TICK_GIVE_UP {
                FirstTickWaitOutcome::GameStillLoading
            } else {
                FirstTickWaitOutcome::KeepWaiting
            }
        }
        FirstTickSource::HookInstalled => {
            let wait = since_attached.unwrap_or(since_connected);
            if !thread_hooked {
                return if wait >= armed_fallback_timeout() {
                    FirstTickWaitOutcome::GiveUp(
                        "The game did not finish starting in time. Let it finish loading, then reconnect.",
                    )
                } else {
                    FirstTickWaitOutcome::KeepWaiting
                };
            }
            match no_tick_wait(wait, since_scripts, true) {
                NoTickWait::Wait => FirstTickWaitOutcome::KeepWaiting,
                NoTickWait::GameStillLoading => FirstTickWaitOutcome::GameStillLoading,
                NoTickWait::GiveUp => {
                    if since_scripts.is_some() {
                        FirstTickWaitOutcome::GiveUp(
                            "AmericasM could not hook this game build's script tick, so the world cannot sync. Update AmericasM or the game.",
                        )
                    } else {
                        FirstTickWaitOutcome::GiveUp(
                            "The game did not finish compiling shaders or starting in time. Let it finish loading, then reconnect.",
                        )
                    }
                }
            }
        }
        FirstTickSource::HookFailed => {
            let wait = since_attached.unwrap_or(since_connected);
            if wait >= first_tick_timeout(false) {
                FirstTickWaitOutcome::GiveUp(
                    "AmericasM could not hook this game build's script tick, so the world cannot sync. Update AmericasM or the game.",
                )
            } else {
                FirstTickWaitOutcome::KeepWaiting
            }
        }
    }
}

/// Evaluates whether the local player's environmental death is owned by a server death/respawn
/// resource (B10 — checks `player:downed`, `death:respawnPending`, and `spawn:alive == false`).
fn server_owns_local_death(
    state_bags: &americasm_proto::StateBagStore,
    local_pid: Option<PlayerId>,
) -> bool {
    let Some(pid) = local_pid else {
        return false;
    };
    let target = BagTarget::Player(pid);
    matches!(state_bags.get(target, "player:downed"), Some(BagValue::Bool(true)))
        || matches!(
            state_bags.get(target, "death:respawnPending"),
            Some(BagValue::Bool(true))
        )
        || matches!(state_bags.get(target, "spawn:alive"), Some(BagValue::Bool(false)))
}

/// Grace period before releasing an unclaimed local environmental death (B10).
fn env_death_release_timeout(server_controls_respawn: bool) -> Duration {
    if server_controls_respawn {
        Duration::from_secs(20)
    } else {
        Duration::from_secs(8)
    }
}

/// Applies the native outcome of a queued `(hp, downed)` write; re-queues up to
/// [`MAX_LOCAL_HEALTH_RETRIES`] ticks when a transient native write returns `false` (S13).
#[allow(clippy::too_many_arguments)]
fn apply_pending_local_health_outcome(
    pending: &mut Option<(f32, bool)>,
    retries: &mut u8,
    hp: f32,
    downed: bool,
    downed_ok: bool,
    revive_needed: bool,
    revive_ok: bool,
    health_ok: bool,
) -> bool {
    if downed_ok && (!revive_needed || revive_ok) && health_ok {
        *retries = 0;
        true
    } else if *retries < MAX_LOCAL_HEALTH_RETRIES {
        *retries = retries.saturating_add(1);
        *pending = Some((hp, downed));
        false
    } else {
        *retries = 0;
        false
    }
}

/// Bounded post-`Ready` recovery gate for Issue #35 (stationary world load with no local ped).
/// Never fires before world streaming has passed the AMD session-settle gate.
#[allow(clippy::too_many_arguments)]
fn should_retry_missing_local_ped(
    savefree_ready: bool,
    streaming_enabled: bool,
    frontend_or_paused: bool,
    local_ped: usize,
    missing_since: &mut Option<Instant>,
    next_retry_at: &mut Option<Instant>,
    retries: &mut u32,
    now: Instant,
) -> bool {
    if local_ped != 0 {
        *missing_since = None;
        *next_retry_at = None;
        *retries = 0;
        return false;
    }
    if !savefree_ready || !streaming_enabled || frontend_or_paused {
        return false;
    }
    let first = *missing_since.get_or_insert(now);
    if now.saturating_duration_since(first) < LOCAL_PED_STALL_GRACE {
        return false;
    }
    if *retries >= MAX_LOCAL_PED_RETRIES {
        return false;
    }
    if next_retry_at.is_some_and(|at| now < at) {
        return false;
    }
    *retries = retries.saturating_add(1);
    *next_retry_at = Some(now + LOCAL_PED_RETRY_INTERVAL);
    true
}

/// Cold boots can take over 105 s before the first script tick. Retain the
/// full startup budget for a registered source while bounding a missing hook.
fn first_tick_timeout(has_source: bool) -> Duration {
    if has_source {
        Duration::from_secs(240)
    } else {
        Duration::from_secs(45)
    }
}

/// How long the game may go without a script tick before the network poll thread steps in.
const SCRIPT_TICK_STALL: Duration = Duration::from_millis(80);

/// Default script-thread hang threshold (`10 s`) before the background poll thread captures a
/// lock-free `RtlVirtualUnwind` stall snapshot into `asi-crash.log`.
const STALL_WATCH_THRESHOLD_MS: u64 = 10_000;
/// Minimum cooldown (`15 s`) between consecutive stall snapshots so a persistent hang stays bounded.
const STALL_WATCH_COOLDOWN_MS: u64 = 15_000;
/// Maximum stall snapshots recorded per attach session.
const STALL_WATCH_MAX_SAMPLES: u32 = 8;

/// Lowest threshold the test setting may ask for: a normal frame must never count as a stall.
const STALL_WATCH_MIN_THRESHOLD_MS: u64 = 200;
/// Cooldown between snapshots when the test setting lowers the threshold.
const STALL_WATCH_TEST_COOLDOWN_MS: u64 = 2_000;

/// Threshold and cooldown of the stall watcher. Test setting `AMERICASM_STALL_WATCH_MS=<ms>`
/// lowers the threshold (not below [`STALL_WATCH_MIN_THRESHOLD_MS`]) so that a one-second frame
/// gets a snapshot of what the game was doing; unset or unreadable: the defaults.
fn stall_watch_timing(env: Option<&str>) -> (u64, u64) {
    match env.and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(ms) => (
            ms.clamp(STALL_WATCH_MIN_THRESHOLD_MS, STALL_WATCH_THRESHOLD_MS),
            STALL_WATCH_TEST_COOLDOWN_MS,
        ),
        None => (STALL_WATCH_THRESHOLD_MS, STALL_WATCH_COOLDOWN_MS),
    }
}

fn stall_watch_timing_from_env() -> (u64, u64) {
    stall_watch_timing(std::env::var("AMERICASM_STALL_WATCH_MS").ok().as_deref())
}

static STALL_WATCH_ENABLED: AtomicBool = AtomicBool::new(false);
static STALL_WATCH_LAST_TICK_MS: AtomicU64 = AtomicU64::new(0);
static STALL_WATCH_EPOCH: OnceLock<Instant> = OnceLock::new();

#[inline]
fn stall_watch_now_ms() -> u64 {
    let epoch = STALL_WATCH_EPOCH.get_or_init(Instant::now);
    epoch
        .elapsed()
        .as_millis()
        .min(u128::from(u64::MAX - 1)) as u64
        + 1
}

/// Arms (or disarms) the lock-free background script-thread stall watcher.
/// Respects `AMERICASM_STALL_WATCH=0` and stays 100% dormant when `mp_enabled == false`.
fn init_stall_watch(mp_enabled: bool) -> bool {
    STALL_WATCH_LAST_TICK_MS.store(0, Ordering::Release);
    let opted_out = std::env::var("AMERICASM_STALL_WATCH")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "0" | "false" | "off" | "no"));
    let armed = mp_enabled && !opted_out;
    STALL_WATCH_ENABLED.store(armed, Ordering::Release);
    let (threshold_ms, cooldown_ms) = stall_watch_timing_from_env();
    crate::diag_log::log(
        "stall_watch",
        &if armed {
            format!(
                "armed threshold_ms={threshold_ms} cooldown_ms={cooldown_ms} max_samples={STALL_WATCH_MAX_SAMPLES}"
            )
        } else {
            "off".to_owned()
        },
    );
    armed
}

/// Records a script-tick heartbeat for the background stall watcher and keeps the authorized
/// script-tick thread ID synced with RAGE9's active worker/fiber thread (lock-free, ~1 ns).
#[inline]
fn record_script_tick_heartbeat() {
    crate::native_invoker::register_current_as_script_main_thread();
    if STALL_WATCH_ENABLED.load(Ordering::Relaxed) {
        STALL_WATCH_LAST_TICK_MS.store(stall_watch_now_ms(), Ordering::Release);
    }
}

/// Pure, unit-testable rate-limiting gate governing when the background poll thread triggers a
/// lock-free `RtlVirtualUnwind` stall capture.
#[derive(Clone, Copy, Debug)]
struct StallWatchGate {
    threshold_ms: u64,
    cooldown_ms: u64,
    max_samples: u32,
    samples_taken: u32,
    last_sample_ms: u64,
}

impl StallWatchGate {
    const fn new(threshold_ms: u64, cooldown_ms: u64, max_samples: u32) -> Self {
        Self {
            threshold_ms,
            cooldown_ms,
            max_samples,
            samples_taken: 0,
            last_sample_ms: 0,
        }
    }

    fn should_sample(&mut self, armed: bool, last_tick_ms: u64, now_ms: u64) -> bool {
        if !armed || last_tick_ms == 0 || self.samples_taken >= self.max_samples {
            return false;
        }
        let stalled_ms = now_ms.saturating_sub(last_tick_ms);
        if stalled_ms < self.threshold_ms {
            return false;
        }
        if self.last_sample_ms != 0
            && now_ms.saturating_sub(self.last_sample_ms) < self.cooldown_ms
        {
            return false;
        }
        self.samples_taken = self.samples_taken.saturating_add(1);
        self.last_sample_ms = now_ms;
        true
    }
}

/// True when the background poll must keep the session alive: there is no game tick source at
/// all, or the source has not ticked for [`SCRIPT_TICK_STALL`] (loading screen, streaming hitch).
/// A host ABI callback is a tick source just like the call-site hook; treating it as missing
/// made the poll thread fight the game thread for the runtime lock 50 times a second.
fn script_tick_stalled(has_tick_source: bool, last_tick: Option<Instant>, now: Instant) -> bool {
    !has_tick_source
        || last_tick.is_none_or(|t| now.saturating_duration_since(t) >= SCRIPT_TICK_STALL)
}

/// Spawns a lightweight 20 ms (`50 Hz`) background transport poll & UDP heartbeat thread that keeps
/// `ClientTransport` handshaking, ACKing, and sending unblocked keepalives whenever `tick_hook`
/// is unavailable OR has not fired within the last 80 ms (e.g. during loading screens or brief
/// streaming hitches), preventing false server timeout kicks.
/// Terminates cleanly as soon as [`is_detaching`] becomes `true`.
pub fn spawn_transport_poll_thread() -> bool {
    if TRANSPORT_POLL_STARTED.swap(true, Ordering::AcqRel) {
        return true;
    }
    let spawned = std::thread::Builder::new()
        .name("cta-mp-net-poll".to_owned())
        .spawn(|| {
            let (threshold_ms, cooldown_ms) = stall_watch_timing_from_env();
            let mut stall_gate =
                StallWatchGate::new(threshold_ms, cooldown_ms, STALL_WATCH_MAX_SAMPLES);
            while !is_detaching() {
                std::thread::sleep(Duration::from_millis(20));
                if is_detaching() {
                    break;
                }
                if stall_gate.should_sample(
                    STALL_WATCH_ENABLED.load(Ordering::Acquire),
                    STALL_WATCH_LAST_TICK_MS.load(Ordering::Acquire),
                    stall_watch_now_ms(),
                ) {
                    let mark_tid = crate::native_invoker::script_main_thread_id();
                    let _ = crate::crash::capture_and_log_stall_snapshot(mark_tid);
                }
                let (should_bg_poll, should_keepalive) = runtime_lock()
                    .try_lock()
                    .map(|rt| {
                        let hitch = script_tick_stalled(
                            rt.tick_hook.is_some() || rt.host_tick_registered,
                            rt.last_script_tick,
                            Instant::now(),
                        );
                        let connecting = rt.transport.status() == ConnectionStatus::Connecting;
                        let connected = rt.transport.status() == ConnectionStatus::Connected;
                        (
                            rt.enabled && (hitch || connecting),
                            rt.enabled && connected && hitch,
                        )
                    })
                    .unwrap_or((false, false));
                if !should_bg_poll && !should_keepalive {
                    continue;
                }
                drain_overlay_commands(false);
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    if should_keepalive {
                        let _ = rt.transport.send_keepalive_heartbeat(Instant::now());
                    }
                    if should_bg_poll {
                        poll_transport_and_events(&mut rt);
                    }
                }
            }
        });
    if spawned.is_err() {
        TRANSPORT_POLL_STARTED.store(false, Ordering::Release);
        return false;
    }
    true
}

/// Evaluates whether 48 kHz Opus voice is enabled (defaults `true` unless `CTA_MP_VOICE=0|false`).
pub fn voice_enabled_from_env(env_val: Option<&str>) -> bool {
    !matches!(
        env_val.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "no" | "off")
    )
}

/// Initializes a 48 kHz Opus [`LiveAudioEngine`] when `enable_voice` is `true`.
/// Uses [`AudioBackendMode::AutoWasapi`] in production (falling back cleanly to headless if no
/// audio device is available) and returns `None` when voice is disabled.
pub fn init_voice_engine(
    enable_voice: bool,
    backend_mode: AudioBackendMode,
) -> Option<LiveAudioEngine> {
    if !enable_voice {
        return None;
    }
    Some(LiveAudioEngine::new(LiveAudioConfig {
        backend_mode,
        ..LiveAudioConfig::default()
    }))
}

/// Post-handshake encrypted event advertising V3 client `Lmp3Capabilities::CLIENT_IMPLEMENTED.bits()`.
pub const EVENT_LMP3_HELLO: &str = "__americasm:lmp3:hello";

/// Server reply event carrying negotiated `Lmp3Capabilities::bits()` (ignored by legacy V2 servers).
pub const EVENT_LMP3_ACK: &str = "__americasm:lmp3:ack";

/// Encodes client `Lmp3Capabilities` for `"__americasm:lmp3:hello"` (`0x<hex>`).
/// Capabilities this client advertises. Shared NPCs are left out unless the tester asked for
/// them, because their engine calls have not passed a two-player check in the game yet.
pub fn client_lmp3_caps_for(shared_npcs_opt_in: bool) -> Lmp3Capabilities {
    if shared_npcs_opt_in {
        Lmp3Capabilities::CLIENT_IMPLEMENTED | Lmp3Capabilities::V3_SHARED_NPCS
    } else {
        Lmp3Capabilities::CLIENT_IMPLEMENTED
    }
}

/// Capabilities this client advertises in this run (`AMERICASM_SHARED_NPCS=1` turns shared NPCs
/// on for testing; they are off otherwise).
pub fn client_lmp3_caps() -> Lmp3Capabilities {
    static OPT_IN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    client_lmp3_caps_for(*OPT_IN.get_or_init(|| {
        std::env::var("AMERICASM_SHARED_NPCS").is_ok_and(|v| v.trim() == "1")
    }))
}

pub fn encode_lmp3_hello_payload(caps: Lmp3Capabilities) -> Vec<u8> {
    format!("0x{:x}", caps.bits()).into_bytes()
}

/// Decodes a capability bitmask from `"__americasm:lmp3:ack"` payload bytes, supporting ASCII
/// `0x<hex>`, ASCII decimal, 10-byte `L3` TLV, raw 8-byte LE `u64`, and encoded script args.
pub fn parse_lmp3_caps_payload(payload: &[u8]) -> Option<Lmp3Capabilities> {
    if payload.is_empty() {
        return None;
    }
    if payload.len() == americasm_proto::LMP3_CAP_TLV_LEN
        && payload[0..2] == americasm_proto::LMP3_CAP_TLV_MAGIC
        && let Ok(caps) = decode_capability_tlv(payload)
    {
        return Some(caps);
    }
    if let Ok(text) = std::str::from_utf8(payload) {
        let trimmed = text.trim();
        if let Some(hex) = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
            && let Ok(bits) = u64::from_str_radix(hex, 16)
        {
            return Some(Lmp3Capabilities::from_raw(bits));
        }
        if !trimmed.is_empty()
            && trimmed.bytes().all(|b| b.is_ascii_digit())
            && let Ok(bits) = trimmed.parse::<u64>()
        {
            return Some(Lmp3Capabilities::from_raw(bits));
        }
        if !trimmed.is_empty()
            && trimmed.len() <= 16
            && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
            && let Ok(bits) = u64::from_str_radix(trimmed, 16)
        {
            return Some(Lmp3Capabilities::from_raw(bits));
        }
    }
    if payload.len() == 8 {
        let raw = u64::from_le_bytes([
            payload[0], payload[1], payload[2], payload[3], payload[4], payload[5], payload[6],
            payload[7],
        ]);
        return Some(Lmp3Capabilities::from_raw(raw));
    }
    if let Ok(args) = decode_script_args(payload) {
        match args.first() {
            Some(ScriptValue::Int(v)) if *v >= 0 => {
                return Some(Lmp3Capabilities::from_raw(*v as u64));
            }
            Some(ScriptValue::Str(s)) => return parse_lmp3_caps_payload(s.as_bytes()),
            _ => {}
        }
    }
    None
}

/// Applies an incoming `"__americasm:lmp3:ack"` payload against client `Lmp3Capabilities`.
pub fn apply_lmp3_ack(
    client_caps: Lmp3Capabilities,
    payload: &[u8],
) -> Option<ProtocolNegotiation> {
    let server_caps = parse_lmp3_caps_payload(payload)?;
    Some(negotiate_capabilities(client_caps, server_caps))
}

/// Counts active remote entities across OneSync scope tiers (`Near <= 40m`, `Mid <= 120m`, `Far <= 300m`).
pub fn compute_scope_tier_counts(
    local_pos: [f32; 3],
    remote_peds: &[(PlayerId, PlayerState)],
    remote_vehs: &[(NetEntityId, VehicleState)],
) -> (u32, u32, u32) {
    let mut near = 0u32;
    let mut mid = 0u32;
    let mut far = 0u32;
    let mut classify = |pos: [f32; 3]| {
        let dx = pos[0] - local_pos[0];
        let dy = pos[1] - local_pos[1];
        let dz = pos[2] - local_pos[2];
        let d2 = dx * dx + dy * dy + dz * dz;
        if !d2.is_finite() {
            return;
        }
        if d2 <= 40.0 * 40.0 {
            near += 1;
        } else if d2 <= 120.0 * 120.0 {
            mid += 1;
        } else if d2 <= 300.0 * 300.0 {
            far += 1;
        }
    };
    for (_, st) in remote_peds {
        classify(st.pos);
    }
    for (_, vst) in remote_vehs {
        classify(vst.pos);
    }
    (near, mid, far)
}

/// Builds a 3D Voice v2 [`CameraListenerPose`] from a live `grcViewport` camera snapshot when
/// available, falling back cleanly to the local player's position and heading.
pub fn camera_listener_pose(
    cam: Option<CameraProjectionSnapshot>,
    fallback_pos: [f32; 3],
    fallback_heading: f32,
) -> CameraListenerPose {
    if let Some(c) = cam
        && c.cam_pos.iter().all(|v| v.is_finite())
        && c.cam_fwd.iter().all(|v| v.is_finite())
    {
        let f = c.cam_fwd;
        let len_sq = f[0] * f[0] + f[1] * f[1] + f[2] * f[2];
        if len_sq > 1e-6 {
            let inv = 1.0 / len_sq.sqrt();
            let fwd = [f[0] * inv, f[1] * inv, f[2] * inv];
            let world_up = [0.0f32, 0.0, 1.0];
            let right = [
                fwd[1] * world_up[2] - fwd[2] * world_up[1],
                fwd[2] * world_up[0] - fwd[0] * world_up[2],
                fwd[0] * world_up[1] - fwd[1] * world_up[0],
            ];
            let up = [
                right[1] * fwd[2] - right[2] * fwd[1],
                right[2] * fwd[0] - right[0] * fwd[2],
                right[0] * fwd[1] - right[1] * fwd[0],
            ];
            return CameraListenerPose::new(c.cam_pos, fwd, right, up);
        }
    }
    CameraListenerPose::from_pos_heading(fallback_pos, fallback_heading)
}

pub struct AsiRuntime {
    dll_dir: Option<PathBuf>,
    host_abi: Option<ValidatedHostAbi>,
    host_tick_registered: bool,
    enabled: bool,
    title: Option<DiscoveredTitle>,
    config_path: Option<PathBuf>,
    config: MpConfig,
    masterlist_url: String,
    enable_voice: bool,
    voice: Option<LiveAudioEngine>,
    voice_ptt: bool,
    voice_range: VoiceRange,
    voice_radio_freq: u32,
    /// Open mic (voice activity sends the voice, besides push-to-talk), from the settings Voice tab.
    voice_open_mic: bool,
    transport: ClientTransport,
    world_sync: StandaloneWorldSync,
    projectile_sync: crate::projectile_sync::ProjectileSync,
    resources: ClientResourceManager,
    pending_despawn_all: bool,
    /// Set by `end_session_state()` so the next main script tick strips Server-A weapons, ejects
    /// from any Server-A vehicle, teleports off Server-A's position, restores full health, and
    /// unfreezes the local ped before any state is sent to Server B (Bug #2).
    pending_local_session_reset: bool,
    pending_respawn: Option<ServerRespawn>,
    // The respawn still owns placement and seat release even if this life has already ended.
    downed_after_respawn: bool,
    pending_force_teleport: Option<ForceTeleport>,
    pending_local_health: Option<(f32, bool)>,
    /// Until when a ped from a model swap gets its health back when it reads dead
    /// ([`LOCAL_SWAP_HEALTH_WINDOW`]).
    local_swap_health_until: Option<Instant>,
    pending_local_weapon: Option<u32>,
    /// Ammo the server gave with the last weapon (`GivePlayerWeapon`), used if the weapon has to
    /// be added to the inventory with the give request.
    local_weapon_ammo: i32,
    /// A weapon equipped on the local ped, when, and whether the give request was already tried:
    /// its inventory entry is checked a moment later.
    local_weapon_check: Option<(u32, Instant, bool)>,
    /// The `/gadget` item on its way into the hand (given, then drawn and checked).
    local_item_try: Option<crate::world_sync::ItemHoldTry>,
    /// What the weapon wheel lists (`GetOwnedWeapons`), the item in the hands, and when both
    /// were last read.
    owned_weapons: Vec<americasm_scripting::OwnedWeapon>,
    /// Weapons the server gave the local player this session (`combat:give_weapon`,
    /// `admin:giveweapon`, `combat:sync_loadout`, `/gadget`). Others the body owns (a game
    /// character's own loadout) are stripped, hidden from the wheel, and put away when drawn.
    granted_weapons: std::collections::HashSet<u32>,
    /// True after spawn, ped recreation/model swap, or `combat:sync_loadout`: the next tick
    /// strips ungranted archetype weapons to 0 ammo and re-stows missing `granted_weapons` (`WPN-01`/`WPN-03`).
    pending_body_loadout_sync: bool,
    /// Per-weapon total ammo ledger keyed by `game_item_for(hash)` for top-right reserve ammo display (`HUD-AMMO-01`).
    weapon_ammo_ledger: HashMap<u32, i32>,
    /// The item last put away for not being granted (logged once per item).
    unowned_holstered: u32,
    held_weapon: u32,
    /// When the server's clock last arrived (client `GetWorldTime` runs it on from there).
    world_env_at: Option<Instant>,
    owned_weapons_read_at: Option<Instant>,
    /// Chat and console lines typed while a join is in progress, sent once in the world.
    pending_console_commands: crate::pending_commands::PendingCommands,
    pending_open_creator: bool,
    creator_auto_swapped: bool,
    creator_anchor: Option<([f32; 3], f32)>,
    /// Where the player stood when the Creator moved them to [`americasm_proto::CREATOR_STAGE`].
    creator_return: Option<([f32; 3], f32)>,
    /// The last spot the server moved the player to this session (`SetPlayerCoords`). With a
    /// deferred creator (asx-identity) that is the spawn the player picked, and the new
    /// character lands there after the Creator.
    last_server_placement: Option<([f32; 3], f32)>,
    /// The join spawn the server sent this session (`cta:spawn:ServerRespawn` with reason
    /// `join`). A new character lands there after the Creator rather than at
    /// [`americasm_proto::NEW_CHARACTER_SPAWN`].
    server_join_spawn: Option<([f32; 3], f32)>,
    /// Set by the session reset: checks on the next ticks that the player really left the last
    /// server's spot, and holds their state back from the next server until they have.
    session_placement: Option<crate::session_switch::SessionPlacement>,
    /// Undoes a move of the player that the game's story script made (see `story_moves`).
    move_keeper: crate::story_moves::MoveKeeper,
    /// The seat the player sits in, given back when the story script's start takes it.
    seat_keeper: crate::story_moves::SeatKeeper,
    creator_ped_yaw: f32,
    creator_face_zoom: bool,
    /// QA wardrobe sweep in the Creator (only with `AMERICASM_QA_CAPTURE_DIR`).
    wardrobe_sweep: Option<crate::wardrobe_sweep::WardrobeSweep>,
    wardrobe_sweep_base: ParsedAppearance,
    wardrobe_sweep_poll: Instant,
    /// QA ped model sweep in the Creator (only with `AMERICASM_QA_CAPTURE_DIR`).
    model_sweep: Option<crate::model_sweep::ModelSweep>,
    model_sweep_poll: Instant,
    creator_frozen_ped: usize,
    creator_preview_appearance: Option<ParsedAppearance>,
    creator_preview_dirty: bool,
    local_driven_veh: Option<(u64, NetEntityId, Instant, usize)>,
    local_health: f32,
    /// The local player's own health on the server's scale (`100` = full), for the HUD bar and
    /// the health reports.
    local_health_server: f32,
    /// The local ped's dead threshold and when it was last read (re-read once a second).
    dead_threshold: f32,
    dead_threshold_at: Option<Instant>,
    police_quiet: crate::police_quiet::PoliceQuiet,
    car_radio_suppressor: crate::streamer_mode::CarRadioSuppressor,
    car_radio_block_controls: bool,
    minimap_force: crate::minimap::MinimapForce,
    hud_parts_hide: crate::hud_parts::HudPartsHide,
    /// Times the local ped's movement context was put back to `default` (sprint profile).
    move_context_resets: u32,
    /// The local ped's full health on the engine's scale, re-read with the threshold: its health
    /// pools' capacity, or what it reads while it has no health component (always full then).
    max_health: f32,
    /// The local ped's armor bar (`0..=100`), `None` without armor; re-read with the threshold.
    local_armor: Option<f32>,
    /// The armor bar a client script asked for (`SetPlayerArmour`), put on the worn pieces at the
    /// next armor read.
    pending_local_armor: Option<f32>,
    /// When the last own-health report went to the server, and the value it carried.
    last_vitals_sent: Option<(Instant, Vitals)>,
    /// Vehicle and seat of the last `local_seat` log line.
    last_seat_log: Option<(usize, i8)>,
    /// The local player sits in a seat another player holds.
    seat_yield: Option<LocalSeatYield>,
    /// Recent on-foot motion, discarded when the player or world changes.
    foot_anchor: Option<crate::world_sync::FootAnchor>,
    /// Whether the current blocked-walk stretch was logged.
    foot_blocked_logged: bool,
    /// The server health last written into the engine and what the engine read back after it.
    health_ref: Option<crate::world_sync::HealthRef>,
    /// Weapons seen firing through the fire hook. Others (fists, melee weapons) keep the click
    /// way, as they never go through the engine's fire call.
    hook_fired_weapons: std::collections::HashSet<u32>,
    local_downed: bool,
    /// When the local ped died to the environment and is held downed waiting for the server's
    /// death-respawn flow; released after a grace period if no server resource takes it over.
    env_death_at: Option<Instant>,
    /// Consecutive transient failures applying `pending_local_health` (S13).
    local_health_apply_retries: u8,
    /// When `attach_discovered` attached the game title module (Issue #39).
    attached_at: Option<Instant>,
    /// Whether `awaiting_title_attach` was already logged while shaders compile (Issue #39).
    awaiting_title_logged: bool,
    /// When the title was first seen starting a script thread (see [`SCRIPT_THREAD_SEEN`] — PR #45).
    scripts_seen_at: Option<Instant>,
    /// Whether the "still waiting for the game's scripts" line was logged for this connection (PR #45).
    waiting_for_scripts_logged: bool,
    /// Post-`Ready` missing local ped recovery timers/count (Issue #35).
    missing_local_ped_since: Option<Instant>,
    local_ped_retry_at: Option<Instant>,
    local_ped_retries: u32,
    /// When the last server respawn ran, and where it put the ped (death-loop check).
    last_respawn_exec: Option<(Instant, [f32; 3], f32)>,
    /// Watches the landing after a teleport (the area may not be streamed in yet).
    landing_guard: Option<crate::world_sync::LandingGuard>,
    /// The server's story switches last applied (`None`: the local config's own).
    story_bits_applied: Option<String>,
    /// The local config's switches, kept to go back to when a server sends none.
    local_switches: americasm_proto::SpDisableSwitches,
    /// A ped that stayed engine-dead through a respawn is being recreated: since when, and the
    /// respawn spot to put the new ped on.
    death_loop_fix: Option<(Instant, [f32; 3], f32)>,
    /// Local ped held down while downed (ragdoll, or frozen when the ragdoll signature does not
    /// resolve, so a downed player can never run around).
    downed_frozen_ped: usize,
    /// The game itself killed the local ped (a car, a fall) and we leave the body to it.
    local_engine_dead: bool,
    /// Since when the game's own death has played on the downed body.
    engine_dead_since: Option<Instant>,
    /// Engine-dead bodies brought back and held downed in this downed spell.
    engine_death_revives: u8,
    /// Since when an engine-dead downed body reads alive again (the game revived it itself).
    engine_alive_since: Option<Instant>,
    /// Since when a held-down player has been moving on foot (the ragdoll did not take).
    downed_walk_since: Option<Instant>,
    /// Last `downed_watch` log line.
    downed_watch_at: Option<Instant>,
    /// The local ped whose health component was created and its full health checked.
    health_max_ped: usize,
    /// Calls left to fix that ped's full health: the engine can put it straight back.
    health_max_tries: u8,
    /// The local ped the engine may not damage because it has no health above its dead line.
    band_guard_ped: usize,
    /// `americasm:playerReady` went out for this connection (see [`player_ready_now`]).
    player_ready_sent: bool,
    /// The local ped frozen by a server spawn hold (`SetPlayerSpawnHold`), 0 when none.
    spawn_hold_ped: usize,
    /// Where (and facing which way) the local player went down (freeze fallback only).
    downed_anchor: Option<([f32; 3], f32)>,
    /// Last ragdoll request that keeps a downed local player lying on the floor.
    downed_ragdoll_at: Option<Instant>,
    local_shot_seq: u32,
    last_local_shot_at: Option<Instant>,
    prev_fire_key_down: bool,
    boot_engage: crate::boot_engage::BootEngage,
    /// Watches for the engaged pad's stale forward (see oot_engage::PadWatch).
    pad_watch: crate::boot_engage::PadWatch,
    tick_hook: Option<CallSiteHook>,
    script_hook: Option<EntryDetour>,
    veh_spawn_gate_hook: Option<CallSiteHook>,
    weapon_fire_hook: Option<CallSiteHook>,
    cam_commit_hook: Option<CallSiteHook>,
    create_player_sync_req_hook: Option<CallSiteHook>,
    pause_ui_hooks: Option<PauseUiHooks>,
    story_purge_hooks: Option<StoryPurgeHooks>,
    just_no_script_hooks: Option<JustNoScriptHooks>,
    stability_hooks: Option<StabilityHooks>,
    native_invoker: Option<crate::native_invoker::NativeInvoker>,
    boot_machine: Option<SaveFreeBootMachine>,
    /// True once a one-shot post-connect protagonist model re-swap has been queued for a returning
    /// MP-base player whose boot ped ran before Story Lucia/Jason `+0x1C0/+0x1D8` pointers were ready.
    boot_protagonist_reswap_done: bool,
    state_send: state_send::StateSendPacer,
    last_voice_mix: Instant,
    last_blip_sweep: Instant,
    last_veh_pop_sync: Instant,
    last_health_log: Instant,
    /// Main-thread frame pacing for the 30 s `net_feel` diag line.
    frame_times: crate::net_feel::FrameTimeStats,
    /// Previous driven-vehicle pose, for the velocity and angular velocity we send.
    local_veh_motion: Option<LocalVehicleMotion>,
    last_script_tick: Option<Instant>,
    connected_at: Option<Instant>,
    last_connected_endpoint: String,
    nui_cache_dir: Option<PathBuf>,
    last_connected_server_name: String,
    entered_world_notified: bool,
    /// When the loading screen may hand over: resources in, world loaded (see `join_gate`).
    join: crate::join_gate::JoinTracker,
    join_ready: bool,
    join_last_step: Option<crate::join_gate::JoinStep>,
    join_failures_shown: Vec<(String, String)>,
    /// Remembered answers to "load this server's own game files?" (read on first use).
    stream_consent: Option<crate::stream_consent::ConsentStore>,
    /// The answer for the server this session is connected to.
    stream_answer: Option<crate::stream_consent::Choice>,
    /// The question the loading screen shows right now.
    stream_prompt_shown: Option<crate::stream_consent::Prompt>,
    /// The saved server list was already checked for this connection's server.
    stream_verified_checked: bool,
    /// `(server key, name)` of the server whose own game files are mounted in this process. The
    /// engine cannot unload them, so another server needs a game restart first.
    stream_mounted_from: Option<(String, String)>,
    /// The restart notice the loading screen shows right now (the other server's name).
    stream_restart_shown: Option<String>,
    last_loading_theme: Option<LoadingScreenTheme>,
    world_ready: bool,
    world_ready_since: Option<Instant>,
    /// Since when the question about the server's own game files waits for an answer.
    stream_prompt_since: Option<Instant>,
    /// When the world became ready (the `world_ready` log line); `world_ready_since` starts at
    /// the beginning of the settle before it.
    world_ready_at: Option<Instant>,
    /// A local character swap finished in this run of the game.
    first_local_swap_done: bool,
    /// The player was told their character waits for the story's boot intro.
    intro_hold_told: bool,
    character_locked: bool,
    last_error: Option<String>,
    scratch_remote_peds: Vec<(PlayerId, PlayerState)>,
    scratch_remote_vehs: Vec<(NetEntityId, VehicleState)>,
    vehicle_fires: crate::vehicle_fire::VehicleFires,
    scratch_speaker_positions: HashMap<PlayerId, [f32; 3]>,
    scratch_speaker_cabins: HashMap<PlayerId, CabinAcousticState>,
    active_speakers: HashMap<PlayerId, SpeakerActivity>,
    /// Players last reported to scripts as talking (`__americasm:voice:talking`), sorted.
    last_talking: Vec<PlayerId>,
    /// Server script events that arrived off the game's script tick (background transport
    /// poll), held for the next active tick so their handlers may call game natives.
    deferred_script_net_events: std::collections::VecDeque<(PlayerId, String, Vec<u8>)>,
    script_to_native_blips: HashMap<u32, u32>,
    /// Native blips of an ended session, removed by the next script tick.
    native_blips_to_release: Vec<u32>,
    /// What each script blip's game blip was last given (style, name, place, look).
    script_blip_sync: crate::script_blips::ScriptBlipSync,
    /// Last resource-monitor sample and when it was taken (see [`RESMON_SAMPLE_EVERY`]).
    resmon_entries: Vec<ResmonEntryRender>,
    resmon_sampled_at: Option<Instant>,
    prev_control_keys_down: u16,
    last_input_suppressed: bool,
    negotiated_lmp3_caps: Lmp3Capabilities,
    /// `true` once `EVENT_LMP3_ACK` has completed for the current connection; while `false`,
    /// `world_sync.pending_spawn_acks` is kept buffered instead of dropped (`R2-P1-1`).
    lmp3_negotiated: bool,
    keybinds: KeybindRegistry,
    script_keys: crate::script_keybinds::ScriptKeyDispatcher,
    engine_stream: crate::engine_stream::EngineStreamState,
    /// Network rates, CPU sampler and `net_statsFile` CSV for the F8 console.
    dev_feed: crate::dev_console::netstats::RuntimeFeed,
    stream_proof_requested: Option<Option<String>>,
    stream_signatures_warned: bool,
    /// Photo mode session (free camera, frozen ped, HUD hidden) while active.
    photo: Option<PhotoSession>,
    /// Staff freeze / noclip / spectate from the server's `admin:*` bags.
    staff: StaffSession,
    /// F8 `photo` / chat `/photo` asked to toggle photo mode on the next in-world tick.
    photo_toggle_requested: bool,
    photo_key_edge: crate::photo_mode::KeyEdge,
    photo_exit_edge: crate::photo_mode::KeyEdge,
    /// F9: write what this client knows about nearby players and cars into the log (vimp extra 9).
    capture_key_edge: crate::photo_mode::KeyEdge,
    /// F8 `capture` asked for one capture on the next in-world tick.
    capture_requested: bool,
    /// After photo mode ends on a key, keep the game's keyboard gated until that key is up, so
    /// the release of `Esc` does not reach the game as a fresh press and open the pause menu.
    photo_release_vk: Option<i32>,
    /// Server-replicated ground weapon drops + keybind edges (`drop` and `E` pickup).
    weapon_drops: crate::weapon_drops::WeaponDropClientState,
    weapon_drop_key_edge: crate::photo_mode::KeyEdge,
    indicator_key_edges: [crate::photo_mode::KeyEdge; 3],
    weapon_pickup_key_edge: crate::photo_mode::KeyEdge,
    netdump: ClientNetdumpRecorder,
    netdump_tick: u32,
    /// F06 persistent per-server player blocking state (voice + text + settings page).
    player_blocks: crate::player_blocks::ClientBlockManager,
    /// F08 cached rules prompt payload when it arrives before `americasm-loadingscreen` starts.
    pending_rules_prompt: Option<Vec<u8>>,
    /// F11 pre-allocated frame-event scratch buffer for `transport.tick_presentations_now`.
    presentation_events_buf: Vec<americasm_proto::PresentationFrameEvent>,
    /// V05 last observed live voice TX state (dispatches `cta:voice:txState` on transitions).
    last_voice_tx_active: bool,
    /// V3.0 zero-restart server-switch coordinator.
    session_switch: crate::session_switch::SessionSwitchCoordinator,
    /// V3.0 opt-in Discord Rich Presence IPC client (strictly Streamer-Mode redacted).
    discord_ipc: Option<crate::discord_ipc::DiscordIpcClient>,
    discord_last_update: Option<Instant>,
    /// The application id `discord_ipc` connected with.
    discord_ipc_app_id: String,
    /// Rich Presence the server's client scripts set; cleared when the session ends.
    discord_script: Option<crate::discord_ipc::ScriptPresence>,
    /// `SetDiscordAppId` from the server's client scripts; cleared when the session ends.
    discord_script_app_id: Option<String>,
    /// A script changed the presence since it was last sent.
    discord_presence_dirty: bool,
    /// Deduplicates processed graceful `ServerRestarting` notices by `(token_nonce, countdown_s)`.
    last_restart_notice_key: Option<([u8; 16], u16)>,
    /// Signed V3.0 priority reconnect token preserved across graceful-restart disconnect for
    /// pre-join `ClientAuth` attachment in `connect_transport_unlocked_with_priority_token`.
    pending_reconnect_priority_token: Option<(String, americasm_proto::lmp3::ReconnectPriorityToken)>,
}

// SAFETY: `AsiRuntime` is strictly synchronized behind the global `RUNTIME` `Mutex`.
unsafe impl Send for AsiRuntime {}

impl AsiRuntime {
    fn reset_foot_motion(&mut self) {
        self.foot_anchor = None;
        self.foot_blocked_logged = false;
    }

    fn begin_respawn(&mut self, respawn: &ServerRespawn) -> bool {
        let was_downed = self.local_downed;
        self.local_downed = std::mem::take(&mut self.downed_after_respawn);
        if self.local_downed {
            self.reset_downed_timers();
            self.engine_death_revives = 0;
            self.local_health = 0.;
            self.local_health_server = 0.;
            self.pending_local_health = Some((0., true));
            return was_downed;
        }
        self.local_health = if respawn.health.is_finite() {
            respawn.health.clamp(1.0, 200.0)
        } else {
            100.0
        };
        // A model swap can finish after this tick's health sample and before the next.
        self.local_health_server = self.local_health.min(SERVER_FULL_HEALTH);
        was_downed
    }

    fn queue_respawn(&mut self, respawn: ServerRespawn) {
        self.pending_respawn = Some(respawn);
        self.pending_force_teleport = None;
        self.downed_after_respawn = false;
        self.pending_local_health = None;
        self.env_death_at = None;
        self.local_health_apply_retries = 0;
        self.awaiting_title_logged = false;
        self.scripts_seen_at = None;
        self.waiting_for_scripts_logged = false;
        self.missing_local_ped_since = None;
        self.local_ped_retry_at = None;
        self.local_ped_retries = 0;
        self.death_loop_fix = None;
        self.last_respawn_exec = None;
    }

    fn queue_death(&mut self) {
        self.downed_after_respawn = self.pending_respawn.is_some();
        self.local_downed = true;
        self.local_health = 0.;
        self.pending_local_health = Some((0., true));
        self.last_respawn_exec = None;
        self.death_loop_fix = None;
    }

    fn queue_life_event(&mut self, local_pid: Option<PlayerId>, event: LifeEvent) {
        match event {
            LifeEvent::Teleport(tp) => {
                if is_valid_world_pos(tp.pos) {
                    crate::diag_log::log(
                        "force_teleport_queued",
                        &format!(
                            "pos=[{:.1},{:.1},{:.1}] reason={}",
                            tp.pos[0], tp.pos[1], tp.pos[2], tp.reason
                        ),
                    );
                    if let Some(spawn) = &mut self.pending_respawn {
                        // Keep the revive and on-foot unseat, but place the ped only once.
                        spawn.pos = tp.pos;
                        spawn.heading = tp.heading;
                    } else {
                        // A later poll can move us while the just-revived body is being
                        // recreated. Preserve the recovery deadline but never replay the old spot.
                        for (_, pos, heading) in self
                            .last_respawn_exec
                            .iter_mut()
                            .chain(self.death_loop_fix.iter_mut())
                        {
                            *pos = tp.pos;
                            *heading = tp.heading;
                        }
                        self.pending_force_teleport = Some(tp);
                    }
                }
            }
            LifeEvent::Damage(ack) => {
                if Some(ack.shooter_id) == local_pid || Some(ack.victim_id) == local_pid {
                    crate::diag_log::log(
                        "damage_ack",
                        &format!(
                            "role={} seq={} shooter={} victim={} accepted={} damage={:.1} remaining={:.1} lethal={}",
                            if Some(ack.victim_id) == local_pid {
                                "victim"
                            } else {
                                "shooter"
                            },
                            ack.shot_seq,
                            ack.shooter_id.raw(),
                            ack.victim_id.raw(),
                            ack.accepted,
                            ack.damage,
                            ack.remaining_health,
                            ack.lethal
                        ),
                    );
                }
                if ack.accepted && Some(ack.shooter_id) == local_pid {
                    crate::overlay_d3d12::notify_hitmarker(ack.lethal);
                }
                if ack.accepted && Some(ack.victim_id) == local_pid {
                    let hp = if ack.remaining_health.is_finite() {
                        ack.remaining_health.clamp(0.0, 200.0)
                    } else {
                        self.local_health
                    };
                    if ack.lethal {
                        self.queue_death();
                    } else if let Some(spawn) = &mut self.pending_respawn {
                        if !self.downed_after_respawn && ack.remaining_health.is_finite() {
                            spawn.health = hp;
                        }
                    } else {
                        self.local_health = hp;
                        self.pending_local_health = Some((hp, self.local_downed));
                    }
                }
            }
            LifeEvent::Death(died) => {
                self.world_sync.interrupt_emote(died.player_id);
                if Some(died.player_id) == local_pid {
                    self.queue_death();
                    crate::diag_log::log(
                        "local_player_downed",
                        &format!(
                            "killer={} weapon=0x{:08x}",
                            died.killer_id.map_or(0, PlayerId::raw),
                            died.weapon_hash
                        ),
                    );
                }
            }
            LifeEvent::Respawn(respawn) => {
                self.world_sync.interrupt_emote(respawn.player_id);
                // The server sends a respawn to everyone in the player's bucket: only ours moves
                // us. Taking every one teleported all players to the harbor when one respawned.
                if !server_respawn_is_ours(local_pid, &respawn) {
                    return;
                }
                if is_valid_world_pos(respawn.pos) {
                    crate::diag_log::log(
                        "server_respawn_queued",
                        &format!(
                            "pos=[{:.1},{:.1},{:.1}] hdg={:.2} hp={:.1}",
                            respawn.pos[0],
                            respawn.pos[1],
                            respawn.pos[2],
                            respawn.heading,
                            respawn.health
                        ),
                    );
                    self.queue_respawn(respawn);
                }
            }
            LifeEvent::ScriptSpawn(payload) => {
                if let Some(respawn) = parse_lua_server_respawn(&payload) {
                    crate::diag_log::log(
                        "server_respawn_queued",
                        &format!(
                            "source=lua pos=[{:.1},{:.1},{:.1}] hdg={:.2}",
                            respawn.pos[0], respawn.pos[1], respawn.pos[2], respawn.heading
                        ),
                    );
                    if lua_server_respawn_is_join(&payload) {
                        self.server_join_spawn = Some((respawn.pos, respawn.heading));
                    }
                    self.queue_respawn(respawn);
                }
            }
        }
    }

    /// Older servers send SetPlayerCoords and RevivePlayer together. The
    /// respawn must unseat this player before moving them. Executing the
    /// duplicate script teleport first would also teleport the driver's car.
    fn prepare_downed_update(&mut self) -> bool {
        if !self.local_downed {
            return false;
        }
        let Some(spawn) = &self.pending_respawn else {
            return true;
        };
        if self
            .pending_force_teleport
            .as_ref()
            .is_some_and(|tp| tp.reason == "script" && tp.pos == spawn.pos)
        {
            self.pending_force_teleport = None;
        }
        if matches!(self.pending_local_health, Some((_, true))) {
            self.pending_local_health = None;
        }
        // Keep local_downed set so the respawn path knows to unseat us.
        false
    }

    fn should_revive_settled_body(&mut self, now: Instant, dead_now: bool) -> bool {
        if dead_now && self.engine_alive_since.take().is_some() {
            // The game briefly brought us back. Wait out this new death too.
            self.engine_dead_since = Some(now);
        }
        dead_now
            && self.engine_death_revives < ENGINE_DEATH_MAX_REVIVES
            && self
                .engine_dead_since
                .is_some_and(|t| now.saturating_duration_since(t) >= ENGINE_DEATH_SETTLE)
    }

    fn record_ped_landing(&mut self, pos: [f32; 3], heading: f32, now: Instant) {
        // The next downed tick must hold the new spot after a successful on-foot move.
        // Never start a freeze for a body that is still in ragdoll.
        if self.local_downed && self.downed_anchor.is_some() {
            self.downed_anchor = Some((pos, heading));
        }
        self.landing_guard = Some(match &self.landing_guard {
            Some(guard) => guard.relanded(pos, heading, now),
            None => crate::world_sync::LandingGuard::new(pos, heading, now),
        });
    }

    fn downed_drift_correction(&self, pos: [f32; 3]) -> Option<([f32; 3], f32)> {
        let (anchor, heading) = self.downed_anchor?;
        let dx = pos[0] - anchor[0];
        let dy = pos[1] - anchor[1];
        (dx * dx + dy * dy > 0.04).then_some((anchor, heading))
    }

    fn needs_downed_ragdoll(&self, now: Instant) -> bool {
        self.downed_anchor.is_none()
            && self
                .downed_ragdoll_at
                .is_none_or(|at| now.saturating_duration_since(at) >= DOWNED_RAGDOLL_RENEW)
    }

    fn reset_downed_timers(&mut self) {
        self.local_engine_dead = false;
        self.engine_dead_since = None;
        self.engine_alive_since = None;
        self.downed_walk_since = None;
        self.downed_watch_at = None;
    }

    /// The new ped can occupy the same address. No freeze, ragdoll, engine
    /// death or health reading on the previous body applies to this one.
    fn on_local_ped_recreated(&mut self) {
        let local_pid = self.transport.local_player_id();
        self.on_local_ped_recreated_for(local_pid);
    }

    fn on_local_ped_recreated_for(&mut self, local_pid: Option<PlayerId>) {
        self.reset_foot_motion();
        self.reset_local_seat();
        self.reset_body_inventory();
        if let Some(pid) = local_pid {
            self.world_sync.clear_ped_emotes(pid);
        }
        self.band_guard_ped = 0;
        self.health_max_ped = 0;
        self.dead_threshold_at = None;
        self.health_ref = None;
        self.last_vitals_sent = None;
        self.downed_anchor = None;
        self.downed_frozen_ped = 0;
        self.downed_ragdoll_at = None;
        if self.local_engine_dead {
            crate::diag_log::log("local_engine_dead", "cleared: ped recreated");
        }
        self.reset_downed_timers();
        // Keep the server's downed spell, including the per-spell revive cap.
        if self.local_downed && self.pending_respawn.is_none() {
            self.pending_local_health = Some((0.0, true));
        }
    }

    fn model_swap_health(&self) -> f32 {
        if self.local_downed {
            0.0
        } else if self.local_health_server.is_finite() && self.local_health_server >= 1.0 {
            self.local_health_server.min(SERVER_FULL_HEALTH)
        } else {
            SERVER_FULL_HEALTH
        }
    }

    fn complete_local_model_swap(&mut self, now: Instant) {
        self.on_local_ped_recreated();
        self.local_swap_health_until = Some(now + LOCAL_SWAP_HEALTH_WINDOW);
        // Keep the player's health even if the new body starts alive and skips
        // recovery. Only a reading from the new body can anchor future changes.
        if !self.local_downed {
            self.health_ref = Some(crate::world_sync::HealthRef::new(
                self.model_swap_health(),
                now,
            ));
        }
    }

    fn reset_local_seat(&mut self) {
        self.local_driven_veh = None;
        self.local_veh_motion = None;
        self.last_seat_log = None;
        self.seat_yield = None;
    }

    fn yielding_seat(&self, vehicle: Option<usize>, seat: i8) -> bool {
        self.seat_yield
            .is_some_and(|y| vehicle == Some(y.veh) && seat == y.seat)
    }

    fn world_seat(&self, vehicle: Option<usize>, seat: i8) -> crate::world_sync::LocalSeat {
        if self.yielding_seat(vehicle, seat) {
            crate::world_sync::LocalSeat::Yielding(seat)
        } else {
            crate::world_sync::LocalSeat::Held(seat)
        }
    }

    fn correction_vehicle(
        &self,
        local_veh_ptr: Option<usize>,
        state: Option<&PlayerState>,
        synced_ptr_nid: Option<NetEntityId>,
    ) -> Option<usize> {
        // The last drive report may predate a seat change. Corrections run
        // before the next report can clear the cached car or update its ID.
        let (model, id, _, driven_ptr) = self.local_driven_veh?;
        let state = state?;
        let veh = local_veh_ptr?;
        (veh != 0
            && veh == driven_ptr
            && state.flags & player_flags::IN_VEHICLE != 0
            && state.seat_idx == 0
            && state.veh_model == model
            && (!id.is_valid() || synced_ptr_nid.is_none_or(|current| current == id))
            && !synced_ptr_nid.is_some_and(|id| self.transport.vehicle_removed(id))
            && !self.yielding_seat(local_veh_ptr, state.seat_idx))
        .then_some(veh)
    }

    // Pressing F can put us in another player's driver seat before the
    // engine moves us to a free passenger seat. Forget the last drive
    // report immediately, even if we get out before the next datagram.
    fn release_driver_if_passenger(
        &mut self,
        state: &PlayerState,
        local_veh_ptr: Option<usize>,
    ) -> bool {
        if state.flags & player_flags::IN_VEHICLE != 0
            && (state.seat_idx > 0 || self.yielding_seat(local_veh_ptr, state.seat_idx))
        {
            self.local_driven_veh = None;
            self.local_veh_motion = None;
            true
        } else {
            false
        }
    }

    fn closest_driven_car(&self, state: &PlayerState, driver: PlayerId) -> Option<NetEntityId> {
        americasm_proto::sync::nearest_owned_vehicle(
            self.transport.vehicles().values(),
            driver,
            state.veh_model,
            state.veh_pos,
        )
    }

    fn prepare_local_frame(
        &mut self,
        state: &mut PlayerState,
        local_veh_ptr: Option<usize>,
        synced_ptr_nid: Option<NetEntityId>,
        now: Instant,
    ) -> Option<LocalVehicleReport> {
        // A missing snapshot alone must never evict a driver. On a confirmed
        // removal, yield this binding before the send pacer so the world step
        // keeps the car tracked until the engine accepts the occupant's exit.
        if state.flags & player_flags::IN_VEHICLE != 0
            && state.seat_idx == 0
            && let Some(ptr) = local_veh_ptr.filter(|&ptr| ptr != 0)
            && synced_ptr_nid.is_some_and(|id| self.transport.vehicle_removed(id))
        {
            self.seat_yield = Some(LocalSeatYield::for_conflict(self.seat_yield, ptr, 0, now));
        }
        // The world step consumes a fresh engine read every frame. Only
        // transmitting is paced. A passenger must keep their car in scope
        // between datagrams, including a seat change or a new binding.
        // Skipping just the vehicle report still sends a LocalState claiming
        // the other player's seat. Keep the world tick informed while we move over.
        // A new guard or a put-back invalidates the pose read earlier this tick.
        // Sending it would let the server anchor its next correction to a point
        // below the map. Leave the send slot due for the first fresh sample.
        if self
            .landing_guard
            .as_ref()
            .is_some_and(|guard| !guard.can_report_position(state.pos, now))
            || (state.flags & player_flags::IN_VEHICLE != 0
                && self.yielding_seat(local_veh_ptr, state.seat_idx))
            || !self.state_send.due(now)
        {
            self.release_driver_if_passenger(state, local_veh_ptr);
            state.veh_net_id =
                if state.flags & player_flags::IN_VEHICLE != 0 && local_veh_ptr.is_some() {
                    synced_ptr_nid
                        .or_else(|| {
                            let me = self.transport.local_player_id()?;
                            if state.seat_idx == 0 {
                                self.closest_driven_car(state, me)
                            } else {
                                None
                            }
                        })
                        .unwrap_or(NetEntityId::NONE)
                } else {
                    NetEntityId::NONE
                };
            return None;
        }
        let local_pid = self.transport.local_player_id().unwrap_or(PlayerId::NONE);
        state.player_id = local_pid;
        Some(self.prepare_vehicle_send(state, local_veh_ptr, synced_ptr_nid, local_pid, now))
    }

    fn prepare_vehicle_send(
        &mut self,
        state: &mut PlayerState,
        local_veh_ptr: Option<usize>,
        synced_ptr_nid: Option<NetEntityId>,
        local_pid: PlayerId,
        now: Instant,
    ) -> LocalVehicleReport {
        let in_veh = (state.flags & player_flags::IN_VEHICLE) != 0;
        if self.release_driver_if_passenger(state, local_veh_ptr) {
            if let Some(nid) = synced_ptr_nid {
                state.veh_net_id = nid;
            }
            LocalVehicleReport::Skip
        } else if in_veh && state.seat_idx == 0 && state.veh_model != 0 && local_pid.is_valid() {
            let existing_owned =
                synced_ptr_nid.or_else(|| self.closest_driven_car(state, local_pid));
            let cur_ptr = local_veh_ptr.unwrap_or(0);
            let veh_net_id: NetEntityId;
            let should_send = match &mut self.local_driven_veh {
                Some((m, nid, last_create, ptr))
                    if *m == state.veh_model
                        && *ptr == cur_ptr
                        && (!nid.is_valid() || synced_ptr_nid.is_none_or(|id| id == *nid)) =>
                {
                    if !nid.is_valid()
                        && let Some(found) = existing_owned
                    {
                        *nid = found;
                    }
                    veh_net_id = *nid;
                    if nid.is_valid() {
                        true
                    } else if now.saturating_duration_since(*last_create) >= Duration::from_secs(3)
                    {
                        *last_create = now;
                        true
                    } else {
                        false
                    }
                }
                _ => {
                    self.local_veh_motion = None;
                    let nid = existing_owned.unwrap_or(NetEntityId::NONE);
                    veh_net_id = nid;
                    self.local_driven_veh = Some((state.veh_model, nid, now, cur_ptr));
                    true
                }
            };
            state.veh_net_id = veh_net_id;
            if should_send {
                LocalVehicleReport::Drive {
                    veh_net_id,
                    cur_ptr,
                }
            } else {
                LocalVehicleReport::Skip
            }
        } else {
            LocalVehicleReport::Park
        }
    }

    /// Only the last pose sampled while driving belongs to this car. Its
    /// address may already refer to another entity after the exit.
    fn take_parked_vehicle(&mut self, local_pid: PlayerId) -> Option<VehicleState> {
        let motion = self.local_veh_motion.take();
        let (model, net_id, _, ptr) = self.local_driven_veh.take()?;
        let pose = motion.filter(|m| m.ptr == ptr && ptr != 0 && net_id.is_valid())?;
        Some(VehicleState {
            net_id,
            owner: local_pid,
            model,
            pos: pose.pos,
            rot_quat: pose.rot_quat,
            vel: [0.0; 3],
            ang_vel: [0.0; 3],
            steer_angle: 0.0,
            flags: 0,
            seat_occupants: Vec::new(),
            inputs: None,
        })
    }

    fn apply_inventory_removal(&mut self, payload: &[u8]) {
        use americasm_proto::game_weapons::game_item_for;
        let Ok(args) = decode_script_args(payload) else {
            return;
        };
        let Some(ScriptValue::Int(raw)) = args.first() else {
            return;
        };
        let Ok(hash) = u32::try_from(*raw) else {
            return;
        };
        if hash == 0 || !self.granted_weapons.remove(&hash) {
            return;
        }

        // Two script IDs can name the same engine item. Keep the selection
        // while another grant still covers it, including a queued draw.
        let item = game_item_for(hash);
        if crate::world_sync::weapon_allowed(item, &self.granted_weapons) {
            return;
        }
        let removed = |id| game_item_for(id) == item;
        self.owned_weapons.retain(|entry| !removed(entry.hash));
        self.weapon_ammo_ledger.remove(&item);
        self.owned_weapons_read_at = None;
        if self
            .local_weapon_check
            .is_some_and(|(id, _, _)| removed(id))
        {
            self.local_weapon_check = None;
        }
        if self.pending_local_weapon.is_some_and(removed) {
            self.pending_local_weapon = None;
        }
        if removed(self.held_weapon) {
            self.held_weapon = 0;
            self.pending_local_weapon.get_or_insert(0);
        }
    }

    // Inventory reads and delayed equip retries refer to one engine body.
    // The server's grants and event sequence live for the whole connection.
    fn reset_body_inventory(&mut self) {
        self.local_weapon_check = None;
        self.local_item_try = None;
        self.owned_weapons.clear();
        self.held_weapon = 0;
        self.unowned_holstered = 0;
        self.owned_weapons_read_at = None;
        self.pending_body_loadout_sync = true;
        crate::world_sync::set_local_gadget(0);
    }

    /// Atomically replaces `granted_weapons` from the server's `combat:sync_loadout` snapshot,
    /// clears stale weapon cache, arms native body disarm + re-stow, and holsters if the currently
    /// held weapon is no longer authorized (`WPN-03`).
    fn apply_server_loadout_sync(&mut self, payload: &[u8]) {
        use americasm_proto::game_weapons::{game_item_for, is_handheld_item, is_unarmed};
        let Ok(args) = decode_script_args(payload) else {
            return;
        };
        let mut next_granted = std::collections::HashSet::new();
        for arg in args {
            if let ScriptValue::Int(raw) = arg {
                let hash = raw as u32;
                if !is_unarmed(hash) {
                    next_granted.insert(hash);
                }
            }
        }
        self.granted_weapons = next_granted;
        let granted = &self.granted_weapons;
        self.owned_weapons
            .retain(|entry| crate::world_sync::weapon_allowed(entry.hash, granted));
        self.weapon_ammo_ledger
            .retain(|&item, _| crate::world_sync::weapon_allowed(item, granted));
        for &g in granted {
            let item = game_item_for(g);
            if !is_handheld_item(item) {
                self.weapon_ammo_ledger
                    .entry(item)
                    .or_insert(LOCAL_WEAPON_DEFAULT_AMMO);
            }
        }
        self.owned_weapons_read_at = None;
        self.pending_body_loadout_sync = true;
        if self
            .pending_local_weapon
            .is_some_and(|w| !crate::world_sync::weapon_allowed(w, granted))
        {
            self.pending_local_weapon = Some(0);
        }
        if !crate::world_sync::weapon_allowed(self.held_weapon, granted) {
            self.held_weapon = 0;
            self.pending_local_weapon.get_or_insert(0);
        }
        let cur_gadget = crate::world_sync::local_gadget();
        if cur_gadget != 0 && !crate::world_sync::weapon_allowed(cur_gadget, granted) {
            crate::world_sync::set_local_gadget(0);
        }
    }

    fn clear_session_intents(&mut self) {
        self.vehicle_fires = Default::default();
        self.local_health_server = SERVER_FULL_HEALTH;
        self.downed_after_respawn = false;
        self.reset_local_seat();
        self.reset_body_inventory();
        self.pending_local_weapon = None;
        self.local_weapon_ammo = LOCAL_WEAPON_DEFAULT_AMMO;
        self.granted_weapons.clear();
        self.weapon_ammo_ledger.clear();
        self.weapon_drops.clear();
        self.projectile_sync = Default::default();
        self.weapon_drop_key_edge = crate::photo_mode::KeyEdge::default();
        self.indicator_key_edges = Default::default();
        self.weapon_pickup_key_edge = crate::photo_mode::KeyEdge::default();
        self.pending_body_loadout_sync = false;
        self.hook_fired_weapons.clear();
        self.local_shot_seq = 0;
        self.last_local_shot_at = None;
        self.prev_fire_key_down = false;
        PENDING_LOCAL_SHOTS.store(0, Ordering::Relaxed);
        self.pending_console_commands.clear();
        self.server_join_spawn = None;
        self.last_server_placement = None;
        self.last_respawn_exec = None;
        self.landing_guard = None;
        self.death_loop_fix = None;
    }

    /// Everything a session leaves behind on the client, reset when it ends: by a server or
    /// network disconnect, the player leaving, or a direct switch to another server. The world
    /// teardown itself (remote avatars, cars, blips, environment) runs on the next in-play
    /// script tick through `pending_despawn_all`. Callable from any thread: no engine calls.
    fn end_session_state(&mut self) {
        self.reset_foot_motion();
        // The server's variables (developer mode included) end with the session.
        crate::overlay_d3d12::reset_dev_stats();
        self.voice_ptt = false;
        self.voice = None;
        // The next server sets its own channel; never carry a radio channel across sessions.
        self.voice_range = VoiceRange::Normal;
        self.voice_radio_freq = 0;
        self.last_voice_tx_active = false;
        // Script sounds end and a script's game volume or mute is undone with the session.
        crate::script_audio::reset();
        crate::custom_radio::reset();
        // V04 / SND-03: mute session audio on disconnect only if a live world session had started.
        if should_mute_audio_on_session_end(self.entered_world_notified) {
            crate::process_audio::set_muted(true);
        }
        self.player_blocks.on_disconnected();
        crate::settings_tabs::pages::set_page(self.player_blocks.build_settings_page());
        self.pending_rules_prompt = None;
        self.presentation_events_buf.clear();
        self.resources.unload_all();
        self.nui_cache_dir = None;
        release_native_blips_on_game_thread(self);
        self.active_speakers.clear();
        self.last_talking.clear();
        self.deferred_script_net_events.clear();
        self.resources
            .set_entity_handles(americasm_script_lua::EntityHandles::default());
        crate::voice_listen::clear();
        set_script_server_endpoint("");
        crate::overlay_input::set_script_chat_enabled(true);
        crate::overlay_ui::reset_script_nametag_distance();
        SCRIPT_VOICE_REQUEST.store(0, Ordering::Relaxed);
        if SCRIPT_VOICE_OFF.swap(false, Ordering::Relaxed) && !USER_VOICE_OFF.load(Ordering::Relaxed)
        {
            apply_voice_enabled(self, true);
        }
        self.negotiated_lmp3_caps = Lmp3Capabilities::NONE;
        self.lmp3_negotiated = false;
        crate::diag_log::set_active_protocol_version(americasm_proto::PROTOCOL_VERSION);
        self.prev_control_keys_down = 0;
        self.connected_at = None;
        self.entered_world_notified = false;
        self.join_ready = false;
        self.pending_despawn_all = true;
        self.pending_local_session_reset = true;
        self.clear_session_intents();
        self.pending_respawn = None;
        self.pending_force_teleport = None;
        self.pending_local_health = None;
        self.health_ref = None;
        self.last_vitals_sent = None;
        self.pending_open_creator = false;
        self.creator_auto_swapped = false;
        // A Creator left open on the old server must not land the player on its return spot.
        self.creator_return = None;
        // The next script tick runs a fresh reset and placement.
        self.session_placement = None;
        self.move_keeper.reset();
        self.seat_keeper.reset();
        self.boot_protagonist_reswap_done = false;
        self.player_ready_sent = false;
        self.spawn_hold_ped = 0;
        self.world_env_at = None;
        self.local_health = 100.0;
        self.local_downed = false;
        self.env_death_at = None;
        self.local_health_apply_retries = 0;
        self.awaiting_title_logged = false;
        self.scripts_seen_at = None;
        self.waiting_for_scripts_logged = false;
        self.missing_local_ped_since = None;
        self.local_ped_retry_at = None;
        self.local_ped_retries = 0;
        // The script tick still needs the old freeze marker to release a live ped.
        self.reset_downed_timers();
        self.engine_death_revives = 0;
        self.world_sync.queue_env_release();
        crate::world_sync::set_block_ambient_vehicles(false);
        self.session_switch.abort_to_idle();
        if let Some(ref mut ipc) = self.discord_ipc {
            let _ = ipc.clear_presence();
        }
        self.discord_script = None;
        self.discord_script_app_id = None;
        self.discord_presence_dirty = false;
    }

    /// Swaps in a freshly connected transport. A session still running on the old one is ended
    /// first, so its avatars, cars and blips are torn down instead of leaking into the next
    /// server's instance (a direct switch never produces a `Disconnected` event).
    fn install_transport(&mut self, connected: ClientTransport, reason: &str) {
        // A session whose drop was not polled yet still counts: its `Disconnected` event goes
        // with the old transport, and without this its reset would never run.
        let had_session = self.transport.status() != ConnectionStatus::Disconnected
            || self.connected_at.is_some();
        let cleared_peds = self.world_sync.tracked_avatar_count();
        let cleared_vehs = self.world_sync.tracked_vehicle_count();
        let cleared_resmon = self.resmon_entries.len();
        self.transport.disconnect(reason);
        if had_session {
            self.end_session_state();
        } else {
            self.clear_session_intents();
        }
        self.resmon_entries.clear();
        // Auto-connect and manual switches must select the same isolated
        // profile. Resolving the host data directory probes the filesystem:
        // do it once here, never on a movement tick.
        self.last_connected_endpoint = normalize_server_endpoint(&self.config.server);
        set_script_server_endpoint(&self.last_connected_endpoint);
        self.last_connected_server_name.clear();
        self.last_restart_notice_key = None;
        // Drop any cached priority token if switching to a different server endpoint.
        if self
            .pending_reconnect_priority_token
            .as_ref()
            .is_some_and(|(ep, _)| ep != &self.last_connected_endpoint)
        {
            self.pending_reconnect_priority_token = None;
        }
        self.nui_cache_dir = (std::env::var("AMERICASM_NUI").as_deref() != Ok("0")).then(|| {
            let root = crate::isolation::resolve_data_dir(self.dll_dir.as_deref()).join("nui-cache");
            americasm_nui::nui_profile_dir_for_server(&root, &self.last_connected_endpoint)
        });
        self.transport = connected;
        // The ASI reads the current store directly, including on reconnect.
        self.transport.set_bag_notifications(false);
        self.transport.set_voice_reception(self.enable_voice);
        crate::overlay_d3d12::clear_restart_hold();
        let now = Instant::now();
        if !self.last_connected_endpoint.is_empty() {
            if !matches!(
                self.session_switch.phase(),
                crate::session_switch::SwitchPhase::Idle
                    | crate::session_switch::SwitchPhase::Active
            ) {
                self.session_switch.abort_to_idle();
            }
            let _ = self.session_switch.begin_switch(
                crate::session_switch::SwitchTarget {
                    server_addr: self.last_connected_endpoint.clone(),
                    server_name: self.last_connected_server_name.clone(),
                    priority_token: None,
                },
                now,
            );
            let _ = self.session_switch.finish_draining();
            let _ = self.session_switch.complete_subsystem_reset(
                cleared_peds,
                cleared_vehs,
                cleared_resmon,
                now,
            );
        }
    }

    fn new() -> Self {
        let now = Instant::now();
        let voice_env = std::env::var("AMERICASM_VOICE")
            .ok()
            .or_else(|| std::env::var("CTA_MP_VOICE").ok());
        let enable_voice = voice_enabled_from_env(voice_env.as_deref());
        USER_VOICE_OFF.store(!enable_voice, Ordering::Relaxed);
        VOICE_ON.store(enable_voice, Ordering::Relaxed);
        let mut transport = ClientTransport::new();
        transport.set_bag_notifications(false);
        transport.set_voice_reception(enable_voice);
        Self {
            dll_dir: None,
            host_abi: None,
            host_tick_registered: false,
            enabled: false,
            title: None,
            config_path: None,
            config: MpConfig::default(),
            masterlist_url: default_masterlist_url(),
            enable_voice,
            voice: None,
            voice_ptt: false,
            voice_range: VoiceRange::Normal,
            voice_radio_freq: 0,
            voice_open_mic: false,
            transport,
            world_sync: StandaloneWorldSync::new(),
            projectile_sync: Default::default(),
            resources: ClientResourceManager::new(),
            pending_despawn_all: false,
            pending_local_session_reset: false,
            pending_respawn: None,
            downed_after_respawn: false,
            pending_force_teleport: None,
            pending_local_health: None,
            local_swap_health_until: None,
            pending_local_weapon: None,
            local_weapon_ammo: LOCAL_WEAPON_DEFAULT_AMMO,
            local_weapon_check: None,
            local_item_try: None,
            owned_weapons: Vec::new(),
            granted_weapons: std::collections::HashSet::new(),
            pending_body_loadout_sync: false,
            weapon_ammo_ledger: HashMap::new(),
            unowned_holstered: 0,
            held_weapon: 0,
            world_env_at: None,
            owned_weapons_read_at: None,
            pending_console_commands: crate::pending_commands::PendingCommands::new(),
            pending_open_creator: false,
            creator_auto_swapped: false,
            creator_anchor: None,
            creator_return: None,
            last_server_placement: None,
            server_join_spawn: None,
            session_placement: None,
            move_keeper: crate::story_moves::MoveKeeper::default(),
            seat_keeper: crate::story_moves::SeatKeeper::default(),
            creator_ped_yaw: 0.0,
            creator_face_zoom: false,
            wardrobe_sweep: None,
            wardrobe_sweep_base: ParsedAppearance::default(),
            wardrobe_sweep_poll: Instant::now(),
            model_sweep: None,
            model_sweep_poll: Instant::now(),
            creator_frozen_ped: 0,
            creator_preview_appearance: None,
            creator_preview_dirty: false,
            local_driven_veh: None,
            local_health: 100.0,
            local_health_server: 100.0,
            dead_threshold: 100.0,
            dead_threshold_at: None,
            police_quiet: crate::police_quiet::PoliceQuiet::default(),
            car_radio_suppressor: crate::streamer_mode::CarRadioSuppressor::default(),
            car_radio_block_controls: false,
            minimap_force: crate::minimap::MinimapForce::default(),
            hud_parts_hide: crate::hud_parts::HudPartsHide::default(),
            move_context_resets: 0,
            max_health: 100.0,
            local_armor: None,
            pending_local_armor: None,
            last_vitals_sent: None,
            last_seat_log: None,
            seat_yield: None,
            foot_anchor: None,
            foot_blocked_logged: false,
            health_ref: None,
            hook_fired_weapons: std::collections::HashSet::new(),
            local_downed: false,
            env_death_at: None,
            local_health_apply_retries: 0,
            attached_at: None,
            awaiting_title_logged: false,
            scripts_seen_at: None,
            waiting_for_scripts_logged: false,
            missing_local_ped_since: None,
            local_ped_retry_at: None,
            local_ped_retries: 0,
            last_respawn_exec: None,
            landing_guard: None,
            story_bits_applied: None,
            local_switches: americasm_proto::SpDisableSwitches::default(),
            death_loop_fix: None,
            downed_frozen_ped: 0,
            local_engine_dead: false,
            engine_dead_since: None,
            engine_death_revives: 0,
            engine_alive_since: None,
            downed_walk_since: None,
            downed_watch_at: None,
            health_max_ped: 0,
            health_max_tries: 0,
            band_guard_ped: 0,
            player_ready_sent: false,
            spawn_hold_ped: 0,
            downed_anchor: None,
            downed_ragdoll_at: None,
            local_shot_seq: 0,
            last_local_shot_at: None,
            prev_fire_key_down: false,
            boot_engage: crate::boot_engage::BootEngage::default(),
            pad_watch: crate::boot_engage::PadWatch::default(),
            tick_hook: None,
            script_hook: None,
            veh_spawn_gate_hook: None,
            weapon_fire_hook: None,
            cam_commit_hook: None,
            create_player_sync_req_hook: None,
            pause_ui_hooks: None,
            story_purge_hooks: None,
            just_no_script_hooks: None,
            stability_hooks: None,
            native_invoker: None,
            boot_machine: None,
            boot_protagonist_reswap_done: false,
            state_send: state_send::StateSendPacer::new(now),
            last_voice_mix: now,
            last_blip_sweep: now,
            last_veh_pop_sync: now,
            last_health_log: now,
            frame_times: crate::net_feel::FrameTimeStats::default(),
            local_veh_motion: None,
            last_script_tick: None,
            connected_at: None,
            last_connected_endpoint: String::new(),
            nui_cache_dir: None,
            last_connected_server_name: String::new(),
            entered_world_notified: false,
            join: crate::join_gate::JoinTracker::default(),
            join_ready: false,
            join_last_step: None,
            join_failures_shown: Vec::new(),
            stream_consent: None,
            stream_answer: None,
            stream_mounted_from: None,
            stream_restart_shown: None,
            stream_prompt_shown: None,
            stream_verified_checked: false,
            last_loading_theme: None,
            world_ready: false,
            world_ready_since: None,
            stream_prompt_since: None,
            world_ready_at: None,
            first_local_swap_done: false,
            intro_hold_told: false,
            character_locked: false,
            last_error: None,
            scratch_remote_peds: Vec::new(),
            scratch_remote_vehs: Vec::new(),
            vehicle_fires: Default::default(),
            scratch_speaker_positions: HashMap::new(),
            scratch_speaker_cabins: HashMap::new(),
            active_speakers: HashMap::new(),
            last_talking: Vec::new(),
            deferred_script_net_events: std::collections::VecDeque::new(),
            script_to_native_blips: HashMap::new(),
            native_blips_to_release: Vec::new(),
            script_blip_sync: crate::script_blips::ScriptBlipSync::default(),
            resmon_entries: Vec::new(),
            resmon_sampled_at: None,
            prev_control_keys_down: 0,
            last_input_suppressed: false,
            negotiated_lmp3_caps: Lmp3Capabilities::NONE,
            lmp3_negotiated: false,
            keybinds: KeybindRegistry::new(),
            script_keys: crate::script_keybinds::ScriptKeyDispatcher::new(),
            engine_stream: crate::engine_stream::EngineStreamState::new(),
            dev_feed: crate::dev_console::netstats::RuntimeFeed::default(),
            stream_proof_requested: None,
            stream_signatures_warned: false,
            photo: None,
            staff: StaffSession::default(),
            photo_toggle_requested: false,
            photo_key_edge: crate::photo_mode::KeyEdge::default(),
            photo_exit_edge: crate::photo_mode::KeyEdge::default(),
            capture_key_edge: crate::photo_mode::KeyEdge::default(),
            capture_requested: false,
            photo_release_vk: None,
            weapon_drops: crate::weapon_drops::WeaponDropClientState::new(),
            weapon_drop_key_edge: crate::photo_mode::KeyEdge::default(),
            indicator_key_edges: Default::default(),
            weapon_pickup_key_edge: crate::photo_mode::KeyEdge::default(),
            netdump: ClientNetdumpRecorder::default(),
            netdump_tick: 0,
            player_blocks: crate::player_blocks::ClientBlockManager::new(),
            pending_rules_prompt: None,
            presentation_events_buf: Vec::with_capacity(8),
            last_voice_tx_active: false,
            session_switch: crate::session_switch::SessionSwitchCoordinator::new(),
            discord_ipc: None,
            discord_last_update: None,
            discord_ipc_app_id: String::new(),
            discord_script: None,
            discord_script_app_id: None,
            discord_presence_dirty: false,
            last_restart_notice_key: None,
            pending_reconnect_priority_token: None,
        }
    }

    fn stream_consent_store(&mut self) -> &mut crate::stream_consent::ConsentStore {
        if self.stream_consent.is_none() {
            let dir = self.data_mp_dir();
            self.stream_consent = Some(crate::stream_consent::ConsentStore::load(&dir));
        }
        self.stream_consent.get_or_insert_with(Default::default)
    }

    /// The player's answer for the connected server: this session's, else the remembered one.
    fn stream_answer_for_session(&mut self) -> Option<crate::stream_consent::Choice> {
        if self.stream_answer.is_none() {
            let endpoint = self.last_connected_endpoint.clone();
            self.stream_answer = self.stream_consent_store().get(&endpoint);
        }
        if self.stream_answer.is_none() && !self.stream_verified_checked {
            // Servers the directory owner verified load their files without the question. The
            // saved server list is read once per connection, never per tick.
            self.stream_verified_checked = true;
            let cache = self.data_mp_dir().join("masterlist_cache.txt");
            let verified = americasm_browser::cached_verified_endpoints(&cache);
            if crate::stream_consent::is_verified(&self.last_connected_endpoint, &verified) {
                crate::diag_log::log(
                    "stream_consent",
                    &format!("server={} verified by the directory", self.last_connected_endpoint),
                );
                self.stream_answer = Some(crate::stream_consent::Choice::Allow);
            }
        }
        self.stream_answer
    }

    fn data_mp_dir(&self) -> PathBuf {
        self.effective_config_path()
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| crate::isolation::resolve_data_dir(self.dll_dir.as_deref()))
    }

    fn protocol_mode_label(&self) -> &'static str {
        if self.negotiated_lmp3_caps.is_empty() {
            "LMP2"
        } else {
            "LMP3"
        }
    }

    /// Lazily initializes `cta-voice` (48 kHz Opus + WASAPI with headless fallback) ONLY when
    /// MP is active and `enable_voice` is true (never touches audio hardware in dormant SP!).
    fn ensure_voice_initialized(&mut self) {
        if !self.enabled
            || !self.enable_voice
            || self.voice.is_some()
            || self.transport.status() != ConnectionStatus::Connected
        {
            return;
        }
        if let Some(mut eng) = init_voice_engine(true, AudioBackendMode::AutoWasapi) {
            eng.set_push_to_talk(self.voice_ptt);
            eng.set_range(self.voice_range);
            eng.set_radio_freq(self.voice_radio_freq);
            eng.set_vad_enabled(self.voice_open_mic);
            self.player_blocks.sync_voice_engine_all(&mut eng);
            crate::voice_listen::apply_all(&mut eng);
            self.voice = Some(eng);
        }
    }

    pub fn is_attached(&self) -> bool {
        self.title.is_some()
    }

    pub fn masterlist_url(&self) -> &str {
        &self.masterlist_url
    }

    pub fn status_json(&self) -> String {
        let sum = self.transport.summary();
        let identity = self.transport.identity_id().map_or("", |id| id.as_str());
        let source = self.title.map_or("none", |t| t.source.as_str());
        let base = self.title.map_or(0, |t| t.base);
        let local_id = sum.local_player_id.map_or(0, |p| p.raw());
        let pause_ui_hook_count = self
            .pause_ui_hooks
            .as_ref()
            .map_or(0, PauseUiHooks::installed_count);
        let world_sync_ready = self.title.is_some_and(|t| t.world_sync.is_some());
        let (voice_live, voice_headless) = self.voice.as_ref().map_or((false, false), |v| {
            let st = v.status();
            (st.capture_live || st.playback_live, st.headless)
        });
        let err = sum
            .last_error
            .as_deref()
            .or(self.last_error.as_deref())
            .unwrap_or("");
        format!(
            r#"{{"enabled":{},"attached":{},"discovery_source":"{}","title_base":"0x{:016x}","status":"{}","protocol":"{}","lmp3_caps":{},"encrypted":{},"identity_id":"{}","character_locked":{},"local_player_id":{},"player_count":{},"max_players":{},"server_profile":"{}","rtt_ms":{},"rx_packets_per_sec":{},"server":"{}","masterlist_url":"{}","host_ui_active":{},"overlay_active":{},"voice_enabled":{},"voice_live":{},"voice_headless":{},"voice_ptt":{},"blips_swept":{},"world_sync_ready":{},"remote_peds":{},"remote_vehicles":{},"pause_ui_hooks":{},"pause_tabs_hidden":{},"map_rails_hidden":{},"pause_apps_blocked":{},"last_error":"{}"}}"#,
            self.enabled,
            self.title.is_some(),
            source,
            base,
            sum.status.as_str(),
            self.protocol_mode_label(),
            self.negotiated_lmp3_caps.bits(),
            self.transport.is_encrypted(),
            escape_json(identity),
            self.character_locked,
            local_id,
            sum.player_count,
            sum.max_players,
            sum.server_profile.as_str(),
            sum.rtt_ms,
            sum.rx_packets_per_sec,
            escape_json(&self.config.server),
            escape_json(&self.masterlist_url),
            is_host_ui_active(),
            crate::overlay_d3d12::is_overlay_active(),
            self.enable_voice,
            voice_live,
            voice_headless,
            self.voice_ptt,
            BLIPS_SWEPT.load(Ordering::Relaxed),
            world_sync_ready,
            self.world_sync.active_ped_count(),
            self.world_sync.active_vehicle_count(),
            pause_ui_hook_count,
            crate::pause_ui::tabs_hidden_count(),
            crate::pause_ui::rails_hidden_count(),
            crate::pause_ui::blocked_apps_count(),
            escape_json(err),
        )
    }

    fn effective_config_path(&self) -> PathBuf {
        if let Some(ref cfg) = self.config_path {
            return cfg.clone();
        }
        if let Some(ref abi) = self.host_abi
            && let Some(ref dir) = abi.data_mp_dir
        {
            return dir.join(crate::isolation::CONFIG_FILENAME);
        }
        resolve_config_path(self.dll_dir.as_deref())
    }

    fn resolved_identity_path(&self) -> PathBuf {
        let cfg = self.effective_config_path();
        resolve_identity_key_path_for(&cfg)
    }

    fn diag_log_path(&self) -> PathBuf {
        let cfg = self.effective_config_path();
        match cfg.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.join(ASI_DIAG_LOG_FILENAME),
            _ => PathBuf::from(ASI_DIAG_LOG_FILENAME),
        }
    }

    /// Loads or generates the persistent Ed25519 `identity.key` beside `multiplayer.ini` /
    /// `data-mp` (matching R22/R23). Never called when dormant in singleplayer (`!enabled`).
    fn ensure_identity_loaded(&mut self) {
        if self.transport.identity_id().is_some() {
            return;
        }
        let raw_key_path = self.resolved_identity_path();
        let key_path = match crate::sp_isolation::guard_mp_write_path(&raw_key_path) {
            Ok(p) => p,
            Err(err) => {
                self.last_error = Some(format!("identity path rejected: {err}"));
                return;
            }
        };
        if let Err(err) = self.transport.load_or_create_identity(&key_path) {
            self.last_error = Some(format!("identity load failed: {err}"));
        }
    }
}

/// Performs DNS resolution, Ed25519 identity loading, TOFU `known_servers.json` lookup,
/// UDP socket bind, and initial LMP2 handshake packet send **completely outside `RUNTIME` mutex**
/// so network/DNS stalls NEVER contend with the game main thread's `on_script_tick`!
pub fn connect_transport_unlocked(
    key_path: &Path,
    server_addr: &str,
    nickname: &str,
    ped_model: u64,
) -> Result<ClientTransport, String> {
    connect_transport_unlocked_with_priority_token(key_path, server_addr, nickname, ped_model, None)
}

/// Same as [`connect_transport_unlocked`], additionally attaching an optional signed V3.0
/// [`americasm_proto::lmp3::ReconnectPriorityToken`] onto the freshly allocated [`ClientTransport`]
/// before sending `ClientAuth` so returning players bypass `"server full"` after a graceful restart.
pub fn connect_transport_unlocked_with_priority_token(
    key_path: &Path,
    server_addr: &str,
    nickname: &str,
    ped_model: u64,
    priority_token: Option<americasm_proto::lmp3::ReconnectPriorityToken>,
) -> Result<ClientTransport, String> {
    let safe_key_path = crate::sp_isolation::guard_mp_write_path(key_path)?;
    let normalized = normalize_server_endpoint(server_addr);
    let mut transport = ClientTransport::new();
    if let Err(err) = transport.load_or_create_identity(&safe_key_path) {
        tracing::error!(%err, path = %safe_key_path.display(), "asi: aborting connect after identity.key load failure");
        return Err(format!(
            "failed to load or create persistent identity at '{}': {err}",
            safe_key_path.display()
        ));
    }
    let known_path = crate::sp_isolation::guard_mp_write_path(
        &safe_key_path.with_file_name("known_servers.json"),
    )?;
    transport.set_known_servers_path(&known_path);
    if priority_token.is_some() {
        transport.set_reconnect_priority_token(priority_token);
    }
    let pinned = KnownServersStore::load(&known_path)
        .ok()
        .and_then(|store| store.get(&normalized).copied());
    let res = if let Some(expected_pub) = pinned {
        transport.connect_pinned(&normalized, nickname, ped_model, expected_pub)
    } else {
        transport.connect(&normalized, nickname, ped_model)
    };
    res.map(|()| transport).map_err(|e| e.to_string())
}

pub fn runtime_lock() -> &'static Mutex<AsiRuntime> {
    RUNTIME.get_or_init(|| Mutex::new(AsiRuntime::new()))
}

/// Initializes `dll_dir` and evaluates the strict SP isolation gate.
pub fn init_isolation(dll_dir: Option<PathBuf>) -> bool {
    let enabled = is_mp_enabled(dll_dir.as_deref());
    if let Ok(mut rt) = runtime_lock().lock() {
        rt.dll_dir = dll_dir;
        rt.enabled = enabled;
    }
    enabled
}

/// Applies a validated [`ValidatedHostAbi`] handoff from an emulator fork:
/// - Records optional `data_mp_dir`; wires `near_alloc` and `register_tick_cb` only when MP is enabled.
/// - Installs the MP-only VEH crash handler into `<data_mp_dir>/asi-crash.log` when MP is enabled.
/// - If `module_base` & `module_size` were provided, attaches immediately via Layer 1; otherwise
///   leaves PEB/VAD discovery active as fallback and returns `true`.
pub fn init_host_abi(abi: ValidatedHostAbi) -> bool {
    ensure_initialized_from_hinst();
    let module_span = abi.module_base;
    let register_tick = abi.register_tick_cb;
    let near_alloc = abi.near_alloc;
    let (enabled, crash_dir) = {
        let Ok(mut rt) = runtime_lock().lock() else {
            return false;
        };
        if !rt.enabled {
            rt.enabled = is_mp_enabled(rt.dll_dir.as_deref());
        }
        if let Some(ref dir) = abi.data_mp_dir {
            rt.config_path = Some(dir.join(crate::isolation::CONFIG_FILENAME));
        }
        rt.host_abi = Some(abi);
        if rt.enabled {
            let cfg_path = rt.effective_config_path();
            (true, cfg_path.parent().map(Path::to_path_buf))
        } else {
            (false, None)
        }
    };

    // SP dormancy: never wire the near-allocator or a host tick callback unless MP is enabled.
    if enabled {
        pin_self_module();
        // Wire `HostAbi::near_alloc` directly into `cta-hook`'s ±2 GiB trampoline allocator!
        americasm_hook::register_near_allocator(near_alloc);
    }
    if let Some(dir) = crash_dir {
        let _ = crate::crash::install_veh_crash_handler(&dir);
        crate::process_audio::init_and_recover_on_boot(&dir);
        crate::game_volume::init_and_recover_on_boot(&dir);
    }
    if enabled && let Some(reg_fn) = register_tick {
        // SAFETY: host supplied a valid C-ABI `register_tick_cb` in `HostAbi`.
        let ok = unsafe { reg_fn(on_host_tick, 0) };
        if ok && let Ok(mut rt) = runtime_lock().lock() {
            rt.host_tick_registered = true;
        }
    }
    if let Some((base, size)) = module_span {
        return try_attach_host(base, size);
    }
    true
}

/// Applies a validated V2 C-ABI handoff from a host emulator fork:
/// applies `ui_lock_active` (disabling standalone overlay hooks if the host draws its own UI),
/// logs optional host metadata and DX12 frame-gen mode, then delegates to [`init_host_abi`].
pub fn init_host_abi_v2(abi: ValidatedHostAbiV2) -> bool {
    if abi.ui_lock_active {
        crate::host_abi::set_host_ui_active(true);
        crate::overlay_d3d12::uninstall_overlay_hooks();
    }
    crate::diag_log::log(
        "host_abi_v2",
        &format!(
            "host={:?} ver={:?} framegen={:?} ui_lock={}",
            abi.host_name, abi.host_version, abi.dx12_framegen_mode, abi.ui_lock_active
        ),
    );
    init_host_abi(abi.to_v1())
}

/// Host-supplied tick callback invoked when an emulator fork registers via `HostAbi::register_tick_cb`.
extern "C" fn on_host_tick(_user: usize) {
    ffi_guard("asi::on_host_tick", (), || run_script_tick_inner(false));
}

/// Attaches the standalone runtime to a discovered host engine title module, installs AOB-resolved
/// `americasm_hook` hooks, loads isolated `multiplayer.ini` + `identity.key`, and optionally
/// auto-connects over LMP2 encrypted UDP.
pub fn attach_discovered(title: DiscoveredTitle) -> bool {
    let (diag_log, auto_connect_params) = {
        let Ok(mut rt) = runtime_lock().lock() else {
            return false;
        };
        if !rt.enabled {
            // Re-check env vars in case `cta_mp_attach` was called directly without `DllMain`.
            rt.enabled = is_mp_enabled(rt.dll_dir.as_deref());
            if !rt.enabled {
                return false;
            }
        }
        pin_self_module();
        if rt.title.is_some() {
            return true;
        }
        crate::diag_log::init_session(
            rt.dll_dir.as_deref(),
            is_host_ui_active(),
            &rt.masterlist_url,
        );
        // When running inside a host fork that already provides built-in MP engine hooks + UI
        // (`CTA_MP_HOST_UI_ACTIVE=1`), stay 100% dormant so we NEVER collide with the host's
        // script-tick / pause-UI hook sites (`#602`).
        if is_host_ui_active() {
            crate::diag_log::log(
                "attach_yield",
                "host_ui_active=true: yielding all engine and overlay hooks to built-in host MP",
            );
            return false;
        }
        crate::diag_log::log(
            "attach_begin",
            &format!(
                "source={} base=0x{:016x} size=0x{:x} world_sync={} pause_ui={}",
                title.source.as_str(),
                title.base,
                title.size,
                title.world_sync.is_some(),
                title.pause_ui.is_some()
            ),
        );

        let ini_path = rt.effective_config_path();
        rt.config = MpConfig::load_or_default(&ini_path);
        rt.local_switches = rt.config.switches;
        let env_server = std::env::var("AMERICASM_SERVER")
            .ok()
            .or_else(|| std::env::var("CTA_SERVER").ok());
        let env_nick = std::env::var("AMERICASM_NICKNAME")
            .ok()
            .or_else(|| std::env::var("AMERICASM_NICK").ok())
            .or_else(|| std::env::var("CTA_NICKNAME").ok());
        apply_env_connect_overrides(&mut rt.config, env_server.as_deref(), env_nick.as_deref());
        let diag_log = ini_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(
                || PathBuf::from(ASI_DIAG_LOG_FILENAME),
                |dir| dir.join(ASI_DIAG_LOG_FILENAME),
            );
        reset_diag_log(
            &diag_log,
            &format!(
                "source={} base=0x{:016x} size=0x{:x} world_sync={}",
                title.source.as_str(),
                title.base,
                title.size,
                title.world_sync.is_some()
            ),
        );
        append_diag_log(
            &diag_log,
            "aob_resolved",
            &format!(
                "tick_rva=0x{:x} create_thread_rva=0x{:x} pause_ui={} sfb={} stab={} loco={}",
                title.resolved.script_tick_call_site,
                title.resolved.scr_create_thread,
                title.pause_ui.is_some(),
                title.save_free_boot.resolved_count(),
                title.stability_hooks.resolved_count(),
                title.extended_sync.task_goto_point_ctor.is_some(),
            ),
        );
        {
            let resolved: Vec<String> = title
                .stream_content
                .entries()
                .iter()
                .map(|(name, rva)| match rva {
                    Some(rva) => format!("{name}=0x{rva:x}"),
                    None => format!("{name}=missing"),
                })
                .collect();
            append_diag_log(&diag_log, "aob_stream_content", &resolved.join(" "));
        }

        if let Some(mp_dir) = ini_path.parent() {
            let _ = crate::crash::install_veh_crash_handler(mp_dir);
            crate::process_audio::init_and_recover_on_boot(mp_dir);
            crate::game_volume::init_and_recover_on_boot(mp_dir);
            // Crash-loop guard: record this start and read how the previous one ended.
            let boot_prev = crate::boot_guard::begin(mp_dir, rt.config.auto_connect);
            crate::diag_log::log(
                "prev_run",
                &crate::boot_guard::describe_previous_run(&boot_prev),
            );
            let known_path = mp_dir.join("known_servers.json");
            crate::overlay_d3d12::configure_known_servers_path(&known_path);
            crate::overlay_d3d12::configure_ui_storage_dir(mp_dir);
        }
        crate::overlay_d3d12::set_live_camera_source(Some((title.base, title.world_3d_sync)));
        crate::crash::set_title_span(title.base, title.size);
        rt.config_path = Some(ini_path);
        rt.ensure_identity_loaded();

        let tick_site = title.base + title.resolved.script_tick_call_site;
        let create_thread = title.base + title.resolved.scr_create_thread;

        // Install main-thread script tick `after` hook via `americasm_hook` unless host already
        // registered a tick callback. Non-fatal on failure: fallback 50 Hz poll thread keeps
        // LMP2 transport & standalone overlay 100% functional on any fork!
        let tick_hook = if rt.host_tick_registered {
            append_diag_log(&diag_log, "tick_hook", "host_abi_callback");
            crate::diag_log::log("tick_hook", "host_abi_callback");
            None
        } else {
            match unsafe {
                CallSiteHook::install_before_after(
                    tick_site,
                    on_script_tick_before,
                    on_script_tick_after,
                    0,
                )
            } {
                Ok(h) => {
                    append_diag_log(&diag_log, "tick_hook", "installed");
                    crate::diag_log::log("tick_hook", "installed");
                    Some(h)
                }
                Err(err) => {
                    tracing::warn!(%err, "tick CallSiteHook failed; continuing with 50 Hz background transport poll");
                    append_diag_log(&diag_log, "tick_hook", &format!("fallback_bg_poll ({err})"));
                    crate::diag_log::log("tick_hook", &format!("fallback_bg_poll ({err})"));
                    None
                }
            }
        };

        // Install `scrThread::CreateThread` entry detour via `americasm_hook`.
        let script_hook = match unsafe { EntryDetour::install(create_thread, on_create_thread, 0) }
        {
            Ok(h) => {
                SCRIPT_THREAD_HOOKED.store(true, Ordering::Relaxed);
                Some(h)
            }
            Err(err) => {
                tracing::warn!(%err, "optional scrThread::CreateThread detour failed; continuing");
                None
            }
        };

        // Install opt-in R20 Pause Menu SP-tab & left Map Filter rail hooks ONLY when enabled via
        // `SpDisableSwitches` and AOB-resolved cleanly (0 hooks installed if opted out!).
        let pause_ui_hooks = if pause_ui_hooks_enabled(&rt.config.switches)
            && let Some(ref resolved_ui) = title.pause_ui
        {
            // SAFETY: `title.base` and `resolved_ui` were uniquely AOB-verified in `.text`.
            unsafe { PauseUiHooks::install(title.base, resolved_ui, &rt.config.switches) }
        } else {
            None
        };

        // Publish `vtable_ui_part_node` for opacity-only Pause Menu stock logo hiding even when
        // custom Settings tabs are disabled (`AMERICASM_SETTINGS_TABS=0`).
        if let Some(ref r) = title.settings_tabs {
            crate::pause_ui::publish_part_node_vtable(title.base, r.vtable_part_node);
        }

        // Our tabs (Voice, Key Binds, resources' tabs) on the game's own Settings screen: MP only,
        // and only with every pattern resolved. `AMERICASM_SETTINGS_TABS=0` keeps them out.
        if rt.enabled {
            let off = std::env::var("AMERICASM_SETTINGS_TABS").as_deref() == Ok("0");
            match title.settings_tabs {
                _ if off => {
                    crate::diag_log::log("settings_tabs", "off (AMERICASM_SETTINGS_TABS=0)")
                }
                None => crate::diag_log::log("settings_tabs", "off (patterns not resolved)"),
                Some(ref r) => {
                    // SAFETY: `title.base` / `title.size` are the running title the patterns were
                    // uniquely resolved in; no pause menu has been built yet.
                    let res = unsafe {
                        crate::settings_tabs::install(title.base, title.size, r, &rt.data_mp_dir())
                    };
                    match res {
                        Ok(()) => crate::diag_log::log("settings_tabs", "installed"),
                        Err(e) => crate::diag_log::log("settings_tabs", &format!("failed: {e}")),
                    }
                }
            }
        }

        // The pause menu trimmed to Map and Settings, without the Photo Studio prompt: MP only,
        // and only with every pattern resolved. `AMERICASM_PAUSE_TRIM=0` keeps the full menu.
        if rt.enabled {
            let off = std::env::var("AMERICASM_PAUSE_TRIM").as_deref() == Ok("0");
            match title.pause_trim {
                _ if off => crate::diag_log::log("pause_trim", "off (AMERICASM_PAUSE_TRIM=0)"),
                None => crate::diag_log::log("pause_trim", "off (patterns not resolved)"),
                Some(ref r) => {
                    // SAFETY: `title.base` is the running title the patterns were uniquely
                    // resolved in; no pause menu has been built yet.
                    let parts = crate::pause_trim::Parts::from_env();
                    match unsafe { crate::pause_trim::install(title.base, r, parts) } {
                        Ok(n) => crate::diag_log::log(
                            "pause_trim",
                            &format!(
                                "installed slots={n} entries={} prompt={} trace={}",
                                parts.entries, parts.prompt, parts.trace
                            ),
                        ),
                        Err(e) => crate::diag_log::log("pause_trim", &format!("failed: {e}")),
                    }
                }
            }
        }

        // Native notifications: Lua `ShowNotification` / `ShowHelpText` on the game's own feed
        // ticker and hint box. MP only, every pattern resolved; `AMERICASM_NATIVE_NOTIFY=0` keeps
        // the overlay's toasts.
        if rt.enabled {
            match title.native_notify {
                None => crate::diag_log::log("native_notify", "off (patterns not resolved)"),
                Some(ref r) => {
                    // SAFETY: `title.base` is the running title the patterns were resolved in.
                    if let Err(e) = unsafe { crate::native_notify::install(title.base, r) } {
                        crate::diag_log::log("native_notify", &format!("off ({e})"));
                    }
                }
            }
        }

        // Install AOB-resolved SP Story Purge & SP currency wallet hide hooks.
        let story_purge_hooks = unsafe {
            StoryPurgeHooks::install(
                title.base,
                &title.extended_sync,
                title.pause_ui.as_ref(),
                &rt.config.switches,
            )
        };
        // In MP the story wallet ($0 / $0) can be built during loading, before the world is
        // ready, and is not set again after; hide it from the start of the session.
        crate::story_purge::arm_wallet_hide_before_world(rt.enabled, &rt.config.switches);
        crate::diag_log::log(
            "story_purge_hooks",
            &format!("installed={}", story_purge_hooks.installed_count()),
        );

        // Install early Save-Free Native RAGE9 Boot `JustNoScript` hooks (MP-only, SP dormant).
        let just_no_script_hooks =
            unsafe { JustNoScriptHooks::install(title.base, &title.save_free_boot, rt.enabled) };

        // Install V2 playtest stability hooks (`PED_POOL` & `ENT2_POOL` compaction + `fwTimer` 1.0 lock).
        let stability_hooks = unsafe {
            StabilityHooks::install(
                title.base,
                &title.resolved,
                &title.stability_hooks,
                rt.enabled,
            )
        };

        // Install panic-safe, SP-dormant RAGE9 `.pdata` boot native indexer + script-VM invoker.
        // Client script `InvokeNative` reuses this same `.pdata` index (zero duplicate scan/table).
        let native_invoker = unsafe {
            crate::native_invoker::NativeInvoker::install_with_pdata(
                title.base,
                title.size,
                title.extended_sync.script_vm_native_dispatch_site,
                rt.enabled,
            )
        };
        // The story script only runs behind its guard, which needs the native index above.
        if rt.enabled && crate::boot_spawn::story_script_wanted() {
            // SAFETY: the index was just built from this game's image.
            unsafe { crate::story_guard::install() };
            let set_position = title
                .world_sync
                .map_or(0, |ws| title.base + ws.entity_set_position);
            // SAFETY: all come from this game's verified signatures, and none of the functions
            // returns anything.
            unsafe {
                crate::story_guard::install_engine([
                    title.base + title.resolved.ped_teleport,
                    set_position,
                    title
                        .combat_veh_sync
                        .ped_set_out_of_vehicle
                        .map_or(0, |rva| title.base + rva),
                    title.world_sync.map_or(0, |ws| title.base + ws.veh_destroy),
                ])
            };
        }
        append_diag_log(
            &diag_log,
            "native_index",
            &format!(
                "indexed={} armed={}",
                crate::native_invoker::native_index_len(),
                native_invoker.is_some()
            ),
        );

        // Opt-in 1-PC splitscreen XInput IAT isolation (`AMERICASM_PAD_INDEX=0..3|none|all`).
        // Completely dormant when unset or `all` (0 IAT slots modified).
        if rt.enabled {
            match crate::splitscreen_pads::install_from_env() {
                Ok(0) => {}
                Ok(patched) => {
                    let msg = format!(
                        "policy={:?} patched_iat_slots={patched}",
                        crate::splitscreen_pads::active_policy()
                    );
                    crate::diag_log::log("splitscreen_pads", &msg);
                    append_diag_log(&diag_log, "splitscreen_pads", &msg);
                }
                Err(err) => {
                    crate::diag_log::log("splitscreen_pads", &format!("error: {err}"));
                }
            }
        }

        // Arm the lock-free `RtlVirtualUnwind` thread-stall watchdog (MP-only, opt-out via
        // `AMERICASM_STALL_WATCH=0`, never fires before the first script tick).
        let _ = init_stall_watch(rt.enabled);

        // Initialize the bounded non-blocking Save-Free Boot state machine when save-free AOBs resolved.
        // Derive a deterministic non-colliding ring slot from nickname (falling back to PID) so
        // simultaneous local players (PlayerOne, PlayerTwo, PlayerThree) never stack on frame 1.
        let mut nick_hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in rt.config.nickname.as_bytes() {
            nick_hash ^= u64::from(*b);
            nick_hash = nick_hash.wrapping_mul(0x0100_0000_01b3);
        }
        let spawn_slot = if rt.config.nickname.is_empty() || rt.config.nickname == "Player" {
            (std::process::id() as usize) % 12
        } else {
            (nick_hash as usize) % 12
        };
        let spawn_angle = (spawn_slot as f32) * (std::f32::consts::TAU / 12.0);
        let initial_spawn_pos = [
            DEFAULT_SAVEFREE_SPAWN_POS[0] + spawn_angle.cos() * 2.0,
            DEFAULT_SAVEFREE_SPAWN_POS[1] + spawn_angle.sin() * 2.0,
            DEFAULT_SAVEFREE_SPAWN_POS[2],
        ];
        let boot_machine = if title.save_free_boot.resolved_count() > 0 {
            let mut bm =
                SaveFreeBootMachine::new(initial_spawn_pos, rt.config.ped_model, Instant::now());
            // Set `g_DefaultSpawnPos` as early as possible before `CGame::InitSession` spawns LOCAL_PLAYER.
            let mut ops = EngineBootOps::new(&title);
            let _ = bm.step(&mut ops, Instant::now());
            Some(bm)
        } else {
            None
        };

        // Install OneSync ambient vehicle gate hook at `CVehicleFactory::CreateVehicle + 8`
        // (`call ValidateVehicleParams`; setting `rax = 0` triggers engine's own `test al, al; jz return_null`).
        let veh_gate_site = title.base + title.resolved.create_vehicle + 8;
        let veh_spawn_gate_hook = if read_u8_safe(veh_gate_site) == Some(0xE8) {
            match unsafe {
                CallSiteHook::install_after(veh_gate_site, on_vehicle_validate_after, 0)
            } {
                Ok(h) => {
                    crate::diag_log::log("veh_spawn_gate_hook", "installed");
                    Some(h)
                }
                Err(err) => {
                    tracing::warn!(%err, "optional ambient vehicle gate hook failed; continuing");
                    None
                }
            }
        } else {
            None
        };

        // Install optional AOB-resolved `weapon_fire_event_site` hook for instant local shot reporting.
        let weapon_fire_hook = if let Some(fire_rva) = title.combat_veh_sync.weapon_fire_event_site
            && read_u8_safe(title.base + fire_rva) == Some(0xE8)
        {
            match unsafe {
                CallSiteHook::install_before_after(
                    title.base + fire_rva,
                    on_weapon_fire_before,
                    on_weapon_fire_after,
                    0,
                )
            } {
                Ok(h) => {
                    crate::diag_log::log("weapon_fire_hook", "installed");
                    Some(h)
                }
                Err(err) => {
                    tracing::warn!(%err, "optional weapon_fire_event_site hook failed; using fallback");
                    None
                }
            }
        } else {
            None
        };

        // Keep keys typed into chat, the console or the Creator away from the game's own input.
        let gate_installed = std::env::var("AMERICASM_INPUT_GATE").as_deref() != Ok("0")
            && crate::input_gate::install();
        crate::diag_log::log("input_gate", &format!("installed={gate_installed}"));
        if gate_installed {
            // V (or AMERICASM_VIEW_KEY) switches larp's first-person view, as its F7 does.
            let exe_stem = std::env::current_exe()
                .ok()
                .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
                .unwrap_or_default();
            let view_vk = crate::input_gate::enable_view_key(&exe_stem);
            crate::diag_log::log("view_key", &format!("host={exe_stem} vk=0x{view_vk:02x}"));
        }

        // Mouse look sensitivity: scales the Raw Input counts larp turns the camera with.
        let sens_installed = std::env::var("AMERICASM_MOUSE_SENS_HOOK").as_deref() != Ok("0")
            && crate::mouse_sens::install();
        let sens_env = crate::mouse_sens::apply_env_override();
        crate::diag_log::log(
            "mouse_sens",
            &format!("installed={sens_installed} env_override={sens_env:?}"),
        );

        // The mouse on the pause map and pause menu, through the pad the title reads.
        if let Some(p) = title.pause_ui.as_ref() {
            crate::pause_ui::publish_ui_globals(p.g_ui_hud_mgr, p.g_map_mgr);
        }
        let pad_detail = match title.extended_sync.pad_get_gamepad_state_site {
            Some(rva) => match crate::pad_input::install(title.base, rva) {
                Ok(()) => format!("installed=true site={rva:#x}"),
                Err(e) => format!("installed=false site={rva:#x} reason={e}"),
            },
            None => "installed=false reason=pad_get_gamepad_state_site unresolved".to_owned(),
        };
        crate::diag_log::log("pad_mouse_hook", &pad_detail);

        // Character Creator front studio camera. Prefer the publish site: it feeds the global
        // rendered frame, so hair and cloth see the Creator camera too. The commit site only
        // changes the viewport copy (hair drew beside the head there).
        let cam_site = [
            ("publish", title.world_3d_sync.cam_publish_frame_site),
            ("commit", title.world_3d_sync.cam_commit_site),
        ]
        .into_iter()
        .find_map(|(name, rva)| {
            rva.filter(|&r| read_u8_safe(title.base + r) == Some(0xE8))
                .map(|r| (name, r))
        });
        cam_trace_init();
        let cam_commit_hook = if let Some((site_name, cam_rva)) = cam_site {
            match unsafe {
                CallSiteHook::install_before(title.base + cam_rva, on_cam_commit_before, 0)
            } {
                Ok(h) => {
                    crate::diag_log::log("cam_commit_hook", &format!("installed site={site_name}"));
                    Some(h)
                }
                Err(err) => {
                    tracing::warn!(%err, "optional cam_commit_site hook failed; continuing");
                    None
                }
            }
        } else {
            None
        };

        // Install optional AOB-resolved `world_create_player_sync_req_site` hook so local player
        // model swaps reuse our asynchronously pre-streamed `(fw_id, var12)` and bypass `0x05bafa20`'s
        // synchronous `LoadAllRequestedObjects` flush (which triggers `int3` inside `on_script_tick`).
        let create_player_sync_req_hook = if let Some(site_rva) =
            title.extended_sync.world_create_player_sync_req_site
            && read_u8_safe(title.base + site_rva) == Some(0xE8)
        {
            match unsafe {
                CallSiteHook::install_before_skippable(
                    title.base + site_rva,
                    crate::world_sync::on_create_player_sync_req_before,
                    0,
                )
            } {
                Ok(h) => {
                    crate::diag_log::log("create_player_sync_req_hook", "installed");
                    Some(h)
                }
                Err(err) => {
                    tracing::warn!(
                        %err,
                        "optional world_create_player_sync_req_site hook failed; continuing"
                    );
                    None
                }
            }
        } else {
            None
        };

        crate::discovery::bump_page_cache_epoch();
        BLOCK_STORY_SCRIPTS.store(false, Ordering::Relaxed);
        PENDING_LOCAL_SHOTS.store(0, Ordering::Relaxed);
        set_creator_camera_override(None);
        crate::world_sync::set_block_ambient_vehicles(false);
        rt.title = Some(title);
        rt.attached_at = Some(Instant::now());
        rt.awaiting_title_logged = false;
        rt.tick_hook = tick_hook;
        rt.script_hook = script_hook;
        rt.veh_spawn_gate_hook = veh_spawn_gate_hook;
        rt.weapon_fire_hook = weapon_fire_hook;
        rt.cam_commit_hook = cam_commit_hook;
        rt.create_player_sync_req_hook = create_player_sync_req_hook;
        rt.pause_ui_hooks = pause_ui_hooks;
        rt.story_purge_hooks = Some(story_purge_hooks);
        rt.just_no_script_hooks = Some(just_no_script_hooks);
        rt.stability_hooks = Some(stability_hooks);
        rt.native_invoker = native_invoker;
        rt.boot_machine = boot_machine;
        rt.pending_despawn_all = false;
        rt.pending_local_session_reset = false;
        rt.pending_local_health = None;
        rt.health_ref = None;
        rt.last_vitals_sent = None;
        rt.pending_local_weapon = None;
        rt.local_health = 100.0;
        rt.local_downed = false;
        rt.character_locked = false;
        rt.last_error = None;

        let auto_connect = if rt.config.auto_connect {
            Some((
                next_connect_request(),
                rt.resolved_identity_path(),
                rt.config.server.clone(),
                rt.config.nickname.clone(),
                rt.config.ped_model,
            ))
        } else {
            None
        };
        (diag_log, auto_connect)
    };

    // Always start the lightweight 50 Hz fallback poll thread so LMP2 handshake + overlay commands
    // progress immediately during boot/loading screens or when `tick_hook` is unavailable.
    let _ = spawn_transport_poll_thread();

    // Crash-loop guard: after repeated failed starts while auto-joining with the overlay active,
    // leave the in-game drawing layer off for this start (`AMERICASM_OVERLAY` overrides).
    crate::boot_guard::mark(crate::boot_guard::Stage::HooksInstalled);
    let boot_prev =
        crate::boot_guard::previous_run().unwrap_or(crate::boot_guard::PreviousRun::FIRST_START);
    let overlay_policy = crate::boot_guard::overlay_policy(
        &boot_prev,
        std::env::var(crate::boot_guard::OVERLAY_ENV)
            .ok()
            .as_deref(),
        auto_connect_params.is_some(),
    );

    // Install standalone D3D12 overlay ONLY when host fork has not marked its own UI active.
    let overlay_ok =
        overlay_policy.overlay_enabled() && crate::overlay_d3d12::try_install_overlay_hooks(true);
    if overlay_ok {
        crate::boot_guard::note_overlay_active();
    }
    let overlay_detail = format!(
        "installed={overlay_ok} host_ui_active={} policy={}",
        is_host_ui_active(),
        overlay_policy.as_str()
    );
    append_diag_log(&diag_log, "overlay_hooks", &overlay_detail);
    crate::diag_log::log("overlay_hooks", &overlay_detail);
    for notice in [
        crate::boot_guard::previous_run_notice(&boot_prev),
        crate::boot_guard::overlay_policy_notice(overlay_policy, &boot_prev),
    ]
    .into_iter()
    .flatten()
    {
        crate::diag_log::log("boot_notice", &notice);
        crate::overlay_d3d12::push_console_log(notice.clone());
        crate::overlay_d3d12::push_toast(notice);
    }

    // Perform DNS resolution & UDP bind OUTSIDE `runtime_lock()` so the game main thread never stalls!
    if let Some((attempt, key_path, server, nick, model)) = auto_connect_params
        && CONNECT_REQUEST.load(Ordering::SeqCst) == attempt
    {
        let detail = format!("endpoint={server} nick={nick}");
        append_diag_log(&diag_log, "connect_started", &detail);
        crate::diag_log::log("connect_started", &detail);
        crate::overlay_d3d12::notify_begin_loading(&server, &server);
        let res = connect_transport_unlocked(&key_path, &server, &nick, model);
        if let Ok(mut rt) = runtime_lock().lock()
            && CONNECT_REQUEST.load(Ordering::SeqCst) == attempt
        {
            match res {
                Ok(connected) => {
                    rt.install_transport(connected, "reconnecting");
                    rt.last_error = None;
                    crate::overlay_d3d12::notify_loading_stage(LoadingStage::Connecting);
                }
                Err(err) => {
                    append_diag_log(&diag_log, "connect_error", &err);
                    crate::diag_log::log("connect_error", &format!("endpoint={server} err={err}"));
                    rt.last_error = Some(err);
                }
            }
        }
    }
    true
}

// Reserve before spawning a resolver: worker scheduling must not decide which
// selection wins. Cancellation also advances this counter.
static CONNECT_REQUEST: AtomicU64 = AtomicU64::new(0);

fn next_connect_request() -> u64 {
    CONNECT_REQUEST
        .fetch_add(1, Ordering::SeqCst)
        .wrapping_add(1)
}

/// Connects `ClientTransport` to `server_addr` over LMP2 encrypted UDP, ensuring the
/// persistent Ed25519 `identity.key` is loaded before handshake (matching R22/R23).
/// DNS resolution and socket binding execute completely outside `runtime_lock()` so
/// connecting NEVER stalls the game main thread's `on_script_tick`!
pub fn connect(server_addr: &str, nickname: &str, ped_model: u64) -> bool {
    connect_request(next_connect_request(), server_addr, nickname, ped_model)
}

fn connect_request(attempt: u64, server_addr: &str, nickname: &str, ped_model: u64) -> bool {
    let normalized = normalize_server_endpoint(server_addr);
    let (key_path, dll_dir, masterlist_url, priority_token) = {
        let Ok(mut rt) = runtime_lock().lock() else {
            return false;
        };
        if !rt.enabled {
            rt.enabled = is_mp_enabled(rt.dll_dir.as_deref());
            if !rt.enabled {
                return false;
            }
        }
        if rt.config_path.is_none() {
            let ini_path = resolve_config_path(rt.dll_dir.as_deref());
            rt.config_path = Some(ini_path);
        }
        let prio_tok = rt
            .pending_reconnect_priority_token
            .as_ref()
            .filter(|(ep, _)| ep == &normalized)
            .map(|(_, tok)| tok.clone());
        (
            rt.resolved_identity_path(),
            rt.dll_dir.clone(),
            rt.masterlist_url.clone(),
            prio_tok,
        )
    };
    if CONNECT_REQUEST.load(Ordering::SeqCst) != attempt {
        return false;
    }
    crate::diag_log::init_session(dll_dir.as_deref(), is_host_ui_active(), &masterlist_url);
    crate::diag_log::log(
        "connect_started",
        &format!(
            "endpoint={normalized} nick={nickname} priority_token={}",
            priority_token.is_some()
        ),
    );
    crate::overlay_d3d12::notify_begin_loading(&normalized, &normalized);

    // Always ensure the 50 Hz fallback poll thread is running when connecting explicitly.
    let _ = spawn_transport_poll_thread();

    // DNS + UDP bind + initial handshake send run completely OUTSIDE `runtime_lock()`.
    let res = connect_transport_unlocked_with_priority_token(
        &key_path,
        server_addr,
        nickname,
        ped_model,
        priority_token,
    );

    let Ok(mut rt) = runtime_lock().lock() else {
        return false;
    };
    finish_connect(&mut rt, attempt, normalized, nickname, ped_model, res)
}

fn finish_connect(
    rt: &mut AsiRuntime,
    attempt: u64,
    normalized: String,
    nickname: &str,
    ped_model: u64,
    res: Result<ClientTransport, String>,
) -> bool {
    if CONNECT_REQUEST.load(Ordering::SeqCst) != attempt {
        return false;
    }
    match res {
        Ok(connected) => {
            rt.config.server = normalized.clone();
            rt.config.nickname = nickname.to_owned();
            rt.config.ped_model = ped_model;
            rt.character_locked = false;
            rt.install_transport(connected, "switching server");
            rt.last_error = None;
            crate::overlay_d3d12::notify_loading_stage(LoadingStage::Connecting);
            crate::diag_log::log(
                "connect_socket_ready",
                &format!("endpoint={normalized} handshake_sent=true"),
            );
            true
        }
        Err(err) => {
            crate::diag_log::log("connect_error", &format!("endpoint={normalized} err={err}"));
            rt.last_error = Some(err);
            false
        }
    }
}

/// The server this client is connected to (`host:port`), for `GetCurrentServerEndpoint`.
/// Scripts run under the runtime lock, so they read this copy.
static SCRIPT_SERVER_ENDPOINT: Mutex<String> = Mutex::new(String::new());

fn set_script_server_endpoint(endpoint: &str) {
    let mut ep = SCRIPT_SERVER_ENDPOINT.lock().unwrap_or_else(|e| e.into_inner());
    ep.clear();
    ep.push_str(endpoint);
}

/// `GetCurrentServerEndpoint()`: the server this client is connected to, or `None`.
pub fn script_server_endpoint() -> Option<String> {
    let ep = SCRIPT_SERVER_ENDPOINT.lock().unwrap_or_else(|e| e.into_inner());
    (!ep.is_empty()).then(|| ep.clone())
}

/// The player turned voice off (settings or launch switch); kept apart from scripts' wish.
static USER_VOICE_OFF: AtomicBool = AtomicBool::new(false);
/// A client script turned voice off with `MumbleSetActive(false)` (until it turns it back on
/// or resources unload).
static SCRIPT_VOICE_OFF: AtomicBool = AtomicBool::new(false);

/// Enables or disables 48 kHz Opus voice capture/playback in `AsiRuntime` (the player's
/// choice). Voice stays off while a script holds it off.
pub fn set_voice_enabled(enabled: bool) -> bool {
    let Ok(mut rt) = runtime_lock().lock() else {
        return false;
    };
    USER_VOICE_OFF.store(!enabled, Ordering::Relaxed);
    let on = enabled && !SCRIPT_VOICE_OFF.load(Ordering::Relaxed);
    apply_voice_enabled(&mut rt, on);
    true
}

/// A script's `MumbleSetActive` waiting for the next runtime tick: 0 none, 1 on, 2 off. Scripts
/// run under the runtime lock, so they only leave the wish here.
static SCRIPT_VOICE_REQUEST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
/// Voice is on (mirror of `enable_voice` for scripts, which can't take the runtime lock).
static VOICE_ON: AtomicBool = AtomicBool::new(false);

/// `MumbleSetActive(active)` from a client script: `false` turns voice capture and playback
/// off, `true` gives the player's own choice back (it never turns on voice the player turned
/// off). Applied on the next runtime tick.
pub fn request_script_voice_active(active: bool) {
    SCRIPT_VOICE_REQUEST.store(if active { 1 } else { 2 }, Ordering::Relaxed);
}

/// Applies a waiting [`request_script_voice_active`].
fn apply_script_voice_request(rt: &mut AsiRuntime) {
    let req = SCRIPT_VOICE_REQUEST.swap(0, Ordering::Relaxed);
    if req == 0 {
        return;
    }
    let active = req == 1;
    SCRIPT_VOICE_OFF.store(!active, Ordering::Relaxed);
    let on = active && !USER_VOICE_OFF.load(Ordering::Relaxed);
    if on != rt.enable_voice {
        apply_voice_enabled(rt, on);
    }
}

/// Whether voice is on, for `MumbleIsActive`.
pub fn voice_active() -> bool {
    VOICE_ON.load(Ordering::Relaxed)
}

fn apply_voice_enabled(rt: &mut AsiRuntime, enabled: bool) {
    rt.enable_voice = enabled;
    VOICE_ON.store(enabled, Ordering::Relaxed);
    rt.transport.set_voice_reception(enabled);
    if !enabled {
        rt.active_speakers.clear();
        rt.voice_ptt = false;
        rt.voice = None;
    } else if rt.enabled && rt.voice_ptt && rt.transport.status() == ConnectionStatus::Connected {
        rt.ensure_voice_initialized();
    }
}

/// Sets Push-to-Talk state for 48 kHz Opus proximity/radio voice transmission.
pub fn set_push_to_talk(active: bool) -> bool {
    let Ok(mut rt) = runtime_lock().lock() else {
        return false;
    };
    // A held key or delayed input from a previous connection is not consent
    // to start capturing in the next session.
    let active = active
        && rt.enabled
        && rt.enable_voice
        && rt.transport.status() == ConnectionStatus::Connected;
    rt.voice_ptt = active;
    if active {
        rt.ensure_voice_initialized();
    }
    if let Some(ref mut voice) = rt.voice {
        voice.set_push_to_talk(active);
    }
    true
}

/// Bag keys the server (voice resource) sets on the local player for the voice channel.
const VOICE_MODE_BAG: &str = "player:voice_mode";
const VOICE_RADIO_BAG: &str = "voice:radio_freq";

/// Reads the voice range and radio channel the server set for this player, as the voice
/// resource writes them (`"whisper" | "normal" | "shout"` and an integer channel, 0 = off).
/// `None` keeps the current value: a missing or malformed bag never changes the route.
fn voice_channel_from_bags(
    mode: Option<&BagValue>,
    radio: Option<&BagValue>,
) -> (Option<VoiceRange>, Option<u32>) {
    let range = match mode {
        Some(BagValue::Str(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "whisper" => Some(VoiceRange::Whisper),
            "normal" => Some(VoiceRange::Normal),
            "shout" => Some(VoiceRange::Shout),
            _ => None,
        },
        _ => None,
    };
    let freq = match radio {
        Some(BagValue::Int(i)) => u32::try_from(*i).ok(),
        Some(BagValue::Float(f)) if f.is_finite() && *f >= 0.0 && f.fract() == 0.0 => {
            (*f <= f64::from(u32::MAX)).then_some(*f as u32)
        }
        Some(BagValue::Null) => Some(0),
        _ => None,
    };
    (range, freq)
}

fn rider_tag_position(
    riders: &HashMap<PlayerId, [f32; 3]>,
    pid: PlayerId,
    fallback: [f32; 3],
) -> [f32; 3] {
    let pos = riders.get(&pid).copied().unwrap_or(fallback);
    [pos[0], pos[1], pos[2] + 1.15]
}

fn fill_speaker_positions(
    positions: &mut HashMap<PlayerId, [f32; 3]>,
    players: &[(PlayerId, PlayerState)],
    riders: &HashMap<PlayerId, [f32; 3]>,
) {
    positions.clear();
    for &(pid, ref st) in players {
        positions.insert(pid, riders.get(&pid).copied().unwrap_or(st.pos));
    }
}

/// Builds per-speaker `L2b` [`CabinAcousticState`] entries from the listener's and each remote
/// player's active vehicle occupancy so same-vehicle passengers receive clear unmuffled cabin
/// audio while cross-cabin / exterior speakers receive realistic cabin glass attenuation.
fn fill_speaker_cabin_states(
    cabins: &mut HashMap<PlayerId, CabinAcousticState>,
    local_veh_net_id: NetEntityId,
    local_flags: u32,
    players: &[(PlayerId, PlayerState)],
) {
    cabins.clear();
    let listener_vehicle_id = if local_veh_net_id.0 != 0 {
        Some(local_veh_net_id.0)
    } else if (local_flags & player_flags::IN_VEHICLE) != 0 {
        // Local player is in a vehicle whose network ID is not yet assigned (use distinct sentinel).
        Some(u32::MAX)
    } else {
        None
    };
    for &(pid, ref st) in players {
        let speaker_vehicle_id = if st.veh_net_id.0 != 0 {
            Some(st.veh_net_id.0)
        } else if (st.flags & player_flags::IN_VEHICLE) != 0 {
            // Distinct sentinel per speaker so an un-networked remote vehicle never falsely
            // matches the listener's un-networked vehicle.
            Some(u32::MAX.saturating_sub(u32::from(pid.0.max(1))))
        } else {
            None
        };
        cabins.insert(
            pid,
            CabinAcousticState {
                listener_vehicle_id,
                speaker_vehicle_id,
                ..CabinAcousticState::default()
            },
        );
    }
}

/// A radio frame can arrive while a nearby voice is still visible. On a
/// retune, only that earlier proximity timestamp may survive.
#[derive(Clone, Copy, Debug)]
struct SpeakerActivity {
    last: Instant,
    proximity: Option<Instant>,
}

impl SpeakerActivity {
    fn nearby(now: Instant) -> Self {
        Self {
            last: now,
            proximity: Some(now),
        }
    }
}

fn note_speaker_activity(
    active: &mut HashMap<PlayerId, SpeakerActivity>,
    incoming: &[americasm_proto::VoiceFrame],
    listener_radio: u32,
    now: Instant,
) {
    for frame in incoming {
        // Match audio admission. A packet from a previous channel can arrive after
        // a retune or cross a routing bucket after the speaking face was cleared.
        if !frame.speaker_id.is_valid() {
            continue;
        }
        if frame.radio_freq == 0 {
            active.insert(frame.speaker_id, SpeakerActivity::nearby(now));
        } else if frame.radio_freq == listener_radio {
            active
                .entry(frame.speaker_id)
                .or_insert(SpeakerActivity {
                    last: now,
                    proximity: None,
                })
                .last = now;
        }
    }
}

/// Follows the server-authorized voice range and radio channel (set by the voice resource on
/// this player's bag) with the active voice encoder. Before this the HUD showed the new range or
/// radio channel while the audio stayed on normal proximity.
fn sync_voice_channel_from_bags(rt: &mut AsiRuntime) {
    if rt.transport.status() != ConnectionStatus::Connected {
        return;
    }
    let Some(me) = rt.transport.local_player_id() else {
        return;
    };
    let bags = rt.transport.state_bags();
    let (range, freq) = voice_channel_from_bags(
        bags.get(BagTarget::Player(me), VOICE_MODE_BAG),
        bags.get(BagTarget::Player(me), VOICE_RADIO_BAG),
    );
    let range = range.unwrap_or(rt.voice_range);
    let freq = freq.unwrap_or(rt.voice_radio_freq);
    if range == rt.voice_range && freq == rt.voice_radio_freq {
        return;
    }
    apply_voice_channel(rt, range, freq);
    crate::diag_log::log(
        "voice_channel",
        &format!("range={range:?} radio_freq={freq} (from server bags)"),
    );
}

fn apply_voice_channel(rt: &mut AsiRuntime, range: VoiceRange, radio_freq: u32) {
    if rt.voice_radio_freq != radio_freq {
        rt.active_speakers.retain(|_, activity| {
            let Some(nearby) = activity.proximity else {
                return false;
            };
            activity.last = nearby;
            true
        });
    }
    rt.voice_range = range;
    rt.voice_radio_freq = radio_freq;
    if let Some(ref mut voice) = rt.voice {
        voice.set_range(range);
        voice.set_radio_freq(radio_freq);
    }
}

/// Sets proximity voice range (`Whisper` / `Normal` / `Shout`) and optional radio frequency.
pub fn set_voice_channel(range: VoiceRange, radio_freq: u32) -> bool {
    let Ok(mut rt) = runtime_lock().lock() else {
        return false;
    };
    apply_voice_channel(&mut rt, range, radio_freq);
    true
}

/// The voice settings the settings screen's Voice tab shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoiceSettingsView {
    pub enabled: bool,
    pub open_mic: bool,
    pub range: VoiceRange,
}

/// The voice settings now (`None` while the runtime is busy).
pub fn voice_settings() -> Option<VoiceSettingsView> {
    let rt = runtime_lock().try_lock().ok()?;
    Some(VoiceSettingsView {
        enabled: rt.enable_voice,
        open_mic: rt.voice_open_mic,
        range: rt.voice_range,
    })
}

/// Turns open mic on or off: voice activity sends the voice, besides push-to-talk.
pub fn set_voice_open_mic(open: bool) -> bool {
    let Ok(mut rt) = runtime_lock().lock() else {
        return false;
    };
    rt.voice_open_mic = open;
    if let Some(ref mut voice) = rt.voice {
        voice.set_vad_enabled(open);
    }
    true
}

/// Sets the proximity voice range, keeping the radio frequency.
///
/// V05: when connected to a server session, sends `cta:voice:setRange` so server authority
/// (`player:voice_mode` bag ack) remains the single source of truth for both hotkey and settings UI.
pub fn set_voice_range(range: VoiceRange) -> bool {
    let (connected, freq) = match runtime_lock().lock() {
        Ok(mut rt) => {
            let connected = rt.transport.status() == ConnectionStatus::Connected;
            if connected {
                let word = match range {
                    VoiceRange::Whisper => "whisper",
                    VoiceRange::Normal => "normal",
                    VoiceRange::Shout => "shout",
                };
                if let Ok(payload) =
                    americasm_scripting::encode_script_args(&[ScriptValue::Str(word.to_owned())])
                {
                    let _ = rt.transport.send_net_event("cta:voice:setRange", &payload);
                }
            }
            (connected, rt.voice_radio_freq)
        }
        Err(_) => return false,
    };
    if connected {
        true
    } else {
        set_voice_channel(range, freq)
    }
}

/// Plays the voice test tone (as `F8 voice_test`); `false` when voice is off.
pub fn play_voice_test_tone() -> bool {
    let Ok(mut rt) = runtime_lock().lock() else {
        return false;
    };
    rt.ensure_voice_initialized();
    match rt.voice.as_mut() {
        Some(voice) => {
            voice.trigger_voice_test_tone();
            true
        }
        None => false,
    }
}

/// The registered key binds (built-in actions and resources' `RegisterKeyMapping`), sorted by
/// action (`None` while the runtime is busy).
pub fn keybind_list() -> Option<Vec<crate::keybinds::KeyMapping>> {
    runtime_lock().try_lock().ok().map(|rt| rt.keybinds.list())
}

/// Binds `action` to `key` (a key name), saves `keybinds.json` and applies it, as `F8 bind`.
pub fn rebind_key(action: &str, key: &str) -> Result<crate::keybinds::KeyMapping, String> {
    let mut rt = runtime_lock()
        .lock()
        .map_err(|_| "runtime unavailable".to_owned())?;
    rebind_key_locked(&mut rt, action, key)
}

fn rebind_key_locked(
    rt: &mut AsiRuntime,
    action: &str,
    key: &str,
) -> Result<crate::keybinds::KeyMapping, String> {
    if rt.keybinds.storage_path().is_none() {
        let dir = rt.data_mp_dir();
        rt.keybinds.configure_storage_dir(&dir);
    }
    let updated = rt.keybinds.rebind(action, key)?;
    crate::overlay_input::sync_bound_vks(&rt.keybinds);
    crate::diag_log::log(
        "keybind_updated",
        &format!("action={} key={}", updated.action, updated.bound_key),
    );
    Ok(updated)
}

/// Tells the server at once that the player left when the game window closes, so other players
/// do not see a frozen copy, and its scripts do not hold the player as online, until the server's
/// timeout (15 s). Runs on the window thread and waits at most about a second for the runtime;
/// sends once.
pub fn leave_on_window_close() {
    static SENT: AtomicBool = AtomicBool::new(false);
    if SENT.swap(true, Ordering::AcqRel) {
        return;
    }
    crate::process_audio::shutdown_and_restore_sync(Duration::from_millis(500));
    crate::game_volume::shutdown_and_restore_sync(Duration::from_millis(500));
    for _ in 0..200 {
        if let Ok(mut rt) = runtime_lock().try_lock() {
            crate::diag_log::log("disconnect", "reason=game window closed");
            next_connect_request();
            rt.transport.disconnect("game closed");
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    crate::diag_log::log(
        "disconnect",
        "reason=game window closed, runtime busy, not sent",
    );
}

/// Disconnects the active LMP2 session cleanly (full `despawn_all`, `mp_blip_allowlist_clear`,
/// NUI unmount & focus release) so the player can return to the Server Browser without restarting.
pub fn disconnect(reason: &str) -> bool {
    next_connect_request();
    crate::diag_log::log("disconnect", &format!("reason={reason}"));
    crate::overlay_d3d12::set_nui_focus_state(false, false, false);
    let Ok(mut rt) = runtime_lock().lock() else {
        return false;
    };
    rt.transport.disconnect(reason);
    // This runs on whatever thread asked to leave (overlay, network poll, C ABI):
    // `end_session_state` makes no engine calls; the world goes on the next script tick.
    rt.end_session_state();
    rt.character_locked = false;
    crate::overlay_d3d12::notify_character_ready();
    true
}

static MODULE_PINNED: AtomicBool = AtomicBool::new(false);

/// Pins this DLL for the rest of the process (`GET_MODULE_HANDLE_EX_FLAG_PIN`), so a host
/// `FreeLibrary` can never unmap code that the VEH, a patched game call site or one of our
/// threads still points into (hook-05). Called only once MP is enabled. Returns `true` once
/// the module is pinned.
pub fn pin_self_module() -> bool {
    if MODULE_PINNED.load(Ordering::Acquire) {
        return true;
    }
    #[cfg(windows)]
    {
        const GET_MODULE_HANDLE_EX_FLAG_PIN: u32 = 0x0000_0001;
        const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x0000_0004;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetModuleHandleExW(
                dw_flags: u32,
                lp_module_name: *const u16,
                ph_module: *mut *mut core::ffi::c_void,
            ) -> i32;
        }
        let mut hmod: *mut core::ffi::c_void = core::ptr::null_mut();
        // SAFETY: with `FROM_ADDRESS`, `lp_module_name` is any address inside this image.
        let ok = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_PIN | GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
                pin_self_module as *const () as *const u16,
                &mut hmod,
            )
        };
        if ok != 0 {
            MODULE_PINNED.store(true, Ordering::Release);
        }
    }
    MODULE_PINNED.load(Ordering::Acquire)
}

/// Live RAGE9 engine adapter for `L9` Streamer Mode car-radio suppression.
///
/// Strictly targets ONLY in-car radio controls and optional verified RAGE9 radio-disable calls,
/// leaving game SFX and `americasm-voice` 100% live (NEVER touches `crate::process_audio` WASAPI!).
struct EngineCarRadioAdapter<'a> {
    base: usize,
    cv: &'a crate::discovery::ResolvedCombatVehicleSync,
}

impl EngineCarRadioAdapter<'_> {
    /// Optional env-configured RAGE9 `audio_set_flag` index for radio mute (`AMERICASM_RADIO_AUDIO_FLAG_INDEX`).
    /// Only invoked when explicitly configured or resolved, avoiding unverified flag indices.
    fn configured_radio_audio_flag_index() -> Option<i32> {
        static IDX: std::sync::OnceLock<Option<i32>> = std::sync::OnceLock::new();
        *IDX.get_or_init(|| {
            std::env::var("AMERICASM_RADIO_AUDIO_FLAG_INDEX")
                .ok()
                .and_then(|v| v.trim().parse::<i32>().ok())
                .filter(|&i| (0..=128).contains(&i))
        })
    }
}

impl crate::streamer_mode::CarRadioEngineAdapter for EngineCarRadioAdapter<'_> {
    fn set_audio_flag_muted(&mut self, muted: bool) {
        if let (Some(flag_idx), Some(rva)) = (
            Self::configured_radio_audio_flag_index(),
            self.cv.audio_set_flag,
        ) && self.base != 0
        {
            type SetFlagFn = unsafe extern "C" fn(i32, u8);
            // SAFETY: AOB-verified `audio_set_flag`, called on the game's script thread with 1:1
            // ref-count symmetry enforced by `CarRadioSuppressor`.
            let f: SetFlagFn = unsafe { std::mem::transmute(self.base + rva) };
            unsafe { f(flag_idx, u8::from(muted)) };
        }
        crate::diag_log::log(
            "streamer_car_radio",
            &format!("suppressed={muted} wasapi_touched=false voice_live=true"),
        );
    }

    fn set_user_radio_control(&mut self, enabled: bool) {
        if let Some(rva) = self.cv.set_user_radio_control_enabled
            && self.base != 0
        {
            type SetUserRadioFn = unsafe extern "C" fn(u8);
            // SAFETY: AOB-verified optional radio control toggle, called on the script thread.
            let f: SetUserRadioFn = unsafe { std::mem::transmute(self.base + rva) };
            unsafe { f(u8::from(enabled)) };
        }
    }

    fn set_vehicle_radio(&mut self, vehicle_ptr: usize, enabled: bool) {
        if vehicle_ptr >= 0x1_0000
            && let Some(rva) = self.cv.veh_set_radio_enabled
            && self.base != 0
        {
            type SetVehRadioFn = unsafe extern "C" fn(usize, u8);
            // SAFETY: AOB-verified optional per-vehicle radio toggle, called on the script thread.
            let f: SetVehRadioFn = unsafe { std::mem::transmute(self.base + rva) };
            unsafe { f(vehicle_ptr, u8::from(enabled)) };
        }
    }

    fn restore_station(&mut self, _station_index: i32) {
        // Vehicle radio state is restored by `set_vehicle_radio(veh, true)` and
        // `set_user_radio_control(true)`; explicit station re-tuning hooks in once a verified
        // RAGE9 station-setter RVA is added to `americasm-signatures.toml`.
    }
}

/// Lock-free emergency teardown signal used when `DLL_PROCESS_DETACH` fires during process exit
/// (`reserved != null`), avoiding any risk of deadlocking on killed threads holding `RUNTIME`.
pub fn mark_detaching() {
    next_connect_request();
    DETACHING.store(true, Ordering::SeqCst);
    BLOCK_STORY_SCRIPTS.store(false, Ordering::SeqCst);
    set_creator_camera_override(None);
    crate::world_sync::set_block_ambient_vehicles(false);
    crate::pause_ui::deactivate();
    crate::story_purge::deactivate();
    crate::boot_spawn::deactivate_just_no_script();
    crate::stability_hooks::deactivate();
    crate::native_invoker::deactivate_lockfree();
    STALL_WATCH_ENABLED.store(false, Ordering::Release);
    STALL_WATCH_LAST_TICK_MS.store(0, Ordering::Release);
    crate::native_notify::deactivate();
    crate::pad_input::deactivate();
}

/// Cleanly disconnects and unhooks all `americasm_hook` trampolines. Called from the overlay
/// `Quit` command only; `DllMain` never calls it, and the module is pinned once MP is enabled
/// (see [`pin_self_module`]), so `FreeLibrary` cannot unmap live hook or VEH targets.
pub fn detach() {
    crate::boot_guard::mark(crate::boot_guard::Stage::CleanExit);
    crate::process_audio::shutdown_and_restore_sync(Duration::from_millis(500));
    crate::game_volume::shutdown_and_restore_sync(Duration::from_millis(500));
    mark_detaching();
    crate::splitscreen_pads::uninstall_pad_isolation();
    crate::discovery::bump_page_cache_epoch();
    crate::discovery::reset_sig_cache_runtime_state();
    crate::overlay_d3d12::set_live_camera_source(None);
    crate::overlay_d3d12::clear_restart_hold();
    crate::overlay_d3d12::uninstall_overlay_hooks();
    crate::crash::uninstall_veh_crash_handler();
    mp_blip_allowlist_clear();
    if let Ok(mut rt) = runtime_lock().lock() {
        rt.transport.disconnect("dll detach");
        rt.voice = None;
        rt.lmp3_negotiated = false;
        rt.session_switch = crate::session_switch::SessionSwitchCoordinator::new();
        rt.last_restart_notice_key = None;
        rt.pending_reconnect_priority_token = None;
        if let Some(mut ipc) = rt.discord_ipc.take() {
            let _ = ipc.clear_presence();
        }
        rt.discord_last_update = None;
        rt.resources.unload_all();
        rt.resmon_entries.clear();
        rt.resmon_sampled_at = None;
        rt.world_sync.clear_tracking();
        rt.projectile_sync = Default::default();
        rt.script_to_native_blips.clear();
        rt.native_blips_to_release.clear();
        rt.active_speakers.clear();
        rt.prev_control_keys_down = 0;
        rt.boot_machine = None;
        if let Some(mut inv) = rt.native_invoker.take() {
            inv.uninstall();
        }
        rt.stability_hooks = None;
        rt.just_no_script_hooks = None;
        rt.story_purge_hooks = None;
        rt.pause_ui_hooks = None;
        let radio_release = rt.car_radio_suppressor.release_on_detach(None);
        if radio_release.has_engine_calls()
            && let Some(ref title) = rt.title
        {
            let mut adapter = EngineCarRadioAdapter {
                base: title.base,
                cv: &title.combat_veh_sync,
            };
            crate::streamer_mode::dispatch_car_radio_step(radio_release, &mut adapter);
        }
        rt.car_radio_block_controls = false;
        rt.create_player_sync_req_hook = None;
        rt.cam_commit_hook = None;
        rt.weapon_fire_hook = None;
        rt.veh_spawn_gate_hook = None;
        rt.tick_hook = None;
        rt.script_hook = None;
        SCRIPT_THREAD_HOOKED.store(false, Ordering::SeqCst);
        SCRIPT_THREAD_SEEN.store(false, Ordering::SeqCst);
        rt.title = None;
        rt.attached_at = None;
        rt.scripts_seen_at = None;
        rt.waiting_for_scripts_logged = false;
        rt.world_ready = false;
        rt.world_ready_since = None;
        rt.world_ready_at = None;
        rt.first_local_swap_done = false;
        rt.intro_hold_told = false;
        rt.pending_despawn_all = false;
        rt.pending_local_session_reset = false;
        rt.pending_respawn = None;
        rt.pending_force_teleport = None;
        rt.pending_local_health = None;
        rt.health_ref = None;
        rt.pending_open_creator = false;
        rt.last_vitals_sent = None;
        rt.creator_auto_swapped = false;
        rt.creator_anchor = None;
        rt.creator_return = None;
        rt.session_placement = None;
        rt.move_keeper.reset();
        rt.seat_keeper.reset();
        rt.clear_session_intents();
        rt.creator_frozen_ped = 0;
        rt.creator_preview_appearance = None;
        rt.creator_preview_dirty = false;
        rt.local_health = 100.0;
        rt.local_downed = false;
        rt.prev_fire_key_down = false;
        PENDING_LOCAL_SHOTS.store(0, Ordering::Relaxed);
        rt.character_locked = false;
    }
    // Reset all hook circuit-breaker slots & counts so a subsequent hot re-attach starts clean.
    americasm_hook::global_registry().clear();
}

pub fn is_detaching() -> bool {
    DETACHING.load(Ordering::Relaxed)
}

/// Helper exposed for tests to verify `cta_mp_attach` Layer 1 flow.
pub fn try_attach_host(base: usize, size: usize) -> bool {
    ensure_initialized_from_hinst();
    if let Ok(mut rt) = runtime_lock().lock()
        && !rt.enabled
    {
        rt.enabled = is_mp_enabled(rt.dll_dir.as_deref());
        if !rt.enabled {
            return false;
        }
    }
    // SAFETY: `validate_mapped_candidate` checks `VirtualQuery` readability before reading PE headers.
    let Some(title) = (unsafe {
        crate::discovery::validate_mapped_candidate(base, size, DiscoverySource::HostExport)
    }) else {
        return false;
    };
    attach_discovered(title)
}

/// A script tick at least this long gets a `slow_tick` line naming the slow steps.
const SLOW_TICK: Duration = Duration::from_millis(250);
/// How many `slow_tick` lines one process writes.
const SLOW_TICK_LINES: u32 = 40;
/// Steps shorter than this are left out of a `slow_tick` line.
const SLOW_TICK_PART: Duration = Duration::from_millis(5);
static SLOW_TICK_LOGGED: AtomicU32 = AtomicU32::new(0);

thread_local! {
    /// The current script tick's checkpoints: source line and the time it was reached.
    static TICK_MARKS: std::cell::RefCell<Vec<(u32, Instant)>> =
        std::cell::RefCell::new(Vec::with_capacity(64));
}

/// Starts the checkpoint list for a script tick entered at `entered`.
fn tick_marks_begin(entered: Instant) {
    TICK_MARKS.with(|m| {
        if let Ok(mut m) = m.try_borrow_mut() {
            m.clear();
            m.push((0, entered));
        }
    });
}

/// Notes that the script tick reached source line `line` (`tick_mark(line!())`). Cheap: one
/// clock read and a push into a list that keeps its capacity.
#[inline]
fn tick_mark(line: u32) {
    TICK_MARKS.with(|m| {
        if let Ok(mut m) = m.try_borrow_mut()
            && m.len() < 256
        {
            m.push((line, Instant::now()));
        }
    });
}

/// A tick that took `spent` ends. A slow one logs each step of 5 ms or more as
/// `from_line-to_line:ms`, so the log names the code that held the game's main thread.
fn tick_marks_end(spent: Duration, paused: bool) {
    if spent < SLOW_TICK || SLOW_TICK_LOGGED.load(Ordering::Relaxed) >= SLOW_TICK_LINES {
        return;
    }
    let parts = TICK_MARKS.with(|m| {
        let Ok(m) = m.try_borrow() else {
            return String::new();
        };
        let mut out = String::new();
        for w in m.windows(2) {
            let d = w[1].1.saturating_duration_since(w[0].1);
            if d >= SLOW_TICK_PART {
                if !out.is_empty() {
                    out.push(',');
                }
                out.push_str(&format!("{}-{}:{:.0}", w[0].0, w[1].0, d.as_secs_f32() * 1000.0));
            }
        }
        out
    });
    let n = SLOW_TICK_LOGGED.fetch_add(1, Ordering::Relaxed) + 1;
    crate::diag_log::log(
        "slow_tick",
        &format!(
            "ms={:.0} paused={paused} n={n} parts=[{parts}]",
            spent.as_secs_f32() * 1000.0
        ),
    );
}

/// Captures `CTheScripts::UpdateAll`'s `cl` argument before the call runs (`cl != 0` = active
/// gameplay tick, `cl == 0` = paused/loading).
extern "C" fn on_script_tick_before(regs: *mut HookRegs, _user: usize) {
    if !regs.is_null() {
        let active = (unsafe { (*regs).rcx } & 0xff) != 0;
        ACTIVE_SCRIPT_TICK.store(active, Ordering::Relaxed);
    }
}

/// Main-thread script tick callback (`CTheScripts::Process->UpdateAll` after-hook).
///
/// Uses `ACTIVE_SCRIPT_TICK` captured before `UpdateAll` (`cl != 0` = active gameplay,
/// `cl == 0` = paused/loading). While paused/loading, keeps UDP transport alive via `poll()`
/// while skipping host engine entity mutations.
extern "C" fn on_script_tick_after(_regs: *mut HookRegs, _user: usize) {
    // The game's scripts have all run: from here until they run again, nothing that happens on
    // this thread is a game script's doing.
    crate::story_guard::note_running_script(0);
    ffi_guard("asi::on_script_tick_after", (), || {
        let entered = Instant::now();
        record_script_tick_heartbeat();
        tick_marks_begin(entered);
        let paused = !ACTIVE_SCRIPT_TICK.load(Ordering::Relaxed);
        if !paused {
            // SAFETY: running on the live RAGE9 main script thread; 1 ns fast-path when queue empty.
            let _ = unsafe { crate::native_invoker::drain_on_script_thread() };
            tick_mark(line!());
            // SAFETY: as above, outside any native.
            unsafe { crate::native_notify::drain_on_script_thread() };
            tick_mark(line!());
        }
        // Client scripts may call game natives only inside an active (non-paused) script tick on
        // this thread; during loading screens / pause menu (`paused == true`) natives are refused.
        let native_scope = crate::native_table::ScriptTickScope::enter(!paused);
        run_script_tick_inner(paused);
        drop(native_scope);
        tick_mark(line!());
        let spent = entered.elapsed();
        if !paused {
            crate::perf_stats::record_tick(spent);
        }
        tick_marks_end(spent, paused);
    });
}

/// Drains interactive standalone overlay commands OUTSIDE `runtime_lock()` so Connect DNS
/// never contends with the game main thread.
/// Overlay commands that found the runtime busy. They already left the overlay's queue, so
/// dropping them would lose a Creator submit or leave a preview click without effect; they run
/// first on the next drain instead.
static REQUEUED_OVERLAY_COMMANDS: Mutex<Vec<OverlayCommand>> = Mutex::new(Vec::new());
/// Bound on [`REQUEUED_OVERLAY_COMMANDS`]: a runtime that stays locked must not grow it forever.
const MAX_REQUEUED_OVERLAY_COMMANDS: usize = 64;

fn requeue_overlay_command(cmd: OverlayCommand) {
    if let Ok(mut q) = REQUEUED_OVERLAY_COMMANDS.lock()
        && q.len() < MAX_REQUEUED_OVERLAY_COMMANDS
    {
        q.push(cmd);
    }
}

fn take_requeued_overlay_commands() -> Vec<OverlayCommand> {
    REQUEUED_OVERLAY_COMMANDS
        .lock()
        .map(|mut q| std::mem::take(&mut *q))
        .unwrap_or_default()
}

/// Maximum time allowed for `detach()` + graceful `WM_CLOSE` before a dedicated watchdog thread
/// forcibly ends the host process so a deadlocked DLL detach or COM teardown never leaves a
/// zombie `vodka.exe` / host process behind.
const QUIT_WATCHDOG_DEADLINE: Duration = Duration::from_millis(2500);
/// Brief window after posting `WM_CLOSE` to let the host flush its own state and exit cleanly
/// before falling back to `TerminateProcess` (bypassing `LdrShutdownProcess` / `DllMain` locks).
const QUIT_GRACEFUL_CLOSE_WAIT: Duration = Duration::from_millis(400);

static QUIT_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
fn terminate_current_process(code: u32) -> ! {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
    // SAFETY: `GetCurrentProcess()` returns the valid pseudo-handle for the current process.
    // Calling `TerminateProcess` after our own cleanup avoids `std::process::exit` ->
    // `ExitProcess` -> `LdrShutdownProcess` deadlocks inside host runtimes (e.g. `vodka.exe`,
    // D3D12, SDL3, WebView2) that otherwise leave a zombie process running after the window closes.
    unsafe {
        TerminateProcess(GetCurrentProcess(), code);
    }
    std::process::abort()
}

#[cfg(not(windows))]
fn terminate_current_process(code: u32) -> ! {
    std::process::exit(code as i32)
}

#[cfg(windows)]
fn post_window_close(hwnd: usize) -> bool {
    if hwnd == 0 {
        return false;
    }
    use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
    // SAFETY: `PostMessageW` is asynchronous and returns 0 when `hwnd` is no longer valid.
    unsafe { PostMessageW(hwnd as *mut core::ffi::c_void, WM_CLOSE, 0, 0) != 0 }
}

#[cfg(not(windows))]
fn post_window_close(_hwnd: usize) -> bool {
    false
}

struct QuitTarget<'a> {
    hwnd: usize,
    reason: Option<&'a str>,
    graceful_wait: Duration,
}

/// Executes the ordered quit sequence: mark clean exit, optional server disconnect, client detach,
/// asynchronous `WM_CLOSE` with a brief graceful window, then hard termination if still alive.
fn run_quit_sequence(
    target: QuitTarget<'_>,
    mut mark_clean_exit: impl FnMut(),
    mut do_disconnect: impl FnMut(&str),
    mut do_detach: impl FnMut(),
    mut post_close: impl FnMut(usize) -> bool,
    mut sleep_fn: impl FnMut(Duration),
    mut hard_terminate: impl FnMut(u32),
) {
    mark_clean_exit();
    if let Some(r) = target.reason {
        do_disconnect(r);
    }
    do_detach();
    if target.hwnd != 0 && post_close(target.hwnd) && !target.graceful_wait.is_zero() {
        sleep_fn(target.graceful_wait);
    }
    hard_terminate(0);
}

/// Arms a lock-free watchdog that calls `on_timeout(0)` if shutdown does not finish within
/// `deadline`, guaranteeing the host process exits even if `detach()` blocks on a host lock.
fn arm_quit_watchdog(deadline: Duration, on_timeout: impl FnOnce(u32) + Send + 'static) {
    let _ = std::thread::Builder::new()
        .name("cta-asi-quit-watchdog".to_owned())
        .spawn(move || {
            std::thread::sleep(deadline);
            on_timeout(0);
        });
}

fn quit_host_process(reason: Option<&str>) -> ! {
    if QUIT_IN_PROGRESS.swap(true, Ordering::AcqRel) {
        // Another thread is already shutting down the process; wait briefly for it to finish,
        // then ensure termination so we never return into a half-detached runtime.
        std::thread::sleep(QUIT_WATCHDOG_DEADLINE);
        terminate_current_process(0);
    }
    let hwnd = crate::overlay_d3d12::captured_game_hwnd();
    arm_quit_watchdog(QUIT_WATCHDOG_DEADLINE, |code| {
        terminate_current_process(code);
    });
    run_quit_sequence(
        QuitTarget {
            hwnd,
            reason,
            graceful_wait: QUIT_GRACEFUL_CLOSE_WAIT,
        },
        || crate::boot_guard::mark(crate::boot_guard::Stage::CleanExit),
        |r| {
            let _ = disconnect(r);
        },
        detach,
        |h| {
            let posted = post_window_close(h);
            crate::diag_log::log(
                "quit_host",
                &format!(
                    "hwnd=0x{h:x} wm_close_posted={posted} reason={}",
                    reason.unwrap_or("quit")
                ),
            );
            posted
        },
        std::thread::sleep,
        |code| terminate_current_process(code),
    );
    terminate_current_process(0)
}

/// Runs the overlay's queued commands. `in_script_tick` is false on the background poll thread
/// (script tick stalled): `/`-commands then wait for the next script tick, where client scripts
/// handling them may call game natives.
fn drain_overlay_commands(in_script_tick: bool) {
    if !crate::overlay_d3d12::is_overlay_active() {
        return;
    }
    let mut cmds = take_requeued_overlay_commands();
    cmds.extend(crate::overlay_d3d12::drain_pending_commands());
    for cmd in cmds {
        match cmd {
            OverlayCommand::Connect {
                endpoint,
                server_name,
            } => {
                let attempt = next_connect_request();
                crate::overlay_d3d12::notify_loading_stage(LoadingStage::Resolving);
                let _ = std::thread::Builder::new()
                    .name("cta-asi-connect".to_owned())
                    .spawn(move || {
                        let (nick, model, world_was_entered) = {
                            let Ok(rt) = runtime_lock().lock() else {
                                return;
                            };
                            (
                                rt.config.nickname.clone(),
                                rt.config.ped_model,
                                rt.entered_world_notified,
                            )
                        };
                        if !connect_request(attempt, &endpoint, &nick, model) {
                            let err = runtime_lock()
                                .lock()
                                .ok()
                                .and_then(|rt| rt.last_error.clone())
                                .unwrap_or_else(|| format!("Failed to connect to {endpoint}"));
                            if CONNECT_REQUEST.load(Ordering::SeqCst) != attempt {
                                return;
                            }
                            crate::overlay_d3d12::notify_unexpected_disconnect_with_audio(
                                endpoint,
                                server_name,
                                err,
                                world_was_entered,
                            );
                        }
                    });
            }
            OverlayCommand::CancelConnect => {
                let _ = disconnect("cancelled by user");
            }
            OverlayCommand::RetryResources => {
                if let Ok(mut rt) = runtime_lock().lock() {
                    rt.resources.retry_failed();
                    rt.join.retry(Instant::now());
                    rt.join_failures_shown.clear();
                    rt.join_last_step = None;
                }
            }
            OverlayCommand::JoinWithoutResources => {
                if let Ok(mut rt) = runtime_lock().lock() {
                    rt.join.join_anyway();
                    rt.join_failures_shown.clear();
                    crate::diag_log::log(
                        "join_anyway",
                        "entering without the resources that failed",
                    );
                }
            }
            OverlayCommand::AnswerStreamContent(allow) => {
                if let Ok(mut rt) = runtime_lock().lock() {
                    let choice = if allow {
                        crate::stream_consent::Choice::Allow
                    } else {
                        crate::stream_consent::Choice::Skip
                    };
                    let endpoint = rt.last_connected_endpoint.clone();
                    rt.stream_consent_store().set(&endpoint, choice);
                    rt.stream_answer = Some(choice);
                    rt.stream_prompt_shown = None;
                    crate::diag_log::log(
                        "stream_consent",
                        &format!("server={endpoint} answer={choice:?}"),
                    );
                }
            }
            OverlayCommand::Disconnect => {
                let _ = disconnect("console disconnect");
            }
            OverlayCommand::Quit => {
                quit_host_process(None);
            }
            OverlayCommand::QuitWithReason(reason) => {
                quit_host_process(Some(&reason));
            }
            OverlayCommand::StoryMode => match crate::dev_console::story::spawn_story_mode_relaunch() {
                Ok(()) => {
                    crate::diag_log::log("storymode", "restarting the game in story mode");
                    quit_host_process(Some("left for story mode"));
                }
                Err(e) => {
                    crate::overlay_d3d12::push_console_log(format!("ERROR: storymode: {e}"));
                }
            },
            OverlayCommand::NuiDevTools(open) => {
                if let Ok(mut rt) = runtime_lock().lock()
                    && !rt.resources.nui_mut().set_dev_tools(open)
                {
                    crate::overlay_d3d12::push_console_log(
                        "WARNING: nui_devtools: the page browser (WebView2) is not running"
                            .to_owned(),
                    );
                }
            }
            OverlayCommand::NuiList => {
                let lines = runtime_lock()
                    .lock()
                    .ok()
                    .map(|rt| crate::nui_console::list_lines(rt.resources.nui()))
                    .unwrap_or_default();
                for line in lines {
                    crate::overlay_d3d12::push_console_log(line);
                }
            }
            OverlayCommand::NuiStats => {
                let lines = runtime_lock()
                    .lock()
                    .ok()
                    .map(|rt| {
                        let nui = rt.resources.nui();
                        // The shell answers asynchronously; this shows its previous report.
                        let _ = nui.request_shell_stats();
                        crate::nui_console::stats_lines(
                            nui,
                            americasm_nui::last_shell_stats(),
                            americasm_nui::browser_process_stats(
                                americasm_nui::browser_process_id(),
                            ),
                        )
                    })
                    .unwrap_or_default();
                for line in lines {
                    crate::overlay_d3d12::push_console_log(line);
                }
            }
            OverlayCommand::NuiReload(resource) => {
                let reloaded = runtime_lock()
                    .lock()
                    .ok()
                    .and_then(|mut rt| rt.resources.nui_mut().reload_frame(&resource));
                crate::overlay_d3d12::push_console_log(match reloaded {
                    Some(rev) => format!("nui_reload: reloading {resource}'s page (rev {rev})"),
                    None => format!("WARNING: nui_reload: '{resource}' has no page"),
                });
            }
            OverlayCommand::StreamingReport { by_size, filter } => {
                let lines = runtime_lock().lock().ok().map(|rt| {
                    crate::dev_console::stream::streaming_report(
                        &rt.resources.vfs_streaming_manifest().entries,
                        &rt.engine_stream.registered_entries(),
                        by_size,
                        &filter,
                    )
                });
                crate::overlay_d3d12::push_console_report(lines.unwrap_or_default());
            }
            OverlayCommand::SendChat(text) => {
                if !in_script_tick && text.trim_start().starts_with('/') {
                    requeue_overlay_command(OverlayCommand::SendChat(text));
                    continue;
                }
                if let Ok(mut rt) = runtime_lock().lock() {
                    send_chat_line(&mut rt, &text, true);
                }
            }
            OverlayCommand::SetPtt(active) => {
                let _ = set_push_to_talk(active);
            }
            OverlayCommand::RefreshDirectory => {
                crate::overlay_d3d12::trigger_directory_refresh();
            }
            OverlayCommand::PreviewCharacterModel(model_hash) => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    if let Some(ref mut app) = rt.creator_preview_appearance {
                        app.ped_model = model_hash;
                    }
                    rt.creator_preview_dirty = true;
                    rt.world_sync.queue_local_model_swap(model_hash);
                } else {
                    requeue_overlay_command(OverlayCommand::PreviewCharacterModel(model_hash));
                }
            }
            OverlayCommand::PreviewCharacterOutfit {
                model,
                outfit,
                preset,
            } => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.creator_preview_dirty = true;
                    rt.world_sync
                        .queue_local_model_swap_outfit(model, outfit, preset, true);
                } else {
                    requeue_overlay_command(OverlayCommand::PreviewCharacterOutfit {
                        model,
                        outfit,
                        preset,
                    });
                }
            }
            OverlayCommand::PreviewCharacterAppearance(draft) => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    // A running QA wardrobe sweep owns the Creator ped until it ends.
                    if rt.wardrobe_sweep.is_some() {
                        continue;
                    }
                    let prev_model = rt
                        .creator_preview_appearance
                        .as_ref()
                        .map_or(0, |a| a.ped_model);
                    let parsed = draft_to_parsed_appearance(draft);
                    rt.creator_preview_appearance = Some(parsed);
                    rt.creator_preview_dirty = true;
                    if draft.outfit != 0
                        && rt.world_sync.local_outfit() != (draft.ped_model, draft.outfit)
                    {
                        // Restoring a saved outfit can require a new ped even on the same model.
                        rt.world_sync.queue_local_model_swap_outfit(
                            draft.ped_model, draft.outfit, None, false,
                        );
                    } else if draft.ped_model != 0 && draft.ped_model != prev_model {
                        rt.world_sync.queue_local_model_swap(draft.ped_model);
                    }
                } else {
                    requeue_overlay_command(OverlayCommand::PreviewCharacterAppearance(draft));
                }
            }
            OverlayCommand::CreatorCameraControl {
                rotate_delta_deg,
                face_zoom,
            } => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.creator_ped_yaw += (f32::from(rotate_delta_deg)).to_radians();
                    rt.creator_face_zoom = face_zoom;
                } else {
                    requeue_overlay_command(OverlayCommand::CreatorCameraControl {
                        rotate_delta_deg,
                        face_zoom,
                    });
                }
            }
            OverlayCommand::CreateCharacter {
                name,
                ped_model,
                appearance,
            } => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    let (first_name, last_name) = split_character_name(&name);
                    let req = CharacterCreateRequest {
                        appearance: CharacterAppearance {
                            first_name,
                            last_name,
                            ped_model,
                            hair_style: appearance.hair_style,
                            hair_color: appearance.hair_color,
                            beard_style: appearance.beard_style,
                            top_drawable: appearance.top_drawable,
                            top_texture: appearance.top_texture,
                            pants_drawable: appearance.pants_drawable,
                            pants_texture: appearance.pants_texture,
                            shoes_drawable: appearance.shoes_drawable,
                            shoes_texture: appearance.shoes_texture,
                            accessories_drawable: appearance.accessories_drawable,
                            accessories_texture: appearance.accessories_texture,
                            hat: appearance.hat,
                            glasses: appearance.glasses,
                            undershirt: appearance.undershirt,
                            outfit: appearance.outfit,
                            settings: appearance.body_settings(),
                        },
                    };
                    if let Err(err) = rt.transport.send_character_create(&req) {
                        crate::overlay_d3d12::notify_character_error(format!(
                            "Failed to submit character: {err}"
                        ));
                    } else {
                        rt.config.nickname = name;
                        rt.creator_preview_appearance =
                            Some(draft_to_parsed_appearance(appearance));
                        rt.creator_preview_dirty = true;
                        rt.world_sync
                            .set_local_outfit_pref(ped_model, appearance.outfit);
                        rt.world_sync.queue_local_model_swap(ped_model);
                    }
                } else {
                    requeue_overlay_command(OverlayCommand::CreateCharacter {
                        name,
                        ped_model,
                        appearance,
                    });
                }
            }
            OverlayCommand::ExportDiagnostics => {
                export_diagnostics_from_runtime();
            }
            OverlayCommand::OpenLog => {
                let line = match crate::diag_log::open_in_editor() {
                    Ok(path) => format!("OPENED {}", path.display()),
                    Err(e) => format!("ERROR: could not open the log: {e}"),
                };
                crate::overlay_d3d12::push_console_log(line);
            }
            OverlayCommand::EmergencyReleaseNuiFocus => {
                crate::overlay_d3d12::set_nui_focus_state(false, false, false);
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.resources.emergency_release_nui_focus();
                } else {
                    // Retry on the next drain instead of losing the release.
                    crate::overlay_d3d12::request_emergency_nui_release();
                }
            }
            OverlayCommand::NuiWindowResized { width, height } => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.resources.resize_nui(width, height);
                } else {
                    requeue_overlay_command(OverlayCommand::NuiWindowResized { width, height });
                }
            }
            OverlayCommand::NetdumpControl(mode) => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    let start = mode.unwrap_or(!rt.netdump.is_active());
                    if start {
                        let hz = rt.transport.server_tick_hz().max(30);
                        rt.netdump.start(hz);
                        crate::diag_log::log("netdump_start", &format!("tick_hz={hz}"));
                        crate::overlay_d3d12::push_console_log(format!(
                            "NETDUMP STARTED (AMPCAP01 anonymized ring, {hz}Hz)"
                        ));
                    } else if rt.netdump.is_active() || !rt.netdump.is_empty() {
                        let data_mp_dir = rt.data_mp_dir();
                        match rt.netdump.stop_and_write(&data_mp_dir) {
                            Ok((path, count)) => {
                                let p = path.display().to_string();
                                crate::diag_log::log(
                                    "netdump_stop",
                                    &format!("path={p} records={count}"),
                                );
                                crate::overlay_d3d12::push_console_log(format!(
                                    "NETDUMP SAVED ({count} records): {p}"
                                ));
                            }
                            Err(err) => {
                                crate::overlay_d3d12::push_console_log(format!(
                                    "NETDUMP SAVE FAILED: {err}"
                                ));
                            }
                        }
                    } else {
                        crate::overlay_d3d12::push_console_log("NETDUMP IS NOT ACTIVE".to_owned());
                    }
                } else {
                    requeue_overlay_command(OverlayCommand::NetdumpControl(mode));
                }
            }
            OverlayCommand::PhotoMode => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.photo_toggle_requested = true;
                } else {
                    requeue_overlay_command(OverlayCommand::PhotoMode);
                }
            }
            OverlayCommand::NetCapture => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.capture_requested = true;
                } else {
                    requeue_overlay_command(OverlayCommand::NetCapture);
                }
            }
            OverlayCommand::Gadget(item) => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.pending_local_weapon = Some(item);
                } else {
                    requeue_overlay_command(OverlayCommand::Gadget(item));
                }
            }
            OverlayCommand::StreamProof(engine_path) => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.stream_proof_requested = Some(engine_path);
                    crate::overlay_d3d12::push_console_log(
                        "STREAM PROOF QUEUED (runs on the next in-world tick)".to_owned(),
                    );
                } else {
                    requeue_overlay_command(OverlayCommand::StreamProof(engine_path));
                }
            }
            OverlayCommand::ListKeybinds => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    if rt.keybinds.storage_path().is_none() {
                        let dir = rt.data_mp_dir();
                        rt.keybinds.configure_storage_dir(&dir);
                        crate::overlay_input::sync_bound_vks(&rt.keybinds);
                    }
                    let binds = rt.keybinds.list();
                    crate::overlay_d3d12::push_console_log(format!(
                        "REGISTERED KEYBINDS ({}):",
                        binds.len()
                    ));
                    for b in binds {
                        crate::overlay_d3d12::push_console_log(format!(
                            "  {:<18} key={:<8} default={:<8} ({})",
                            b.action, b.bound_key, b.default_key, b.description
                        ));
                    }
                } else {
                    requeue_overlay_command(OverlayCommand::ListKeybinds);
                }
            }
            OverlayCommand::BindKey { action, key } => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    match rebind_key_locked(&mut rt, &action, &key) {
                        Ok(updated) => {
                            crate::overlay_d3d12::push_console_log(format!(
                                "BOUND '{}' -> {} (saved to keybinds.json)",
                                updated.action, updated.bound_key
                            ));
                        }
                        Err(err) => {
                            crate::overlay_d3d12::push_console_log(format!("BIND ERROR: {err}"));
                        }
                    }
                }
            }
            OverlayCommand::VoiceSetVolume {
                player_id,
                volume_x100,
            } => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.ensure_voice_initialized();
                    let gain = (f32::from(volume_x100) / 100.0).clamp(0.0, 2.0);
                    if let Some(ref mut voice) = rt.voice {
                        voice.set_player_volume(PlayerId(player_id), gain);
                        crate::overlay_d3d12::push_console_log(format!(
                            "VOICE VOLUME: PID {player_id} -> {:.2}x",
                            gain
                        ));
                    } else {
                        crate::overlay_d3d12::push_console_log("VOICE ENGINE DISABLED".to_owned());
                    }
                }
            }
            OverlayCommand::VoiceToggleMute { player_id } => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.ensure_voice_initialized();
                    if let Some(ref mut voice) = rt.voice {
                        let muted = voice.toggle_player_mute(PlayerId(player_id));
                        let st = if muted { "MUTED" } else { "UNMUTED" };
                        crate::overlay_d3d12::push_console_log(format!(
                            "VOICE MUTE: PID {player_id} -> {st}"
                        ));
                    } else {
                        crate::overlay_d3d12::push_console_log("VOICE ENGINE DISABLED".to_owned());
                    }
                }
            }
            OverlayCommand::VoiceSetVad(mode) => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.ensure_voice_initialized();
                    if let Some(ref mut voice) = rt.voice {
                        let next = mode.unwrap_or(!voice.vad_enabled());
                        voice.set_vad_enabled(next);
                        rt.voice_open_mic = next;
                        let st = if next { "ON" } else { "OFF" };
                        crate::overlay_d3d12::push_console_log(format!(
                            "VOICE ENERGY+ZCR VAD: {st}"
                        ));
                    } else {
                        crate::overlay_d3d12::push_console_log("VOICE ENGINE DISABLED".to_owned());
                    }
                }
            }
            OverlayCommand::VoiceTest => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    rt.ensure_voice_initialized();
                    if let Some(ref mut voice) = rt.voice {
                        voice.trigger_voice_test_tone();
                        let st = voice.status();
                        crate::overlay_d3d12::push_console_log(format!(
                            "VOICE TEST TONE QUEUED (440Hz, playback_live={} headless={})",
                            st.playback_live, st.headless
                        ));
                    } else {
                        crate::overlay_d3d12::push_console_log("VOICE ENGINE DISABLED".to_owned());
                    }
                }
            }
            OverlayCommand::PlayerBlockConsole { cmd, args } => {
                if let Ok(mut rt) = runtime_lock().try_lock() {
                    handle_player_block_console_command(&mut rt, &cmd, &args);
                } else {
                    requeue_overlay_command(OverlayCommand::PlayerBlockConsole { cmd, args });
                }
            }
        }
    }
}

fn player_blocks_unix_secs_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn push_player_blocks_nui_state(rt: &mut AsiRuntime) {
    let json = rt.player_blocks.build_settings_nui_json();
    let _ = rt
        .resources
        .nui_mut()
        .send_nui_message_to("americasm-core-ui", &json);
}

fn init_player_blocks_on_connect(rt: &mut AsiRuntime, local_player_id: PlayerId) {
    let data_mp_dir = rt.data_mp_dir();
    let (mut blocks, _report) =
        crate::player_blocks::ClientBlockManager::load_or_default(&data_mp_dir);
    blocks.set_local_player_id(local_player_id);
    if let Some(pk) = rt.transport.server_ed_pub() {
        let scope = americasm_proto::ServerBlockScope::from_server_pubkey(&pk);
        blocks.on_connected(scope, local_player_id);
    }
    if let Some(voice) = &mut rt.voice {
        blocks.sync_voice_engine_all(voice);
    }
    rt.player_blocks = blocks;
    crate::settings_tabs::pages::set_page(rt.player_blocks.build_settings_page());
    push_player_blocks_nui_state(rt);
}

fn handle_player_block_console_command(rt: &mut AsiRuntime, cmd: &str, args: &str) {
    let now_unix = player_blocks_unix_secs_now();
    let outcome = rt
        .player_blocks
        .execute_console_command(cmd, args, rt.voice.as_mut(), now_unix);
    for line in outcome.lines {
        crate::overlay_d3d12::push_console_log(line);
    }
    if let Some(wire_update) = outcome.wire_update {
        let _ = rt
            .transport
            .send_net_event(americasm_proto::EVENT_PLAYER_BLOCK_UPDATE, &wire_update);
    }
    for chunk in outcome.wire_sync_chunks {
        let _ = rt
            .transport
            .send_net_event(americasm_proto::EVENT_PLAYER_BLOCK_SYNC, &chunk);
    }
    if outcome.refresh_settings_page {
        crate::settings_tabs::pages::set_page(rt.player_blocks.build_settings_page());
        push_player_blocks_nui_state(rt);
    }
}

fn handle_player_block_nui_callback(
    rt: &mut AsiRuntime,
    callback_name: &str,
    target_pid: PlayerId,
) {
    let now_unix = player_blocks_unix_secs_now();
    if let Ok(Some(mutation)) = rt.player_blocks.handle_scoreboard_nui_callback(
        callback_name,
        target_pid,
        rt.voice.as_mut(),
        now_unix,
    ) {
        let _ = rt.transport.send_net_event(
            americasm_proto::EVENT_PLAYER_BLOCK_UPDATE,
            &mutation.wire_update,
        );
        crate::settings_tabs::pages::set_page(rt.player_blocks.build_settings_page());
        push_player_blocks_nui_state(rt);
    }
}

fn drain_player_block_settings_changes(rt: &mut AsiRuntime) {
    let raw = crate::settings_tabs::pages::changes(|p| {
        p == crate::player_blocks::BLOCKED_PLAYERS_SETTINGS_PAGE_ID
    });
    if raw.is_empty() {
        return;
    }
    let changes: Vec<(String, u32)> = raw.into_iter().map(|(_, row, value)| (row, value)).collect();
    let now_unix = player_blocks_unix_secs_now();
    let res = rt
        .player_blocks
        .apply_settings_page_changes(&changes, now_unix);
    if let Some(voice) = &mut rt.voice {
        for &pid in &res.changed_voice_pids {
            if rt.player_blocks.should_block_voice(pid) {
                voice.remove_speaker(pid, false);
            }
            rt.player_blocks.sync_voice_engine_peer(voice, pid);
        }
    }
    for mutation in &res.mutations {
        let _ = rt.transport.send_net_event(
            americasm_proto::EVENT_PLAYER_BLOCK_UPDATE,
            &mutation.wire_update,
        );
    }
    for chunk in &res.cleared_all_sync_chunks {
        let _ = rt
            .transport
            .send_net_event(americasm_proto::EVENT_PLAYER_BLOCK_SYNC, chunk);
    }
    crate::settings_tabs::pages::set_page(rt.player_blocks.build_settings_page());
    push_player_blocks_nui_state(rt);
}

fn split_character_name(raw: &str) -> (String, String) {
    let trimmed = raw.trim();
    match trimmed.split_once(char::is_whitespace) {
        Some((first, last)) => (first.trim().to_owned(), last.trim().to_owned()),
        None => (trimmed.to_owned(), "Citizen".to_owned()),
    }
}

fn script_value_from_bag_value(val: &BagValue) -> ScriptValue {
    match val {
        BagValue::Null => ScriptValue::Null,
        BagValue::Bool(b) => ScriptValue::Bool(*b),
        BagValue::Int(i) => ScriptValue::Int(*i),
        BagValue::Float(f) => ScriptValue::Float(*f),
        BagValue::Str(s) => ScriptValue::Str(s.clone()),
        BagValue::Bytes(b) => ScriptValue::Bytes(b.clone()),
    }
}

fn build_symbolized_crash_bundle(
    raw_crash_log: &str,
    stall: Option<&crate::stall_watch::StallSnapshot>,
    resolved_symbols: &HashMap<String, usize>,
    player_names: &[String],
) -> crate::crash_bundle::SymbolizedCrashBundle {
    let idx = crate::crash_bundle::RvaSymbolIndex::from_resolved_map(resolved_symbols);
    let rva_frames = crate::crash_bundle::extract_rva_frames(raw_crash_log, stall);
    let stall_text = stall.map_or("", |s| s.summary_line.as_str());
    let name_refs: Vec<&str> = player_names
        .iter()
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .collect();
    crate::crash_bundle::SymbolizedCrashBundle::build(
        crate::crash_bundle::CrashBundleInput {
            build_version: env!("CARGO_PKG_VERSION"),
            crash_log: raw_crash_log,
            stall_snapshot: stall_text,
            rva_frames: &rva_frames,
            player_names: &name_refs,
        },
        &idx,
    )
}

fn export_diagnostics_from_runtime() {
    let (data_mp_dir, input, resolved_symbols, player_names) = {
        let Ok(rt) = runtime_lock().try_lock() else {
            crate::overlay_d3d12::push_console_log(
                "DIAG EXPORT BUSY: try again in a moment.".to_owned(),
            );
            return;
        };
        let data_mp_dir = rt
            .effective_config_path()
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| crate::isolation::resolve_data_dir(rt.dll_dir.as_deref()));

        let hook_snaps = americasm_hook::global_registry().snapshots();
        let tripped_hooks = hook_snaps.iter().filter(|s| s.bypassed).count();
        let aob_summary = match rt.title {
            Some(t) => format!(
                "attached=true source={} world_sync={} pause_ui={} save_free_boot={} stability_hooks={} loco={} hooks={} tripped_hooks={}",
                t.source.as_str(),
                t.world_sync.is_some(),
                t.pause_ui.is_some(),
                t.save_free_boot.resolved_count(),
                t.stability_hooks.resolved_count(),
                t.extended_sync.task_goto_point_ctor.is_some(),
                hook_snaps.len(),
                tripped_hooks,
            ),
            None => format!(
                "attached=false hooks={} tripped_hooks={}",
                hook_snaps.len(),
                tripped_hooks
            ),
        };
        let nui_summary = format!(
            "mode={:?} detail={}",
            rt.resources.nui().backend_mode(),
            rt.resources.nui().last_attach_detail()
        );
        let sum = rt.transport.summary();
        let network_summary = format!(
            "status={} proto={} lmp3_caps=0x{:x} encrypted={} rtt_ms={} loss_pct={:.1} tick_hz={} players={}/{} remote_peds={} remote_vehicles={} fps={}",
            sum.status.as_str(),
            rt.protocol_mode_label(),
            rt.negotiated_lmp3_caps.bits(),
            rt.transport.is_encrypted(),
            sum.rtt_ms,
            rt.transport.packet_loss_pct(),
            rt.transport.server_tick_hz(),
            sum.player_count,
            sum.max_players,
            rt.world_sync.active_ped_count(),
            rt.world_sync.active_vehicle_count(),
            crate::overlay_d3d12::current_fps(),
        );
        let resmon_lines: Vec<String> = rt
            .resources
            .resource_metrics_snapshot()
            .into_iter()
            .map(|(name, m, handles)| {
                let avg_us = if m.tick_ema_us > 0.0 {
                    m.tick_ema_us.round() as u64
                } else {
                    m.last_tick_us
                };
                format!(
                    "{name:<26} avg={avg_us:>4}us peak={:>4}us mem={:>5}KiB handles={handles}",
                    m.tick_p99_us.max(m.last_tick_us),
                    m.memory_bytes / 1024
                )
            })
            .collect();
        let asi_log_tail: Vec<String> = fs::read_to_string(rt.diag_log_path())
            .ok()
            .map(|txt| {
                let all: Vec<&str> = txt.lines().collect();
                let skip = all.len().saturating_sub(60);
                all[skip..].iter().map(|s| (*s).to_owned()).collect()
            })
            .unwrap_or_default();

        let resolved_symbols = rt
            .title
            .map(|t| t.resolved_symbol_map())
            .unwrap_or_else(crate::discovery::last_resolved_symbol_map);
        let mut player_names: Vec<String> = Vec::new();
        if !rt.config.nickname.trim().is_empty() {
            player_names.push(rt.config.nickname.clone());
        }
        for remote in rt.transport.remote_players().values() {
            if !remote.nickname.trim().is_empty() {
                player_names.push(remote.nickname.clone());
            }
        }

        (
            data_mp_dir,
            crate::diag_log::DiagnosticsExportInput {
                aob_summary,
                nui_summary,
                network_summary,
                resmon_lines,
                extra_log_lines: asi_log_tail,
            },
            resolved_symbols,
            player_names,
        )
    };

    // If an asi-crash.log or captured stall snapshot exists, emit a PII-scrubbed symbolized crash
    // bundle backed by live resolved `RvaSymbolIndex` symbols, stall frames, and player names.
    let crash_log_path = data_mp_dir.join(crate::crash::CRASH_LOG_FILENAME);
    let raw_crash_log = fs::read_to_string(&crash_log_path).unwrap_or_default();
    let stall_snap = crate::crash::last_stall_snapshot();
    if !raw_crash_log.trim().is_empty() || stall_snap.is_some() {
        let bundle = build_symbolized_crash_bundle(
            &raw_crash_log,
            stall_snap.as_ref(),
            &resolved_symbols,
            &player_names,
        );
        let _ = bundle.write_atomic_in_data_mp(&data_mp_dir, "diag-crash-bundle.json");
    }

    match crate::diag_log::export_redacted_diagnostics(&data_mp_dir, &input) {
        Ok(path) => {
            let path_str = path.display().to_string();
            let copied = crate::overlay_input::write_clipboard_text(&path_str);
            let clip_msg = if copied {
                " (path copied to clipboard)"
            } else {
                ""
            };
            crate::diag_log::log("diag_export", &format!("path={path_str} copied={copied}"));
            crate::overlay_d3d12::push_console_log(format!(
                "DIAGNOSTICS EXPORTED: {path_str}{clip_msg}"
            ));
        }
        Err(err) => {
            crate::overlay_d3d12::push_console_log(format!("DIAG EXPORT FAILED: {err}"));
        }
    }
}

/// Light setting of the car the local player drives (see [`crate::vehicle_lights`]).
static DRIVER_LIGHTS: Mutex<Option<crate::vehicle_lights::DriverLights>> = Mutex::new(None);

/// Client script output (`print`, errors, stops): all of it in the F8 console, a bounded number of
/// lines per second in the log file.
fn show_script_lines(lines: Vec<(String, String)>) {
    static GATE: Mutex<Option<crate::script_log::FileLineGate>> = Mutex::new(None);
    let mut gate = GATE.lock().unwrap_or_else(|e| e.into_inner());
    let gate = gate.get_or_insert_default();
    for (resource, text) in lines {
        if gate.admit(Instant::now()) {
            let one_line = text.replace('\n', " | ");
            crate::diag_log::log("script", &format!("[{resource}] {one_line}"));
        }
        // Every line of a longer error (its stack trace) keeps the level of the first.
        let mut level = crate::dev_console::LogLevel::Info;
        for (i, line) in text.lines().enumerate() {
            let shown = if i == 0 {
                format!("[{resource}] {line}")
            } else {
                crate::dev_console::format_line(level, &resource, line)
            };
            if i == 0 {
                level = crate::dev_console::classify_line(&shown).level;
            }
            crate::overlay_d3d12::push_console_log(shown);
        }
    }
}

/// Tells the script author in F8 that an event to the server was refused because it cannot
/// be encoded (over the 900-byte wire limit). Nothing was queued; no message is added to the
/// wire, so this works with every server. At most 5 lines a second, so a loop that fires such
/// events cannot flood the console. Other errors (not connected) stay silent as before.
/// Applies the server's NUI page limit (`setr nui_max_frames`; without it there is no limit)
/// before resources start, so their pages mount under the server's limit.
fn apply_server_nui_limit(rt: &mut AsiRuntime) {
    let Some(americasm_proto::state_bag::BagValue::Str(s)) = rt.transport.state_bags().get(
        americasm_proto::state_bag::BagTarget::Global,
        "__convar:nui_max_frames",
    ) else {
        return;
    };
    let Ok(n) = s.trim().parse::<usize>() else {
        return;
    };
    let range = americasm_nui::NUI_FRAME_LIMIT_RANGE;
    if rt.resources.nui_mut().max_frames() != Some(n.clamp(*range.start(), *range.end())) {
        let set = rt.resources.nui_mut().set_max_frames(n);
        crate::diag_log::log("nui_max_frames", &format!("server={n} limit={set}"));
    }
}

fn report_script_event_refused(name: &str, size: usize, err: &americasm_proto::TransportError) {
    static GATE: Mutex<Option<(Instant, u32)>> = Mutex::new(None);
    if !matches!(err, americasm_proto::TransportError::Codec(_)) {
        return;
    }
    {
        let mut gate = GATE.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let (since, count) = gate.get_or_insert((now, 0));
        if now.duration_since(*since) >= Duration::from_secs(1) {
            *since = now;
            *count = 0;
        }
        *count += 1;
        if *count > 5 {
            return;
        }
    }
    let line = format!(
        "[script] event \"{name}\" to the server was not sent ({size} bytes of arguments): {err}. One event carries at most {} KiB (over 900 bytes it travels in pieces, which needs a 4.0 server); split larger values into parts",
        americasm_scripting::MAX_EVENT_PAYLOAD_BYTES / 1024
    );
    crate::diag_log::log("script", &line);
    crate::overlay_d3d12::push_console_log(line);
}

/// Client script events to the server are paced under the server's event budget. Tells the
/// player in F8 when a script queues more than leaves in a few seconds, and when events are
/// dropped because too much is waiting, instead of letting the server drop them silently.
fn report_script_event_pacing(rt: &mut AsiRuntime) {
    static BACKLOG_REPORTED: AtomicBool = AtomicBool::new(false);
    let dropped = rt.transport.take_script_events_dropped();
    if dropped > 0 {
        let line = format!(
            "[script] {dropped} event(s) to the server were dropped: more than 16 MiB was waiting to be sent"
        );
        crate::diag_log::log("script", &line);
        crate::overlay_d3d12::push_console_log(line);
    }
    let (events, bytes) = rt.transport.script_event_backlog();
    let secs = events as f64 / americasm_proto::client::SCRIPT_EVENTS_PER_SEC;
    if events == 0 {
        BACKLOG_REPORTED.store(false, Ordering::Relaxed);
    } else if secs > 5.0 && !BACKLOG_REPORTED.swap(true, Ordering::Relaxed) {
        let line = format!(
            "[script] {events} event(s) ({} KiB) to the server are queued and arrive over about {:.0} s; keep client to server values under about 16 KiB",
            bytes.div_ceil(1024),
            secs.ceil()
        );
        crate::diag_log::log("script", &line);
        crate::overlay_d3d12::push_console_log(line);
    }
}

/// F8 `netEventLog`: one console line per script network event (at most 40 a second).
fn note_net_event(rt: &mut AsiRuntime, outgoing: bool, name: &str, size: usize) {
    if crate::dev_console::flags() & crate::dev_console::FLAG_NET_EVENT_LOG == 0 {
        return;
    }
    let (show, dropped) = rt.dev_feed.event_lines.admit(Instant::now(), 40);
    if dropped > 0 {
        crate::overlay_d3d12::push_console_log(format!(
            "[net] WARNING: {dropped} more event(s) were not shown (over 40 a second)"
        ));
    }
    if show {
        crate::overlay_d3d12::push_console_log(crate::dev_console::netstats::net_event_line(
            outgoing, name, size,
        ));
    }
}

/// Feeds the F8 console a few times a second: network rates (and the `net_statsFile` CSV once
/// a second), client CPU, synced objects, streaming, running resources and the server's
/// replicated variables. What only an overlay shows is read only while that overlay is on.
fn publish_dev_stats(rt: &mut AsiRuntime, local_pos: [f32; 3], now: Instant) {
    use crate::dev_console::{self as dc, netstats};
    let counters = netstats::NetCounters {
        rx_bytes: rt.transport.rx_wire_bytes(),
        rx_packets: rt.transport.rx_wire_packets(),
        tx_bytes: rt.transport.tx_wire_bytes(),
        tx_packets: rt.transport.tx_wire_packets(),
    };
    let window = rt.dev_feed.rates.sample(now, counters);
    if let Some(rates) = window
        && rt.dev_feed.csv_name().is_some()
    {
        let unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let row = netstats::StatsRow {
            unix_ms,
            ping_ms: rt.transport.rtt_ms(),
            loss_pct: rt.transport.packet_loss_pct(),
            rates,
            fps: crate::overlay_d3d12::current_fps(),
        };
        rt.dev_feed.write_csv(&row);
    }
    if rt
        .dev_feed
        .last_publish
        .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(250))
    {
        return;
    }
    rt.dev_feed.last_publish = Some(now);
    let wanted = dc::stats_file();
    if wanted.as_deref() != rt.dev_feed.csv_name() {
        let data_mp = rt.data_mp_dir();
        if let Some(line) = rt.dev_feed.sync_csv(wanted.as_deref(), &data_mp) {
            crate::overlay_d3d12::push_console_log(line);
        }
    }
    let flags = dc::flags();
    let cpu_pct = if flags & dc::FLAG_PERF != 0 {
        rt.dev_feed.cpu.sample(now)
    } else {
        None
    };
    let dist = |p: [f32; 3]| {
        let d = [p[0] - local_pos[0], p[1] - local_pos[1], p[2] - local_pos[2]];
        (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt()
    };
    let mut net_objects = Vec::new();
    if flags & dc::FLAG_NET_OBJECTS != 0 {
        for (pid, st) in &rt.scratch_remote_peds {
            let label = rt
                .transport
                .remote_player(*pid)
                .map_or_else(String::new, |p| p.nickname.clone());
            net_objects.push(dc::NetObjectRow {
                kind: "player",
                id: u32::from(pid.raw()),
                owner: pid.raw(),
                label,
                dist_m: dist(st.pos),
            });
        }
        for (id, v) in &rt.scratch_remote_vehs {
            net_objects.push(dc::NetObjectRow {
                kind: "vehicle",
                id: id.raw(),
                owner: v.owner.raw(),
                label: format!("model {:#x}", v.model),
                dist_m: dist(v.pos),
            });
        }
        for (id, n) in rt.transport.shared_npcs() {
            net_objects.push(dc::NetObjectRow {
                kind: "npc",
                id: id.raw(),
                owner: n.owner.raw(),
                label: format!("model {:#x}", n.model),
                dist_m: dist(n.pos),
            });
        }
        net_objects.sort_by(|a, b| a.dist_m.total_cmp(&b.dist_m));
        net_objects.truncate(64);
    }
    let stream = if flags & dc::FLAG_STREAM_DEBUG != 0 {
        let manifest = rt.resources.vfs_streaming_manifest();
        dc::StreamDebug {
            vfs_entries: manifest.entries.len(),
            vfs_bytes: manifest.entries.iter().map(|e| e.size_bytes).sum(),
            engine_mounts: rt.engine_stream.mounted_count(),
            engine_registered: rt.engine_stream.registered_count(),
            engine_pending: rt.engine_stream.has_pending(),
        }
    } else {
        dc::StreamDebug::default()
    };
    let mut replicated = Vec::new();
    for (key, value) in rt.transport.state_bags().target_entries(BagTarget::Global) {
        let BagValue::Str(val) = value else {
            continue;
        };
        if let Some(name) = key
            .strip_prefix(americasm_scripting::convars::CONVAR_STATE_BAG_PREFIX)
            .or_else(|| key.strip_prefix("convar:"))
            && !replicated.iter().any(|(k, _): &(String, String)| k == name)
        {
            replicated.push((name.to_owned(), val.clone()));
        }
    }
    replicated.sort();
    let stats = dc::DevStats {
        connected: rt.transport.status() == ConnectionStatus::Connected,
        fps: crate::overlay_d3d12::current_fps(),
        ping_ms: rt.transport.rtt_ms(),
        loss_pct: rt.transport.packet_loss_pct(),
        cpu_pct,
        net: rt.dev_feed.rates.rates(),
        net_players: rt.scratch_remote_peds.len(),
        net_vehicles: rt.scratch_remote_vehs.len(),
        net_npcs: rt.transport.shared_npcs().len(),
        net_objects,
        stream,
        running_resources: rt.resmon_entries.iter().map(|e| e.name.clone()).collect(),
        replicated,
        stats_file: rt.dev_feed.csv_name().map(str::to_owned),
    };
    crate::overlay_d3d12::update_dev_stats(stats);
}

fn apply_client_script_flush(rt: &mut AsiRuntime, flush: ClientScriptFlush) {
    if !flush.logs.is_empty() {
        show_script_lines(flush.logs);
    }
    use americasm_scripting::event_fragments::{EVENT_FRAGMENT, needs_split, split};
    static NEXT_PIECE_ID: AtomicU32 = AtomicU32::new(1);
    for (name, payload) in flush.server_events {
        note_net_event(rt, true, &name, payload.len());
        // Over 900 bytes the event travels in pieces that the server puts back together
        // (up to 64 KiB); the paced backlog keeps them inside the server's event budget.
        if needs_split(payload.len()) {
            let id = NEXT_PIECE_ID.fetch_add(1, Ordering::Relaxed);
            let Some(pieces) = split(id, &name, &payload) else {
                report_script_event_refused(
                    &name,
                    payload.len(),
                    &americasm_proto::CodecError::LengthLimitExceeded {
                        len: payload.len(),
                        limit: americasm_scripting::MAX_EVENT_PAYLOAD_BYTES,
                    }
                    .into(),
                );
                continue;
            };
            for piece in pieces {
                if let Err(err) = rt.transport.send_script_event(EVENT_FRAGMENT, &piece) {
                    report_script_event_refused(&name, payload.len(), &err);
                    break;
                }
            }
            continue;
        }
        if let Err(err) = rt.transport.send_script_event(&name, &payload) {
            report_script_event_refused(&name, payload.len(), &err);
        }
    }
    report_script_event_pacing(rt);
    for (target, key, value, replicated) in flush.state_bag_writes {
        let _ = rt.transport.set_state_bag(target, key, value, replicated);
    }
    if let Some(line) = flush.proximity_chat {
        crate::overlay_d3d12::push_incoming_chat(line);
    }
    // The game's own feed ticker and hint box when native notifications are on; the overlay's
    // notice and help text otherwise (`AMERICASM_NATIVE_NOTIFY=0`, patterns missing, queue full,
    // a coloured `type`, or F07 Streamer Mode active).
    for notice in flush.notifications {
        crate::native_notify::show_notice(notice);
    }
    if let Some(help) = flush.help_text
        && !crate::native_notify::show_hint(&help, 0)
    {
        crate::overlay_d3d12::set_help_text(help);
    }
    if let Some(focus) = flush.nui_focus {
        crate::overlay_d3d12::set_nui_focus_state(
            focus.has_focus,
            focus.has_cursor,
            focus.keep_input,
        );
    }
    for (callback_name, target_pid) in flush.player_block_nui_callbacks {
        handle_player_block_nui_callback(rt, &callback_name, target_pid);
    }
    let local_pid = rt.transport.local_player_id().unwrap_or(PlayerId::NONE);
    for op in flush.client_world_ops {
        match op {
            ClientWorldOp::PlayTaskAnim(anim) => rt.world_sync.queue_task_anim(local_pid, anim),
            ClientWorldOp::PlayEmote {
                dict_hash,
                clip_hash,
                flags,
                ..
            } => {
                let anim = AnimSync {
                    player_id: local_pid,
                    dict_hash,
                    clip_hash,
                    phase: 0.0,
                    speed: 1.0,
                    flags,
                };
                let _ = rt.transport.send_anim_sync(&anim);
                if local_pid.is_valid() {
                    rt.world_sync.queue_anim_sync(anim);
                }
            }
            ClientWorldOp::StopEmote => stop_local_emote(rt, local_pid),
            ClientWorldOp::SubmitShopAppearance(req) => {
                let _ = rt.transport.send_shop_appearance(&req);
            }
            // The weapon wheel's pick: only an item the wheel listed, or empty hands.
            ClientWorldOp::SelectWeapon { item } => {
                // Picking what is already in the hand keeps it there (drawing the same item
                // again put it away).
                let listed = item != rt.held_weapon
                    && (item == 0 || rt.owned_weapons.iter().any(|w| w.hash == item));
                crate::diag_log::log(
                    "weapon_wheel_pick",
                    &format!(
                        "item=0x{item:08x} listed={listed} held=0x{:08x}",
                        rt.held_weapon
                    ),
                );
                if listed {
                    rt.pending_local_weapon = Some(item);
                }
            }
            ClientWorldOp::SetArmour { value } => rt.pending_local_armor = Some(value),
            ClientWorldOp::DiscordPresence(op) => {
                if let americasm_scripting::DiscordPresenceOp::AppId(id) = &op {
                    rt.discord_script_app_id = Some(id.clone());
                } else {
                    rt.discord_script.get_or_insert_with(Default::default).apply(&op);
                }
                rt.discord_presence_dirty = true;
            }
            ClientWorldOp::AudioStream { resource, op } => match op {
                americasm_scripting::AudioStreamOp::Station {
                    name,
                    url,
                    volume,
                    picture,
                } => {
                    crate::custom_radio::configure(&resource, Some((name, url, volume)));
                    let png = picture.as_deref().map(|file| {
                        let path = rt
                            .resources
                            .resource_sound_path(&resource, file)
                            .ok_or_else(|| format!("{file} is not a file the resource sends to players"))?;
                        let meta = std::fs::metadata(&path).map_err(|e| format!("{file}: {e}"))?;
                        if meta.len() > crate::custom_radio::MAX_PICTURE_FILE {
                            return Err(format!("{file} is bigger than 4 MB"));
                        }
                        // Page files may sit scrambled in the private cache.
                        americasm_resources::private_cache::read(&path)
                            .map_err(|e| format!("{file}: {e}"))
                    });
                    let done = match png.transpose() {
                        Ok(png) => crate::custom_radio::set_picture(&resource, png.as_deref()),
                        Err(e) => Err(e),
                    };
                    if let Err(e) = done {
                        crate::diag_log::log(
                            "custom_radio",
                            &format!("{resource}: the station picture: {e}"),
                        );
                    }
                }
                americasm_scripting::AudioStreamOp::StationOff => {
                    crate::custom_radio::configure(&resource, None);
                }
                op => {
                    let resources = &rt.resources;
                    crate::script_audio::stream_op(&resource, op, |res, file| {
                        resources.resource_sound_path(res, file)
                    });
                }
            },
        }
    }
}

/// Stops the local player's emote here and for everyone nearby.
fn stop_local_emote(rt: &mut AsiRuntime, local_pid: PlayerId) {
    if rt.world_sync.stop_task_anim(local_pid) {
        return;
    }
    let anim = AnimSync {
        player_id: local_pid,
        dict_hash: 0,
        clip_hash: 0,
        phase: 0.0,
        speed: 0.0,
        flags: 0,
    };
    let _ = rt.transport.send_anim_sync(&anim);
    if local_pid.is_valid() {
        rt.world_sync.queue_anim_sync(anim);
    }
}

/// Sends one chat or slash-command line: a client resource command first, else the server.
/// While a join is still in progress (`NotConnected` during `Connecting`) the line is held in
/// `pending_console_commands` and sent once the player is in the world, instead of dropped.
fn send_chat_line(rt: &mut AsiRuntime, text: &str, may_queue: bool) {
    let trimmed = text.trim();
    // Built-in client command: `/photo` toggles photo mode.
    if trimmed.eq_ignore_ascii_case("/photo") || trimmed.eq_ignore_ascii_case("/photomode") {
        rt.photo_toggle_requested = true;
        return;
    }
    // `/gadget <rod|binoculars|flashlight|off>`: a handheld item in the hand (others see it too).
    let (cmd, rest) = trimmed
        .split_once(char::is_whitespace)
        .unwrap_or((trimmed, ""));
    if cmd.eq_ignore_ascii_case("/streamreset") {
        let endpoint = rt.last_connected_endpoint.clone();
        let result = if !rest.trim().is_empty() {
            "Usage: /streamreset".to_owned()
        } else if endpoint.is_empty() {
            "Connect to a server first.".to_owned()
        } else {
            match rt.stream_consent_store().forget(&endpoint) {
                Ok(true) => "Stream choice cleared for the next join. Restart the game to unload mounted files.".to_owned(),
                Ok(false) => "No saved stream choice for this server.".to_owned(),
                Err(error) => format!("Could not clear the stream choice: {error}"),
            }
        };
        crate::overlay_d3d12::push_console_log(result);
        return;
    }
    if cmd.eq_ignore_ascii_case("/gadget") {
        match crate::overlay_ui::parse_gadget_arg(rest) {
            Some(item) => {
                if item != 0 {
                    rt.granted_weapons.insert(item);
                    rt.owned_weapons_read_at = None;
                }
                rt.pending_local_weapon = Some(item);
            }
            None => crate::overlay_d3d12::push_console_log(
                "USAGE: /gadget rod|binoculars|flashlight|off".to_owned(),
            ),
        }
        return;
    }
    let mut handled_locally = false;
    if let Some(rest) = trimmed.strip_prefix('/') {
        let mut parts = rest.split_whitespace();
        if let Some(cmd) = parts.next() {
            let args: Vec<String> = parts.map(str::to_owned).collect();
            let local_pid = rt.transport.local_player_id().unwrap_or(PlayerId::NONE);
            let (handled, flush) = rt
                .resources
                .dispatch_chat_command(local_pid, cmd, &args, trimmed);
            apply_client_script_flush(rt, flush);
            handled_locally = handled;
        }
    }
    if handled_locally {
        return;
    }
    let result = rt.transport.send_chat(text);
    let not_connected = matches!(result, Err(americasm_proto::TransportError::NotConnected));
    if not_connected && may_queue && rt.transport.status() == ConnectionStatus::Connecting {
        let outcome = rt.pending_console_commands.push(trimmed, Instant::now());
        let queued = outcome != crate::pending_commands::PushOutcome::Refused;
        crate::diag_log::log(
            "chat_queued",
            &format!(
                "queued={queued} len={} cmd={}",
                trimmed.len(),
                trimmed.starts_with('/')
            ),
        );
        crate::overlay_d3d12::push_console_log(if queued {
            format!("QUEUED UNTIL JOINED: {trimmed}")
        } else {
            format!("NOT SENT (TOO LONG TO HOLD WHILE JOINING): {trimmed}")
        });
        return;
    }
    let ok = result.is_ok();
    crate::diag_log::log(
        "chat_send",
        &format!(
            "ok={ok} len={} cmd={}",
            trimmed.len(),
            trimmed.starts_with('/')
        ),
    );
    if not_connected {
        crate::overlay_d3d12::push_console_log(format!("NOT SENT, NOT CONNECTED: {trimmed}"));
    }
}

/// Sends the lines held while joining, oldest first (expired ones are dropped).
fn flush_pending_console_commands(rt: &mut AsiRuntime) {
    let lines = rt.pending_console_commands.drain_ready(Instant::now());
    if lines.is_empty() {
        return;
    }
    crate::diag_log::log("chat_queue_flush", &format!("lines={}", lines.len()));
    for line in lines {
        send_chat_line(rt, &line, false);
    }
}

fn handle_client_events(rt: &mut AsiRuntime, events: Vec<ClientEvent>) {
    for ev in events {
        match ev {
            ClientEvent::Connected {
                local_player_id,
                server_info,
            } => {
                // A teardown still pending from the last session (left or switched from the
                // pause menu, where no in-play tick ran yet) must finish before this session's
                // world sync starts; clearing it here leaked old avatars into the new instance.
                rt.negotiated_lmp3_caps = Lmp3Capabilities::NONE;
                rt.lmp3_negotiated = false;
                rt.pending_reconnect_priority_token = None;
                if rt.session_switch.phase() == crate::session_switch::SwitchPhase::Connecting
                    && let Ok(report) = rt.session_switch.mark_connected(Instant::now())
                {
                    crate::diag_log::log(
                        "session_switch_complete",
                        &format!(
                            "from={} to={} elapsed_ms={} within_sla={} switches={}",
                            report.from_server.as_deref().unwrap_or("none"),
                            report.to_server,
                            report.elapsed_ms,
                            report.within_sla,
                            rt.session_switch.completed_switches(),
                        ),
                    );
                }
                crate::diag_log::set_active_protocol_version(americasm_proto::PROTOCOL_VERSION);
                crate::boot_guard::mark(crate::boot_guard::Stage::Connected);
                rt.connected_at = Some(Instant::now());
                rt.last_connected_server_name = server_info.name.clone();
                rt.stream_answer = None;
                rt.stream_prompt_shown = None;
                rt.stream_prompt_since = None;
                rt.stream_verified_checked = false;
                rt.stream_restart_shown = None;
                rt.entered_world_notified = false;
                rt.join.reset(Instant::now());
                rt.join_ready = false;
                rt.join_last_step = None;
                rt.join_failures_shown.clear();
                rt.creator_auto_swapped = false;
                rt.pending_open_creator = !rt.transport.character_locked();
                // Voice WASAPI hardware is initialized lazily on first PTT press or incoming remote
                // voice packet so LarpCity's Spatial Audio (ISpatialAudioClient) is never disturbed.
                // Load persisted `<data-mp>\keybinds.json` and sync WndProc hotkeys.
                let data_mp_dir = rt.data_mp_dir();
                rt.keybinds.configure_storage_dir(&data_mp_dir);
                crate::overlay_input::sync_bound_vks(&rt.keybinds);
                // F06: load persisted `<data-mp>\player_blocks.json`, bind active server scope,
                // and populate Pause Menu > Settings > Blocked Players.
                init_player_blocks_on_connect(rt, local_player_id);
                crate::overlay_d3d12::configure_ui_storage_dir(&data_mp_dir);
                if let Some(server_addr) = rt.transport.server_addr() {
                    crate::overlay_d3d12::set_active_server_key(Some(&server_addr.to_string()));
                } else if !rt.last_connected_endpoint.is_empty() {
                    crate::overlay_d3d12::set_active_server_key(Some(&rt.last_connected_endpoint));
                }
                // Advertise ONLY client-implemented V3 LMP3 capabilities (`V3_SCOPED_STATE_BAGS |
                // V3_OWNERSHIP_EPOCH | V3_ENTITY_SPAWN_ACK | V3_VEHICLE_TIMESTAMP`) over the
                // encrypted LMP2 channel so unwired bits (`V3_VEHICLE_EXTENDED`) are never burned
                // on shipping V3.0 clients (`R2-P1-1`). Legacy V2 servers ignore this event cleanly.
                let hello_payload = encode_lmp3_hello_payload(client_lmp3_caps());
                let _ = rt
                    .transport
                    .send_net_event(EVENT_LMP3_HELLO, &hello_payload);
                if let Some(server_addr) = rt.transport.server_addr() {
                    let cache_dir = rt
                        .effective_config_path()
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .map_or_else(
                            || PathBuf::from("resource-cache"),
                            |dir| dir.join("resource-cache"),
                        );
                    rt.resources.start_connect_sync(
                        server_addr,
                        cache_dir,
                        server_info.server_profile,
                    );
                }
                crate::overlay_d3d12::notify_loading_stage(LoadingStage::SyncingResources);
                crate::overlay_input::set_window_title_brand(Some(&server_info.name));
                let log_path = rt.diag_log_path();
                let conn_detail = format!(
                    "pid={} server='{}' encrypted={}",
                    local_player_id.raw(),
                    server_info.name,
                    rt.transport.is_encrypted()
                );
                append_diag_log(&log_path, "connected", &conn_detail);
                crate::diag_log::log("handshake_connected", &conn_detail);
                if rt.config.switches.server_controls_time_weather {
                    let env = rt.transport.world_env().clone();
                    rt.world_sync.queue_env_state(env);
                }
            }
            ClientEvent::PlayerLeft { player_id, reason } => {
                rt.world_sync.peer_left(player_id);
                rt.projectile_sync.peer_left(player_id);
                rt.active_speakers.remove(&player_id);
                crate::voice_listen::forget(player_id);
                if let Some(voice) = &mut rt.voice {
                    rt.player_blocks.on_peer_left_with_voice(
                        player_id,
                        reason == "routing_bucket",
                        voice,
                    );
                } else if reason != "routing_bucket" {
                    rt.player_blocks.on_peer_left(player_id);
                }
            }
            ClientEvent::ModelChanged { player_id, .. } => {
                rt.world_sync.interrupt_emote(player_id);
            }
            ClientEvent::Chat {
                sender_id,
                sender_name,
                message,
            } => {
                // F06: respect local personal text blocks (essential system notices are never blocked).
                let origin = americasm_proto::classify_chat_origin(
                    sender_id,
                    "chat",
                    Some(sender_name.as_str()),
                    None,
                );
                if !rt.player_blocks.should_block_text(origin) {
                    crate::overlay_d3d12::push_incoming_chat(format!("{sender_name}: {message}"));
                }
            }
            ClientEvent::NetEvent {
                sender_id,
                name,
                payload,
            } => {
                note_net_event(rt, false, &name, payload.len());
                // A server script event larger than one network event arrives in pieces: put it
                // back together, then handle it like any other event.
                let (name, payload) = if sender_id == PlayerId::SERVER
                    && name == americasm_scripting::event_fragments::EVENT_FRAGMENT
                {
                    let whole = SCRIPT_EVENT_PIECES
                        .lock()
                        .ok()
                        .and_then(|mut r| r.push(&payload, Instant::now()));
                    match whole {
                        Some(whole) => whole,
                        None => continue,
                    }
                } else {
                    (name, payload)
                };
                if sender_id == PlayerId::SERVER && name == EVENT_LMP3_ACK {
                    if let Some(neg) = apply_lmp3_ack(client_lmp3_caps(), &payload) {
                        rt.negotiated_lmp3_caps = neg.active_caps;
                        rt.lmp3_negotiated = true;
                        flush_pending_spawn_acks_if_ready(rt);
                        crate::diag_log::set_active_protocol_version(neg.negotiated_version);
                        crate::diag_log::log(
                            "lmp3_negotiated",
                            &format!(
                                "mode={} version={} caps={}",
                                rt.protocol_mode_label(),
                                neg.negotiated_version,
                                neg.active_caps
                            ),
                        );
                    }
                    continue;
                }
                // A server script's `NotifyPlayer`: shown as it is, no client script involved.
                if sender_id == PlayerId::SERVER && name == americasm_scripting::EVENT_NOTIFY {
                    if let Ok(args) = decode_script_args(&payload)
                        && let Some(notice) = americasm_scripting::HudNotice::from_args(&args)
                    {
                        let n = americasm_scripting::HudNotice::new(
                            &crate::client_resources::sanitize_hud_text(
                                &notice.title,
                                crate::client_resources::MAX_TOAST_TITLE_CHARS,
                            ),
                            &crate::client_resources::sanitize_hud_text(
                                &notice.body,
                                crate::client_resources::MAX_TOAST_TEXT_CHARS,
                            ),
                            notice.kind,
                            notice.duration_ms,
                        );
                        crate::native_notify::show_notice(n);
                    }
                    continue;
                }
                if sender_id == PlayerId::SERVER && name == EVENT_REMOTE_SHOT {
                    if let Some(shot) = RemoteShot::decode(&payload) {
                        rt.world_sync.queue_remote_shot(shot);
                    }
                    continue;
                }
                if sender_id == PlayerId::SERVER && name == EVENT_WEAPON_DROP_SYNC {
                    if let Some(chunk) = WeaponDropSyncChunk::decode(&payload) {
                        rt.weapon_drops.apply_sync(chunk, Instant::now());
                    }
                    continue;
                }
                if sender_id == PlayerId::SERVER && name == EVENT_WEAPON_DROP_SPAWN {
                    if let Some(drop) = WeaponDrop::decode(&payload) {
                        rt.weapon_drops.apply_spawn(drop, Instant::now());
                    }
                    continue;
                }
                if sender_id == PlayerId::SERVER && name == EVENT_WEAPON_DROP_REMOVE {
                    if let Some(rem) = WeaponDropRemove::decode(&payload) {
                        let _ = rt.weapon_drops.apply_remove(rem);
                    }
                    continue;
                }
                if sender_id == PlayerId::SERVER
                    && name == americasm_proto::EVENT_WEAPON_PICKUP_DENIED
                {
                    // The weapon is still on the ground: say why the key press did nothing.
                    if let Some(denied) = americasm_proto::WeaponPickupDenied::decode(&payload)
                        && rt.weapon_drops.get(denied.drop_id).is_some()
                    {
                        crate::overlay_d3d12::push_toast(
                            crate::weapon_drops::pickup_denied_notice(denied.reason).to_owned(),
                        );
                    }
                    continue;
                }
                // F06: server-pushed opaque block roster & persisted block merge chunks.
                if sender_id == PlayerId::SERVER
                    && name == americasm_proto::EVENT_PLAYER_BLOCK_ROSTER
                {
                    let now_unix = player_blocks_unix_secs_now();
                    if let Ok(touched) = rt.player_blocks.apply_roster_payload(&payload, now_unix) {
                        if let Some(voice) = &mut rt.voice {
                            for pid in touched {
                                rt.player_blocks.sync_voice_engine_peer(voice, pid);
                            }
                        }
                        for chunk in rt.player_blocks.take_initial_sync_chunks() {
                            let _ = rt.transport.send_net_event(
                                americasm_proto::EVENT_PLAYER_BLOCK_SYNC,
                                &chunk,
                            );
                        }
                        crate::settings_tabs::pages::set_page(
                            rt.player_blocks.build_settings_page(),
                        );
                        push_player_blocks_nui_state(rt);
                    }
                    continue;
                }
                if sender_id == PlayerId::SERVER
                    && name == americasm_proto::EVENT_PLAYER_BLOCK_SYNC
                {
                    let now_unix = player_blocks_unix_secs_now();
                    if let Ok(touched) = rt
                        .player_blocks
                        .apply_server_sync_payload(&payload, now_unix)
                    {
                        if let Some(voice) = &mut rt.voice {
                            for pid in touched {
                                rt.player_blocks.sync_voice_engine_peer(voice, pid);
                            }
                        }
                        crate::settings_tabs::pages::set_page(
                            rt.player_blocks.build_settings_page(),
                        );
                        push_player_blocks_nui_state(rt);
                    }
                    continue;
                }
                // F08: cache `americasm:rules:prompt` if it arrives before client resources load.
                if sender_id == PlayerId::SERVER && name == "americasm:rules:prompt" {
                    rt.pending_rules_prompt = Some(payload.clone());
                }
                if rt.netdump.is_active() {
                    rt.netdump_tick = rt.netdump_tick.wrapping_add(1);
                    rt.netdump.record(
                        rt.netdump_tick,
                        sender_id.raw(),
                        NetdumpDirection::ServerToClient,
                        0,
                        &payload,
                    );
                }
                if name == crate::projectile_sync::EVENT {
                    if let Some(local) = rt.transport.local_player_id() {
                        rt.projectile_sync.receive(sender_id, local, &payload, Instant::now());
                    }
                    continue;
                }
                if sender_id == PlayerId::SERVER
                    && name == americasm_proto::explosion_sync::EVENT_EXPLOSION
                {
                    if let Ok(report) =
                        americasm_proto::explosion_sync::ExplosionReport::decode(&payload)
                    {
                        rt.projectile_sync.clear_near(report.pos, Instant::now());
                        rt.world_sync.queue_remote_explosion(report);
                    }
                    continue;
                }
                if sender_id == PlayerId::SERVER && name == "combat:give_weapon" {
                    if let Ok(args) = decode_script_args(&payload)
                        && let Some(ScriptValue::Int(hash)) = args.first()
                    {
                        let h = *hash as u32;
                        rt.pending_local_weapon = Some(h);
                        rt.granted_weapons.insert(h);
                        rt.owned_weapons_read_at = None;
                        rt.local_weapon_ammo = match args.get(1) {
                            Some(ScriptValue::Int(ammo)) if *ammo > 0 => i32::try_from(*ammo)
                                .unwrap_or(i32::MAX)
                                .min(LOCAL_WEAPON_MAX_AMMO),
                            _ => LOCAL_WEAPON_DEFAULT_AMMO,
                        };
                        let item = americasm_proto::game_weapons::game_item_for(h);
                        if !americasm_proto::game_weapons::is_handheld_item(item) {
                            rt.weapon_ammo_ledger.insert(item, rt.local_weapon_ammo);
                        }
                    }
                } else if sender_id == PlayerId::SERVER && name == "admin:giveweapon" {
                    // Console `giveweapon` sends `{"weapon_hash":N}` instead of script args.
                    if let Some(hash) = parse_admin_weapon_hash(&payload) {
                        rt.pending_local_weapon = Some(hash);
                        rt.granted_weapons.insert(hash);
                        rt.owned_weapons_read_at = None;
                        rt.local_weapon_ammo = LOCAL_WEAPON_DEFAULT_AMMO;
                        let item = americasm_proto::game_weapons::game_item_for(hash);
                        if !americasm_proto::game_weapons::is_handheld_item(item) {
                            rt.weapon_ammo_ledger
                                .insert(item, LOCAL_WEAPON_DEFAULT_AMMO);
                        }
                    }
                } else if sender_id == PlayerId::SERVER && name == "combat:sync_loadout" {
                    rt.apply_server_loadout_sync(&payload);
                    continue;
                } else if sender_id == PlayerId::SERVER && name == EVENT_RESOURCE_STOPPED {
                    if let Some(res_name) = parse_resource_event_name(&payload) {
                        rt.transport.remove_authenticated_manifest(&res_name);
                        rt.resources.handle_resource_stopped(&res_name);
                    }
                    continue;
                } else if sender_id == PlayerId::SERVER && name == EVENT_RESOURCE_HOT_RELOAD {
                    if let Some(res_name) = parse_resource_event_name(&payload) {
                        let manifests = rt.transport.authenticated_manifests().clone();
                        rt.resources
                            .handle_resource_hot_reload(&res_name, &manifests);
                    }
                    continue;
                } else if sender_id == PlayerId::SERVER && name == "combat:remove_weapon" {
                    rt.apply_inventory_removal(&payload);
                } else if sender_id == PlayerId::SERVER
                    && name == "cta:vehicles:spawned"
                    && let Ok(args) = decode_script_args(&payload)
                    && let Some(pos) = rt
                        .transport
                        .local_player_id()
                        .and_then(|me| own_vehicle_spawn_pos(&args, me))
                {
                    // Our `/veh` car: checked for a roof once it streams in (`place_own_vehicle`).
                    rt.world_sync.expect_own_vehicle(pos, Instant::now());
                } else if sender_id == PlayerId::SERVER
                    && name == "cta:ui:chatMessage"
                    && let Ok(args) = decode_script_args(&payload)
                {
                    let who = match args.first() {
                        Some(ScriptValue::Str(s)) => s.as_str(),
                        _ => "Server",
                    };
                    let body = match args.get(1) {
                        Some(ScriptValue::Str(s)) => s.as_str(),
                        _ => "",
                    };
                    let explicit_sender = match args.get(2) {
                        Some(ScriptValue::Int(v)) => u16::try_from(*v).ok().map(PlayerId),
                        _ => None,
                    };
                    let origin = americasm_proto::classify_chat_origin(
                        sender_id,
                        &name,
                        Some(who),
                        explicit_sender,
                    );
                    if !body.is_empty() && !rt.player_blocks.should_block_text(origin) {
                        crate::overlay_d3d12::push_incoming_chat(format!("[{who}] {body}"));
                    }
                }
                // Handlers may call game natives, which run only on the script tick: an event
                // polled elsewhere waits for the next tick (in arrival order).
                if !crate::native_table::in_script_tick()
                    || !rt.deferred_script_net_events.is_empty()
                {
                    if rt.deferred_script_net_events.len() < MAX_DEFERRED_SCRIPT_NET_EVENTS {
                        rt.deferred_script_net_events
                            .push_back((sender_id, name, payload));
                    }
                    continue;
                }
                let flush = rt
                    .resources
                    .dispatch_server_net_event(sender_id, &name, &payload);
                apply_client_script_flush(rt, flush);
            }
            ClientEvent::Disconnected { reason } => {
                // Capture any graceful `ServerRestarting` notice before teardown so the player
                // transitions cleanly into the Restart Holding Screen instead of an error modal.
                sync_restart_hold_notice(rt, Instant::now());
                let is_graceful_restart = rt.transport.last_server_restarting().is_some();
                crate::overlay_input::set_window_title_brand(None);
                let log_path = rt.diag_log_path();
                append_diag_log(&log_path, "disconnected", &reason);
                crate::diag_log::log("disconnected", &format!("reason={reason}"));
                let was_in_world = rt.entered_world_notified;
                // Possibly on the network poll thread: `end_session_state` makes no engine calls.
                rt.end_session_state();
                crate::overlay_d3d12::set_nui_focus_state(false, false, false);
                crate::overlay_d3d12::notify_character_ready();
                if !is_graceful_restart {
                    let ep = if rt.last_connected_endpoint.is_empty() {
                        rt.config.server.clone()
                    } else {
                        rt.last_connected_endpoint.clone()
                    };
                    let srv_name = if rt.last_connected_server_name.is_empty() {
                        ep.clone()
                    } else {
                        rt.last_connected_server_name.clone()
                    };
                    crate::overlay_d3d12::notify_unexpected_disconnect_with_audio(
                        ep,
                        srv_name,
                        reason,
                        was_in_world,
                    );
                }
            }
            _ => {}
        }
    }
}

/// Flushes `world_sync.pending_spawn_acks` strictly AFTER `EVENT_LMP3_ACK` negotiation completes
/// (`R2-P1-1`). Early-join entities materialized during the 1-RTT handshake window stay buffered
/// until `lmp3_negotiated` becomes `true`, then flush immediately. On legacy 2.0 servers that
/// never emit `EVENT_LMP3_ACK`, drains after 15 s so the queue stays bounded.
fn flush_pending_spawn_acks_if_ready(rt: &mut AsiRuntime) -> usize {
    if rt.lmp3_negotiated {
        if rt
            .negotiated_lmp3_caps
            .contains(Lmp3Capabilities::V3_ENTITY_SPAWN_ACK)
        {
            let spawn_acks = rt.world_sync.take_pending_spawn_acks();
            if !spawn_acks.is_empty() {
                let count = spawn_acks.len();
                let _ = rt.transport.send_entity_spawn_ack(&spawn_acks);
                return count;
            }
        } else {
            let _ = rt.world_sync.take_pending_spawn_acks();
        }
    } else if rt
        .connected_at
        .is_some_and(|t| t.elapsed() >= Duration::from_secs(15))
    {
        // Legacy 2.0 server never answered `EVENT_LMP3_HELLO`: discard buffered ACKs cleanly.
        let _ = rt.world_sync.take_pending_spawn_acks();
    }
    0
}

trait RestartHoldBackend {
    fn enter_hold(
        &mut self,
        server_name: String,
        server_addr: String,
        reason: String,
        countdown: Duration,
        priority_token: Option<crate::restart_hold::ReconnectPriorityToken>,
        now: Instant,
    ) -> bool;

    fn tick(&mut self, now: Instant) -> crate::restart_hold::RestartHoldAction;
}

struct OverlayRestartHold;

impl RestartHoldBackend for OverlayRestartHold {
    fn enter_hold(
        &mut self,
        server_name: String,
        server_addr: String,
        reason: String,
        countdown: Duration,
        priority_token: Option<crate::restart_hold::ReconnectPriorityToken>,
        now: Instant,
    ) -> bool {
        crate::overlay_d3d12::enter_restart_hold(
            server_name,
            server_addr,
            reason,
            countdown,
            priority_token,
            now,
        )
    }

    fn tick(&mut self, now: Instant) -> crate::restart_hold::RestartHoldAction {
        crate::overlay_d3d12::tick_restart_hold(now)
    }
}

/// Inspects `rt.transport.last_server_restarting()` (preserved across disconnect) and enters the
/// graceful Restart Holding Screen while saving the real signed [`ReconnectPriorityToken`] on
/// `rt.pending_reconnect_priority_token` for pre-join `ClientAuth` attachment (`R2-P1-2`).
fn sync_restart_hold_notice(rt: &mut AsiRuntime, now: Instant) {
    sync_restart_hold_notice_with(rt, now, &mut OverlayRestartHold);
}

fn sync_restart_hold_notice_with(
    rt: &mut AsiRuntime,
    now: Instant,
    backend: &mut impl RestartHoldBackend,
) {
    let Some(notice) = rt.transport.last_server_restarting().cloned() else {
        return;
    };
    let key = (notice.priority_token.nonce, notice.reconnect_after_s);
    if rt.last_restart_notice_key == Some(key) {
        return;
    }
    let secs = u32::from(notice.reconnect_after_s);
    let target_ep = if !rt.last_connected_endpoint.is_empty() {
        rt.last_connected_endpoint.clone()
    } else {
        normalize_server_endpoint(&rt.config.server)
    };
    let mut hex = String::with_capacity(128);
    for b in &notice.priority_token.signature {
        let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{b:02x}"));
    }
    let has_valid_tok = !notice.priority_token.identity_id.is_empty() && !target_ep.is_empty();
    if has_valid_tok {
        rt.pending_reconnect_priority_token =
            Some((target_ep.clone(), notice.priority_token.clone()));
    }
    let prio_tok = has_valid_tok.then(|| crate::restart_hold::ReconnectPriorityToken {
        server_addr: target_ep.clone(),
        token_hex: hex,
        expires_at: now + Duration::from_secs(u64::from(secs.max(30)) + 120),
    });
    let server_name = if rt.last_connected_server_name.is_empty() {
        target_ep.clone()
    } else {
        rt.last_connected_server_name.clone()
    };
    if backend.enter_hold(
        server_name,
        target_ep,
        notice.reason,
        Duration::from_secs(u64::from(secs)),
        prio_tok,
        now,
    ) {
        rt.last_restart_notice_key = Some(key);
    }
}

/// Runs restart-hold notice sync AND countdown ticking OUTSIDE the `ConnectionStatus::Connected`
/// gate so a disconnecting/restarting server smoothly counts down and triggers auto-reconnect with
/// the preserved signed [`ReconnectPriorityToken`] (`R2-P1-2`).
fn sync_and_tick_restart_hold(rt: &mut AsiRuntime, now: Instant) -> bool {
    sync_and_tick_restart_hold_with(rt, now, &mut OverlayRestartHold)
}

fn sync_and_tick_restart_hold_with(
    rt: &mut AsiRuntime,
    now: Instant,
    backend: &mut impl RestartHoldBackend,
) -> bool {
    sync_restart_hold_notice_with(rt, now, backend);
    if let crate::restart_hold::RestartHoldAction::TriggerAutoReconnect {
        server_addr,
        priority_token,
    } = backend.tick(now)
    {
        if priority_token.is_none()
            && rt
                .pending_reconnect_priority_token
                .as_ref()
                .is_some_and(|(ep, _)| ep == &normalize_server_endpoint(&server_addr))
        {
            rt.pending_reconnect_priority_token = None;
        }
        let has_proto_token = rt
            .pending_reconnect_priority_token
            .as_ref()
            .is_some_and(|(ep, _)| ep == &normalize_server_endpoint(&server_addr));
        crate::diag_log::log(
            "restart_hold_reconnect",
            &format!("target={server_addr} priority_token={has_proto_token}"),
        );
        let server_name = rt.last_connected_server_name.clone();
        requeue_overlay_command(OverlayCommand::Connect {
            endpoint: server_addr,
            server_name,
        });
        return true;
    }
    false
}

/// Attaches the live WebView2 NUI compositor to the captured game HWND with the isolated
/// `<data-mp>\nui-cache\` profile (automatic HeadlessFallback if the runtime is absent).
fn attach_nui(rt: &mut AsiRuntime) {
    let captured_hwnd = crate::overlay_d3d12::captured_game_hwnd();
    if captured_hwnd != 0
        && let Some(nui_cache_dir) = rt.nui_cache_dir.clone()
    {
        let _ = rt.resources.attach_nui_profile(
            captured_hwnd,
            &nui_cache_dir,
            rt.dll_dir.as_deref(),
        );
        let webview2_ok = matches!(
            rt.resources.nui().backend_mode(),
            NuiBackendMode::WebView2DirectComposition
        );
        crate::overlay_d3d12::sync_proton_fallback_webview2(webview2_ok);
    }
}

/// `WM_APP_ATTACH_NUI` on the game window's thread: attaches the NUI browser while the world
/// loads, so a server loading page shows before the script tick starts. Skipped while another
/// thread holds the runtime; the next request tries again.
pub(crate) fn attach_nui_on_ui_thread() {
    if let Ok(mut rt) = runtime_lock().try_lock()
        && rt.enabled
    {
        attach_nui(&mut rt);
        // No `WM_SIZE` may have reached the browser yet: size it to the window now.
        if let Some((width, height)) =
            crate::overlay_input::client_size(crate::overlay_d3d12::captured_game_hwnd())
        {
            rt.resources.resize_nui(width, height);
            crate::diag_log::log("nui_ui_thread_attach", &format!("size={width}x{height}"));
        }
    }
}

/// Polls `rt.transport` and processes connection/chat/world events. Safe to invoke from either
/// the main script tick hook OR the 50 Hz fallback background transport poll thread (zero host engine
/// entity mutations occur here).
pub(crate) fn poll_transport_and_events(rt: &mut AsiRuntime) {
    crate::boot_guard::apply_deferred_marks();
    let (poll_out, life_events) = rt.transport.poll_with_life_events();
    handle_client_events(rt, poll_out.events);
    // Advance graceful server-restart holding screen OUTSIDE the `Connected`-only gate so the
    // countdown runs after server disconnect and triggers priority-token auto-reconnect (`R2-P1-2`).
    let _ = sync_and_tick_restart_hold(rt, Instant::now());
    // Reflect live handshake Authenticating & Syncing Resources (X/Y) progress on loading screen.
    if rt.transport.status() == ConnectionStatus::Connecting && rt.transport.is_authenticating() {
        crate::overlay_d3d12::notify_loading_stage(LoadingStage::Authenticating);
    }
    // Kick off non-blocking BLAKE3 client Lua resource sync as soon as LMP2 manifests arrive.
    if rt.transport.status() == ConnectionStatus::Connected {
        let theme = LoadingScreenTheme::from_state_bags(rt.transport.state_bags());
        if theme != rt.last_loading_theme {
            rt.last_loading_theme = theme.clone();
            crate::overlay_d3d12::notify_loading_theme(theme);
        }
        // The server advertises its resource HTTP port in a Global bag that can trail the
        // manifests by a moment: start downloads once it is here, or after a short wait (a
        // server without it uses the default port).
        let advertised = rt
            .transport
            .state_bags()
            .get(
                BagTarget::Global,
                crate::client_resources::ASSET_HTTP_PORT_BAG,
            )
            .cloned();
        let waited_for_port = rt
            .connected_at
            .is_none_or(|t| t.elapsed() >= ASSET_PORT_BAG_WAIT);
        if advertised.is_some() || waited_for_port {
            rt.resources.note_advertised_asset_port(advertised.as_ref());
            let manifests = rt.transport.authenticated_manifests().clone();
            rt.resources.sync_from_authenticated_manifests(&manifests);
        }
        let (synced, total) = rt.resources.sync_progress();
        if total > 0 && !rt.entered_world_notified {
            crate::overlay_d3d12::notify_loading_resource_progress(synced, total);
        }
        if total > 0 && synced >= total && !rt.resources.is_syncing() {
            crate::boot_guard::mark(crate::boot_guard::Stage::ResourcesDone);
        }
    } else if rt.last_loading_theme.is_some() {
        rt.last_loading_theme = None;
        crate::overlay_d3d12::notify_loading_theme(None);
    }
    for event in life_events {
        rt.queue_life_event(rt.transport.local_player_id(), event);
    }
    for ev in rt.transport.drain_world_events() {
        match ev {
            WorldSyncEvent::CharacterResult(res) => {
                rt.character_locked = res.locked;
                if res.accepted && res.locked {
                    rt.pending_open_creator = false;
                    rt.pending_body_loadout_sync = true;
                    crate::overlay_d3d12::notify_character_ready();
                    if let Some(app) = res.appearance {
                        let full_name = format!("{} {}", app.first_name, app.last_name)
                            .trim()
                            .to_owned();
                        if !full_name.is_empty() {
                            rt.config.nickname = full_name;
                        }
                        rt.world_sync
                            .set_local_outfit_pref(app.ped_model, app.outfit);
                        if rt.world_ready && app.ped_model != 0 {
                            rt.world_sync.queue_local_model_swap(app.ped_model);
                        }
                    }
                    crate::diag_log::log("character_ready", "locked=true");
                } else if !res.accepted {
                    crate::overlay_d3d12::notify_character_error(res.reason);
                }
            }
            WorldSyncEvent::DoorState(door) => {
                rt.world_sync.queue_door_state(door);
            }
            WorldSyncEvent::AnimSync(anim) => {
                rt.world_sync.queue_anim_sync(anim);
            }
            WorldSyncEvent::WorldEnvState(env) => {
                rt.world_env_at = Some(Instant::now());
                if rt.config.switches.server_controls_time_weather {
                    rt.world_sync.queue_env_state(env);
                }
            }
            _ => {}
        }
    }

    // Keep the loading screen up until the server's resources are downloaded and started, then
    // while Save-Free Boot compiles pipelines and streams Leonida (`world_ready == true`, with a
    // 60 s cap counted from when the resources were in: a cold shader cache took 32 s). On upstream forks without Save-Free Boot
    // (`boot_machine.is_none()`), release 800 ms after the resources so manual title prompts work.
    // Without the overlay nothing is drawn, so the old timing applies.
    let loading_release_cap = if rt.boot_machine.is_some() {
        Duration::from_secs(60)
    } else {
        Duration::from_millis(800)
    };
    if rt.transport.status() == ConnectionStatus::Connected && !rt.entered_world_notified {
        let overlay_presenting = crate::overlay_d3d12::has_rendered_overlay_frame();
        let overlay_unrendered_bypass = crate::overlay_d3d12::is_overlay_active()
            && !overlay_presenting
            && rt.last_script_tick.is_some()
            && rt
                .connected_at
                .is_some_and(|t| t.elapsed() >= OVERLAY_PRESENT_BYPASS_AFTER);
        rt.join_ready = if crate::overlay_d3d12::is_overlay_active() && !overlay_unrendered_bypass {
            update_join_progress(rt, loading_release_cap)
        } else {
            let ready = rt.world_ready
                || rt
                    .connected_at
                    .is_some_and(|t| t.elapsed() >= loading_release_cap);
            log_join_without_overlay(rt, ready);
            ready
        };
    }
    if rt.transport.status() == ConnectionStatus::Connected {
        // Downloads end long before the game's script thread starts: take the batch now so a
        // server loading page covers the world and the spawn.
        apply_server_nui_limit(rt);
        rt.resources.receive_sync_batch();
        if rt.resources.loading_screen_waits_for_nui() {
            crate::overlay_input::request_nui_attach_on_ui_thread();
        }
        let stage = loading_screen_stage(rt);
        let now = Instant::now();
        let in_world = loading_page_may_close(
            rt.entered_world_notified,
            rt.player_ready_sent,
            own_spawn_guard(rt).held,
            rt.world_ready_at.map(|t| now.saturating_duration_since(t)),
        );
        rt.resources.tick_loading_screen(stage, in_world, now);
    }
    // Entering the world needs the game thread: remote peds, vehicles and the local player are
    // all driven from the script tick. Distinguish Vodka/AMD cold shader compilation before title
    // attach (`AwaitingTitleAttach`) and before `scrThread::CreateThread` fires (PR #45) from a
    // genuinely failed hook (`HookFailed`) so cold pipeline builds never trigger false errors (#39).
    if rt.scripts_seen_at.is_none() && SCRIPT_THREAD_SEEN.load(Ordering::Relaxed) {
        rt.scripts_seen_at = Some(Instant::now());
        crate::diag_log::log(
            "script_engine",
            &format!(
                "first script thread {} s after the connect",
                rt.connected_at.map_or(0, |t| t.elapsed().as_secs())
            ),
        );
    }
    let tick_source = if rt.tick_hook.is_some() || rt.host_tick_registered {
        FirstTickSource::HookInstalled
    } else if rt.title.is_none() {
        FirstTickSource::AwaitingTitleAttach
    } else {
        FirstTickSource::HookFailed
    };
    if rt.transport.status() == ConnectionStatus::Connected
        && !rt.entered_world_notified
        && rt.last_script_tick.is_none()
        && let Some(connected_at) = rt.connected_at
    {
        if tick_source == FirstTickSource::AwaitingTitleAttach && !rt.awaiting_title_logged {
            rt.awaiting_title_logged = true;
            crate::diag_log::log(
                "awaiting_title_attach",
                "connected while game shaders/pipelines are still loading; waiting for title attach",
            );
        }
        let since_connected = connected_at.elapsed();
        let since_attached = rt
            .attached_at
            .map(|att| att.max(connected_at).elapsed());
        let since_scripts = rt.scripts_seen_at.map(|t| t.elapsed());
        let thread_hooked = SCRIPT_THREAD_HOOKED.load(Ordering::Relaxed);
        let outcome = evaluate_first_tick_wait(
            tick_source,
            since_connected,
            since_attached,
            since_scripts,
            thread_hooked,
        );
        let still_building = no_scripts_yet(tick_source, since_scripts, thread_hooked)
            && game_cpu_busy()
            && since_connected < GRAPHICS_CACHE_BUILD_CAP;
        match hold_while_building(outcome, still_building) {
            FirstTickWaitOutcome::KeepWaiting => {}
            FirstTickWaitOutcome::GameStillLoading => {
                if !rt.waiting_for_scripts_logged {
                    rt.waiting_for_scripts_logged = true;
                    crate::diag_log::log(
                        "no_game_tick",
                        "the game has not started its scripts yet (a first start can spend many minutes \
                         building shader pipelines); still waiting",
                    );
                }
            }
            FirstTickWaitOutcome::GiveUp(reason_str) => {
                let reason = reason_str.to_owned();
                crate::diag_log::log("no_game_tick", &reason);
                rt.transport.disconnect("client has no game tick");
                rt.end_session_state();
                rt.last_error = Some(reason.clone());
                let ep = rt.last_connected_endpoint.clone();
                crate::overlay_d3d12::notify_unexpected_disconnect_with_audio(
                    ep.clone(),
                    ep,
                    reason,
                    false,
                );
                return;
            }
        }
    }
    if rt.transport.status() == ConnectionStatus::Connected
        && !rt.entered_world_notified
        && rt.join_ready
        && rt.last_script_tick.is_some()
    {
        rt.entered_world_notified = true;
        // V04 / SND-02: Unmute process audio unconditionally on world entry even if the D3D12
        // overlay has not presented yet (avoid latching entered_world_notified while skipping unmute).
        crate::process_audio::set_muted(false);
        if crate::overlay_d3d12::is_overlay_active() {
            crate::overlay_d3d12::notify_loading_stage(LoadingStage::EnteringWorld);
            crate::overlay_d3d12::notify_entered_world();
            let sum = rt.transport.summary();
            let peers = rt
                .transport
                .remote_players()
                .iter()
                .map(|(&pid, rp)| (pid.raw(), rp.nickname.clone()))
                .collect();
            crate::overlay_d3d12::update_hud_snapshot(InWorldHudSnapshot {
                connection_status: sum.status.as_str().to_owned(),
                server_name: sum.server_name,
                local_player_id: sum.local_player_id.map_or(0, |p| p.raw()),
                identity_id: rt
                    .transport
                    .identity_id()
                    .map_or_else(String::new, |id| id.as_str().to_owned()),
                encrypted: rt.transport.is_encrypted(),
                player_count: sum.player_count,
                max_players: sum.max_players,
                rtt_ms: sum.rtt_ms,
                packet_loss_pct: rt.transport.packet_loss_pct(),
                server_tick_hz: rt.transport.server_tick_hz(),
                active_remote_peds: rt.world_sync.active_ped_count() as u32,
                active_remote_vehicles: rt.world_sync.active_vehicle_count() as u32,
                active_remote_props: rt.resources.active_world_markers().len() as u32,
                fps: crate::overlay_d3d12::current_fps(),
                local_nickname: rt.config.nickname.clone(),
                map_self_hover: false,
                cash: None,
                bank: None,
                voice_enabled: rt.enable_voice,
                voice_ptt: rt.voice_ptt,
                voice_range: rt.voice_range,
                peers,
                ..InWorldHudSnapshot::default()
            });
        } else {
            // Not drawing, but its state still holds the loading screen, which captures the
            // keyboard and mouse: left there, the player stands in the world unable to move
            // (only larp's camera turns).
            crate::overlay_d3d12::notify_entered_world();
        }
        crate::diag_log::log(
            "overlay_entered_world",
            &format!("world_ready={}", rt.world_ready),
        );
        if rt.world_ready {
            crate::boot_guard::mark(crate::boot_guard::Stage::InWorld);
        }
        flush_pending_console_commands(rt);
    }
}

/// Where the join is, for the server's loading page.
fn loading_screen_stage(rt: &AsiRuntime) -> crate::loadscreen::Stage {
    use crate::join_gate::JoinStep;
    use crate::loadscreen::Stage;
    match rt.join_last_step {
        Some(JoinStep::LoadingWorld) => Stage::World,
        Some(JoinStep::Enter) => Stage::Spawn,
        _ => Stage::Resources(
            crate::client_resources::live_sync_progress()
                .filter(|p| p.bytes_total > 0)
                .map(|p| p.bytes_done as f32 / p.bytes_total as f32),
        ),
    }
}

/// The join's steps in the log when the overlay is not drawing (it never started, or the GPU
/// stopped it): the loading screen is not shown then, and without these lines a join that hangs
/// in the world leaves no trace of how far it got. Logged once per step, like
/// [`update_join_progress`] does.
fn log_join_without_overlay(rt: &mut AsiRuntime, ready: bool) {
    use crate::join_gate::JoinStep;
    let step = if ready {
        JoinStep::Enter
    } else if rt.resources.is_syncing() {
        JoinStep::Downloading
    } else {
        JoinStep::LoadingWorld
    };
    if rt.join_last_step == Some(step) {
        return;
    }
    rt.join_last_step = Some(step);
    let (_, total) = rt.resources.sync_progress();
    let since_ms = rt.connected_at.map_or(0, |t| t.elapsed().as_millis());
    crate::diag_log::log(
        "join_step",
        &format!(
            "{step:?} overlay=false total={total} world_ready={} connected_ms={since_ms}",
            rt.world_ready
        ),
    );
}

/// Feeds this tick's resource and world state to the join gate, shows the loading screen what is
/// happening (download counters, the failure panel, "Loading the world"), and returns whether the
/// player may enter now.
fn update_join_progress(rt: &mut AsiRuntime, world_cap: Duration) -> bool {
    use crate::join_gate::{JoinInputs, JoinStep, LoadingDownload};
    let now = Instant::now();
    let syncing = rt.resources.is_syncing();
    let (_, total) = rt.resources.sync_progress();
    let not_running = rt.resources.failed_resources();
    let live = if syncing {
        crate::client_resources::live_sync_progress()
    } else {
        None
    };
    if let Some(p) = &live {
        rt.join
            .meter
            .observe(now, p.net_bytes, p.bytes_done, p.files_done);
    }
    // Every byte in (only local checks left) or the batch finished: nothing more comes from the
    // server, so a still meter is not a stall.
    let downloaded = syncing
        && (rt.resources.sync_downloaded()
            || live
                .as_ref()
                .is_some_and(|p| p.bytes_total > 0 && p.bytes_done >= p.bytes_total));
    let inputs = JoinInputs {
        resources_total: total,
        files_total: rt.resources.manifest_file_count(),
        resources_loaded: total.saturating_sub(not_running.len()),
        syncing,
        downloaded,
        world_ready: rt.world_ready,
        world_cap,
    };
    let step = rt.join.step(now, &inputs);

    let failures = if step != JoinStep::ResourcesFailed {
        Vec::new()
    } else if syncing {
        let why = format!(
            "no data from the server for {} s",
            rt.join.meter.stalled_for(now).as_secs()
        );
        not_running
            .into_iter()
            .map(|(name, _)| (name, why.clone()))
            .collect()
    } else {
        not_running
    };
    if failures != rt.join_failures_shown {
        if !failures.is_empty() {
            let list: Vec<String> = failures
                .iter()
                .map(|(name, why)| format!("{name}: {why}"))
                .collect();
            crate::diag_log::log("join_resources_failed", &list.join("; "));
        }
        crate::overlay_d3d12::notify_loading_failures(failures.clone());
        rt.join_failures_shown = failures;
    }

    // Another server's own game files are still mounted: this server needs a game restart.
    let restart = crate::stream_consent::restart_needed_for(
        rt.stream_mounted_from.as_ref(),
        &rt.last_connected_endpoint,
    )
    .map(str::to_owned);
    if restart != rt.stream_restart_shown {
        if let Some(other) = &restart {
            crate::diag_log::log(
                "stream_restart_needed",
                &format!("server={} still loaded from={other}", rt.last_connected_endpoint),
            );
        }
        crate::overlay_d3d12::notify_stream_restart(restart.clone());
        rt.stream_restart_shown = restart.clone();
    }

    // A server that sends its own game files waits for the player's answer before the world.
    let mut asking = if step == JoinStep::ResourceList || restart.is_some() {
        None
    } else {
        let prompt = rt.resources.stream_prompt();
        (prompt.files > 0 && rt.stream_answer_for_session().is_none()).then_some(prompt)
    };
    // A player who never answers (missed the box, no cursor) would wait forever at 94% (#189):
    // after a while the join goes on without the files, for this join only (nothing is saved).
    rt.stream_prompt_since = asking.as_ref().map(|_| rt.stream_prompt_since.unwrap_or(now));
    if stream_consent_timed_out(rt.stream_prompt_since, now) {
        rt.stream_answer = Some(crate::stream_consent::Choice::Skip);
        rt.stream_prompt_since = None;
        asking = None;
        crate::diag_log::log(
            "stream_consent_timeout",
            &format!(
                "server={} no answer; joining without its game files",
                rt.last_connected_endpoint
            ),
        );
        crate::overlay_d3d12::push_toast(
            "Joined without this server's own game files. You will be asked again next time."
                .into(),
        );
    }
    if asking != rt.stream_prompt_shown {
        if let Some(p) = &asking {
            crate::diag_log::log(
                "stream_consent_asked",
                &format!("files={} bytes={}", p.files, p.bytes),
            );
        }
        crate::overlay_d3d12::notify_stream_consent(asking.clone());
        rt.stream_prompt_shown = asking.clone();
    }

    if rt.join_last_step != Some(step) {
        match step {
            JoinStep::ResourceList | JoinStep::Downloading | JoinStep::ResourcesFailed => {
                crate::overlay_d3d12::notify_loading_stage(LoadingStage::SyncingResources);
            }
            JoinStep::LoadingWorld => {
                crate::overlay_d3d12::notify_loading_stage(LoadingStage::LoadingWorld);
            }
            JoinStep::Enter => {}
        }
        crate::diag_log::log(
            "join_step",
            &format!("{step:?} total={total} syncing={syncing} downloaded={downloaded}"),
        );
        rt.join_last_step = Some(step);
    }
    if matches!(step, JoinStep::Downloading | JoinStep::ResourcesFailed) {
        let bytes_per_sec = rt.join.meter.bytes_per_sec();
        let stalled_secs = rt.join.meter.stalled_for(now).as_secs();
        crate::overlay_d3d12::notify_loading_download(live.map(|p| LoadingDownload {
            files_done: p.files_done,
            files_total: p.files_total,
            bytes_done: p.bytes_done,
            bytes_total: p.bytes_total,
            current: p.current,
            current_bytes: p.current_bytes,
            bytes_per_sec,
            stalled_secs,
        }));
    }
    step == JoinStep::Enter && asking.is_none() && restart.is_none()
}

/// Hands the session's native blips to the next script tick, which removes them from the
/// engine. Disconnects run on the overlay, network-poll or caller thread, where calling into the
/// blip pool could race the game's own use of it.
fn release_native_blips_on_game_thread(rt: &mut AsiRuntime) {
    rt.script_blip_sync.clear();
    if rt.title.is_none() {
        rt.script_to_native_blips.clear();
        mp_blip_allowlist_clear();
        return;
    }
    rt.native_blips_to_release
        .extend(rt.script_to_native_blips.drain().map(|(_, native)| native));
}

/// Script-tick side of [`release_native_blips_on_game_thread`]. Runs paused or not, so blips
/// do not linger on the pause map while the player picks another server.
fn release_pending_native_blips(rt: &mut AsiRuntime, title: &DiscoveredTitle) {
    if rt.native_blips_to_release.is_empty() {
        return;
    }
    for native_handle in std::mem::take(&mut rt.native_blips_to_release) {
        mp_blip_allowlist_remove(native_handle);
        // SAFETY: called from the main script tick with the attached `title`.
        let _ =
            unsafe { engine_remove_native_blip(title.base, &title.world_3d_sync, native_handle) };
    }
    if rt.script_to_native_blips.is_empty() {
        mp_blip_allowlist_clear();
    }
}

/// Most server script events held for the next script tick (a long pause drops the rest).
const MAX_DEFERRED_SCRIPT_NET_EVENTS: usize = 4096;

/// Runs the server script events held since the last active script tick, in arrival order.
fn drain_deferred_script_net_events(rt: &mut AsiRuntime) {
    while let Some((sender_id, name, payload)) = rt.deferred_script_net_events.pop_front() {
        let flush = rt
            .resources
            .dispatch_server_net_event(sender_id, &name, &payload);
        apply_client_script_flush(rt, flush);
    }
}

fn run_script_tick_inner(paused: bool) {
    if DETACHING.load(Ordering::Relaxed) {
        return;
    }

    tick_mark(line!());
    // Cached `VirtualQuery` answers live at most one tick (see `bump_page_cache_epoch`).
    crate::discovery::bump_page_cache_epoch();
    drain_overlay_commands(true);
    tick_mark(line!());

    let Ok(mut rt) = runtime_lock().try_lock() else {
        return;
    };
    rt.last_script_tick = Some(Instant::now());
    let Some(title) = rt.title else {
        return;
    };
    release_pending_native_blips(&mut rt, &title);
    tick_mark(line!());

    if !paused {
        drain_deferred_script_net_events(&mut rt);
    }
    tick_mark(line!());
    poll_transport_and_events(&mut rt);
    if !paused {
        crate::script_cameras::tick(rt.transport.state_bags());
        drain_deferred_script_net_events(&mut rt);
    }
    tick_mark(line!());
    // A disconnect seen by this poll is released on this same game-thread tick.
    release_pending_native_blips(&mut rt, &title);
    sync_voice_channel_from_bags(&mut rt);
    drain_player_block_settings_changes(&mut rt);

    let now = Instant::now();
    rt.frame_times.tick(now);

    tick_mark(line!());
    // Advance the Save-Free Native RAGE9 Boot state machine on the main script tick thread
    // BEFORE `if paused { return; }` so it can stream collision, spawn/unfreeze `LOCAL_PLAYER`,
    // dismiss `CLoadingScreens`, fade in layers 0 & 2, and clear stuck pause flags on an empty `data-mp\`.
    let pending_spawn_pos = rt.pending_respawn.as_ref().map(|r| r.pos);
    if let Some(ref mut bm) = rt.boot_machine {
        let mut ops = EngineBootOps::new(&title);
        if !bm.is_ready() {
            if let Some(pos) = pending_spawn_pos {
                bm.set_spawn_pos(pos);
            }
            let _ = bm.step(&mut ops, now);
        } else {
            // InitSession can finish or restart after Ready. Use the same gate as initial boot.
            let _ = bm.poll_world_streaming(&mut ops, now);
        }
    }

    tick_mark(line!());
    // Which pause screens are up, for the mouse on the pause map and menu.
    crate::pad_input::sync_from_tick(title.base, title.base + title.resolved.g_blip_pool);
    tick_mark(line!());
    // What the trimmed pause menu hid, once per menu build.
    if crate::pause_trim::installed() {
        crate::pause_trim::tick(crate::pause_ui::pause_menu_visible(title.base));
    }

    tick_mark(line!());
    // Never read/mutate live host engine entities while paused or on loading screens (`cl != 0`).
    if paused {
        crate::overlay_d3d12::set_game_paused(true);
        // P2-4 (#63): Keep F07 Streamer Mode NUI/DUI privacy hiding and WebView2 audio mute live
        // even when toggled while the Pause Menu / Map / Settings screen is open.
        rt.resources.sync_streamer_nui_visibility();
        crate::pause_ui::sync_pause_logo_slot(
            rt.world_ready && crate::pause_ui::pause_first_screen_open(title.base),
        );
        crate::script_controls::publish_blocks(
            &americasm_script_lua::controls::BlockMasks::default(),
        );
        crate::pause_ui::sweep_from_tick();
        rt.frame_times.break_interval();
        return;
    }

    tick_mark(line!());
    // Safely read LOCAL_PLAYER (untagged) and verify `in_play` (not on loading/frontend/pause UI
    // + present in `PED_POOL`). When Save-Free Boot has reached `Ready`, enter `world_ready`
    // immediately; otherwise wait `WORLD_READY_SETTLE` (5 s) as safe fallback.
    let frontend_or_paused = is_frontend_or_paused(title.base, &title.extended_sync);
    tick_mark(line!());
    // The overlay also steps aside while the pause menu, map or settings are open: in MP the
    // game keeps running under them, so its own pause flags stay off.
    let pause_menu_visible = crate::pause_ui::pause_menu_visible(title.base);
    let pause_first_open = crate::pause_ui::pause_first_screen_open(title.base);
    crate::overlay_d3d12::set_game_paused(frontend_or_paused || pause_menu_visible);
    crate::pause_ui::sync_pause_logo_slot(rt.world_ready && pause_first_open);
    if pause_menu_visible {
        crate::pause_ui::sweep_from_tick();
    }
    let mut local_ped = read_u64_safe(title.base + title.resolved.local_player)
        .map(untag_ptr)
        .unwrap_or(0);
    let ped_pool_global = title.base + title.resolved.ped_pool;
    let savefree_ready = rt
        .boot_machine
        .as_ref()
        .is_some_and(SaveFreeBootMachine::is_ready);
    let streaming_enabled = rt
        .boot_machine
        .as_ref()
        .is_some_and(|bm| bm.first_stream_enabled_at().is_some());
    // Issue #35 recovery: if Save-Free Boot reached `Ready` after world streaming enabled, but
    // `EnsureLocalPlayer` got `local_ped == 0` on a single cold AMD frame (leaving the player in
    // a stationary camera with no character), retry creating the local player on a bounded backoff.
    let mut missing_since = rt.missing_local_ped_since;
    let mut next_retry = rt.local_ped_retry_at;
    let mut ped_retries = rt.local_ped_retries;
    let retry_local_ped = should_retry_missing_local_ped(
        savefree_ready,
        streaming_enabled,
        frontend_or_paused,
        local_ped,
        &mut missing_since,
        &mut next_retry,
        &mut ped_retries,
        now,
    );
    rt.missing_local_ped_since = missing_since;
    rt.local_ped_retry_at = next_retry;
    rt.local_ped_retries = ped_retries;
    if retry_local_ped {
        let spawn_pos = rt
            .pending_respawn
            .as_ref()
            .map(|r| r.pos)
            .or_else(|| rt.boot_machine.as_ref().map(SaveFreeBootMachine::spawn_pos))
            .unwrap_or(DEFAULT_SAVEFREE_SPAWN_POS);
        let ped_model = rt
            .pending_respawn
            .as_ref()
            .map(|r| r.ped_model)
            .filter(|&m| m != 0)
            .unwrap_or(rt.config.ped_model);
        let mut ops = EngineBootOps::new(&title);
        use crate::boot_spawn::BootEngineOps as _;
        let created = ops.create_local_player(spawn_pos, ped_model);
        let unfrozen = if created != 0 {
            let u = ops.unfreeze_physics(created);
            let _ = ops.clear_focus();
            u
        } else {
            false
        };
        crate::diag_log::log(
            "local_ped_stall_recovery",
            &format!(
                "attempt={} pos=[{:.1},{:.1},{:.1}] model=0x{:x} created=0x{:x} unfrozen={unfrozen}",
                rt.local_ped_retries, spawn_pos[0], spawn_pos[1], spawn_pos[2], ped_model, created
            ),
        );
        local_ped = read_u64_safe(title.base + title.resolved.local_player)
            .map(untag_ptr)
            .unwrap_or(created);
    }
    let in_play = !frontend_or_paused
        && local_ped != 0
        && compute_local_ped_slot(ped_pool_global, local_ped).is_some();
    LOCAL_PED_FOR_FIRE.store(if in_play { local_ped } else { 0 }, Ordering::Relaxed);
    crate::story_guard::set_local_player_slot(title.base + title.resolved.local_player);
    crate::story_guard::set_local_ped(if rt.world_ready && in_play { local_ped } else { 0 });
    if rt.world_ready
        && in_play
        && crate::story_guard::local_ref_needed(local_ped)
        // SAFETY: client tick on the game's script thread, with the live local ped.
        && let Some(guid) = unsafe {
            crate::world_sync::entity_ptr_to_native_guid(
                title.base,
                &title.combat_veh_sync,
                local_ped,
            )
        }
    {
        crate::story_guard::set_local_ref(local_ped, guid.0);
    }
    if !rt.world_ready {
        let occ = if in_play {
            ped_pool_occupied_count(ped_pool_global)
        } else {
            0
        };
        let ready_now = if savefree_ready {
            in_play
        } else if in_play && occ >= WORLD_READY_MIN_PEDS {
            let since = *rt.world_ready_since.get_or_insert(now);
            now.saturating_duration_since(since) >= WORLD_READY_SETTLE
        } else {
            rt.world_ready_since = None;
            false
        };
        if ready_now {
            rt.world_ready = true;
            rt.pending_body_loadout_sync = true;
            if rt.transport.status() == ConnectionStatus::Connected {
                crate::boot_guard::mark(crate::boot_guard::Stage::InWorld);
            }
            let _ = rt.world_ready_since.get_or_insert(now);
            rt.world_ready_at = Some(now);
            crate::diag_log::log(
                "world_ready",
                &format!(
                    "local_ped_active=true occupied_peds={occ} savefree_ready={savefree_ready} ui_flags={} pos={:?} spawn={:?}",
                    title.extended_sync.ui_frontend_active.is_some(),
                    crate::world_sync::read_entity_pos(local_ped),
                    rt.boot_machine.as_ref().map(SaveFreeBootMachine::spawn_pos)
                ),
            );
            // The story script makes its own character where its story starts, tens of metres
            // from the server's spawn and at times under the ground. The player arrives on the
            // spawn all the same.
            rt.move_keeper.reset();
            rt.seat_keeper.reset();
            if savefree_ready
                && crate::boot_spawn::story_script_wanted()
                && let Some(spawn) = rt.boot_machine.as_ref().map(SaveFreeBootMachine::spawn_pos)
                && let Some(ped) = crate::world_sync::read_entity_pos(local_ped)
                && spawn_guard_spot(ped, spawn).is_none()
            {
                // SAFETY: main script tick thread with a valid `title` and the live local ped.
                let ok = unsafe {
                    StandaloneWorldSync::teleport_local_ped(title, local_ped, spawn, f32::NAN)
                };
                crate::diag_log::log(
                    "spawn_put_back",
                    &format!(
                        "ok={ok} from=[{:.1},{:.1},{:.1}] to=[{:.1},{:.1},{:.1}]",
                        ped[0], ped[1], ped[2], spawn[0], spawn[1], spawn[2]
                    ),
                );
            }
            // The boot gives up waiting for collision after a few seconds; watch the spawn spot
            // so a fall through ground that was not streamed in yet puts the player back.
            if savefree_ready
                && rt.landing_guard.is_none()
                && let Some(spawn) = rt.boot_machine.as_ref().map(SaveFreeBootMachine::spawn_pos)
                && let Some(ped) = crate::world_sync::read_entity_pos(local_ped)
                && let Some(pos) = spawn_guard_spot(ped, spawn)
            {
                let heading = crate::world_sync::read_entity_heading(local_ped).unwrap_or(0.0);
                // SAFETY: main script tick thread with a valid `title`.
                let _ = unsafe { StandaloneWorldSync::engine_request_collision_at(title, pos) };
                rt.landing_guard = Some(crate::world_sync::LandingGuard::holding(
                    pos,
                    heading,
                    now,
                    crate::world_sync::SPAWN_LANDING_HOLD,
                ));
                crate::diag_log::log(
                    "spawn_landing_guard",
                    &format!("spot=[{:.1},{:.1},{:.1}]", pos[0], pos[1], pos[2]),
                );
            }
            BLOCK_STORY_SCRIPTS.store(rt.config.switches.disable_story_missions, Ordering::Relaxed);
            crate::pause_ui::sync_switches(true, &rt.config.switches);
            crate::story_purge::sync_switches(true, &rt.config.switches);
        }
    } else if rt
        .world_ready_since
        .is_some_and(|since| now.saturating_duration_since(since) >= Duration::from_secs(20))
    {
        crate::story_purge::enable_anim_scene_purge();
    }
    if rt.world_ready && in_play {
        // SAFETY: main thread, inside the script tick; off unless AMERICASM_HUD_SCRIPT is set.
        unsafe { crate::hud_script_probe::tick(title.base, &title.combat_veh_sync, now) };
    }

    tick_mark(line!());
    // Custom content: mount each resource's stream folder and register its files with the
    // engine streamer, here on the main thread once the engine's own content is mounted.
    if rt.world_ready {
        process_engine_stream(&mut rt, &title);
    }
    tick_mark(line!());
    // No idle cinematic zoom: it cut to a blurred close-up after about 75 s without input, in the
    // Creator and in the world. Zero the gameplay camera's no-input timer every frame.
    if rt.world_ready
        && let Some(rva) = title.combat_veh_sync.g_gameplay_camera_director
        && let Some(dir) = read_u64_safe(title.base + rva).map(|p| p as usize)
        && dir != 0
        && is_writable_range(dir + GAMEPLAY_DIR_IDLE_MS_OFF, 4)
    {
        // SAFETY: the live camera director; the u32 was checked writable just above.
        unsafe { ((dir + GAMEPLAY_DIR_IDLE_MS_OFF) as *mut u32).write_unaligned(0) };
    }
    tick_mark(line!());
    // The server's story switches (`server.toml` `[story]`) win over the local config, so every
    // player on a server runs the same rules.
    let story_bits = match rt.transport.state_bags().get(
        americasm_proto::state_bag::BagTarget::Global,
        americasm_proto::STORY_SWITCHES_BAG_KEY,
    ) {
        Some(americasm_proto::state_bag::BagValue::Str(s)) => Some(s.clone()),
        _ => None,
    };
    if story_bits != rt.story_bits_applied {
        let mut switches = rt.local_switches;
        if let Some(bits) = &story_bits {
            switches.apply_bits(bits);
        }
        rt.config.switches = switches;
        crate::diag_log::log("story_switches", story_bits.as_deref().unwrap_or("local"));
        rt.story_bits_applied = story_bits;
        if rt.world_ready {
            BLOCK_STORY_SCRIPTS.store(switches.disable_story_missions, Ordering::Relaxed);
            crate::pause_ui::sync_switches(true, &switches);
            crate::story_purge::sync_switches(true, &switches);
        }
    }
    tick_mark(line!());
    // The server's `[characters]` rules for the Creator's character list.
    if crate::overlay_d3d12::is_creator_open()
        && let Some(americasm_proto::state_bag::BagValue::Str(rules)) =
            rt.transport.state_bags().get(
                americasm_proto::state_bag::BagTarget::Global,
                americasm_proto::ped_catalog::CHARACTER_RULES_BAG_KEY,
            )
    {
        let (game, locked) = americasm_proto::ped_catalog::decode_character_rules(rules);
        crate::overlay_d3d12::set_creator_character_rules(game, locked);
    }
    tick_mark(line!());
    // Server-owner police switches: scanner chatter (police_chatter, off by default) and the
    // wanted level (nable_wanted_police). Without them the singleplayer police arrest players.
    if rt.world_ready && in_play {
        let bag = |key: &str| match rt
            .transport
            .state_bags()
            .get(americasm_proto::state_bag::BagTarget::Global, key)
        {
            Some(americasm_proto::state_bag::BagValue::Str(s)) => Some(s.clone()),
            Some(americasm_proto::state_bag::BagValue::Bool(b)) => Some(b.to_string()),
            _ => None,
        };
        let chatter_on = crate::police_quiet::convar_on(bag("__convar:police_chatter").as_deref());
        let wanted_on =
            crate::police_quiet::convar_on(bag("__convar:world_enable_wanted_police").as_deref());
        let minimap_dynamic =
            crate::police_quiet::convar_on(bag("__convar:minimap_dynamic").as_deref());
        let hide_story_hud = rt.config.switches.disable_sp_story_hud;
        let calls = rt.police_quiet.step(chatter_on, wanted_on, now);
        if calls != crate::police_quiet::PoliceCalls::default() {
            unsafe {
                crate::police_quiet::apply(title.base, &title.combat_veh_sync, local_ped, calls)
            };
        }
        // Minimap always on (the game's "dynamic" setting keeps it hidden on foot in MP), unless
        // the server owner keeps the game's own choice with `minimap_dynamic`.
        if !minimap_dynamic
            && rt.minimap_force.due(now)
            && let Some(old) =
                unsafe { crate::minimap::force_on(title.base, &title.combat_veh_sync) }
        {
            crate::diag_log::log("minimap_forced_on", &format!("old_setting={old}"));
        }
        // The weapon wheel's reveal shows the story wallet and stat bars: keep those parts hidden.
        if hide_story_hud && rt.hud_parts_hide.due(now) {
            let mask = crate::hud_parts::mask();
            let wrote =
                unsafe { crate::hud_parts::apply(title.base, &title.combat_veh_sync, mask) };
            if wrote > 0 {
                crate::diag_log::log(
                    "hud_parts_hidden",
                    &format!("mask={mask:#018x} wrote={wrote}"),
                );
            }
            if let Some((id, def, rules)) =
                unsafe { crate::hud_parts::apply_force_show(title.base, &title.combat_veh_sync) }
            {
                crate::diag_log::log(
                    "hud_part_forced",
                    &format!("part={id} own_default={def} own_rules={rules}"),
                );
            }
        }
        // Mouse sensitivity follows the game's own Look/Aim Sensitivity sliders.
        if let Some(s) = unsafe { crate::mouse_sens::tick(title.base, &title.combat_veh_sync) } {
            let m = crate::mouse_sens::multipliers();
            crate::diag_log::log(
                "mouse_sens",
                &format!("sliders={s:?} look={:?} aim={:?}", m.look, m.aim),
            );
        }
    }

    tick_mark(line!());
    // A ped fresh from a model swap that starts at its dead line reads as dead: give it the
    // player's health (a downed player's held-down health) before anything reads its state.
    if let Some(until) = rt.local_swap_health_until {
        if now >= until {
            rt.local_swap_health_until = None;
        } else if in_play
            && unsafe { engine_is_ped_dead_or_fatal(title.base, &title.combat_veh_sync, local_ped) }
        {
            let server_hp = rt.model_swap_health();
            let written = unsafe {
                engine_set_ped_health(
                    title.base,
                    &title.combat_veh_sync,
                    local_ped,
                    server_hp,
                    rt.local_downed,
                )
            };
            if !rt.local_downed {
                rt.health_ref = Some(crate::world_sync::HealthRef::new(server_hp, now));
            }
            rt.dead_threshold_at = None;
            let still_dead = unsafe {
                engine_is_ped_dead_or_fatal(title.base, &title.combat_veh_sync, local_ped)
            };
            crate::diag_log::log(
                "local_swap_health",
                &format!(
                    "health={server_hp:.1} downed={} written={written} still_dead={still_dead}",
                    rt.local_downed
                ),
            );
        }
    }
    let (mut local_state, mut local_veh_ptr) = if in_play {
        let capture_ms = rt.transport.local_tick_ms();
        read_local_player_state_with_vehicle(
            title.base,
            &title.extended_sync,
            &title.combat_veh_sync,
            local_ped,
            rt.local_downed,
            &rt.world_sync,
            capture_ms,
        )
    } else {
        (None, None)
    };
    crate::story_guard::set_local_seated(
        !in_play
            || local_veh_ptr.is_some()
            || local_state
                .as_ref()
                .is_none_or(|lp| (lp.flags & player_flags::IN_VEHICLE) != 0),
    );
    tick_mark(line!());
    // The server's highlight and focus mode switches, on the player's own character.
    if rt.world_ready && in_play {
        let switches = rt.config.switches;
        // SAFETY: inside the client tick, with the live local ped; the lookup only runs on
        // the game's script thread.
        unsafe {
            crate::story_abilities::tick(&switches, now, || {
                crate::world_sync::entity_ptr_to_native_guid(
                    title.base,
                    &title.combat_veh_sync,
                    local_ped,
                )
            });
        }
    }
    tick_mark(line!());
    // Story-locked doors (motel rooms and the like) open unless the server keeps them locked.
    if rt.world_ready
        && in_play
        && let Some(rva) = title.combat_veh_sync.door_system_map
    {
        let want_open = !rt.config.switches.disable_open_interiors;
        // SAFETY: inside the client tick on the game's script thread; the address comes from
        // the verified door map signature.
        unsafe { crate::open_interiors::tick(title.base + rva, want_open, now) };
    }
    tick_mark(line!());
    // Test only: off unless AMERICASM_ABILITY_PROBE is set.
    if rt.world_ready && in_play && crate::ability_probe::active() {
        let cv = &title.combat_veh_sync;
        // SAFETY: main thread, inside the script tick, with the live local ped and vehicle.
        unsafe {
            let input = crate::ability_probe::TickInput {
                ped: crate::world_sync::entity_ptr_to_native_guid(title.base, cv, local_ped),
                veh: local_veh_ptr.and_then(|veh| {
                    crate::world_sync::entity_ptr_to_native_guid(title.base, cv, veh)
                }),
                in_vehicle: local_veh_ptr.is_some(),
                lights: local_veh_ptr.and_then(|veh| {
                    crate::ability_probe::read_vehicle_lights(title.base, cv, veh)
                }),
            };
            crate::ability_probe::tick(input, now);
        }
    }
    tick_mark(line!());
    // L9 Streamer Mode Car-Radio Suppression: cleanly suppress/mute in-car radio while Streamer
    // Mode (`Page Down`) is active and restore radio state when turned off, leaving game SFX and
    // `americasm-voice` 100% live (NEVER touching `process_audio` WASAPI session mute!).
    if rt.world_ready && in_play {
        let want_radio_suppress = crate::overlay_d3d12::should_suppress_car_radio();
        let radio_step = rt
            .car_radio_suppressor
            .step(want_radio_suppress, local_veh_ptr, None);
        rt.car_radio_block_controls = radio_step.block_radio_controls;
        if radio_step.has_engine_calls() {
            let mut adapter = EngineCarRadioAdapter {
                base: title.base,
                cv: &title.combat_veh_sync,
            };
            crate::streamer_mode::dispatch_car_radio_step(radio_step, &mut adapter);
        }
    } else {
        rt.car_radio_block_controls = false;
    }
    if in_play
        && let Some(live_hp) =
            unsafe { engine_read_ped_health(title.base, &title.combat_veh_sync, local_ped) }
        && !rt.local_downed
    {
        rt.local_health = live_hp;
    }
    if in_play
        && rt
            .dead_threshold_at
            .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(250))
    {
        // Full health back to 100 (dead line 80) whenever the player's stat callback set it to
        // its dead line, which left no health to lose: a car brushing past killed.
        // The component is asked for on every check: one call on the first tick in play did not
        // make one (12:07Z, 12:40Z), and the engine's own first damage makes it with no health
        // above the dead line, so that damage kills.
        let create = true;
        if rt.health_max_ped != local_ped {
            rt.health_max_ped = local_ped;
            rt.health_max_tries = HEALTH_MAX_FIX_TRIES;
        }
        if !rt.local_downed
            && !rt.local_engine_dead
            && rt.health_max_tries > 0
            && let Some(fix) = unsafe {
                crate::world_sync::engine_fix_ped_health_max(
                    title.base,
                    &title.combat_veh_sync,
                    local_ped,
                    create,
                )
            }
        {
            let fixed = fix
                .after
                .is_some_and(|m| (m - crate::world_sync::PLAYER_FULL_HEALTH).abs() <= 0.01);
            if !fixed {
                rt.health_max_tries -= 1;
            }
            let server_hp = rt.health_ref.as_ref().map_or(100.0, |r| r.server);
            if !fix.linked {
                // The refill made the engine's health full: the server's health goes back on.
                unsafe {
                    engine_set_ped_health(
                        title.base,
                        &title.combat_veh_sync,
                        local_ped,
                        server_hp,
                        false,
                    );
                }
                rt.health_ref = Some(crate::world_sync::HealthRef::new(server_hp, now));
            }
            let dead_line = unsafe {
                crate::world_sync::engine_read_ped_dead_threshold(
                    title.base,
                    &title.combat_veh_sync,
                    local_ped,
                )
            };
            crate::diag_log::log(
                "health_max_fix",
                &format!(
                    "old_max={:.1} after={:?} dead_line={dead_line:.1} fixed={fixed} \
                     linked={} health={server_hp:.1} created={create} tries_left={}",
                    fix.old_max, fix.after, fix.linked, rt.health_max_tries
                ),
            );
        }
        rt.dead_threshold = unsafe {
            crate::world_sync::engine_read_ped_dead_threshold(
                title.base,
                &title.combat_veh_sync,
                local_ped,
            )
        };
        let pools_max = unsafe {
            crate::world_sync::engine_read_ped_max_health(
                title.base,
                &title.combat_veh_sync,
                local_ped,
            )
        };
        // With no health above the dead line any engine damage kills: a 1-point fall at the
        // respawn spot killed 2 s after a respawn (12:22Z). Until the full health can be fixed,
        // the engine may not damage the player; the server's health (guns, fists) still works.
        // No component yet counts too: the engine's first damage would make it with no band.
        let band_zero =
            pools_max.is_some_and(|m| crate::world_sync::health_band_is_zero(m, rt.dead_threshold));
        let no_component = pools_max.is_none()
            && title.combat_veh_sync.ped_health_pools_get.is_some()
            && title.combat_veh_sync.health_pool_set_multiplier.is_some();
        // Nothing can hurt the player in the Creator: a classic body there lost health on the
        // roof and died, and its death respawned it out of the Creator (19:12Z).
        let in_creator = crate::overlay_d3d12::is_creator_open();
        // A server script asked for it (`SetPlayerInvincible`, `SetPlayerSpawnHold`): the ped is
        // checked on every tick, so a new ped after a model swap gets it too.
        let script_guard = own_spawn_guard(&rt).takes_no_damage();
        let guard = (band_zero || no_component || in_creator || script_guard)
            && !rt.local_downed
            && !rt.local_engine_dead;
        if guard != (rt.band_guard_ped == local_ped)
            && unsafe {
                crate::world_sync::engine_set_ped_invincible(
                    title.base,
                    &title.combat_veh_sync,
                    local_ped,
                    guard,
                )
            }
        {
            rt.band_guard_ped = if guard { local_ped } else { 0 };
            crate::diag_log::log(
                "health_band_guard",
                &format!(
                    "on={guard} max={:?} dead_line={:.1} creator={in_creator} script={script_guard}",
                    pools_max, rt.dead_threshold
                ),
            );
        }
        if let Some(max) = pools_max {
            rt.max_health = max;
        } else if title.combat_veh_sync.ped_health_pools_get.is_none() {
            // Health scale unknown: the old mapping (an alive band of zero selects it).
            rt.max_health = rt.dead_threshold;
        } else if !rt.local_downed && rt.local_health > rt.dead_threshold {
            // No health component yet: never damaged or set, so what it reads is full.
            rt.max_health = rt.local_health;
        }
        let handle = read_u32_safe(local_ped + ENTITY_HANDLE_OFF);
        if let Some(percent) = rt.pending_local_armor.take()
            && let (Some(h), Some(rva)) = (handle, title.combat_veh_sync.ped_comp_armor_get)
        {
            let written = unsafe { crate::ped_armor::set_ped_armor(title.base, rva, h, percent) };
            crate::diag_log::log(
                "script_set_armor",
                &format!("percent={percent:.1} pieces={written}"),
            );
        }
        rt.local_armor = handle.and_then(|h| unsafe {
            crate::world_sync::engine_read_ped_armor(title.base, &title.combat_veh_sync, h)
        });
        rt.dead_threshold_at = Some(now);
    }
    tick_mark(line!());
    // Server health is the engine's alive band (above the dead line, up to full) on 0..=100,
    // counted from our last write in case the engine does not read back exactly what we wrote.
    let engine_hp = crate::world_sync::EngineHealthScale {
        dead_threshold: rt.dead_threshold,
        max: rt.max_health,
    }
    .to_server(rt.local_health);
    let health_ref = rt
        .health_ref
        .get_or_insert_with(|| crate::world_sync::HealthRef::new(SERVER_FULL_HEALTH, now));
    health_ref.capture(engine_hp, now);
    let ref_health = health_ref.server_health(engine_hp, SERVER_FULL_HEALTH);
    rt.local_health_server = if rt.local_downed { 0.0 } else { ref_health };
    tick_mark(line!());
    // Own health to the server: damage it never saw (falls, crashes, NPCs). On change at most
    // four times a second, and every 5 s regardless.
    if in_play
        && rt.world_ready
        && !rt.local_downed
        && rt.env_death_at.is_none()
        && rt.pending_local_health.is_none()
        && rt.health_ref.as_ref().is_some_and(|r| r.captured())
        && rt
            .negotiated_lmp3_caps
            .contains(Lmp3Capabilities::COMBAT_SYNC)
        && rt.transport.status() == ConnectionStatus::Connected
    {
        let hp = rt.local_health_server;
        let vitals = Vitals { health: hp, armor: rt.local_armor };
        let due = rt.last_vitals_sent.is_none_or(|(at, sent)| {
            crate::player_vitals::due(now.saturating_duration_since(at), sent, vitals)
        });
        if due && rt.transport.send_net_event(EVENT_VITALS, &vitals.encode()).is_ok() {
            if rt
                .last_vitals_sent
                .is_none_or(|(_, sent)| (hp - sent.health).abs() >= 1.0)
            {
                crate::diag_log::log(
                    "vitals_sent",
                    &format!(
                        "health={hp:.1} engine={engine_hp:.1} ref={:?} thresh={:.1} max={:.1} raw={:.1}",
                        rt.health_ref, rt.dead_threshold, rt.max_health, rt.local_health
                    ),
                );
            }
            rt.last_vitals_sent = Some((now, vitals));
        }
    }
    tick_mark(line!());
    // Which seat the game puts us in, and what the car's seat list holds (the other players
    // see the seat we send).
    let seat_key = local_veh_ptr.zip(local_state.as_ref().map(|s| s.seat_idx));
    if crate::boot_spawn::story_script_wanted() {
        // The cars the story script may not delete: the shared ones and the player's own.
        crate::story_guard::set_kept_vehicles(
            rt.world_sync.tracked_vehicle_ptrs().chain(local_veh_ptr),
        );
    }
    if seat_key != rt.last_seat_log {
        rt.last_seat_log = seat_key;
        if let Some((veh, seat)) = seat_key {
            let entries = unsafe {
                crate::world_sync::debug_vehicle_seat_entries(
                    title.base,
                    &title.combat_veh_sync,
                    veh,
                )
            };
            let listed = entries.map_or_else(
                || "unreadable".to_owned(),
                |e| {
                    e.iter()
                        .enumerate()
                        .filter(|&(_, &v)| v & 0x1_FFFF != 0x1_FFFF)
                        .map(|(i, v)| format!("{i}:{v:05x}"))
                        .collect::<Vec<_>>()
                        .join(",")
                },
            );
            crate::diag_log::log(
                "local_seat",
                &format!(
                    "veh_h=0x{:08x} seat={seat} ped_h=0x{:08x} entries=[{listed}]",
                    read_u32_safe(veh + crate::world_sync::ENTITY_HANDLE_OFF).unwrap_or(0),
                    read_u32_safe(local_ped + crate::world_sync::ENTITY_HANDLE_OFF).unwrap_or(0),
                ),
            );
        }
    }
    tick_mark(line!());
    // Another player holds the seat the game just put us in: pressing F at a car someone drives
    // makes the game pull their character out on this screen, while the server keeps them in
    // the seat and rejects ours. Move over to a free seat (or out) so both screens agree.
    let mut synced_ptr_nid = local_veh_ptr.and_then(|p| rt.world_sync.net_id_for_veh_ptr(p));
    let held_seat = local_veh_ptr
        .zip(local_state.as_ref().map(|s| s.seat_idx))
        .filter(|&(_, seat)| in_play && rt.world_ready && seat >= 0)
        .and_then(|(veh, seat)| {
            let nid = synced_ptr_nid?;
            let held: Vec<_> = rt.transport.remote_vehicle_seats(nid).collect();
            held.contains(&seat).then_some((veh, seat, held))
        });
    if let Some((veh, seat, held)) = held_seat {
        let mut y = LocalSeatYield::for_conflict(rt.seat_yield, veh, seat, now);
        if y.is_due(now) {
            let entries = unsafe {
                crate::world_sync::debug_vehicle_seat_entries(
                    title.base,
                    &title.combat_veh_sync,
                    veh,
                )
            };
            let occupied = crate::world_sync::confirmed_yield_occupancy(
                entries.as_ref(),
                read_u32_safe(local_ped + crate::world_sync::ENTITY_HANDLE_OFF),
                seat,
                rt.world_sync.observed_driver_entry(veh),
            );
            let target = occupied.as_ref().and_then(|seats| {
                crate::world_sync::local_seat_yield_target(&held, seats, y.attempt)
            });
            if occupied.is_none() {
                // A missing actor or table is not evidence that the car is full.
                // Keep yielding control while the engine finishes the transition.
                y.schedule_retry(now);
            } else if let Some(to) = target.filter(|_| y.can_try_more()) {
                let ok = unsafe {
                    crate::world_sync::engine_warp_ped_into_vehicle_seat(
                        title.base,
                        &title.combat_veh_sync,
                        local_ped,
                        veh,
                        to,
                    )
                };
                if ok {
                    rt.world_sync.note_local_seat_warp(local_ped, veh, now);
                }
                crate::diag_log::log(
                    "local_seat_yield",
                    &format!(
                        "from={seat} to={to} attempt={} ok={ok} held={held:?}",
                        y.attempt
                    ),
                );
                y.record_attempt(now);
            } else {
                let outcome = unsafe {
                    rt.world_sync.unseat_local_ped(
                        title.base,
                        &title.extended_sync,
                        &title.combat_veh_sync,
                        local_ped,
                        veh,
                        now,
                    )
                };
                crate::diag_log::log(
                    "local_seat_yield",
                    &format!(
                        "from={seat} to=out attempt={} outcome={} held={held:?}",
                        y.attempt,
                        outcome.as_str()
                    ),
                );
                y.record_exit(outcome, now);
            }
        }
        rt.seat_yield = Some(y);
    } else {
        rt.seat_yield = None;
    }
    tick_mark(line!());
    // A ped that is still engine-dead right after a server respawn will not come back (seen
    // after being teleported into a car): each respawn ended in a new death. Recreate the
    // player ped instead and put the new one on the respawn spot.
    if let Some((at, pos, heading)) = rt.death_loop_fix
        && now.saturating_duration_since(at) >= DEATH_LOOP_FIX_TIMEOUT
    {
        rt.death_loop_fix = None;
        crate::diag_log::log(
            "death_loop_fix",
            &format!(
                "timed out pos=[{:.1},{:.1},{:.1}] hdg={heading:.2}",
                pos[0], pos[1], pos[2]
            ),
        );
    }
    if rt.world_ready
        && rt.death_loop_fix.is_none()
        && let Some((at, pos, heading)) = rt.last_respawn_exec
        && now.saturating_duration_since(at) < DEATH_LOOP_WINDOW
        && let Some(ref lp) = local_state
        && (lp.flags & player_flags::DEAD) != 0
        && (lp.flags & player_flags::IN_VEHICLE) == 0
        && lp.ped_model != 0
    {
        rt.last_respawn_exec = None;
        rt.world_sync.queue_local_model_swap(lp.ped_model);
        rt.death_loop_fix = Some((now, pos, heading));
        crate::diag_log::log(
            "death_loop_fix",
            &format!(
                "dead {}ms after respawn: recreating ped model=0x{:016x}",
                now.saturating_duration_since(at).as_millis(),
                lp.ped_model
            ),
        );
    }
    tick_mark(line!());
    // A death in the Creator stays local: the server's respawn would take the player out of it.
    // The ped is made again from its model, which gives it full health.
    let in_creator = crate::overlay_d3d12::is_creator_open();
    if in_creator
        && rt.world_ready
        && !rt.local_downed
        && rt.death_loop_fix.is_none()
        && let Some(ref lp) = local_state
        && (lp.flags & player_flags::DEAD) != 0
        && lp.ped_model != 0
    {
        rt.world_sync.queue_local_model_swap(lp.ped_model);
        rt.death_loop_fix = Some((now, lp.pos, lp.heading));
        crate::diag_log::log(
            "creator_death_fix",
            &format!("recreating ped model=0x{:016x}", lp.ped_model),
        );
    }
    tick_mark(line!());
    // Environmental death (fall, crash, NPC): the engine reports the ped dead while no server
    // kill put us in the downed state. Report it once so the server's death-respawn flow runs,
    // and hold the ped downed instead of letting the singleplayer flow revive it on the spot.
    if rt.world_ready
        && !in_creator
        && !rt.local_downed
        && rt.pending_respawn.is_none()
        && rt.death_loop_fix.is_none()
        && rt.local_swap_health_until.is_none_or(|until| now >= until)
        && rt.transport.status() == ConnectionStatus::Connected
        && let Some(ref lp) = local_state
        && (lp.flags & player_flags::DEAD) != 0
        && let Some(local_pid) = rt.transport.local_player_id()
    {
        // The game's own last-damage record says what killed us when the death went through its
        // damage path: a remote player's avatar maps to their id, and the cause is the weapon's
        // spec hash. A fatal fall while the health is held here leaves it empty (tested
        // 2026-12-13: source 0x1ffff, cause 0), and then the report stays as before.
        let mem = crate::process_mem::SelfProcessMemory::new();
        let own_handle = crate::process_mem::ProcessMemory::read_u32(
            &mem,
            local_ped + crate::world_sync::ENTITY_HANDLE_OFF,
        )
        .unwrap_or(0);
        let read = crate::world_sync::read_ped_ecs_damage_record(
            &mem,
            title.base,
            &title.extended_sync,
            own_handle,
        );
        let damage = read.unwrap_or_default();
        let killer_id = damage
            .other_source(own_handle)
            .and_then(|h| rt.world_sync.player_for_ped_handle(h));
        let weapon_hash = damage.cause_hash.unwrap_or(0);
        crate::diag_log::log(
            "local_death_cause",
            &format!(
                "readable={} own=0x{own_handle:08x} source={:?} cause=0x{weapon_hash:08x} killer={killer_id:?}",
                read.is_some(),
                damage.source_handle
            ),
        );
        let _ = rt.transport.send_player_died(&PlayerDied {
            player_id: local_pid,
            killer_id,
            weapon_hash,
            pos: lp.pos,
        });
        // Engine health at the moment of death tells a real death (at or below the threshold)
        // from a dead flag read while the health is still fine.
        let hp_at_death = rt.local_health;
        let dead_threshold = unsafe {
            crate::world_sync::engine_read_ped_dead_threshold(
                title.base,
                &title.combat_veh_sync,
                local_ped,
            )
        };
        rt.local_downed = true;
        rt.local_health = 0.0;
        rt.pending_local_health = Some((0.0, true));
        rt.env_death_at = Some(now);
        crate::diag_log::log(
            "local_player_died_env",
            &format!(
                "pos=[{:.1},{:.1},{:.1}] hp={hp_at_death:.1} dead_threshold={dead_threshold:.1} in_vehicle={}",
                lp.pos[0],
                lp.pos[1],
                lp.pos[2],
                (lp.flags & player_flags::IN_VEHICLE) != 0
            ),
        );
    }
    if let Some(died_at) = rt.env_death_at {
        let server_downed = server_owns_local_death(
            rt.transport.state_bags(),
            rt.transport.local_player_id(),
        );
        let release_timeout = env_death_release_timeout(rt.config.switches.server_controls_respawn);
        if !rt.local_downed || server_downed || rt.pending_respawn.is_some() {
            // A server respawn/revive cleared it, or a server death/respawn resource owns it now.
            rt.env_death_at = None;
        } else if now.saturating_duration_since(died_at) >= release_timeout {
            // No server resource took the death over: let the game's own respawn run.
            rt.env_death_at = None;
            rt.local_downed = false;
            rt.local_health = 100.0;
            rt.pending_local_health = Some((100.0, false));
            crate::diag_log::log(
                "local_env_death_released",
                &format!(
                    "no server downed/respawn state after {}s",
                    release_timeout.as_secs()
                ),
            );
        }
    }

    tick_mark(line!());
    // Execute queued authoritative server spawn, teleport, health, downed/revive, and weapon directives!
    if rt.world_ready && in_play {
        // The game itself killed the ped (a car, a fall): its own death runs on the body until the
        // server respawns or revives us. Raising the health of that body and ragdolling it while
        // the engine's death ran crashed the game twice (03:35Z, 11:48Z: the ped's physics list
        // was reset while a worker purged it).
        if !rt.local_downed {
            rt.reset_downed_timers();
            rt.engine_death_revives = 0;
        }
        let hold_downed = rt.prepare_downed_update();
        if let Some((_, true)) = rt.pending_local_health
            && (rt.local_engine_dead
                || unsafe {
                    engine_is_ped_dead_or_fatal(title.base, &title.combat_veh_sync, local_ped)
                })
        {
            rt.pending_local_health = None;
            if !rt.local_engine_dead {
                rt.local_engine_dead = true;
                rt.engine_dead_since = Some(now);
                crate::diag_log::log("local_engine_dead", "downed body left to the engine");
            }
        }
        if let Some((hp, downed)) = rt.pending_local_health.take() {
            if !downed {
                rt.local_engine_dead = false;
            }
            let (downed_ok, revive_needed, revive_ok, health_ok) = unsafe {
                let d_ok =
                    engine_set_ped_downed(title.base, &title.combat_veh_sync, local_ped, downed);
                // That set or cleared the engine's invincibility: the band guard is set again.
                rt.band_guard_ped = 0;
                let need_revive = !downed
                    && (rt.downed_frozen_ped != 0
                        || engine_is_ped_dead_or_fatal(
                            title.base,
                            &title.combat_veh_sync,
                            local_ped,
                        ));
                let r_ok = if need_revive {
                    crate::world_sync::engine_revive_ped(
                        title.base,
                        &title.extended_sync,
                        &title.combat_veh_sync,
                        local_ped,
                    )
                } else {
                    true
                };
                let h_ok = engine_set_ped_health(
                    title.base,
                    &title.combat_veh_sync,
                    local_ped,
                    hp,
                    downed,
                );
                (d_ok, need_revive, r_ok, h_ok)
            };
            let prev_retries = rt.local_health_apply_retries;
            let mut pending_health = rt.pending_local_health;
            let mut health_retries = rt.local_health_apply_retries;
            let applied = apply_pending_local_health_outcome(
                &mut pending_health,
                &mut health_retries,
                hp,
                downed,
                downed_ok,
                revive_needed,
                revive_ok,
                health_ok,
            );
            rt.pending_local_health = pending_health;
            rt.local_health_apply_retries = health_retries;
            if applied {
                rt.local_health_server = if downed {
                    0.0
                } else {
                    hp.min(SERVER_FULL_HEALTH)
                };
                rt.health_ref = Some(crate::world_sync::HealthRef::new(hp, now));
                // The write can create the health component, which moves the threshold and the
                // full health: read both again before the write settles.
                rt.dead_threshold_at = None;
            } else if rt.pending_local_health.is_none() {
                crate::diag_log::log(
                    "local_health_apply_failed",
                    &format!(
                        "hp={hp:.1} downed={downed} retries={prev_retries} downed_ok={downed_ok} revive_needed={revive_needed} revive_ok={revive_ok} health_ok={health_ok}"
                    ),
                );
            }
        }
        // Keep a downed player lying on the floor until the server revives or respawns them.
        // The engine never lets the local player's health drop below its dead threshold (it
        // stays at threshold + epsilon), so the ped stays alive and is held down by a ragdoll
        // that is renewed before it can settle and get up. Without the ragdoll signature it
        // falls back to freezing the ped where it went down.
        if hold_downed
            && !rt.local_engine_dead
            && unsafe { engine_is_ped_dead_or_fatal(title.base, &title.combat_veh_sync, local_ped) }
        {
            // Died in the engine while held downed (with no health above the dead line, the
            // downed health is the dead line): leave the body to the engine from here on.
            rt.local_engine_dead = true;
            rt.engine_dead_since = Some(now);
            let (hp, thresh) = unsafe {
                (
                    engine_read_ped_health(title.base, &title.combat_veh_sync, local_ped),
                    crate::world_sync::engine_read_ped_dead_threshold(
                        title.base,
                        &title.combat_veh_sync,
                        local_ped,
                    ),
                )
            };
            crate::diag_log::log(
                "local_engine_dead",
                &format!(
                    "died while downed; hold stopped hp={hp:?} thresh={thresh:.1} revives={}",
                    rt.engine_death_revives
                ),
            );
        }
        // The game's own death has played on the body (a car, a fall) and it lies where it fell:
        // bring it back there the engine's way and hold it downed like a server kill, so the
        // player stays on the floor until the respawn (12:49Z: straight to the hospital with no
        // death to see). Not sooner: touching the body while the engine's death ran crashed the
        // game twice (03:35Z, 11:48Z).
        let still_dead = hold_downed
            && rt.local_engine_dead
            && unsafe {
                engine_is_ped_dead_or_fatal(title.base, &title.combat_veh_sync, local_ped)
            };
        if hold_downed && rt.local_engine_dead && rt.should_revive_settled_body(now, still_dead) {
            rt.engine_death_revives += 1;
            rt.engine_dead_since = None;
            let revived = unsafe {
                crate::world_sync::engine_revive_ped(
                    title.base,
                    &title.extended_sync,
                    &title.combat_veh_sync,
                    local_ped,
                )
            };
            // Downed on the ground beside the car, not slumped in its seat.
            let unseat = match local_veh_ptr {
                Some(veh) if revived => unsafe {
                    rt.world_sync.unseat_local_ped(
                        title.base,
                        &title.extended_sync,
                        &title.combat_veh_sync,
                        local_ped,
                        veh,
                        now,
                    )
                },
                _ => crate::world_sync::UnseatOutcome::OnFoot,
            };
            if revived {
                unsafe {
                    let _ =
                        engine_set_ped_downed(title.base, &title.combat_veh_sync, local_ped, true);
                    let _ = engine_set_ped_health(
                        title.base,
                        &title.combat_veh_sync,
                        local_ped,
                        0.0,
                        true,
                    );
                }
                rt.band_guard_ped = 0;
                rt.local_engine_dead = false;
                rt.downed_ragdoll_at = None;
                rt.health_ref = Some(crate::world_sync::HealthRef::new(0.0, now));
                rt.dead_threshold_at = None;
            }
            crate::diag_log::log(
                "engine_death_downed",
                &format!(
                    "revived={revived} unseat={} n={}",
                    unseat.as_str(),
                    rt.engine_death_revives
                ),
            );
        }
        // The game brought the engine-dead downed body back by itself: in 1.2.0 the player then
        // walked and shot while the server still had them downed (13:38:37Z, after the third
        // revive). Once it has stayed alive for a moment, hold it down again like a server kill.
        if hold_downed && rt.local_engine_dead && !still_dead {
            let since = *rt.engine_alive_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= ENGINE_SELF_REVIVE_CONFIRM {
                rt.engine_alive_since = None;
                unsafe {
                    let _ =
                        engine_set_ped_downed(title.base, &title.combat_veh_sync, local_ped, true);
                    let _ = engine_set_ped_health(
                        title.base,
                        &title.combat_veh_sync,
                        local_ped,
                        0.0,
                        true,
                    );
                }
                rt.band_guard_ped = 0;
                rt.local_engine_dead = false;
                rt.engine_dead_since = None;
                rt.downed_ragdoll_at = None;
                rt.downed_walk_since = None;
                rt.health_ref = Some(crate::world_sync::HealthRef::new(0.0, now));
                rt.dead_threshold_at = None;
                crate::diag_log::log(
                    "engine_self_revive_downed",
                    &format!("held down again revives={}", rt.engine_death_revives),
                );
            }
        }
        if hold_downed
            && rt
                .downed_watch_at
                .is_none_or(|at| now.saturating_duration_since(at) >= DOWNED_WATCH_EVERY)
            && let Some(ref lp) = local_state
        {
            rt.downed_watch_at = Some(now);
            let (hp, thresh, dead) = unsafe {
                (
                    engine_read_ped_health(title.base, &title.combat_veh_sync, local_ped),
                    crate::world_sync::engine_read_ped_dead_threshold(
                        title.base,
                        &title.combat_veh_sync,
                        local_ped,
                    ),
                    engine_is_ped_dead_or_fatal(title.base, &title.combat_veh_sync, local_ped),
                )
            };
            crate::diag_log::log(
                "downed_watch",
                &format!(
                    "hp={hp:?} thresh={thresh:.1} engine_dead={dead} left_to_engine={} \
                     ragdoll={} frozen={} speed={:.2} pos=[{:.1},{:.1},{:.1}]",
                    rt.local_engine_dead,
                    rt.downed_ragdoll_at.is_some(),
                    rt.downed_anchor.is_some(),
                    lp.vel[0].hypot(lp.vel[1]),
                    lp.pos[0],
                    lp.pos[1],
                    lp.pos[2]
                ),
            );
        }
        // Up and walking while held down: the ragdoll did not take on this body. Freeze it where
        // it is instead, so a downed player can never play on.
        if hold_downed
            && !rt.local_engine_dead
            && rt.downed_anchor.is_none()
            && let Some(ref lp) = local_state
        {
            let walking = lp.seat_idx < 0 && lp.vel[0].hypot(lp.vel[1]) > DOWNED_WALK_SPEED;
            if !walking {
                rt.downed_walk_since = None;
            } else if now.saturating_duration_since(*rt.downed_walk_since.get_or_insert(now))
                >= DOWNED_WALK_GRACE
            {
                rt.downed_walk_since = None;
                let _ =
                    unsafe { StandaloneWorldSync::set_local_ped_frozen(title, local_ped, true) };
                rt.downed_frozen_ped = local_ped;
                rt.downed_anchor = Some((lp.pos, lp.heading));
                rt.downed_ragdoll_at = None;
                crate::diag_log::log(
                    "downed_walk_frozen",
                    &format!("pos=[{:.1},{:.1},{:.1}]", lp.pos[0], lp.pos[1], lp.pos[2]),
                );
            }
        }
        if hold_downed
            && !rt.local_engine_dead
            && let Some(ref lp) = local_state
        {
            let renew = rt.needs_downed_ragdoll(now);
            let ragdolled = renew
                && read_u32_safe(local_ped + ENTITY_HANDLE_OFF).is_some_and(|h| unsafe {
                    crate::world_sync::engine_request_ped_ragdoll(
                        title.base,
                        &title.combat_veh_sync,
                        h,
                        DOWNED_RAGDOLL_MIN_MS,
                        -1,
                        0,
                    )
                });
            if ragdolled {
                rt.downed_ragdoll_at = Some(now);
                rt.downed_frozen_ped = local_ped;
            } else if rt.downed_ragdoll_at.is_none() {
                if rt.downed_frozen_ped != local_ped {
                    let _ = unsafe {
                        StandaloneWorldSync::set_local_ped_frozen(title, local_ped, true)
                    };
                    rt.downed_frozen_ped = local_ped;
                    rt.downed_anchor = Some((lp.pos, lp.heading));
                }
                StandaloneWorldSync::zero_local_ped_velocity(title, local_ped);
                if let Some((anchor, heading)) = rt.downed_drift_correction(lp.pos) {
                    let _ = unsafe {
                        StandaloneWorldSync::teleport_local_ped(title, local_ped, anchor, heading)
                    };
                }
            }
        } else if !rt.local_downed && rt.downed_frozen_ped != 0 {
            rt.local_engine_dead = false;
            if rt.downed_anchor.is_some() {
                let _ =
                    unsafe { StandaloneWorldSync::set_local_ped_frozen(title, local_ped, false) };
            }
            rt.downed_frozen_ped = 0;
            rt.downed_anchor = None;
            rt.downed_ragdoll_at = None;
        }
        // Head-size tuning (AMERICASM_HEAD_SCALE_FILE): hold the file's value on the local base.
        if let Some(ref lp) = local_state
            && crate::metaped_wardrobe::is_player_base_model(lp.ped_model)
        {
            crate::metaped_wardrobe::tick_head_scale_tuning(
                title.base,
                &title.world_3d_sync.metaped_wardrobe,
                local_ped,
                now,
            );
        }
        // Jason (male) / Lucia (female) movement for all local player peds (MP bases and Creator
        // NPC bodies alike — every swapped local model receives all 7 matching protagonist
        // `CPedModelInfo` hashes, and `apply_default_move_context` only resets walk-only boot
        // context `0xFC73_C36B` so active locomotion/aim transitions stay untouched).
        if let Some(ref lp) = local_state
            && let Some(ped_handle) = read_u32_safe(local_ped + ENTITY_HANDLE_OFF)
        {
            let ext = &title.extended_sync;
            let group = crate::loco_archetype::protagonist_loco_group(matches!(
                crate::metaped_wardrobe::model_gender(lp.ped_model),
                crate::metaped_wardrobe::WardrobeGender::Female
            ));
            let res = unsafe {
                crate::loco_archetype::apply_loco_group_override(
                    title.base,
                    ext.ped_comp_loco_archetype_get,
                    ext.loco_archetype_group_find,
                    ped_handle,
                    local_ped,
                    group,
                )
            };
            // Movement context back to `default` so the gait profile allows run and sprint.
            let csync = &title.combat_veh_sync;
            if unsafe {
                crate::loco_archetype::apply_default_move_context(
                    title.base,
                    csync.ped_get_anim_comp,
                    csync.anim_net_get_hash_param,
                    csync.anim_net_set_hash_param,
                    ped_handle,
                )
            } {
                rt.move_context_resets += 1;
                // The engine puts the walk-only context back every frame; log the first few only.
                if rt.move_context_resets <= 3 {
                    crate::diag_log::log(
                        "local_move_context",
                        &format!("set=default count={}", rt.move_context_resets),
                    );
                }
            }
            if res == crate::loco_archetype::LocoOverrideResult::Applied {
                crate::diag_log::log(
                    "local_loco_group",
                    &format!("model=0x{:016x} group=0x{group:08x}", lp.ped_model),
                );
            }
        }
        // WPN-01/WPN-03: After spawn, ped recreation/model swap, or `combat:sync_loadout`,
        // strip any baked-in archetype guns (`default_loadout = 1`) to 0 ammo, holster if an
        // ungranted weapon is in hand, and re-stow missing server-granted weapons onto the body.
        if rt.pending_body_loadout_sync
            && let Some(handle) = read_u32_safe(local_ped + ENTITY_HANDLE_OFF)
        {
            rt.pending_body_loadout_sync = false;
            let (base, cv) = (title.base, &title.combat_veh_sync);
            let body_items = unsafe { crate::world_sync::engine_owned_weapons(base, cv, local_ped) };
            let mut stripped = 0usize;
            for w in &body_items {
                if !crate::world_sync::weapon_allowed(w.hash, &rt.granted_weapons) {
                    let _ = unsafe {
                        crate::world_sync::engine_give_item(base, cv, local_ped, w.hash, 0, false)
                    };
                    stripped += 1;
                }
            }
            let held_now = unsafe { engine_read_ped_weapon_hash(base, cv, handle) };
            if !crate::world_sync::weapon_allowed(held_now, &rt.granted_weapons) {
                let _ = unsafe {
                    crate::world_sync::engine_strip_active_weapon_clip(base, cv, handle)
                };
                let _ = unsafe { engine_equip_ped_weapon(base, cv, local_ped, 0) };
                rt.held_weapon = 0;
            }
            let mut restowed = 0usize;
            let mut seen_items = std::collections::HashSet::new();
            for &grant in &rt.granted_weapons {
                let item = americasm_proto::game_weapons::game_item_for(grant);
                if americasm_proto::game_weapons::is_unarmed(item) || !seen_items.insert(item) {
                    continue;
                }
                let already_on_body = body_items
                    .iter()
                    .any(|w| americasm_proto::game_weapons::game_item_for(w.hash) == item);
                if !already_on_body {
                    let ammo = if americasm_proto::game_weapons::is_handheld_item(item) {
                        crate::world_sync::GIVE_AMMO_NONE
                    } else {
                        rt.weapon_ammo_ledger
                            .get(&item)
                            .copied()
                            .unwrap_or(rt.local_weapon_ammo)
                    };
                    let _ = unsafe {
                        crate::world_sync::engine_give_item(base, cv, local_ped, item, ammo, false)
                    };
                    restowed += 1;
                }
            }
            if stripped > 0 || restowed > 0 {
                crate::diag_log::log(
                    "body_loadout_sync",
                    &format!(
                        "stripped={stripped} restowed={restowed} granted={}",
                        rt.granted_weapons.len()
                    ),
                );
            }
            rt.owned_weapons_read_at = None;
        }
        // WPN-01: Every-tick unowned weapon guard (do not wait up to 400 ms for the wheel poll).
        if let Some(handle) = read_u32_safe(local_ped + ENTITY_HANDLE_OFF) {
            let live_held = unsafe {
                engine_read_ped_weapon_hash(title.base, &title.combat_veh_sync, handle)
            };
            if !crate::world_sync::weapon_allowed(live_held, &rt.granted_weapons) {
                let _ = unsafe {
                    crate::world_sync::engine_strip_active_weapon_clip(
                        title.base,
                        &title.combat_veh_sync,
                        handle,
                    )
                };
                rt.pending_local_weapon.get_or_insert(0);
                if rt.unowned_holstered != live_held {
                    rt.unowned_holstered = live_held;
                    crate::diag_log::log(
                        "unowned_weapon_holstered",
                        &format!("item=0x{live_held:08x}"),
                    );
                }
            }
        }
        // The weapon wheel's list and the item in the hands, a few times a second.
        if rt
            .owned_weapons_read_at
            .is_none_or(|at| now.saturating_duration_since(at) >= OWNED_WEAPONS_READ_EVERY)
            && let Some(handle) = read_u32_safe(local_ped + ENTITY_HANDLE_OFF)
        {
            rt.owned_weapons_read_at = Some(now);
            let (base, cv) = (title.base, &title.combat_veh_sync);
            let granted = &rt.granted_weapons;
            rt.owned_weapons =
                unsafe { crate::world_sync::engine_owned_weapons(base, cv, local_ped) }
                    .into_iter()
                    .filter(|w| crate::world_sync::weapon_allowed(w.hash, granted))
                    .collect();
            let gadget = crate::world_sync::local_gadget();
            rt.held_weapon = if gadget != 0
                && unsafe { crate::world_sync::engine_ped_holds_item(base, cv, handle, gadget) }
                    == Some(true)
            {
                gadget
            } else {
                unsafe { engine_read_ped_weapon_hash(base, cv, handle) }
            };
            // A weapon the body came with (a game character's own loadout), not one the server
            // gave: put it away, so a player starts with empty hands whatever the model.
            if !crate::world_sync::weapon_allowed(rt.held_weapon, &rt.granted_weapons)
                && rt.pending_local_weapon.is_none()
            {
                rt.pending_local_weapon = Some(0);
                if rt.unowned_holstered != rt.held_weapon {
                    rt.unowned_holstered = rt.held_weapon;
                    crate::diag_log::log(
                        "unowned_weapon_holstered",
                        &format!("item=0x{:08x}", rt.held_weapon),
                    );
                }
            }
        }
        if let Some(weapon_hash) = rt.pending_local_weapon.take() {
            let handheld = americasm_proto::game_weapons::is_handheld_item(weapon_hash);
            crate::world_sync::set_local_gadget(if handheld { weapon_hash } else { 0 });
            rt.local_item_try = None;
            if handheld {
                let via = unsafe {
                    crate::world_sync::engine_hold_item(
                        title.base,
                        &title.combat_veh_sync,
                        local_ped,
                        weapon_hash,
                        crate::world_sync::HoldMethod::Draw,
                    )
                };
                crate::diag_log::log(
                    "local_item_hold",
                    &format!("hash=0x{weapon_hash:08x} via={via:?}"),
                );
                rt.local_item_try = Some(crate::world_sync::ItemHoldTry::new(weapon_hash, now));
            } else {
                let ok = unsafe {
                    engine_equip_ped_weapon(
                        title.base,
                        &title.combat_veh_sync,
                        local_ped,
                        weapon_hash,
                    )
                };
                crate::diag_log::log(
                    "local_weapon_equip",
                    &format!("hash=0x{weapon_hash:08x} ok={ok}"),
                );
            }
            if weapon_hash != 0 && !handheld {
                rt.local_weapon_check = Some((weapon_hash, now, false));
            }
            // Refresh the weapon wheel's cached list on the next tick instead of waiting 400 ms.
            rt.owned_weapons_read_at = None;
        }
        // The give is async: draw the gadget once it is owned, and check that it is held.
        if let Some(t) = rt.local_item_try
            && now >= t.next_at
            && let Some(handle) = read_u32_safe(local_ped + ENTITY_HANDLE_OFF)
        {
            let (base, cv) = (title.base, &title.combat_veh_sync);
            let held =
                unsafe { crate::world_sync::engine_ped_holds_item(base, cv, handle, t.item) };
            rt.local_item_try =
                crate::world_sync::next_hold_try(t, held, now).map(|(next, method)| {
                    let via = unsafe {
                        crate::world_sync::engine_hold_item(base, cv, local_ped, t.item, method)
                    };
                    crate::diag_log::log(
                        "local_item_retry",
                        &format!(
                            "hash=0x{:08x} try={} held={held:?} via={via:?}",
                            t.item, next.tries
                        ),
                    );
                    next
                });
            if rt.local_item_try.is_none() {
                let flags = unsafe {
                    crate::world_sync::engine_owned_item_flags(base, cv, local_ped, t.item)
                };
                let checks = unsafe {
                    crate::world_sync::engine_local_hand_checks(base, cv, local_ped, handle, t.item)
                };
                crate::diag_log::log(
                    "local_item_held",
                    &format!(
                        "hash=0x{:08x} held={held:?} tries={} item_flags={flags:?} checks={checks:x?}",
                        t.item, t.tries
                    ),
                );
            }
        }
        // Whether the weapon landed in the inventory the weapon wheel lists. A gun the equip call
        // drew without adding it is added once with the game's give request (exact ammo).
        if let Some((weapon_hash, at, gave)) = rt.local_weapon_check
            && now.saturating_duration_since(at) >= Duration::from_millis(1500)
        {
            rt.local_weapon_check = None;
            let (inventory, owned) = unsafe {
                crate::world_sync::engine_ped_inventory_check(
                    title.base,
                    &title.combat_veh_sync,
                    local_ped,
                    weapon_hash,
                )
            };
            let flags = unsafe {
                crate::world_sync::engine_owned_item_flags(
                    title.base,
                    &title.combat_veh_sync,
                    local_ped,
                    weapon_hash,
                )
            };
            crate::diag_log::log(
                "local_weapon_inventory",
                &format!(
                    "hash=0x{weapon_hash:08x} inventory={inventory:?} owned={owned:?} gave={gave}                      item_flags={flags:?}"
                ),
            );
            if owned == Some(false)
                && !gave
                && !americasm_proto::game_weapons::is_handheld_item(weapon_hash)
            {
                let ammo = resolve_local_weapon_fallback_ammo(
                    &rt.weapon_ammo_ledger,
                    rt.local_weapon_ammo,
                    weapon_hash,
                );
                let outcome = unsafe {
                    crate::world_sync::engine_give_item(
                        title.base,
                        &title.combat_veh_sync,
                        local_ped,
                        weapon_hash,
                        ammo,
                        true,
                    )
                };
                crate::diag_log::log(
                    "local_weapon_give",
                    &format!("hash=0x{weapon_hash:08x} ammo={ammo} outcome={outcome:?}"),
                );
                rt.local_weapon_check = Some((weapon_hash, now, true));
            }
        }
        if let Some(tp) = rt.pending_force_teleport.take() {
            rt.reset_foot_motion();
            // A driver is corrected by moving the car: teleporting only the ped leaves the
            // car, and the driver in it, where it was, so the client could never comply.
            let driven = rt.correction_vehicle(local_veh_ptr, local_state.as_ref(), synced_ptr_nid);
            let ok = match driven {
                // SAFETY: script tick thread; `veh` is the live car the local player drives.
                Some(veh) => unsafe {
                    StandaloneWorldSync::move_local_vehicle(title, veh, tp.pos, true)
                },
                None => unsafe {
                    StandaloneWorldSync::teleport_local_ped(title, local_ped, tp.pos, tp.heading)
                },
            };
            crate::diag_log::log(
                "force_teleport_exec",
                &format!(
                    "ok={ok} car={} pos=[{:.1},{:.1},{:.1}]",
                    driven.is_some(),
                    tp.pos[0],
                    tp.pos[1],
                    tp.pos[2]
                ),
            );
            if ok && driven.is_none() {
                rt.move_keeper.accept(tp.pos, false, now);
                start_landing_guard(&mut rt, title, tp.pos, tp.heading, now);
                rt.last_server_placement = Some((tp.pos, tp.heading));
            }
            // The server placed the player itself: that spot wins over the clean spawn.
            rt.session_placement = None;
            let capture_ms = rt.transport.local_tick_ms();
            (local_state, local_veh_ptr) = read_local_player_state_with_vehicle(
                title.base,
                &title.extended_sync,
                &title.combat_veh_sync,
                local_ped,
                rt.local_downed,
                &rt.world_sync,
                capture_ms,
            );
            synced_ptr_nid = local_veh_ptr.and_then(|p| rt.world_sync.net_id_for_veh_ptr(p));
        } else if let Some(respawn) = rt.pending_respawn.take() {
            // Clear downed/ragdoll state and restore authoritative health on respawn or in-place medic revive.
            // A downed ped's ragdoll pulls an earlier teleport back to where it fell, so a respawn
            // out of the downed state always places the ped again once it is up.
            let was_downed = rt.begin_respawn(&respawn);
            // A newer death keeps its hold. Never revive that body while the engine is
            // processing death. The regular downed path applies its health on the next tick.
            if !rt.local_downed {
                unsafe {
                    let _ =
                        engine_set_ped_downed(title.base, &title.combat_veh_sync, local_ped, false);
                    // A downed ped is held in a ragdoll (or is engine-dead): end that and get it up
                    // the engine's way, as a plain health write leaves it lying on the floor.
                    if rt.downed_frozen_ped != 0
                        || engine_is_ped_dead_or_fatal(
                            title.base,
                            &title.combat_veh_sync,
                            local_ped,
                        )
                    {
                        let revived = crate::world_sync::engine_revive_ped(
                            title.base,
                            &title.extended_sync,
                            &title.combat_veh_sync,
                            local_ped,
                        );
                        crate::diag_log::log("local_engine_revive", &format!("ok={revived}"));
                    }
                    let _ = engine_set_ped_health(
                        title.base,
                        &title.combat_veh_sync,
                        local_ped,
                        rt.local_health,
                        false,
                    );
                }
                rt.health_ref = Some(crate::world_sync::HealthRef::new(
                    rt.local_health_server,
                    now,
                ));
            }
            // Skip teleport when already within 0.5 m (in-place medic `RevivePlayer`).
            let need_tp = was_downed
                || local_state.as_ref().is_none_or(|lp| {
                    let dx = lp.pos[0] - respawn.pos[0];
                    let dy = lp.pos[1] - respawn.pos[1];
                    let dz = lp.pos[2] - respawn.pos[2];
                    dx * dx + dy * dy + dz * dz > 0.25
                });
            // A respawn is on foot: a ped killed at the wheel stayed in its seat and the teleport
            // took the car along to the hospital (12:55Z).
            if need_tp && let Some(veh) = local_veh_ptr {
                let outcome = unsafe {
                    rt.world_sync.unseat_local_ped(
                        title.base,
                        &title.extended_sync,
                        &title.combat_veh_sync,
                        local_ped,
                        veh,
                        now,
                    )
                };
                crate::diag_log::log("respawn_unseat", outcome.as_str());
            }
            let ok = if need_tp {
                unsafe {
                    StandaloneWorldSync::teleport_local_ped(
                        title,
                        local_ped,
                        respawn.pos,
                        respawn.heading,
                    )
                }
            } else {
                true
            };
            if need_tp && ok {
                start_landing_guard(&mut rt, title, respawn.pos, respawn.heading, now);
            } else {
                crate::local_action::settle(now);
            }
            // The server's own spawn wins over the clean spawn of the session reset.
            rt.session_placement = None;
            rt.reset_foot_motion();
            if rt.local_downed {
                if !need_tp && rt.downed_anchor.is_some() {
                    rt.downed_anchor = Some((respawn.pos, respawn.heading));
                }
            } else {
                rt.last_respawn_exec = Some((now, respawn.pos, respawn.heading));
            }
            crate::diag_log::log(
                "server_respawn_exec",
                &format!(
                    "ok={ok} in_place={} pos=[{:.1},{:.1},{:.1}] hp={:.1}",
                    !need_tp, respawn.pos[0], respawn.pos[1], respawn.pos[2], rt.local_health
                ),
            );
            let capture_ms = rt.transport.local_tick_ms();
            (local_state, local_veh_ptr) = read_local_player_state_with_vehicle(
                title.base,
                &title.extended_sync,
                &title.combat_veh_sync,
                local_ped,
                rt.local_downed,
                &rt.world_sync,
                capture_ms,
            );
            synced_ptr_nid = local_veh_ptr.and_then(|p| rt.world_sync.net_id_for_veh_ptr(p));
        }

        // The story script's own characters stay out of the way (issue #136).
        if rt.world_ready
            && in_play
            && local_veh_ptr.is_none()
            && let Some(ref lp) = local_state
            && (lp.flags & player_flags::IN_VEHICLE) == 0
        {
            // SAFETY: client tick on the game's script thread, with a valid `title`.
            unsafe {
                rt.world_sync
                    .clear_story_characters(title, local_ped, lp.pos, now);
            }
        }

        // The story script's timed start takes a seated player out of the car on its way to
        // placing them. The guard drops that inside the engine; should the seat be lost all the
        // same, the player is put back in it here, before the server hears of it.
        if rt.world_ready && crate::boot_spawn::story_script_wanted() {
            let seated = local_veh_ptr
                .zip(local_state.as_ref().map(|s| s.seat_idx))
                .filter(|&(_, seat)| seat >= 0)
                .and_then(|(veh, seat)| {
                    Some(crate::story_moves::Seat {
                        veh,
                        handle: read_u32_safe(veh + crate::world_sync::ENTITY_HANDLE_OFF)?,
                        vtable: crate::world_sync::read_entity_vtable(veh)?,
                        seat,
                    })
                });
            let since = crate::story_guard::ms_since_place_act();
            if let Some(back) = rt.seat_keeper.step(seated, since, now) {
                let alive =
                    crate::world_sync::is_valid_vehicle_entity(back.veh, back.handle, back.vtable);
                // SAFETY: main script tick thread, the live local ped, and a vehicle just
                // checked to be the one the player sat in.
                let ok = alive
                    && unsafe {
                        crate::world_sync::engine_warp_ped_into_vehicle_seat(
                            title.base,
                            &title.combat_veh_sync,
                            local_ped,
                            back.veh,
                            back.seat,
                        )
                    };
                if ok {
                    rt.world_sync.note_local_seat_warp(local_ped, back.veh, now);
                    let capture_ms = rt.transport.local_tick_ms();
                    (local_state, local_veh_ptr) = read_local_player_state_with_vehicle(
                        title.base,
                        &title.extended_sync,
                        &title.combat_veh_sync,
                        local_ped,
                        rt.local_downed,
                        &rt.world_sync,
                        capture_ms,
                    );
                    synced_ptr_nid =
                        local_veh_ptr.and_then(|p| rt.world_sync.net_id_for_veh_ptr(p));
                }
                crate::diag_log::log(
                    "story_seat_given_back",
                    &format!(
                        "n={} ok={ok} alive={alive} seat={} veh_h=0x{:08x} seated_now={} \
                         since_ms={}",
                        rt.seat_keeper.given_back(),
                        back.seat,
                        back.handle,
                        local_veh_ptr.is_some(),
                        since.unwrap_or(0)
                    ),
                );
            }
        }

        // The story script can still place its character (a scene's marks, a respawn of its
        // own). A jump the client did not make is undone here, before the server hears of it.
        if rt.world_ready
            && crate::boot_spawn::story_script_wanted()
            && let Some(pos) = local_state.as_ref().map(|lp| lp.pos)
        {
            let ours = crate::story_moves::own_move_to(pos, now);
            match rt.move_keeper.step(pos, local_veh_ptr.is_some(), ours, now) {
                crate::story_moves::Step::Fine | crate::story_moves::Step::Ours { .. } => {}
                crate::story_moves::Step::Foreign { back_to, .. }
                    if crate::story_moves::is_rescue(back_to, pos, unsafe {
                        // SAFETY: main script tick thread with a valid `title`.
                        StandaloneWorldSync::engine_ground_z(title, back_to[0], back_to[1])
                    }) =>
                {
                    rt.move_keeper.accept(pos, local_veh_ptr.is_some(), now);
                    crate::diag_log::log(
                        "story_move_rescue",
                        &format!(
                            "kept=[{:.1},{:.1},{:.1}] from=[{:.1},{:.1},{:.1}]",
                            pos[0], pos[1], pos[2], back_to[0], back_to[1], back_to[2]
                        ),
                    );
                }
                crate::story_moves::Step::Foreign {
                    back_to,
                    dist,
                    speed,
                } => {
                    let undo = story_moves_undo();
                    // SAFETY: main script tick thread with a valid `title` and the live local ped.
                    let ok = undo
                        && unsafe {
                            StandaloneWorldSync::teleport_local_ped(
                                title,
                                local_ped,
                                back_to,
                                f32::NAN,
                            )
                        };
                    let mut held = false;
                    if ok {
                        rt.reset_foot_motion();
                        if dist > STORY_MOVE_FAR_M {
                            // Far enough for the ground at the old spot to have been let go.
                            let heading =
                                crate::world_sync::read_entity_heading(local_ped).unwrap_or(0.0);
                            start_landing_guard(&mut rt, title, back_to, heading, now);
                        }
                        let capture_ms = rt.transport.local_tick_ms();
                        (local_state, local_veh_ptr) = read_local_player_state_with_vehicle(
                            title.base,
                            &title.extended_sync,
                            &title.combat_veh_sync,
                            local_ped,
                            rt.local_downed,
                            &rt.world_sync,
                            capture_ms,
                        );
                        synced_ptr_nid =
                            local_veh_ptr.and_then(|p| rt.world_sync.net_id_for_veh_ptr(p));
                        // Still not back: something holds the character where it was put.
                        held = local_state.as_ref().is_some_and(|lp| {
                            let (dx, dy) = (lp.pos[0] - back_to[0], lp.pos[1] - back_to[1]);
                            dx * dx + dy * dy
                                > crate::story_moves::JUMP_M * crate::story_moves::JUMP_M
                        });
                    }
                    let n = rt.move_keeper.undone();
                    if n <= STORY_MOVE_LOG_FIRST || n % 100 == 0 {
                        crate::diag_log::log(
                            "story_move_undone",
                            &format!(
                                "n={n} ok={ok} held={held} dist={dist:.1} speed={speed:.0} \
                                 to=[{:.1},{:.1},{:.1}] back=[{:.1},{:.1},{:.1}]",
                                pos[0], pos[1], pos[2], back_to[0], back_to[1], back_to[2]
                            ),
                        );
                    }
                }
            }
        }

        if let Some(ref lp) = local_state
            && let Some(mut guard) = rt.landing_guard.take()
        {
            let ground = unsafe {
                StandaloneWorldSync::engine_ground_z(title, guard.target[0], guard.target[1])
            };
            match guard.step_at(lp.pos, ground, now) {
                crate::world_sync::LandingAction::PutBack => {
                    rt.reset_foot_motion();
                    if lp.pos[2] > guard.target[2] + crate::world_sync::LANDING_RISE_M {
                        crate::diag_log::log(
                            "landing_fallback",
                            &format!(
                                "z={:.1} spot=[{:.1},{:.1},{:.1}]",
                                lp.pos[2], guard.target[0], guard.target[1], guard.target[2]
                            ),
                        );
                    }
                    let _ = unsafe {
                        StandaloneWorldSync::teleport_local_ped(
                            title,
                            local_ped,
                            guard.target,
                            guard.heading,
                        )
                    };
                    if guard.put_backs == 1 || guard.put_backs.is_multiple_of(10) {
                        crate::diag_log::log(
                            "landing_put_back",
                            &format!(
                                "n={} z={:.1} ground={ground:?} spot=[{:.1},{:.1},{:.1}]",
                                guard.put_backs,
                                lp.pos[2],
                                guard.target[0],
                                guard.target[1],
                                guard.target[2]
                            ),
                        );
                    }
                    rt.landing_guard = Some(guard);
                }
                crate::world_sync::LandingAction::Wait => rt.landing_guard = Some(guard),
                action => crate::diag_log::log(
                    "landing_done",
                    &format!(
                        "landed={} put_backs={} ms={}",
                        action == crate::world_sync::LandingAction::Done,
                        guard.put_backs,
                        now.saturating_duration_since(guard.started).as_millis()
                    ),
                ),
            }
        }

        // The game's death look (red filter): stopped while dead or downed and just after the
        // respawn, unless a resource wants it (`SetGameDeathScreenEnabled`).
        if let Some(addrs) =
            crate::screen_effects::ScreenEffectAddrs::new(title.base, &title.world_3d_sync)
        {
            let dead = rt.local_downed
                || local_state
                    .as_ref()
                    .is_some_and(|lp| (lp.flags & player_flags::DEAD) != 0);
            // SAFETY: main script tick thread, addresses resolved from this title.
            unsafe { crate::screen_effects::tick(addrs, dead, now) };
        }

        // First-login RP Character Creator + automatic swap off SP protagonist (Jason/Lucia).
        if rt.transport.status() == ConnectionStatus::Connected
            && let Some(ref lp) = local_state
        {
            if rt.character_locked {
                let boot_protag_ready = rt
                    .boot_machine
                    .as_ref()
                    .is_some_and(SaveFreeBootMachine::local_ped_created_with_protagonist_fields);
                if let Some((saved_model, saved_outfit)) =
                    rt.transport.character().map(|c| (c.ped_model, c.outfit))
                    && needs_returning_player_model_swap(
                        lp.ped_model,
                        saved_model,
                        boot_protag_ready,
                        rt.boot_protagonist_reswap_done,
                        rt.first_local_swap_done,
                    )
                {
                    if lp.ped_model == saved_model {
                        rt.boot_protagonist_reswap_done = true;
                    }
                    rt.world_sync
                        .set_local_outfit_pref(saved_model, saved_outfit);
                    rt.world_sync.queue_local_model_swap(saved_model);
                }
            } else if rt.pending_open_creator && !creator_waits_for_server(&rt) {
                // M3-35-01: Never open/freeze Character Creator unless the D3D12 overlay has
                // actually presented a frame or captured the game HWND; otherwise bypass the
                // studio freeze after 5 s of live ticks so AMD/multi-queue users are never
                // trapped stationary facing a studio camera with 0 HUD and 0 input.
                match evaluate_creator_overlay_gate(
                    crate::overlay_d3d12::is_overlay_active(),
                    crate::overlay_d3d12::has_rendered_overlay_frame(),
                    crate::overlay_d3d12::captured_game_hwnd(),
                    crate::overlay_d3d12::current_fps(),
                    rt.connected_at.map(|t| t.elapsed()),
                    rt.last_script_tick.is_some(),
                ) {
                    CreatorOverlayGate::Ready => {
                        rt.pending_open_creator = false;
                        crate::overlay_d3d12::notify_character_required(&rt.config.nickname);
                        if !rt.creator_auto_swapped {
                            rt.creator_auto_swapped = true;
                            // Always run an async streamed local model swap on creator open so even a
                            // save-free boot ped whose model wasn't resident yet streams in visibly!
                            rt.world_sync.queue_local_model_swap(DEFAULT_RP_PED_MODEL);
                        }
                    }
                    CreatorOverlayGate::WaitForPresent => {}
                    CreatorOverlayGate::BypassUnrendered => {
                        rt.pending_open_creator = false;
                        crate::diag_log::log(
                            "overlay_not_presenting_fallback",
                            &format!(
                                "bypassed modal Character Creator freeze: overlay_active={} hwnd=0x{:x} fps={}",
                                crate::overlay_d3d12::is_overlay_active(),
                                crate::overlay_d3d12::captured_game_hwnd(),
                                crate::overlay_d3d12::current_fps()
                            ),
                        );
                    }
                }
            }

            let creator_open = crate::overlay_d3d12::is_creator_open();
            let in_veh = (lp.flags & player_flags::IN_VEHICLE) != 0;
            let swap_heading = if creator_open {
                rt.creator_ped_yaw
            } else {
                lp.heading
            };
            // The story's boot intro decides the player died ("WASTED", a fade, a hospital move)
            // when the player's character is swapped while it runs (issues #162 and #189), so
            // swaps wait until it is over. The player hears why once.
            let intro_hold = story_intro_holds_swap(
                rt.world_ready_at,
                rt.first_local_swap_done,
                creator_open,
                rt.death_loop_fix.is_some(),
                now,
            );
            if intro_hold && rt.world_sync.has_pending_local_model_swap() && !rt.intro_hold_told
            {
                rt.intro_hold_told = true;
                crate::overlay_d3d12::push_toast("Loading your character...".into());
                crate::diag_log::log("story_intro_hold", "first character swap waits");
            }
            rt.world_sync.hold_local_model_swaps(intro_hold);
            if unsafe {
                rt.world_sync
                    .step_local_model_swap(title, lp.pos, swap_heading, in_veh, now)
            } {
                // `LOCAL_PLAYER` was recreated this tick; re-freeze & re-apply preview next tick.
                rt.first_local_swap_done = true;
                rt.complete_local_model_swap(now);
                rt.creator_frozen_ped = 0;
                rt.creator_preview_dirty = true;
                if creator_open {
                    // The Creator keeps the outfit the new ped wears (a game character's look).
                    let (model, outfit) = rt.world_sync.local_outfit();
                    crate::overlay_d3d12::notify_creator_outfit(model, outfit);
                }
                if let Some((_, pos, heading)) = rt.death_loop_fix.take() {
                    rt.pending_force_teleport = Some(ForceTeleport {
                        pos,
                        heading,
                        reason: "death loop fix".into(),
                    });
                    crate::diag_log::log("death_loop_fix", "ped recreated");
                }
                return;
            }

            // A server spawn hold freezes whatever ped the player has now (a model swap makes a
            // new one); the Creator and photo mode keep their own freeze.
            let held = own_spawn_guard(&rt).held;
            if held != (rt.spawn_hold_ped == local_ped) && !creator_open && rt.photo.is_none() {
                // SAFETY: main script tick thread, attached title, the live local ped.
                if unsafe { StandaloneWorldSync::set_local_ped_frozen(title, local_ped, held) } {
                    rt.spawn_hold_ped = if held { local_ped } else { 0 };
                    crate::diag_log::log("spawn_hold", &format!("held={held}"));
                }
            }

            if !rt.player_ready_sent {
                let wanted_model = if rt.character_locked {
                    rt.transport
                        .character()
                        .map(|c| c.ped_model)
                        .filter(|&m| m != 0)
                } else {
                    None
                };
                if player_ready_now(&PlayerReadyInputs {
                    world_ready: rt.world_ready,
                    landing_pending: rt.landing_guard.is_some(),
                    creator_pending: creator_open || rt.pending_open_creator,
                    swap_pending: rt.world_sync.has_pending_local_model_swap(),
                    wanted_model,
                    ped_model: lp.ped_model,
                }) {
                    rt.player_ready_sent = true;
                    send_player_ready(&mut rt, lp.pos, lp.heading, lp.ped_model);
                }
            }

            if creator_open {
                let ground_z_opt = title.save_free_boot.world_find_ground_z.and_then(|rva| {
                    type FindGroundZFn = unsafe extern "C" fn(f32, f32) -> f32;
                    let f: FindGroundZFn = unsafe { std::mem::transmute(title.base + rva) };
                    let gz = unsafe { f(lp.pos[0], lp.pos[1]) };
                    (gz.is_finite() && gz > -200.0 && gz < 2000.0).then_some(gz)
                });
                let (mut anchor_pos, cam_heading) = match rt.creator_anchor {
                    Some(a) => a,
                    None => {
                        let a = if let Some(stage) = americasm_proto::CREATOR_STAGE {
                            rt.creator_return = Some((lp.pos, lp.heading));
                            stage
                        } else {
                            let mut pos = lp.pos;
                            if let Some(gz) = ground_z_opt
                                && pos[2] < gz + 0.90
                            {
                                pos[2] = gz + 1.05;
                            }
                            (pos, creator_view_heading(pos, lp.heading))
                        };
                        let pos = a.0;
                        rt.creator_anchor = Some(a);
                        rt.creator_ped_yaw = a.1;
                        crate::diag_log::log(
                            "creator_opened",
                            &format!(
                                "pos=[{:.1},{:.1},{:.1}] gz={ground_z_opt:?} hdg={:.2} model=0x{:016x}",
                                pos[0], pos[1], pos[2], lp.heading, lp.ped_model
                            ),
                        );
                        a
                    }
                };
                // If collision streamed in AFTER Creator opened and the ped was anchored below
                // standing pelvis height (`gz + 0.90`), lift the anchor cleanly onto the ground!
                // The stage's height is measured, and indoors the ground probe finds the roof.
                // Only a small lift: the probe sometimes finds something high above the ped (the
                // roof beside the Harbor spot, 3.7 m up), which left every later model hanging in
                // the air in a falling pose (2026-12-11, after a coast guard model).
                if rt.creator_return.is_none()
                    && let Some(gz) = ground_z_opt
                    && anchor_pos[2] < gz + 0.90
                    && gz + 1.05 - anchor_pos[2] <= CREATOR_ANCHOR_MAX_LIFT
                {
                    crate::diag_log::log(
                        "creator_anchor_lift",
                        &format!(
                            "z {:.2} -> {:.2} (ground {gz:.2})",
                            anchor_pos[2],
                            gz + 1.05
                        ),
                    );
                    anchor_pos[2] = gz + 1.05;
                    rt.creator_anchor = Some((anchor_pos, cam_heading));
                }
                if rt.creator_frozen_ped != local_ped {
                    // A new ped (each model change) starts a little above the old one; small
                    // offsets stayed under the drift limit below and added up, so after a dozen
                    // models the ped hung in the air. Put every new ped on the anchor.
                    let _ = unsafe {
                        StandaloneWorldSync::teleport_local_ped(
                            title,
                            local_ped,
                            anchor_pos,
                            rt.creator_ped_yaw,
                        )
                    };
                    let _ = unsafe {
                        StandaloneWorldSync::set_local_ped_frozen(title, local_ped, true)
                    };
                    rt.creator_frozen_ped = local_ped;
                    // Re-apply active wardrobe draft immediately whenever the local ped swaps!
                    if rt.creator_preview_appearance.is_some() {
                        rt.creator_preview_dirty = true;
                    }
                }
                StandaloneWorldSync::zero_local_ped_velocity(title, local_ped);
                // Only re-anchor on real drift (pushed away, or falling through unstreamed
                // ground). A 2 cm threshold fought the engine's own ground snap every frame,
                // which showed as the frozen Creator ped twitching.
                let dx = lp.pos[0] - anchor_pos[0];
                let dy = lp.pos[1] - anchor_pos[1];
                let dz = lp.pos[2] - anchor_pos[2];
                if dx * dx + dy * dy > 0.04 || dz.abs() > 0.5 {
                    let _ = unsafe {
                        StandaloneWorldSync::teleport_local_ped(
                            title,
                            local_ped,
                            anchor_pos,
                            rt.creator_ped_yaw,
                        )
                    };
                } else {
                    unsafe {
                        StandaloneWorldSync::set_local_ped_heading(
                            title,
                            local_ped,
                            rt.creator_ped_yaw,
                        );
                    }
                }
                tick_wardrobe_sweep(&mut rt, title, local_ped, lp.ped_model);
                tick_model_sweep(&mut rt, title, local_ped, lp.ped_model);
                tick_stage_scout(&mut rt, title);
                if rt.creator_preview_dirty
                    && let Some(preview_app) = rt.creator_preview_appearance.clone()
                {
                    let ok = unsafe {
                        rt.world_sync.apply_local_ped_preview_appearance(
                            title,
                            local_ped,
                            anchor_pos,
                            &preview_app,
                        )
                    };
                    crate::diag_log::log(
                        "metaped_apply",
                        &format!(
                            "ok={ok} hair={} beard={} top={} pants={} shoes={} acc={}",
                            preview_app.hair_style,
                            preview_app.beard_style,
                            preview_app.top_drawable,
                            preview_app.pants_drawable,
                            preview_app.shoes_drawable,
                            preview_app.accessories_drawable
                        ),
                    );
                    rt.creator_preview_dirty = false;
                }
                let _ = rt.world_sync.tick_wardrobe(title);
                // The female body is shorter: aim the face close-up lower so her face sits in
                // the middle of the shot like the male faces (it was in the bottom third).
                let mut cam_anchor = anchor_pos;
                if rt.creator_face_zoom
                    && crate::metaped_wardrobe::model_gender(lp.ped_model)
                        == crate::metaped_wardrobe::WardrobeGender::Female
                {
                    cam_anchor[2] -= CREATOR_FEMALE_FACE_DROP;
                }
                let frame =
                    build_creator_camera_frame(cam_anchor, cam_heading, rt.creator_face_zoom);
                CREATOR_CAM_FOCUS.store(
                    creator_camera_focus_distance(rt.creator_face_zoom).to_bits(),
                    Ordering::Relaxed,
                );
                set_creator_camera_override(Some(frame));
                tick_creator_cam_debug(rt.creator_face_zoom);
                rt.world_sync.set_creator_lighting(true);
            } else {
                rt.world_sync.set_creator_lighting(false);
                if rt.creator_frozen_ped != 0 {
                    let _ = unsafe {
                        StandaloneWorldSync::set_local_ped_frozen(title, local_ped, false)
                    };
                    rt.creator_frozen_ped = 0;
                }
                if rt.creator_anchor.is_some() {
                    rt.creator_anchor = None;
                    rt.creator_face_zoom = false;
                    set_creator_camera_override(None);
                    if let Some(back) = rt.creator_return.take() {
                        // The Creator only opens for a new character: land it at the server's
                        // join spawn, else outside the airport terminal, else back where it was.
                        // With a deferred creator the gamemode placed the player before the
                        // Creator opened (the spawn they picked): that spot wins.
                        let slot = rt.transport.local_player_id().map_or(0, PlayerId::raw);
                        let picked = rt
                            .last_server_placement
                            .filter(|_| creator_deferred_by_server(&rt));
                        let (pos, heading) = picked
                            .or(rt.server_join_spawn)
                            .or(americasm_proto::new_character_landing(slot))
                            .unwrap_or(back);
                        let ok = unsafe {
                            StandaloneWorldSync::teleport_local_ped(title, local_ped, pos, heading)
                        };
                        rt.session_placement = None;
                        // The landing spot may not have streamed in yet: hold the player there
                        // until the ground has loaded, as for a server teleport.
                        if ok {
                            // The client's own move: the story-move keeper must not undo it.
                            rt.move_keeper.accept(pos, false, now);
                            start_landing_guard(&mut rt, title, pos, heading, now);
                            // A spot next to the base can push the player up onto a roof: then
                            // they go to the base spot, which is proven clear.
                            let fallback = americasm_proto::NEW_CHARACTER_SPAWN
                                .filter(|b| picked.is_none() && rt.server_join_spawn.is_none() && b.0 != pos);
                            if let Some(guard) = rt.landing_guard.as_mut() {
                                guard.fallback = fallback;
                            }
                        }
                        crate::diag_log::log(
                            "creator_landing",
                            &format!(
                                "ok={ok} pos=[{:.1},{:.1},{:.1}] hdg={heading:.2} join_spawn={}",
                                pos[0],
                                pos[1],
                                pos[2],
                                rt.server_join_spawn.is_some()
                            ),
                        );
                    }
                    crate::diag_log::log("creator_closed", "unfrozen=true cam_released=true");
                }
            }
        } else {
            set_creator_camera_override(None);
            rt.world_sync.set_creator_lighting(false);
        }

        tick_photo_mode(&mut rt, title, local_ped, local_state.as_ref(), now);
        tick_staff_modes(&mut rt, title, local_ped, local_state.as_ref(), now);
        tick_weapon_drops(&mut rt, title, local_ped, local_state.as_ref(), now);
        tick_capture_key(&mut rt, title, local_state.as_ref());
        flush_cam_trace();

        if now.saturating_duration_since(rt.last_health_log) >= Duration::from_secs(30) {
            rt.last_health_log = now;
            let clock = rt.transport.render_clock();
            let (render_delay_ms, jitter_ms, render_clock_snaps) =
                (clock.delay_ms(), clock.jitter_ms(), clock.snap_count());
            let report = crate::net_feel::NetFeelReport {
                frames: rt.frame_times.take_percentiles(),
                interp: rt.transport.take_interp_stats(),
                world: rt.world_sync.take_feel_stats(),
                render_delay_ms,
                jitter_ms,
                render_clock_snaps,
                rtt_ms: rt.transport.rtt_ms(),
                loss_pct: rt.transport.packet_loss_pct(),
            };
            crate::diag_log::log("net_feel", &report.line());
            if let Some(walk) = report.ped_walk_line() {
                crate::diag_log::log("net_feel_ped", &walk);
            }
            // One log line holds at most 512 characters: the main thread's part (tick, lua,
            // wsync) goes on its own line so it is never cut off.
            let perf = crate::perf_stats::take_report_line();
            match perf.split_once(" | tick_ms") {
                Some((render, main)) => {
                    crate::diag_log::log("perf_30s", render);
                    crate::diag_log::log("perf_30s_main", &format!("tick_ms{main}"));
                }
                None => crate::diag_log::log("perf_30s", &perf),
            }
            crate::diag_log::log(
                "health_30s",
                &format!(
                    "fps={} ping_ms={} peers={} vehs={} proto={} world_ready={} creator={} keys_gated={} wallet={}/{}",
                    crate::overlay_d3d12::current_fps(),
                    rt.transport.rtt_ms(),
                    rt.transport.remote_players().len(),
                    rt.transport.vehicles().len(),
                    rt.protocol_mode_label(),
                    rt.world_ready,
                    crate::overlay_d3d12::is_creator_open(),
                    crate::input_gate::ASYNC_KEYS_GATED.load(Ordering::Relaxed),
                    crate::story_purge::captured_currency_count(),
                    crate::story_purge::hidden_currency_widgets_count(),
                ),
            );
        }
    }

    tick_mark(line!());
    // Detect local weapon fire (via `weapon_fire_event_site` hook or fallback trigger edge)
    // and emit `ReliableMsg::WeaponFire(WeaponFireEvent)` to server `LagCompensator`.
    // Strictly suppressed whenever Chat, F8 Console, focused NUI, or Pause Menu has focus!
    // Photo mode is a camera of ours: game controls, resource keys and shots wait until it ends.
    let input_suppressed_now = crate::overlay_d3d12::is_gameplay_input_suppressed()
        || rt.photo.is_some()
        || rt.staff.owns_camera();
    if input_suppressed_now {
        PENDING_LOCAL_SHOTS.store(0, Ordering::Release);
        rt.prev_fire_key_down = false;
    }
    tick_mark(line!());
    // Save-free boot skips the title's "press A" engage: attach the keyboard pad to user 0.
    if rt.world_ready {
        let foreground = game_window_is_foreground();
        // SAFETY: `title` is the running image and its save-free boot RVAs; script tick thread.
        unsafe {
            rt.boot_engage
                .tick(title.base, &title.save_free_boot, foreground, now);
        }
        // The handed-over keyboard pad keeps a stale "forward": without this the character can
        // walk on its own (often after a teleport) until the player holds a move key.
        if rt.boot_engage.take_just_engaged() {
            rt.pad_watch.start();
        }
        let speed = local_state
            .as_ref()
            .filter(|lp| lp.seat_idx < 0 && lp.vel[2].abs() < 1.0)
            .map_or(0.0, |lp| lp.vel[0].hypot(lp.vel[1]));
        let walking = speed > 0.5 && !rt.local_downed;
        // A gamepad on user 0 walks with no key held: leave it alone.
        let keyboard_only = title
            .save_free_boot
            .g_input_device_mgr
            .and_then(|rva| crate::boot_engage::user0_device_count(title.base + rva))
            == Some(1);
        match rt.pad_watch.step(
            crate::sprint_assist::player_move_key_down(),
            walking,
            foreground && !input_suppressed_now && keyboard_only,
            now,
        ) {
            crate::boot_engage::PadWatchAction::None => {}
            crate::boot_engage::PadWatchAction::Tap => {
                crate::sprint_assist::tap_forward_once();
                crate::diag_log::log(
                    "pad_watch",
                    &format!("phantom walk speed={speed:.2} tap={}", rt.pad_watch.taps()),
                );
            }
            crate::boot_engage::PadWatchAction::Stopped => {
                crate::diag_log::log("pad_watch", "phantom walk stopped");
            }
        }
        // A full-body emote ends when the player walks off (upper-body ones play on).
        let local_pid = rt.transport.local_player_id().unwrap_or(PlayerId::NONE);
        if local_pid.is_valid()
            && rt
                .world_sync
                .active_emote_flags(local_pid)
                .is_some_and(|f| f & EMOTE_UPPER_BODY == 0)
            && local_state.as_ref().is_some_and(|lp| lp.seat_idx < 0)
            && foreground
            && !input_suppressed_now
            && crate::sprint_assist::player_real_move_key_down()
        {
            stop_local_emote(&mut rt, local_pid);
            crate::diag_log::log("emote_local", "stopped by a move key");
        }
    }
    tick_mark(line!());
    // No Space tap train: with the movement context reset above, holding Shift sprints as in
    // singleplayer, and the train only made the player hop. Space stays a plain jump.
    crate::sprint_assist::set_allowed(false);
    tick_mark(line!());
    // UI owns the keyboard (chat, console, Creator, browser, focused NUI): the game's own
    // pause menu is not UI of ours, so it keeps its keys.
    let (_, nui_owns_keys, overlay_owns_keys) =
        crate::overlay_d3d12::gameplay_input_suppression_reasons();
    if let Some(vk) = rt.photo_release_vk
        && !photo_key_down(vk)
    {
        rt.photo_release_vk = None;
    }
    crate::input_gate::set_gated(
        nui_owns_keys
            || overlay_owns_keys
            || rt.photo.is_some()
            || rt.photo_release_vk.is_some()
            || rt.staff.owns_camera(),
    );
    if !input_suppressed_now
        && let Some(ref lp) = local_state
        && rt.world_ready
        && !rt.local_downed
        && rt.transport.status() == ConnectionStatus::Connected
        && let Some(local_pid) = rt.transport.local_player_id()
    {
        let hooked_shots = PENDING_LOCAL_SHOTS.swap(0, Ordering::AcqRel);
        // Guns fire through the engine's fire call (hooked); fists and melee weapons do not, so
        // a weapon goes the click way until the hook has seen it fire.
        let held = normalize_weapon_hash(lp.weapon_hash);
        // WPN-01: Never transmit shots or consume ammo for ungranted archetype weapons.
        if !crate::world_sync::weapon_allowed(held, &rt.granted_weapons) {
            rt.prev_fire_key_down = false;
        } else {
        // A firearm with the hook in: only the engine's own fire is a shot. A click it did not
        // fire on (gun not raised, reloading, empty) hit the other player for real (12:15Z).
        let hook_knows_weapon = rt.weapon_fire_hook.is_some()
            && (rt.hook_fired_weapons.contains(&held)
                || americasm_proto::game_weapons::is_firearm(held));
        let mut hooked_shots = hooked_shots;
        if hooked_shots > 0 && held != 0 && rt.hook_fired_weapons.insert(held) {
            crate::diag_log::log("weapon_fire_hook_learned", &format!("weapon=0x{held:08x}"));
            // The click way already sent this gun's first round.
            if rt
                .last_local_shot_at
                .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(250))
            {
                hooked_shots = 0;
            }
        }
        // A rod, binoculars or flashlight in the hand is no weapon: its click is not a punch.
        let fallback_fire =
            if !hook_knows_weapon && !americasm_proto::game_weapons::is_handheld_item(held) {
                let fire_down = poll_local_fire_input();
                let edge = fire_down && !rt.prev_fire_key_down;
                rt.prev_fire_key_down = fire_down;
                edge && rt
                    .last_local_shot_at
                    .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(85))
            } else {
                false
            };
        if hooked_shots > 0 || fallback_fire {
            if hooked_shots > 0 {
                let item = americasm_proto::game_weapons::game_item_for(held);
                if let Some(total) = rt.weapon_ammo_ledger.get_mut(&item) {
                    *total = total.saturating_sub(i32::try_from(hooked_shots).unwrap_or(1));
                }
            }
            rt.last_local_shot_at = Some(now);
            rt.local_shot_seq = rt.local_shot_seq.wrapping_add(1).max(1);
            let weapon_hash = normalize_weapon_hash(lp.weapon_hash);
            let close_range = americasm_proto::game_weapons::is_close_range(weapon_hash);
            let max_range = if close_range { 3.0 } else { 250.0 };
            let (render_ms, remote_snap) =
                crate::world_sync::build_rendered_shot_targets(&mut rt.transport);
            let camera = crate::overlay_d3d12::read_live_camera_snapshot(
                title.base,
                &title.world_3d_sync,
                false,
            )
            .map(|c| (c.cam_pos, c.cam_fwd));
            let plan = crate::world_sync::plan_local_shot(
                lp.pos,
                lp.heading,
                weapon_hash,
                camera,
                max_range,
                &remote_snap,
            );
            let (origin, dir, hit) = (plan.origin, plan.dir, plan.hit);
            let seq = rt.local_shot_seq;
            if seq <= 50 || seq.is_multiple_of(10) {
                let clip = (hooked_shots > 0)
                    .then(|| read_weapon_clip_ammo(LAST_LOCAL_FIRE_WEAPON.load(Ordering::Relaxed)))
                    .flatten();
                crate::diag_log::log(
                    "shot_sent",
                    &format!(
                        "seq={seq} weapon=0x{weapon_hash:08x} aim={} dir=[{:.2},{:.2},{:.2}] target={} hooked={hooked_shots} clip={} hook_calls={} hook_dry={}",
                        if plan.camera_aim { "camera" } else { "body" },
                        dir[0],
                        dir[1],
                        dir[2],
                        hit.map_or(0, |(pid, _, _)| pid.raw()),
                        clip.map_or_else(|| "-".to_owned(), |c| c.to_string()),
                        FIRE_HOOK_CALLS.load(Ordering::Relaxed),
                        FIRE_HOOK_DRY.load(Ordering::Relaxed),
                    ),
                );
            }
            // Another player's car in the way (copies of their cars can't take damage here):
            // the server forwards the hit to whoever drives it.
            let player_dist = hit.map_or(f32::INFINITY, |(_, hpos, _)| {
                (0..3).map(|k| (hpos[k] - origin[k]).powi(2)).sum::<f32>().sqrt()
            });
            let car_hit = rt
                .transport
                .vehicles()
                .values()
                .filter(|v| {
                    v.owner != local_pid
                        && v.seat_occupants.iter().all(|&(_, pid)| pid != local_pid)
                })
                .filter_map(|v| {
                    americasm_proto::vehicle_shot::ray_hits_car(
                        origin,
                        dir,
                        max_range,
                        v.pos,
                        v.rot_quat,
                    )
                    .map(|(t, local)| (t, v.net_id, local))
                })
                .min_by(|a, b| a.0.total_cmp(&b.0));
            let hit = match car_hit {
                Some((t, net_id, local_hit)) if t < player_dist => {
                    let _ = rt.transport.send_vehicle_shot(
                        &americasm_proto::vehicle_shot::VehicleShotWire {
                            net_id,
                            attacker: local_pid,
                            weapon_hash,
                            local_hit,
                            body: 0.0,
                            engine: 0.0,
                            tyre: None,
                        },
                    );
                    if seq <= 50 || seq.is_multiple_of(10) {
                        crate::diag_log::log(
                            "shot_car",
                            &format!(
                                "seq={seq} car={} local=[{:.2},{:.2},{:.2}] dist={t:.1}",
                                net_id.raw(),
                                local_hit[0],
                                local_hit[1],
                                local_hit[2]
                            ),
                        );
                    }
                    // The car stops the bullet before any player behind it.
                    None
                }
                _ => hit,
            };
            let (claimed_target, claimed_hit_pos, headshot) = match hit {
                Some((tid, hpos, hs)) => (Some(tid), hpos, hs),
                None => (None, [0.0; 3], false),
            };
            let client_time_ms = crate::world_sync::shot_view_time_ms(
                render_ms,
                rt.transport.estimated_server_time_ms(),
            );
            let fire_ev = WeaponFireEvent {
                shooter_id: local_pid,
                shot_seq: rt.local_shot_seq,
                client_time_ms,
                weapon_hash,
                origin,
                dir,
                claimed_target,
                claimed_hit_pos,
                headshot,
            };
            let _ = rt.transport.send_weapon_fire(&fire_ev);
        }
        }
    }

    tick_mark(line!());
    // Bug #2: Cleanly reset local ped state (weapons, vehicle seat, position, health, freeze)
    // after `end_session_state()` before any state is transmitted to a new server.
    let mut ran_local_session_reset = false;
    if rt.world_ready && in_play && rt.pending_local_session_reset && local_ped != 0 {
        rt.pending_local_session_reset = false;
        ran_local_session_reset = true;
        let (base, ext, cv) = (title.base, &title.extended_sync, &title.combat_veh_sync);
        let ped_handle = read_u32_safe(local_ped + ENTITY_HANDLE_OFF).unwrap_or(0);

        // (a) Strip all local ped weapons (native REMOVE_ALL_PED_WEAPONS + HIDE_PED_WEAPONS +
        //     AOB ammo zero + clip strip + unarmed equip) and clear weapon tracking.
        let body_items = unsafe { crate::world_sync::engine_owned_weapons(base, cv, local_ped) };
        let stripped_count = body_items.len();
        for w in &body_items {
            let _ = unsafe {
                crate::world_sync::engine_give_item(base, cv, local_ped, w.hash, 0, false)
            };
        }
        if ped_handle != 0 {
            let _ = unsafe {
                crate::world_sync::engine_strip_active_weapon_clip(base, cv, ped_handle)
            };
        }
        if let Some(guid) = unsafe { crate::world_sync::entity_ptr_to_native_guid(base, cv, local_ped) } {
            let mut rm_args = crate::native_hashes::args_remove_all_ped_weapons(guid, true);
            let _ = unsafe {
                crate::native_invoker::invoke_sync_optional(
                    crate::native_hashes::REMOVE_ALL_PED_WEAPONS,
                    &mut rm_args,
                )
            };
            let mut hide_args = crate::native_hashes::args_hide_ped_weapons(guid, 2, true);
            let _ = unsafe {
                crate::native_invoker::invoke_sync_optional(
                    crate::native_hashes::HIDE_PED_WEAPONS,
                    &mut hide_args,
                )
            };
        }
        let _ = unsafe { engine_equip_ped_weapon(base, cv, local_ped, 0) };
        crate::world_sync::set_local_gadget(0);
        rt.owned_weapons.clear();
        rt.owned_weapons_read_at = None;
        rt.held_weapon = 0;
        rt.granted_weapons.clear();
        rt.weapon_ammo_ledger.clear();
        rt.pending_local_weapon = None;
        rt.pending_body_loadout_sync = false;

        // (b) Eject local ped from any Server-A vehicle and teleport to a clean spawn point.
        let had_veh = local_veh_ptr.is_some();
        if let Some(veh_ptr) = local_veh_ptr.take() {
            let _ = unsafe {
                rt.world_sync
                    .unseat_local_ped(base, ext, cv, local_ped, veh_ptr, now)
            };
            synced_ptr_nid = None;
        }
        let (spawn_pos, spawn_heading) = rt
            .server_join_spawn
            .or(americasm_proto::NEW_CHARACTER_SPAWN)
            .unwrap_or((DEFAULT_SAVEFREE_SPAWN_POS, 0.0));
        let tp_ok = unsafe {
            StandaloneWorldSync::teleport_local_ped(title, local_ped, spawn_pos, spawn_heading)
        };
        if tp_ok {
            start_landing_guard(&mut rt, title, spawn_pos, spawn_heading, now);
        }
        // A teleport is not always applied (still seated, or a model swap recreates the ped
        // where it was): check on the next ticks that the old server's spot was really left.
        rt.session_placement = Some(crate::session_switch::SessionPlacement::new(
            spawn_pos,
            spawn_heading,
            now,
        ));

        // (c) Restore full health, clear downed/ragdoll, and unfreeze.
        rt.local_health = SERVER_FULL_HEALTH;
        rt.local_health_server = SERVER_FULL_HEALTH;
        rt.local_downed = false;
        rt.env_death_at = None;
        rt.pending_local_health = None;
        rt.reset_downed_timers();
        unsafe {
            let _ = engine_set_ped_downed(base, cv, local_ped, false);
            if rt.downed_frozen_ped != 0 || engine_is_ped_dead_or_fatal(base, cv, local_ped) {
                let _ = crate::world_sync::engine_revive_ped(base, ext, cv, local_ped);
            }
            let _ = engine_set_ped_health(base, cv, local_ped, SERVER_FULL_HEALTH, false);
            let _ = StandaloneWorldSync::set_local_ped_frozen(title, local_ped, false);
        }
        crate::diag_log::log(
            "local_session_reset",
            &format!(
                "stripped_weapons={stripped_count} ejected_veh={had_veh} tp_ok={tp_ok} spawn=[{:.1},{:.1},{:.1}]",
                spawn_pos[0], spawn_pos[1], spawn_pos[2]
            ),
        );
    }

    if !ran_local_session_reset
        && rt.world_ready
        && in_play
        && local_ped != 0
        && let Some(mut placement) = rt.session_placement.take()
    {
        let pos = crate::world_sync::read_entity_pos(local_ped)
            .or(local_state.as_ref().map(|lp| lp.pos))
            .unwrap_or([f32::NAN; 3]);
        match placement.step(pos, local_veh_ptr.is_some(), now) {
            crate::session_switch::PlacementAction::Hold => rt.session_placement = Some(placement),
            crate::session_switch::PlacementAction::Retry => {
                let (base, ext, cv) = (title.base, &title.extended_sync, &title.combat_veh_sync);
                let seated = local_veh_ptr.is_some();
                if let Some(veh_ptr) = local_veh_ptr.take() {
                    let _ = unsafe {
                        rt.world_sync
                            .unseat_local_ped(base, ext, cv, local_ped, veh_ptr, now)
                    };
                    synced_ptr_nid = None;
                }
                let tp_ok = unsafe {
                    StandaloneWorldSync::teleport_local_ped(
                        title,
                        local_ped,
                        placement.target,
                        placement.heading,
                    )
                };
                if tp_ok {
                    start_landing_guard(&mut rt, title, placement.target, placement.heading, now);
                }
                crate::diag_log::log(
                    "session_placement_retry",
                    &format!(
                        "n={} seated={seated} tp_ok={tp_ok} at=[{:.1},{:.1},{:.1}] spot=[{:.1},{:.1},{:.1}]",
                        placement.retries(),
                        pos[0],
                        pos[1],
                        pos[2],
                        placement.target[0],
                        placement.target[1],
                        placement.target[2]
                    ),
                );
                rt.session_placement = Some(placement);
            }
            action => crate::diag_log::log(
                "session_placement_done",
                &format!(
                    "placed={} retries={} at=[{:.1},{:.1},{:.1}]",
                    action == crate::session_switch::PlacementAction::Done,
                    placement.retries(),
                    pos[0],
                    pos[1],
                    pos[2]
                ),
            ),
        }
    }

    if !ran_local_session_reset
        && rt.session_placement.is_none()
        && should_send_local_state(
            rt.world_ready,
            rt.transport.status(),
            rt.pending_despawn_all,
            rt.pending_local_session_reset,
        )
        && let Some(ref mut state) = local_state
        && let Some(report) = rt.prepare_local_frame(state, local_veh_ptr, synced_ptr_nid, now)
    {
        let local_pid = state.player_id;

        let in_veh = (state.flags & player_flags::IN_VEHICLE) != 0;
        // A ped pushing into a wall or a door keeps its walk velocity while it stands still;
        // the other players' copy then ran off to find a way round. Send what it really does.
        if in_veh {
            rt.reset_foot_motion();
        } else {
            let (vel, anchor) =
                crate::world_sync::blocked_foot_velocity(state.pos, state.vel, rt.foot_anchor, now);
            if vel != state.vel && !rt.foot_blocked_logged {
                rt.foot_blocked_logged = true;
                crate::diag_log::log(
                    "local_vel_blocked",
                    &format!(
                        "engine_vel=[{:.2},{:.2}] pos=[{:.2},{:.2},{:.2}]",
                        state.vel[0], state.vel[1], state.pos[0], state.pos[1], state.pos[2]
                    ),
                );
            } else if vel == state.vel {
                rt.foot_blocked_logged = false;
            }
            rt.foot_anchor = Some(anchor);
            state.vel = vel;
        }
        match report {
            LocalVehicleReport::Drive {
                veh_net_id,
                cur_ptr,
            } => {
                let half = state.veh_heading * 0.5;
                let remote_snap: Vec<(PlayerId, PlayerState)> = rt
                    .transport
                    .remote_players()
                    .iter()
                    .filter_map(|(&pid, rp)| rp.latest_state().map(|s| (pid, s.clone())))
                    .collect();
                let seat_occupants =
                    build_vehicle_seat_occupants(veh_net_id, local_pid, 0, &remote_snap);
                let locked = veh_net_id.is_valid()
                    && matches!(
                        rt.transport
                            .get_state_bag(BagTarget::Entity(veh_net_id), "veh:locked"),
                        Some(BagValue::Bool(true))
                    );
                let mut vflags = 0;
                if locked {
                    vflags |= vehicle_flags::LOCKED;
                }
                // Headlights and high beams as the driver's game shows them, so other players
                // see them too (their games apply them in `engine_apply_vehicle_visuals`).
                // The game's own light state cannot be read, so the client follows the headlight
                // control and script light calls on this car.
                if let Some(p) = local_veh_ptr {
                    // SAFETY: script tick thread; `p` is the live car the local player drives.
                    let guid = unsafe {
                        crate::world_sync::entity_ptr_to_native_guid(
                            title.base,
                            &title.combat_veh_sync,
                            p,
                        )
                    };
                    let mut lights = DRIVER_LIGHTS.lock().unwrap_or_else(|e| e.into_inner());
                    let lights = lights.get_or_insert_default();
                    vflags |= lights.step(p, guid.map(|g| g.0));
                    if lights.key_changed_indicators() {
                        // SAFETY: script tick thread; `p` is the live car the player drives.
                        unsafe {
                            crate::world_sync::apply_vehicle_indicators_native(
                                title.base,
                                &title.combat_veh_sync,
                                p,
                                vflags,
                            );
                        }
                    }
                    if lights.engine_on() {
                        vflags |= vehicle_flags::ENGINE_ON;
                    }
                } else {
                    vflags |= vehicle_flags::ENGINE_ON;
                }
                // Full orientation (pitch and roll on slopes and in turns) and velocities measured
                // from successive poses, so observers can dead-reckon and the server can relay
                // the car as of each broadcast instant.
                let rot_quat = local_veh_ptr
                    .and_then(read_entity_rotation_quat)
                    .unwrap_or([0.0, 0.0, half.sin(), half.cos()]);
                let (vel, ang_vel) = rt
                    .local_veh_motion
                    .as_ref()
                    .map_or((state.vel, [0.0; 3]), |m| {
                        m.velocities_to(cur_ptr, now, state.veh_pos, rot_quat, state.vel)
                    });
                rt.local_veh_motion = Some(LocalVehicleMotion {
                    ptr: cur_ptr,
                    at: now,
                    pos: state.veh_pos,
                    rot_quat,
                    vel,
                    ang_vel,
                });
                // Front-wheel angle, so other players see the wheels turn.
                let steer_angle = local_veh_ptr
                    .and_then(|p| {
                        // SAFETY: script tick thread; `p` is the live car the local player drives.
                        unsafe { read_vehicle_steer_angle(title.base, &title.combat_veh_sync, p) }
                    })
                    .unwrap_or(0.0);
                // SAFETY: script tick thread; `p` is the live car the local player drives.
                if local_veh_ptr.is_some_and(|p| unsafe {
                    crate::vehicle_horn::read_horn(title.base, &title.combat_veh_sync, p)
                }) {
                    vflags |= vehicle_flags::HORN;
                }
                let inputs = local_veh_ptr.and_then(|p| {
                    // SAFETY: as above.
                    unsafe {
                        crate::vehicle_inputs::read_driver_inputs(
                            title.base,
                            &title.combat_veh_sync,
                            p,
                        )
                    }
                });
                // Brake lights while the driver brakes; receivers light them with the light bits.
                if inputs.is_some_and(|i| i.brake >= BRAKE_LIGHT_MIN) {
                    vflags |= vehicle_flags::BRAKE_LIGHTS;
                }
                // What the car's own light keys show wins where the read is resolved: the
                // player's indicator keys and hazards, AI and script lights, and the game's
                // handbrake rule for brake lights.
                if let Some(keys) = local_veh_ptr.and_then(|p| {
                    // SAFETY: script tick thread; `p` is the live car the local player drives.
                    unsafe {
                        crate::world_sync::read_vehicle_light_keys(
                            title.base,
                            &title.combat_veh_sync,
                            p,
                        )
                    }
                }) {
                    vflags = (vflags & !crate::world_sync::LIGHT_KEY_FLAGS) | keys;
                }
                let veh_state = VehicleState {
                    net_id: veh_net_id,
                    owner: local_pid,
                    model: state.veh_model,
                    pos: state.veh_pos,
                    rot_quat,
                    vel,
                    ang_vel,
                    steer_angle,
                    flags: vflags,
                    seat_occupants,
                    inputs,
                };
                let _ = rt.transport.send_vehicle_state_at(&veh_state, state.tick_ms);
            }
            LocalVehicleReport::Park => {
                // Let the server persist the last driven pose as a stationary car.
                if let Some(parked) = rt.take_parked_vehicle(local_pid) {
                    let _ = rt.transport.send_vehicle_state_at(&parked, state.tick_ms);
                }
            }
            LocalVehicleReport::Skip => {}
        }
        // Behind the loading screen (world, spawn hold): other players wait to show us (#164).
        let loading = !rt.entered_world_notified;
        if loading {
            state.flags |= player_flags::LOADING;
        }
        let _ = rt.transport.send_local_state(state);
        state.flags &= !player_flags::LOADING;
    }

    tick_mark(line!());
    // Standalone AOB-resolved remote-ped, remote-vehicle 6-DOF, and server clock/weather sync!
    if rt.world_ready && in_play {
        if rt.pending_despawn_all {
            rt.pending_despawn_all = false;
        rt.pending_local_session_reset = false;
            for (_, native_handle) in rt.script_to_native_blips.drain() {
                mp_blip_allowlist_remove(native_handle);
                // SAFETY: running on main script tick thread with valid `title`.
                let _ = unsafe {
                    engine_remove_native_blip(title.base, &title.world_3d_sync, native_handle)
                };
            }
            mp_blip_allowlist_clear();
            crate::discovery::bump_page_cache_epoch();
            // SAFETY: running on main script tick thread with valid `title`.
            // A ped just taken out of its seat, and its vehicle, are deleted a few frames later,
            // so this runs again on the next frames until nothing is left waiting.
            // The next server may already be connected (switched from the pause menu) and its
            // Creator may have queued our model swap this tick: that swap is not old-session state.
            let next_session_swap = if rt.transport.status() == ConnectionStatus::Connected {
                rt.world_sync.take_pending_local_swap()
            } else {
                None
            };
            let (avatars, vehicles) = rt.world_sync.tracked_counts();
            let finished = unsafe { rt.world_sync.despawn_all(title, local_ped, local_veh_ptr) };
            if !finished {
                rt.pending_despawn_all = true;
            }
            crate::diag_log::log(
                "session_teardown",
                &format!(
                    "avatars={avatars} vehicles={vehicles} finished={finished} next_session={}",
                    next_session_swap.is_some()
                        || rt.transport.status() == ConnectionStatus::Connected
                ),
            );
            if let Some(swap) = next_session_swap {
                rt.world_sync.restore_pending_local_swap(swap);
            }
        } else if rt.transport.status() == ConnectionStatus::Connected
            && let Some(ref lp) = local_state
        {
            let rt_ref = &mut *rt;
            // Capture the clock once: UI and script work may stall before
            // the vehicle pass. Both passengers and cars need the same frame.
            let render_ms = rt_ref.transport.render_server_time_ms();
            let remote_peds = &mut rt_ref.scratch_remote_peds;
            remote_peds.clear();
            if !crate::overlay_d3d12::is_creator_open() {
                rt_ref
                    .transport
                    .sample_remote_players_at(render_ms, |pid, ist, peer| {
                        // Someone making their character stays private, frozen on the Creator
                        // stage, and someone still loading in shows once they are in (#164).
                        if americasm_proto::hidden_from_others(ist.pos, ist.flags) {
                            return;
                        }
                        remote_peds.push((
                            pid,
                            PlayerState {
                                player_id: ist.player_id,
                                // The compact packet carries the low 32 bits of server time.
                                tick_ms: peer.latest_server_time_ms() as u32,
                                pos: ist.pos,
                                heading: ist.heading,
                                vel: ist.vel,
                                ped_model: ist.ped_model,
                                weapon_hash: ist.weapon_hash,
                                flags: ist.flags,
                                veh_net_id: ist.veh_net_id,
                                veh_model: ist.veh_model,
                                veh_pos: ist.veh_pos,
                                veh_heading: ist.veh_heading,
                                seat_idx: ist.seat_idx,
                                ..PlayerState::default()
                            },
                        ));
                    });
            }
            rt_ref
                .transport
                .copy_world_vehicles(&mut rt_ref.scratch_remote_vehs);
            let control_env = rt_ref.config.switches.server_controls_time_weather;

            // Script blips (`AddBlipForCoord`, `AddBlipForEntity`, `AddBlipForRadius` and the
            // blip setters) as the game's own map blips, protected by `MP_BLIP_ALLOWLIST`;
            // falls back to 2D radar blips if the native blip AOBs are absent.
            let script_blips = rt_ref.resources.active_blips();
            let local_pos = (lp.player_id.0, lp.pos);
            let remote_pos = &rt_ref.scratch_remote_peds;
            let player_pos = |pid: u16| {
                if pid == local_pos.0 {
                    return Some(local_pos.1);
                }
                remote_pos
                    .iter()
                    .find(|(p, _)| p.0 == pid)
                    .map(|(_, st)| st.pos)
            };
            let world_vehs = &rt_ref.scratch_remote_vehs;
            let local_veh = (lp.veh_net_id.0, lp.veh_pos);
            let vehicle_pos = |net: u32| {
                if net == local_veh.0 && lp.flags & player_flags::IN_VEHICLE != 0 {
                    return Some(local_veh.1);
                }
                world_vehs
                    .iter()
                    .find(|(id, _)| id.0 == net)
                    .map(|(_, st)| st.pos)
            };
            // SAFETY: running on main script tick thread with valid `title`.
            let fallback_radar_blips = unsafe {
                rt_ref.script_blip_sync.reconcile(
                    title.base,
                    &title.world_3d_sync,
                    &mut rt_ref.script_to_native_blips,
                    &script_blips,
                    &player_pos,
                    &vehicle_pos,
                )
            };

            // Expire inactive remote voice speakers (> 450 ms since last voice frame).
            rt_ref.active_speakers.retain(|_, activity| {
                now.saturating_duration_since(activity.last) <= Duration::from_millis(450)
            });
            // Talking mouths: the engine's talking face on everyone heard in voice chat, and on
            // our own ped while push-to-talk sends.
            let local_talking = rt_ref.voice_ptt
                && rt_ref
                    .voice
                    .as_ref()
                    .is_some_and(|v| v.status().capture_live);
            let local_face = read_u32_safe(local_ped + ENTITY_HANDLE_OFF)
                .filter(|_| in_play)
                .map(|h| (h, local_talking));
            // SAFETY: main script tick thread with a valid `title`.
            unsafe {
                rt_ref.world_sync.apply_voice_faces(
                    title.base,
                    &title.combat_veh_sync,
                    &rt_ref.active_speakers,
                    local_face,
                    now,
                );
            }

            let mut pending_hud = None;
            if crate::overlay_d3d12::is_overlay_active() {
                if !rt_ref.entered_world_notified && rt_ref.join_ready {
                    rt_ref.entered_world_notified = true;
                    crate::process_audio::set_muted(false);
                    crate::overlay_d3d12::notify_entered_world();
                }
                let sum = rt_ref.transport.summary();
                let (cash, bank) = sum
                    .local_player_id
                    .map(|pid| read_local_economy_balances(&rt_ref.transport, pid))
                    .unwrap_or((None, None));
                let peers = rt_ref
                    .transport
                    .remote_players()
                    .iter()
                    .map(|(&pid, rp)| (pid.raw(), rp.nickname.clone()))
                    .collect();
                // Rings lie on the ground: each marker's ground is probed once, here on the
                // game's script thread (the same probe the Creator uses).
                let ground_probe = title.save_free_boot.world_find_ground_z;
                let game_base = title.base;
                let markers_now = std::time::Instant::now();
                // The local player's feet, while upright on foot (ped origin is 1 m up).
                let upright =
                    player_flags::IN_VEHICLE | player_flags::DEAD | player_flags::CROUCHING;
                let feet = (lp.flags & upright == 0).then(|| {
                    [
                        lp.pos[0],
                        lp.pos[1],
                        lp.pos[2] - crate::marker_ground::PED_ORIGIN_ABOVE_GROUND_M,
                    ]
                });
                // Markers behind walls fade out: the engine's line probe from the camera.
                let los_probe = crate::marker_los::LineProbe::from_rvas(
                    title.world_3d_sync.shape_probe_init_line,
                    title.world_3d_sync.shape_probe_run,
                    title.world_3d_sync.shape_probe_release,
                );
                let los_cam = crate::overlay_d3d12::read_live_camera_snapshot(
                    title.base,
                    &title.world_3d_sync,
                    false,
                )
                .map(|c| c.cam_pos);
                let mut los_budget = crate::marker_los::PROBES_PER_TICK;
                let mut world_markers = crate::marker_ground::with_cache(|cache| {
                    let active = rt_ref.resources.active_world_markers();
                    let active_ids: HashSet<u32> = active.iter().map(|m| m.id).collect();
                    cache.retain(|h| active_ids.contains(&h));
                    let mut budget = crate::marker_ground::PROBES_PER_TICK;
                    let world_markers = active
                        .into_iter()
                        .map(|m| {
                            let ground = (m.kind != 1).then(|| {
                                cache.plane_for(
                                    m.id,
                                    m.pos,
                                    m.scale[0].clamp(0.15, 25.0),
                                    m.scale[1].clamp(0.15, 25.0),
                                    lp.pos,
                                    feet,
                                    markers_now,
                                    &mut budget,
                                    |x, y| {
                                        type FindGroundZFn = unsafe extern "C" fn(f32, f32) -> f32;
                                        let rva = ground_probe?;
                                        // SAFETY: game script thread; resolved probe entry.
                                        let f: FindGroundZFn =
                                            unsafe { std::mem::transmute(game_base + rva) };
                                        let gz = unsafe { f(x, y) };
                                        (gz.is_finite() && gz > -200.0 && gz < 2000.0).then_some(gz)
                                    },
                                )
                            });
                            WorldMarkerRender {
                                handle: m.id,
                                kind: m.kind,
                                pos: m.pos,
                                scale: m.scale,
                                color: m.color,
                                draw_dist: m.draw_dist,
                                ground: ground.flatten(),
                                visible: 1.0,
                            }
                        })
                        .collect::<Vec<_>>();
                    for e in cache.take_events() {
                        crate::diag_log::log(
                            "marker_ground",
                            &format!(
                                "marker={} at=[{:.2},{:.2},{:.2}] source={} ground_z={:.2}                                  below_marker={:.2} slope=[{:.3},{:.3}]",
                                e.handle,
                                e.pos[0],
                                e.pos[1],
                                e.pos[2],
                                e.source.as_str(),
                                e.plane.z,
                                e.pos[2] - e.plane.z,
                                e.plane.slope_x,
                                e.plane.slope_y,
                            ),
                        );
                    }
                    world_markers
                });
                rt_ref.projectile_sync.append_markers(markers_now, &mut world_markers);
                if let Some(cam) = los_cam {
                    crate::marker_los::with_cache(|los| {
                        let marker_ids: HashSet<u32> =
                            world_markers.iter().map(|m| m.handle).collect();
                        los.retain(|h| marker_ids.contains(&h));
                        for m in &mut world_markers {
                            let rz = m.scale[2].clamp(0.15, 25.0);
                            let (base_z, top_z) = if m.kind == 1 {
                                (m.pos[2] + rz * 0.4, m.pos[2] + rz * 1.4)
                            } else {
                                let z = m.ground.map_or(m.pos[2], |g| g.z)
                                    + crate::marker_los::BASE_LIFT_M;
                                (z, z + rz.max(1.0))
                            };
                            let (x, y) = (m.pos[0], m.pos[1]);
                            m.visible = los.visibility(
                                m.handle,
                                [x, y, base_z],
                                [x, y, top_z],
                                cam,
                                m.draw_dist.clamp(1.0, 120.0),
                                markers_now,
                                &mut los_budget,
                                |from, to| {
                                    let probe = los_probe?;
                                    // SAFETY: game script thread; RVAs from this image's scan.
                                    Some(unsafe { probe.blocked(game_base, from, to) })
                                },
                            );
                        }
                        if los.log_due(markers_now, Duration::from_secs(10)) {
                            let probes = los.take_probe_count();
                            if probes > 0 {
                                // One control probe straight down from the camera: the ground is
                                // always in the way, so `down_hit=false` means the probe is blind.
                                let down_hit = los_probe.map(|p| {
                                    // SAFETY: game script thread; RVAs from this image's scan.
                                    unsafe {
                                        p.blocked(game_base, cam, [cam[0], cam[1], cam[2] - 40.0])
                                    }
                                });
                                crate::diag_log::log(
                                    "marker_los",
                                    &format!(
                                        "probes={probes} markers={} hidden={} probe={} down_hit={down_hit:?} cam=[{:.1},{:.1},{:.1}]",
                                        world_markers.len(),
                                        los.hidden_count(),
                                        los_probe.is_some(),
                                        cam[0],
                                        cam[1],
                                        cam[2]
                                    ),
                                );
                            }
                        }
                    });
                }
                let mut world_texts: Vec<WorldTextRender> = rt_ref
                    .resources
                    .active_world_texts()
                    .into_iter()
                    .map(|t| WorldTextRender {
                        handle: t.id,
                        pos: t.pos,
                        text: t.text,
                        max_dist: t.max_dist,
                    })
                    .collect();
                let can_pick_up = !rt_ref.local_downed
                    && (lp.flags & (player_flags::DEAD | player_flags::IN_VEHICLE)) == 0;
                world_texts.extend(rt_ref.weapon_drops.to_world_texts(lp.pos, can_pick_up));
                let mut nametags = Vec::with_capacity(rt_ref.scratch_remote_peds.len());
                let remote_meta = rt_ref.transport.remote_players();
                let bags = rt_ref.transport.state_bags();
                for &(pid, ref st) in &rt_ref.scratch_remote_peds {
                    let name = remote_meta
                        .get(&pid)
                        .map(|rp| rp.nickname.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("Player {}", pid.raw()));
                    let downed = matches!(
                        bags.get(BagTarget::Player(pid), "player:downed"),
                        Some(BagValue::Bool(true))
                    ) || (st.flags & player_flags::DEAD) != 0;
                    let speaking = rt_ref.active_speakers.contains_key(&pid);
                    nametags.push(NametagRender {
                        player_id: pid.raw(),
                        name,
                        // Leave the raw network root here until the car and rider have moved.
                        world_pos: st.pos,
                        downed,
                        speaking,
                    });
                }
                let camera = crate::overlay_d3d12::read_live_camera_snapshot(
                    title.base,
                    &title.world_3d_sync,
                    false,
                );
                // Resource metrics only feed the resource monitor panel, which shows them as
                // text: four refreshes a second are plenty, instead of one per game frame.
                if rt_ref
                    .resmon_sampled_at
                    .is_none_or(|t| now.saturating_duration_since(t) >= RESMON_SAMPLE_EVERY)
                {
                    rt_ref.resmon_sampled_at = Some(now);
                    let streamed = rt_ref.resources.stream_bytes_by_resource();
                    rt_ref.resmon_entries = rt_ref
                        .resources
                        .resource_metrics_snapshot()
                        .into_iter()
                        .map(|(name, m, handles)| {
                            let avg_us = if m.tick_ema_us > 0.0 {
                                m.tick_ema_us.round() as u64
                            } else {
                                m.last_tick_us
                            };
                            ResmonEntryRender {
                                stream_bytes: streamed.get(&name).copied().unwrap_or(0),
                                name,
                                avg_us,
                                peak_us: m.tick_p99_us.max(m.last_tick_us),
                                memory_kb: (m.memory_bytes / 1024) as u32,
                                handles: handles as u32,
                                warnings: m.warnings.min(u64::from(u32::MAX)) as u32,
                            }
                        })
                        .collect();
                }
                let resmon_entries = rt_ref.resmon_entries.clone();
                let (scope_near, scope_mid, scope_far) = compute_scope_tier_counts(
                    lp.pos,
                    &rt_ref.scratch_remote_peds,
                    &rt_ref.scratch_remote_vehs,
                );
                let live_held_hash = normalize_weapon_hash(lp.weapon_hash);
                let live_clip = read_u32_safe(local_ped + ENTITY_HANDLE_OFF).and_then(|handle| {
                    unsafe {
                        crate::world_sync::engine_read_active_weapon_clip_ammo(
                            title.base,
                            &title.combat_veh_sync,
                            handle,
                        )
                    }
                });
                let (held_weapon_name, held_weapon_clip, held_weapon_reserve) =
                    format_hud_weapon_ammo(
                        live_held_hash,
                        live_clip,
                        &rt_ref.granted_weapons,
                        &rt_ref.weapon_ammo_ledger,
                    );
                pending_hud = Some(InWorldHudSnapshot {
                    connection_status: sum.status.as_str().to_owned(),
                    server_name: sum.server_name,
                    local_player_id: sum.local_player_id.map_or(0, |p| p.raw()),
                    identity_id: rt_ref
                        .transport
                        .identity_id()
                        .map_or_else(String::new, |id| id.as_str().to_owned()),
                    encrypted: rt_ref.transport.is_encrypted(),
                    player_count: sum.player_count,
                    max_players: sum.max_players,
                    rtt_ms: sum.rtt_ms,
                    packet_loss_pct: rt_ref.transport.packet_loss_pct(),
                    server_tick_hz: rt_ref.transport.server_tick_hz(),
                    active_remote_peds: rt_ref.world_sync.active_ped_count() as u32,
                    active_remote_vehicles: rt_ref.world_sync.active_vehicle_count() as u32,
                    active_remote_props: rt_ref.resources.active_world_markers().len() as u32,
                    fps: crate::overlay_d3d12::current_fps(),
                    // The name this client joined with (what the server and others show).
                    local_nickname: if rt_ref.transport.nickname().trim().is_empty() {
                        rt_ref.config.nickname.clone()
                    } else {
                        rt_ref.transport.nickname().to_owned()
                    },
                    map_self_hover: crate::overlay_d3d12::is_game_paused()
                        && crate::pause_ui::map_hovers_own_arrow(
                            title.base,
                            title.base + title.resolved.g_blip_pool,
                            lp.pos,
                        ),
                    cash,
                    bank,
                    voice_enabled: rt_ref.enable_voice,
                    voice_ptt: rt_ref.voice_ptt,
                    voice_range: rt_ref.voice_range,
                    local_health: Some(rt_ref.local_health_server),
                    local_armor: rt_ref.local_armor,
                    held_weapon_name,
                    held_weapon_clip,
                    held_weapon_reserve,
                    peers,
                    camera,
                    world_markers,
                    world_texts,
                    script_draws: rt_ref.resources.script_draws(),
                    nametags,
                    radar_blips: fallback_radar_blips,
                    resmon_entries,
                    lmp3_caps: rt_ref.negotiated_lmp3_caps.bits(),
                    local_pos: lp.pos,
                    local_heading_deg: lp.heading.to_degrees().rem_euclid(360.0),
                    scope_near_count: scope_near,
                    scope_mid_count: scope_mid,
                    scope_far_count: scope_far,
                    netdump_active: rt_ref.netdump.is_active(),
                    proton_fallback_commands: Vec::new(),
                    pause_logo_slot_active: crate::pause_ui::is_pause_logo_slot_active(),
                });
                publish_dev_stats(rt_ref, lp.pos, now);
            }

            // Poll edge-triggered gameplay controls (`E`, `G`, `L`, `Tab`, `I`, `M`, `Alt`) for
            // client Lua `IsControlJustPressed`, suppressed whenever chat / F8 / focused NUI is open.
            // Photo mode too: E or F reaching a resource opened a shop prompt behind the camera.
            let (paused_sup, nui_sup, overlay_sup) =
                crate::overlay_d3d12::gameplay_input_suppression_reasons();
            let force_release_holds = paused_sup
                || overlay_sup
                || rt_ref.photo.is_some()
                || rt_ref.staff.owns_camera();
            let input_suppressed = force_release_holds || nui_sup;
            if input_suppressed != rt_ref.last_input_suppressed {
                rt_ref.last_input_suppressed = input_suppressed;
                crate::diag_log::log(
                    "input_suppressed",
                    &format!(
                        "{input_suppressed} paused={paused_sup} nui_focus={nui_sup} overlay={overlay_sup} photo={} pause_mouse_dropped={}",
                        rt_ref.photo.is_some(),
                        crate::mouse_sens::PAUSED_DROPPED.load(Ordering::Relaxed)
                    ),
                );
            }
            let pressed_edges =
                poll_gameplay_control_edges(&mut rt_ref.prev_control_keys_down, input_suppressed);
            rt_ref
                .resources
                .set_control_input_state(pressed_edges, input_suppressed);
            // FiveM-style `IsControlPressed(group, control)`: this frame's keys, pad and wheel.
            let control_frame = crate::script_controls::poll_frame(input_suppressed);
            crate::vehicle_lights::note_input(
                &control_frame.keys,
                control_frame.pad_buttons,
                control_frame.suppressed,
            );
            poll_indicator_keys(rt_ref, input_suppressed);
            rt_ref.resources.feed_control_frame(&control_frame);
            run_script_key_mappings(rt_ref, input_suppressed, force_release_holds);

            attach_nui(rt_ref);

            // Tick sandboxed client Lua 5.4 resources at 20 Hz (`< 480 us` watchdog).
            let mut lua_players = BTreeMap::new();
            if let Some(lid) = rt_ref.transport.local_player_id() {
                lua_players.insert(lid, lp.pos);
            }
            for &(pid, ref st) in &rt_ref.scratch_remote_peds {
                lua_players.insert(pid, st.pos);
            }
            // A tick that sends no state (paced send, landing guard, seat change) leaves the
            // car's network id unset in `lp`, so scripts saw the player in a car with no car
            // (`GetVehiclePedIsIn` 0 while `IsPedInAnyVehicle` true). Take it from the car
            // the local ped sits in.
            let mut script_lp = lp.clone();
            if script_lp.flags & player_flags::IN_VEHICLE != 0
                && !script_lp.veh_net_id.is_valid()
                && let Some(nid) = synced_ptr_nid
            {
                script_lp.veh_net_id = nid;
            }
            let native_snap = LocalPlayerNativeState {
                player_id: rt_ref.transport.local_player_id(),
                pos: lp.pos,
                heading_deg: lp.heading.to_degrees(),
                health: rt_ref.local_health,
                in_vehicle: (lp.flags & player_flags::IN_VEHICLE) != 0,
                current_shop: None,
                weapons: rt_ref.owned_weapons.clone(),
                held_weapon: rt_ref.held_weapon,
                armor: rt_ref.local_armor,
                radio: {
                    // The server's wheel station: installs once the game's radio is loaded.
                    crate::custom_radio::tick(title.base, title.size);
                    crate::game_radio::read(title.base, title.size)
                },
                vehicles: crate::client_resources::script_vehicles(
                    &rt_ref.scratch_remote_vehs,
                    rt_ref
                        .transport
                        .local_player_id()
                        .map(|lid| (lid, &script_lp))
                        .into_iter()
                        .chain(rt_ref.scratch_remote_peds.iter().map(|(pid, st)| (*pid, st))),
                ),
                world_env: rt_ref
                    .config
                    .switches
                    .server_controls_time_weather
                    .then(|| {
                        // The server sends its clock when it changes, and the game runs it on
                        // locally; do the same from when the last value arrived.
                        let env = rt_ref.transport.world_env();
                        let received = americasm_scripting::WorldEnvView {
                            hour: env.hour,
                            minute: env.minute,
                            second: env.second,
                            weather: crate::client_resources::weather_preset_name(env.weather_hash),
                            frozen: env.freeze_clock,
                        };
                        let since = rt_ref
                            .world_env_at
                            .map_or(Duration::ZERO, |at| at.elapsed());
                        crate::client_resources::clock_after(&received, since)
                    }),
                game_paused: crate::overlay_d3d12::is_game_paused(),
            };
            // A seated ped reports no speed of its own: the local vehicle's comes from its motion.
            let mut native_snap = native_snap;
            if let Some(m) = rt_ref.local_veh_motion.as_ref()
                && lp.veh_net_id.0 != 0
                && let Some(v) = native_snap
                    .vehicles
                    .iter_mut()
                    .find(|v| v.net_id == lp.veh_net_id.0)
            {
                let speed = m.vel.iter().map(|c| c * c).sum::<f32>().sqrt();
                v.speed = if speed.is_finite() { speed } else { 0.0 };
            }
            // `GetGroundZAt` (FiveM `GetGroundZFor_3dCoord`): the engine's ground probe, called
            // by the VM on this thread.
            // `InvokeNative` and friends, once the native table is built.
            rt_ref.resources.ensure_native_host();
            if let Some(rva) = title.save_free_boot.world_find_ground_z {
                let game_base = title.base;
                rt_ref
                    .resources
                    .ensure_ground_probe((game_base, rva), move |x, y| {
                        type FindGroundZFn = unsafe extern "C" fn(f32, f32) -> f32;
                        // SAFETY: the VM runs only inside `poll_and_tick`, on the main script
                        // tick thread, with the title this probe was resolved from.
                        let f: FindGroundZFn = unsafe { std::mem::transmute(game_base + rva) };
                        let gz = unsafe { f(x, y) };
                        (gz.is_finite() && gz > -200.0 && gz < 2000.0).then_some(gz)
                    });
            }
            if let Some(addrs) =
                crate::screen_effects::ScreenEffectAddrs::new(title.base, &title.world_3d_sync)
            {
                rt_ref.resources.ensure_screen_effects(addrs);
            }
            crate::cfx_natives::set_game_base(title.base);
            crate::cfx_vehicle::set_vehicle_access(title.base, title.combat_veh_sync);
            if let Some(addrs) =
                crate::vehicle_gearbox::GearboxAddrs::new(title.base, &title.combat_veh_sync)
            {
                rt_ref.resources.ensure_gearbox(addrs);
            }
            apply_server_nui_limit(rt_ref);
            let lua_started = Instant::now();
            let lua_flush = rt_ref.resources.poll_and_tick(
                now,
                lua_players,
                rt_ref.transport.state_bags(),
                &[],
                Some(&native_snap),
            );
            apply_client_script_flush(rt_ref, lua_flush);
            // `DisableControlAction`: hide the disabled controls' keys and pad buttons from the game.
            // Lift game-side script blocks while pause/map/settings, native overlay (incl. `/hudedit`),
            // or photo mode owns input so scripts cannot soft-lock menus or overlay UI.
            let mut block_masks = if force_release_holds {
                americasm_script_lua::controls::BlockMasks::default()
            } else {
                rt_ref.resources.control_block_masks(Instant::now())
            };
            if !force_release_holds {
                crate::streamer_mode::apply_radio_control_blocks(
                    &mut block_masks,
                    rt_ref.car_radio_block_controls,
                );
                // The server's `disable_native_*` switches: hide those game systems' keys from
                // the game so a scripted replacement can take them.
                let in_vehicle = (lp.flags & player_flags::IN_VEHICLE) != 0;
                for id in rt_ref.config.switches.native_blocked_controls(in_vehicle) {
                    block_masks.block_controls(&[id]);
                }
            }
            crate::script_controls::publish_blocks(&block_masks);
            // DUIs (`CreateDui`): sprites drawn this tick and world quads, with the camera.
            let dui_camera =
                crate::overlay_d3d12::read_live_camera_snapshot(title.base, &title.world_3d_sync, false);
            rt_ref.resources.place_duis(dui_camera.as_ref());
            let picks = rt_ref.transport.server_addr().map(|server| {
                crate::settings_tabs::server_tabs::saved_file(
                    &rt_ref.data_mp_dir(),
                    &server.to_string(),
                )
            });
            let tabs_flush = rt_ref.resources.tick_settings_tabs(picks);
            apply_client_script_flush(rt_ref, tabs_flush);
            // F08: replay any cached rules prompt once client resources are active.
            if let Some(prompt_payload) = rt_ref.pending_rules_prompt.take() {
                let rules_flush = rt_ref.resources.dispatch_server_net_event(
                    PlayerId::SERVER,
                    "americasm:rules:prompt",
                    &prompt_payload,
                );
                apply_client_script_flush(rt_ref, rules_flush);
            }
            // F10: dispatch accepted instance-variable changes to client scripts.
            for ch in rt_ref.transport.drain_instance_var_changes() {
                let val = script_value_from_bag_value(&ch.new_value);
                let var_flush = rt_ref.resources.dispatch_local_event(
                    "americasm:instanceVar:changed",
                    vec![
                        ScriptValue::Int(i64::from(ch.routing_bucket)),
                        ScriptValue::Str(ch.key),
                        val,
                    ],
                );
                apply_client_script_flush(rt_ref, var_flush);
            }
            // F11: advance active synchronized presentations and dispatch frame events to scripts.
            {
                let mut buf = std::mem::take(&mut rt_ref.presentation_events_buf);
                rt_ref.transport.tick_presentations_now(&mut buf);
                for fev in &buf {
                    if fev.started_this_frame {
                        let p_flush = rt_ref.resources.dispatch_local_event(
                            crate::presentation_playback::EVENT_CLIENT_PRESENTATION_START,
                            vec![
                                ScriptValue::Int(fev.event_id as i64),
                                ScriptValue::Int(i64::from(fev.media_pos_ms)),
                            ],
                        );
                        apply_client_script_flush(rt_ref, p_flush);
                    }
                    if fev.snapped_this_frame {
                        let p_flush = rt_ref.resources.dispatch_local_event(
                            crate::presentation_playback::EVENT_CLIENT_PRESENTATION_SEEK,
                            vec![
                                ScriptValue::Int(fev.event_id as i64),
                                ScriptValue::Int(i64::from(fev.media_pos_ms)),
                                ScriptValue::Int(i64::from(fev.drift_ms)),
                            ],
                        );
                        apply_client_script_flush(rt_ref, p_flush);
                    }
                    match fev.state {
                        americasm_proto::ClientPlaybackState::Playing => {
                            if fev.countdown_step_index.is_some() || fev.started_this_frame {
                                let p_flush = rt_ref.resources.dispatch_local_event(
                                    crate::presentation_playback::EVENT_CLIENT_PRESENTATION_CUE,
                                    vec![
                                        ScriptValue::Int(fev.event_id as i64),
                                        ScriptValue::Int(i64::from(fev.media_pos_ms)),
                                        ScriptValue::Float(f64::from(fev.progress)),
                                        fev.countdown_step_index.map_or(
                                            ScriptValue::Null,
                                            |s| ScriptValue::Int(i64::from(s)),
                                        ),
                                    ],
                                );
                                apply_client_script_flush(rt_ref, p_flush);
                            }
                        }
                        americasm_proto::ClientPlaybackState::Paused => {
                            let p_flush = rt_ref.resources.dispatch_local_event(
                                crate::presentation_playback::EVENT_CLIENT_PRESENTATION_PAUSE,
                                vec![
                                    ScriptValue::Int(fev.event_id as i64),
                                    ScriptValue::Int(i64::from(fev.media_pos_ms)),
                                ],
                            );
                            apply_client_script_flush(rt_ref, p_flush);
                        }
                        americasm_proto::ClientPlaybackState::Completed => {
                            let p_flush = rt_ref.resources.dispatch_local_event(
                                crate::presentation_playback::EVENT_CLIENT_PRESENTATION_COMPLETE,
                                vec![ScriptValue::Int(fev.event_id as i64)],
                            );
                            apply_client_script_flush(rt_ref, p_flush);
                        }
                        americasm_proto::ClientPlaybackState::Cancelled => {
                            let reason = fev
                                .cancel_reason
                                .map_or_else(|| "Cancelled".to_owned(), |r| format!("{r:?}"));
                            let p_flush = rt_ref.resources.dispatch_local_event(
                                crate::presentation_playback::EVENT_CLIENT_PRESENTATION_CANCEL,
                                vec![
                                    ScriptValue::Int(fev.event_id as i64),
                                    ScriptValue::Str(reason),
                                ],
                            );
                            apply_client_script_flush(rt_ref, p_flush);
                        }
                        americasm_proto::ClientPlaybackState::Scheduled => {}
                    }
                }
                buf.clear();
                rt_ref.presentation_events_buf = buf;
            }
            crate::perf_stats::record_lua(lua_started.elapsed());
            let local_pid = rt_ref.transport.local_player_id();
            let interval_ms = rt_ref.transport.snapshot_interval_ms();
            rt_ref
                .world_sync
                .set_measured_rtt_ms(rt_ref.transport.rtt_ms());
            rt_ref.world_sync.set_vehicle_timeline(
                render_ms,
                interval_ms,
                rt_ref.transport.drain_vehicle_motion(),
            );
            let wsync_started = Instant::now();
            // SAFETY: running on main script tick thread with valid `title`.
            unsafe {
                rt_ref.world_sync.step_main_thread(
                    title,
                    local_pid,
                    local_ped,
                    lp.pos,
                    local_veh_ptr,
                    rt_ref.world_seat(local_veh_ptr, lp.seat_idx),
                    lp.veh_net_id,
                    &rt_ref.scratch_remote_peds,
                    rt_ref.transport.remote_players(),
                    &rt_ref.scratch_remote_vehs,
                    rt_ref.transport.state_bags(),
                    control_env,
                    now,
                );
                if title.world_sync.is_some() {
                    rt_ref.world_sync.sync_task_animations(
                        title,
                        &mut rt_ref.transport,
                        local_ped,
                        now,
                    );
                    crate::emote_clip::tick(Instant::now());
                }
            }
            let local_drives = rt_ref.world_seat(local_veh_ptr, lp.seat_idx).drives();
            // SAFETY: running on main script tick thread with valid `title`.
            unsafe {
                rt_ref.world_sync.sync_vehicle_condition(
                    title,
                    local_pid,
                    lp.pos,
                    local_veh_ptr,
                    local_drives,
                    lp.veh_net_id,
                    &rt_ref.scratch_remote_vehs,
                    &mut rt_ref.transport,
                    now,
                );
                rt_ref.world_sync.sync_vehicle_looks(
                    title,
                    local_pid,
                    lp.pos,
                    local_veh_ptr,
                    local_drives,
                    lp.veh_net_id,
                    &rt_ref.scratch_remote_vehs,
                    &mut rt_ref.transport,
                    now,
                );
                let radio_on = match rt_ref.transport.state_bags().get(
                    americasm_proto::state_bag::BagTarget::Global,
                    "__convar:vehicle_radio",
                ) {
                    Some(americasm_proto::state_bag::BagValue::Str(s)) => {
                        crate::police_quiet::convar_on(Some(s.as_str()))
                    }
                    Some(americasm_proto::state_bag::BagValue::Bool(b)) => *b,
                    // On by default: only an explicit `vehicle_radio false` turns it off.
                    _ => true,
                };
                crate::vehicle_radio::set_enabled(radio_on);
                // Streamer Mode keeps the car radio quiet on purpose: neither share nor follow.
                if !rt_ref.car_radio_suppressor.is_suppressed() {
                    rt_ref.world_sync.sync_vehicle_radio(
                        title,
                        local_veh_ptr,
                        local_drives,
                        lp.veh_net_id,
                        &mut rt_ref.transport,
                        now,
                    );
                }
                rt_ref
                    .world_sync
                    .sync_explosions(lp.pos, &mut rt_ref.transport, now);
                rt_ref.world_sync.sync_world_props(
                    title.base,
                    &title.world_3d_sync,
                    &mut rt_ref.transport,
                    now,
                );
                rt_ref.projectile_sync.tick(
                    &title,
                    &mut rt_ref.transport,
                    local_ped,
                    local_veh_ptr.filter(|_| local_drives),
                    now,
                );
                // Scripts pass these to natives next tick (other players' cars and characters).
                let handles = rt_ref.world_sync.script_entity_handles(
                    title,
                    local_pid,
                    local_ped,
                    local_veh_ptr,
                    lp.veh_net_id,
                );
                rt_ref.vehicle_fires.sync(
                    &handles.vehicles,
                    local_drives.then_some(lp.veh_net_id),
                    &mut rt_ref.transport,
                    now,
                );
                rt_ref.resources.set_entity_handles(handles);
            }
            crate::perf_stats::record_world_sync(wsync_started.elapsed());
            // V3.0 entity spawn ACK: keep early-join ACKs buffered until `EVENT_LMP3_ACK` completes.
            let _ = flush_pending_spawn_acks_if_ready(rt_ref);
            // Discord Rich Presence IPC (strictly rate-limited & Streamer-Mode redacted). On when
            // the player sets `AMERICASM_DISCORD_APP_ID` or a server script calls
            // `SetDiscordAppId`; `AMERICASM_DISCORD_PRESENCE=0` turns it off.
            if discord_presence_due(
                rt_ref.discord_last_update,
                rt_ref.discord_presence_dirty,
                now,
            ) && let Some(app_id) = presence_app_id(
                discord_presence_allowed(),
                rt_ref.discord_script_app_id.as_deref(),
                discord_app_id(),
            )
            .map(str::to_owned)
            {
                rt_ref.discord_last_update = Some(now);
                rt_ref.discord_presence_dirty = false;
                // Another application id needs a new handshake.
                if rt_ref.discord_ipc_app_id != app_id
                    && let Some(mut old) = rt_ref.discord_ipc.take()
                {
                    let _ = old.clear_presence();
                }
                if rt_ref.discord_ipc.is_none()
                    && let Ok(client) = crate::discord_ipc::DiscordIpcClient::connect(&app_id)
                {
                    rt_ref.discord_ipc = Some(client);
                    rt_ref.discord_ipc_app_id = app_id;
                }
                if let Some(ref mut ipc) = rt_ref.discord_ipc {
                    let sum = rt_ref.transport.summary();
                    let input = crate::discord_ipc::DiscordPresenceInput {
                        server_name: (!rt_ref.last_connected_server_name.is_empty())
                            .then(|| rt_ref.last_connected_server_name.clone()),
                        server_endpoint: (!rt_ref.last_connected_endpoint.is_empty())
                            .then(|| rt_ref.last_connected_endpoint.clone()),
                        players_online: sum.player_count.min(usize::from(u16::MAX)) as u16,
                        max_players: sum.max_players,
                        join_secret: None,
                        join_url: None,
                        started_unix: None,
                        streamer_mode: crate::overlay_d3d12::is_streamer_mode_enabled(),
                        script: rt_ref.discord_script.clone(),
                    };
                    if ipc.update_presence(&input).is_err() {
                        rt_ref.discord_ipc = None;
                    }
                }
            }
            if let Some(mut hud) = pending_hud {
                for tag in &mut hud.nametags {
                    tag.world_pos = rider_tag_position(
                        rt_ref.world_sync.rider_positions(),
                        PlayerId(tag.player_id),
                        tag.world_pos,
                    );
                }
                crate::overlay_d3d12::update_hud_snapshot(hud);
            }

            // OneSync ambient vehicle sync (1 Hz):
            // - Only block/sweep local ambient traffic when the server explicitly sets
            //   `world:pop_mode == "off"`. When traffic is enabled (`vehicles` / `full` / `infinity`),
            //   promote up to 6 nearby street cars while `world:pop_owner == true`, and NEVER gate or
            //   destroy normal streaming street traffic cars (prevents distant low-poly LODs from
            //   popping out of existence as they stream in!).
            let pop_mode_off = matches!(
                rt_ref
                    .transport
                    .get_state_bag(BagTarget::Global, "world:pop_mode"),
                Some(BagValue::Str(s)) if s.eq_ignore_ascii_case("off")
            );
            crate::world_sync::set_block_ambient_vehicles(pop_mode_off);
            if let Some(lid) = rt_ref.transport.local_player_id()
                && let Some(BagValue::Bool(is_pop_owner)) = rt_ref
                    .transport
                    .get_state_bag(BagTarget::Player(lid), "world:pop_owner")
            {
                let pop_owner = *is_pop_owner;
                if now.saturating_duration_since(rt_ref.last_veh_pop_sync) >= Duration::from_secs(1)
                {
                    rt_ref.last_veh_pop_sync = now;
                    if pop_owner || pop_mode_off {
                        let mut promotions = Vec::new();
                        unsafe {
                            rt_ref.world_sync.step_onesync_ambient_vehicles(
                                title,
                                lp.pos,
                                local_veh_ptr,
                                pop_owner && !pop_mode_off,
                                now,
                                &mut promotions,
                            );
                        }
                        for v in promotions {
                            let _ = rt_ref.transport.send_vehicle_state(&v);
                        }
                    }
                }
            }

            // Shared on-foot NPC replication (`V3_SHARED_NPCS`): nearest 24 on-foot ambient NPCs
            // within 120 m owned and streamed to server, remote copies spawned and interpolated,
            // and hits on remote NPC copies routed attacker -> server -> owner.
            if !in_creator
                && rt_ref
                    .transport
                    .negotiated_lmp3_caps()
                    .contains(americasm_proto::Lmp3Capabilities::V3_SHARED_NPCS)
                && let Some(lid) = rt_ref.transport.local_player_id()
            {
                let incoming_npc_dmg = rt_ref.transport.drain_npc_damage();
                if !incoming_npc_dmg.is_empty() {
                    let _ = unsafe {
                        rt_ref
                            .world_sync
                            .apply_incoming_shared_npc_damage(title, &incoming_npc_dmg)
                    };
                }
                let npc_assigns = rt_ref.transport.drain_npc_assignments();
                let npc_despawns = rt_ref.transport.drain_npc_despawns();
                let npc_transfers = rt_ref.transport.drain_npc_ownership_transfers();
                let tick_ms = rt_ref.transport.local_tick_ms();
                let batch_opt = unsafe {
                    rt_ref.world_sync.step_shared_npcs(
                        title,
                        lid,
                        local_ped,
                        lp.pos,
                        rt_ref.transport.shared_npcs(),
                        &npc_assigns,
                        &npc_despawns,
                        &npc_transfers,
                        now,
                        tick_ms,
                    )
                };
                if let Some(batch) = batch_opt {
                    let _ = rt_ref.transport.send_local_npc_batch(&batch);
                }
                let outgoing_npc_dmg = unsafe {
                    rt_ref.world_sync.poll_remote_npc_damage_hits(
                        title,
                        lid,
                        local_ped,
                        rt_ref.held_weapon,
                        now,
                    )
                };
                for dmg in outgoing_npc_dmg {
                    let _ = rt_ref.transport.send_npc_damage(&dmg);
                }
                let _ = unsafe {
                    rt_ref.world_sync.apply_shared_npc_crowd_thinning_iter(
                        lp.pos,
                        rt_ref.scratch_remote_peds.iter().map(|(_, st)| st.pos),
                        1.0 / 60.0,
                    )
                };
            }

            // Script audio for this player: game volume and mute, resource sounds.
            for cmd in rt_ref.transport.drain_script_audio() {
                let resources = &rt_ref.resources;
                crate::script_audio::apply(cmd, |res, file| {
                    resources.resource_sound_path(res, file)
                });
            }
            // Client scripts hear how their audio streams go (`audioStreamState`).
            for (res, id, state, detail) in crate::script_audio::drain_stream_events() {
                let flush = rt_ref.resources.dispatch_resource_event(
                    &res,
                    "audioStreamState",
                    vec![
                        ScriptValue::Int(i64::from(id)),
                        ScriptValue::Str(state.to_owned()),
                        ScriptValue::Str(detail),
                    ],
                );
                apply_client_script_flush(rt_ref, flush);
            }

            // Bodies for script-spawned server peds: server-owned health, hits by the local
            // player reported for the server to check, deaths seen by everyone.
            if !in_creator && let Some(lid) = rt_ref.transport.local_player_id() {
                let hits = unsafe {
                    rt_ref.world_sync.step_server_ped_bodies(
                        title,
                        lid,
                        local_ped,
                        lp.pos,
                        rt_ref.held_weapon,
                        now,
                    )
                };
                for hit in hits {
                    let _ = rt_ref.transport.send_server_ped_damage(&hit);
                }
            }

            apply_script_voice_request(rt_ref);
            // 48 kHz Opus voice TX/RX proximity spatial pump (strictly MP-connected, lazy WASAPI).
            if rt_ref.enable_voice {
                let local_id = rt_ref.transport.local_player_id();
                let incoming_voice = rt_ref
                    .player_blocks
                    .filter_incoming_voice_frames(rt_ref.transport.drain_voice_frames());
                if rt_ref.voice_ptt || rt_ref.voice_open_mic || !incoming_voice.is_empty() {
                    rt_ref.ensure_voice_initialized();
                }
                // V05: report real transmitted audio state to client voice HUD on transitions.
                let tx_now = rt_ref
                    .voice
                    .as_ref()
                    .is_some_and(|v| v.status().tx_active);
                if tx_now != rt_ref.last_voice_tx_active {
                    rt_ref.last_voice_tx_active = tx_now;
                    let tx_flush = rt_ref.resources.dispatch_local_event(
                        "cta:voice:txState",
                        vec![ScriptValue::Bool(tx_now)],
                    );
                    apply_client_script_flush(rt_ref, tx_flush);
                }
                note_speaker_activity(
                    &mut rt_ref.active_speakers,
                    &incoming_voice,
                    rt_ref.voice_radio_freq,
                    now,
                );
                // Scripts (radio, phone, HUDs) read who is talking from this list.
                let mut talking: Vec<PlayerId> = rt_ref.active_speakers.keys().copied().collect();
                talking.sort_unstable_by_key(|p| p.0);
                if talking != rt_ref.last_talking {
                    // Who is audible and how much voice arrived, so a live check with a scripted
                    // voice peer can confirm proximity, radio and call routing from the log.
                    let rx = rt_ref.voice.as_ref().map(|v| v.status());
                    crate::diag_log::log(
                        "voice_rx",
                        &format!(
                            "talking={:?} rx_frames={} playback_live={}",
                            talking.iter().map(|p| p.0).collect::<Vec<_>>(),
                            rx.as_ref().map_or(0, |s| s.rx_frames),
                            rx.as_ref().is_some_and(|s| s.playback_live)
                        ),
                    );
                    let args = crate::voice_listen::talking_args(&talking);
                    rt_ref.last_talking = talking;
                    let talk_flush = rt_ref
                        .resources
                        .dispatch_local_event(crate::voice_listen::EVENT_VOICE_TALKING, args);
                    apply_client_script_flush(rt_ref, talk_flush);
                }
                if let Some(ref mut voice) = rt_ref.voice {
                    crate::voice_listen::apply_changes(voice);
                    if let Some(lid) = local_id {
                        for _ in 0..4 {
                            let Some(frame) = voice.poll_tx_frame(lid) else {
                                break;
                            };
                            let _ = rt_ref.transport.send_voice_frame(&frame);
                        }
                    }
                    if !incoming_voice.is_empty() {
                        voice.ingest_rx_frames(incoming_voice, now);
                    }
                    // Each mix step plays out one 20 ms frame, so advance the clock by exactly
                    // 20 ms per step (catching up after slow frames) instead of resetting it to
                    // `now`; otherwise below ~100 fps playout runs slower than real time and the
                    // jitter buffers overflow. Resync after a long stall instead of bursting.
                    const VOICE_MIX_STEP: Duration = Duration::from_millis(20);
                    if now.saturating_duration_since(rt_ref.last_voice_mix)
                        > Duration::from_millis(200)
                    {
                        rt_ref.last_voice_mix = now.checked_sub(VOICE_MIX_STEP).unwrap_or(now);
                    }
                    let mut mix_steps = 0;
                    while mix_steps < 4
                        && now.saturating_duration_since(rt_ref.last_voice_mix) >= VOICE_MIX_STEP
                    {
                        rt_ref.last_voice_mix += VOICE_MIX_STEP;
                        mix_steps += 1;
                        if mix_steps == 1 {
                            // A catch-up mix can consume several audio frames but only one world step.
                            fill_speaker_positions(
                                &mut rt_ref.scratch_speaker_positions,
                                &rt_ref.scratch_remote_peds,
                                rt_ref.world_sync.rider_positions(),
                            );
                            fill_speaker_cabin_states(
                                &mut rt_ref.scratch_speaker_cabins,
                                lp.veh_net_id,
                                lp.flags,
                                &rt_ref.scratch_remote_peds,
                            );
                        }
                        let live_cam = crate::overlay_d3d12::read_live_camera_snapshot(
                            title.base,
                            &title.world_3d_sync,
                            false,
                        );
                        let listener = camera_listener_pose(live_cam, lp.pos, lp.heading);
                        let _ = voice.step_rx_mix_with_cabin(
                            listener,
                            &rt_ref.scratch_speaker_positions,
                            &rt_ref.scratch_speaker_cabins,
                            0.0,
                            now,
                        );
                    }
                }
            }
        }
    }

    tick_mark(line!());
    // Periodic non-destructive World Map story-blip sweep (1 Hz) when enabled.
    if rt.world_ready
        && in_play
        && rt.config.switches.disable_mission_markers_blips
        && now.saturating_duration_since(rt.last_blip_sweep) >= Duration::from_secs(1)
    {
        rt.last_blip_sweep = now;
        let swept = sweep_story_blips_at(
            title.base + title.resolved.g_blip_pool,
            ped_pool_global,
            local_ped,
        );
        if swept > 0 {
            BLIPS_SWEPT.fetch_add(swept as u64, Ordering::Relaxed);
        }
    }
}

/// Test-only camera trace (`AMERICASM_CAM_TRACE=<csv path>`): every camera publish records the
/// time and the camera's forward vector, so mouse-look smoothness can be measured per frame.
static CAM_TRACE_ON: AtomicBool = AtomicBool::new(false);
static CAM_TRACE_PATH: OnceLock<std::path::PathBuf> = OnceLock::new();
type CamTraceRow = (f64, usize, [f32; 3], [f32; 3]);
static CAM_TRACE_BUF: Mutex<Vec<CamTraceRow>> = Mutex::new(Vec::new());

/// `QueryPerformanceCounter` in seconds (same clock as Python's `time.perf_counter`).
#[cfg(windows)]
fn qpc_seconds() -> f64 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn QueryPerformanceCounter(count: *mut i64) -> i32;
        fn QueryPerformanceFrequency(freq: *mut i64) -> i32;
    }
    let (mut count, mut freq) = (0i64, 0i64);
    // SAFETY: plain Win32 calls writing into the two locals.
    unsafe {
        QueryPerformanceCounter(&mut count);
        QueryPerformanceFrequency(&mut freq);
    }
    if freq == 0 {
        0.0
    } else {
        count as f64 / freq as f64
    }
}

#[cfg(not(windows))]
fn qpc_seconds() -> f64 {
    0.0
}

fn cam_trace_init() {
    if let Ok(path) = std::env::var("AMERICASM_CAM_TRACE")
        && !path.is_empty()
        && CAM_TRACE_PATH.set(std::path::PathBuf::from(path)).is_ok()
    {
        CAM_TRACE_ON.store(true, Ordering::Release);
    }
}

fn trace_cam_frame(ptr: usize) {
    if ptr < 0x1_0000 || !is_readable_range(ptr, 0x40) {
        return;
    }
    // SAFETY: `[ptr, ptr + 0x40)` was just checked readable; `camFrame` is 4 x f32x4.
    let f = unsafe { std::ptr::read_unaligned(ptr as *const [[f32; 4]; 4]) };
    let row = (
        qpc_seconds(),
        ptr,
        [f[1][0], f[1][1], f[1][2]],
        [f[3][0], f[3][1], f[3][2]],
    );
    if let Ok(mut buf) = CAM_TRACE_BUF.try_lock() {
        buf.push(row);
    }
}

/// Runtime tick: appends buffered camera trace rows to the trace file.
fn flush_cam_trace() {
    if !CAM_TRACE_ON.load(Ordering::Relaxed) {
        return;
    }
    let rows = match CAM_TRACE_BUF.try_lock() {
        Ok(mut buf) if buf.len() >= 256 => std::mem::take(&mut *buf),
        _ => return,
    };
    let Some(path) = CAM_TRACE_PATH.get() else {
        return;
    };
    let mut out = String::with_capacity(rows.len() * 96);
    for (t, ptr, fwd, pos) in rows {
        use std::fmt::Write as _;
        let _ = writeln!(
            out,
            "{t:.6},{ptr:x},{:.6},{:.6},{:.6},{:.3},{:.3},{:.3}",
            fwd[0], fwd[1], fwd[2], pos[0], pos[1], pos[2]
        );
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        use std::io::Write as _;
        let _ = file.write_all(out.as_bytes());
    }
}

/// Optional `cam_commit_site` before-hook: overrides `camFrame` (`RCX`) with our front-facing
/// Character Creator studio camera ONLY while the Character Creator modal is open.
extern "C" fn on_cam_commit_before(regs: *mut HookRegs, _user: usize) {
    if CAM_TRACE_ON.load(Ordering::Relaxed) && !regs.is_null() {
        // SAFETY: the trampoline passes its live register block.
        let ptr = unsafe { (*regs).rcx as usize };
        ffi_guard("asi::cam_trace", (), || trace_cam_frame(ptr));
    }
    if !CREATOR_CAM_ACTIVE.load(Ordering::Acquire) || regs.is_null() {
        return;
    }
    ffi_guard("asi::on_cam_commit_before", (), || {
        let Some(cell) = CREATOR_CAM_FRAME.get() else {
            return;
        };
        let Ok(guard) = cell.try_lock() else {
            return;
        };
        let Some(frame) = *guard else {
            return;
        };
        drop(guard);
        let cam_frame_ptr = unsafe { (*regs).rcx as usize };
        if cam_frame_ptr < 0x1_0000 || !is_writable_range(cam_frame_ptr, 0x40) {
            return;
        }
        // SAFETY: `cam_frame_ptr` is RAGE9's live `camFrame*` (`[Right, Forward, Up, Pos(w=0)]`)
        // verified writable for `[+0x00..+0x40]` right before `cam_commit_rendered_frame`.
        unsafe {
            std::ptr::write_unaligned(cam_frame_ptr as *mut [[f32; 4]; 4], frame);
        }
        let focus = f32::from_bits(CREATOR_CAM_FOCUS.load(Ordering::Relaxed));
        if focus.is_finite()
            && focus > 0.1
            && is_writable_range(cam_frame_ptr + CAM_FRAME_FOCUS_DISTANCE, 4)
        {
            // SAFETY: verified writable just above; a plain `f32` field of the live frame.
            unsafe {
                std::ptr::write_unaligned(
                    (cam_frame_ptr + CAM_FRAME_FOCUS_DISTANCE) as *mut f32,
                    focus,
                );
            }
        }
        if CREATOR_CAM_DEBUG.load(Ordering::Relaxed) && is_writable_range(cam_frame_ptr, 0x100) {
            if let Ok(mut dump) = CREATOR_CAM_DUMP.try_lock() {
                // SAFETY: `[+0x40..+0x100]` verified writable (so readable) just above.
                *dump = Some(unsafe {
                    std::ptr::read_unaligned((cam_frame_ptr + 0x40) as *const [u32; 48])
                });
            }
            if let Ok(patch) = CREATOR_CAM_PATCH.try_lock() {
                for &(off, v) in patch.iter() {
                    if (0x40..0x100).contains(&off) && off % 4 == 0 {
                        // SAFETY: inside the range verified writable above.
                        unsafe { std::ptr::write_unaligned((cam_frame_ptr + off) as *mut f32, v) };
                    }
                }
            }
        }
    });
}

/// QA only (with `AMERICASM_QA_CAPTURE_DIR`): every 2 s while the Creator camera is on, logs the
/// camera frame's fields and loads `creator_cam_patch.txt` from the QA folder.
fn tick_creator_cam_debug(face_zoom: bool) {
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let Some(dir) = DIR.get_or_init(crate::wardrobe_sweep::qa_dir).as_ref() else {
        return;
    };
    CREATOR_CAM_DEBUG.store(true, Ordering::Relaxed);
    let now = Instant::now();
    let Ok(mut last) = LAST.try_lock() else {
        return;
    };
    if last.is_some_and(|t| now.duration_since(t) < std::time::Duration::from_secs(2)) {
        return;
    }
    *last = Some(now);
    let patch: Vec<(usize, f32)> = std::fs::read_to_string(dir.join("creator_cam_patch.txt"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (k, v) = l.split_once('=')?;
            let off = usize::from_str_radix(k.trim().trim_start_matches("0x"), 16).ok()?;
            Some((off, v.trim().parse::<f32>().ok()?))
        })
        .collect();
    if let Ok(mut p) = CREATOR_CAM_PATCH.lock() {
        *p = patch.clone();
    }
    let dump = CREATOR_CAM_DUMP.lock().ok().and_then(|d| *d);
    if let Some(words) = dump {
        use std::fmt::Write as _;
        let mut s = String::new();
        for (i, w) in words.iter().enumerate() {
            let f = f32::from_bits(*w);
            let _ = if f.is_finite() && (f == 0.0 || (1e-4..1e6).contains(&f.abs())) {
                write!(s, " {:x}={f:.3}", 0x40 + i * 4)
            } else {
                write!(s, " {:x}=#{w:08x}", 0x40 + i * 4)
            };
        }
        crate::diag_log::log(
            "creator_cam_frame",
            &format!("face={face_zoom} patch={patch:?}{s}"),
        );
    }
}

/// `weapon_fire_event_site` before-hook (the call to `weapon_fire_dispatch(weapon, full_params,
/// out, fire_type)`): remembers the weapon and the firer (`full_params + 0x50`) for the
/// after-hook on this thread.
extern "C" fn on_weapon_fire_before(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_weapon_fire_before", (), || {
        if regs.is_null() {
            return;
        }
        // SAFETY: the trampoline passes its live register block.
        let (weapon, params) = unsafe { ((*regs).rcx as usize, (*regs).rdx as usize) };
        let firer = if params >= 0x10000 {
            read_u64_safe(params + FIRE_PARAMS_FIRER_OFF).map_or(0, untag_ptr)
        } else {
            0
        };
        FIRE_CALL_FIRER.with(|c| c.set((weapon, firer)));
    });
}

/// `weapon_fire_event_site` after-hook: counts one local shot when the call fired (`al != 0`;
/// dry clicks and blocked shots return 0) and the firer is our own ped. Atomics only: this runs
/// inside the engine for every armed ped in the world.
extern "C" fn on_weapon_fire_after(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_weapon_fire_after", (), || {
        let (weapon, firer) = FIRE_CALL_FIRER.with(|c| c.replace((0, 0)));
        let local = LOCAL_PED_FOR_FIRE.load(Ordering::Relaxed);
        if regs.is_null() || local == 0 || firer != local {
            return;
        }
        FIRE_HOOK_CALLS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the trampoline passes its live register block.
        if unsafe { (*regs).rax } & 0xFF == 0 {
            FIRE_HOOK_DRY.fetch_add(1, Ordering::Relaxed);
            return;
        }
        LAST_LOCAL_FIRE_WEAPON.store(weapon, Ordering::Relaxed);
        PENDING_LOCAL_SHOTS.fetch_add(1, Ordering::AcqRel);
    });
}

/// Firing entity in the engine's full fire parameters (`weapon_fire_dispatch`'s `rdx`).
const FIRE_PARAMS_FIRER_OFF: usize = 0x50;

/// Rounds left in a weapon's clip: `*(i32*)(*(u64*)(w + 0x328) + 20 * idx + 12)` with
/// `idx = *(u32*)(w + 0x338)` below the record count `*(u16*)(w + 0x330)`. Read-only, for the log.
fn read_weapon_clip_ammo(weapon: usize) -> Option<i32> {
    crate::world_sync::read_cweapon_clip_ammo(weapon)
}

/// Computes `(name, clip, reserve)` for the top-right Weapon & Ammo HUD (`HUD-AMMO-01`).
/// Returns `(None, None, None)` when unarmed, holding melee/gadget, or holding an ungranted
/// archetype weapon so bogus ammo never appears on screen.
fn format_hud_weapon_ammo(
    held: u32,
    live_clip: Option<i32>,
    granted: &std::collections::HashSet<u32>,
    ammo_ledger: &HashMap<u32, i32>,
) -> (Option<String>, Option<i32>, Option<i32>) {
    use americasm_proto::game_weapons::{
        game_item_for, is_close_range, is_handheld_item, is_unarmed,
    };
    if held == 0
        || is_unarmed(held)
        || is_handheld_item(held)
        || is_close_range(held)
        || !crate::world_sync::weapon_allowed(held, granted)
    {
        return (None, None, None);
    }
    let name = crate::world_sync::weapon_hud_display_name(held).to_owned();
    let clip = live_clip.filter(|&c| c >= 0);
    let item = game_item_for(held);
    let reserve = ammo_ledger
        .get(&item)
        .copied()
        .map(|total| clip.map_or(total.max(0), |c| (total - c).max(0)));
    (Some(name), clip, reserve)
}

/// `CVehicleFactory::CreateVehicle + 8` (`ValidateVehicleParams`) after-hook: suppresses local
/// random ambient vehicle spawns whenever OneSync marks another player / server as zone owner.
extern "C" fn on_vehicle_validate_after(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_vehicle_validate_after", (), || {
        if !regs.is_null() && crate::world_sync::should_block_ambient_vehicle_spawn() {
            unsafe { (*regs).rax = 0 };
        }
    });
}

/// `scrThread::CreateThread` entry detour filtering blocked SP story/prologue script hashes.
extern "C" fn on_create_thread(regs: *mut HookRegs, _user: usize) {
    ffi_guard("asi::on_create_thread", (), || {
        SCRIPT_THREAD_SEEN.store(true, Ordering::Relaxed);
        SCRIPT_THREADS_ASKED.fetch_add(1, Ordering::Relaxed);
        let block_story = BLOCK_STORY_SCRIPTS.load(Ordering::Relaxed);
        let story_on = crate::boot_spawn::story_script_wanted();
        if (!block_story && !story_on) || regs.is_null() {
            return;
        }
        // SAFETY: `regs` is our valid 16-byte aligned HookRegs frame.
        let r = unsafe { &mut *regs };
        let prog_hash = r.rcx as u32;
        let extra: &[u32] = if block_story {
            extra_denied_scripts()
        } else {
            &[]
        };
        if refuse_script_thread(prog_hash, block_story, story_on, extra) {
            SCRIPT_THREADS_REFUSED.fetch_add(1, Ordering::Relaxed);
            r.rcx = 0;
            if prog_hash == STORY_RESTARTED_SCRIPT
                && !STORY_RESTART_REFUSAL_LOGGED.swap(true, Ordering::Relaxed)
            {
                crate::diag_log::log(
                    "story_scripts",
                    &format!("refused restart prog_hash=0x{prog_hash:08x} block_story={block_story}"),
                );
            }
        }
    });
}

/// Returns `true` when any AOB-resolved frontend/loading-screen or pause global is active.
/// Gracefully returns `false` for unresolved optional globals on unknown future builds.
fn is_frontend_or_paused(base: usize, ext: &ResolvedExtendedSync) -> bool {
    let flag_active = |rva: Option<usize>| -> bool {
        let Some(rva) = rva else {
            return false;
        };
        let addr = base.wrapping_add(rva);
        if !is_readable_range(addr, 1) {
            return true;
        }
        // SAFETY: verified committed readable byte at AOB-resolved global flag.
        unsafe { std::ptr::read_unaligned(addr as *const u8) != 0 }
    };
    flag_active(ext.ui_frontend_active)
        || flag_active(ext.user_pause)
        || flag_active(ext.menu_pause)
        || flag_active(ext.sys_pause)
}

/// A story move undone from further than this also has its landing watched.
const STORY_MOVE_FAR_M: f32 = 100.0;
/// How many undone story moves are logged one by one; after that every hundredth.
const STORY_MOVE_LOG_FIRST: u32 = 40;

/// Whether a move of the player that the story script made is undone (the default) or only
/// logged (test setting `AMERICASM_STORY_MOVES=log`). Read once.
fn story_moves_undo() -> bool {
    static UNDO: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *UNDO.get_or_init(|| {
        crate::story_moves::undo_on(std::env::var("AMERICASM_STORY_MOVES").ok().as_deref())
    })
}

/// Reads `weapon_hash` from the console `giveweapon` payload `{"weapon_hash":N}`.
/// Where the server put the `/veh` car of `cta:vehicles:spawned` (`{owner, x, y, z, ...}`),
/// when the car is `me`'s.
/// Where the spawn landing guard should hold the player: the boot spawn spot when the ped is
/// within 5 m of it across the ground. The height is not compared, because by world_ready a ped
/// whose ground was not streamed in may already be tens of metres under it; a ped below the
/// spawn height is held at the spawn height so the guard puts it back up.
fn spawn_guard_spot(ped: [f32; 3], spawn: [f32; 3]) -> Option<[f32; 3]> {
    let (dx, dy) = (ped[0] - spawn[0], ped[1] - spawn[1]);
    if !dx.is_finite() || !dy.is_finite() || dx * dx + dy * dy > 25.0 || !ped[2].is_finite() {
        return None;
    }
    Some([ped[0], ped[1], ped[2].max(spawn[2])])
}

fn own_vehicle_spawn_pos(args: &[ScriptValue], me: PlayerId) -> Option<[f32; 3]> {
    let Some(ScriptValue::Map(m)) = args.first() else {
        return None;
    };
    let num = |k: &str| match m.get(k) {
        Some(ScriptValue::Int(v)) => Some(*v as f64),
        Some(ScriptValue::Float(v)) => Some(*v),
        _ => None,
    };
    let owner = num("owner")?;
    if owner != f64::from(me.raw()) {
        return None;
    }
    let pos = [num("x")? as f32, num("y")? as f32, num("z")? as f32];
    pos.iter().all(|v| v.is_finite()).then_some(pos)
}

fn parse_admin_weapon_hash(payload: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(payload).ok()?;
    let rest = &text[text.find("\"weapon_hash\"")? + "\"weapon_hash\"".len()..];
    let digits: String = rest
        .trim_start_matches([' ', ':'])
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse::<u32>().ok().filter(|&h| h != 0)
}

/// Whether a `cta:spawn:ServerRespawn` Lua NetEvent payload is the server's join spawn
/// (`reason = "join"`), as opposed to a death or medic respawn.
fn lua_server_respawn_is_join(payload: &[u8]) -> bool {
    let Ok(args) = decode_script_args(payload) else {
        return false;
    };
    matches!(
        args.first(),
        Some(ScriptValue::Map(map))
            if matches!(map.get("reason"), Some(ScriptValue::Str(r)) if r == "join")
    )
}

/// Parses a `cta:spawn:ServerRespawn` Lua NetEvent payload (`{ x, y, z, heading }`) into a
/// [`ServerRespawn`] directive so fresh standalone clients teleport cleanly to the server spawn.
/// Whether a native respawn from the server is for this player (the server sends it to everyone
/// in the player's bucket).
fn server_respawn_is_ours(local: Option<PlayerId>, respawn: &ServerRespawn) -> bool {
    local == Some(respawn.player_id)
}

fn parse_lua_server_respawn(payload: &[u8]) -> Option<ServerRespawn> {
    let args = decode_script_args(payload).ok()?;
    let ScriptValue::Map(map) = args.first()? else {
        return None;
    };
    let as_f32 = |key: &str| -> Option<f32> {
        match map.get(key)? {
            ScriptValue::Float(v) if v.is_finite() => Some(*v as f32),
            ScriptValue::Int(v) => Some(*v as f32),
            _ => None,
        }
    };
    let pos = [as_f32("x")?, as_f32("y")?, as_f32("z")?];
    if !is_valid_world_pos(pos) {
        return None;
    }
    let heading = as_f32("heading").unwrap_or(0.0);
    Some(ServerRespawn {
        player_id: PlayerId::NONE,
        pos,
        heading,
        ped_model: 0,
        health: 200.0,
    })
}

/// Safely reads local player's sector-decoded `[f32; 3]`, heading, and `ped_model`.
pub fn read_local_player_state(ped: usize) -> Option<PlayerState> {
    if !is_readable_range(ped, 0xA0) {
        return None;
    }
    // SAFETY: verified `[ped, ped + 0xA0)` is committed & readable.
    let block = unsafe { std::slice::from_raw_parts(ped as *const u8, 0xA0) };
    // Strip low 4-bit host engine pointer tags before dereferencing `CBaseModelInfo*`.
    let model_info = untag_ptr(u64::from_le_bytes(block[0x20..0x28].try_into().ok()?));
    let m44 = f32::from_le_bytes(block[0x44..0x48].try_into().ok()?);
    let m54 = f32::from_le_bytes(block[0x54..0x58].try_into().ok()?);
    let local_x = f32::from_le_bytes(block[0x70..0x74].try_into().ok()?);
    let local_y = f32::from_le_bytes(block[0x74..0x78].try_into().ok()?);
    let z = f32::from_le_bytes(block[0x78..0x7C].try_into().ok()?);
    let sector_x = i16::from_le_bytes(block[0x7C..0x7E].try_into().ok()?);
    let sector_y = i16::from_le_bytes(block[0x7E..0x80].try_into().ok()?);

    let world_x = local_x + f32::from(sector_x) * WORLD_SECTOR_SCALE;
    let world_y = local_y + f32::from(sector_y) * WORLD_SECTOR_SCALE;
    let heading = m44.atan2(m54);
    if !world_x.is_finite() || !world_y.is_finite() || !z.is_finite() || !heading.is_finite() {
        return None;
    }

    let ped_model = if model_info != 0 {
        model_info
            .checked_add(0x60)
            .and_then(read_u64_safe)
            .unwrap_or(0)
    } else {
        0
    };

    Some(PlayerState {
        pos: [world_x, world_y, z],
        heading,
        ped_model,
        ..PlayerState::default()
    })
}

/// Reads an entity's full rotation (`right`, `forward`, `up` columns at `+0x40/+0x50/+0x60`, the
/// layout `read_local_player_state` takes the heading from and remote vehicles are written with)
/// as a unit quaternion `[x, y, z, w]`.
pub fn read_entity_rotation_quat(entity: usize) -> Option<[f32; 4]> {
    if !is_readable_range(entity, 0x70) {
        return None;
    }
    // SAFETY: verified `[entity, entity + 0x70)` is committed & readable.
    let block = unsafe { std::slice::from_raw_parts(entity as *const u8, 0x70) };
    let f = |off: usize| -> Option<f32> {
        Some(f32::from_le_bytes(
            block.get(off..off + 4)?.try_into().ok()?,
        ))
    };
    let col = |off: usize| -> Option<[f32; 3]> { Some([f(off)?, f(off + 4)?, f(off + 8)?]) };
    let (c0, c1, c2) = (col(0x40)?, col(0x50)?, col(0x60)?);
    // Reject anything that is not close to a rotation (unit, orthogonal columns).
    let len = |c: [f32; 3]| (c[0] * c[0] + c[1] * c[1] + c[2] * c[2]).sqrt();
    let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    if [c0, c1, c2].iter().any(|&c| (len(c) - 1.0).abs() > 0.05)
        || dot(c0, c1).abs() > 0.05
        || dot(c0, c2).abs() > 0.05
        || dot(c1, c2).abs() > 0.05
    {
        return None;
    }
    quat_from_rotation_columns(c0, c1, c2)
}

/// Pose of the vehicle the local player drove at the previous state send.
#[derive(Clone, Copy, Debug)]
pub struct LocalVehicleMotion {
    pub ptr: usize,
    pub at: Instant,
    pub pos: [f32; 3],
    pub rot_quat: [f32; 4],
    pub vel: [f32; 3],
    pub ang_vel: [f32; 3],
}

impl LocalVehicleMotion {
    /// Velocity and angular velocity from the previous pose to this one, lightly smoothed. Falls
    /// back to `fallback_vel` and zero spin after a vehicle change, a long gap or a teleport.
    pub fn velocities_to(
        &self,
        ptr: usize,
        now: Instant,
        pos: [f32; 3],
        rot_quat: [f32; 4],
        fallback_vel: [f32; 3],
    ) -> ([f32; 3], [f32; 3]) {
        let dt = now.saturating_duration_since(self.at).as_secs_f32();
        let d = [
            pos[0] - self.pos[0],
            pos[1] - self.pos[1],
            pos[2] - self.pos[2],
        ];
        let dist_sq = d[0] * d[0] + d[1] * d[1] + d[2] * d[2];
        if ptr != self.ptr || !(0.005..=0.25).contains(&dt) || dist_sq > 25.0 * 25.0 {
            return (fallback_vel, [0.0; 3]);
        }
        let raw_vel = [d[0] / dt, d[1] / dt, d[2] / dt];
        let raw_ang = angular_velocity_between(self.rot_quat, rot_quat, dt);
        let blend = |prev: [f32; 3], raw: [f32; 3]| {
            let v = [
                prev[0] + (raw[0] - prev[0]) * 0.6,
                prev[1] + (raw[1] - prev[1]) * 0.6,
                prev[2] + (raw[2] - prev[2]) * 0.6,
            ];
            if v.iter().all(|c| c.is_finite()) {
                v
            } else {
                [0.0; 3]
            }
        };
        // The relay projects these values forward. Once two poses agree,
        // carrying 40% of the old speed sends a stopped car past the curb.
        // Keep filtering a repeated read if physics still reports motion.
        let vel = if dist_sq == 0.0 && fallback_vel.iter().all(|v| v.abs() < 0.05) {
            [0.0; 3]
        } else {
            blend(self.vel, raw_vel)
        };
        let angular = if raw_ang == [0.0; 3] {
            [0.0; 3]
        } else {
            blend(self.ang_vel, raw_ang)
        };
        (vel, angular)
    }
}

/// Resolves a ped ECS component pointer (`slot`: e.g. `PED_COMP_PHYSICS_SLOT = 0x32` or
/// `PED_COMP_VEHICLE_SLOT = 0x47`) via AOB-resolved `ped_comp_stride`/`ped_comp_map`/`ped_comp_pools`.
fn read_ped_component_ptr(
    base: usize,
    ext: &ResolvedExtendedSync,
    ped_handle: u32,
    slot: usize,
    min_elem_size: usize,
) -> Option<usize> {
    let (Some(stride_rva), Some(map_rva), Some(pools_rva)) =
        (ext.ped_comp_stride, ext.ped_comp_map, ext.ped_comp_pools)
    else {
        return None;
    };
    let ped_idx = (ped_handle & 0x1_ffff) as usize;
    let stride = read_u32_safe(base + stride_rva)? as usize;
    let map_ptr = untag_ptr(read_u64_safe(base + map_rva)?);
    let pools_ptr = untag_ptr(read_u64_safe(base + pools_rva)?);
    if stride <= slot || map_ptr == 0 || pools_ptr == 0 {
        return None;
    }
    let slot_addr = map_ptr.saturating_add((ped_idx * stride + slot) * 2);
    let comp_idx = read_u16_safe(slot_addr)?;
    if comp_idx == 0xffff {
        return None;
    }
    let pool_base = untag_ptr(read_u64_safe(pools_ptr + slot * 16)?);
    let elem_size = read_u64_safe(pools_ptr + slot * 16 + 8)? as usize;
    if pool_base == 0 || elem_size < min_elem_size {
        return None;
    }
    Some(pool_base.saturating_add(usize::from(comp_idx) * elem_size))
}

/// Reads live local combat input flags `(is_aiming, is_crouching)` without interfering with overlay/NUI focus.
#[cfg(all(windows, target_arch = "x86_64"))]
fn poll_local_combat_input() -> (bool, bool) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    const VK_RBUTTON: i32 = 0x02;
    const VK_LCONTROL: i32 = 0xA2;
    let aiming = (unsafe { GetAsyncKeyState(VK_RBUTTON) } as u16 & 0x8000) != 0;
    let crouching = (unsafe { GetAsyncKeyState(VK_LCONTROL) } as u16 & 0x8000) != 0;
    (aiming, crouching)
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
fn poll_local_combat_input() -> (bool, bool) {
    (false, false)
}

/// Regular presence refresh; Discord allows 5 updates in 20 s.
const DISCORD_PRESENCE_REFRESH: Duration = Duration::from_secs(15);
/// Soonest a script's change is sent after the last update.
const DISCORD_PRESENCE_MIN_GAP: Duration = Duration::from_secs(4);

/// Whether the presence should be sent now: every 15 s, or 4 s after the last one when a script
/// changed it.
fn discord_presence_due(last: Option<Instant>, dirty: bool, now: Instant) -> bool {
    last.is_none_or(|t| {
        let since = now.saturating_duration_since(t);
        since >= DISCORD_PRESENCE_REFRESH || (dirty && since >= DISCORD_PRESENCE_MIN_GAP)
    })
}

/// The Discord application to show: the server script's (its images belong to it), else the
/// player's own, unless the player turned presence off.
fn presence_app_id<'a>(
    allowed: bool,
    script: Option<&'a str>,
    player: Option<&'a str>,
) -> Option<&'a str> {
    allowed.then(|| script.or(player)).flatten()
}

/// `AMERICASM_DISCORD_PRESENCE=0` (or `off`, `false`) turns Discord presence off, read once.
fn discord_presence_allowed() -> bool {
    static ALLOWED: OnceLock<bool> = OnceLock::new();
    *ALLOWED.get_or_init(|| {
        std::env::var("AMERICASM_DISCORD_PRESENCE").map_or(true, |v| {
            !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no")
        })
    })
}

/// `AMERICASM_DISCORD_APP_ID`, read once: the script tick asks every frame, and an environment
/// lookup takes the process environment lock and allocates.
fn discord_app_id() -> Option<&'static str> {
    static ID: OnceLock<Option<String>> = OnceLock::new();
    ID.get_or_init(|| {
        std::env::var("AMERICASM_DISCORD_APP_ID")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    })
    .as_deref()
}

/// Off Windows (unit tests) there is no game window to lose focus to.
#[cfg(not(windows))]
pub(crate) fn game_window_is_foreground() -> bool {
    true
}

/// `true` when the foreground window belongs to this (game) process. `GetAsyncKeyState` is
/// global, so key and click polls must not count input typed into another app.
#[cfg(windows)]
pub(crate) fn game_window_is_foreground() -> bool {
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };
    let fg = unsafe { GetForegroundWindow() };
    let mut fg_pid = 0u32;
    !fg.is_null()
        && unsafe { GetWindowThreadProcessId(fg, &mut fg_pid) } != 0
        && fg_pid == unsafe { GetCurrentProcessId() }
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn poll_local_fire_input() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    const VK_LBUTTON: i32 = 0x01;
    game_window_is_foreground() && (unsafe { GetAsyncKeyState(VK_LBUTTON) } as u16 & 0x8000) != 0
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
fn poll_local_fire_input() -> bool {
    false
}

/// Reads local player pose, physics velocity (`PED_COMP_PHYSICS = 0x32` at `+0x620`), live weapon,
/// combat flags (`AIMING`/`DEAD`/`SPRINTING`/`CROUCHING`), and multi-seat vehicle occupancy
/// (`PED_COMP_VEHICLE = 0x47`, `PED_IN_VEHICLE_BIT = 0x20` at `+0x10`, `seat_idx = 0..=15`).
/// Starts watching the landing at a teleport's spot, and asks for the collision there.
fn start_landing_guard(
    rt: &mut AsiRuntime,
    title: DiscoveredTitle,
    pos: [f32; 3],
    heading: f32,
    now: Instant,
) {
    // SAFETY: main script tick thread with a valid `title`.
    let _ = unsafe { StandaloneWorldSync::engine_request_collision_at(title, pos) };
    rt.record_ped_landing(pos, heading, now);
    crate::local_action::settle(now);
}

/// Stamps a local `PlayerState` with the transport clock value captured when the ped pose was
/// read from engine memory so `ClientTransport::send_local_state` preserves capture time across
/// any after-read frame hitch.
fn stamp_local_capture_time(state: &mut PlayerState, capture_tick_ms: u32) {
    if capture_tick_ms != 0 {
        state.tick_ms = capture_tick_ms;
    }
}

fn read_local_player_state_with_vehicle(
    base: usize,
    ext: &ResolvedExtendedSync,
    cv: &ResolvedCombatVehicleSync,
    ped: usize,
    local_downed: bool,
    world: &StandaloneWorldSync,
    capture_tick_ms: u32,
) -> (Option<PlayerState>, Option<usize>) {
    let Some(mut state) = read_local_player_state(ped) else {
        return (None, None);
    };
    stamp_local_capture_time(&mut state, capture_tick_ms);
    let mut veh_ptr_out: Option<usize> = None;
    let ped_handle = read_u32_safe(ped + ENTITY_HANDLE_OFF);

    if let Some(handle) = ped_handle {
        // 1. Live physics velocity `[f32; 3]` from `PED_COMP_PHYSICS = 0x32` at `+0x620`.
        if let Some(comp32) = read_ped_component_ptr(
            base,
            ext,
            handle,
            PED_COMP_PHYSICS_SLOT,
            PED_PHYSICS_VEL_OFF + 12,
        ) && is_readable_range(comp32 + PED_PHYSICS_VEL_OFF, 12)
        {
            let vx = read_f32_safe_rt(comp32 + PED_PHYSICS_VEL_OFF).unwrap_or(0.0);
            let vy = read_f32_safe_rt(comp32 + PED_PHYSICS_VEL_OFF + 4).unwrap_or(0.0);
            let vz = read_f32_safe_rt(comp32 + PED_PHYSICS_VEL_OFF + 8).unwrap_or(0.0);
            if vx.is_finite() && vy.is_finite() && vz.is_finite() {
                state.vel = [vx, vy, vz];
            }
        }

        // 2. Live equipped weapon hash via AOB-resolved `ped_get_equipped_weapon_in_slot` / `ped_comp_weapon_get`.
        state.weapon_hash = unsafe { engine_read_ped_weapon_hash(base, cv, handle) };
        // A `/gadget` item drawn straight into the hand is not in the weapon manager's table.
        let gadget = crate::world_sync::local_gadget();
        if gadget != 0
            && unsafe { crate::world_sync::engine_ped_holds_item(base, cv, handle, gadget) }
                == Some(true)
        {
            state.weapon_hash = gadget;
        }

        // 3. Only a confirmed seat may suppress on-foot movement. The comp46 interaction
        //    target can point at a car while the player is still walking towards it.
        let local_snap =
            crate::world_sync::read_local_vehicle_snapshot(base, ext, ped, handle);
        let seated_veh = local_snap.outbound_vehicle_ptr(|veh_ptr| {
            read_u8_safe(veh_ptr + ENTITY_TYPE_OFF) == Some(ENTITY_TYPE_VEHICLE)
        });
        if let Some(veh_ptr) = seated_veh
            && let Some(veh_st) = read_local_player_state(veh_ptr)
            && veh_st.ped_model != 0
        {
            state.veh_model = veh_st.ped_model;
            state.veh_pos = veh_st.pos;
            state.veh_heading = veh_st.heading;
            state.seat_idx = unsafe {
                detect_seat_with_driver(
                    base,
                    cv,
                    veh_ptr,
                    ped,
                    world.observed_driver_entry(veh_ptr),
                )
            };
            veh_ptr_out = Some(veh_ptr);
        }
    }

    let in_vehicle = veh_ptr_out.is_some();
    let engine_dead =
        unsafe { engine_is_ped_dead_or_fatal_with_ecs(base, ext, cv, ped, ped_handle) };
    let (is_aiming, is_crouching) = if crate::overlay_d3d12::is_gameplay_input_suppressed() {
        (false, false)
    } else {
        poll_local_combat_input()
    };
    crate::mouse_sens::set_armed_on_foot(
        !in_vehicle
            && !crate::overlay_d3d12::is_gameplay_input_suppressed()
            && crate::world_sync::normalize_weapon_hash(state.weapon_hash) != 0,
    );
    state.flags = compute_local_player_flags(
        in_vehicle,
        state.vel,
        state.weapon_hash,
        is_aiming,
        is_crouching,
        local_downed || engine_dead,
    );
    // Jumps, falls, vaults and climbs from the game's own movement state.
    let motion = match (ext.ped_comp_motion_data, ped_handle) {
        // SAFETY: main script tick thread; the local ped's live handle.
        (Some(rva), Some(handle)) => unsafe { crate::local_action::read_motion(base, rva, handle) },
        _ => None,
    };
    state.flags |= crate::local_action::observe(
        motion,
        state.pos,
        state.vel[2],
        !in_vehicle && !(local_downed || engine_dead),
        Instant::now(),
    );
    // Reloading and knocked over, for other players' copies.
    // SAFETY: main script tick thread; the local ped's live pointer.
    let ped_guid = unsafe { crate::world_sync::entity_ptr_to_native_guid(base, cv, ped) };
    // SAFETY: main script tick thread; `ped_guid` is the local ped's live handle.
    state.flags |= unsafe {
        crate::ped_action_bits::local_bits(ped_guid, !in_vehicle && !(local_downed || engine_dead))
    };
    (Some(state), veh_ptr_out)
}

fn read_f32_safe_rt(addr: usize) -> Option<f32> {
    read_u32_safe(addr).map(f32::from_bits)
}

fn read_u16_safe(addr: usize) -> Option<u16> {
    if !is_readable_range(addr, 2) {
        return None;
    }
    Some(unsafe { std::ptr::read_unaligned(addr as *const u16) })
}

fn bag_value_as_economy_amount(val: &BagValue) -> Option<i64> {
    match val {
        BagValue::Int(v) => Some(*v),
        BagValue::Float(f) if f.is_finite() => Some(f.round() as i64),
        BagValue::Str(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Parses `"cash"` and `"bank"` balances from `"economy:balance"` JSON strings.
pub fn parse_economy_balance_json(raw: &str) -> (Option<i64>, Option<i64>) {
    fn extract_field(raw: &str, key: &str) -> Option<i64> {
        let needle = format!("\"{key}\"");
        let idx = raw.find(&needle)?;
        let after_key = &raw[idx + needle.len()..];
        let colon = after_key.find(':')?;
        let mut rest = after_key[colon + 1..].trim_start();
        if let Some(quoted) = rest.strip_prefix('"') {
            let end = quoted.find('"')?;
            return quoted[..end].trim().parse::<i64>().ok();
        }
        let end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '-'))
            .unwrap_or(rest.len());
        rest = &rest[..end];
        rest.parse::<i64>().ok()
    }
    (extract_field(raw, "cash"), extract_field(raw, "bank"))
}

/// Reads the local player's `(cash, bank)` from State Bags (`"player:economy:{cash,bank}"`,
/// `"economy:{cash,bank}"`, AND `"economy:balance"` JSON on both `Player` and `Entity` targets).
pub fn read_local_economy_balances(
    transport: &ClientTransport,
    local_pid: PlayerId,
) -> (Option<i64>, Option<i64>) {
    let mut cash: Option<i64> = None;
    let mut bank: Option<i64> = None;
    let targets = [
        BagTarget::Player(local_pid),
        BagTarget::Entity(NetEntityId(u32::from(local_pid.raw()))),
    ];
    for target in targets {
        if cash.is_none() {
            cash = ["player:economy:cash", "economy:cash", "cash"]
                .iter()
                .find_map(|k| {
                    transport
                        .get_state_bag(target, k)
                        .and_then(bag_value_as_economy_amount)
                });
        }
        if bank.is_none() {
            bank = ["player:economy:bank", "economy:bank", "bank"]
                .iter()
                .find_map(|k| {
                    transport
                        .get_state_bag(target, k)
                        .and_then(bag_value_as_economy_amount)
                });
        }
        if (cash.is_none() || bank.is_none())
            && let Some(BagValue::Str(json)) = transport.get_state_bag(target, "economy:balance")
        {
            let (jc, jb) = parse_economy_balance_json(json);
            if cash.is_none() {
                cash = jc;
            }
            if bank.is_none() {
                bank = jb;
            }
        }
        if cash.is_some() && bank.is_some() {
            break;
        }
    }
    (cash, bank)
}

/// Non-destructively hides SP story/activity blips in `g_BlipPool` while preserving
/// the local player blip (both direct-pointer `CRegdEntityBlipTarget` and pool-slot
/// `CEntityBlipTarget` / `EntityEx`) and Compass N/S/E/W (`0xd981_9535`).
///
/// Uses host engine's exact `fwPool<CBlip>` layout: `u32` flags at `[pool+0x28]` (`cap * 4` bytes)
/// tested against `alloc_mask = u32[pool+0x30]` (`(slot_flags & alloc_mask) == alloc_mask` for
/// occupied, `((!slot_flags) & alloc_mask) != 0` for free), skips `PENDING_DELETE`
/// (`u8[blip+0x14a] != 0`), and validates writable storage pages.
pub fn sweep_story_blips_at(
    blip_pool_global: usize,
    ped_pool_global: usize,
    local_ped: usize,
) -> usize {
    let allowlist = mp_blip_allowlist_lock()
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default();
    sweep_story_blips_with_allowlist(blip_pool_global, ped_pool_global, local_ped, &allowlist)
}

/// Pure testable variant of [`sweep_story_blips_at`] taking an explicit `allowlist` of native MP
/// blip handles (`[CBlip + 0x140]`) that must NEVER be hidden by the story-blip sweeper.
pub fn sweep_story_blips_with_allowlist(
    blip_pool_global: usize,
    ped_pool_global: usize,
    local_ped: usize,
    mp_blip_allowlist: &HashSet<u32>,
) -> usize {
    let Some(pool_ptr) = read_u64_safe(blip_pool_global)
        .map(untag_ptr)
        .filter(|&p| p != 0)
    else {
        return 0;
    };
    if !is_readable_range(pool_ptr, 0x38) {
        return 0;
    }
    let storage = read_u64_safe(pool_ptr).map(untag_ptr).unwrap_or(0);
    let stride = read_u32_safe(pool_ptr + 0x08).unwrap_or(0) as usize;
    let cap = read_u32_safe(pool_ptr + 0x0c).unwrap_or(0) as usize;
    let flags_ptr = read_u64_safe(pool_ptr + 0x28).map(untag_ptr).unwrap_or(0);
    let alloc_mask = read_u32_safe(pool_ptr + 0x30).unwrap_or(0);
    if storage == 0
        || flags_ptr == 0
        || alloc_mask == 0
        || stride != BLIP_STRIDE
        || cap == 0
        || cap > 8192
    {
        return 0;
    }
    let Some(flags_bytes) = cap.checked_mul(4) else {
        return 0;
    };
    let Some(storage_bytes) = cap.checked_mul(BLIP_STRIDE) else {
        return 0;
    };
    if !is_readable_range(flags_ptr, flags_bytes) || !is_writable_range(storage, storage_bytes) {
        return 0;
    }

    let local_ped = untag_ptr(local_ped as u64);
    let local_ped_slot = compute_local_ped_slot(ped_pool_global, local_ped);

    let mut hidden = 0usize;
    for idx in 0..cap {
        // SAFETY: `[flags_ptr, flags_ptr + cap * 4)` verified committed & readable.
        let slot_flags = unsafe { std::ptr::read_unaligned((flags_ptr + idx * 4) as *const u32) };
        if ((!slot_flags) & alloc_mask) != 0 {
            continue; // free slot
        }

        let blip = storage + idx * BLIP_STRIDE;
        // Skip blips queued for engine removal (`PENDING_DELETE`).
        // SAFETY: `[storage, storage + cap * BLIP_STRIDE)` verified committed & writable.
        if unsafe { *((blip + 0x14a) as *const u8) } != 0 {
            continue;
        }

        let name_hash = unsafe { std::ptr::read_unaligned((blip + 0x88) as *const u32) };
        if name_hash == BLIP_COMPASS_HASH {
            continue;
        }
        // Preserve MP script blips explicitly registered in `MP_BLIP_ALLOWLIST` (`[CBlip + 0x140]`).
        let blip_handle = unsafe { std::ptr::read_unaligned((blip + 0x140) as *const u32) };
        if blip_handle != 0 && mp_blip_allowlist.contains(&blip_handle) {
            continue;
        }

        // Preserve local player arrow (both `CRegdEntityBlipTarget` and `CEntityBlipTarget`/`EntityEx`).
        let target_raw = unsafe { std::ptr::read_unaligned((blip + 0xb0) as *const u64) };
        let target = untag_ptr(target_raw);
        if target != 0 && local_ped != 0 {
            if target
                .checked_add(0x20)
                .and_then(read_u64_safe)
                .map(untag_ptr)
                == Some(local_ped)
            {
                continue;
            }
            if let Some(lp_slot) = local_ped_slot
                && target.checked_add(0x4a).and_then(read_u8_safe) == Some(2)
                && target
                    .checked_add(0x0c)
                    .and_then(read_u32_safe)
                    .is_some_and(|h| (h & 0x1_ffff) == lp_slot)
            {
                continue;
            }
        }

        let display_mask_ptr = (blip + 0xa9) as *mut u8;
        let flags_114_ptr = (blip + 0x114) as *mut u16;
        // SAFETY: blip slot is inside verified writable `g_BlipPool` storage.
        unsafe {
            let cur_mask = *display_mask_ptr;
            let cur_flags = std::ptr::read_unaligned(flags_114_ptr);
            if cur_mask != 0 || (cur_flags & 0x20) == 0 {
                *display_mask_ptr = 0;
                std::ptr::write_unaligned(flags_114_ptr, cur_flags | 0x20);
                hidden += 1;
            }
        }
    }
    hidden
}

/// Scans host engine `fwPool<CPed>` occupation flags at `[pool+0x28]` against `alloc_mask` (`[pool+0x30]`),
/// matching `mp.rs` (`((!slot_flags) & alloc_mask) == 0` for occupied slots).
pub fn ped_pool_occupied_count(ped_pool_global: usize) -> u32 {
    let Some(pool_ptr) = read_u64_safe(ped_pool_global)
        .map(untag_ptr)
        .filter(|&p| p != 0)
    else {
        return 0;
    };
    if !is_readable_range(pool_ptr, 0x38) {
        return 0;
    }
    let cap = read_u32_safe(pool_ptr + 0x0c).unwrap_or(0) as usize;
    let flags_ptr = read_u64_safe(pool_ptr + 0x28).map(untag_ptr).unwrap_or(0);
    let alloc_mask = read_u32_safe(pool_ptr + 0x30).unwrap_or(0);
    if flags_ptr == 0 || alloc_mask == 0 || cap == 0 || cap > 65_536 {
        return 0;
    }
    let scan_cap = cap.min(4096);
    let Some(flags_bytes) = scan_cap.checked_mul(4) else {
        return 0;
    };
    if !is_readable_range(flags_ptr, flags_bytes) {
        return 0;
    }
    let mut occupied = 0u32;
    for idx in 0..scan_cap {
        // SAFETY: `[flags_ptr, flags_ptr + scan_cap * 4)` verified committed & readable.
        let slot_flags = unsafe { std::ptr::read_unaligned((flags_ptr + idx * 4) as *const u32) };
        if ((!slot_flags) & alloc_mask) == 0 {
            occupied = occupied.saturating_add(1);
        }
    }
    occupied
}

fn compute_local_ped_slot(ped_pool_global: usize, local_ped: usize) -> Option<u32> {
    if local_ped == 0 {
        return None;
    }
    let pool_ptr = read_u64_safe(ped_pool_global)
        .map(untag_ptr)
        .filter(|&p| p != 0)?;
    if !is_readable_range(pool_ptr, 0x18) {
        return None;
    }
    let storage = read_u64_safe(pool_ptr).map(untag_ptr)?;
    let stride = read_u32_safe(pool_ptr + 0x08)? as usize;
    let cap = read_u32_safe(pool_ptr + 0x0c)? as usize;
    if storage == 0 || stride == 0 || cap == 0 || local_ped < storage {
        return None;
    }
    let diff = local_ped - storage;
    if !diff.is_multiple_of(stride) {
        return None;
    }
    let slot = diff / stride;
    if slot < cap {
        u32::try_from(slot).ok()
    } else {
        None
    }
}

fn read_u8_safe(addr: usize) -> Option<u8> {
    if !is_readable_range(addr, 1) {
        return None;
    }
    // SAFETY: verified 1 byte committed & readable.
    Some(unsafe { *(addr as *const u8) })
}

fn read_u64_safe(addr: usize) -> Option<u64> {
    if !is_readable_range(addr, 8) {
        return None;
    }
    // SAFETY: verified 8 bytes committed & readable.
    Some(unsafe { std::ptr::read_unaligned(addr as *const u64) })
}

fn read_u32_safe(addr: usize) -> Option<u32> {
    if !is_readable_range(addr, 4) {
        return None;
    }
    // SAFETY: verified 4 bytes committed & readable.
    Some(unsafe { std::ptr::read_unaligned(addr as *const u32) })
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

/// Computes the directory containing the loaded DLL module on Windows.
///
/// # Safety
/// `hmodule` must be a valid `HMODULE` passed by Windows `DllMain` or null.
#[cfg(all(windows, target_arch = "x86_64"))]
pub unsafe fn dll_dir_from_hmodule(hmodule: *mut core::ffi::c_void) -> Option<PathBuf> {
    use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;
    let mut buf = [0u16; 1024];
    // SAFETY: querying module path of our own HMODULE.
    let len = unsafe { GetModuleFileNameW(hmodule, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    let path = PathBuf::from(String::from_utf16_lossy(&buf[..len]));
    path.parent().map(Path::to_path_buf)
}

/// Global state bag a gamemode sets while it runs its own character flow first (asx-identity:
/// selection and the identity form). The platform creator then waits for the server to begin
/// it (`BeginCreator` sets the player's `creator:active` bag) instead of opening on join.
pub(crate) const CREATOR_DEFERRED_BAG: &str = "americasm:creator_deferred";
/// Player state bag `BeginCreator` sets when the server opens the creator session.
const CREATOR_ACTIVE_BAG: &str = "creator:active";

/// `true` while the creator must not open yet: deferred by the gamemode and not begun.
fn creator_waits_for_server(rt: &AsiRuntime) -> bool {
    let bags = rt.transport.state_bags();
    let active = rt
        .transport
        .local_player_id()
        .and_then(|me| bags.get(BagTarget::Player(me), CREATOR_ACTIVE_BAG));
    creator_waits(bags.get(BagTarget::Global, CREATOR_DEFERRED_BAG), active)
}

fn creator_deferred_by_server(rt: &AsiRuntime) -> bool {
    matches!(
        rt.transport.state_bags().get(BagTarget::Global, CREATOR_DEFERRED_BAG),
        Some(BagValue::Bool(true))
    )
}

fn creator_waits(deferred: Option<&BagValue>, active: Option<&BagValue>) -> bool {
    matches!(deferred, Some(BagValue::Bool(true))) && !matches!(active, Some(BagValue::Bool(true)))
}

/// The longest a server loading page waits for `americasm:playerReady` once the world is
/// ready, unless a spawn hold keeps it up.
const PLAYER_READY_LONGEST: Duration = Duration::from_secs(90);

/// What a server script asked for the local player (`SetPlayerSpawnHold`,
/// `SetPlayerInvincible`).
fn own_spawn_guard(rt: &AsiRuntime) -> SpawnGuard {
    rt.transport
        .local_player_id()
        .map(|me| SpawnGuard::from_bags(rt.transport.state_bags(), me))
        .unwrap_or_default()
}

/// What decides whether the player is fully in (see [`player_ready_now`]).
#[derive(Clone, Copy)]
struct PlayerReadyInputs {
    world_ready: bool,
    /// The landing guard still holds the player on the spawn spot.
    landing_pending: bool,
    /// The Creator is open or about to open.
    creator_pending: bool,
    /// A character swap is queued or under way.
    swap_pending: bool,
    /// The model of the player's saved character, when it has one.
    wanted_model: Option<u64>,
    /// The model the player's ped has now.
    ped_model: u64,
}

/// The player is fully in: the world is ready, the player stands on the server's spawn, and
/// the ped is the saved character (no swap left). Resources get `americasm:playerReady` then.
fn player_ready_now(i: &PlayerReadyInputs) -> bool {
    i.world_ready
        && !i.landing_pending
        && !i.creator_pending
        && !i.swap_pending
        && i.wanted_model.is_none_or(|m| m == i.ped_model)
}

/// Whether the server's loading page may count the player as in the world: once
/// `americasm:playerReady` went out, so the character swap happens behind it. A spawn hold keeps
/// it up (to the page's own limit); without one it waits at most [`PLAYER_READY_LONGEST`].
fn loading_page_may_close(
    entered_world: bool,
    player_ready: bool,
    held: bool,
    world_ready_for: Option<Duration>,
) -> bool {
    if !entered_world || held {
        return false;
    }
    player_ready || world_ready_for.is_some_and(|d| d >= PLAYER_READY_LONGEST)
}

/// Tells the client resources (`americasm:playerReady(x, y, z, heading)`) and the server
/// (`americasm:playerReady` with `source`) that the player is fully in.
fn send_player_ready(rt: &mut AsiRuntime, pos: [f32; 3], heading: f32, model: u64) {
    crate::diag_log::log(
        "player_ready",
        &format!(
            "pos=[{:.1},{:.1},{:.1}] model=0x{model:016x}",
            pos[0], pos[1], pos[2]
        ),
    );
    let flush = rt.resources.dispatch_local_event(
        PLAYER_READY_EVENT,
        vec![
            ScriptValue::Float(f64::from(pos[0])),
            ScriptValue::Float(f64::from(pos[1])),
            ScriptValue::Float(f64::from(pos[2])),
            ScriptValue::Float(f64::from(heading)),
        ],
    );
    apply_client_script_flush(rt, flush);
    if let Ok(payload) = americasm_scripting::encode_script_args(&[])
        && let Err(err) = rt.transport.send_script_event(PLAYER_READY_EVENT, &payload)
    {
        report_script_event_refused(PLAYER_READY_EVENT, payload.len(), &err);
    }
}

/// Returns `true` when a returning `character_locked` player needs a local model swap:
/// either their current ped model differs from `saved_model`, OR Save-Free Boot created the
/// initial ped before live Story Lucia/Jason `+0x1C0/+0x1D8` protagonist metadata pointers were
/// ready and we haven't triggered the one-shot protagonist re-swap yet (P1-5).
/// A ped the client made itself (`first_local_swap_done`) already has those fields, so it never
/// gets the one-shot re-swap: a second swap in the same model and outfit 1.5 s after the first
/// showed the boot ped again and landed inside the story's timed start.
fn needs_returning_player_model_swap(
    lp_ped_model: u64,
    saved_model: u64,
    boot_protagonist_fields_applied: bool,
    reswap_done: bool,
    first_local_swap_done: bool,
) -> bool {
    saved_model != 0
        && (lp_ped_model != saved_model
            || (!boot_protagonist_fields_applied && !reswap_done && !first_local_swap_done))
}

#[cfg(test)]
mod tests {
    #[test]
    fn creator_body_settings_preserve_legacy_hips_and_shoulders_in_preview() {
        let draft = CreatorAppearanceDraft {
            ped_model: DEFAULT_RP_PED_MODEL,
            body_hip: Some(-0.2),
            body_shoulder: Some(0.7),
            ..Default::default()
        };
        let parsed = draft_to_parsed_appearance(draft);
        assert_eq!(
            americasm_proto::AppearanceSetting::list_to_text(&parsed.settings),
            "4:700,5:-200,6:-200"
        );
    }

    #[test]
    fn platform_creator_waits_for_the_gamemode_when_deferred() {
        use americasm_proto::BagValue as V;
        assert!(!super::creator_waits(None, None));
        assert!(!super::creator_waits(Some(&V::Bool(false)), None));
        assert!(super::creator_waits(Some(&V::Bool(true)), None));
        assert!(super::creator_waits(Some(&V::Bool(true)), Some(&V::Bool(false))));
        assert!(!super::creator_waits(Some(&V::Bool(true)), Some(&V::Bool(true))));
    }

    use super::*;
    use std::net::UdpSocket;

    #[test]
    fn discord_presence_uses_the_script_app_and_respects_opt_out_and_rate() {
        assert_eq!(presence_app_id(true, Some("111"), Some("222")), Some("111"));
        assert_eq!(presence_app_id(true, None, Some("222")), Some("222"));
        assert_eq!(presence_app_id(true, None, None), None);
        assert_eq!(presence_app_id(false, Some("111"), Some("222")), None);
        let t0 = Instant::now();
        assert!(discord_presence_due(None, false, t0));
        assert!(!discord_presence_due(Some(t0), true, t0 + Duration::from_secs(3)));
        assert!(discord_presence_due(Some(t0), true, t0 + Duration::from_secs(4)));
        assert!(!discord_presence_due(Some(t0), false, t0 + Duration::from_secs(14)));
        assert!(discord_presence_due(Some(t0), false, t0 + Duration::from_secs(15)));
    }

    #[test]
    fn rider_label_and_voice_follow_the_body_in_the_displayed_car() {
        let rider = PlayerId(2);
        let walker = PlayerId(3);
        // A rider's packet can be older than the car, even while the engine
        // has already carried the rider through the current frame's turn.
        let network = [8., 0., 1.2];
        let body = [7.9936, 0.32, 1.2];
        let other = [-1., 5., 0.];
        let mut riders = HashMap::from([(rider, body)]);
        let mut speakers = HashMap::from([(PlayerId(7), other)]);
        let players = [
            (
                walker,
                PlayerState {
                    pos: other,
                    ..Default::default()
                },
            ),
            (
                rider,
                PlayerState {
                    pos: network,
                    ..Default::default()
                },
            ),
        ];
        for expected in [body, network] {
            fill_speaker_positions(&mut speakers, &players, &riders);
            let tag = rider_tag_position(&riders, rider, network);
            assert_eq!(tag, [expected[0], expected[1], expected[2] + 1.15]);
            assert_eq!(speakers[&rider], expected);
            assert_eq!(speakers[&walker], other);
            assert_eq!(speakers.len(), 2);
            assert_eq!(
                players[1].1.pos, network,
                "do not mutate simulation or script input"
            );
            // Exit, unreadable seat, model change or new life next frame.
            riders.clear();
        }
    }

    #[test]
    fn push_to_talk_release_blocks_loud_audio_with_open_mic_off() {
        let mut engine = init_voice_engine(true, AudioBackendMode::Headless).unwrap();
        engine.set_vad_enabled(false);
        let loud = [16_000i16; americasm_voice::OPUS_FRAME_SAMPLES];
        engine.set_push_to_talk(true);
        engine.push_capture_pcm(&loud);
        assert!(engine.poll_tx_frame(PlayerId(1)).is_some());
        engine.set_push_to_talk(false);
        for _ in 0..10 {
            engine.push_capture_pcm(&loud);
            assert!(engine.poll_tx_frame(PlayerId(1)).is_none());
        }
    }

    #[test]
    fn push_to_talk_cannot_survive_disable_or_disconnect() {
        let mut rt = AsiRuntime::new();
        rt.voice_ptt = true;
        apply_voice_enabled(&mut rt, false);
        assert!(!rt.voice_ptt);
        rt.voice_ptt = true;
        rt.end_session_state();
        assert!(!rt.voice_ptt);
    }

    #[test]
    fn disabling_voice_retires_both_speaking_routes_before_reenable() {
        let now = Instant::now();
        let mut rt = AsiRuntime::new();
        apply_voice_enabled(&mut rt, true);
        rt.voice = Some(LiveAudioEngine::headless());
        apply_voice_channel(&mut rt, VoiceRange::Normal, 42);
        let incoming = [0, 42].map(|radio_freq| americasm_proto::VoiceFrame {
            speaker_id: PlayerId(if radio_freq == 0 { 2 } else { 3 }),
            seq: 1,
            codec_id: americasm_voice::CODEC_PCM16,
            sample_rate: americasm_voice::VOICE_SAMPLE_RATE_HZ,
            channels: 1,
            range: VoiceRange::Normal,
            radio_freq,
            data: vec![1; 640],
        });
        note_speaker_activity(&mut rt.active_speakers, &incoming, 42, now);
        rt.voice.as_mut().unwrap().ingest_rx_frames(incoming, now);
        apply_voice_enabled(&mut rt, true);
        assert!(rt.voice.is_some());
        assert_eq!(rt.active_speakers.len(), 2);
        apply_voice_enabled(&mut rt, false);
        assert!(rt.voice.is_none());
        assert!(rt.active_speakers.is_empty());
        apply_voice_enabled(&mut rt, true);
        assert!(rt.active_speakers.is_empty());
        assert_eq!(rt.voice_radio_freq, 42);
    }

    #[test]
    fn radio_retune_discards_the_old_speaking_face_without_reviving_stale_proximity() {
        let start = Instant::now();
        let radio_at = start + Duration::from_millis(440);
        let frame = |id, radio_freq, seq| americasm_proto::VoiceFrame {
            speaker_id: PlayerId(id),
            seq,
            codec_id: americasm_voice::CODEC_PCM16,
            sample_rate: americasm_voice::VOICE_SAMPLE_RATE_HZ,
            channels: 1,
            range: VoiceRange::Normal,
            radio_freq,
            data: vec![1; 640],
        };
        for channel in [0, 7] {
            let mut rt = AsiRuntime::new();
            rt.voice = Some(LiveAudioEngine::headless());
            apply_voice_channel(&mut rt, VoiceRange::Normal, 42);
            note_speaker_activity(&mut rt.active_speakers, &[frame(3, 0, 1)], 42, start);
            let frames = [frame(2, 42, 1), frame(3, 42, 2), frame(4, 0, 1)];
            note_speaker_activity(&mut rt.active_speakers, &frames, 42, radio_at);
            // Retune while the first radio packet is still buffered.
            rt.voice
                .as_mut()
                .unwrap()
                .ingest_rx_frames([frames[0].clone()], radio_at);
            apply_voice_channel(&mut rt, VoiceRange::Shout, 42);
            assert_eq!(rt.active_speakers.len(), 3, "range-only changes keep radio");
            apply_voice_channel(&mut rt, VoiceRange::Shout, channel);
            assert_eq!(rt.voice.as_ref().unwrap().status().active_speakers, 0);
            assert!(
                !rt.active_speakers.contains_key(&PlayerId(2)),
                "stale radio"
            );
            assert_eq!(
                rt.active_speakers[&PlayerId(3)].last,
                start,
                "older proximity"
            );
            assert_eq!(
                rt.active_speakers[&PlayerId(4)].last,
                radio_at,
                "fresh proximity"
            );
            apply_voice_channel(&mut rt, VoiceRange::Normal, 42);
            assert!(
                !rt.active_speakers.contains_key(&PlayerId(2)),
                "retuned back"
            );
        }
    }

    #[test]
    fn late_radio_does_not_reactivate_a_speaking_face_or_extend_proximity_activity() {
        let previous = Instant::now();
        let now = previous + Duration::from_millis(440);
        let frame = |id, radio_freq| americasm_proto::VoiceFrame {
            speaker_id: PlayerId(id),
            seq: 1,
            codec_id: americasm_voice::CODEC_PCM16,
            sample_rate: americasm_voice::VOICE_SAMPLE_RATE_HZ,
            channels: 1,
            range: VoiceRange::Normal,
            radio_freq,
            data: vec![1; 640],
        };
        for listener in [0, 7] {
            let mut active = HashMap::from([(PlayerId(2), SpeakerActivity::nearby(previous))]);
            // A departed peer has already been removed. Radio traffic can cross worlds.
            let frames = [frame(2, 42), frame(3, 42), frame(4, 0), frame(5, 7)];
            note_speaker_activity(&mut active, &frames, listener, now);
            assert!(!active.contains_key(&PlayerId(3)));
            assert_eq!(active[&PlayerId(2)].last, previous);
            assert_eq!(active[&PlayerId(4)].last, now);
            assert_eq!(active.contains_key(&PlayerId(5)), listener == 7);
        }
    }

    #[test]
    fn the_voice_route_follows_the_server_bags() {
        let s = |v: &str| BagValue::Str(v.to_owned());
        assert_eq!(
            voice_channel_from_bags(Some(&s("shout")), Some(&BagValue::Int(42))),
            (Some(VoiceRange::Shout), Some(42))
        );
        assert_eq!(
            voice_channel_from_bags(Some(&s(" Whisper ")), Some(&BagValue::Float(7.0))),
            (Some(VoiceRange::Whisper), Some(7))
        );
        // Radio off when the bag is cleared; unknown or malformed values change nothing.
        assert_eq!(
            voice_channel_from_bags(Some(&s("loud")), Some(&BagValue::Null)),
            (None, Some(0))
        );
        assert_eq!(
            voice_channel_from_bags(None, Some(&BagValue::Int(-1))),
            (None, None)
        );
        assert_eq!(
            voice_channel_from_bags(None, Some(&BagValue::Float(1.5))),
            (None, None)
        );
    }

    #[test]
    fn registered_tick_allows_the_full_cold_boot_window() {
        assert!(first_tick_timeout(true) >= Duration::from_secs(240));
    }

    #[test]
    fn first_tick_timeout_allows_cold_start_but_bounds_a_broken_hook() {
        // The world-loading budget alone is 60 s *after* downloads finish.
        // Loading the graphics pipelines delayed the first tick past 45 s.
        assert!(first_tick_timeout(true) > Duration::from_secs(65));
        assert!(first_tick_timeout(true) <= Duration::from_secs(300));
        assert_eq!(first_tick_timeout(false), Duration::from_secs(45));
    }

    #[test]
    fn a_healthy_host_tick_keeps_the_network_thread_quiet() {
        let now = Instant::now();
        let fresh = Some(now);
        let stale = now.checked_sub(Duration::from_millis(200));
        // Host ABI callback or call-site hook, ticking: no background polling.
        assert!(!script_tick_stalled(true, fresh, now));
        // Ticking source that stalled (loading screen, hitch), or never ticked: poll.
        assert!(script_tick_stalled(true, stale, now));
        assert!(script_tick_stalled(true, None, now));
        // No tick source at all: always poll.
        assert!(script_tick_stalled(false, fresh, now));
    }

    #[test]
    fn local_seat_cannot_follow_a_player_into_a_new_session() {
        let mut rt = runtime_with_a_driver();
        rt.end_session_state();
        assert!(rt.local_driven_veh.is_none());
        assert!(rt.local_veh_motion.is_none());
        assert!(rt.seat_yield.is_none());
        assert!(rt.last_seat_log.is_none());
    }

    #[test]
    fn local_seat_cannot_follow_a_recreated_ped_at_the_same_address() {
        let mut rt = runtime_with_a_driver();
        rt.on_local_ped_recreated();
        assert!(rt.local_driven_veh.is_none());
        assert!(rt.local_veh_motion.is_none());
        assert!(rt.seat_yield.is_none());
        assert!(rt.last_seat_log.is_none());
    }

    fn runtime_with_a_driver() -> AsiRuntime {
        let mut rt = AsiRuntime::new();
        let now = Instant::now();
        let ptr = 0x5080;
        rt.local_driven_veh = Some((0x2134, NetEntityId(19), now, ptr));
        rt.local_veh_motion = Some(LocalVehicleMotion {
            ptr,
            at: now,
            pos: [3., 25., 81.],
            rot_quat: [0., 0., 0.6, 0.8],
            vel: [0., 11., 0.],
            ang_vel: [0., 0., 0.3],
        });
        rt.seat_yield = Some(LocalSeatYield {
            veh: ptr,
            seat: 0,
            attempt: 2,
            next_at: now,
            gave_up: true,
        });
        rt.last_seat_log = Some((ptr, 0));
        rt
    }

    #[test]
    fn parking_without_a_network_id_forgets_the_old_motion_without_creating_a_car() {
        let mut rt = runtime_with_a_driver();
        rt.local_driven_veh.as_mut().unwrap().1 = NetEntityId::NONE;
        assert!(rt.take_parked_vehicle(PlayerId(7)).is_none());
        assert!(rt.local_driven_veh.is_none());
        assert!(rt.local_veh_motion.is_none());
        assert!(rt.take_parked_vehicle(PlayerId(7)).is_none());
    }

    #[test]
    fn parking_uses_the_last_driven_pose_when_the_game_has_reused_the_slot() {
        let mut rt = runtime_with_a_driver();
        // Another entity now occupies the retired slot. Readable memory is
        // not evidence that it is the car we just left.
        let mut other = [0_u8; 0xa0];
        other[0x70..0x74].copy_from_slice(&513.0_f32.to_le_bytes());
        other[0x74..0x78].copy_from_slice(&90.0_f32.to_le_bytes());
        other[0x78..0x7c].copy_from_slice(&12.0_f32.to_le_bytes());
        let addr = other.as_ptr() as usize;
        rt.local_driven_veh.as_mut().unwrap().3 = addr;
        rt.local_veh_motion.as_mut().unwrap().ptr = addr;
        let parked = rt
            .take_parked_vehicle(PlayerId(7))
            .expect("final parked pose");
        assert_eq!(parked.pos, [3., 25., 81.]);
        assert_eq!(parked.rot_quat, [0., 0., 0.6, 0.8]);
        assert_eq!(parked.model, 0x2134);
        assert_eq!(parked.owner, PlayerId(7));
        assert_eq!(parked.net_id, NetEntityId(19));
        assert_eq!(parked.vel, [0.; 3]);
        assert_eq!(parked.ang_vel, [0.; 3]);
        assert!(parked.seat_occupants.is_empty());
        assert!(rt.take_parked_vehicle(PlayerId(7)).is_none());
        assert!(rt.local_veh_motion.is_none());
    }

    #[test]
    fn parking_requires_a_pose_sample_from_the_same_car() {
        let mut rt = runtime_with_a_driver();
        let other = [0_u8; 0xa0];
        rt.local_driven_veh.as_mut().unwrap().3 = other.as_ptr() as usize;
        assert!(rt.take_parked_vehicle(PlayerId(7)).is_none());
        assert!(rt.local_veh_motion.is_none());
        assert!(rt.local_driven_veh.is_none());
    }

    #[test]
    fn vehicle_report_waits_for_a_car_id_and_never_sends_driver_poses_as_a_passenger() {
        let now = Instant::now();
        let mut rt = AsiRuntime::new();
        let ptr = 0x5080;
        let mut state = PlayerState {
            flags: player_flags::IN_VEHICLE,
            veh_model: 0x2134,
            seat_idx: 0,
            ..PlayerState::default()
        };
        let mut report = |s: &mut PlayerState, found: Option<NetEntityId>, ms| {
            rt.prepare_vehicle_send(
                s,
                Some(ptr),
                found,
                PlayerId(2),
                now + Duration::from_millis(ms),
            )
        };
        let drive = |veh_net_id| LocalVehicleReport::Drive {
            veh_net_id,
            cur_ptr: ptr,
        };
        assert_eq!(report(&mut state, None, 0), drive(NetEntityId::NONE));
        assert_eq!(report(&mut state, None, 40), LocalVehicleReport::Skip);
        assert_eq!(report(&mut state, None, 3001), drive(NetEntityId::NONE));
        let id = NetEntityId(19);
        assert_eq!(report(&mut state, Some(id), 3035), drive(id));
        assert_eq!(state.veh_net_id, id);
        state.seat_idx = 1;
        assert_eq!(report(&mut state, Some(id), 3080), LocalVehicleReport::Skip);
        assert_eq!(state.veh_net_id, id);
        state.flags = 0;
        assert_eq!(report(&mut state, None, 3120), LocalVehicleReport::Park);
    }

    #[test]
    fn vehicle_report_does_not_drive_or_park_through_another_players_seat() {
        let now = Instant::now();
        for gave_up in [false, true] {
            let mut rt = runtime_with_a_driver();
            rt.seat_yield.as_mut().unwrap().gave_up = gave_up;
            let mut state = PlayerState {
                flags: player_flags::IN_VEHICLE,
                veh_model: 0x2134,
                seat_idx: 0,
                ..PlayerState::default()
            };
            let car = NetEntityId(19);
            let report =
                rt.prepare_vehicle_send(&mut state, Some(0x5080), Some(car), PlayerId(2), now);
            assert_eq!(report, LocalVehicleReport::Skip);
            assert!(rt.local_driven_veh.is_none());
            assert!(rt.local_veh_motion.is_none());
            assert!(rt.take_parked_vehicle(PlayerId(2)).is_none());
            // The other driver actually left while we waited. The next frame is valid.
            rt.seat_yield = None;
            assert_eq!(
                rt.prepare_vehicle_send(
                    &mut state,
                    Some(0x5080),
                    Some(car),
                    PlayerId(2),
                    now + Duration::from_millis(40)
                ),
                LocalVehicleReport::Drive {
                    veh_net_id: car,
                    cur_ptr: 0x5080
                }
            );
        }
    }

    #[test]
    fn vehicle_report_clears_the_driver_sample_when_moving_to_a_passenger_seat() {
        let mut rt = runtime_with_a_driver();
        let mut state = PlayerState {
            flags: player_flags::IN_VEHICLE,
            veh_model: 0x2134,
            seat_idx: 1,
            ..PlayerState::default()
        };
        let car = NetEntityId(19);
        let report = rt.prepare_vehicle_send(
            &mut state,
            Some(0x5080),
            Some(car),
            PlayerId(2),
            Instant::now(),
        );
        assert_eq!(report, LocalVehicleReport::Skip);
        assert!(rt.local_veh_motion.is_none());
        assert_eq!(state.veh_net_id, car);
    }

    #[test]
    fn vehicle_report_changes_ids_and_resets_velocity_when_a_vehicle_slot_is_rebound() {
        let mut rt = runtime_with_a_driver();
        rt.seat_yield = None;
        let mut state = PlayerState {
            flags: player_flags::IN_VEHICLE,
            veh_model: 0x2134,
            seat_idx: 0,
            ..PlayerState::default()
        };
        let replacement = NetEntityId(35);
        assert_eq!(
            rt.prepare_vehicle_send(
                &mut state,
                Some(0x5080),
                Some(replacement),
                PlayerId(2),
                Instant::now()
            ),
            LocalVehicleReport::Drive {
                veh_net_id: replacement,
                cur_ptr: 0x5080
            }
        );
        assert_eq!(state.veh_net_id, replacement);
        assert!(rt.local_veh_motion.is_none());
    }

    #[test]
    fn vehicle_frame_keeps_passenger_binding_between_actual_datagrams() {
        let start = Instant::now();
        for fps in [30, 60, 120] {
            let mut rt = AsiRuntime::new();
            rt.state_send = state_send::StateSendPacer::new(start);
            let mut sends = 0;
            let mut missing = 0;
            for k in 1..=fps {
                // A fresh local read every frame, as on the game thread.
                let mut local = PlayerState {
                    flags: player_flags::IN_VEHICLE,
                    seat_idx: 1,
                    veh_model: 0x2134,
                    ..PlayerState::default()
                };
                let now = start + Duration::from_secs_f64(f64::from(k) / f64::from(fps));
                let id = NetEntityId(if k <= fps / 2 { 19 } else { 35 });
                let send = rt.prepare_local_frame(&mut local, Some(0x5080), Some(id), now);
                if let Some(report) = send {
                    assert_eq!(report, LocalVehicleReport::Skip);
                    sends += 1;
                }
                missing += i32::from(local.veh_net_id != id);
            }
            assert_eq!(sends, 30, "{fps} FPS");
            assert_eq!(missing, 0, "{fps} FPS");
        }
    }

    #[test]
    fn vehicle_frame_supplies_a_bound_driver_id_before_the_next_send_but_never_on_foot() {
        let start = Instant::now();
        let mut rt = AsiRuntime::new();
        rt.state_send = state_send::StateSendPacer::new(start);
        let mut state = PlayerState {
            flags: player_flags::IN_VEHICLE,
            seat_idx: 0,
            veh_model: 0x2134,
            ..PlayerState::default()
        };
        let id = NetEntityId(19);
        assert!(
            rt.prepare_local_frame(&mut state, Some(0x5080), Some(id), start)
                .is_none()
        );
        assert_eq!(state.veh_net_id, id);
        state.flags = 0;
        state.seat_idx = -1;
        assert!(
            rt.prepare_local_frame(&mut state, None, None, start + Duration::from_millis(8))
                .is_none()
        );
        assert_eq!(state.veh_net_id, NetEntityId::NONE);
    }

    #[test]
    fn vehicle_correction_only_uses_the_cached_driver_car_at_its_current_address() {
        let mut rt = runtime_with_a_driver();
        rt.seat_yield = None;
        let driver = PlayerState {
            flags: player_flags::IN_VEHICLE,
            veh_model: 0x2134,
            seat_idx: 0,
            ..PlayerState::default()
        };
        let id = Some(NetEntityId(19));
        assert_eq!(
            rt.correction_vehicle(Some(0x5080), Some(&driver), id),
            Some(0x5080)
        );
        assert_eq!(rt.correction_vehicle(Some(0x5088), Some(&driver), id), None);
        assert_eq!(rt.correction_vehicle(None, Some(&driver), id), None);
        rt.reset_local_seat();
        assert_eq!(rt.correction_vehicle(Some(0x5080), Some(&driver), id), None);
    }

    #[test]
    fn vehicle_correction_cannot_move_a_car_after_a_seat_change_before_the_next_send() {
        let mut rt = runtime_with_a_driver();
        rt.seat_yield = None;
        let mut state = PlayerState {
            flags: player_flags::IN_VEHICLE,
            veh_model: 0x2134,
            seat_idx: 1,
            ..PlayerState::default()
        };
        let id = Some(NetEntityId(19));
        let ptr = Some(0x5080);
        assert_eq!(rt.correction_vehicle(ptr, Some(&state), id), None);
        state.seat_idx = -1;
        assert_eq!(rt.correction_vehicle(ptr, Some(&state), id), None);
        state.seat_idx = 0;
        state.flags = 0;
        assert_eq!(rt.correction_vehicle(ptr, Some(&state), id), None);
        assert_eq!(rt.correction_vehicle(ptr, None, id), None);
    }

    #[test]
    fn vehicle_correction_cannot_move_a_contested_car_while_yielding_the_wheel() {
        let mut rt = runtime_with_a_driver();
        let driver = PlayerState {
            flags: player_flags::IN_VEHICLE,
            veh_model: 0x2134,
            seat_idx: 0,
            ..PlayerState::default()
        };
        let id = Some(NetEntityId(19));
        for gave_up in [false, true] {
            rt.seat_yield.as_mut().unwrap().gave_up = gave_up;
            assert_eq!(rt.correction_vehicle(Some(0x5080), Some(&driver), id), None);
        }
        rt.seat_yield.as_mut().unwrap().veh = 0x5088;
        assert_eq!(
            rt.correction_vehicle(Some(0x5080), Some(&driver), id),
            Some(0x5080)
        );
    }

    #[test]
    fn vehicle_correction_rejects_a_rebound_slot_but_accepts_a_new_network_binding() {
        let mut rt = runtime_with_a_driver();
        rt.seat_yield = None;
        let mut driver = PlayerState {
            flags: player_flags::IN_VEHICLE,
            veh_model: 0x2134,
            seat_idx: 0,
            ..PlayerState::default()
        };
        let ptr = Some(0x5080);
        let id = Some(NetEntityId(20));
        assert_eq!(rt.correction_vehicle(ptr, Some(&driver), id), None);
        rt.local_driven_veh.as_mut().unwrap().1 = NetEntityId::NONE;
        assert_eq!(rt.correction_vehicle(ptr, Some(&driver), id), ptr);
        assert_eq!(rt.correction_vehicle(ptr, Some(&driver), None), ptr);
        driver.veh_model = 0x2155;
        assert_eq!(rt.correction_vehicle(ptr, Some(&driver), None), None);
    }

    #[test]
    fn vehicle_frame_must_not_park_a_car_after_losing_the_wheel_between_sends() {
        let start = Instant::now();
        for seat in [0, 1] {
            let mut rt = runtime_with_a_driver();
            rt.state_send = state_send::StateSendPacer::new(start);
            let mut state = PlayerState {
                flags: player_flags::IN_VEHICLE,
                veh_model: 0x2134,
                seat_idx: seat,
                ..PlayerState::default()
            };
            // The engine reports a passenger seat or a contested driver
            // seat on a frame between datagrams, then we step out.
            assert!(
                rt.prepare_local_frame(
                    &mut state,
                    Some(0x5080),
                    Some(NetEntityId(19)),
                    start + Duration::from_millis(16)
                )
                .is_none()
            );
            assert_eq!(state.veh_net_id, NetEntityId(19));
            state.seat_idx = -1;
            state.flags = 0;
            assert_eq!(
                rt.prepare_local_frame(&mut state, None, None, start + Duration::from_millis(34)),
                Some(LocalVehicleReport::Park)
            );
            assert!(
                rt.take_parked_vehicle(PlayerId(7)).is_none(),
                "emitted a stale parking pose after seat {seat}"
            );
        }
    }

    #[test]
    fn vehicle_frame_still_parks_an_uncontested_driver_car_after_a_direct_exit() {
        let start = Instant::now();
        let mut rt = runtime_with_a_driver();
        rt.seat_yield = None;
        rt.state_send = state_send::StateSendPacer::new(start);
        let mut state = PlayerState {
            seat_idx: -1,
            ..PlayerState::default()
        };
        assert!(
            rt.prepare_local_frame(&mut state, None, None, start + Duration::from_millis(16))
                .is_none()
        );
        assert_eq!(
            rt.prepare_local_frame(&mut state, None, None, start + Duration::from_millis(34)),
            Some(LocalVehicleReport::Park)
        );
        assert_eq!(
            rt.take_parked_vehicle(PlayerId(7)).unwrap().net_id,
            NetEntityId(19)
        );
    }

    #[test]
    fn vehicle_frame_never_claims_another_players_seat_while_moving_over() {
        let start = Instant::now();
        let mut rt = runtime_with_a_driver();
        rt.seat_yield.as_mut().unwrap().gave_up = false;
        rt.state_send = state_send::StateSendPacer::new(start);
        let mut state = PlayerState {
            flags: player_flags::IN_VEHICLE,
            veh_model: 0x2134,
            seat_idx: 0,
            ..PlayerState::default()
        };
        let id = NetEntityId(19);
        let report = rt.prepare_local_frame(
            &mut state,
            Some(0x5080),
            Some(id),
            start + Duration::from_millis(34),
        );
        assert_eq!(
            report, None,
            "a LocalState would still claim the contested driver seat"
        );
        assert_eq!(
            state.veh_net_id, id,
            "retain the current vehicle for the local world tick"
        );
        assert!(rt.local_driven_veh.is_none());
        assert!(rt.local_veh_motion.is_none());
        rt.seat_yield = None;
        state.seat_idx = 1;
        assert_eq!(
            rt.prepare_local_frame(
                &mut state,
                Some(0x5080),
                Some(id),
                start + Duration::from_millis(68)
            ),
            Some(LocalVehicleReport::Skip)
        );
        assert_eq!((state.veh_net_id, state.seat_idx), (id, 1));
    }

    #[test]
    fn yielding_seat_does_not_consume_state_send_pacer_deadline() {
        let start = Instant::now();
        let mut rt = runtime_with_a_driver();
        rt.seat_yield.as_mut().unwrap().gave_up = false;
        rt.state_send = state_send::StateSendPacer::new(start);
        let mut state = PlayerState {
            flags: player_flags::IN_VEHICLE,
            veh_model: 0x2134,
            seat_idx: 0,
            ..PlayerState::default()
        };
        let id = NetEntityId(19);
        // Exactly at the due deadline, yielding_seat suppresses transmission.
        assert_eq!(
            rt.prepare_local_frame(
                &mut state,
                Some(0x5080),
                Some(id),
                start + Duration::from_millis(34),
            ),
            None
        );
        // 5 ms later, yield clears: pacer slot must STILL be due immediately!
        rt.seat_yield = None;
        state.seat_idx = 1;
        assert_eq!(
            rt.prepare_local_frame(
                &mut state,
                Some(0x5080),
                Some(id),
                start + Duration::from_millis(39),
            ),
            Some(LocalVehicleReport::Skip),
            "yielding_seat consumed StateSendPacer::due slot"
        );
    }

    #[test]
    fn s13_failed_local_health_or_revive_write_requeues_with_bounded_retry() {
        let mut pending = None;
        let mut retries = 0u8;
        // Transient revive failure re-queues the pending write instead of dropping it silently.
        assert!(!apply_pending_local_health_outcome(
            &mut pending,
            &mut retries,
            100.0,
            false,
            true,
            true,
            false,
            true,
        ));
        assert_eq!(pending, Some((100.0, false)));
        assert_eq!(retries, 1);
        // Subsequent tick succeeds and resets retry counter.
        let (hp, downed) = pending.take().unwrap();
        assert!(apply_pending_local_health_outcome(
            &mut pending,
            &mut retries,
            hp,
            downed,
            true,
            true,
            true,
            true,
        ));
        assert_eq!(pending, None);
        assert_eq!(retries, 0);
        // Exhausting MAX_LOCAL_HEALTH_RETRIES stops re-queueing so missing optional RVAs never loop.
        for _ in 0..=MAX_LOCAL_HEALTH_RETRIES {
            let _ = apply_pending_local_health_outcome(
                &mut pending,
                &mut retries,
                100.0,
                false,
                false,
                false,
                true,
                false,
            );
            if pending.is_none() {
                break;
            }
            pending = None;
        }
        assert_eq!(pending, None);
        assert_eq!(retries, 0);
    }

    #[test]
    fn b10_server_owns_local_death_recognizes_all_respawn_bags_and_server_switch() {
        let mut bags = americasm_proto::StateBagStore::new();
        let pid = PlayerId(4);
        assert!(!server_owns_local_death(&bags, Some(pid)));
        // Custom death resource using `death:respawnPending` (not `player:downed`).
        bags.apply_authoritative(
            BagTarget::Player(pid),
            "death:respawnPending",
            BagValue::Bool(true),
            true,
        );
        assert!(server_owns_local_death(&bags, Some(pid)));
        bags.apply_authoritative(
            BagTarget::Player(pid),
            "death:respawnPending",
            BagValue::Bool(false),
            true,
        );
        // Spawn resource setting `spawn:alive = false`.
        bags.apply_authoritative(
            BagTarget::Player(pid),
            "spawn:alive",
            BagValue::Bool(false),
            true,
        );
        assert!(server_owns_local_death(&bags, Some(pid)));
        assert!(env_death_release_timeout(true) > env_death_release_timeout(false));
    }

    #[test]
    fn a_first_start_still_building_its_graphics_cache_is_not_dropped_at_45_minutes() {
        let s = Duration::from_secs;
        let late = evaluate_first_tick_wait(
            FirstTickSource::AwaitingTitleAttach,
            s(50 * 60),
            None,
            None,
            false,
        );
        assert!(matches!(late, FirstTickWaitOutcome::GiveUp(_)));
        assert_eq!(
            hold_while_building(late, true),
            FirstTickWaitOutcome::GameStillLoading
        );
        assert!(matches!(
            hold_while_building(late, false),
            FirstTickWaitOutcome::GiveUp(_)
        ));
        // Only "no scripts at all" counts as a graphics cache build.
        assert!(no_scripts_yet(
            FirstTickSource::AwaitingTitleAttach,
            None,
            false
        ));
        assert!(no_scripts_yet(FirstTickSource::HookInstalled, None, true));
        assert!(!no_scripts_yet(FirstTickSource::HookInstalled, None, false));
        assert!(!no_scripts_yet(
            FirstTickSource::HookInstalled,
            Some(s(1)),
            true
        ));
        assert!(!no_scripts_yet(FirstTickSource::HookFailed, None, true));
    }

    #[test]
    fn a_title_still_loading_is_waited_for_and_a_broken_tick_hook_is_not() {
        let s = Duration::from_secs;
        // The title has not started its scripts: wait, past the old 240 s, up to the last resort.
        assert_eq!(no_tick_wait(s(100), None, true), NoTickWait::Wait);
        assert_eq!(
            no_tick_wait(s(720), None, true),
            NoTickWait::GameStillLoading
        );
        assert_eq!(no_tick_wait(s(45 * 60), None, true), NoTickWait::GiveUp);
        // Scripts run but our tick never comes: the hook is broken.
        assert_eq!(no_tick_wait(s(300), Some(s(30)), true), NoTickWait::Wait);
        assert_eq!(no_tick_wait(s(300), Some(s(90)), true), NoTickWait::GiveUp);
        // Without the thread detour a slow load cannot be told apart: the old 240 s rule.
        assert_eq!(no_tick_wait(s(239), None, false), NoTickWait::Wait);
        assert_eq!(no_tick_wait(s(240), None, false), NoTickWait::GiveUp);
    }

    #[test]
    fn issue39_cold_shader_compile_before_title_attach_never_claims_hook_failed() {
        let s = Duration::from_secs;
        // After 90 s of Vodka shader compilation with no title attached yet, we MUST keep waiting
        // instead of hitting the 45 s HookFailed timeout!
        assert_eq!(
            evaluate_first_tick_wait(FirstTickSource::AwaitingTitleAttach, s(90), None, None, false),
            FirstTickWaitOutcome::KeepWaiting
        );
        // Past 240 s awaiting title attach reports GameStillLoading (never blames tick hook).
        assert_eq!(
            evaluate_first_tick_wait(FirstTickSource::AwaitingTitleAttach, s(762), None, None, false),
            FirstTickWaitOutcome::GameStillLoading
        );
        // Live VODKA 0.6.3 cold pipeline load (762 s / ~12.7 min) with tick + CreateThread hooks
        // armed and no script thread seen yet keeps waiting cleanly (up to 45 min).
        assert_eq!(
            evaluate_first_tick_wait(
                FirstTickSource::HookInstalled,
                s(800),
                Some(s(762)),
                None,
                true,
            ),
            FirstTickWaitOutcome::GameStillLoading
        );
        // Once scripts start, if the tick hook stays silent for 90 s, give up with hook reason.
        let FirstTickWaitOutcome::GiveUp(broken_msg) = evaluate_first_tick_wait(
            FirstTickSource::HookInstalled,
            s(860),
            Some(s(852)),
            Some(s(90)),
            true,
        ) else {
            panic!("expected silent tick hook 90 s after scripts started to give up");
        };
        assert!(broken_msg.contains("could not hook"));
        // Only genuinely failed hook AFTER title attach reports "could not hook" at 45 s.
        let FirstTickWaitOutcome::GiveUp(msg) = evaluate_first_tick_wait(
            FirstTickSource::HookFailed,
            s(50),
            Some(s(46)),
            None,
            true,
        ) else {
            panic!("expected HookFailed to give up after 45 s post-attach");
        };
        assert!(msg.contains("could not hook"));
    }

    #[test]
    fn m3_35_01_unrendered_overlay_never_freezes_player_in_invisible_creator() {
        // Overlay hooks installed, 0 rendered frames, 0 HWND, early boot (< 5 s): wait, don't freeze!
        assert_eq!(
            evaluate_creator_overlay_gate(true, false, 0, 0, Some(Duration::from_secs(2)), true),
            CreatorOverlayGate::WaitForPresent
        );
        // After 5 s of live script ticks with 0 rendered frames / 0 HWND: bypass modal freeze!
        assert_eq!(
            evaluate_creator_overlay_gate(true, false, 0, 0, Some(Duration::from_secs(6)), true),
            CreatorOverlayGate::BypassUnrendered
        );
        // Once overlay actually renders a frame: Ready!
        assert_eq!(
            evaluate_creator_overlay_gate(true, true, 0, 0, Some(Duration::from_secs(1)), true),
            CreatorOverlayGate::Ready
        );
        // SYNC-QA-01: early CAPTURED_GAME_HWND / MEASURED_FPS before ExecuteCommandLists
        // (or stale after TDR) must NOT bypass has_rendered_frame == false!
        assert_eq!(
            evaluate_creator_overlay_gate(
                true,
                false,
                0x1234,
                60,
                Some(Duration::from_secs(1)),
                true
            ),
            CreatorOverlayGate::WaitForPresent
        );
        assert_eq!(
            evaluate_creator_overlay_gate(
                true,
                false,
                0x1234,
                60,
                Some(Duration::from_secs(6)),
                true
            ),
            CreatorOverlayGate::BypassUnrendered
        );
        assert_eq!(
            evaluate_creator_overlay_gate(true, false, 0, 60, Some(Duration::from_secs(1)), true),
            CreatorOverlayGate::WaitForPresent
        );
    }

    #[test]
    fn snd03_end_session_state_mutes_only_after_world_entry() {
        assert!(
            !should_mute_audio_on_session_end(false),
            "failed initial connect from Startup Server Browser must never mute process audio"
        );
        assert!(
            should_mute_audio_on_session_end(true),
            "disconnect after live world entry must mute process audio (V04)"
        );
        // Verify AsiRuntime::end_session_state clears entered_world_notified cleanly either way.
        let mut rt = AsiRuntime::new();
        assert!(!rt.entered_world_notified);
        rt.end_session_state();
        assert!(!rt.entered_world_notified);
        rt.entered_world_notified = true;
        rt.end_session_state();
        assert!(!rt.entered_world_notified);
    }

    #[test]
    fn wpn03_admin_giveweapon_fallback_uses_ledger_not_stale_local_ammo() {
        let mut ledger = HashMap::new();
        let pistol_a = 0x29EB_8AE0;
        let pistol_b = 0x362C_337E;
        // Earlier combat:give_weapon gave pistol_a with custom ammo = 17.
        ledger.insert(americasm_proto::game_weapons::game_item_for(pistol_a), 17);
        let stale_local_ammo = 17;
        // Later admin:giveweapon records pistol_b with LOCAL_WEAPON_DEFAULT_AMMO.
        ledger.insert(
            americasm_proto::game_weapons::game_item_for(pistol_b),
            LOCAL_WEAPON_DEFAULT_AMMO,
        );
        assert_eq!(
            resolve_local_weapon_fallback_ammo(&ledger, stale_local_ammo, pistol_b),
            LOCAL_WEAPON_DEFAULT_AMMO
        );
        assert_eq!(
            resolve_local_weapon_fallback_ammo(&ledger, stale_local_ammo, pistol_a),
            17
        );
    }

    #[test]
    fn issue35_missing_local_ped_stall_recovery_waits_for_streaming_then_retries_bounded() {
        let t0 = Instant::now();
        let mut missing_since = None;
        let mut next_retry = None;
        let mut retries = 0u32;
        // Must NEVER fire before world streaming cleared the AMD session-settle gate!
        assert!(!should_retry_missing_local_ped(
            true,
            false,
            false,
            0,
            &mut missing_since,
            &mut next_retry,
            &mut retries,
            t0,
        ));
        // Streaming enabled, ped still 0: waits LOCAL_PED_STALL_GRACE (1.5 s).
        assert!(!should_retry_missing_local_ped(
            true,
            true,
            false,
            0,
            &mut missing_since,
            &mut next_retry,
            &mut retries,
            t0,
        ));
        assert!(should_retry_missing_local_ped(
            true,
            true,
            false,
            0,
            &mut missing_since,
            &mut next_retry,
            &mut retries,
            t0 + LOCAL_PED_STALL_GRACE,
        ));
        assert_eq!(retries, 1);
        // Backoff prevents immediate retry on the very next frame.
        assert!(!should_retry_missing_local_ped(
            true,
            true,
            false,
            0,
            &mut missing_since,
            &mut next_retry,
            &mut retries,
            t0 + LOCAL_PED_STALL_GRACE + Duration::from_millis(500),
        ));
        // Once ped spawns (non-zero), state resets cleanly.
        assert!(!should_retry_missing_local_ped(
            true,
            true,
            false,
            0x2000_0000,
            &mut missing_since,
            &mut next_retry,
            &mut retries,
            t0 + LOCAL_PED_STALL_GRACE + Duration::from_secs(1),
        ));
        assert_eq!(retries, 0);
        assert!(missing_since.is_none());
    }

    #[test]
    fn landing_frame_does_not_send_a_position_that_the_guard_just_rejected() {
        use crate::world_sync::{LandingAction, LandingGuard};
        let start = Instant::now();
        for (height, ground, fallback) in [
            (62.59, Some(68.87841), None),
            (59.4, Some(68.88943), None),
            (55.6, None, None),
            (70.8, Some(70.4), Some(([-5349.0, 3500.0, 65.7], 0.0))),
        ] {
            let mut rt = AsiRuntime::new();
            rt.state_send = state_send::StateSendPacer::new(start);
            let mut guard = LandingGuard::new([-5350.9, 3501.2, 65.7], 0.0, start);
            guard.fallback = fallback;
            let now = start + Duration::from_millis(34);
            let mut state = PlayerState {
                pos: [-5350.9, 3501.2, height],
                ..PlayerState::default()
            };
            assert_eq!(
                guard.step(state.pos[2], ground, now),
                LandingAction::PutBack
            );
            rt.landing_guard = Some(guard);
            assert_eq!(
                rt.prepare_local_frame(&mut state, None, None, now),
                None,
                "the server would anchor the next correction to z={height}"
            );
            // The very next valid engine frame must reach the server.
            state.pos = guard.target;
            let landed = now + Duration::from_millis(34);
            assert_eq!(
                guard.step(state.pos[2], ground, landed),
                LandingAction::Wait
            );
            rt.landing_guard = Some(guard);
            assert!(
                rt.prepare_local_frame(&mut state, None, None, landed)
                    .is_some()
            );
        }
    }

    #[test]
    fn landing_frame_keeps_sending_a_real_descent_to_lower_ground() {
        use crate::world_sync::{LandingAction, LandingGuard};
        let mut rt = AsiRuntime::new();
        let start = Instant::now();
        rt.state_send = state_send::StateSendPacer::new(start);
        let mut guard = LandingGuard::new([10., 14., 1000.], 0.0, start);
        for (i, z) in [405.0, 402.5, 400.0].into_iter().enumerate() {
            let now = start + Duration::from_millis(35 * (i as u64 + 1));
            let mut state = PlayerState {
                pos: [10., 14., z],
                ..PlayerState::default()
            };
            assert_eq!(guard.step(z, Some(65.), now), LandingAction::Wait);
            rt.landing_guard = Some(guard);
            assert!(
                rt.prepare_local_frame(&mut state, None, None, now)
                    .is_some()
            );
        }
    }

    #[test]
    fn landing_frame_waits_for_a_fresh_read_after_leaving_the_creator() {
        use crate::world_sync::{LandingAction, LandingGuard};
        let start = Instant::now();
        let mut rt = AsiRuntime::new();
        rt.state_send = state_send::StateSendPacer::new(start);
        let mut guard = LandingGuard::new([-5350.9, 3501.2, 65.7], 0.0, start);
        rt.landing_guard = Some(guard);
        let mut state = PlayerState {
            pos: [-200.0, 12.0, 405.0],
            ..PlayerState::default()
        };
        let moved = start + Duration::from_millis(34);
        assert!(
            rt.prepare_local_frame(&mut state, None, None, moved)
                .is_none()
        );
        let next = moved + Duration::from_millis(9);
        state.pos = guard.target;
        assert_eq!(
            guard.step(state.pos[2], Some(65.), next),
            LandingAction::Wait
        );
        rt.landing_guard = Some(guard);
        assert!(
            rt.prepare_local_frame(&mut state, None, None, next)
                .is_some()
        );
    }

    #[test]
    fn landing_frame_keeps_an_unloaded_floor_from_becoming_a_lower_correction_target() {
        use crate::world_sync::{LandingAction, LandingGuard};
        let start = Instant::now();
        for ground in [Some(68.87841), None] {
            let mut rt = AsiRuntime::new();
            rt.state_send = state_send::StateSendPacer::new(start);
            let mut guard = LandingGuard::new([-5350.9, 3501.2, 65.7], 0.0, start);
            // The put-back itself only fires on the last read. Publishing any of
            // the preceding underground samples anchors the server below us.
            for (ms, z) in [
                (34, 65.52),
                (68, 65.18),
                (102, 64.56),
                (136, 63.9),
                (170, 63.10),
                (204, 62.59),
            ] {
                let now = start + Duration::from_millis(ms);
                let mut state = PlayerState {
                    pos: [-5350.95, 3501.24, z],
                    ..PlayerState::default()
                };
                let action = guard.step(z, ground, now);
                assert_eq!(
                    action,
                    if ms == 204 {
                        LandingAction::PutBack
                    } else {
                        LandingAction::Wait
                    }
                );
                rt.landing_guard = Some(guard);
                assert!(
                    rt.prepare_local_frame(&mut state, None, None, now)
                        .is_none(),
                    "sent z={z}"
                );
            }
            let now = start + Duration::from_millis(220);
            let mut state = PlayerState {
                pos: guard.target,
                ..PlayerState::default()
            };
            assert_eq!(guard.step(state.pos[2], ground, now), LandingAction::Wait);
            rt.landing_guard = Some(guard);
            assert!(
                rt.prepare_local_frame(&mut state, None, None, now)
                    .is_some()
            );
        }
    }

    #[test]
    fn landing_frame_resumes_on_a_low_step_and_does_not_hide_walking_downhill() {
        use crate::world_sync::{LandingAction, LandingGuard};
        let start = Instant::now();
        let mut rt = AsiRuntime::new();
        rt.state_send = state_send::StateSendPacer::new(start);
        let mut guard = LandingGuard::new([2., 3., 100.], 0.0, start);
        for (ms, pos, should_send) in [
            (34, [2., 3., 99.97], true),
            (68, [2., 3., 99.65], false),
            (102, [2., 3., 99.64], false),
            (160, [2., 3., 99.65], true),
            (800, [3.2, 3., 99.38], true),
            (834, [3.3, 3., 99.31], true),
        ] {
            let now = start + Duration::from_millis(ms);
            let mut state = PlayerState {
                pos,
                ..PlayerState::default()
            };
            assert_eq!(guard.step(pos[2], Some(101.), now), LandingAction::Wait);
            rt.landing_guard = Some(guard);
            assert_eq!(
                rt.prepare_local_frame(&mut state, None, None, now)
                    .is_some(),
                should_send,
                "at {ms}ms"
            );
        }
    }

    #[test]
    fn inventory_session_forgets_grants_and_retries_before_a_reconnect() {
        for end in [true, false] {
            let mut rt = runtime_with_cached_inventory();
            if end {
                rt.end_session_state();
            } else {
                rt.clear_session_intents();
            }
            assert!(!crate::world_sync::weapon_allowed(
                0x01234567,
                &rt.granted_weapons
            ));
            assert!(rt.granted_weapons.is_empty());
            assert!(rt.pending_local_weapon.is_none());
            assert_eq!(rt.local_weapon_ammo, LOCAL_WEAPON_DEFAULT_AMMO);
            assert!(rt.hook_fired_weapons.is_empty());
            assert_eq!(rt.local_shot_seq, 0);
            assert!(rt.last_local_shot_at.is_none());
            assert!(!rt.prev_fire_key_down);
            assert_no_inventory_from_old_body(&rt);
        }
    }

    #[test]
    fn inventory_session_refreshes_the_wheel_on_a_new_body_but_keeps_current_grants() {
        let mut rt = runtime_with_cached_inventory();
        rt.on_local_ped_recreated();
        assert_no_inventory_from_old_body(&rt);
        assert!(rt.granted_weapons.contains(&0x01234567));
        assert_eq!(rt.pending_local_weapon, Some(0x01234567));
        assert_eq!(
            rt.local_shot_seq, 87,
            "model swaps do not restart a connection"
        );
    }

    fn assert_no_inventory_from_old_body(rt: &AsiRuntime) {
        assert!(rt.local_item_try.is_none());
        assert!(rt.local_weapon_check.is_none());
        assert!(rt.owned_weapons.is_empty());
        assert_eq!(rt.held_weapon, 0);
        assert_eq!(rt.unowned_holstered, 0);
        assert!(rt.owned_weapons_read_at.is_none());
    }

    fn runtime_with_cached_inventory() -> AsiRuntime {
        let mut rt = AsiRuntime::new();
        let now = Instant::now();
        let item = 0x01234567;
        rt.granted_weapons.insert(item);
        rt.pending_local_weapon = Some(item);
        rt.local_weapon_ammo = 7;
        rt.local_weapon_check = Some((item, now, false));
        rt.local_item_try = Some(crate::world_sync::ItemHoldTry::new(0xABC123, now));
        rt.owned_weapons.push(americasm_scripting::OwnedWeapon {
            hash: item,
            group: "test".into(),
            label: "QA".into(),
        });
        rt.owned_weapons_read_at = Some(now);
        rt.held_weapon = item;
        rt.unowned_holstered = item;
        rt.hook_fired_weapons.insert(item);
        rt.last_local_shot_at = Some(now);
        rt.local_shot_seq = 87;
        rt.prev_fire_key_down = true;
        rt
    }

    #[test]
    fn inventory_removal_stops_a_delayed_equip_and_removes_only_the_named_item() {
        let mut rt = runtime_with_cached_inventory();
        let other = 0x9abc_def0;
        rt.granted_weapons.insert(other);
        rt.owned_weapons.push(americasm_scripting::OwnedWeapon {
            hash: other,
            group: "test".into(),
            label: "new".into(),
        });
        let payload =
            americasm_scripting::encode_script_args(&[ScriptValue::Int(i64::from(rt.held_weapon))])
                .unwrap();
        rt.apply_inventory_removal(&payload);
        assert!(rt.local_weapon_check.is_none());
        assert_eq!(rt.held_weapon, 0);
        assert_eq!(rt.pending_local_weapon, Some(0));
        assert_eq!(rt.granted_weapons, std::collections::HashSet::from([other]));
        assert_eq!(rt.owned_weapons.len(), 1);
        assert_eq!(rt.owned_weapons[0].hash, other);
    }

    #[test]
    fn inventory_removal_does_not_cancel_an_unrelated_item_or_its_new_selection() {
        let mut rt = runtime_with_cached_inventory();
        let other = 0x9abc_def0;
        rt.granted_weapons.insert(other);
        let payload =
            americasm_scripting::encode_script_args(&[ScriptValue::Int(i64::from(other))]).unwrap();
        rt.apply_inventory_removal(&payload);
        assert_eq!(rt.pending_local_weapon, Some(0x01234567));
        assert!(rt.local_weapon_check.is_some());
        assert_eq!(rt.held_weapon, 0x01234567);
        assert!(!rt.granted_weapons.contains(&other));

        rt.granted_weapons.insert(other);
        rt.pending_local_weapon = Some(other);
        let old =
            americasm_scripting::encode_script_args(&[ScriptValue::Int(i64::from(rt.held_weapon))])
                .unwrap();
        rt.apply_inventory_removal(&old);
        assert_eq!(rt.pending_local_weapon, Some(other));
        assert!(rt.local_weapon_check.is_none());
        assert!(rt.granted_weapons.contains(&other));
    }

    #[test]
    fn ww05_weapon_grant_invalidates_owned_weapons_cache_immediately() {
        let mut rt = runtime_with_cached_inventory();
        assert!(rt.owned_weapons_read_at.is_some());

        let pistol_hash: u32 = 0x1B06_D571;
        let payload = americasm_scripting::encode_script_args(&[
            ScriptValue::Int(i64::from(pistol_hash)),
            ScriptValue::Int(60),
        ])
        .unwrap();
        handle_client_events(
            &mut rt,
            vec![ClientEvent::NetEvent {
                sender_id: PlayerId::SERVER,
                name: "combat:give_weapon".to_owned(),
                payload,
            }],
        );
        assert!(rt.granted_weapons.contains(&pistol_hash));
        assert_eq!(rt.pending_local_weapon, Some(pistol_hash));
        assert!(
            rt.owned_weapons_read_at.is_none(),
            "WW-05: combat:give_weapon must invalidate owned_weapons_read_at immediately"
        );

        rt.owned_weapons_read_at = Some(Instant::now());
        let smg_hash: u32 = 0x2BE6_766B;
        handle_client_events(
            &mut rt,
            vec![ClientEvent::NetEvent {
                sender_id: PlayerId::SERVER,
                name: "admin:giveweapon".to_owned(),
                payload: format!(r#"{{"weapon_hash":{smg_hash}}}"#).into_bytes(),
            }],
        );
        assert!(rt.granted_weapons.contains(&smg_hash));
        assert_eq!(rt.pending_local_weapon, Some(smg_hash));
        assert!(
            rt.owned_weapons_read_at.is_none(),
            "WW-05: admin:giveweapon must invalidate owned_weapons_read_at immediately"
        );
    }

    #[test]
    fn script_events_polled_off_the_script_tick_wait_for_it_in_order() {
        let mut rt = AsiRuntime::new();
        let event = |name: &str| ClientEvent::NetEvent {
            sender_id: PlayerId::SERVER,
            name: name.to_owned(),
            payload: americasm_scripting::encode_script_args(&[]).unwrap(),
        };
        // Background poll: handlers could not call natives, so the events wait.
        handle_client_events(&mut rt, vec![event("test:a"), event("test:b")]);
        let waiting: Vec<_> = rt
            .deferred_script_net_events
            .iter()
            .map(|(_, n, _)| n.as_str())
            .collect();
        assert_eq!(waiting, ["test:a", "test:b"]);
        // On the tick, later events queue behind the waiting ones, and the drain runs them all.
        let _tick = crate::native_table::ScriptTickScope::enter(true);
        handle_client_events(&mut rt, vec![event("test:c")]);
        assert_eq!(rt.deferred_script_net_events.len(), 3);
        drain_deferred_script_net_events(&mut rt);
        assert!(rt.deferred_script_net_events.is_empty());
    }

    #[test]
    fn inventory_removal_ignores_invalid_item_ids() {
        let mut rt = runtime_with_cached_inventory();
        for payload in [
            vec![0xff],
            americasm_scripting::encode_script_args(&[ScriptValue::Int(0)]).unwrap(),
            americasm_scripting::encode_script_args(&[ScriptValue::Int(-1)]).unwrap(),
            americasm_scripting::encode_script_args(&[ScriptValue::Int(0x101234567)]).unwrap(),
        ] {
            rt.apply_inventory_removal(&payload);
            assert_eq!(rt.pending_local_weapon, Some(0x01234567));
            assert!(rt.granted_weapons.contains(&0x01234567));
        }
    }

    #[test]
    fn inventory_removal_preserves_an_item_until_its_last_grant_is_gone() {
        let mut rt = AsiRuntime::new();
        let alias = 0x1B06_D571;
        let item = americasm_proto::game_weapons::game_item_for(alias);
        assert_ne!(item, alias);
        rt.granted_weapons.extend([item, alias]);
        rt.held_weapon = item;
        let payload = |hash: u32| {
            americasm_scripting::encode_script_args(&[ScriptValue::Int(i64::from(hash))]).unwrap()
        };
        rt.apply_inventory_removal(&payload(item));
        assert_eq!(rt.held_weapon, item);
        assert!(rt.pending_local_weapon.is_none());
        assert!(!rt.granted_weapons.contains(&item));
        assert!(crate::world_sync::weapon_allowed(item, &rt.granted_weapons));
        rt.apply_inventory_removal(&payload(alias));
        assert_eq!(rt.held_weapon, 0);
        assert_eq!(rt.pending_local_weapon, Some(0));
        assert!(!crate::world_sync::weapon_allowed(
            item,
            &rt.granted_weapons
        ));
    }

    #[test]
    fn wpn02_gadget_command_grants_item_and_invalidates_cache() {
        let mut rt = runtime_with_cached_inventory();
        rt.granted_weapons.clear();
        rt.owned_weapons_read_at = Some(Instant::now());

        let binoculars = 0xA120_AF7B;
        assert!(!crate::world_sync::weapon_allowed(
            binoculars,
            &rt.granted_weapons
        ));
        send_chat_line(&mut rt, "/gadget binoculars", false);
        assert!(
            crate::world_sync::weapon_allowed(binoculars, &rt.granted_weapons),
            "WPN-02: /gadget must grant the requested handheld item explicitly"
        );
        assert_eq!(rt.pending_local_weapon, Some(binoculars));
        assert!(rt.owned_weapons_read_at.is_none());
    }

    #[test]
    fn wpn03_sync_loadout_replaces_grants_holsters_revoked_and_arms_body_sync() {
        let mut rt = runtime_with_cached_inventory();
        let old_pistol = 0x29EB_8AE0;
        let new_rifle = 0x298D_4E30;
        rt.granted_weapons.clear();
        rt.granted_weapons.insert(old_pistol);
        rt.held_weapon = old_pistol;
        rt.pending_local_weapon = None;
        rt.pending_body_loadout_sync = false;
        rt.owned_weapons_read_at = Some(Instant::now());

        // Server sends empty loadout (e.g. fresh character after Character Creator):
        // must wipe granted_weapons, holster old pistol, and arm native body strip.
        let empty_payload = americasm_scripting::encode_script_args(&[]).unwrap();
        handle_client_events(
            &mut rt,
            vec![ClientEvent::NetEvent {
                sender_id: PlayerId::SERVER,
                name: "combat:sync_loadout".to_owned(),
                payload: empty_payload,
            }],
        );
        assert!(rt.granted_weapons.is_empty());
        assert_eq!(rt.held_weapon, 0);
        assert_eq!(rt.pending_local_weapon, Some(0));
        assert!(rt.pending_body_loadout_sync);
        assert!(rt.owned_weapons_read_at.is_none());

        // Server sends persisted rifle grant: replaces grants, seeds ammo ledger, arms re-stow.
        rt.pending_body_loadout_sync = false;
        let rifle_payload =
            americasm_scripting::encode_script_args(&[ScriptValue::Int(i64::from(new_rifle))])
                .unwrap();
        handle_client_events(
            &mut rt,
            vec![ClientEvent::NetEvent {
                sender_id: PlayerId::SERVER,
                name: "combat:sync_loadout".to_owned(),
                payload: rifle_payload,
            }],
        );
        assert!(crate::world_sync::weapon_allowed(
            new_rifle,
            &rt.granted_weapons
        ));
        assert!(!crate::world_sync::weapon_allowed(
            old_pistol,
            &rt.granted_weapons
        ));
        assert!(rt.weapon_ammo_ledger.contains_key(&new_rifle));
        assert!(rt.pending_body_loadout_sync);
    }

    #[test]
    fn hud_ammo_01_formats_authorized_firearms_and_hides_unarmed_melee_ungranted() {
        let mut granted = std::collections::HashSet::new();
        let mut ledger = HashMap::new();
        let kalinga = 0x29EB_8AE0;
        let baton = 0x3043_58ED;
        let flashlight = 0xEBA4_BBDE;

        // Ungranted firearm -> hidden.
        assert_eq!(
            format_hud_weapon_ammo(kalinga, Some(12), &granted, &ledger),
            (None, None, None)
        );
        // Unarmed -> hidden.
        assert_eq!(
            format_hud_weapon_ammo(0, Some(0), &granted, &ledger),
            (None, None, None)
        );

        // Granted melee & gadget -> hidden.
        granted.insert(baton);
        granted.insert(flashlight);
        assert_eq!(
            format_hud_weapon_ammo(baton, None, &granted, &ledger),
            (None, None, None)
        );
        assert_eq!(
            format_hud_weapon_ammo(flashlight, None, &granted, &ledger),
            (None, None, None)
        );

        // Granted firearm with clip + ledger -> shows weapon name, clip, and reserve (total - clip).
        granted.insert(kalinga);
        ledger.insert(kalinga, 60);
        assert_eq!(
            format_hud_weapon_ammo(kalinga, Some(12), &granted, &ledger),
            (Some("KALINGA .50".to_owned()), Some(12), Some(48))
        );
        // Unknown reserve -> clip-only without bogus negative reserve.
        ledger.clear();
        assert_eq!(
            format_hud_weapon_ammo(kalinga, Some(7), &granted, &ledger),
            (Some("KALINGA .50".to_owned()), Some(7), None)
        );
    }

    #[test]
    fn vehicle_report_and_world_pose_agree_during_a_contested_driver_seat() {
        let mut rt = runtime_with_a_driver();
        for gave_up in [false, true] {
            rt.seat_yield.as_mut().unwrap().gave_up = gave_up;
            let car = Some(0x5080);
            let mut state = PlayerState {
                flags: player_flags::IN_VEHICLE,
                veh_model: 0x2134,
                seat_idx: 0,
                ..PlayerState::default()
            };
            assert!(
                rt.prepare_local_frame(&mut state, car, Some(NetEntityId(19)), Instant::now())
                    .is_none()
            );
            assert_eq!(state.veh_net_id, NetEntityId(19));
            let seat = rt.world_seat(car, state.seat_idx);
            assert_eq!(
                seat.index(),
                0,
                "the engine seat must still block a remote warp"
            );
            assert!(
                !seat.drives(),
                "a contested seat must not take over the car pose"
            );
            assert!(rt.world_seat(Some(0x7020), 0).drives());
            assert!(!rt.world_seat(car, 1).drives());
        }
        rt.seat_yield = None;
        assert!(rt.world_seat(Some(0x5080), 0).drives());
    }

    #[test]
    fn leaving_a_server_forgets_blocked_and_sliding_steps() {
        let mut rt = AsiRuntime::new();
        let (_, anchor) = crate::world_sync::blocked_foot_velocity(
            [0.; 3], [0., 1.2, 0.], None, Instant::now(),
        );
        rt.foot_anchor = Some(anchor);
        rt.foot_blocked_logged = true;
        rt.end_session_state();
        assert!(rt.foot_anchor.is_none());
        assert!(!rt.foot_blocked_logged);
    }

    #[test]
    fn downed_hold_never_revives_a_body_that_is_already_back_up() {
        let start = Instant::now();
        let now = start + ENGINE_DEATH_SETTLE;
        let mut rt = AsiRuntime::new();
        rt.local_downed = true;
        rt.local_engine_dead = true;
        rt.engine_dead_since = Some(start);
        assert!(rt.should_revive_settled_body(now, true));
        assert!(!rt.should_revive_settled_body(now, false));
        assert!(!rt.should_revive_settled_body(now - Duration::from_millis(1), true));
        rt.engine_death_revives = ENGINE_DEATH_MAX_REVIVES;
        assert!(!rt.should_revive_settled_body(now, true));
    }

    #[test]
    fn downed_hold_requires_a_full_settle_interval_after_a_second_death() {
        let start = Instant::now();
        let now = start + ENGINE_DEATH_SETTLE;
        let mut rt = AsiRuntime::new();
        rt.local_downed = true;
        rt.local_engine_dead = true;
        rt.engine_dead_since = Some(start);
        rt.engine_alive_since = Some(now - Duration::from_millis(50));
        assert!(!rt.should_revive_settled_body(now, true));
        assert!(rt.engine_alive_since.is_none());
        assert_eq!(rt.engine_dead_since, Some(now));
        assert!(rt.should_revive_settled_body(now + ENGINE_DEATH_SETTLE, true));
    }

    #[test]
    fn downed_hold_does_not_stack_a_ragdoll_on_a_frozen_body() {
        let now = Instant::now();
        let mut rt = AsiRuntime::new();
        rt.local_downed = true;
        assert!(rt.needs_downed_ragdoll(now));
        rt.downed_ragdoll_at = Some(now);
        assert!(!rt.needs_downed_ragdoll(now));
        assert!(rt.needs_downed_ragdoll(now + DOWNED_RAGDOLL_RENEW));
        rt.downed_ragdoll_at = None;
        rt.downed_anchor = Some(([1., 2., 3.], 0.));
        assert!(!rt.needs_downed_ragdoll(now));
    }

    #[test]
    fn downed_hold_only_corrects_horizontal_drift_from_an_existing_anchor() {
        let mut rt = AsiRuntime::new();
        let pos = [10., 2., 3.];
        rt.local_downed = true;
        rt.record_ped_landing(pos, 1., Instant::now());
        assert_eq!(rt.landing_guard.as_ref().unwrap().target, pos);
        assert!(rt.downed_anchor.is_none());
        assert_eq!(rt.downed_drift_correction([30., 2., 3.]), None);
        rt.downed_anchor = Some((pos, 1.));
        assert_eq!(rt.downed_drift_correction([10.1, 2., 7.]), None);
        assert_eq!(rt.downed_drift_correction([30., 2., 3.]), Some((pos, 1.)));
    }

    #[test]
    fn downed_hold_follows_a_successful_bring_instead_of_undoing_it_next_tick() {
        let mut rt = AsiRuntime::new();
        rt.local_downed = true;
        rt.downed_anchor = Some(([10., 2., 3.], 0.));
        let pos = [30., 2., 3.];
        rt.queue_life_event(
            Some(PlayerId(7)),
            LifeEvent::Teleport(ForceTeleport {
                pos,
                heading: 1.5,
                reason: "script".into(),
            }),
        );
        let tp = rt.pending_force_teleport.take().unwrap();
        // Queueing alone must leave a failed move or a driver correction untouched.
        assert_eq!(rt.downed_drift_correction(pos), Some(([10., 2., 3.], 0.)));
        rt.record_ped_landing(tp.pos, tp.heading, Instant::now());
        assert_eq!(rt.downed_drift_correction(pos), None);
        assert_eq!(rt.downed_drift_correction([31., 2., 3.]), Some((pos, 1.5)));
        assert!(rt.local_downed);
        assert_eq!(rt.landing_guard.as_ref().unwrap().target, pos);
    }

    fn pending_hospital_arrival() -> AsiRuntime {
        let mut rt = AsiRuntime::new();
        let pos = [-5351., 3492.5, 67.];
        rt.local_downed = true;
        rt.pending_local_health = Some((0., true));
        rt.pending_force_teleport = Some(ForceTeleport {
            pos,
            heading: 1.0,
            reason: "script".into(),
        });
        rt.pending_respawn = Some(ServerRespawn {
            player_id: PlayerId(3),
            pos,
            heading: 1.,
            health: 100.,
            ped_model: 3,
        });
        rt
    }

    #[test]
    fn life_order_stops_only_interrupted_actors_across_a_stalled_script_tick() {
        let local = PlayerId(1);
        let other = PlayerId(3);
        let emote = |player_id, clip_hash| AnimSync {
            player_id,
            dict_hash: 1,
            clip_hash,
            phase: 0.,
            speed: 1.,
            flags: 0,
        };
        for actor in [local, PlayerId(2)] {
            let died = LifeEvent::Death(PlayerDied {
                player_id: actor,
                killer_id: None,
                weapon_hash: 0,
                pos: [1., 1., 10.],
            });
            let revived = LifeEvent::Respawn(ServerRespawn {
                player_id: actor,
                pos: [3., 4., 30.],
                heading: 1.,
                health: 100.,
                ped_model: 9,
            });
            for events in [
                vec![died.clone()],
                vec![revived.clone()],
                vec![died, revived],
            ] {
                let mut rt = AsiRuntime::new();
                let (_, active) = rt.world_sync.emote_state_for_test();
                active.insert(actor, emote(actor, 7));
                active.insert(other, emote(other, 8));
                rt.world_sync.queue_anim_sync(emote(actor, 9));
                rt.world_sync.queue_anim_sync(emote(other, 10));
                for event in events {
                    rt.queue_life_event(Some(local), event);
                }
                rt.world_sync.queue_anim_sync(emote(actor, 11));
                let (pending, active) = rt.world_sync.emote_state_for_test();
                let clips: Vec<_> = pending.iter().map(|a| a.clip_hash).collect();
                assert_eq!(clips, [10, 11], "old play survived for {actor:?}");
                assert!(!active.contains_key(&actor));
                assert_eq!(active[&other].clip_hash, 8);
                if actor != local {
                    assert!(rt.pending_respawn.is_none());
                    assert!(!rt.local_downed);
                }
            }
        }
    }

    #[test]
    fn peer_departure_retires_emotes_drained_during_a_script_stall() {
        let pid = PlayerId(2);
        let other = PlayerId(3);
        let emote = |player_id, clip_hash| AnimSync {
            player_id,
            dict_hash: 1,
            clip_hash,
            phase: 0.,
            speed: 1.,
            flags: 0,
        };
        for reason in ["routing_bucket", "quit"] {
            let mut rt = AsiRuntime::new();
            let (_, active) = rt.world_sync.emote_state_for_test();
            active.insert(pid, emote(pid, 8));
            active.insert(other, emote(other, 9));
            // An earlier background poll already drained these from the transport.
            rt.world_sync.queue_anim_sync(emote(pid, 10));
            rt.world_sync.queue_anim_sync(emote(other, 11));
            handle_client_events(
                &mut rt,
                vec![
                    ClientEvent::PlayerLeft {
                        player_id: pid,
                        reason: reason.into(),
                    },
                    ClientEvent::PlayerJoined(americasm_proto::PeerInfo {
                        player_id: pid,
                        nickname: "Back".into(),
                        ped_model: 0x1234,
                    }),
                ],
            );
            // World events for this poll follow its lifecycle events.
            rt.world_sync.queue_anim_sync(emote(pid, 12));
            let (pending, active) = rt.world_sync.emote_state_for_test();
            let clips: Vec<_> = pending.iter().map(|a| a.clip_hash).collect();
            assert_eq!(clips, [11, 12], "{reason}");
            assert!(!active.contains_key(&pid), "{reason}");
            assert_eq!(active[&other].clip_hash, 9);
        }
    }

    #[test]
    fn model_changed_event_interrupts_only_that_actors_emotes() {
        let mut rt = AsiRuntime::new();
        let pid = PlayerId(2);
        let other = PlayerId(3);
        let emote = |player_id, clip_hash| americasm_proto::AnimSync {
            player_id,
            dict_hash: 1,
            clip_hash,
            phase: 0.,
            speed: 1.,
            flags: 0,
        };
        rt.world_sync.queue_anim_sync(emote(pid, 10));
        rt.world_sync.queue_anim_sync(emote(other, 11));
        {
            let (_, active) = rt.world_sync.emote_state_for_test();
            active.insert(pid, emote(pid, 8));
            active.insert(other, emote(other, 9));
        }
        handle_client_events(
            &mut rt,
            vec![ClientEvent::ModelChanged {
                player_id: pid,
                ped_model: 0x5678,
            }],
        );
        let (pending, active) = rt.world_sync.emote_state_for_test();
        let clips: Vec<_> = pending.iter().map(|a| (a.player_id, a.clip_hash)).collect();
        assert_eq!(clips, [(other, 11)]);
        assert!(!active.contains_key(&pid));
        assert_eq!(active[&other].clip_hash, 9);
    }

    #[test]
    fn local_ped_recreation_clears_local_emotes_without_touching_peers() {
        let mut rt = AsiRuntime::new();
        let local = PlayerId(1);
        let peer = PlayerId(2);
        let emote = |player_id, clip_hash| americasm_proto::AnimSync {
            player_id,
            dict_hash: 1,
            clip_hash,
            phase: 0.,
            speed: 1.,
            flags: 0,
        };
        rt.world_sync.queue_anim_sync(emote(local, 10));
        rt.world_sync.queue_anim_sync(emote(peer, 11));
        {
            let (_, active) = rt.world_sync.emote_state_for_test();
            active.insert(local, emote(local, 8));
            active.insert(peer, emote(peer, 9));
        }
        rt.world_sync.interrupt_emote(local);
        rt.world_sync.queue_anim_sync(emote(local, 12));
        rt.on_local_ped_recreated_for(Some(local));
        let (pending, active) = rt.world_sync.emote_state_for_test();
        let clips: Vec<_> = pending.iter().map(|a| (a.player_id, a.clip_hash)).collect();
        assert_eq!(clips, [(peer, 11)]);
        assert!(!active.contains_key(&local));
        assert_eq!(active[&peer].clip_hash, 9);
    }

    #[test]
    fn peer_departure_releases_volume_and_mute_only_on_real_disconnect() {
        let mut rt = AsiRuntime::new();
        let pid = PlayerId(2);
        let other = PlayerId(3);
        let mut engine = LiveAudioEngine::headless();
        engine.set_player_volume(pid, 0.3);
        engine.set_player_muted(pid, true);
        engine.set_player_volume(other, 0.5);
        rt.voice = Some(engine);
        let leave = |reason: &str| ClientEvent::PlayerLeft {
            player_id: pid,
            reason: reason.into(),
        };
        handle_client_events(&mut rt, vec![leave("routing_bucket")]);
        assert_eq!(rt.voice.as_ref().unwrap().player_effective_gain(pid), 0.);
        handle_client_events(&mut rt, vec![leave("quit")]);
        let voice = rt.voice.as_mut().unwrap();
        assert_eq!(voice.player_effective_gain(other), 0.5);
        assert_eq!(voice.player_effective_gain(pid), 1.);
        assert!(voice.toggle_player_mute(pid));
    }

    #[test]
    fn peer_departure_preserves_authorized_radio_without_playing_queued_proximity() {
        let mut rt = AsiRuntime::new();
        let now = Instant::now();
        let pid = PlayerId(2);
        let mut voice = LiveAudioEngine::headless();
        voice.set_radio_freq(42);
        voice.ingest_rx_frames(
            (1..=4).map(|seq| americasm_proto::VoiceFrame {
                speaker_id: pid,
                seq,
                codec_id: americasm_voice::CODEC_PCM16,
                sample_rate: americasm_voice::VOICE_SAMPLE_RATE_HZ,
                channels: 1,
                range: VoiceRange::Normal,
                radio_freq: if seq == 1 { 0 } else { 42 },
                data: vec![1; 640],
            }),
            now,
        );
        rt.voice = Some(voice);
        handle_client_events(
            &mut rt,
            vec![ClientEvent::PlayerLeft {
                player_id: pid,
                reason: "routing_bucket".into(),
            }],
        );
        let voice = rt.voice.as_mut().unwrap();
        let listener = americasm_voice::ListenerPose::from_pos_heading([0.; 3], 0.);
        let distant = [(pid, [1000.; 3])].into();
        assert!(
            voice.step_rx_mix(listener, &distant, now),
            "first playout must be radio"
        );
    }

    #[test]
    fn peer_departure_clears_the_speaking_face_and_proximity_audio_before_rejoin() {
        let now = Instant::now();
        for reason in ["quit", "routing_bucket"] {
            let mut rt = AsiRuntime::new();
            let pid = PlayerId(2);
            let other = PlayerId(3);
            rt.active_speakers.insert(pid, SpeakerActivity::nearby(now));
            rt.active_speakers
                .insert(other, SpeakerActivity::nearby(now));
            let mut engine = LiveAudioEngine::headless();
            engine.ingest_rx_frames(
                (1..=3).map(|seq| americasm_proto::VoiceFrame {
                    speaker_id: pid,
                    seq,
                    codec_id: americasm_voice::CODEC_PCM16,
                    sample_rate: americasm_voice::VOICE_SAMPLE_RATE_HZ,
                    channels: 1,
                    range: VoiceRange::Normal,
                    radio_freq: 0,
                    data: vec![1; 640],
                }),
                now,
            );
            rt.voice = Some(engine);
            handle_client_events(
                &mut rt,
                vec![ClientEvent::PlayerLeft {
                    player_id: pid,
                    reason: reason.into(),
                }],
            );
            let voice = rt.voice.as_mut().unwrap();
            let listener = americasm_voice::ListenerPose::from_pos_heading([0.; 3], 0.);
            assert!(
                !voice.step_rx_mix(listener, &HashMap::new(), now),
                "{reason}"
            );
            assert_eq!(voice.status().active_speakers, 0);
            assert!(!rt.active_speakers.contains_key(&pid));
            assert!(rt.active_speakers.contains_key(&other));
        }
    }

    #[test]
    fn an_unanswered_stream_question_lets_the_join_go_on() {
        let asked = Instant::now();
        assert!(!stream_consent_timed_out(None, asked + STREAM_CONSENT_TIMEOUT));
        assert!(!stream_consent_timed_out(Some(asked), asked + Duration::from_secs(59)));
        assert!(stream_consent_timed_out(Some(asked), asked + STREAM_CONSENT_TIMEOUT));
    }

    #[test]
    fn only_the_first_character_swap_waits_for_the_story_intro() {
        let ready = Instant::now();
        let later = ready + Duration::from_secs(49);
        assert!(!story_intro_holds_swap(None, false, false, false, ready));
        assert!(story_intro_holds_swap(Some(ready), false, false, false, ready));
        assert!(story_intro_holds_swap(Some(ready), false, false, false, later));
        let after = ready + STORY_INTRO_HOLD;
        assert!(!story_intro_holds_swap(Some(ready), false, false, false, after));
        // A later swap, the Creator and the death fixes never wait.
        assert!(!story_intro_holds_swap(Some(ready), true, false, false, later));
        assert!(!story_intro_holds_swap(Some(ready), false, true, false, later));
        assert!(!story_intro_holds_swap(Some(ready), false, false, true, later));
    }

    #[test]
    fn life_order_script_and_native_spawns_follow_delivery_order() {
        let join = americasm_scripting::encode_script_args(&[ScriptValue::Map(
            [
                ("x".into(), ScriptValue::Float(5.)),
                ("y".into(), ScriptValue::Float(7.)),
                ("z".into(), ScriptValue::Float(30.)),
                ("heading".into(), ScriptValue::Float(1.)),
                ("reason".into(), ScriptValue::Str("join".into())),
            ]
            .into(),
        )])
        .unwrap();
        let mut rt = pending_hospital_arrival();
        let hospital = rt.pending_respawn.take().unwrap();
        let me = Some(hospital.player_id);
        rt.pending_force_teleport = None;
        rt.queue_life_event(me, LifeEvent::Respawn(hospital.clone()));
        rt.queue_life_event(me, LifeEvent::ScriptSpawn(join));
        assert_eq!(rt.server_join_spawn, Some(([5., 7., 30.], 1.)));
        assert_eq!(rt.pending_respawn.as_ref().unwrap().pos, [5., 7., 30.]);
        rt.queue_life_event(me, LifeEvent::Respawn(hospital.clone()));
        rt.queue_life_event(me, LifeEvent::ScriptSpawn(Vec::new()));
        assert_eq!(rt.pending_respawn, Some(hospital));
        assert_eq!(rt.server_join_spawn, Some(([5., 7., 30.], 1.)));
    }

    #[test]
    fn life_order_new_body_and_disconnect_do_not_inherit_the_wrong_life() {
        let mut rt = pending_hospital_arrival();
        let revive = rt.pending_respawn.take().unwrap();
        let me = Some(revive.player_id);
        let died = LifeEvent::Death(PlayerDied {
            player_id: revive.player_id,
            killer_id: None,
            weapon_hash: 0,
            pos: revive.pos,
        });
        rt.queue_life_event(me, died.clone());
        rt.on_local_ped_recreated();
        rt.queue_life_event(me, LifeEvent::Respawn(revive.clone()));
        rt.queue_life_event(me, LifeEvent::Respawn(revive.clone()));
        assert!(!rt.prepare_downed_update());
        assert!(rt.pending_force_teleport.is_none());
        let spawn = rt.pending_respawn.take().unwrap();
        assert!(rt.begin_respawn(&spawn));
        assert!(!rt.local_downed);
        assert!(rt.pending_local_health.is_none());
        rt.queue_life_event(me, LifeEvent::Respawn(revive.clone()));
        rt.queue_life_event(me, died);
        rt.on_local_ped_recreated();
        assert!(rt.downed_after_respawn);
        rt.end_session_state();
        assert!(!rt.local_downed && !rt.downed_after_respawn);
        assert!(rt.pending_respawn.is_none() && rt.pending_local_health.is_none());
        rt.queue_life_event(me, LifeEvent::Respawn(revive));
        let next = rt.pending_respawn.take().unwrap();
        assert!(!rt.begin_respawn(&next));
        assert!(!rt.local_downed);
    }

    #[test]
    fn life_order_peer_events_leave_the_drivers_correction_alone() {
        let mut rt = runtime_with_a_driver();
        rt.seat_yield = None;
        let me = Some(PlayerId(1));
        let driver = PlayerState {
            flags: player_flags::IN_VEHICLE,
            veh_model: 0x2134,
            seat_idx: 0,
            ..PlayerState::default()
        };
        let correction = ForceTeleport {
            pos: [1., 2., 30.],
            heading: 1.,
            reason: "correction".into(),
        };
        rt.queue_life_event(me, LifeEvent::Teleport(correction.clone()));
        for peer in [PlayerId(2), PlayerId(3)] {
            rt.queue_life_event(
                me,
                LifeEvent::Death(PlayerDied {
                    player_id: peer,
                    killer_id: None,
                    weapon_hash: 0,
                    pos: [3., 4., 30.],
                }),
            );
            rt.queue_life_event(
                me,
                LifeEvent::Respawn(ServerRespawn {
                    player_id: peer,
                    pos: [8., 9., 30.],
                    heading: 2.,
                    health: 50.,
                    ped_model: 0,
                }),
            );
        }
        assert_eq!(rt.local_health, 100.);
        assert!(!rt.local_downed);
        assert!(rt.pending_respawn.is_none() && rt.pending_local_health.is_none());
        assert_eq!(rt.pending_force_teleport.as_ref(), Some(&correction));
        assert_eq!(
            rt.correction_vehicle(Some(0x5080), Some(&driver), Some(NetEntityId(19))),
            Some(0x5080)
        );
    }

    #[test]
    fn life_order_later_move_updates_both_stages_of_body_recovery() {
        let at = Instant::now();
        let mut rt = AsiRuntime::new();
        let move_to = ForceTeleport {
            pos: [2., 9., 33.],
            heading: 2.,
            reason: "script".into(),
        };
        for recreating in [false, true] {
            let prior = Some((at, [1., 2., 30.], 0.));
            if recreating {
                rt.death_loop_fix = prior;
            } else {
                rt.last_respawn_exec = prior;
            }
            rt.queue_life_event(Some(PlayerId(3)), LifeEvent::Teleport(move_to.clone()));
            let target = if recreating {
                rt.death_loop_fix.take()
            } else {
                rt.last_respawn_exec.take()
            };
            assert_eq!(target, Some((at, move_to.pos, move_to.heading)));
        }
    }

    #[test]
    fn life_order_damage_after_revive_replaces_only_the_health() {
        let mut rt = pending_hospital_arrival();
        let revive = rt.pending_respawn.take().unwrap();
        let me = Some(revive.player_id);
        let hit = americasm_proto::DamageAck {
            shot_seq: 5,
            shooter_id: PlayerId(4),
            victim_id: revive.player_id,
            weapon_hash: 0,
            accepted: true,
            damage: 25.,
            remaining_health: 75.,
            lethal: false,
            hit_pos: revive.pos,
        };
        rt.queue_life_event(me, LifeEvent::Respawn(revive.clone()));
        rt.queue_life_event(me, LifeEvent::Damage(hit));
        rt.prepare_downed_update();
        let spawn = rt.pending_respawn.take().unwrap();
        assert_eq!(spawn.pos, revive.pos);
        rt.begin_respawn(&spawn);
        assert!(!rt.local_downed);
        assert_eq!(rt.local_health, 75.);
    }

    #[test]
    fn life_order_revive_then_move_uses_only_the_new_destination() {
        let mut rt = pending_hospital_arrival();
        let revive = rt.pending_respawn.take().unwrap();
        let mut station = rt.pending_force_teleport.take().unwrap();
        station.pos[1] += 50.;
        station.heading = 2.;
        let me = Some(revive.player_id);
        rt.queue_life_event(me, LifeEvent::Respawn(revive));
        rt.queue_life_event(me, LifeEvent::Teleport(station.clone()));
        assert!(!rt.prepare_downed_update());
        let spawn = rt.pending_respawn.take().unwrap();
        assert_eq!((spawn.pos, spawn.heading), (station.pos, station.heading));
        assert!(rt.pending_force_teleport.is_none(), "must not move the car");
        assert!(rt.begin_respawn(&spawn));
        assert!(!rt.local_downed);
        assert_eq!(rt.local_health, 100.);
    }

    #[test]
    fn life_order_revive_then_death_keeps_the_new_downed_state() {
        let mut rt = pending_hospital_arrival();
        let revive = rt.pending_respawn.take().unwrap();
        rt.pending_force_teleport = None;
        let me = Some(revive.player_id);
        let died = PlayerDied {
            player_id: revive.player_id,
            killer_id: None,
            weapon_hash: 0,
            pos: revive.pos,
        };
        rt.queue_life_event(me, LifeEvent::Respawn(revive));
        rt.queue_life_event(me, LifeEvent::Death(died));
        rt.prepare_downed_update();
        let spawn = rt.pending_respawn.take().unwrap();
        rt.begin_respawn(&spawn);
        assert!(rt.local_downed);
        assert_eq!(rt.local_health, 0.);
        assert_eq!(rt.pending_local_health, Some((0., true)));
    }

    #[test]
    fn life_order_respawn_supersedes_any_earlier_teleport_or_correction() {
        let me = PlayerId(1);
        for (reason, local_downed, same_pos) in [
            ("correction", false, false),
            ("script", false, false),
            ("script", false, true),
            ("death loop fix", true, false),
        ] {
            let mut rt = AsiRuntime::new();
            rt.local_downed = local_downed;
            let tp_a = americasm_proto::ForceTeleport {
                pos: [10.0, 20.0, 30.0],
                heading: 0.5,
                reason: reason.into(),
            };
            let respawn_b = ServerRespawn {
                player_id: me,
                pos: if same_pos {
                    tp_a.pos
                } else {
                    [100.0, 200.0, 30.0]
                },
                heading: 1.0,
                health: 200.0,
                ped_model: 0,
            };
            rt.queue_life_event(Some(me), LifeEvent::Teleport(tp_a));
            rt.queue_life_event(Some(me), LifeEvent::Respawn(respawn_b.clone()));
            assert!(
                rt.pending_force_teleport.is_none(),
                "stale Teleport(A) survived Respawn(B) for reason={reason} downed={local_downed} same_pos={same_pos}"
            );
            assert_eq!(
                rt.pending_respawn.as_ref().map(|r| r.pos),
                Some(respawn_b.pos)
            );
            // A later Teleport(C) arriving AFTER Respawn(B) folds into the pending respawn
            // destination so the revived ped is placed once at C without an extra teleport.
            let tp_c = americasm_proto::ForceTeleport {
                pos: [300.0, 400.0, 30.0],
                heading: 2.0,
                reason: "script".into(),
            };
            rt.queue_life_event(Some(me), LifeEvent::Teleport(tp_c.clone()));
            assert!(rt.pending_force_teleport.is_none());
            assert_eq!(
                rt.pending_respawn.as_ref().map(|r| (r.pos, r.heading)),
                Some((tp_c.pos, tp_c.heading))
            );
        }
    }

    #[test]
    fn hospital_arrival_consumes_only_the_duplicate_vehicle_move() {
        let mut rt = pending_hospital_arrival();
        let hold = rt.prepare_downed_update();
        assert!(
            rt.pending_force_teleport.is_none(),
            "must not take the driver's car with them"
        );
        assert!(
            rt.pending_respawn.is_some() && rt.local_downed,
            "respawn still has to unseat the player"
        );
        assert!(!hold);
        assert!(rt.pending_local_health.is_none());
    }

    #[test]
    fn hospital_arrival_never_consumes_an_unrelated_teleport_or_hold() {
        let mut rt = pending_hospital_arrival();
        rt.pending_force_teleport.as_mut().unwrap().pos[1] += 5.;
        rt.prepare_downed_update();
        assert!(rt.pending_force_teleport.is_some());
        let mut rt = pending_hospital_arrival();
        rt.pending_force_teleport.as_mut().unwrap().reason = "correction".into();
        rt.prepare_downed_update();
        assert!(rt.pending_force_teleport.is_some());
        let mut rt = pending_hospital_arrival();
        rt.pending_respawn = None;
        assert!(rt.prepare_downed_update());
        assert!(rt.pending_force_teleport.is_some() && rt.pending_local_health.is_some());
    }

    #[test]
    fn hospital_arrival_cancels_a_mid_frame_downed_hold_even_without_a_teleport() {
        let mut rt = pending_hospital_arrival();
        rt.pending_force_teleport = None;
        assert!(!rt.prepare_downed_update());
        assert!(rt.pending_local_health.is_none());
    }

    #[test]
    fn downed_ped_session_cancels_the_old_death_and_revive_clock() {
        let mut rt = AsiRuntime::new();
        let now = Instant::now();
        rt.local_downed = true;
        rt.local_engine_dead = true;
        rt.env_death_at = Some(now);
        rt.engine_dead_since = Some(now);
        rt.engine_death_revives = ENGINE_DEATH_MAX_REVIVES;
        rt.engine_alive_since = Some(now);
        rt.downed_walk_since = Some(now);
        rt.downed_watch_at = Some(now);
        rt.end_session_state();
        assert!(rt.engine_alive_since.is_none());
        assert!(rt.downed_walk_since.is_none());
        assert!(rt.downed_watch_at.is_none());
        assert!(!rt.local_downed);
        assert!(rt.env_death_at.is_none());
        assert!(!rt.local_engine_dead);
        assert!(rt.engine_dead_since.is_none());
        assert_eq!(rt.engine_death_revives, 0);
    }

    #[test]
    fn downed_ped_recreated_cannot_reuse_the_old_body_hold_even_at_the_same_address() {
        let mut rt = AsiRuntime::new();
        rt.downed_frozen_ped = 0x30000;
        rt.downed_anchor = Some(([25., 35., 54.], 0.));
        rt.downed_ragdoll_at = Some(Instant::now());
        rt.local_downed = true;
        rt.engine_alive_since = Some(Instant::now());
        rt.downed_walk_since = Some(Instant::now());
        rt.on_local_ped_recreated();
        assert!(rt.engine_alive_since.is_none());
        assert!(rt.downed_walk_since.is_none());
        assert!(rt.local_downed);
        assert_eq!(rt.downed_frozen_ped, 0);
        assert!(rt.downed_anchor.is_none());
        assert!(rt.downed_ragdoll_at.is_none());
        assert_eq!(rt.pending_local_health, Some((0.0, true)));
    }

    #[test]
    fn downed_ped_recreated_during_respawn_must_not_hold_the_new_body() {
        let mut rt = AsiRuntime::new();
        rt.local_downed = true;
        rt.local_engine_dead = true;
        rt.pending_respawn = Some(ServerRespawn {
            player_id: PlayerId(2),
            pos: [1., 2., 3.],
            heading: 0.,
            health: 100.,
            ped_model: 1,
        });
        rt.on_local_ped_recreated();
        assert_eq!(rt.pending_local_health, None);
        assert!(rt.pending_respawn.is_some());
        assert!(!rt.local_engine_dead);
    }

    #[test]
    fn model_swap_health_rebases_the_new_body_without_reusing_an_engine_reading() {
        let now = Instant::now();
        let mut rt = AsiRuntime::new();
        rt.local_health_server = 37.;
        let mut old = crate::world_sync::HealthRef::new(67., now);
        old.capture(80., now + crate::world_sync::HealthRef::SETTLE);
        rt.health_ref = Some(old);
        rt.complete_local_model_swap(now + Duration::from_secs(1));
        let fresh = rt
            .health_ref
            .as_ref()
            .expect("replacement starts at the player's HP");
        assert!(!fresh.captured());
        assert_eq!(fresh.server_health(100., SERVER_FULL_HEALTH), 37.);
    }

    #[test]
    fn model_swap_health_uses_the_revive_applied_after_this_ticks_health_sample() {
        for (previous, revived, expected) in [(0., 37., 37.), (12., 81., 81.), (13., 150., 100.)] {
            let mut rt = pending_hospital_arrival();
            rt.local_health_server = previous;
            let mut spawn = rt.pending_respawn.take().unwrap();
            spawn.health = revived;
            rt.begin_respawn(&spawn);
            rt.complete_local_model_swap(Instant::now());
            assert_eq!(rt.local_health_server, expected);
            assert_eq!(rt.model_swap_health(), expected);
        }
    }

    #[test]
    fn model_swap_health_keeps_a_newer_death_downed() {
        let mut rt = pending_hospital_arrival();
        rt.queue_death();
        let spawn = rt.pending_respawn.take().unwrap();
        rt.begin_respawn(&spawn);
        rt.complete_local_model_swap(Instant::now());
        assert_eq!(rt.model_swap_health(), 0.);
        assert_eq!(rt.pending_local_health, Some((0., true)));
        assert!(rt.health_ref.is_none());
    }

    #[test]
    fn model_swap_health_does_not_restore_the_previous_servers_value() {
        let mut rt = AsiRuntime::new();
        let now = Instant::now();
        rt.local_swap_health_until = Some(now + LOCAL_SWAP_HEALTH_WINDOW);
        rt.local_health_server = 19.;
        rt.end_session_state();
        // Keep protecting the just-created ped, but the old session no longer owns its HP.
        assert_eq!(
            rt.local_swap_health_until,
            Some(now + LOCAL_SWAP_HEALTH_WINDOW)
        );
        assert_eq!(rt.local_health_server, SERVER_FULL_HEALTH);
    }

    #[test]
    fn downed_ped_replacement_rechecks_the_health_component_at_a_reused_address() {
        let mut rt = AsiRuntime::new();
        let now = Instant::now();
        rt.health_max_ped = 0x30000;
        rt.health_max_tries = 0;
        rt.dead_threshold_at = Some(now);
        rt.health_ref = Some(crate::world_sync::HealthRef::new(0.0, now));
        rt.on_local_ped_recreated();
        assert_ne!(rt.health_max_ped, 0x30000);
        assert!(rt.dead_threshold_at.is_none());
        assert!(rt.health_ref.is_none());
        assert_eq!(rt.pending_local_health, None);
    }

    #[test]
    fn a_join_without_the_overlay_logs_each_step_once() {
        use crate::join_gate::JoinStep;
        let mut rt = AsiRuntime::new();
        log_join_without_overlay(&mut rt, false);
        assert_eq!(rt.join_last_step, Some(JoinStep::LoadingWorld));
        log_join_without_overlay(&mut rt, false);
        assert_eq!(rt.join_last_step, Some(JoinStep::LoadingWorld));
        log_join_without_overlay(&mut rt, true);
        assert_eq!(rt.join_last_step, Some(JoinStep::Enter));
    }

    #[test]
    fn streamreset_forgets_only_the_current_server_for_the_next_join() {
        use crate::stream_consent::{Choice, ConsentStore};
        let dir = std::env::temp_dir().join(format!("am-reset-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut rt = AsiRuntime::new();
        rt.last_connected_endpoint = "Play.Example.com:30120".into();
        rt.stream_consent = Some(ConsentStore::load(&dir));
        rt.stream_consent_store().set("other.example:30120", Choice::Allow);
        for choice in [Choice::Skip, Choice::Allow] {
            rt.stream_consent_store().set("play.example.com:30120", choice);
            rt.stream_answer = Some(choice);
            send_chat_line(&mut rt, "/StreamReset", true);
            assert_eq!(rt.stream_answer, Some(choice));
            assert!(rt.pending_console_commands.is_empty());
            assert_eq!(rt.stream_consent_store().get("play.example.com:30120"), None);
            let saved = ConsentStore::load(&dir);
            assert_eq!(saved.get("play.example.com:30120"), None);
            assert_eq!(saved.get("other.example:30120"), Some(Choice::Allow));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn switching_servers_tears_down_the_old_session() {
        let mut rt = AsiRuntime::new();
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        rt.transport
            .connect(&silent.local_addr().unwrap().to_string(), "Old", 1)
            .unwrap();
        rt.join_ready = true;
        rt.local_downed = true;
        rt.pending_respawn = None;
        rt.server_join_spawn = Some(([1.; 3], 0.));
        rt.install_transport(ClientTransport::new(), "switching server");
        // The old world is torn down on the next in-play tick, not left for the new server.
        assert!(rt.pending_despawn_all);
        assert!(!rt.join_ready);
        assert!(!rt.local_downed);
        assert!(rt.server_join_spawn.is_none());
        // A first connection has no session to end.
        let mut fresh = AsiRuntime::new();
        fresh.install_transport(ClientTransport::new(), "connect");
        assert!(!fresh.pending_despawn_all);
    }

    #[test]
    fn joining_another_server_after_an_unpolled_drop_still_resets_the_player() {
        // Left server A (its drop not polled yet), then joined server B: the player must not
        // arrive on B where they stood on A.
        let mut rt = AsiRuntime::new();
        rt.connected_at = Some(Instant::now());
        rt.join_ready = true;
        rt.server_join_spawn = Some(([1.; 3], 0.));
        rt.creator_return = Some(([2.; 3], 0.));
        rt.session_placement = Some(crate::session_switch::SessionPlacement::new(
            [3.; 3],
            0.,
            Instant::now(),
        ));
        assert_eq!(rt.transport.status(), ConnectionStatus::Disconnected);
        rt.install_transport(ClientTransport::new(), "switching server");
        assert!(
            rt.pending_local_session_reset,
            "the old session's position must be reset before the new server sees it"
        );
        assert!(rt.pending_despawn_all);
        assert!(!rt.join_ready);
        assert!(rt.connected_at.is_none());
        assert!(rt.server_join_spawn.is_none());
        assert!(rt.creator_return.is_none());
        assert!(rt.session_placement.is_none());
    }

    #[test]
    fn auto_connect_selects_a_distinct_nui_profile_for_each_server() {
        let mut rt = AsiRuntime::new();
        let mut previous = None;
        for server in ["first.example:30120", "second.example:30120"] {
            rt.config.server = server.to_owned();
            rt.install_transport(ClientTransport::new(), "reconnecting");
            let root = Path::new("mp").join("nui-cache");
            let profile =
                americasm_nui::nui_profile_dir_for_server(&root, &rt.last_connected_endpoint);
            let expected = americasm_nui::nui_profile_dir_for_server(&root, server);
            assert_eq!(
                profile, expected,
                "wrong server profile on automatic connection"
            );
            if std::env::var("AMERICASM_NUI").as_deref() == Ok("0") {
                assert!(rt.nui_cache_dir.is_none());
            } else {
                assert_eq!(
                    rt.nui_cache_dir.as_deref().and_then(Path::file_name),
                    expected.file_name()
                );
            }
            assert_ne!(previous.as_ref(), Some(&profile));
            previous = Some(profile);
        }
    }

    #[test]
    fn review_failed_switch_keeps_current_destination() {
        let mut rt = AsiRuntime::new();
        rt.last_connected_endpoint = "current".into();
        rt.character_locked = true;
        let old_server = rt.config.server.clone();
        let current = CONNECT_REQUEST.load(Ordering::SeqCst);
        assert!(!finish_connect(
            &mut rt,
            current,
            "failed".into(),
            "test",
            1,
            Err("offline".into())
        ));
        assert_eq!(rt.last_error.as_deref(), Some("offline"));
        assert!(!finish_connect(
            &mut rt,
            current.wrapping_sub(1),
            "late".into(),
            "test",
            1,
            Ok(ClientTransport::new())
        ));
        assert_eq!(rt.last_connected_endpoint, "current");
        assert_eq!(rt.config.server, old_server);
        assert!(rt.character_locked);
    }

    #[test]
    fn review_timeout_discards_session_commands_and_spawn_targets() {
        let mut rt = AsiRuntime::new();
        let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
        rt.transport.set_timeouts(Duration::ZERO, Duration::ZERO);
        rt.transport
            .connect(&silent.local_addr().unwrap().to_string(), "Timeout", 1)
            .unwrap();
        rt.pending_console_commands.push("private", Instant::now());
        rt.server_join_spawn = Some(([1.; 3], 0.));
        rt.last_respawn_exec = Some((Instant::now(), [2.; 3], 0.));
        rt.death_loop_fix = rt.last_respawn_exec;
        poll_transport_and_events(&mut rt);
        assert_eq!(rt.transport.status(), ConnectionStatus::Disconnected);
        assert!(rt.pending_console_commands.is_empty());
        assert!(rt.server_join_spawn.is_none());
        assert!(rt.last_respawn_exec.is_none());
        assert!(rt.death_loop_fix.is_none());
    }

    #[test]
    fn only_our_own_respawn_moves_us() {
        let respawn = ServerRespawn {
            player_id: PlayerId(2),
            pos: [-5329.7, 3437.0, 67.0],
            heading: 0.0,
            ped_model: 0x682F_7549_0EDA_43FB,
            health: 100.0,
        };
        assert!(server_respawn_is_ours(Some(PlayerId(2)), &respawn));
        assert!(!server_respawn_is_ours(Some(PlayerId(1)), &respawn));
        assert!(!server_respawn_is_ours(None, &respawn));
    }

    #[test]
    fn console_giveweapon_payload_gives_the_weapon_hash() {
        assert_eq!(
            parse_admin_weapon_hash(br#"{"weapon_hash":453432689}"#),
            Some(453_432_689)
        );
        let spawned = |owner: i64| {
            let mut m = std::collections::BTreeMap::new();
            m.insert("owner".to_string(), ScriptValue::Int(owner));
            m.insert("x".to_string(), ScriptValue::Float(-5286.4));
            m.insert("y".to_string(), ScriptValue::Float(3491.3));
            m.insert("z".to_string(), ScriptValue::Int(66));
            vec![ScriptValue::Map(m)]
        };
        assert_eq!(
            own_vehicle_spawn_pos(&spawned(18), PlayerId(18)),
            Some([-5286.4, 3491.3, 66.0])
        );
        assert_eq!(own_vehicle_spawn_pos(&spawned(19), PlayerId(18)), None);
        let spawn = [-5352.7, 3491.5, 66.8];
        assert_eq!(
            spawn_guard_spot([-5352.7, 3491.5, 20.2], spawn),
            Some([-5352.7, 3491.5, 66.8])
        );
        assert_eq!(
            spawn_guard_spot([-5351.0, 3492.0, 67.1], spawn),
            Some([-5351.0, 3492.0, 67.1])
        );
        assert_eq!(spawn_guard_spot([-5340.0, 3491.5, 66.8], spawn), None);
        assert_eq!(spawn_guard_spot([-5352.7, 3491.5, f32::NAN], spawn), None);
        assert_eq!(own_vehicle_spawn_pos(&[], PlayerId(18)), None);
        assert_eq!(parse_admin_weapon_hash(br#"{"weapon_hash": 7}"#), Some(7));
        assert_eq!(parse_admin_weapon_hash(br#"{"weapon_hash":0}"#), None);
        assert_eq!(parse_admin_weapon_hash(b"{}"), None);
    }

    use americasm_proto::{
        Lmp2Frame, PROTOCOL_VERSION, Packet, PacketHeader, PacketPayload, PlayerIdentity,
        ReliableMsg, ServerHandshakeContext, ServerInfo, encode_packet, header_flags,
        parse_lmp2_frame,
    };

    #[test]
    fn nonfatal_tick_hook_fallback_completes_lmp2_aead_handshake_and_writes_diag_log() {
        with_connected_fallback("tick_fallback", |_, _| {});
    }

    #[test]
    fn server_removal_retires_the_driver_while_snapshot_gaps_do_not() {
        with_connected_fallback("driver_removal", |rt, send| {
            let id = NetEntityId(19);
            let ptr = 0x5080;
            let mut state = PlayerState {
                flags: player_flags::IN_VEHICLE,
                seat_idx: 0,
                veh_model: 0x2134,
                ..PlayerState::default()
            };
            let now = Instant::now();
            rt.local_driven_veh = Some((state.veh_model, id, now, ptr));
            let _ = rt.prepare_local_frame(&mut state, Some(ptr), Some(id), now);
            assert!(rt.world_seat(Some(ptr), 0).drives());
            assert_eq!(
                rt.correction_vehicle(Some(ptr), Some(&state), Some(id)),
                Some(ptr)
            );
            let before = rt.transport.rx_wire_packets();
            send(ReliableMsg::NetEvent {
                sender_id: PlayerId::SERVER,
                target: americasm_proto::EventTarget::Player(PlayerId(42)),
                name: americasm_proto::EVENT_VEHICLE_REMOVED.to_owned(),
                payload: americasm_proto::encode_vehicle_removed(20, &[id]),
            });
            for _ in 0..20 {
                poll_transport_and_events(rt);
                if rt.transport.rx_wire_packets() > before {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(rt.transport.rx_wire_packets() > before);
            let next = now + Duration::from_millis(100);
            assert_eq!(
                rt.correction_vehicle(Some(ptr), Some(&state), Some(id)),
                None
            );
            let report = rt.prepare_local_frame(&mut state, Some(ptr), Some(id), next);
            let seat = rt.world_seat(Some(ptr), 0);
            assert!(!seat.drives(), "the stale-car pass must unseat this driver");
            assert_eq!(seat.index(), 0, "protect the seat until native exit");
            assert!(report.is_none(), "never register the deleted body again");
            assert!(rt.local_driven_veh.is_none(), "do not park it on exit");
            assert!(rt.world_seat(Some(0x7020), 0).drives());
        });
    }

    fn with_connected_fallback(
        tag: &str,
        exercise: impl FnOnce(&mut AsiRuntime, &mut dyn FnMut(ReliableMsg)),
    ) {
        let tmp = std::env::temp_dir().join(format!("cta_asi_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        // 1. Verify CTA_SERVER / CTA_NICKNAME env overrides normalize portless host & enable auto-connect.
        let mut cfg = MpConfig::default();
        assert!(!cfg.auto_connect);
        apply_env_connect_overrides(&mut cfg, Some("play.americasm.tech"), Some("DropInASI"));
        assert!(cfg.auto_connect);
        assert_eq!(cfg.server, "play.americasm.tech:30120");
        assert_eq!(cfg.nickname, "DropInASI");

        // 2. Bind a local loopback UDP peer speaking real LMP2 AEAD handshake + Welcome.
        let srv_sock = UdpSocket::bind("127.0.0.1:0").expect("bind mock LMP2 server");
        srv_sock
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let srv_addr = srv_sock.local_addr().unwrap();
        let srv_id = PlayerIdentity::generate().unwrap();
        let srv_ctx = ServerHandshakeContext::new(srv_id).unwrap();

        let key_path = tmp.join("identity.key");
        let transport =
            connect_transport_unlocked(&key_path, &srv_addr.to_string(), "DropInASI", 0)
                .expect("unlocked connect");

        // Simulate `AsiRuntime` after non-fatal `tick_hook = None` fallback.
        let mut rt = AsiRuntime::new();
        rt.enabled = true;
        rt.config_path = Some(tmp.join("multiplayer.ini"));
        rt.tick_hook = None;
        rt.transport = transport;
        let log_path = rt.diag_log_path();
        reset_diag_log(&log_path, "test_attach");
        append_diag_log(&log_path, "tick_hook", "fallback_bg_poll");

        // Receive ClientHello -> send ServerChallenge.
        let mut buf = [0u8; 2048];
        let (n1, cli_addr) = srv_sock.recv_from(&mut buf).expect("recv ClientHello");
        let (client_random, client_eph_pub, client_ed_pub) = match parse_lmp2_frame(&buf[..n1]) {
            Ok(Lmp2Frame::ClientHello {
                client_random,
                client_eph_pub,
                client_ed_pub,
            }) => (client_random, client_eph_pub, client_ed_pub),
            other => panic!("expected ClientHello, got {other:?}"),
        };
        let challenge =
            srv_ctx.build_challenge(cli_addr, 1, client_random, client_eph_pub, client_ed_pub);
        srv_sock.send_to(&challenge, cli_addr).unwrap();

        // Pump via fallback `poll_transport_and_events` (ZERO tick_hook!).
        poll_transport_and_events(&mut rt);

        // Receive ClientAuth -> finish handshake & send ServerHello + encrypted Welcome!
        let (n2, _) = srv_sock.recv_from(&mut buf).expect("recv ClientAuth");
        let (auth_rand, auth_epoch, cookie_mac, auth_eph, auth_ed, auth_sig) =
            match parse_lmp2_frame(&buf[..n2]) {
                Ok(Lmp2Frame::ClientAuth {
                    client_random,
                    cookie_epoch,
                    cookie_mac,
                    client_eph_pub,
                    client_ed_pub,
                    client_sig,
                }) => (
                    client_random,
                    cookie_epoch,
                    cookie_mac,
                    client_eph_pub,
                    client_ed_pub,
                    client_sig,
                ),
                other => panic!("expected ClientAuth, got {other:?}"),
            };
        let hs = srv_ctx
            .verify_client_auth(
                cli_addr, 1, auth_rand, auth_epoch, cookie_mac, auth_eph, auth_ed, auth_sig,
            )
            .expect("verify_client_auth");
        srv_sock.send_to(&hs.server_hello_packet, cli_addr).unwrap();
        let mut cipher = hs.cipher;

        // Pump fallback poll -> client completes LMP2 AEAD and sends encrypted Hello.
        for _ in 0..5 {
            poll_transport_and_events(&mut rt);
            if rt.transport.is_encrypted() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            rt.transport.is_encrypted(),
            "LMP2 AEAD must establish without tick_hook"
        );

        // Send encrypted Welcome so client transitions to `Connected` and logs `connected`.
        let welcome_pkt = Packet {
            header: PacketHeader {
                version: PROTOCOL_VERSION,
                flags: header_flags::RELIABLE,
                seq: 1,
                ack: 1,
                ack_bits: 0,
            },
            payload: PacketPayload::Reliable(ReliableMsg::Welcome {
                player_id: PlayerId(42),
                server_info: ServerInfo {
                    name: "DropIn Test".to_owned(),
                    max_players: 64,
                    tick_rate_hz: 30,
                    ..ServerInfo::default()
                },
                existing_players: Vec::new(),
            }),
        };
        let plain = encode_packet(&welcome_pkt).unwrap();
        let mut wire = Vec::new();
        cipher.encrypt_into(&plain, &mut wire).unwrap();
        srv_sock.send_to(&wire, cli_addr).unwrap();

        for _ in 0..5 {
            poll_transport_and_events(&mut rt);
            if rt.transport.status() == ConnectionStatus::Connected {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(rt.transport.status(), ConnectionStatus::Connected);
        assert_eq!(rt.transport.local_player_id(), Some(PlayerId(42)));

        let log_contents = fs::read_to_string(&log_path).expect("read americasm_asi.log");
        assert!(log_contents.contains("tick_hook: fallback_bg_poll"));
        assert!(log_contents.contains("connected: pid=42 server='DropIn Test' encrypted=true"));

        exercise(&mut rt, &mut |msg| {
            let packet = Packet {
                header: PacketHeader {
                    seq: 2,
                    ..welcome_pkt.header
                },
                payload: PacketPayload::Reliable(msg),
            };
            let mut encrypted = Vec::new();
            cipher
                .encrypt_into(&encode_packet(&packet).unwrap(), &mut encrypted)
                .unwrap();
            srv_sock.send_to(&encrypted, cli_addr).unwrap();
        });
        rt.transport.disconnect("test cleanup");
        let _ = fs::remove_dir_all(&tmp);
    }

    /// Serializes tests that flip the global `RUNTIME.enabled` flag.
    pub(super) static GLOBAL_RUNTIME_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn init_host_abi_registers_tick_and_near_alloc_only_when_mp_enabled() {
        static TICK_REGS: AtomicUsize = AtomicUsize::new(0);
        static NEAR_ALLOCS: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn count_reg(_cb: extern "C" fn(usize), _user: usize) -> bool {
            TICK_REGS.fetch_add(1, Ordering::Relaxed);
            true
        }
        unsafe extern "C" fn count_alloc(_near: usize, _size: usize) -> *mut u8 {
            NEAR_ALLOCS.fetch_add(1, Ordering::Relaxed);
            std::ptr::null_mut()
        }
        let abi = |data_mp_dir: Option<PathBuf>| ValidatedHostAbi {
            module_base: None,
            register_tick_cb: Some(count_reg),
            near_alloc: Some(count_alloc),
            data_mp_dir,
        };
        let near_target = count_alloc as *const () as usize;
        let _lock = GLOBAL_RUNTIME_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let reset = || {
            if let Ok(mut rt) = runtime_lock().lock() {
                rt.enabled = false;
                rt.host_abi = None;
                rt.host_tick_registered = false;
                rt.config_path = None;
            }
        };

        // 1. SP dormant (no env opt-in, no marker): ZERO host tick callback, ZERO near-allocator.
        reset();
        assert!(
            !is_mp_enabled(None),
            "test requires AMERICASM_MP/CTA_MP/LARP_MP unset"
        );
        assert!(init_host_abi(abi(None)));
        let _ = americasm_hook::TrampolineMem::allocate_and_seal(near_target, &[0xC3]);
        assert_eq!(
            TICK_REGS.load(Ordering::Relaxed),
            0,
            "tick cb registered in SP"
        );
        assert_eq!(
            NEAR_ALLOCS.load(Ordering::Relaxed),
            0,
            "near_alloc wired in SP"
        );
        assert!(!runtime_lock().lock().unwrap().host_tick_registered);

        // 2. MP enabled: both are wired.
        let tmp = std::env::temp_dir().join(format!("cta_asi_host_abi_mp_{}", std::process::id()));
        if let Ok(mut rt) = runtime_lock().lock() {
            rt.enabled = true;
        }
        assert!(init_host_abi(abi(Some(tmp.join("data-mp")))));
        let _ = americasm_hook::TrampolineMem::allocate_and_seal(near_target, &[0xC3]);
        assert_eq!(TICK_REGS.load(Ordering::Relaxed), 1);
        assert!(NEAR_ALLOCS.load(Ordering::Relaxed) >= 1);
        assert!(runtime_lock().lock().unwrap().host_tick_registered);

        americasm_hook::register_near_allocator(None);
        crate::crash::uninstall_veh_crash_handler();
        reset();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn attach_discovered_yields_all_hooks_when_host_ui_is_active() {
        use crate::discovery::{ResolvedExtendedSync, ResolvedHostCore};

        let _lock = GLOBAL_RUNTIME_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        struct HostUiResetGuard;
        impl Drop for HostUiResetGuard {
            fn drop(&mut self) {
                crate::host_abi::set_host_ui_active(false);
                if let Ok(mut rt) = runtime_lock().lock() {
                    rt.enabled = false;
                    rt.title = None;
                }
            }
        }
        let _guard = HostUiResetGuard;

        if let Ok(mut rt) = runtime_lock().lock() {
            rt.enabled = true;
            rt.title = None;
        }
        crate::host_abi::set_host_ui_active(true);

        let synthetic_title = DiscoveredTitle {
            base: 0x0000_7FF7_0000_0000,
            size: 0x0800_0000,
            source: DiscoverySource::HostExport,
            resolved: ResolvedHostCore {
                script_tick_call_site: 0x1000,
                scr_create_thread: 0x2000,
                create_ped: 0x3000,
                ped_creation_params_ctor: 0x3100,
                create_player: 0x3200,
                create_vehicle: 0x3300,
                veh_creation_params_ctor: 0x3400,
                ped_teleport: 0x3500,
                g_blip_pool: 0x3600,
                local_player: 0x3700,
                ped_pool: 0x3800,
                veh_pool: 0x3900,
                sm_threads: 0x3A00,
            },
            pause_ui: None,
            world_sync: None,
            extended_sync: ResolvedExtendedSync::default(),
            combat_veh_sync: ResolvedCombatVehicleSync::default(),
            world_3d_sync: crate::discovery::ResolvedWorld3dSync::default(),
            save_free_boot: crate::discovery::ResolvedSaveFreeBoot::default(),
            stability_hooks: crate::discovery::ResolvedStabilityHooks::default(),
            stream_content: crate::discovery::ResolvedStreamContent::default(),
            settings_tabs: None,
            pause_trim: None,
            native_notify: None,
        };

        assert!(
            !attach_discovered(synthetic_title),
            "attach_discovered must return false and yield all hooks when host_ui_active=true"
        );
        let rt = runtime_lock().lock().unwrap();
        assert!(
            !rt.is_attached(),
            "runtime must NOT attach title when yielding"
        );
        assert!(
            rt.tick_hook.is_none(),
            "tick_hook must NOT install when yielding"
        );
        assert!(
            rt.script_hook.is_none(),
            "script_hook must NOT install when yielding"
        );
        assert!(
            !crate::overlay_d3d12::is_overlay_active(),
            "D3D12 overlay must NOT install when yielding"
        );
        assert!(
            !crate::overlay_input::is_wndproc_hooked(),
            "WndProc hook must NOT install when yielding"
        );
    }
}

#[cfg(all(test, windows))]
mod pin_tests {
    #[test]
    fn pin_self_module_pins_once_and_stays_pinned() {
        assert!(super::pin_self_module());
        assert!(super::pin_self_module());
    }
}

#[cfg(test)]
mod f06_production_wiring_tests {
    use super::*;
    use std::sync::atomic::Ordering;

    fn fresh_f06_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "americasm-f06-rt-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn f06_f8_console_scoreboard_nui_settings_page_disk_persistence_and_peer_left_end_to_end() {
        // 1. F8 console routes `block` / `unblock` / `blocks` to `OverlayCommand::PlayerBlockConsole`
        //    (never falling through to `SendChat("/block ...")`).
        let mut ui = crate::overlay_ui::StandaloneOverlayUi::new("");
        assert_eq!(
            ui.execute_console_command("block 2 voice"),
            Some(OverlayCommand::PlayerBlockConsole {
                cmd: "block".to_owned(),
                args: "2 voice".to_owned(),
            })
        );
        assert_eq!(
            ui.execute_console_command("unblock Bob"),
            Some(OverlayCommand::PlayerBlockConsole {
                cmd: "unblock".to_owned(),
                args: "Bob".to_owned(),
            })
        );
        assert_eq!(
            ui.execute_console_command("blocks clear"),
            Some(OverlayCommand::PlayerBlockConsole {
                cmd: "blocks".to_owned(),
                args: "clear".to_owned(),
            })
        );

        // 2. Connect lifecycle loads `<data-mp>\player_blocks.json` via `load_or_default` and binds
        //    `local_player_id` + server scope on roster arrival.
        let data_dir = fresh_f06_temp_dir("e2e");
        let mut rt = AsiRuntime::new();
        rt.config_path = Some(data_dir.join("multiplayer.ini"));
        rt.voice = Some(LiveAudioEngine::headless());

        handle_client_events(
            &mut rt,
            vec![ClientEvent::Connected {
                local_player_id: PlayerId(1),
                server_info: americasm_proto::ServerInfo::default(),
            }],
        );
        let expected_store_path = data_dir.join(crate::player_blocks::PLAYER_BLOCKS_FILENAME);
        assert_eq!(
            rt.player_blocks.storage_path(),
            Some(expected_store_path.as_path()),
            "Connected must configure persistent <data-mp>\\player_blocks.json via load_or_default"
        );

        let server_pk = [0x42u8; 32];
        let scope = americasm_proto::ServerBlockScope::from_server_pubkey(&server_pk);
        let secret = americasm_proto::ServerBlockSecret::generate().expect("csprng secret");
        let alice_id = americasm_proto::PlayerIdentity::generate().unwrap();
        let bob_id = americasm_proto::PlayerIdentity::generate().unwrap();
        let charlie_id = americasm_proto::PlayerIdentity::generate().unwrap();
        let alice_oid = secret.derive_opaque_id(alice_id.id());
        let bob_oid = secret.derive_opaque_id(bob_id.id());
        let charlie_oid = secret.derive_opaque_id(charlie_id.id());

        let roster_chunks = americasm_proto::encode_block_roster_chunks(
            true,
            scope,
            &[
                americasm_proto::BlockRosterPeer {
                    player_id: PlayerId(1),
                    opaque_id: alice_oid,
                    display_name: "Alice".to_owned(),
                },
                americasm_proto::BlockRosterPeer {
                    player_id: PlayerId(2),
                    opaque_id: bob_oid,
                    display_name: "Bob".to_owned(),
                },
            ],
        );
        for chunk in roster_chunks {
            handle_client_events(
                &mut rt,
                vec![ClientEvent::NetEvent {
                    sender_id: PlayerId::SERVER,
                    name: americasm_proto::EVENT_PLAYER_BLOCK_ROSTER.to_owned(),
                    payload: chunk,
                }],
            );
        }

        // 3. F8 console `block 2 voice` mutates ClientBlockManager, mutes LiveAudioEngine, and writes disk!
        handle_player_block_console_command(&mut rt, "block", "2 voice");
        assert!(rt.player_blocks.should_block_voice(PlayerId(2)));
        assert!(!rt.player_blocks.should_block_text(americasm_proto::MessageOrigin::Player(PlayerId(2))));
        assert_eq!(
            rt.voice.as_ref().unwrap().player_effective_gain(PlayerId(2)),
            0.0
        );
        assert!(
            expected_store_path.exists(),
            "F8 block command must persist <data-mp>\\player_blocks.json to disk"
        );

        // 4. Scoreboard NUI `blocks:toggleText` flows through ClientResourceManager::poll_and_tick
        //    -> ClientScriptFlush::player_block_nui_callbacks -> apply_client_script_flush!
        let _ = rt.resources.nui_mut().mount_frame(
            "americasm-core-ui",
            "https://americasm-nui.local/americasm-core-ui/ui/index.html",
            americasm_nui::NuiLayer::Modal,
        );
        rt.resources
            .nui_mut()
            .enqueue_inbound_callback(americasm_nui::NuiCallbackRequest {
                resource: "americasm-core-ui".to_owned(),
                callback: "blocks:toggleText".to_owned(),
                req_id: 42,
                payload_json: r#"{"playerId":2}"#.to_owned(),
                target: String::new(),
            })
            .expect("enqueue scoreboard NUI callback");
        let flush = rt.resources.poll_and_tick(
            Instant::now(),
            std::collections::BTreeMap::new(),
            rt.transport.state_bags(),
            &[],
            None,
        );
        assert_eq!(
            flush.player_block_nui_callbacks,
            vec![("blocks:toggleText".to_owned(), PlayerId(2))]
        );
        apply_client_script_flush(&mut rt, flush);
        assert!(rt.player_blocks.should_block_voice(PlayerId(2)));
        assert!(
            rt.player_blocks
                .should_block_text(americasm_proto::MessageOrigin::Player(PlayerId(2)))
        );
        let outbound_nui = rt.resources.nui_mut().drain_outbound_resource_messages();
        assert!(
            outbound_nui
                .iter()
                .any(|(res, msg)| res == "americasm-core-ui" && msg.contains("\"type\":\"blocks:state\"")),
            "scoreboard NUI toggle must push refreshed blocks:state back to americasm-core-ui"
        );

        // 5. Pause Menu > Settings > "Blocked Players" edit drains via `drain_player_block_settings_changes`
        //    and immediately unblocks + unmutes Bob!
        let row_id = format!(
            "{}{}",
            crate::player_blocks::SETTINGS_ROW_ENTRY_PREFIX,
            bob_oid.to_prefixed_string()
        );
        let cell = crate::settings_tabs::pages::cell(
            crate::player_blocks::BLOCKED_PLAYERS_SETTINGS_PAGE_ID,
            &row_id,
        )
        .expect("Blocked Players settings row must be registered");
        cell.store(0, Ordering::Relaxed); // 0 == Unblock
        drain_player_block_settings_changes(&mut rt);
        assert!(!rt.player_blocks.should_block_voice(PlayerId(2)));
        assert!(
            !rt.player_blocks
                .should_block_text(americasm_proto::MessageOrigin::Player(PlayerId(2)))
        );
        assert!(
            rt.voice.as_ref().unwrap().player_effective_gain(PlayerId(2)) > 0.0
        );

        // 6. Re-block Bob by name via F8, then disconnect PlayerId(2) (`ClientEvent::PlayerLeft`):
        //    `on_peer_left_with_voice` scrubs numeric slot 2 so unrelated Charlie reusing slot 2 is NOT blocked!
        handle_player_block_console_command(&mut rt, "block", "Bob both");
        assert!(rt.player_blocks.should_block_voice(PlayerId(2)));
        handle_client_events(
            &mut rt,
            vec![ClientEvent::PlayerLeft {
                player_id: PlayerId(2),
                reason: "disconnected".to_owned(),
            }],
        );
        assert!(!rt.player_blocks.should_block_voice(PlayerId(2)));
        assert!(
            rt.voice.as_ref().unwrap().player_effective_gain(PlayerId(2)) > 0.0
        );

        let charlie_roster = americasm_proto::encode_block_roster_chunks(
            false,
            scope,
            &[americasm_proto::BlockRosterPeer {
                player_id: PlayerId(2),
                opaque_id: charlie_oid,
                display_name: "Charlie".to_owned(),
            }],
        );
        for chunk in charlie_roster {
            handle_client_events(
                &mut rt,
                vec![ClientEvent::NetEvent {
                    sender_id: PlayerId::SERVER,
                    name: americasm_proto::EVENT_PLAYER_BLOCK_ROSTER.to_owned(),
                    payload: chunk,
                }],
            );
        }
        assert!(
            !rt.player_blocks.should_block_voice(PlayerId(2)),
            "unrelated peer Charlie reusing PlayerId(2) MUST NOT inherit Bob's voice block"
        );
        assert!(
            !rt.player_blocks
                .should_block_text(americasm_proto::MessageOrigin::Player(PlayerId(2))),
            "unrelated peer Charlie reusing PlayerId(2) MUST NOT inherit Bob's text block"
        );

        // 7. Reconnect reloads persisted `<data-mp>\player_blocks.json` from disk cleanly!
        let (reloaded, report) = crate::player_blocks::ClientBlockManager::load_or_default(&data_dir);
        assert_eq!(report.loaded_entries, 1);
        assert_eq!(
            reloaded
                .store()
                .entries_for_server(scope)
                .map_or(0, std::collections::BTreeMap::len),
            1
        );

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn f06_client_mutations_settings_clear_all_and_nui_parser_work_end_to_end() {
        let data_dir = fresh_f06_temp_dir("clear-all");
        let mut rt = AsiRuntime::new();
        rt.config_path = Some(data_dir.join("multiplayer.ini"));
        rt.voice = Some(LiveAudioEngine::headless());

        let server_pk = [0x99u8; 32];
        let scope = americasm_proto::ServerBlockScope::from_server_pubkey(&server_pk);
        let secret = americasm_proto::ServerBlockSecret::generate().unwrap();
        let alice_oid = secret.derive_opaque_id(americasm_proto::PlayerIdentity::generate().unwrap().id());
        let bob_oid = secret.derive_opaque_id(americasm_proto::PlayerIdentity::generate().unwrap().id());

        let (mut mgr, _) = crate::player_blocks::ClientBlockManager::load_or_default(&data_dir);
        mgr.on_connected(scope, PlayerId(1));
        mgr.on_peer_joined(PlayerId(1), alice_oid, "Alice", 10);
        mgr.on_peer_joined(PlayerId(2), bob_oid, "Bob", 10);
        rt.player_blocks = mgr;

        // Exercise all three real production dispatchers (`F8`, `Scoreboard NUI`, `Settings`).
        handle_player_block_console_command(&mut rt, "block", "2 voice");
        assert!(rt.player_blocks.should_block_voice(PlayerId(2)));
        assert_eq!(rt.voice.as_ref().unwrap().player_effective_gain(PlayerId(2)), 0.0);

        handle_player_block_nui_callback(&mut rt, "blocks:toggleText", PlayerId(2));
        assert!(
            rt.player_blocks
                .should_block_text(americasm_proto::MessageOrigin::Player(PlayerId(2)))
        );

        let clear_cell = crate::settings_tabs::pages::cell(
            crate::player_blocks::BLOCKED_PLAYERS_SETTINGS_PAGE_ID,
            crate::player_blocks::SETTINGS_ROW_CLEAR_ALL,
        )
        .expect("Clear All settings button must be registered");
        clear_cell.fetch_add(1, Ordering::Relaxed);
        drain_player_block_settings_changes(&mut rt);
        assert!(!rt.player_blocks.should_block_voice(PlayerId(2)));
        assert!(!rt.player_blocks.should_block_text(americasm_proto::MessageOrigin::Player(PlayerId(2))));
        assert!(rt.voice.as_ref().unwrap().player_effective_gain(PlayerId(2)) > 0.0);

        // Verify NUI playerId JSON parser handles int, string, snake_case, and rejects invalid/0.
        assert_eq!(
            crate::client_resources::parse_nui_player_id(r#"{"playerId":7}"#),
            Some(PlayerId(7))
        );
        assert_eq!(
            crate::client_resources::parse_nui_player_id(r#"{"player_id": "12"}"#),
            Some(PlayerId(12))
        );
        assert_eq!(
            crate::client_resources::parse_nui_player_id(r#"{"playerId":0}"#),
            None
        );
        assert_eq!(
            crate::client_resources::parse_nui_player_id(r#"{"other":7}"#),
            None
        );

        // Security regression (#259): untrusted third-party NUI resource MUST NOT invoke `blocks:*`
        // callbacks to silently unblock or mutate the player's local F06 block list.
        handle_player_block_console_command(&mut rt, "block", "2 both");
        assert!(rt.player_blocks.should_block_voice(PlayerId(2)));
        assert!(
            rt.player_blocks
                .should_block_text(americasm_proto::MessageOrigin::Player(PlayerId(2)))
        );
        rt.resources
            .nui_mut()
            .enqueue_inbound_callback(americasm_nui::NuiCallbackRequest {
                resource: "evil-third-party-nui".to_owned(),
                callback: "blocks:unblock".to_owned(),
                req_id: 99,
                payload_json: r#"{"playerId":2}"#.to_owned(),
                target: String::new(),
            })
            .expect("enqueue untrusted callback");
        let untrusted_flush = rt.resources.poll_and_tick(
            Instant::now(),
            std::collections::BTreeMap::new(),
            rt.transport.state_bags(),
            &[],
            None,
        );
        assert!(
            untrusted_flush.player_block_nui_callbacks.is_empty(),
            "third-party NUI resource MUST be rejected from invoking F06 blocks:* callbacks"
        );
        apply_client_script_flush(&mut rt, untrusted_flush);
        assert!(rt.player_blocks.should_block_voice(PlayerId(2)));
        assert!(
            rt.player_blocks
                .should_block_text(americasm_proto::MessageOrigin::Player(PlayerId(2)))
        );

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn the_stall_watch_test_setting_lowers_the_threshold_within_bounds() {
        // Unset or unreadable: ten seconds, as before.
        assert_eq!(stall_watch_timing(None), (10_000, 15_000));
        assert_eq!(stall_watch_timing(Some("soon")), (10_000, 15_000));
        // A one-second frame can be caught, with a short cooldown.
        assert_eq!(stall_watch_timing(Some(" 400 ")), (400, 2_000));
        // Never so low that a normal frame counts, never above the default.
        assert_eq!(stall_watch_timing(Some("5")), (200, 2_000));
        assert_eq!(stall_watch_timing(Some("90000")), (10_000, 2_000));
    }

    #[test]
    fn v3_stall_watch_gate_enforces_threshold_cooldown_budget_and_sp_dormancy() {
        let mut gate = StallWatchGate::new(10_000, 15_000, 2);
        // Never fires when disarmed or before the first script tick (`last_tick_ms == 0`).
        assert!(!gate.should_sample(false, 1_000, 50_000));
        assert!(!gate.should_sample(true, 0, 50_000));
        // Healthy ticking (`< 10 s` gap) never triggers.
        assert!(!gate.should_sample(true, 5_000, 14_999));
        // Crossing `10 s` triggers sample #1.
        assert!(gate.should_sample(true, 5_000, 15_000));
        // Cooldown (`15 s`) suppresses rapid re-triggers.
        assert!(!gate.should_sample(true, 5_000, 29_999));
        // After cooldown, sample #2 fires.
        assert!(gate.should_sample(true, 5_000, 30_000));
        // Budget cap (`max_samples = 2`) suppresses further snapshots.
        assert!(!gate.should_sample(true, 5_000, 100_000));

        // SP-dormant guard: `install_with_pdata(..., mp_enabled = false)` must stay inert.
        assert!(unsafe { crate::native_invoker::NativeInvoker::install_with_pdata(0, 0, None, false) }.is_none());
    }

    #[test]
    fn fill_speaker_cabin_states_keeps_same_vehicle_passengers_clear_and_muffles_external_speakers() {
        let mut cabins = HashMap::new();
        let same_car_pid = PlayerId(11);
        let outside_pid = PlayerId(12);
        let other_car_pid = PlayerId(13);

        let st_same = PlayerState {
            veh_net_id: NetEntityId(42),
            flags: player_flags::IN_VEHICLE,
            ..PlayerState::default()
        };

        let st_outside = PlayerState::default();

        let st_other = PlayerState {
            veh_net_id: NetEntityId(99),
            flags: player_flags::IN_VEHICLE,
            ..PlayerState::default()
        };

        let players = vec![
            (same_car_pid, st_same),
            (outside_pid, st_outside),
            (other_car_pid, st_other),
        ];

        fill_speaker_cabin_states(
            &mut cabins,
            NetEntityId(42),
            player_flags::IN_VEHICLE,
            &players,
        );

        let resp_same = cabins[&same_car_pid].evaluate();
        let resp_outside = cabins[&outside_pid].evaluate();
        let resp_other = cabins[&other_car_pid].evaluate();

        assert_eq!(
            resp_same.occlusion, 0.0,
            "same-vehicle passenger must have zero cabin muffling (got {})",
            resp_same.occlusion
        );
        assert!(
            resp_outside.occlusion > 0.3,
            "speaker outside closed vehicle must be cabin-muffled (got {})",
            resp_outside.occlusion
        );
        assert!(
            resp_other.occlusion > 0.3,
            "speaker in different vehicle must be cabin-muffled (got {})",
            resp_other.occlusion
        );
    }

    #[test]
    fn detach_clears_global_hook_registry_for_clean_reattach() {
        let _lock = tests::GLOBAL_RUNTIME_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let reg = americasm_hook::global_registry();
        let _slot = reg.register("v3_detach_test_hook", americasm_hook::HookCriticality::NonCritical);
        assert!(
            reg.snapshots()
                .iter()
                .any(|s| s.name == "v3_detach_test_hook")
        );

        detach();
        assert!(
            reg.snapshots().is_empty(),
            "detach() must clear americasm_hook::global_registry() so tripped slots reset"
        );
        DETACHING.store(false, Ordering::SeqCst);
    }

    #[test]
    fn end_session_state_arms_local_session_reset_suppresses_stale_sends_and_clears_weapons() {
        let mut rt = AsiRuntime::new();
        rt.world_ready = true;
        rt.granted_weapons.insert(0x1B06_D571);
        rt.held_weapon = 0x1B06_D571;
        rt.pending_local_weapon = Some(0x1B06_D571);
        rt.local_health = 25.0;
        rt.local_downed = true;
        rt.server_join_spawn = Some(([100.0, 200.0, 30.0], 1.5));

        rt.end_session_state();

        assert!(
            rt.pending_local_session_reset,
            "end_session_state must arm pending_local_session_reset (Bug #2)"
        );
        assert!(rt.pending_despawn_all);
        assert!(rt.granted_weapons.is_empty());
        assert!(rt.owned_weapons.is_empty());
        assert_eq!(rt.pending_local_weapon, None);
        assert_eq!(rt.local_health, 100.0);
        assert!(!rt.local_downed);
        assert_eq!(rt.server_join_spawn, None);

        // Stale Server-A state must NEVER be sent while reset or despawn is pending.
        assert!(!should_send_local_state(
            true,
            ConnectionStatus::Connected,
            false,
            true
        ));
        assert!(!should_send_local_state(
            true,
            ConnectionStatus::Connected,
            true,
            false
        ));
        assert!(should_send_local_state(
            true,
            ConnectionStatus::Connected,
            false,
            false
        ));
        assert!(!should_send_local_state(
            true,
            ConnectionStatus::Disconnected,
            false,
            false
        ));
    }

    #[test]
    fn r2_p1_1_spawn_acks_buffer_until_lmp3_ack_and_client_caps_omit_unwired_bits() {
        let mut rt = AsiRuntime::new();
        rt.connected_at = Some(Instant::now());
        rt.world_sync.record_spawn_ack(NetEntityId(101));
        rt.world_sync.record_spawn_ack(NetEntityId(102));

        // Before `EVENT_LMP3_ACK`, `flush_pending_spawn_acks_if_ready` MUST NOT drop buffered ACKs!
        assert!(!rt.lmp3_negotiated);
        assert_eq!(flush_pending_spawn_acks_if_ready(&mut rt), 0);
        // Verify both ACKs are still buffered by completing `EVENT_LMP3_ACK` negotiation.
        let server_ack = encode_lmp3_hello_payload(Lmp3Capabilities::IMPLEMENTED);
        handle_client_events(
            &mut rt,
            vec![ClientEvent::NetEvent {
                sender_id: PlayerId::SERVER,
                name: EVENT_LMP3_ACK.to_owned(),
                payload: server_ack,
            }],
        );
        assert!(rt.lmp3_negotiated);
        assert!(rt.negotiated_lmp3_caps.contains(Lmp3Capabilities::V3_SCOPED_STATE_BAGS));
        assert!(rt.negotiated_lmp3_caps.contains(Lmp3Capabilities::V3_ENTITY_SPAWN_ACK));
        assert!(
            rt.negotiated_lmp3_caps.contains(Lmp3Capabilities::V3_OWNERSHIP_EPOCH),
            "client must negotiate wired V3_OWNERSHIP_EPOCH bit"
        );
        assert!(
            rt.negotiated_lmp3_caps.contains(Lmp3Capabilities::V3_VEHICLE_TIMESTAMP),
            "client must negotiate wired V3_VEHICLE_TIMESTAMP bit"
        );
        assert!(
            rt.negotiated_lmp3_caps.contains(Lmp3Capabilities::V3_VEHICLE_EXTENDED),
            "client must negotiate V3_VEHICLE_EXTENDED now that car condition sync is wired"
        );
        assert!(
            !rt.negotiated_lmp3_caps.contains(Lmp3Capabilities::V3_SHARED_NPCS),
            "V3_SHARED_NPCS must remain OFF by default until live 2-client verification passes"
        );
        // Buffered ACKs were drained & flushed on `EVENT_LMP3_ACK`!
        assert!(rt.world_sync.take_pending_spawn_acks().is_empty());
    }

    #[test]
    fn shared_npcs_are_advertised_only_when_the_tester_opts_in() {
        let default_caps = client_lmp3_caps_for(false);
        assert_eq!(default_caps, Lmp3Capabilities::CLIENT_IMPLEMENTED);
        assert!(!default_caps.contains(Lmp3Capabilities::V3_SHARED_NPCS));

        let opted_in = client_lmp3_caps_for(true);
        assert!(opted_in.contains(Lmp3Capabilities::V3_SHARED_NPCS));
        assert_eq!(
            opted_in.bits() & !Lmp3Capabilities::V3_SHARED_NPCS.bits(),
            Lmp3Capabilities::CLIENT_IMPLEMENTED.bits(),
            "the switch adds shared NPCs and nothing else"
        );

        // A server that supports shared NPCs only runs them with a client that asked.
        let server_ack = encode_lmp3_hello_payload(Lmp3Capabilities::IMPLEMENTED);
        let off = apply_lmp3_ack(default_caps, &server_ack).expect("ack");
        assert!(!off.active_caps.contains(Lmp3Capabilities::V3_SHARED_NPCS));
        let on = apply_lmp3_ack(opted_in, &server_ack).expect("ack");
        assert!(on.active_caps.contains(Lmp3Capabilities::V3_SHARED_NPCS));
    }

    impl RestartHoldBackend for crate::restart_hold::RestartHoldState {
        fn enter_hold(
            &mut self,
            server_name: String,
            server_addr: String,
            reason: String,
            countdown: Duration,
            priority_token: Option<crate::restart_hold::ReconnectPriorityToken>,
            now: Instant,
        ) -> bool {
            crate::restart_hold::RestartHoldState::enter_hold(
                self,
                server_name,
                server_addr,
                reason,
                countdown,
                priority_token,
                now,
            );
            true
        }

        fn tick(&mut self, now: Instant) -> crate::restart_hold::RestartHoldAction {
            crate::restart_hold::RestartHoldState::tick(self, now)
        }
    }

    #[test]
    fn r2_p1_2_restart_hold_ticks_after_disconnect_and_forwards_priority_token() {
        let _lock = tests::GLOBAL_RUNTIME_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 1. Restart hold runs and triggers auto-reconnect while `ConnectionStatus::Disconnected`.
        // Use a test-local RestartHoldState through the `sync_and_tick_restart_hold_with` seam
        // so parallel tests holding `overlay_d3d12::overlay_state_lock()` or calling
        // `install_transport() -> clear_restart_hold()` cannot contend with this test.
        let mut hold = crate::restart_hold::RestartHoldState::new();
        let _ = take_requeued_overlay_commands();
        let mut rt = AsiRuntime::new();
        assert_eq!(rt.transport.status(), ConnectionStatus::Disconnected);
        rt.last_connected_endpoint = "127.0.0.1:7777".to_owned();
        rt.last_connected_server_name = "Test Restart Server".to_owned();

        let server_id = americasm_proto::identity::PlayerIdentity::generate().expect("server id");
        let proto_tok = americasm_proto::lmp3::ReconnectPriorityToken::sign(
            &server_id,
            "cta:1111222233334444",
            1_700_000_000,
            300,
            [0x7Au8; 16],
        );
        rt.pending_reconnect_priority_token =
            Some(("127.0.0.1:7777".to_owned(), proto_tok.clone()));

        let t0 = Instant::now();
        assert!(RestartHoldBackend::enter_hold(
            &mut hold,
            "Test Restart Server".to_owned(),
            "127.0.0.1:7777".to_owned(),
            "Deploying patch".to_owned(),
            Duration::from_secs(5),
            Some(crate::restart_hold::ReconnectPriorityToken {
                server_addr: "127.0.0.1:7777".to_owned(),
                token_hex: "aa".repeat(64),
                expires_at: t0 + Duration::from_secs(120),
            }),
            t0,
        ));
        assert!(hold.is_active());

        // Before countdown expiry -> does not reconnect yet.
        assert!(!sync_and_tick_restart_hold_with(
            &mut rt,
            t0 + Duration::from_secs(2),
            &mut hold,
        ));
        // After countdown expiry while still Disconnected -> fires TriggerAutoReconnect!
        assert!(sync_and_tick_restart_hold_with(
            &mut rt,
            t0 + Duration::from_secs(6),
            &mut hold,
        ));
        let cmds = take_requeued_overlay_commands();
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                OverlayCommand::Connect { endpoint, .. } if endpoint == "127.0.0.1:7777"
            )),
            "auto-reconnect must requeue OverlayCommand::Connect even after disconnect"
        );
        assert_eq!(
            rt.pending_reconnect_priority_token
                .as_ref()
                .map(|(ep, tok)| (ep.as_str(), tok.nonce)),
            Some(("127.0.0.1:7777", [0x7Au8; 16])),
            "signed priority token must remain preserved for connect_transport_unlocked"
        );

        // 2. `connect_transport_unlocked_with_priority_token` succeeds with a saved token inside
        // an SP-isolated data-mp temp directory.
        let tmp = std::env::temp_dir().join(format!(
            "am_r2_prio_tok_{}",
            std::process::id()
        ));
        let mp_dir = tmp.join("data-mp");
        let _ = fs::create_dir_all(&mp_dir);
        let key_path = mp_dir.join("identity.key");
        let transport = connect_transport_unlocked_with_priority_token(
            &key_path,
            "127.0.0.1:59991",
            "PlayerOne",
            0,
            Some(proto_tok),
        )
        .expect("connect with priority token");
        assert_eq!(transport.status(), ConnectionStatus::Connecting);
        hold.clear();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn r2_p1_2_session_switch_completes_multi_server_lifecycle_without_wedging() {
        let mut rt = AsiRuntime::new();
        rt.config.server = "127.0.0.1:7777".to_owned();
        rt.install_transport(ClientTransport::new(), "connect #1");
        assert_eq!(
            rt.session_switch.phase(),
            crate::session_switch::SwitchPhase::Connecting
        );
        handle_client_events(
            &mut rt,
            vec![ClientEvent::Connected {
                local_player_id: PlayerId(1),
                server_info: americasm_proto::ServerInfo::default(),
            }],
        );
        assert_eq!(
            rt.session_switch.phase(),
            crate::session_switch::SwitchPhase::Active
        );
        assert_eq!(rt.session_switch.completed_switches(), 1);
        assert_eq!(rt.session_switch.active_server(), Some("127.0.0.1:7777"));

        // Switch to Server #2: must NOT wedge in ResettingSubsystems!
        rt.config.server = "127.0.0.1:7778".to_owned();
        rt.install_transport(ClientTransport::new(), "switch #2");
        assert_eq!(
            rt.session_switch.phase(),
            crate::session_switch::SwitchPhase::Connecting
        );
        handle_client_events(
            &mut rt,
            vec![ClientEvent::Connected {
                local_player_id: PlayerId(2),
                server_info: americasm_proto::ServerInfo::default(),
            }],
        );
        assert_eq!(
            rt.session_switch.phase(),
            crate::session_switch::SwitchPhase::Active
        );
        assert_eq!(rt.session_switch.completed_switches(), 2);
        assert_eq!(rt.session_switch.active_server(), Some("127.0.0.1:7778"));
    }

    #[test]
    fn r2_p1_2_crash_bundle_consumes_real_symbols_stall_frames_and_scrubs_player_names() {
        let mut syms = HashMap::new();
        syms.insert("script_tick_call_site".to_owned(), 0x22000);
        syms.insert("ped_factory_create".to_owned(), 0x50000);
        let base = 0x1_4000_0000usize;
        let stall = crate::stall_watch::format_stall_snapshot(
            &[crate::stall_watch::CapturedThreadStack {
                tid: 100,
                frames: vec![(base + 0x2215C) as u64, (base + 0x50080) as u64],
            }],
            1,
            base,
            0x0600_0000,
            100,
        );
        let raw_log = r"exception rva=0x2215c user=C:\Users\Alice Smith\AppData player=SecretNick";
        let bundle = build_symbolized_crash_bundle(
            raw_log,
            Some(&stall),
            &syms,
            &["SecretNick".to_owned()],
        );
        assert_eq!(
            bundle.primary_bucket,
            crate::crash_bundle::SubsystemBucket::HostCore
        );
        assert!(
            bundle
                .frames
                .iter()
                .any(|f| f.nearest_symbol.as_deref() == Some("script_tick_call_site")),
            "must symbolize real RVA from stall/crash log"
        );
        assert!(
            bundle
                .frames
                .iter()
                .any(|f| f.nearest_symbol.as_deref() == Some("ped_factory_create")),
            "must symbolize second stall frame"
        );
        assert!(!bundle.scrubbed_crash_log.contains("Alice Smith"));
        assert!(!bundle.scrubbed_crash_log.contains("SecretNick"));
        assert!(bundle.scrubbed_stall_snapshot.contains("2215c"));
    }

    #[test]
    fn p1_5_returning_mp_base_player_triggers_one_shot_reswap_if_boot_missed_protagonist_ptrs() {
        let model = DEFAULT_RP_PED_MODEL;
        // Boot upgraded model before spawn -> no redundant swap needed for matching saved model.
        assert!(!needs_returning_player_model_swap(model, model, true, false, false));
        // Boot ran before Lucia/Jason ptrs were ready -> triggers one-shot re-swap even when matching!
        assert!(needs_returning_player_model_swap(model, model, false, false, false));
        // Once the one-shot re-swap has been queued, it does not loop.
        assert!(!needs_returning_player_model_swap(model, model, false, true, false));
        // A ped the client already made with `CreatePlayer` gets no re-swap.
        assert!(!needs_returning_player_model_swap(model, model, false, false, true));
        // A different saved model still swaps after that.
        assert!(needs_returning_player_model_swap(model, model ^ 1, false, false, true));
        // Different saved model always swaps.
        assert!(needs_returning_player_model_swap(model, model ^ 1, true, true, false));
        // Zero saved model never swaps.
        assert!(!needs_returning_player_model_swap(model, 0, false, false, false));
    }

    #[test]
    fn player_ready_waits_for_landing_creator_and_the_saved_character() {
        let ready = PlayerReadyInputs {
            world_ready: true,
            landing_pending: false,
            creator_pending: false,
            swap_pending: false,
            wanted_model: Some(7),
            ped_model: 7,
        };
        assert!(player_ready_now(&ready));
        assert!(!player_ready_now(&PlayerReadyInputs {
            world_ready: false,
            ..ready
        }));
        assert!(!player_ready_now(&PlayerReadyInputs {
            landing_pending: true,
            ..ready
        }));
        assert!(!player_ready_now(&PlayerReadyInputs {
            creator_pending: true,
            ..ready
        }));
        assert!(!player_ready_now(&PlayerReadyInputs {
            swap_pending: true,
            ..ready
        }));
        // Still the boot ped: not ready until the swap to the saved character.
        assert!(!player_ready_now(&PlayerReadyInputs {
            ped_model: 9,
            ..ready
        }));
        // No saved character (no character system): any model.
        assert!(player_ready_now(&PlayerReadyInputs {
            wanted_model: None,
            ped_model: 9,
            ..ready
        }));
    }

    #[test]
    fn loading_page_waits_for_player_ready_and_a_spawn_hold() {
        let early = Some(Duration::from_secs(5));
        assert!(!loading_page_may_close(false, true, false, early));
        assert!(!loading_page_may_close(true, false, false, early));
        assert!(loading_page_may_close(true, true, false, early));
        // A held player keeps the page up, also after the ready event.
        assert!(!loading_page_may_close(true, true, true, early));
        assert!(!loading_page_may_close(
            true,
            false,
            true,
            Some(Duration::from_secs(600))
        ));
        // A ready event that never comes does not keep the page up for long.
        assert!(loading_page_may_close(
            true,
            false,
            false,
            Some(PLAYER_READY_LONGEST)
        ));
    }

    #[test]
    fn t007_after_read_180ms_hitch_keeps_observer_spike_under_12cm() {
        use americasm_proto::interp::RemotePlayer;
        use americasm_proto::net_timeline::{
            RenderClock, SenderTimeline, relay_age_ms, resample_player_state,
        };

        // Replay a 5.5 m/s runner over 5 s with a 180 ms AfterRead hitch at t=2200 ms.
        // Uses the real `stamp_local_capture_time` + `send_local_state` zero-fallback rule
        // + `SenderTimeline` + `relay_age_ms` + `resample_player_state` + `RemotePlayer`.
        const SPEED: f32 = 5.5;
        const EPOCH: u32 = 10_000;
        const HITCH_AT: u64 = 2200;
        const HITCH_MS: u64 = 180;

        for phase in [0u64, 10, 20, 30] {
            let mut tx_packets: Vec<(u64, PlayerState)> = Vec::new();
            let mut seq = 0u32;
            let mut next_send_ms = 0u64;
            for frame in 1..=150u64 {
                let ms = (frame * 1000) / 30;
                let (read_ms, send_ms) = if ms == HITCH_AT {
                    (ms, ms + HITCH_MS)
                } else if (HITCH_AT..HITCH_AT + HITCH_MS).contains(&ms) {
                    continue;
                } else {
                    (ms, ms)
                };
                if ms < next_send_ms {
                    continue;
                }
                next_send_ms = ms + 33;
                seq += 1;
                let mut st = PlayerState {
                    player_id: PlayerId(1),
                    seq,
                    pos: [SPEED * (read_ms as f32 / 1000.0), 0.0, 0.0],
                    vel: [SPEED, 0.0, 0.0],
                    ..PlayerState::default()
                };
                // Capture stamp path from runtime.rs:
                stamp_local_capture_time(&mut st, EPOCH + read_ms as u32);
                // ClientTransport::send_local_state fallback when tick_ms == 0:
                if st.tick_ms == 0 {
                    st.tick_ms = EPOCH + send_ms as u32;
                }
                // Match T-005 `runner_replay::sampling` CLEAN link (0 ms wire delay).
                tx_packets.push((send_ms, st));
            }

            // Server 25 Hz relay collects downlink snapshots, then observer polls & renders at
            // 30 FPS in chronological lockstep (so RemotePlayer's 32-slot ring never evicts).
            let mut timeline = SenderTimeline::new();
            let mut latest: Option<PlayerState> = None;
            let mut downlink: Vec<(u64, u64, PlayerState)> = Vec::new();
            let mut tx_idx = 0usize;
            for srv_ms in (phase..=4800u64).step_by(40) {
                while tx_idx < tx_packets.len() && tx_packets[tx_idx].0 <= srv_ms {
                    let (arr, st) = &tx_packets[tx_idx];
                    tx_idx += 1;
                    timeline.observe(u64::from(st.tick_ms), *arr);
                    latest = Some(st.clone());
                }
                if let Some(ref st) = latest {
                    let age = relay_age_ms(&timeline, u64::from(st.tick_ms), srv_ms).unwrap_or(0);
                    let mut relayed = resample_player_state(st, age);
                    // Server stamps each relayed snapshot with its own monotonic server tick.
                    relayed.seq = (srv_ms / 40 + 1) as u32;
                    downlink.push((srv_ms, srv_ms, relayed));
                }
            }

            let mut rp = RemotePlayer::new(PlayerId(1), "Runner", 1);
            rp.set_snapshot_interval_ms(40);
            let mut rc = RenderClock::new(40.0);
            let mut dl_idx = 0usize;
            let mut peak_cm = 0.0_f32;
            for frame in 1..=140u64 {
                let local_ms = (frame * 1000) / 30;
                while dl_idx < downlink.len() && downlink[dl_idx].0 <= local_ms {
                    let (recv_ms, srv_ms, relayed) = &downlink[dl_idx];
                    dl_idx += 1;
                    rc.observe_polled(*recv_ms, *srv_ms, 0);
                    rp.push_snapshot_with_server_time(relayed.clone(), *recv_ms, *srv_ms);
                }
                let Some(render_ms) = rc.render_ms(local_ms) else {
                    continue;
                };
                if !(HITCH_AT..HITCH_AT + 400).contains(&render_ms) {
                    continue;
                }
                if let Some(ist) = rp.sample_at_server_time(render_ms) {
                    let true_x = SPEED * (render_ms as f32 / 1000.0);
                    peak_cm = peak_cm.max((ist.pos[0] - true_x).abs() * 100.0);
                }
            }
            assert!(
                peak_cm < 12.0,
                "phase={phase}: 180 ms AfterRead hitch observer spike {peak_cm:.2} cm >= 12.0 cm"
            );
        }
    }

    #[test]
    fn quit_sequence_posts_close_waits_and_falls_back_to_hard_terminate() {
        let steps = std::cell::RefCell::new(Vec::new());
        run_quit_sequence(
            QuitTarget {
                hwnd: 0x1234,
                reason: Some("closing browser"),
                graceful_wait: Duration::from_millis(400),
            },
            || steps.borrow_mut().push("clean_exit".to_owned()),
            |r| steps.borrow_mut().push(format!("disconnect:{r}")),
            || steps.borrow_mut().push("detach".to_owned()),
            |h| {
                steps.borrow_mut().push(format!("post_close:0x{h:x}"));
                true
            },
            |d| steps.borrow_mut().push(format!("sleep:{}ms", d.as_millis())),
            |code| steps.borrow_mut().push(format!("terminate:{code}")),
        );
        assert_eq!(
            *steps.borrow(),
            vec![
                "clean_exit",
                "disconnect:closing browser",
                "detach",
                "post_close:0x1234",
                "sleep:400ms",
                "terminate:0",
            ]
        );
    }

    #[test]
    fn quit_sequence_skips_graceful_wait_when_no_hwnd_or_close_fails() {
        let steps = std::cell::RefCell::new(Vec::new());
        run_quit_sequence(
            QuitTarget {
                hwnd: 0,
                reason: None,
                graceful_wait: Duration::from_millis(400),
            },
            || steps.borrow_mut().push("clean_exit"),
            |_| steps.borrow_mut().push("disconnect"),
            || steps.borrow_mut().push("detach"),
            |_| {
                steps.borrow_mut().push("post_close");
                true
            },
            |_| steps.borrow_mut().push("sleep"),
            |_| steps.borrow_mut().push("terminate"),
        );
        assert_eq!(*steps.borrow(), vec!["clean_exit", "detach", "terminate"]);

        let steps2 = std::cell::RefCell::new(Vec::new());
        run_quit_sequence(
            QuitTarget {
                hwnd: 0x5678,
                reason: None,
                graceful_wait: Duration::from_millis(400),
            },
            || steps2.borrow_mut().push("clean_exit"),
            |_| steps2.borrow_mut().push("disconnect"),
            || steps2.borrow_mut().push("detach"),
            |_| {
                steps2.borrow_mut().push("post_close");
                false
            },
            |_| steps2.borrow_mut().push("sleep"),
            |_| steps2.borrow_mut().push("terminate"),
        );
        assert_eq!(
            *steps2.borrow(),
            vec!["clean_exit", "detach", "post_close", "terminate"]
        );
    }

    #[test]
    fn quit_watchdog_fires_hard_terminate_when_shutdown_stalls() {
        let (tx, rx) = std::sync::mpsc::channel();
        arm_quit_watchdog(Duration::from_millis(30), move |code| {
            let _ = tx.send(code);
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(0),
            "quit watchdog must trigger hard termination even if detach stalls"
        );
    }

    #[test]
    fn record_script_tick_heartbeat_updates_registered_tid_across_worker_threads() {
        use std::sync::mpsc;

        crate::native_invoker::clear_script_main_thread();

        // Keep worker A alive while worker B ticks so the OS cannot recycle worker A's TID.
        let (a_done_tx, a_done_rx) = mpsc::channel();
        let (a_release_tx, a_release_rx) = mpsc::channel();
        let worker_a = std::thread::spawn(move || {
            record_script_tick_heartbeat();
            let tid = crate::native_invoker::script_main_thread_id();
            let on = crate::native_invoker::is_on_script_main_thread();
            a_done_tx.send((tid, on)).expect("send worker A result");
            let _ = a_release_rx.recv();
        });
        let (tid_a, on_a) = a_done_rx.recv().expect("recv worker A result");
        assert_ne!(tid_a, 0);
        assert!(on_a);

        // Tick 2 is dispatched by RAGE9's fiber/worker pool on a different OS thread B:
        // the heartbeat must update SCRIPT_MAIN_TID so synchronous native calls do not fail
        // with `SyncInvokeError::WrongThread`.
        let (b_done_tx, b_done_rx) = mpsc::channel();
        let (b_release_tx, b_release_rx) = mpsc::channel();
        let worker_b = std::thread::spawn(move || {
            record_script_tick_heartbeat();
            let tid = crate::native_invoker::script_main_thread_id();
            let on = crate::native_invoker::is_on_script_main_thread();
            b_done_tx.send((tid, on)).expect("send worker B result");
            let _ = b_release_rx.recv();
        });
        let (tid_b, on_b) = b_done_rx.recv().expect("recv worker B result");
        assert_ne!(tid_b, 0);
        assert_ne!(tid_a, tid_b, "concurrent OS worker threads have distinct TIDs");
        assert!(on_b, "current script-tick worker thread B must be authorized");

        // An unrelated background thread C that never ran a script tick stays unauthorized.
        let on_c = std::thread::spawn(crate::native_invoker::is_on_script_main_thread)
            .join()
            .expect("worker C joined");
        assert!(!on_c, "unrelated background thread must remain rejected");

        let _ = a_release_tx.send(());
        let _ = b_release_tx.send(());
        worker_a.join().expect("worker A joined");
        worker_b.join().expect("worker B joined");
        crate::native_invoker::clear_script_main_thread();
    }
}
