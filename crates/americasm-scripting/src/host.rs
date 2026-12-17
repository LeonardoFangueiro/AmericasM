//! Host-side event/command/keybind queues, per-tick coalesced State Bag queue (fixing
//! AmericasM's `#TODO` unthrottled write storm per `performance design guidelines` §3.1),
//! centralized [`ResourceOwnershipRegistry`], [`AceEngine`] integration, and [`InMemoryHostApi`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use americasm_proto::{
    BagTarget, BagValue, EventTarget, NetEntityId, PlayerId, PlayerState, ShopAppearanceRequest,
    ShopZone, StateBagStore, VehicleState,
};
use americasm_resources::{CapabilitiesManifest, ResourceCapability};

use crate::{
    AceEngine, ConVarScope, ConVarStore, DbBridge, DisposalReport, EconomyBridge, HttpBridge,
    InMemoryKvpStore, KvpBridge, KvpFindHandleTable, KvpValue, OwnedHandle, OwnedKind,
    PersistentTaskBridge, ResourceOwnershipRegistry, ScriptError, ScriptHostApi, ScriptValue,
    validate_script_args,
};

/// Maximum buffered script log entries retained per tick in [`InMemoryHostApi`].
pub const MAX_LOGS_PER_TICK: usize = 256;

/// Maximum byte length of a single script log line in [`InMemoryHostApi`].
pub const MAX_LOG_LINE_BYTES: usize = 512;

/// Server-level allowlist policy applied on top of `[capabilities]` in `api_version >= 2`
/// manifests; the Http and AceMutate allowlists also apply to `api_version == 1` resources.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CapabilityPolicy {
    /// When `Some`, only listed resources (or `"*"`) may use `PerformHttpRequest` even if their
    /// manifest declares `http = true`.
    pub allow_http_resources: Option<BTreeSet<String>>,
    /// When `Some`, only listed resources (or `"*"`) may call `AddAce`/`AddPrincipal` even if
    /// their manifest declares `ace_mutate = true`.
    pub allow_ace_mutate_resources: Option<BTreeSet<String>>,
}

impl CapabilityPolicy {
    /// Evaluates whether `resource` (at `api_version` with declared `caps`) may use `cap`.
    ///
    /// `api_version == 1` resources need no `[capabilities]` declaration (V1 backward
    /// compatibility), but the operator allowlists for Http and AceMutate apply to every
    /// `api_version`.
    pub fn check(
        &self,
        resource: &str,
        api_version: u32,
        caps: &CapabilitiesManifest,
        cap: ResourceCapability,
    ) -> Result<(), ScriptError> {
        if api_version >= 2 && !caps.is_declared(cap) {
            return Err(ScriptError::PermissionDenied(format!(
                "resource '{resource}' (api_version = {api_version}) does not declare capability '{}' in resource.toml",
                cap.as_str()
            )));
        }
        match cap {
            ResourceCapability::Http => {
                if let Some(allowed) = &self.allow_http_resources
                    && !allowed.contains("*")
                    && !allowed.contains(resource)
                {
                    return Err(ScriptError::PermissionDenied(format!(
                        "resource '{resource}' is not permitted in server.toml [capabilities].allow_http_resources"
                    )));
                }
            }
            ResourceCapability::AceMutate => {
                if let Some(allowed) = &self.allow_ace_mutate_resources
                    && !allowed.contains("*")
                    && !allowed.contains(resource)
                {
                    return Err(ScriptError::PermissionDenied(format!(
                        "resource '{resource}' is not permitted in server.toml [capabilities].allow_ace_mutate_resources"
                    )));
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// Queued outbound event emitted by a script during a tick.
#[derive(Clone, Debug, PartialEq)]
pub enum OutboundEvent {
    Server {
        resource: String,
        name: String,
        args: Vec<ScriptValue>,
    },
    Client {
        resource: String,
        name: String,
        target: EventTarget,
        args: Vec<ScriptValue>,
    },
    Local {
        resource: String,
        name: String,
        args: Vec<ScriptValue>,
    },
}

/// Registered script command (`RegisterCommand`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScriptCommand {
    pub resource: String,
    pub name: String,
    pub restricted: bool,
}

/// Maximum active coordinate blips a single script resource may register simultaneously.
pub const MAX_BLIPS_PER_RESOURCE: usize = 64;

/// Maximum active 3D ground markers a single client resource may register simultaneously.
pub const MAX_MARKERS_PER_RESOURCE: usize = 128;

/// Maximum active floating 3D world text entries a single client resource may register simultaneously.
pub const MAX_WORLD_TEXTS_PER_RESOURCE: usize = 128;

/// Maximum UTF-8 byte length accepted for `ShowNotification` / `ShowHelpText`.
pub const MAX_HUD_TEXT_BYTES: usize = 256;

/// Maximum inbound NUI callbacks drained per client Lua tick (inside the client tick watchdog budget).
pub const MAX_NUI_CALLBACKS_PER_TICK: usize = 8;

/// Maximum outbound NUI JSON payload size (64 KiB).
pub const MAX_NUI_JSON_BYTES: usize = 64 * 1024;

/// Outbound JSON message queued by client Lua `SendNUIMessage`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NuiOutboundMessage {
    pub resource: String,
    pub payload_json: String,
}

/// A client script's request for the server's loading screen page (a resource's
/// `[nui].loadscreen`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LoadingScreenOp {
    /// `SendLoadingScreenMessage(json)`: a JSON object or array for the page.
    Message(String),
    /// `ShutdownLoadingScreenNui()`: a page with `loadscreen_manual_shutdown` may close.
    Shutdown,
    /// `SetManualShutdownLoadingScreenNui(manual)`: whether the loading page waits for
    /// `ShutdownLoadingScreenNui` (as `loadscreen_manual_shutdown` in the manifest).
    SetManual(bool),
}

/// Most loading screen requests kept between two client ticks.
pub const MAX_LOADING_SCREEN_OPS: usize = 64;

/// Focus/cursor mutation queued by client Lua `SetNuiFocus(hasFocus, hasCursor)`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NuiFocusUpdate {
    pub resource: String,
    pub has_focus: bool,
    pub has_cursor: bool,
}

/// Keep-input mutation queued by client Lua `SetNuiFocusKeepInput(keepInput)`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NuiFocusKeepInputUpdate {
    pub resource: String,
    pub keep_input: bool,
}

/// The server's world clock and weather, as server scripts read them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorldEnvView {
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    /// Canonical weather preset name (`CLEAR`, `RAIN`, ...).
    pub weather: String,
    pub frozen: bool,
}

/// A change to the server's world clock and weather from a server script; `None` keeps a part.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorldEnvPatch {
    pub hour: Option<u8>,
    pub minute: Option<u8>,
    /// Weather preset name, upper case; the server checks it against its preset list.
    pub weather: Option<String>,
    pub frozen: Option<bool>,
}

/// A client script's DUI change (`CreateDui` and friends), queued for the client mod.
#[derive(Clone, Debug, PartialEq)]
pub enum DuiOp {
    /// A new DUI `id` showing `url` (already mapped to the NUI host) at `w` x `h`.
    Create { id: u32, url: String, w: u32, h: u32 },
    Destroy { id: u32 },
    SetUrl { id: u32, url: String },
    /// A JSON message to the page (`SendDuiMessage`).
    Message { id: u32, json: String },
    /// Show the DUI this tick as a 2D sprite: centre `x, y`, size `w, h` (0..1 of the screen,
    /// the `DrawSprite` convention) turned by `heading` degrees.
    Sprite {
        id: u32,
        rect: [f32; 4],
        heading: f32,
    },
    /// Show the DUI on a world quad: top-left, top-right, bottom-right, bottom-left corners.
    World { id: u32, corners: [[f32; 3]; 4] },
    ClearWorld { id: u32 },
    /// Mouse input for the DUI page (`SendDuiMouseMove` / `Down` / `Up` / `Wheel`).
    Mouse { id: u32, input: DuiMouse },
    /// Show the DUI this tick on a world quad built from two `DrawSpritePoly` triangles. Corners
    /// are ordered by texture coordinate: (0,0), (1,0), (1,1), (0,1).
    Poly { id: u32, corners: [[f32; 3]; 4] },
}

/// Mouse input for a DUI page, in the page's own CSS pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DuiMouse {
    Move { x: i32, y: i32 },
    /// `button`: 0 left, 1 middle, 2 right.
    Down { button: u8 },
    Up { button: u8 },
    /// Wheel deltas in pixels (`dy > 0` scrolls down).
    Wheel { dx: i32, dy: i32 },
}

/// Snapshot of the local client player's live engine state exposed to client Lua 5.4 natives.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalPlayerSnapshot {
    pub player_id: PlayerId,
    pub pos: [f32; 3],
    pub heading: f32,
    pub health: f32,
    pub in_vehicle: bool,
    pub current_shop_zone: Option<ShopZone>,
    /// Weapons and handheld items the local ped can draw, in wheel order (game item hashes).
    pub weapons: Vec<OwnedWeapon>,
    /// The item in the local ped's hands (0 = empty hands).
    pub held_weapon: u32,
    /// Vehicles players sit in, the local player's included, by network id.
    pub vehicles: Vec<ScriptVehicle>,
    /// The game's pause menu, map or settings screen is up (`IsPauseMenuActive`).
    pub game_paused: bool,
    /// The game's own radio as the local player hears it (`GetPlayerRadioState`).
    pub radio: GameRadioState,
}

/// The game's radio for the local player.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GameRadioState {
    /// The radio could be read on this game build.
    pub known: bool,
    /// The player sits in a vehicle (driver or passenger).
    pub in_vehicle: bool,
    /// A station is playing for the player.
    pub on: bool,
    /// The station's name hash (0 when off).
    pub station: u32,
}

/// A vehicle client scripts can see: one a player sits in, as the players' own reports say.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScriptVehicle {
    /// The vehicle's network id (never 0).
    pub net_id: u32,
    /// The game's model hash.
    pub model: u64,
    pub pos: [f32; 3],
    /// Radians, as `LocalPlayerSnapshot::heading`.
    pub heading: f32,
    /// Metres per second.
    pub speed: f32,
    /// `(seat, player)`: seat 0 is the driver, 1 and up the passengers.
    pub occupants: Vec<(i8, PlayerId)>,
    /// The car's [`americasm_proto::vehicle_flags`] as the server tracks them, or `None` for a car
    /// only a player's own report told us about (those carry no light or engine state).
    pub flags: Option<u16>,
}

/// Most vehicles handed to scripts per tick.
pub const MAX_SCRIPT_VEHICLES: usize = 512;

/// The vehicles scripts see: every vehicle in `world` (the server's cars; parked ones too, with
/// their own speed and seats), then the players' reports of the vehicles they sit in, which add
/// the ones `world` lacks and give the freshest place of a car its driver reports. Clients pass
/// what the server sent them, the server its own cars.
pub fn script_vehicles<'a>(
    world: impl IntoIterator<Item = (NetEntityId, &'a VehicleState)>,
    players: impl IntoIterator<Item = (PlayerId, &'a PlayerState)>,
) -> Vec<ScriptVehicle> {
    use americasm_proto::player_flags;
    let finite = |v: f32| if v.is_finite() { v } else { 0.0 };
    let speed_of = |vel: &[f32; 3]| finite(vel.iter().map(|v| v * v).sum::<f32>().sqrt());
    let mut out: Vec<ScriptVehicle> = world
        .into_iter()
        .filter(|(id, _)| id.0 != NetEntityId::NONE.0)
        .take(MAX_SCRIPT_VEHICLES)
        .map(|(id, st)| ScriptVehicle {
            net_id: id.0,
            model: st.model,
            pos: st.pos,
            heading: finite(heading_from_quat(st.rot_quat)),
            speed: speed_of(&st.vel),
            occupants: st.seat_occupants.iter().take(16).map(|&(s, p)| (s, p)).collect(),
            flags: Some(st.flags),
        })
        .collect();
    let from_world = out.len();
    for (pid, st) in players {
        let id = st.veh_net_id.0;
        if st.flags & player_flags::IN_VEHICLE == 0 || id == NetEntityId::NONE.0 {
            continue;
        }
        let i = match out.iter().position(|v| v.net_id == id) {
            Some(i) => i,
            None if out.len() < MAX_SCRIPT_VEHICLES => {
                out.push(ScriptVehicle {
                    net_id: id,
                    ..Default::default()
                });
                out.len() - 1
            }
            None => continue,
        };
        let known = i < from_world;
        let v = &mut out[i];
        let driver = st.seat_idx == 0;
        if driver || (!known && v.occupants.is_empty()) {
            v.model = st.veh_model;
            v.pos = st.veh_pos;
            v.heading = finite(st.veh_heading);
            if !known {
                v.speed = speed_of(&st.vel);
            }
        }
        // The player's own report of their seat wins over the server's list.
        v.occupants.retain(|&(s, p)| p != pid && s != st.seat_idx);
        if v.occupants.len() < 16 {
            v.occupants.push((st.seat_idx, pid));
        }
    }
    out
}

/// Heading (radians, about the up axis) of a `[x, y, z, w]` rotation.
fn heading_from_quat(q: [f32; 4]) -> f32 {
    let siny_cosp = 2.0 * (q[3] * q[2] + q[0] * q[1]);
    let cosy_cosp = 1.0 - 2.0 * (q[1] * q[1] + q[2] * q[2]);
    siny_cosp.atan2(cosy_cosp)
}

/// One entry of [`LocalPlayerSnapshot::weapons`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnedWeapon {
    /// The game's item hash.
    pub hash: u32,
    /// Lowercase group name (`pistol`, `rifle`, ... or `gadget`).
    pub group: String,
    /// Display name for gadgets (`Binoculars`); empty for weapons, whose names are unknown.
    pub label: String,
}

/// Resource-owned coordinate blip registered via `AddBlipForCoord`.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptBlip {
    pub id: u32,
    pub resource: String,
    pub pos: [f32; 3],
    pub label: String,
    /// The blip's style hash (`0` for the default style); see [`crate::blips`].
    pub sprite: u32,
    pub color: u32,
    /// Colour, scale, range and what it follows, as the blip setters left them.
    pub look: crate::blips::BlipLook,
}

/// Resource-owned declarative 3D ground/world marker registered via `RegisterWorldMarker`.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptWorldMarker {
    pub id: u32,
    pub resource: String,
    pub kind: u8,
    pub pos: [f32; 3],
    pub scale: [f32; 3],
    pub color: [u8; 4],
    pub draw_dist: f32,
}

/// Resource-owned declarative floating 3D world prompt registered via `RegisterWorldText`.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptWorldText {
    pub id: u32,
    pub resource: String,
    pub pos: [f32; 3],
    pub text: String,
    pub max_dist: f32,
}

/// Queued client-side 3D world interaction / emote / shop appearance mutation emitted by client Lua.
#[derive(Clone, Debug, PartialEq)]
pub enum ClientWorldOp {
    PlayTaskAnim(americasm_proto::facet::PedAnim),
    PlayEmote {
        dict_hash: u32,
        clip_hash: u32,
        flags: u32,
        prop_model: u64,
    },
    StopEmote,
    SubmitShopAppearance(ShopAppearanceRequest),
    /// Draw an owned weapon or handheld item (`0` puts the hands away).
    SelectWeapon {
        item: u32,
    },
    /// Sets the armor the local player's worn armor pieces hold, `0..=100` of their full value
    /// (`SetPlayerArmour`).
    SetArmour {
        value: f32,
    },
    /// A change to the player's Discord Rich Presence (`SetRichPresence` and friends).
    DiscordPresence(DiscordPresenceOp),
    /// A client script's audio stream (`PlayAudioStream` and friends).
    AudioStream { resource: String, op: AudioStreamOp },
}

/// Longest address or file name `PlayAudioStream` takes (bytes).
pub const MAX_AUDIO_SOURCE_BYTES: usize = 1024;
/// Farthest a placed audio stream is heard (metres).
pub const MAX_AUDIO_RANGE: f32 = 500.0;
/// How far a placed audio stream is heard when the script gives no range (metres).
pub const DEFAULT_AUDIO_RANGE: f32 = 30.0;

/// Where a stream's audio comes from: an internet address or a file of the resource.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioStreamSource {
    /// `http://` or `https://`; the client checks the host.
    Url(String),
    /// A file the calling resource ships to clients (`music/song.mp3`).
    File(String),
}

/// Where in the world an audio stream plays. Without a place it plays at the same level in
/// both ears, like the game's own radio inside a car.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AudioPlace {
    None,
    /// A fixed point, heard up to `range` metres.
    Coords { pos: [f32; 3], range: f32 },
    /// A vehicle by network id: heard around it, and fully inside it.
    Vehicle { net_id: u32, range: f32 },
    /// A player's ped.
    Player { id: PlayerId, range: f32 },
}

/// One change to a client script's audio streams. Ids belong to the resource.
#[derive(Clone, Debug, PartialEq)]
pub enum AudioStreamOp {
    Play {
        id: u32,
        source: AudioStreamSource,
        volume: f32,
        fade_in: f32,
        place: AudioPlace,
    },
    Stop { id: u32 },
    Volume { id: u32, volume: f32 },
    Place { id: u32, place: AudioPlace },
    /// The server's own station on the game's radio wheel (`SetCustomRadioStation`): `name` on
    /// the wheel, `url` a live stream every player tunes in to, `picture` a PNG the resource
    /// ships to players, shown on the wheel.
    Station {
        name: String,
        url: String,
        volume: f32,
        picture: Option<String>,
    },
    /// Takes the server's station off the air (`ClearCustomRadioStation`).
    StationOff,
}

/// Longest station name `SetCustomRadioStation` takes (bytes).
pub const MAX_STATION_NAME_BYTES: usize = 48;
/// Name hash of the server's own station on the radio wheel, as `GetPlayerRadioState` reports it.
pub const CUSTOM_RADIO_STATION_HASH: u32 = crate::blips::joaat("americasm_radio_custom");

/// Whether `url` may be streamed: `http://` or `https://` with a public host name or address.
/// Local and private addresses (`localhost`, `127.0.0.1`, `192.168.x.x`, ...) are refused so
/// a server's script cannot reach into the player's own network.
pub fn valid_audio_url(url: &str) -> bool {
    if url.len() > MAX_AUDIO_SOURCE_BYTES || url.chars().any(|c| c.is_control() || c == ' ') {
        return false;
    }
    let lower = url.to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') || authority.is_empty() {
        return false;
    }
    let host = if let Some(v6) = authority.strip_prefix('[') {
        match v6.split_once(']') {
            Some((h, _)) => h,
            None => return false,
        }
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if host.is_empty() || host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") {
        return false;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => {
                !(v4.is_private()
                    || v4.is_loopback()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || v4.is_broadcast()
                    || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64))
            }
            std::net::IpAddr::V6(v6) => {
                let first = v6.segments()[0];
                !(v6.is_loopback()
                    || v6.is_unspecified()
                    || (first & 0xfe00) == 0xfc00
                    || (first & 0xffc0) == 0xfe80
                    || v6.to_ipv4_mapped().is_some())
            }
        };
    }
    // A bare number host (`http://2130706433/`) is an address in disguise.
    !host.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

/// Whether `file` may name an audio file of a resource for `PlayAudioStream`: a relative path
/// with forward slashes, no `..`, at most 200 bytes, ending in `.mp3`, `.m4a`, `.aac`, `.ogg`
/// or `.wav`.
pub fn valid_audio_file(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    !file.is_empty()
        && file.len() <= 200
        && [".mp3", ".m4a", ".aac", ".ogg", ".wav"]
            .iter()
            .any(|e| lower.ends_with(e))
        && !file.starts_with('/')
        && !file.contains('\\')
        && !file.contains(':')
        && !file.split('/').any(|p| p.is_empty() || p == "." || p == "..")
}

/// One Discord Rich Presence change from a client script. The client checks lengths and URLs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiscordPresenceOp {
    /// `SetDiscordAppId`: the Discord application whose name and images the presence shows.
    AppId(String),
    /// `SetRichPresence`: the presence's first line of text.
    Text(String),
    /// `SetDiscordRichPresenceAsset`: the large image's key in the application's art assets.
    LargeImage(String),
    /// `SetDiscordRichPresenceAssetText`: the large image's hover text.
    LargeText(String),
    /// `SetDiscordRichPresenceAssetSmall`: the small image's key.
    SmallImage(String),
    /// `SetDiscordRichPresenceAssetSmallText`: the small image's hover text.
    SmallText(String),
    /// `SetDiscordRichPresenceAction`: button 0 or 1. An empty label removes it.
    Button { index: u8, label: String, url: String },
}

/// Optional metadata supplied to server Lua `SpawnWorldProp(modelHash, x, y, z, heading, opts)`.
#[derive(Clone, Debug, PartialEq)]
pub struct SpawnWorldPropOpts {
    pub frozen: bool,
    pub routing_bucket: u32,
    pub persist: bool,
    pub meta_json: String,
}

impl Default for SpawnWorldPropOpts {
    fn default() -> Self {
        Self {
            frozen: true,
            routing_bucket: 0,
            persist: false,
            meta_json: String::new(),
        }
    }
}

/// Optional metadata supplied to server Lua `SpawnServerPed(modelHash, x, y, z, heading, opts)`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SpawnServerPedOpts {
    pub routing_bucket: u32,
    pub frozen: bool,
    pub invincible: bool,
    pub scenario: String,
    pub meta_json: String,
    /// Starting health (`opts.health`); `None` starts at the full pool.
    pub health: Option<f32>,
    /// Health pool size (`opts.max_health` / `opts.maxHealth`); `None` is 100.
    pub max_health: Option<f32>,
    /// Seconds a dead body stays (`opts.death_seconds` / `opts.deathSeconds`); `None` is 30,
    /// `0` keeps it until the resource deletes it.
    pub death_seconds: Option<u32>,
    /// Set by the host, never by scripts: whether players can hurt this ped. True only when the
    /// owning resource holds the `ped_damage` capability.
    pub damageable: bool,
}

/// Options for server `PlayPlayerSound(src, file, opts)`.
#[derive(Clone, Debug, PartialEq)]
pub struct PlaySoundOpts {
    /// `0.0..=1.0` playback gain.
    pub volume: f32,
    pub looped: bool,
    /// Fade-in length in seconds (`0.0..=30.0`).
    pub fade_in: f32,
}

impl Default for PlaySoundOpts {
    fn default() -> Self {
        Self {
            volume: 1.0,
            looped: false,
            fade_in: 0.0,
        }
    }
}

/// Longest fade-in `PlayPlayerSound` accepts, in seconds.
pub const MAX_SOUND_FADE_IN_SECS: f32 = 30.0;

/// Whether `file` may name a sound inside a resource: a relative `.ogg` or `.wav` path with
/// forward slashes, no `..`, no drive or root, at most 200 bytes. The server also checks that the
/// resource ships the file to clients.
/// A resource's PNG file for the radio wheel: a relative path of its own, `.png`.
pub fn valid_picture_path(file: &str) -> bool {
    file.len() <= 200
        && file.to_ascii_lowercase().ends_with(".png")
        && !file.starts_with('/')
        && !file.contains('\\')
        && !file.contains(':')
        && file
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
        && file.chars().all(|c| !c.is_control())
}

pub fn valid_sound_path(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    !file.is_empty()
        && file.len() <= 200
        && (lower.ends_with(".ogg") || lower.ends_with(".wav"))
        && !file.starts_with('/')
        && !file.contains('\\')
        && !file.contains(':')
        && file
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
        && file.chars().all(|c| !c.is_control())
}

/// Normalizes a control name (e.g. `"[E]"`, `"e"`, `"Tab"`, `"Alt"`) to a canonical uppercase key.
pub fn normalize_control_name(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim()
        .to_ascii_uppercase()
}

/// Queued HUD toast notification or help prompt emitted by `ShowNotification` / `ShowHelpText`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScriptHudNotice {
    pub resource: String,
    pub text: String,
    pub is_help: bool,
    /// `Notify`'s title (empty: none, and always for help prompts).
    pub title: String,
    pub kind: crate::NoticeKind,
    pub duration_ms: u32,
}

impl ScriptHudNotice {
    /// Compare a source line using the same UTF-8 limit as the script host.
    pub fn matches_text(&self, source: &str) -> bool {
        self.text == truncate_utf8(source.trim(), MAX_HUD_TEXT_BYTES)
    }
}

/// Queued resource-based routing bucket mutation emitted by Lua server scripts.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum RoutingBucketOp {
    Player(PlayerId, u32),
    Entity(NetEntityId, u32),
}

/// Server-authoritative entity orphan retention policy (`SetEntityOrphanMode(netId, mode)`).
#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum EntityOrphanMode {
    /// `0` (default): Delete entity when no player is within relevancy / idle TTL.
    #[default]
    DeleteWhenNotRelevant = 0,
    /// `1`: Delete entity immediately when its owning player disconnects.
    DeleteOnOwnerDisconnect = 1,
    /// `2`: Keep entity alive indefinitely (exempt from idle GC and disconnect deletion).
    KeepEntity = 2,
}

impl EntityOrphanMode {
    /// Parses a numeric orphan mode (`0`, `1`, or `2`).
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::DeleteWhenNotRelevant),
            1 => Some(Self::DeleteOnOwnerDisconnect),
            2 => Some(Self::KeepEntity),
            _ => None,
        }
    }

    /// Parses a signed integer orphan mode (`0`, `1`, or `2`).
    pub const fn from_i64(raw: i64) -> Option<Self> {
        match raw {
            0 => Some(Self::DeleteWhenNotRelevant),
            1 => Some(Self::DeleteOnOwnerDisconnect),
            2 => Some(Self::KeepEntity),
            _ => None,
        }
    }

    /// Returns the canonical numeric code (`0`, `1`, or `2`).
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Optional metadata supplied to server Lua `SpawnServerVehicle(modelHash, x, y, z, heading, opts)`.
#[derive(Clone, Debug, PartialEq)]
pub struct SpawnVehicleOpts {
    pub plate: String,
    pub color_primary: i32,
    pub color_secondary: i32,
    pub body_health: f32,
    pub engine_health: f32,
    pub locked: bool,
    pub owner_identity: String,
    pub routing_bucket: u32,
    pub persist: bool,
}

impl Default for SpawnVehicleOpts {
    fn default() -> Self {
        Self {
            plate: String::new(),
            color_primary: 0,
            color_secondary: 0,
            body_health: 1000.0,
            engine_health: 1000.0,
            locked: false,
            owner_identity: String::new(),
            routing_bucket: 0,
            persist: false,
        }
    }
}

/// Appearance fields a server script sets on a player's saved character (`SetPlayerAppearance`).
///
/// `None` keeps the current value. Wardrobe values are slot indices where `0` means none and
/// `n` is the n-th item of that slot for the character's body type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AppearancePatch {
    pub ped_model: Option<u64>,
    pub hair_style: Option<u16>,
    pub hair_color: Option<u8>,
    pub beard_style: Option<u16>,
    pub eyebrows: Option<u8>,
    pub top: Option<u16>,
    pub pants: Option<u16>,
    pub shoes: Option<u16>,
    pub accessories: Option<u16>,
    pub hat: Option<u16>,
    pub glasses: Option<u16>,
    pub undershirt: Option<u16>,
}

impl AppearancePatch {
    /// True when the patch changes nothing.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Queued server-authoritative combat, vehicle, and world-door mutation emitted by server Lua.
#[derive(Clone, Debug, PartialEq)]
pub enum ServerWorldOp {
    RevivePlayer {
        target_id: PlayerId,
        health: f32,
    },
    /// Moves a player to `pos`; `heading` (radians) keeps the current one when `None`.
    TeleportPlayer {
        target_id: PlayerId,
        pos: [f32; 3],
        heading: Option<f32>,
    },
    DropPlayer {
        target_id: PlayerId,
        reason: String,
    },
    BanPlayer {
        target_id: PlayerId,
        reason: String,
    },
    SetPlayerHealth {
        target_id: PlayerId,
        health: f32,
    },
    /// Changes the world clock and weather for every player.
    SetWorldEnv(WorldEnvPatch),
    GivePlayerWeapon {
        target_id: PlayerId,
        weapon_hash: u32,
        ammo: u32,
    },
    RemovePlayerWeapon {
        target_id: PlayerId,
        weapon_hash: u32,
    },
    SpawnServerVehicle {
        resource: String,
        net_id: NetEntityId,
        model_hash: u64,
        pos: [f32; 3],
        heading: f32,
        opts: SpawnVehicleOpts,
    },
    DeleteServerVehicle {
        net_id: NetEntityId,
    },
    /// Server-set car dirt on the game's `0..=15` scale (already clamped).
    SetVehicleDirt {
        net_id: NetEntityId,
        level: f32,
    },
    SetDoorState {
        door_hash: u32,
        locked: bool,
        open_ratio: f32,
    },
    SpawnWorldProp {
        resource: String,
        net_id: NetEntityId,
        model_hash: u64,
        pos: [f32; 3],
        heading: f32,
        opts: SpawnWorldPropOpts,
    },
    DeleteWorldProp {
        net_id: NetEntityId,
    },
    SpawnServerPed {
        resource: String,
        net_id: NetEntityId,
        model_hash: u64,
        pos: [f32; 3],
        heading: f32,
        opts: SpawnServerPedOpts,
    },
    DeleteServerPed {
        net_id: NetEntityId,
    },
    /// `SetPedHealth`: owner-checked by the host. `0` kills, above `0` on a dead ped revives.
    SetServerPedHealth {
        resource: String,
        net_id: NetEntityId,
        health: f32,
    },
    SetServerPedMaxHealth {
        resource: String,
        net_id: NetEntityId,
        max_health: f32,
    },
    SetServerPedInvincible {
        resource: String,
        net_id: NetEntityId,
        invincible: bool,
    },
    /// Game sound volume (`0.0..=1.0`) for one player.
    SetPlayerGameVolume {
        resource: String,
        target_id: PlayerId,
        volume: f32,
    },
    SetPlayerAudioMuted {
        resource: String,
        target_id: PlayerId,
        muted: bool,
    },
    /// Plays `file` from `resource`'s client files for one player under `sound_id`.
    PlayPlayerSound {
        resource: String,
        target_id: PlayerId,
        sound_id: u32,
        file: String,
        opts: PlaySoundOpts,
    },
    StopPlayerSound {
        resource: String,
        target_id: PlayerId,
        sound_id: u32,
    },
    /// Stops every sound `resource` plays for the player.
    StopAllPlayerSounds {
        resource: String,
        target_id: PlayerId,
    },
    SetEntityOrphanMode {
        net_id: NetEntityId,
        mode: EntityOrphanMode,
    },
    SetPlayerAppearance {
        target_id: PlayerId,
        patch: AppearancePatch,
    },
}

/// Default bounded timeout (30 seconds) for `playerConnecting` deferrals so buggy scripts can
/// never softlock client logins.
pub const DEFAULT_DEFERRAL_TIMEOUT_MS: u64 = 30_000;

/// Lifecycle action emitted by a `playerConnecting` deferral handler.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DeferralKind {
    Defer,
    Update(String),
    Done(Option<String>),
}

/// Connection deferral action bound to a server-issued connecting queue token.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeferralAction {
    pub token: u64,
    pub kind: DeferralKind,
}

/// Registered key mapping (`RegisterKeyMapping`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScriptKeyMapping {
    pub resource: String,
    pub command: String,
    pub description: String,
    pub mapper: String,
    pub key: String,
}

/// Coalesced per-tick State Bag write queue with equality deduplication.
///
/// Multiple writes to the same `(target, key)` within a single tick collapse into one wire delta,
/// and writing an identical value to what is already stored emits **zero** network traffic!
#[derive(Default)]
pub struct CoalescedBagQueue {
    pending: BTreeMap<BagTarget, HashMap<String, (BagValue, bool)>>,
    committed_replicated: BTreeMap<BagTarget, HashMap<String, bool>>,
    count: usize,
}

impl CoalescedBagQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the replication flag of a committed entry in `store` so `replicated` flips
    /// (`false -> true` or `true -> false`) with an unchanged value are never deduplicated away.
    pub fn record_committed(
        &mut self,
        target: BagTarget,
        key: &str,
        value: &BagValue,
        replicated: bool,
    ) {
        if matches!(value, BagValue::Null) {
            if let Some(m) = self.committed_replicated.get_mut(&target) {
                m.remove(key);
                if m.is_empty() {
                    self.committed_replicated.remove(&target);
                }
            }
        } else {
            self.committed_replicated
                .entry(target)
                .or_default()
                .insert(key.to_owned(), replicated);
        }
    }

    /// Replaces tracked committed replication flags from a full [`StateBagStore`] snapshot.
    pub fn reset_committed_from(&mut self, store: &StateBagStore) {
        self.committed_replicated.clear();
        for (target, key, _, _, replicated) in store.iter_entries() {
            self.committed_replicated
                .entry(target)
                .or_default()
                .insert(key.to_owned(), replicated);
        }
    }

    #[inline]
    fn committed_matches(
        &self,
        store: &StateBagStore,
        target: BagTarget,
        key: &str,
        value: &BagValue,
        replicated: bool,
    ) -> bool {
        if matches!(value, BagValue::Null) {
            return store.get(target, key).is_none();
        }
        if store.get(target, key) != Some(value) {
            return false;
        }
        self.committed_replicated
            .get(&target)
            .and_then(|m| m.get(key))
            .copied()
            .unwrap_or(true)
            == replicated
    }

    /// Looks up a pending dirty value without allocating a `String` key.
    #[inline]
    pub fn get_pending(&self, target: BagTarget, key: &str) -> Option<&(BagValue, bool)> {
        self.pending.get(&target).and_then(|m| m.get(key))
    }

    /// Enqueues a write if it differs from the currently committed `(value, replicated)` in `store`.
    /// Returns `true` if the write was queued as dirty, `false` if deduplicated as a no-op.
    pub fn enqueue_if_changed(
        &mut self,
        store: &StateBagStore,
        target: BagTarget,
        key: String,
        value: BagValue,
        replicated: bool,
    ) -> bool {
        if let Some(map) = self.pending.get_mut(&target)
            && let Some(existing) = map.get_mut(key.as_str())
        {
            if existing.0 == value && existing.1 == replicated {
                return false;
            }
            *existing = (value, replicated);
            return true;
        }
        if self.committed_matches(store, target, &key, &value, replicated) {
            return false;
        }
        self.pending
            .entry(target)
            .or_default()
            .insert(key, (value, replicated));
        self.count += 1;
        true
    }

    /// Zero-allocation-on-noop variant accepting borrowed `&str` and `&BagValue`.
    pub fn enqueue_str_if_changed(
        &mut self,
        store: &StateBagStore,
        target: BagTarget,
        key: &str,
        value: &BagValue,
        replicated: bool,
    ) -> bool {
        if let Some(map) = self.pending.get_mut(&target)
            && let Some(existing) = map.get_mut(key)
        {
            if existing.0 == *value && existing.1 == replicated {
                return false;
            }
            existing.0 = value.clone();
            existing.1 = replicated;
            return true;
        }
        if self.committed_matches(store, target, key, value, replicated) {
            return false;
        }
        self.pending
            .entry(target)
            .or_default()
            .insert(key.to_owned(), (value.clone(), replicated));
        self.count += 1;
        true
    }

    /// Drains all coalesced dirty State Bag writes ready for end-of-tick flush.
    pub fn drain(&mut self) -> Vec<(BagTarget, String, BagValue, bool)> {
        if self.count == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(self.count);
        for (&target, map) in &mut self.pending {
            for (k, (v, r)) in map.drain() {
                out.push((target, k, v, r));
            }
        }
        self.count = 0;
        out
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
}

struct HostState {
    outbound_events: Vec<OutboundEvent>,
    commands: BTreeMap<String, ScriptCommand>,
    key_mappings: Vec<ScriptKeyMapping>,
    state_bags: StateBagStore,
    state_bags_synced_from_store: bool,
    /// `(source, copy)` mutation epochs right after the last full copy in
    /// [`InMemoryHostApi::sync_state_bags_from`]: while both still match, the copy is current.
    synced_bag_epochs: Option<(u64, u64)>,
    dirty_bags: CoalescedBagQueue,
    /// `SetPlayerStatePrivate` calls since the last drain, the last one per key.
    private_state_keys: BTreeMap<(PlayerId, String), bool>,
    player_flag_owners: BTreeMap<&'static str, BTreeMap<PlayerId, String>>,
    disposed_flag_writers: BTreeSet<String>,
    players: BTreeMap<PlayerId, [f32; 3]>,
    player_identifiers: BTreeMap<PlayerId, String>,
    player_federated_identities: BTreeMap<PlayerId, Vec<String>>,
    player_headings: BTreeMap<PlayerId, f32>,
    player_healths: BTreeMap<PlayerId, f32>,
    player_in_vehicle: BTreeMap<PlayerId, bool>,
    player_buckets: BTreeMap<PlayerId, u32>,
    routing_bucket_ops: Vec<RoutingBucketOp>,
    world_ops: Vec<ServerWorldOp>,
    next_entity_id: u32,
    deferral_actions: Vec<DeferralAction>,
    local_player: Option<LocalPlayerSnapshot>,
    world_env: Option<WorldEnvView>,
    dui_ops: Vec<(String, DuiOp)>,
    blips: BTreeMap<u32, ScriptBlip>,
    next_blip_id: u32,
    world_markers: BTreeMap<u32, ScriptWorldMarker>,
    next_marker_id: u32,
    world_texts: BTreeMap<u32, ScriptWorldText>,
    next_world_text_id: u32,
    client_world_ops: Vec<ClientWorldOp>,
    pressed_controls: BTreeSet<String>,
    control_input_suppressed: bool,
    hud_notices: Vec<ScriptHudNotice>,
    settings_tab_ops: Vec<(String, crate::settings_tabs::TabOp)>,
    shop_zones: Vec<ShopZone>,
    shop_zones_version: u64,
    db_bridge: Option<Arc<dyn DbBridge>>,
    http_bridge: Option<Arc<dyn HttpBridge>>,
    net_event_limiter: Arc<crate::NetEventLimiter>,
    economy_bridge: Option<Arc<dyn EconomyBridge>>,
    persistent_task_bridge: Option<Arc<dyn PersistentTaskBridge>>,
    kvp_bridge: Arc<dyn KvpBridge>,
    kvp_find_handles: KvpFindHandleTable,
    convars: ConVarStore,
    logs: Vec<(String, String)>,
    ownership: ResourceOwnershipRegistry,
    ace: Arc<Mutex<AceEngine>>,
    resource_capabilities: HashMap<String, (u32, CapabilitiesManifest)>,
    capability_policy: CapabilityPolicy,
    server_callbacks: BTreeMap<String, String>,
    nui_callbacks: BTreeMap<String, String>,
    nui_messages: Vec<NuiOutboundMessage>,
    loading_screen_ops: Vec<(String, LoadingScreenOp)>,
    nui_focus_updates: Vec<NuiFocusUpdate>,
    nui_keep_input_updates: Vec<NuiFocusKeepInputUpdate>,
    nui_zindex_updates: Vec<(String, u32)>,
    state_bag_watchers: BTreeMap<u64, String>,
    current_resource_name: Option<String>,
    active_origin_player: Option<PlayerId>,
    instance_env_ops: crate::instance_world_api::InstanceEnvOpQueue,
    instance_var_ops: crate::instance_world_api::InstanceVarOpQueue,
    instance_vars: BTreeMap<(u32, String), BagValue>,
    presentation_bridge: Arc<crate::presentation_api::QueuedPresentationBridge>,
    player_block_query: Option<Arc<dyn crate::player_blocks_api::PlayerBlockQueryBridge>>,
}

/// Thread-safe, pure-Rust [`ScriptHostApi`] implementation used by `americasm-server`,
/// `americasm-client-asi`, `americasm-cli`, and standalone unit tests.
pub struct InMemoryHostApi {
    inner: Mutex<HostState>,
}

impl Default for InMemoryHostApi {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryHostApi {
    /// Queues a server world op, refusing once 512 are pending this tick.
    fn push_world_op(&self, op: ServerWorldOp) -> Result<bool, ScriptError> {
        let mut st = self.inner.lock().expect("host lock");
        if st.world_ops.len() >= 512 {
            return Ok(false);
        }
        st.world_ops.push(op);
        Ok(true)
    }

    /// Queues `op` only when `resource` spawned `net_id` (`SpawnServerPed`) and still owns it.
    fn push_owned_ped_op(
        &self,
        resource: &str,
        net_id: NetEntityId,
        op: ServerWorldOp,
    ) -> Result<bool, ScriptError> {
        let mut st = self.inner.lock().expect("host lock");
        let owns = st
            .ownership
            .handles_for(resource)
            .iter()
            .any(|(_, k)| matches!(k, OwnedKind::ServerPed(id) if *id == net_id));
        if !owns || st.world_ops.len() >= 512 {
            return Ok(false);
        }
        st.world_ops.push(op);
        Ok(true)
    }

    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HostState {
                outbound_events: Vec::new(),
                commands: BTreeMap::new(),
                key_mappings: Vec::new(),
                state_bags: StateBagStore::new(),
                state_bags_synced_from_store: false,
                synced_bag_epochs: None,
                dirty_bags: CoalescedBagQueue::new(),
                private_state_keys: BTreeMap::new(),
                player_flag_owners: BTreeMap::new(),
                disposed_flag_writers: BTreeSet::new(),
                players: BTreeMap::new(),
                player_identifiers: BTreeMap::new(),
                player_federated_identities: BTreeMap::new(),
                player_headings: BTreeMap::new(),
                player_healths: BTreeMap::new(),
                player_in_vehicle: BTreeMap::new(),
                player_buckets: BTreeMap::new(),
                routing_bucket_ops: Vec::new(),
                world_ops: Vec::new(),
                next_entity_id: 1,
                deferral_actions: Vec::new(),
                local_player: None,
                world_env: None,
                dui_ops: Vec::new(),
                blips: BTreeMap::new(),
                next_blip_id: 1,
                world_markers: BTreeMap::new(),
                next_marker_id: 1,
                world_texts: BTreeMap::new(),
                next_world_text_id: 1,
                client_world_ops: Vec::new(),
                pressed_controls: BTreeSet::new(),
                control_input_suppressed: false,
                hud_notices: Vec::new(),
                settings_tab_ops: Vec::new(),
                shop_zones: Vec::new(),
                shop_zones_version: 1,
                db_bridge: None,
                http_bridge: None,
                net_event_limiter: Arc::default(),
                economy_bridge: None,
                persistent_task_bridge: None,
                kvp_bridge: Arc::new(InMemoryKvpStore::default()),
                kvp_find_handles: KvpFindHandleTable::new(),
                convars: ConVarStore::new(),
                logs: Vec::new(),
                ownership: ResourceOwnershipRegistry::new(),
                ace: Arc::new(Mutex::new(AceEngine::new())),
                resource_capabilities: HashMap::new(),
                capability_policy: CapabilityPolicy::default(),
                server_callbacks: BTreeMap::new(),
                nui_callbacks: BTreeMap::new(),
                nui_messages: Vec::new(),
                loading_screen_ops: Vec::new(),
                nui_focus_updates: Vec::new(),
                nui_keep_input_updates: Vec::new(),
                nui_zindex_updates: Vec::new(),
                state_bag_watchers: BTreeMap::new(),
                current_resource_name: None,
                active_origin_player: None,
                instance_env_ops: crate::instance_world_api::InstanceEnvOpQueue::new(),
                instance_var_ops: crate::instance_world_api::InstanceVarOpQueue::new(),
                instance_vars: BTreeMap::new(),
                presentation_bridge: Arc::new(
                    crate::presentation_api::QueuedPresentationBridge::new(),
                ),
                player_block_query: None,
            }),
        }
    }

    /// Returns the shared [`AceEngine`] handle for direct server/CLI configuration and persistence.
    pub fn ace(&self) -> Arc<Mutex<AceEngine>> {
        self.inner.lock().expect("host lock").ace.clone()
    }

    /// Replaces the shared [`AceEngine`] instance.
    pub fn set_ace_engine(&self, ace: Arc<Mutex<AceEngine>>) {
        self.inner.lock().expect("host lock").ace = ace;
    }

    /// Sets the server-level [`CapabilityPolicy`] (Http/AceMutate allowlists apply to every
    /// `api_version`; declarations are required only for `api_version >= 2`).
    pub fn set_capability_policy(&self, policy: CapabilityPolicy) {
        self.inner.lock().expect("host lock").capability_policy = policy;
    }

    /// Registers a resource's manifest API version and declared [`CapabilitiesManifest`].
    pub fn register_resource_capabilities(
        &self,
        resource: &str,
        api_version: u32,
        caps: CapabilitiesManifest,
    ) {
        self.inner
            .lock()
            .expect("host lock")
            .resource_capabilities
            .insert(resource.to_owned(), (api_version, caps));
    }

    /// Registers an arbitrary resource-owned handle in [`ResourceOwnershipRegistry`].
    pub fn register_owned_handle(&self, resource: &str, kind: OwnedKind) -> OwnedHandle {
        self.inner
            .lock()
            .expect("host lock")
            .ownership
            .register(resource, kind)
    }

    /// Acquires the exclusive NUI focus lease for `resource`.
    pub fn acquire_nui_focus(&self, resource: &str) -> OwnedHandle {
        self.inner
            .lock()
            .expect("host lock")
            .ownership
            .acquire_nui_focus(resource)
    }

    /// Explicitly releases the NUI focus lease if currently held by `resource`.
    pub fn release_nui_focus(&self, resource: &str) -> bool {
        self.inner
            .lock()
            .expect("host lock")
            .ownership
            .release_nui_focus(resource)
    }

    /// Returns the resource currently holding the NUI focus lease, if any.
    pub fn nui_focus_owner(&self) -> Option<String> {
        self.inner
            .lock()
            .expect("host lock")
            .ownership
            .nui_focus_owner()
            .map(str::to_owned)
    }

    /// Returns active owned handle count for `resource`.
    pub fn owned_handle_count(&self, resource: &str) -> usize {
        self.inner
            .lock()
            .expect("host lock")
            .ownership
            .count_for(resource)
    }

    /// Returns total active owned handles across all resources.
    pub fn total_owned_handles(&self) -> usize {
        self.inner
            .lock()
            .expect("host lock")
            .ownership
            .total_handles()
    }

    /// Returns active server callbacks `(callback_name -> owner_resource)`.
    pub fn registered_server_callbacks(&self) -> BTreeMap<String, String> {
        self.inner
            .lock()
            .expect("host lock")
            .server_callbacks
            .clone()
    }

    /// Returns active client NUI callbacks `(callback_name -> owner_resource)`.
    pub fn registered_nui_callbacks(&self) -> BTreeMap<String, String> {
        self.inner.lock().expect("host lock").nui_callbacks.clone()
    }

    /// Drains queued outbound `SendNUIMessage` payloads emitted by client Lua scripts.
    /// Loading screen requests from client scripts, oldest first: `(resource, op)`.
    pub fn drain_loading_screen_ops(&self) -> Vec<(String, LoadingScreenOp)> {
        std::mem::take(&mut self.inner.lock().expect("host lock").loading_screen_ops)
    }

    pub fn drain_nui_messages(&self) -> Vec<NuiOutboundMessage> {
        std::mem::take(&mut self.inner.lock().expect("host lock").nui_messages)
    }

    /// Drains queued `SetNuiFocus` transitions emitted by client Lua scripts or resource teardown.
    pub fn drain_nui_focus_updates(&self) -> Vec<NuiFocusUpdate> {
        std::mem::take(&mut self.inner.lock().expect("host lock").nui_focus_updates)
    }

    /// Drains queued `SetNuiFocusKeepInput` transitions emitted by client Lua scripts.
    pub fn drain_nui_keep_input_updates(&self) -> Vec<NuiFocusKeepInputUpdate> {
        std::mem::take(&mut self.inner.lock().expect("host lock").nui_keep_input_updates)
    }

    /// Drains queued `SetNuiZindex` changes (resource, z-index) from client Lua scripts.
    pub fn drain_nui_zindex_updates(&self) -> Vec<(String, u32)> {
        std::mem::take(&mut self.inner.lock().expect("host lock").nui_zindex_updates)
    }

    /// Sets the host-level current resource context name (for non-VM direct host calls).
    pub fn set_current_resource_name(&self, name: Option<String>) {
        self.inner.lock().expect("host lock").current_resource_name = name;
    }

    /// Attaches (or clears) a host SQLite [`DbBridge`] exposed to server-side Lua scripts.
    pub fn set_db_bridge(&self, bridge: Option<Arc<dyn DbBridge>>) {
        self.inner.lock().expect("host lock").db_bridge = bridge;
    }

    /// Attaches (or clears) an SSRF-safe outbound [`HttpBridge`] for server-side `PerformHttpRequest`.
    pub fn set_http_bridge(&self, bridge: Option<Arc<dyn HttpBridge>>) {
        self.inner.lock().expect("host lock").http_bridge = bridge;
    }

    /// Attaches (or clears) a server-authoritative [`EconomyBridge`] for server-side Lua economy natives.
    pub fn set_economy_bridge(&self, bridge: Option<Arc<dyn EconomyBridge>>) {
        self.inner.lock().expect("host lock").economy_bridge = bridge;
    }

    /// Attaches (or clears) a restart-safe [`PersistentTaskBridge`] for server-side F13 tasks.
    pub fn set_persistent_task_bridge(&self, bridge: Option<Arc<dyn PersistentTaskBridge>>) {
        self.inner
            .lock()
            .expect("host lock")
            .persistent_task_bridge = bridge;
    }

    /// Sets the active originating player for synchronous chat attribution (`M2-F06-01`),
    /// returning the previous value so callers can restore nested contexts cleanly.
    pub fn set_active_origin_player(&self, origin: Option<PlayerId>) -> Option<PlayerId> {
        let mut inner = self.inner.lock().expect("host lock");
        std::mem::replace(&mut inner.active_origin_player, origin)
    }

    /// Drains queued F09 instance environment mutations emitted by scripts during the tick.
    pub fn drain_instance_env_ops(&self) -> Vec<crate::instance_world_api::QueuedInstanceEnvOp> {
        let mut out = Vec::new();
        self.inner
            .lock()
            .expect("host lock")
            .instance_env_ops
            .drain_into(&mut out);
        out
    }

    /// Drains queued F10 instance variable mutations emitted by scripts during the tick.
    pub fn drain_instance_var_ops(&self) -> Vec<crate::instance_world_api::QueuedInstanceVarOp> {
        let mut out = Vec::new();
        self.inner
            .lock()
            .expect("host lock")
            .instance_var_ops
            .drain_into(&mut out);
        out
    }

    /// Updates the read-through F10 instance variable cache visible to `GetInstanceVar`.
    pub fn sync_instance_var(&self, bucket: u32, key: &str, value: Option<BagValue>) {
        let mut inner = self.inner.lock().expect("host lock");
        match value {
            Some(v) if !matches!(v, BagValue::Null) => {
                inner.instance_vars.insert((bucket, key.to_owned()), v);
            }
            _ => {
                inner.instance_vars.remove(&(bucket, key.to_owned()));
            }
        }
    }

    /// Clears all cached F10 instance variables for `bucket`.
    pub fn clear_instance_vars_bucket(&self, bucket: u32) {
        self.inner
            .lock()
            .expect("host lock")
            .instance_vars
            .retain(|(b, _), _| *b != bucket);
    }

    /// Drains queued F11 presentation script operations for `PresentationScheduler`.
    pub fn drain_presentation_ops(&self) -> Vec<crate::presentation_api::PresentationScriptOp> {
        let bridge = self
            .inner
            .lock()
            .expect("host lock")
            .presentation_bridge
            .clone();
        bridge.drain_ops()
    }

    /// Attaches (or clears) a read-only F06 [`PlayerBlockQueryBridge`].
    pub fn set_player_block_query(
        &self,
        bridge: Option<Arc<dyn crate::player_blocks_api::PlayerBlockQueryBridge>>,
    ) {
        self.inner.lock().expect("host lock").player_block_query = bridge;
    }

    /// Attaches a persistent per-resource [`KvpBridge`] (or resets to [`InMemoryKvpStore`] when `None`).
    pub fn set_kvp_bridge(&self, bridge: Option<Arc<dyn KvpBridge>>) {
        self.inner.lock().expect("host lock").kvp_bridge =
            bridge.unwrap_or_else(|| Arc::new(InMemoryKvpStore::default()));
    }

    /// Sets a ConVar directly on the host store with an explicit [`ConVarScope`].
    pub fn set_convar_scoped_value(
        &self,
        name: &str,
        value: &str,
        scope: ConVarScope,
    ) -> Result<(), ScriptError> {
        self.inner
            .lock()
            .expect("host lock")
            .convars
            .set_scoped(name, value, scope)
    }

    /// Sets a ConVar directly on the host store (useful for server config & tests).
    pub fn set_convar_value(
        &self,
        name: &str,
        value: &str,
        replicated: bool,
    ) -> Result<(), ScriptError> {
        self.inner
            .lock()
            .expect("host lock")
            .convars
            .set(name, value, replicated)
    }

    /// Reads a ConVar value directly from the host store.
    pub fn get_convar_value(&self, name: &str) -> Option<String> {
        self.inner
            .lock()
            .expect("host lock")
            .convars
            .get(name)
            .map(str::to_owned)
    }

    /// Returns all replicated `(name, value)` ConVars from the host store.
    pub fn replicated_convars(&self) -> Vec<(String, String)> {
        self.inner
            .lock()
            .expect("host lock")
            .convars
            .replicated_snapshot()
    }

    /// Returns all `(name, value, scope)` ConVars from the host store.
    pub fn scoped_convars(&self) -> Vec<(String, String, ConVarScope)> {
        self.inner
            .lock()
            .expect("host lock")
            .convars
            .snapshot_scoped()
    }

    /// Drains queued `playerConnecting` deferral actions emitted during the last event/tick.
    pub fn drain_deferral_actions(&self) -> Vec<DeferralAction> {
        std::mem::take(&mut self.inner.lock().expect("host lock").deferral_actions)
    }

    pub fn set_player_snapshot(&self, players: BTreeMap<PlayerId, [f32; 3]>) {
        self.inner.lock().expect("host lock").players = players;
    }

    /// Replaces the world clock and weather server scripts read (`GetWorldTime`, `GetWorldWeather`).
    pub fn set_world_env_snapshot(&self, env: WorldEnvView) {
        self.inner.lock().expect("host lock").world_env = Some(env);
    }

    /// Clears the world clock and weather snapshot on disconnect or when the server does not
    /// control time/weather so stale values never leak across server switches (P2-2 / #103).
    pub fn clear_world_env_snapshot(&self) {
        self.inner.lock().expect("host lock").world_env = None;
    }

    /// Takes the DUI changes client scripts made since the last call, with their resource.
    pub fn drain_dui_ops(&self) -> Vec<(String, DuiOp)> {
        std::mem::take(&mut self.inner.lock().expect("host lock").dui_ops)
    }

    /// Replaces the connected `PlayerId -> cta:<hex>` identity map exposed to server Lua `GetPlayerIdentifier`.
    pub fn set_player_identifiers(&self, ids: BTreeMap<PlayerId, String>) {
        self.inner.lock().expect("host lock").player_identifiers = ids;
    }

    /// Binds a single connected player's cryptographic `cta:<hex>` identity.
    pub fn set_player_identifier(&self, player_id: PlayerId, cta_id: String) {
        self.inner
            .lock()
            .expect("host lock")
            .player_identifiers
            .insert(player_id, cta_id);
    }

    /// Replaces the connected `PlayerId -> Vec<federated_token>` map exposed to server Lua `GetPlayerIdentifiers`.
    pub fn set_player_federated_identities(&self, federated: BTreeMap<PlayerId, Vec<String>>) {
        self.inner
            .lock()
            .expect("host lock")
            .player_federated_identities = federated;
    }

    /// Returns all verified identifiers for `player_id`: primary `cta:<hex>` plus any federated tokens.
    pub fn player_identifiers_for(&self, player_id: PlayerId) -> Vec<String> {
        let st = self.inner.lock().expect("host lock");
        let mut out = Vec::new();
        if let Some(cta) = st.player_identifiers.get(&player_id)
            && !cta.is_empty()
        {
            out.push(cta.clone());
        }
        if let Some(extra) = st.player_federated_identities.get(&player_id) {
            for tok in extra {
                if !tok.is_empty() && !out.contains(tok) {
                    out.push(tok.clone());
                }
            }
        }
        out
    }

    pub fn set_player_routing_buckets(&self, buckets: BTreeMap<PlayerId, u32>) {
        self.inner.lock().expect("host lock").player_buckets = buckets;
    }

    pub fn drain_routing_bucket_ops(&self) -> Vec<RoutingBucketOp> {
        std::mem::take(&mut self.inner.lock().expect("host lock").routing_bucket_ops)
    }

    /// Synchronizes the monotonic next vehicle/entity ID hint from the authoritative server.
    pub fn set_next_entity_id_hint(&self, next_id: u32) {
        let mut st = self.inner.lock().expect("host lock");
        st.next_entity_id = st.next_entity_id.max(next_id.max(1));
    }

    /// Drains queued server-authoritative combat, vehicle, and world-door ops emitted by Lua.
    pub fn drain_world_ops(&self) -> Vec<ServerWorldOp> {
        std::mem::take(&mut self.inner.lock().expect("host lock").world_ops)
    }

    /// Updates optional per-player heading, health, and vehicle occupancy telemetry.
    pub fn set_player_telemetry(
        &self,
        player_id: PlayerId,
        heading: f32,
        health: f32,
        in_vehicle: bool,
    ) {
        let mut st = self.inner.lock().expect("host lock");
        if heading.is_finite() {
            st.player_headings.insert(player_id, heading);
        }
        if health.is_finite() {
            st.player_healths.insert(player_id, health);
        }
        st.player_in_vehicle.insert(player_id, in_vehicle);
    }

    /// Updates the local client player telemetry snapshot used by 0-arg client Lua natives.
    pub fn set_local_player_snapshot(&self, snapshot: LocalPlayerSnapshot) {
        let mut st = self.inner.lock().expect("host lock");
        if snapshot.player_id.is_valid() {
            st.players.insert(snapshot.player_id, snapshot.pos);
            st.player_headings
                .insert(snapshot.player_id, snapshot.heading);
            st.player_healths
                .insert(snapshot.player_id, snapshot.health);
            st.player_in_vehicle
                .insert(snapshot.player_id, snapshot.in_vehicle);
        }
        st.local_player = Some(snapshot);
    }

    pub fn blips(&self) -> Vec<ScriptBlip> {
        self.inner
            .lock()
            .expect("host lock")
            .blips
            .values()
            .cloned()
            .collect()
    }

    /// Returns all active resource-owned 3D ground markers registered via `RegisterWorldMarker`.
    pub fn world_markers(&self) -> Vec<ScriptWorldMarker> {
        self.inner
            .lock()
            .expect("host lock")
            .world_markers
            .values()
            .cloned()
            .collect()
    }

    /// Returns all active resource-owned floating 3D world prompts registered via `RegisterWorldText`.
    pub fn world_texts(&self) -> Vec<ScriptWorldText> {
        self.inner
            .lock()
            .expect("host lock")
            .world_texts
            .values()
            .cloned()
            .collect()
    }

    /// Drains queued client-side world operations (`PlayEmote`, `StopEmote`, `SubmitShopAppearance`).
    pub fn drain_client_world_ops(&self) -> Vec<ClientWorldOp> {
        std::mem::take(&mut self.inner.lock().expect("host lock").client_world_ops)
    }

    /// Updates the current tick's edge-triggered pressed gameplay controls and focus suppression flag.
    pub fn set_control_input_state(&self, pressed: BTreeSet<String>, suppressed: bool) {
        let mut st = self.inner.lock().expect("host lock");
        st.pressed_controls = pressed
            .into_iter()
            .map(|k| normalize_control_name(&k))
            .filter(|k| !k.is_empty())
            .collect();
        st.control_input_suppressed = suppressed;
    }

    pub fn drain_hud_notices(&self) -> Vec<ScriptHudNotice> {
        std::mem::take(&mut self.inner.lock().expect("host lock").hud_notices)
    }

    /// The settings tab changes client resources queued, as (resource, change), in order.
    pub fn drain_settings_tab_ops(&self) -> Vec<(String, crate::settings_tabs::TabOp)> {
        std::mem::take(&mut self.inner.lock().expect("host lock").settings_tab_ops)
    }

    pub fn set_shop_zones(&self, zones: Vec<ShopZone>) {
        let mut st = self.inner.lock().expect("host lock");
        if st.shop_zones != zones {
            st.shop_zones = zones;
            st.shop_zones_version = st.shop_zones_version.wrapping_add(1).max(1);
        }
    }

    pub fn sync_state_bags_from(&self, store: &StateBagStore) {
        let mut st = self.inner.lock().expect("host lock");
        let HostState {
            state_bags,
            state_bags_synced_from_store,
            synced_bag_epochs,
            dirty_bags,
            ..
        } = &mut *st;
        // Runs every server tick and every client script tick. The copy only changes through
        // `StateBagStore` methods, so matching epochs on both sides mean the rebuild below
        // would produce the same store and the same committed flags.
        let source_epoch = store.mutation_epoch();
        let current = *state_bags_synced_from_store
            && *synced_bag_epochs == Some((source_epoch, state_bags.mutation_epoch()));
        if !current {
            state_bags.clear();
            for delta in store.all_entries_snapshot() {
                state_bags.apply_remote(&delta);
            }
            *state_bags_synced_from_store = true;
            dirty_bags.reset_committed_from(state_bags);
            *synced_bag_epochs = Some((source_epoch, state_bags.mutation_epoch()));
        }
        // Authoritative revives and disconnects need not go through a script.
        for (&key, owners) in &mut st.player_flag_owners {
            owners.retain(|pid, _| {
                matches!(
                    store.get(BagTarget::Player(*pid), key),
                    Some(BagValue::Bool(true))
                )
            });
        }
    }

    pub fn drain_outbound_events(&self) -> Vec<OutboundEvent> {
        std::mem::take(&mut self.inner.lock().expect("host lock").outbound_events)
    }

    /// Track which resource currently holds a temporary player flag. The last writer
    /// takes responsibility even when the value is unchanged on the wire.
    pub fn watch_player_flags(&self, keys: &[&'static str]) {
        let mut st = self.inner.lock().expect("host lock");
        for key in keys {
            st.player_flag_owners.entry(key).or_default();
        }
    }

    /// Call after draining writes. Quarantine can dispose the VM before its last
    /// queued writes arrive, so decide which flags it left set only at this point.
    pub fn drain_abandoned_player_flags(&self) -> Vec<(PlayerId, &'static str)> {
        let mut st = self.inner.lock().expect("host lock");
        if st.disposed_flag_writers.is_empty() {
            return Vec::new();
        }
        let disposed = std::mem::take(&mut st.disposed_flag_writers);
        let mut abandoned = Vec::new();
        for (&key, owners) in &mut st.player_flag_owners {
            owners.retain(|pid, owner| {
                if disposed.contains(owner) {
                    abandoned.push((*pid, key));
                    false
                } else {
                    true
                }
            });
        }
        abandoned
    }

    pub fn drain_dirty_state_bags(&self) -> Vec<(BagTarget, String, BagValue, bool)> {
        self.inner.lock().expect("host lock").dirty_bags.drain()
    }

    /// `(player, key, private)` from `SetPlayerStatePrivate`. Drain and apply it together with
    /// [`Self::drain_dirty_state_bags`]: a value written in the same tick relies on it.
    pub fn drain_private_state_keys(&self) -> Vec<(PlayerId, String, bool)> {
        std::mem::take(&mut self.inner.lock().expect("host lock").private_state_keys)
            .into_iter()
            .map(|((player_id, key), private)| (player_id, key, private))
            .collect()
    }

    pub fn commands(&self) -> Vec<ScriptCommand> {
        self.inner
            .lock()
            .expect("host lock")
            .commands
            .values()
            .cloned()
            .collect()
    }

    pub fn key_mappings(&self) -> Vec<ScriptKeyMapping> {
        self.inner.lock().expect("host lock").key_mappings.clone()
    }

    pub fn drain_logs(&self) -> Vec<(String, String)> {
        std::mem::take(&mut self.inner.lock().expect("host lock").logs)
    }

    /// Deterministically disposes every registration, handle, focus lease, and ephemeral ACE rule
    /// owned by `resource`.
    pub fn clear_resource_registrations(&self, resource: &str) {
        let _ = ScriptHostApi::dispose_resource(self, resource);
    }
}

impl ScriptHostApi for InMemoryHostApi {
    fn trigger_server_event(
        &self,
        resource: &str,
        name: &str,
        args: Vec<ScriptValue>,
    ) -> Result<(), ScriptError> {
        let _ = validate_script_args(&args)?;
        self.inner
            .lock()
            .expect("host lock")
            .outbound_events
            .push(OutboundEvent::Server {
                resource: resource.to_owned(),
                name: name.to_owned(),
                args,
            });
        Ok(())
    }

    fn trigger_client_event(
        &self,
        resource: &str,
        name: &str,
        target: EventTarget,
        mut args: Vec<ScriptValue>,
    ) -> Result<(), ScriptError> {
        let mut inner = self.inner.lock().expect("host lock");
        crate::player_blocks_api::ensure_chat_message_sender_arg(
            name,
            &mut args,
            inner.active_origin_player,
        );
        let _ = validate_script_args(&args)?;
        inner.outbound_events.push(OutboundEvent::Client {
            resource: resource.to_owned(),
            name: name.to_owned(),
            target,
            args,
        });
        Ok(())
    }

    fn trigger_local_event(
        &self,
        resource: &str,
        name: &str,
        args: Vec<ScriptValue>,
    ) -> Result<(), ScriptError> {
        let _ = validate_script_args(&args)?;
        self.inner
            .lock()
            .expect("host lock")
            .outbound_events
            .push(OutboundEvent::Local {
                resource: resource.to_owned(),
                name: name.to_owned(),
                args,
            });
        Ok(())
    }

    fn register_command(
        &self,
        resource: &str,
        name: &str,
        restricted: bool,
    ) -> Result<(), ScriptError> {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.len() > 64 {
            return Err(ScriptError::InvalidPayload(format!(
                "invalid command name '{name}'"
            )));
        }
        let cmd_lc = trimmed.to_ascii_lowercase();
        let mut st = self.inner.lock().expect("host lock");
        st.commands.insert(
            cmd_lc.clone(),
            ScriptCommand {
                resource: resource.to_owned(),
                name: trimmed.to_owned(),
                restricted,
            },
        );
        let _ = st.ownership.remove_matching(
            resource,
            |k| matches!(k, OwnedKind::Command(c) if *c == cmd_lc),
        );
        st.ownership.register(resource, OwnedKind::Command(cmd_lc));
        Ok(())
    }

    fn register_key_mapping(
        &self,
        resource: &str,
        command: &str,
        description: &str,
        mapper: &str,
        key: &str,
    ) -> Result<(), ScriptError> {
        let mut st = self.inner.lock().expect("host lock");
        st.key_mappings.push(ScriptKeyMapping {
            resource: resource.to_owned(),
            command: command.to_owned(),
            description: description.to_owned(),
            mapper: mapper.to_owned(),
            key: key.to_owned(),
        });
        st.ownership.register(
            resource,
            OwnedKind::KeyMapping {
                command: command.to_owned(),
                key: key.to_owned(),
            },
        );
        Ok(())
    }

    fn get_state_bag(&self, target: BagTarget, key: &str) -> Option<BagValue> {
        let st = self.inner.lock().expect("host lock");
        if let Some((pending_val, _)) = st.dirty_bags.get_pending(target, key) {
            return if matches!(pending_val, BagValue::Null) {
                None
            } else {
                Some(pending_val.clone())
            };
        }
        st.state_bags.get(target, key).cloned()
    }

    fn set_state_bag(
        &self,
        resource: &str,
        target: BagTarget,
        key: &str,
        value: BagValue,
        replicated: bool,
    ) -> Result<(), ScriptError> {
        let mut st = self.inner.lock().expect("host lock");
        if let BagTarget::Player(pid) = target
            && let Some(owners) = st.player_flag_owners.get_mut(key)
        {
            if matches!(value, BagValue::Bool(true)) {
                owners.insert(pid, resource.to_owned());
            } else {
                owners.remove(&pid);
            }
        }
        let HostState {
            state_bags,
            dirty_bags,
            ..
        } = &mut *st;
        if dirty_bags.enqueue_str_if_changed(state_bags, target, key, &value, replicated) {
            dirty_bags.record_committed(target, key, &value, replicated);
            state_bags.apply_authoritative(target, key, value, replicated);
        }
        Ok(())
    }

    fn set_player_state_private(
        &self,
        _resource: &str,
        player_id: PlayerId,
        key: &str,
        private: bool,
    ) -> Result<(), ScriptError> {
        self.inner
            .lock()
            .expect("host lock")
            .private_state_keys
            .insert((player_id, key.to_owned()), private);
        Ok(())
    }

    fn player_count(&self) -> usize {
        self.inner.lock().expect("host lock").players.len()
    }

    fn player_pos(&self, player_id: PlayerId) -> Option<[f32; 3]> {
        self.inner
            .lock()
            .expect("host lock")
            .players
            .get(&player_id)
            .copied()
    }

    fn local_player_snapshot(&self) -> Option<LocalPlayerSnapshot> {
        self.inner.lock().expect("host lock").local_player.clone()
    }

    fn world_env(&self) -> Option<WorldEnvView> {
        self.inner.lock().expect("host lock").world_env.clone()
    }

    fn set_world_env(&self, _resource: &str, patch: WorldEnvPatch) -> Result<bool, ScriptError> {
        if patch == WorldEnvPatch::default() {
            return Ok(false);
        }
        let mut st = self.inner.lock().expect("host lock");
        if st.world_ops.len() < 512 {
            st.world_ops.push(ServerWorldOp::SetWorldEnv(patch));
            return Ok(true);
        }
        Ok(false)
    }

    fn dui_op(&self, resource: &str, op: DuiOp) {
        let mut st = self.inner.lock().expect("host lock");
        if st.dui_ops.len() < 4096 {
            st.dui_ops.push((resource.to_owned(), op));
        }
    }

    fn player_heading(&self, player_id: PlayerId) -> Option<f32> {
        self.inner
            .lock()
            .expect("host lock")
            .player_headings
            .get(&player_id)
            .copied()
    }

    fn player_health(&self, player_id: PlayerId) -> Option<f32> {
        self.inner
            .lock()
            .expect("host lock")
            .player_healths
            .get(&player_id)
            .copied()
    }

    fn is_player_in_vehicle(&self, player_id: PlayerId) -> bool {
        self.inner
            .lock()
            .expect("host lock")
            .player_in_vehicle
            .get(&player_id)
            .copied()
            .unwrap_or(false)
    }

    fn add_blip_for_coord(
        &self,
        resource: &str,
        pos: [f32; 3],
        label: &str,
    ) -> Result<u32, ScriptError> {
        if !pos.iter().all(|v| v.is_finite()) {
            return Err(ScriptError::InvalidPayload(
                "AddBlipForCoord coordinates must be finite".to_owned(),
            ));
        }
        let mut st = self.inner.lock().expect("host lock");
        let existing_for_res = st.blips.values().filter(|b| b.resource == resource).count();
        if existing_for_res >= MAX_BLIPS_PER_RESOURCE {
            return Ok(0);
        }
        let id = st.next_blip_id.max(1);
        st.next_blip_id = id.wrapping_add(1).max(1);
        let clean_label = truncate_utf8(label.trim(), 64).to_owned();
        st.blips.insert(
            id,
            ScriptBlip {
                id,
                resource: resource.to_owned(),
                pos,
                label: clean_label,
                sprite: 0,
                color: 0,
                look: Default::default(),
            },
        );
        st.ownership.register(resource, OwnedKind::Blip(id));
        Ok(id)
    }

    fn add_blip_for_coord_with_id(
        &self,
        resource: &str,
        blip_id: u32,
        pos: [f32; 3],
        label: &str,
    ) -> Result<u32, ScriptError> {
        self.add_blip_for_coord_styled_with_id(resource, blip_id, pos, label, 0, 0)
    }

    fn add_blip_for_coord_styled_with_id(
        &self,
        resource: &str,
        blip_id: u32,
        pos: [f32; 3],
        label: &str,
        sprite: u32,
        color: u32,
    ) -> Result<u32, ScriptError> {
        if !pos.iter().all(|v| v.is_finite()) {
            return Err(ScriptError::InvalidPayload(
                "AddBlipForCoord coordinates must be finite".to_owned(),
            ));
        }
        let mut st = self.inner.lock().expect("host lock");
        let existing_for_res = st.blips.values().filter(|b| b.resource == resource).count();
        let assigned = if blip_id == 0 {
            if existing_for_res >= MAX_BLIPS_PER_RESOURCE {
                return Ok(0);
            }
            st.next_blip_id.max(1)
        } else {
            if !st.blips.contains_key(&blip_id) && existing_for_res >= MAX_BLIPS_PER_RESOURCE {
                return Ok(0);
            }
            blip_id
        };
        let clean_label = truncate_utf8(label.trim(), 64).to_owned();
        st.blips.insert(
            assigned,
            ScriptBlip {
                id: assigned,
                resource: resource.to_owned(),
                pos,
                label: clean_label,
                sprite,
                color,
                look: Default::default(),
            },
        );
        let _ = st.ownership.remove_matching(
            resource,
            |k| matches!(k, OwnedKind::Blip(id) if *id == assigned),
        );
        st.ownership.register(resource, OwnedKind::Blip(assigned));
        st.next_blip_id = st.next_blip_id.max(assigned.wrapping_add(1).max(1));
        Ok(assigned)
    }

    fn register_world_marker_with_id(
        &self,
        resource: &str,
        marker_id: u32,
        kind: u8,
        pos: [f32; 3],
        scale: [f32; 3],
        color: [u8; 4],
        draw_dist: f32,
    ) -> Result<u32, ScriptError> {
        if !pos.iter().all(|v| v.is_finite())
            || !scale.iter().all(|v| v.is_finite())
            || !draw_dist.is_finite()
        {
            return Err(ScriptError::InvalidPayload(
                "RegisterWorldMarker requires finite coordinates, scale, and drawDist".to_owned(),
            ));
        }
        let mut st = self.inner.lock().expect("host lock");
        let existing_for_res = st
            .world_markers
            .values()
            .filter(|m| m.resource == resource)
            .count();
        let assigned = if marker_id == 0 {
            if existing_for_res >= MAX_MARKERS_PER_RESOURCE {
                return Ok(0);
            }
            st.next_marker_id.max(1)
        } else {
            if !st.world_markers.contains_key(&marker_id)
                && existing_for_res >= MAX_MARKERS_PER_RESOURCE
            {
                return Ok(0);
            }
            marker_id
        };
        st.world_markers.insert(
            assigned,
            ScriptWorldMarker {
                id: assigned,
                resource: resource.to_owned(),
                kind,
                pos,
                scale: [
                    scale[0].clamp(0.15, 25.0),
                    scale[1].clamp(0.15, 25.0),
                    scale[2].clamp(0.15, 25.0),
                ],
                color,
                draw_dist: draw_dist.clamp(1.0, 500.0),
            },
        );
        let _ = st.ownership.remove_matching(
            resource,
            |k| matches!(k, OwnedKind::WorldMarker(id) if *id == assigned),
        );
        st.ownership
            .register(resource, OwnedKind::WorldMarker(assigned));
        st.next_marker_id = st.next_marker_id.max(assigned.wrapping_add(1).max(1));
        Ok(assigned)
    }

    fn next_world_marker_id_hint(&self) -> u32 {
        self.inner.lock().expect("host lock").next_marker_id.max(1)
    }

    fn remove_world_marker(&self, resource: &str, marker_id: u32) -> bool {
        let mut st = self.inner.lock().expect("host lock");
        if st
            .world_markers
            .get(&marker_id)
            .is_some_and(|m| m.resource == resource)
        {
            let removed = st.world_markers.remove(&marker_id).is_some();
            if removed {
                let _ = st.ownership.remove_matching(
                    resource,
                    |k| matches!(k, OwnedKind::WorldMarker(id) if *id == marker_id),
                );
            }
            removed
        } else {
            false
        }
    }

    fn register_world_text_with_id(
        &self,
        resource: &str,
        text_id: u32,
        pos: [f32; 3],
        text: &str,
        max_dist: f32,
    ) -> Result<u32, ScriptError> {
        if !pos.iter().all(|v| v.is_finite()) || !max_dist.is_finite() {
            return Err(ScriptError::InvalidPayload(
                "RegisterWorldText requires finite coordinates and maxDist".to_owned(),
            ));
        }
        let clean_text = truncate_utf8(text.trim(), 160).to_owned();
        if clean_text.is_empty() {
            return Ok(0);
        }
        let mut st = self.inner.lock().expect("host lock");
        let existing_for_res = st
            .world_texts
            .values()
            .filter(|t| t.resource == resource)
            .count();
        let assigned = if text_id == 0 {
            if existing_for_res >= MAX_WORLD_TEXTS_PER_RESOURCE {
                return Ok(0);
            }
            st.next_world_text_id.max(1)
        } else {
            if !st.world_texts.contains_key(&text_id)
                && existing_for_res >= MAX_WORLD_TEXTS_PER_RESOURCE
            {
                return Ok(0);
            }
            text_id
        };
        st.world_texts.insert(
            assigned,
            ScriptWorldText {
                id: assigned,
                resource: resource.to_owned(),
                pos,
                text: clean_text,
                max_dist: max_dist.clamp(1.0, 250.0),
            },
        );
        let _ = st.ownership.remove_matching(
            resource,
            |k| matches!(k, OwnedKind::WorldText(id) if *id == assigned),
        );
        st.ownership
            .register(resource, OwnedKind::WorldText(assigned));
        st.next_world_text_id = st.next_world_text_id.max(assigned.wrapping_add(1).max(1));
        Ok(assigned)
    }

    fn next_world_text_id_hint(&self) -> u32 {
        self.inner
            .lock()
            .expect("host lock")
            .next_world_text_id
            .max(1)
    }

    fn remove_world_text(&self, resource: &str, text_id: u32) -> bool {
        let mut st = self.inner.lock().expect("host lock");
        if st
            .world_texts
            .get(&text_id)
            .is_some_and(|t| t.resource == resource)
        {
            let removed = st.world_texts.remove(&text_id).is_some();
            if removed {
                let _ = st.ownership.remove_matching(
                    resource,
                    |k| matches!(k, OwnedKind::WorldText(id) if *id == text_id),
                );
            }
            removed
        } else {
            false
        }
    }

    fn play_emote(
        &self,
        _resource: &str,
        dict_hash: u32,
        clip_hash: u32,
        flags: u32,
        prop_model: u64,
    ) -> Result<bool, ScriptError> {
        if dict_hash == 0 || clip_hash == 0 {
            return Ok(false);
        }
        let mut st = self.inner.lock().expect("host lock");
        if st.client_world_ops.len() < 128 {
            st.client_world_ops.push(ClientWorldOp::PlayEmote {
                dict_hash,
                clip_hash,
                flags,
                prop_model,
            });
        }
        Ok(true)
    }

    fn play_task_anim(
        &self,
        _resource: &str,
        anim: americasm_proto::facet::PedAnim,
    ) -> Result<bool, ScriptError> {
        let mut st = self.inner.lock().expect("host lock");
        if st.client_world_ops.len() >= 128 {
            return Ok(false);
        }
        st.client_world_ops.push(ClientWorldOp::PlayTaskAnim(anim));
        Ok(true)
    }

    fn stop_emote(&self, _resource: &str) -> Result<bool, ScriptError> {
        let mut st = self.inner.lock().expect("host lock");
        if st.client_world_ops.len() < 128 {
            st.client_world_ops.push(ClientWorldOp::StopEmote);
        }
        Ok(true)
    }

    fn select_weapon(&self, _resource: &str, item: u32) -> Result<bool, ScriptError> {
        let mut st = self.inner.lock().expect("host lock");
        if st.client_world_ops.len() < 128 {
            st.client_world_ops
                .push(ClientWorldOp::SelectWeapon { item });
        }
        Ok(true)
    }

    fn set_armour(&self, _resource: &str, value: f32) -> Result<bool, ScriptError> {
        let mut st = self.inner.lock().expect("host lock");
        if st.client_world_ops.len() < 128 {
            st.client_world_ops.push(ClientWorldOp::SetArmour { value });
        }
        Ok(true)
    }

    fn set_discord_presence(
        &self,
        _resource: &str,
        op: DiscordPresenceOp,
    ) -> Result<(), ScriptError> {
        let mut st = self.inner.lock().expect("host lock");
        if st.client_world_ops.len() < 128 {
            st.client_world_ops.push(ClientWorldOp::DiscordPresence(op));
        }
        Ok(())
    }

    fn audio_stream(&self, resource: &str, op: AudioStreamOp) -> Result<(), ScriptError> {
        let mut st = self.inner.lock().expect("host lock");
        if st.client_world_ops.len() < 128 {
            st.client_world_ops.push(ClientWorldOp::AudioStream {
                resource: resource.to_owned(),
                op,
            });
        }
        Ok(())
    }

    fn submit_shop_appearance(
        &self,
        _resource: &str,
        req: ShopAppearanceRequest,
    ) -> Result<bool, ScriptError> {
        if req.shop_id.trim().is_empty() || req.shop_id.len() > 64 {
            return Ok(false);
        }
        let mut st = self.inner.lock().expect("host lock");
        if st.client_world_ops.len() < 128 {
            st.client_world_ops
                .push(ClientWorldOp::SubmitShopAppearance(req));
        }
        Ok(true)
    }

    fn is_control_just_pressed(&self, control: &str) -> bool {
        let key = normalize_control_name(control);
        if key.is_empty() {
            return false;
        }
        let st = self.inner.lock().expect("host lock");
        if st.control_input_suppressed {
            return false;
        }
        st.pressed_controls.contains(&key)
    }

    fn next_blip_id_hint(&self) -> u32 {
        self.inner.lock().expect("host lock").next_blip_id.max(1)
    }

    fn remove_blip(&self, resource: &str, blip_id: u32) -> bool {
        let mut st = self.inner.lock().expect("host lock");
        if st
            .blips
            .get(&blip_id)
            .is_some_and(|b| b.resource == resource)
        {
            let removed = st.blips.remove(&blip_id).is_some();
            if removed {
                let _ = st.ownership.remove_matching(
                    resource,
                    |k| matches!(k, OwnedKind::Blip(id) if *id == blip_id),
                );
            }
            removed
        } else {
            false
        }
    }

    fn put_blip(&self, blip: ScriptBlip) -> bool {
        if !blip.pos.iter().all(|v| v.is_finite()) {
            return false;
        }
        let mut st = self.inner.lock().expect("host lock");
        match st.blips.get_mut(&blip.id) {
            Some(cur) if cur.resource == blip.resource => {
                let label = crate::blips::clean_blip_name(&blip.label);
                *cur = ScriptBlip { label, ..blip };
                true
            }
            _ => false,
        }
    }

    fn show_notification(&self, resource: &str, text: &str) -> Result<(), ScriptError> {
        let clean = truncate_utf8(text.trim(), MAX_HUD_TEXT_BYTES);
        if clean.is_empty() {
            return Ok(());
        }
        let mut st = self.inner.lock().expect("host lock");
        if st.hud_notices.len() < 128 {
            st.hud_notices.push(ScriptHudNotice {
                resource: resource.to_owned(),
                text: clean.to_owned(),
                is_help: false,
                title: String::new(),
                kind: crate::NoticeKind::Info,
                duration_ms: crate::notice::DEFAULT_NOTICE_MS,
            });
        }
        Ok(())
    }

    fn show_notice(&self, resource: &str, notice: &crate::HudNotice) -> Result<(), ScriptError> {
        let n = crate::HudNotice::new(&notice.title, &notice.body, notice.kind, notice.duration_ms);
        if n.is_empty() {
            return Ok(());
        }
        let mut st = self.inner.lock().expect("host lock");
        if st.hud_notices.len() < 128 {
            st.hud_notices.push(ScriptHudNotice {
                resource: resource.to_owned(),
                text: n.body,
                is_help: false,
                title: n.title,
                kind: n.kind,
                duration_ms: n.duration_ms,
            });
        }
        Ok(())
    }

    fn show_help_text(&self, resource: &str, text: &str) -> Result<(), ScriptError> {
        let clean = truncate_utf8(text.trim(), MAX_HUD_TEXT_BYTES);
        if clean.is_empty() {
            return Ok(());
        }
        let mut st = self.inner.lock().expect("host lock");
        if st.hud_notices.len() < 128 {
            st.hud_notices.push(ScriptHudNotice {
                resource: resource.to_owned(),
                text: clean.to_owned(),
                is_help: true,
                title: String::new(),
                kind: crate::NoticeKind::Info,
                duration_ms: crate::notice::DEFAULT_NOTICE_MS,
            });
        }
        Ok(())
    }

    fn settings_tab_op(
        &self,
        resource: &str,
        op: crate::settings_tabs::TabOp,
    ) -> Result<(), ScriptError> {
        let mut st = self.inner.lock().expect("host lock");
        if st.settings_tab_ops.len() < 256 {
            st.settings_tab_ops.push((resource.to_owned(), op));
        }
        Ok(())
    }

    fn get_player_routing_bucket(&self, player_id: PlayerId) -> u32 {
        self.inner
            .lock()
            .expect("host lock")
            .player_buckets
            .get(&player_id)
            .copied()
            .unwrap_or(0)
    }

    fn set_player_routing_bucket(
        &self,
        resource: &str,
        player_id: PlayerId,
        bucket: u32,
    ) -> Result<(), ScriptError> {
        self.check_capability(resource, ResourceCapability::RoutingBuckets)?;
        let mut st = self.inner.lock().expect("host lock");
        st.player_buckets.insert(player_id, bucket);
        if st.routing_bucket_ops.len() < 256 {
            st.routing_bucket_ops
                .push(RoutingBucketOp::Player(player_id, bucket));
        }
        Ok(())
    }

    fn set_entity_routing_bucket(
        &self,
        resource: &str,
        net_id: NetEntityId,
        bucket: u32,
    ) -> Result<(), ScriptError> {
        self.check_capability(resource, ResourceCapability::RoutingBuckets)?;
        let mut st = self.inner.lock().expect("host lock");
        if st.routing_bucket_ops.len() < 256 {
            st.routing_bucket_ops
                .push(RoutingBucketOp::Entity(net_id, bucket));
        }
        Ok(())
    }

    fn revive_player(
        &self,
        _resource: &str,
        target_id: PlayerId,
        health: f32,
    ) -> Result<bool, ScriptError> {
        if !target_id.is_valid() || !health.is_finite() {
            return Ok(false);
        }
        let clamped = health.clamp(1.0, 200.0);
        let mut st = self.inner.lock().expect("host lock");
        if st.world_ops.len() < 512 {
            st.world_ops.push(ServerWorldOp::RevivePlayer {
                target_id,
                health: clamped,
            });
        }
        Ok(true)
    }

    fn teleport_player(
        &self,
        _resource: &str,
        target_id: PlayerId,
        pos: [f32; 3],
        heading: Option<f32>,
    ) -> Result<bool, ScriptError> {
        if !target_id.is_valid() || !crate::valid_teleport_target(pos, heading) {
            return Ok(false);
        }
        let mut st = self.inner.lock().expect("host lock");
        if st.world_ops.len() < 512 {
            st.world_ops.push(ServerWorldOp::TeleportPlayer {
                target_id,
                pos,
                heading,
            });
        }
        Ok(true)
    }

    fn drop_player(
        &self,
        _resource: &str,
        target_id: PlayerId,
        reason: &str,
    ) -> Result<bool, ScriptError> {
        if !target_id.is_valid() {
            return Ok(false);
        }
        let clean: String = reason
            .chars()
            .filter(|c| !c.is_control())
            .take(160)
            .collect();
        let final_reason = if clean.trim().is_empty() {
            "Disconnected by server".to_owned()
        } else {
            clean.trim().to_owned()
        };
        let mut st = self.inner.lock().expect("host lock");
        if st.world_ops.len() < 512 {
            st.world_ops.push(ServerWorldOp::DropPlayer {
                target_id,
                reason: final_reason,
            });
        }
        Ok(true)
    }

    fn ban_player(
        &self,
        _resource: &str,
        target_id: PlayerId,
        reason: &str,
    ) -> Result<bool, ScriptError> {
        if !target_id.is_valid() {
            return Ok(false);
        }
        let clean: String = reason
            .chars()
            .filter(|c| !c.is_control())
            .take(160)
            .collect();
        let final_reason = if clean.trim().is_empty() {
            "Banned by administrator".to_owned()
        } else {
            clean.trim().to_owned()
        };
        let mut st = self.inner.lock().expect("host lock");
        if st.world_ops.len() < 512 {
            st.world_ops.push(ServerWorldOp::BanPlayer {
                target_id,
                reason: final_reason,
            });
        }
        Ok(true)
    }

    fn set_player_health(
        &self,
        _resource: &str,
        target_id: PlayerId,
        health: f32,
    ) -> Result<bool, ScriptError> {
        if !target_id.is_valid() || !health.is_finite() {
            return Ok(false);
        }
        let clamped = health.clamp(0.0, 200.0);
        let mut st = self.inner.lock().expect("host lock");
        st.player_healths.insert(target_id, clamped);
        if st.world_ops.len() < 512 {
            st.world_ops.push(ServerWorldOp::SetPlayerHealth {
                target_id,
                health: clamped,
            });
        }
        Ok(true)
    }

    fn give_player_weapon(
        &self,
        _resource: &str,
        target_id: PlayerId,
        weapon_hash: u32,
        ammo: u32,
    ) -> Result<bool, ScriptError> {
        if !target_id.is_valid() || weapon_hash == 0 {
            return Ok(false);
        }
        let mut st = self.inner.lock().expect("host lock");
        if st.world_ops.len() < 512 {
            st.world_ops.push(ServerWorldOp::GivePlayerWeapon {
                target_id,
                weapon_hash,
                ammo: ammo.min(9999),
            });
        }
        Ok(true)
    }

    fn remove_player_weapon(
        &self,
        _resource: &str,
        target_id: PlayerId,
        weapon_hash: u32,
    ) -> Result<bool, ScriptError> {
        if !target_id.is_valid() || weapon_hash == 0 {
            return Ok(false);
        }
        let mut st = self.inner.lock().expect("host lock");
        if st.world_ops.len() < 512 {
            st.world_ops.push(ServerWorldOp::RemovePlayerWeapon {
                target_id,
                weapon_hash,
            });
        }
        Ok(true)
    }

    fn spawn_server_vehicle(
        &self,
        resource: &str,
        model_hash: u64,
        pos: [f32; 3],
        heading: f32,
        opts: SpawnVehicleOpts,
    ) -> Result<NetEntityId, ScriptError> {
        let next = self.next_entity_id_hint();
        self.spawn_server_vehicle_with_id(
            resource,
            NetEntityId(next),
            model_hash,
            pos,
            heading,
            opts,
        )
    }

    fn spawn_server_vehicle_with_id(
        &self,
        resource: &str,
        net_id: NetEntityId,
        model_hash: u64,
        pos: [f32; 3],
        heading: f32,
        mut opts: SpawnVehicleOpts,
    ) -> Result<NetEntityId, ScriptError> {
        self.check_capability(resource, ResourceCapability::EntitySpawn)?;
        if model_hash == 0 || !pos.iter().all(|v| v.is_finite()) || !heading.is_finite() {
            return Err(ScriptError::InvalidPayload(
                "SpawnServerVehicle requires non-zero modelHash and finite coordinates".to_owned(),
            ));
        }
        opts.plate = truncate_utf8(opts.plate.trim(), 16).to_owned();
        opts.owner_identity = truncate_utf8(opts.owner_identity.trim(), 96).to_owned();
        opts.body_health = if opts.body_health.is_finite() {
            opts.body_health.clamp(0.0, 1000.0)
        } else {
            1000.0
        };
        opts.engine_health = if opts.engine_health.is_finite() {
            opts.engine_health.clamp(0.0, 1000.0)
        } else {
            1000.0
        };
        let mut st = self.inner.lock().expect("host lock");
        let assigned = if net_id.is_valid() {
            net_id
        } else {
            NetEntityId(st.next_entity_id.max(1))
        };
        st.next_entity_id = st.next_entity_id.max(assigned.raw().wrapping_add(1).max(1));
        if !opts.persist {
            let _ = st.ownership.remove_matching(
                resource,
                |k| matches!(k, OwnedKind::EphemeralVehicle(id) if *id == assigned),
            );
            st.ownership
                .register(resource, OwnedKind::EphemeralVehicle(assigned));
        }
        if st.world_ops.len() < 512 {
            st.world_ops.push(ServerWorldOp::SpawnServerVehicle {
                resource: resource.to_owned(),
                net_id: assigned,
                model_hash,
                pos,
                heading,
                opts,
            });
        }
        Ok(assigned)
    }

    fn next_entity_id_hint(&self) -> u32 {
        self.inner.lock().expect("host lock").next_entity_id.max(1)
    }

    fn delete_server_vehicle(
        &self,
        resource: &str,
        net_id: NetEntityId,
    ) -> Result<bool, ScriptError> {
        self.check_capability(resource, ResourceCapability::EntitySpawn)?;
        if !net_id.is_valid() {
            return Ok(false);
        }
        let mut st = self.inner.lock().expect("host lock");
        let _ = st.ownership.remove_matching(
            resource,
            |k| matches!(k, OwnedKind::EphemeralVehicle(id) if *id == net_id),
        );
        if st.world_ops.len() < 512 {
            st.world_ops
                .push(ServerWorldOp::DeleteServerVehicle { net_id });
        }
        Ok(true)
    }

    fn set_vehicle_dirt(
        &self,
        _resource: &str,
        net_id: NetEntityId,
        level: f32,
    ) -> Result<bool, ScriptError> {
        if !net_id.is_valid() || !level.is_finite() {
            return Ok(false);
        }
        let mut st = self.inner.lock().expect("host lock");
        if st.world_ops.len() < 512 {
            st.world_ops.push(ServerWorldOp::SetVehicleDirt {
                net_id,
                level: level.clamp(0.0, 15.0),
            });
        }
        Ok(true)
    }

    fn set_door_state(
        &self,
        _resource: &str,
        door_hash: u32,
        locked: bool,
        open_ratio: f32,
    ) -> Result<bool, ScriptError> {
        if door_hash == 0 {
            return Ok(false);
        }
        let clamped_ratio = if open_ratio.is_finite() {
            open_ratio.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let mut st = self.inner.lock().expect("host lock");
        if st.world_ops.len() < 512 {
            st.world_ops.push(ServerWorldOp::SetDoorState {
                door_hash,
                locked,
                open_ratio: clamped_ratio,
            });
        }
        Ok(true)
    }

    fn spawn_world_prop(
        &self,
        resource: &str,
        model_hash: u64,
        pos: [f32; 3],
        heading: f32,
        opts: SpawnWorldPropOpts,
    ) -> Result<NetEntityId, ScriptError> {
        let next = self.next_entity_id_hint();
        self.spawn_world_prop_with_id(resource, NetEntityId(next), model_hash, pos, heading, opts)
    }

    fn spawn_world_prop_with_id(
        &self,
        resource: &str,
        net_id: NetEntityId,
        model_hash: u64,
        pos: [f32; 3],
        heading: f32,
        mut opts: SpawnWorldPropOpts,
    ) -> Result<NetEntityId, ScriptError> {
        self.check_capability(resource, ResourceCapability::EntitySpawn)?;
        if model_hash == 0 || !pos.iter().all(|v| v.is_finite()) || !heading.is_finite() {
            return Err(ScriptError::InvalidPayload(
                "SpawnWorldProp requires non-zero modelHash and finite coordinates".to_owned(),
            ));
        }
        opts.meta_json = truncate_utf8(opts.meta_json.trim(), 1024).to_owned();
        let mut st = self.inner.lock().expect("host lock");
        let assigned = if net_id.is_valid() {
            net_id
        } else {
            NetEntityId(st.next_entity_id.max(1))
        };
        st.next_entity_id = st.next_entity_id.max(assigned.raw().wrapping_add(1).max(1));
        if !opts.persist {
            let _ = st.ownership.remove_matching(
                resource,
                |k| matches!(k, OwnedKind::WorldProp(id) if *id == assigned),
            );
            st.ownership
                .register(resource, OwnedKind::WorldProp(assigned));
        }
        if st.world_ops.len() < 512 {
            st.world_ops.push(ServerWorldOp::SpawnWorldProp {
                resource: resource.to_owned(),
                net_id: assigned,
                model_hash,
                pos,
                heading,
                opts,
            });
        }
        Ok(assigned)
    }

    fn delete_world_prop(&self, resource: &str, net_id: NetEntityId) -> Result<bool, ScriptError> {
        self.check_capability(resource, ResourceCapability::EntitySpawn)?;
        if !net_id.is_valid() {
            return Ok(false);
        }
        let mut st = self.inner.lock().expect("host lock");
        let _ = st.ownership.remove_matching(
            resource,
            |k| matches!(k, OwnedKind::WorldProp(id) if *id == net_id),
        );
        if st.world_ops.len() < 512 {
            st.world_ops.push(ServerWorldOp::DeleteWorldProp { net_id });
        }
        Ok(true)
    }

    fn spawn_server_ped(
        &self,
        resource: &str,
        model_hash: u64,
        pos: [f32; 3],
        heading: f32,
        opts: SpawnServerPedOpts,
    ) -> Result<NetEntityId, ScriptError> {
        let next = self.next_entity_id_hint();
        self.spawn_server_ped_with_id(resource, NetEntityId(next), model_hash, pos, heading, opts)
    }

    fn spawn_server_ped_with_id(
        &self,
        resource: &str,
        net_id: NetEntityId,
        model_hash: u64,
        pos: [f32; 3],
        heading: f32,
        mut opts: SpawnServerPedOpts,
    ) -> Result<NetEntityId, ScriptError> {
        self.check_capability(resource, ResourceCapability::EntitySpawn)?;
        if model_hash == 0 || !pos.iter().all(|v| v.is_finite()) || !heading.is_finite() {
            return Err(ScriptError::InvalidPayload(
                "SpawnServerPed requires non-zero modelHash and finite coordinates".to_owned(),
            ));
        }
        opts.scenario = truncate_utf8(opts.scenario.trim(), 96).to_owned();
        opts.meta_json = truncate_utf8(opts.meta_json.trim(), 1024).to_owned();
        opts.damageable = self
            .check_capability(resource, ResourceCapability::PedDamage)
            .is_ok();
        let mut st = self.inner.lock().expect("host lock");
        let assigned = if net_id.is_valid() {
            net_id
        } else {
            NetEntityId(st.next_entity_id.max(1))
        };
        st.next_entity_id = st.next_entity_id.max(assigned.raw().wrapping_add(1).max(1));
        let _ = st.ownership.remove_matching(
            resource,
            |k| matches!(k, OwnedKind::ServerPed(id) if *id == assigned),
        );
        st.ownership
            .register(resource, OwnedKind::ServerPed(assigned));
        if st.world_ops.len() < 512 {
            st.world_ops.push(ServerWorldOp::SpawnServerPed {
                resource: resource.to_owned(),
                net_id: assigned,
                model_hash,
                pos,
                heading,
                opts,
            });
        }
        Ok(assigned)
    }

    fn delete_server_ped(&self, resource: &str, net_id: NetEntityId) -> Result<bool, ScriptError> {
        self.check_capability(resource, ResourceCapability::EntitySpawn)?;
        if !net_id.is_valid() {
            return Ok(false);
        }
        let mut st = self.inner.lock().expect("host lock");
        let _ = st.ownership.remove_matching(
            resource,
            |k| matches!(k, OwnedKind::ServerPed(id) if *id == net_id),
        );
        if st.world_ops.len() < 512 {
            st.world_ops.push(ServerWorldOp::DeleteServerPed { net_id });
        }
        Ok(true)
    }

    fn set_server_ped_health(
        &self,
        resource: &str,
        net_id: NetEntityId,
        health: f32,
    ) -> Result<bool, ScriptError> {
        self.check_capability(resource, ResourceCapability::PedDamage)?;
        if !net_id.is_valid() || !health.is_finite() {
            return Ok(false);
        }
        self.push_owned_ped_op(
            resource,
            net_id,
            ServerWorldOp::SetServerPedHealth {
                resource: resource.to_owned(),
                net_id,
                health,
            },
        )
    }

    fn set_server_ped_max_health(
        &self,
        resource: &str,
        net_id: NetEntityId,
        max_health: f32,
    ) -> Result<bool, ScriptError> {
        self.check_capability(resource, ResourceCapability::PedDamage)?;
        if !net_id.is_valid() || !max_health.is_finite() || max_health < 1.0 {
            return Ok(false);
        }
        self.push_owned_ped_op(
            resource,
            net_id,
            ServerWorldOp::SetServerPedMaxHealth {
                resource: resource.to_owned(),
                net_id,
                max_health,
            },
        )
    }

    fn set_server_ped_invincible(
        &self,
        resource: &str,
        net_id: NetEntityId,
        invincible: bool,
    ) -> Result<bool, ScriptError> {
        self.check_capability(resource, ResourceCapability::PedDamage)?;
        if !net_id.is_valid() {
            return Ok(false);
        }
        self.push_owned_ped_op(
            resource,
            net_id,
            ServerWorldOp::SetServerPedInvincible {
                resource: resource.to_owned(),
                net_id,
                invincible,
            },
        )
    }

    fn set_player_game_volume(
        &self,
        resource: &str,
        target_id: PlayerId,
        volume: f32,
    ) -> Result<bool, ScriptError> {
        self.check_capability(resource, ResourceCapability::Audio)?;
        if !target_id.is_valid() || !volume.is_finite() {
            return Ok(false);
        }
        self.push_world_op(ServerWorldOp::SetPlayerGameVolume {
            resource: resource.to_owned(),
            target_id,
            volume: volume.clamp(0.0, 1.0),
        })
    }

    fn set_player_audio_muted(
        &self,
        resource: &str,
        target_id: PlayerId,
        muted: bool,
    ) -> Result<bool, ScriptError> {
        self.check_capability(resource, ResourceCapability::Audio)?;
        if !target_id.is_valid() {
            return Ok(false);
        }
        self.push_world_op(ServerWorldOp::SetPlayerAudioMuted {
            resource: resource.to_owned(),
            target_id,
            muted,
        })
    }

    fn play_player_sound(
        &self,
        resource: &str,
        target_id: PlayerId,
        sound_id: u32,
        file: &str,
        opts: PlaySoundOpts,
    ) -> Result<bool, ScriptError> {
        self.check_capability(resource, ResourceCapability::Audio)?;
        if !target_id.is_valid()
            || sound_id == 0
            || !valid_sound_path(file)
            || !opts.volume.is_finite()
            || !opts.fade_in.is_finite()
        {
            return Ok(false);
        }
        self.push_world_op(ServerWorldOp::PlayPlayerSound {
            resource: resource.to_owned(),
            target_id,
            sound_id,
            file: file.to_owned(),
            opts: PlaySoundOpts {
                volume: opts.volume.clamp(0.0, 1.0),
                looped: opts.looped,
                fade_in: opts.fade_in.clamp(0.0, MAX_SOUND_FADE_IN_SECS),
            },
        })
    }

    fn stop_player_sound(
        &self,
        resource: &str,
        target_id: PlayerId,
        sound_id: u32,
    ) -> Result<bool, ScriptError> {
        self.check_capability(resource, ResourceCapability::Audio)?;
        if !target_id.is_valid() || sound_id == 0 {
            return Ok(false);
        }
        self.push_world_op(ServerWorldOp::StopPlayerSound {
            resource: resource.to_owned(),
            target_id,
            sound_id,
        })
    }

    fn stop_all_player_sounds(
        &self,
        resource: &str,
        target_id: PlayerId,
    ) -> Result<bool, ScriptError> {
        self.check_capability(resource, ResourceCapability::Audio)?;
        if !target_id.is_valid() {
            return Ok(false);
        }
        self.push_world_op(ServerWorldOp::StopAllPlayerSounds {
            resource: resource.to_owned(),
            target_id,
        })
    }

    fn set_entity_orphan_mode(
        &self,
        _resource: &str,
        net_id: NetEntityId,
        mode: EntityOrphanMode,
    ) -> Result<(), ScriptError> {
        if !net_id.is_valid() {
            return Ok(());
        }
        let mut st = self.inner.lock().expect("host lock");
        if st.world_ops.len() < 512 {
            st.world_ops
                .push(ServerWorldOp::SetEntityOrphanMode { net_id, mode });
        }
        Ok(())
    }

    fn set_player_appearance(
        &self,
        _resource: &str,
        target_id: PlayerId,
        patch: AppearancePatch,
    ) -> Result<bool, ScriptError> {
        if !target_id.is_valid() || patch.is_empty() {
            return Ok(false);
        }
        let mut st = self.inner.lock().expect("host lock");
        if st.world_ops.len() >= 512 {
            return Ok(false);
        }
        st.world_ops
            .push(ServerWorldOp::SetPlayerAppearance { target_id, patch });
        Ok(true)
    }

    fn shop_zones(&self) -> Vec<ShopZone> {
        self.inner.lock().expect("host lock").shop_zones.clone()
    }

    fn shop_zones_version(&self) -> Option<u64> {
        Some(self.inner.lock().expect("host lock").shop_zones_version)
    }

    fn db_bridge(&self) -> Option<Arc<dyn DbBridge>> {
        self.inner.lock().expect("host lock").db_bridge.clone()
    }

    fn net_event_limiter(&self) -> Option<Arc<crate::NetEventLimiter>> {
        Some(Arc::clone(
            &self.inner.lock().expect("host lock").net_event_limiter,
        ))
    }

    fn http_bridge(&self) -> Option<Arc<dyn HttpBridge>> {
        self.inner.lock().expect("host lock").http_bridge.clone()
    }

    fn economy_bridge(&self) -> Option<Arc<dyn EconomyBridge>> {
        self.inner.lock().expect("host lock").economy_bridge.clone()
    }

    fn persistent_task_bridge(&self) -> Option<Arc<dyn PersistentTaskBridge>> {
        self.inner
            .lock()
            .expect("host lock")
            .persistent_task_bridge
            .clone()
    }

    fn push_instance_env_op(
        &self,
        resource: &str,
        op: crate::instance_world_api::InstanceEnvOp,
    ) -> Result<bool, ScriptError> {
        let mut inner = self.inner.lock().expect("host lock");
        let (api_version, caps) = inner
            .resource_capabilities
            .get(resource)
            .cloned()
            .unwrap_or((1, CapabilitiesManifest::default()));
        let policy = inner.capability_policy.clone();
        let res_arc: Arc<str> = Arc::from(resource);
        inner
            .instance_env_ops
            .push_checked(&policy, &res_arc, api_version, &caps, op)
    }

    fn push_instance_var_op(
        &self,
        resource: &str,
        op: crate::instance_world_api::InstanceVarOp,
    ) -> Result<bool, ScriptError> {
        let mut inner = self.inner.lock().expect("host lock");
        let (api_version, caps) = inner
            .resource_capabilities
            .get(resource)
            .cloned()
            .unwrap_or((1, CapabilitiesManifest::default()));
        let policy = inner.capability_policy.clone();
        let res_arc: Arc<str> = Arc::from(resource);
        let pushed =
            inner
                .instance_var_ops
                .push_checked(&policy, &res_arc, api_version, &caps, op.clone())?;
        if pushed {
            match op {
                crate::instance_world_api::InstanceVarOp::Set { bucket, key, value } => {
                    if matches!(value, BagValue::Null) {
                        inner.instance_vars.remove(&(bucket, key));
                    } else {
                        inner.instance_vars.insert((bucket, key), value);
                    }
                }
                crate::instance_world_api::InstanceVarOp::Remove { bucket, key } => {
                    inner.instance_vars.remove(&(bucket, key));
                }
                crate::instance_world_api::InstanceVarOp::ClearBucket { bucket } => {
                    inner.instance_vars.retain(|(b, _), _| *b != bucket);
                }
            }
        }
        Ok(pushed)
    }

    fn get_instance_var(&self, bucket: u32, key: &str) -> Option<BagValue> {
        self.inner
            .lock()
            .expect("host lock")
            .instance_vars
            .get(&(bucket, key.to_owned()))
            .cloned()
    }

    fn presentation_bridge(&self) -> Option<Arc<dyn crate::presentation_api::PresentationBridge>> {
        Some(
            self.inner
                .lock()
                .expect("host lock")
                .presentation_bridge
                .clone(),
        )
    }

    fn player_block_query(
        &self,
    ) -> Option<Arc<dyn crate::player_blocks_api::PlayerBlockQueryBridge>> {
        self.inner
            .lock()
            .expect("host lock")
            .player_block_query
            .clone()
    }

    fn push_deferral_action(&self, action: DeferralAction) {
        let mut st = self.inner.lock().expect("host lock");
        if st.deferral_actions.len() < 512 {
            st.deferral_actions.push(action);
        }
    }

    fn get_convar(&self, name: &str) -> Option<String> {
        self.inner
            .lock()
            .expect("host lock")
            .convars
            .get(name)
            .map(str::to_owned)
    }

    fn set_convar(
        &self,
        _resource: &str,
        name: &str,
        value: &str,
        replicated: bool,
    ) -> Result<(), ScriptError> {
        self.inner
            .lock()
            .expect("host lock")
            .convars
            .set(name, value, replicated)
    }

    fn set_convar_scoped(
        &self,
        _resource: &str,
        name: &str,
        value: &str,
        scope: ConVarScope,
    ) -> Result<(), ScriptError> {
        self.inner
            .lock()
            .expect("host lock")
            .convars
            .set_scoped(name, value, scope)
    }

    fn convars_snapshot(&self) -> Vec<(String, String, bool)> {
        self.inner.lock().expect("host lock").convars.snapshot()
    }

    fn convars_scoped_snapshot(&self) -> Vec<(String, String, ConVarScope)> {
        self.inner
            .lock()
            .expect("host lock")
            .convars
            .snapshot_scoped()
    }

    fn kvp_bridge(&self) -> Option<Arc<dyn KvpBridge>> {
        Some(self.inner.lock().expect("host lock").kvp_bridge.clone())
    }

    fn get_resource_kvp(&self, resource: &str, key: &str) -> Result<Option<KvpValue>, ScriptError> {
        let bridge = self.inner.lock().expect("host lock").kvp_bridge.clone();
        bridge.get_kvp(resource, key)
    }

    fn set_resource_kvp(
        &self,
        resource: &str,
        key: &str,
        value: KvpValue,
    ) -> Result<(), ScriptError> {
        let bridge = self.inner.lock().expect("host lock").kvp_bridge.clone();
        bridge.set_kvp(resource, key, value)
    }

    fn delete_resource_kvp(&self, resource: &str, key: &str) -> Result<bool, ScriptError> {
        let bridge = self.inner.lock().expect("host lock").kvp_bridge.clone();
        bridge.delete_kvp(resource, key)
    }

    fn start_find_kvp(&self, resource: &str, prefix: &str) -> Result<i64, ScriptError> {
        let bridge = self.inner.lock().expect("host lock").kvp_bridge.clone();
        let keys = bridge.list_kvp_keys(resource, prefix)?;
        self.inner
            .lock()
            .expect("host lock")
            .kvp_find_handles
            .start_find(resource, keys)
    }

    fn find_kvp(&self, resource: &str, handle: i64) -> Result<Option<String>, ScriptError> {
        Ok(self
            .inner
            .lock()
            .expect("host lock")
            .kvp_find_handles
            .next_key(resource, handle))
    }

    fn end_find_kvp(&self, resource: &str, handle: i64) -> Result<bool, ScriptError> {
        Ok(self
            .inner
            .lock()
            .expect("host lock")
            .kvp_find_handles
            .end_find(resource, handle))
    }

    fn synced_state_bags_snapshot(&self) -> Option<Vec<(BagTarget, String, BagValue, bool)>> {
        let st = self.inner.lock().expect("host lock");
        if !st.state_bags_synced_from_store {
            return None;
        }
        Some(
            st.state_bags
                .iter_entries()
                .map(|(t, k, v, _, rep)| (t, k.to_owned(), v.clone(), rep))
                .collect(),
        )
    }

    fn synced_state_bags_epoch(&self) -> Option<u64> {
        let st = self.inner.lock().expect("host lock");
        if !st.state_bags_synced_from_store {
            return None;
        }
        let copy_epoch = st.state_bags.mutation_epoch();
        match st.synced_bag_epochs {
            Some((source_epoch, synced_copy_epoch)) if synced_copy_epoch == copy_epoch => {
                Some(source_epoch)
            }
            _ => Some(copy_epoch),
        }
    }

    fn player_identifier(&self, player_id: PlayerId) -> Option<String> {
        self.inner
            .lock()
            .expect("host lock")
            .player_identifiers
            .get(&player_id)
            .cloned()
    }

    fn player_identifiers_snapshot(&self) -> Vec<(PlayerId, String)> {
        self.inner
            .lock()
            .expect("host lock")
            .player_identifiers
            .iter()
            .map(|(&pid, id)| (pid, id.clone()))
            .collect()
    }

    fn check_capability(&self, resource: &str, cap: ResourceCapability) -> Result<(), ScriptError> {
        let st = self.inner.lock().expect("host lock");
        let Some(&(api_version, caps)) = st.resource_capabilities.get(resource) else {
            return Ok(());
        };
        st.capability_policy
            .check(resource, api_version, &caps, cap)
    }

    fn capability_policy(&self) -> CapabilityPolicy {
        self.inner
            .lock()
            .expect("host lock")
            .capability_policy
            .clone()
    }

    fn ace_engine(&self) -> Option<Arc<Mutex<AceEngine>>> {
        Some(self.inner.lock().expect("host lock").ace.clone())
    }

    fn is_player_ace_allowed(&self, player_id: PlayerId, object: &str) -> bool {
        if player_id == PlayerId::SERVER {
            return true;
        }
        let (cta_id, ace_arc) = {
            let st = self.inner.lock().expect("host lock");
            (
                st.player_identifiers.get(&player_id).cloned(),
                st.ace.clone(),
            )
        };
        let Some(id) = cta_id else {
            return false;
        };
        ace_arc
            .lock()
            .expect("ace lock")
            .is_identity_allowed(&id, object)
    }

    fn add_ace(
        &self,
        resource: &str,
        principal: &str,
        object: &str,
        allow: bool,
    ) -> Result<(), ScriptError> {
        self.check_capability(resource, ResourceCapability::AceMutate)?;
        let mut st = self.inner.lock().expect("host lock");
        st.ace
            .lock()
            .expect("ace lock")
            .add_ace(principal, object, allow, Some(resource))?;
        let p_norm = principal.trim().to_ascii_lowercase();
        let o_norm = object.trim().to_ascii_lowercase();
        let _ = st.ownership.remove_matching(resource, |k| {
            matches!(
                k,
                OwnedKind::EphemeralAce { principal: p, object: o }
                if *p == p_norm && *o == o_norm
            )
        });
        st.ownership.register(
            resource,
            OwnedKind::EphemeralAce {
                principal: p_norm,
                object: o_norm,
            },
        );
        Ok(())
    }

    fn remove_ace(
        &self,
        resource: &str,
        principal: &str,
        object: &str,
    ) -> Result<bool, ScriptError> {
        self.check_capability(resource, ResourceCapability::AceMutate)?;
        let mut st = self.inner.lock().expect("host lock");
        let removed =
            st.ace
                .lock()
                .expect("ace lock")
                .remove_ace(principal, object, Some(resource));
        if removed {
            let p_norm = principal.trim().to_ascii_lowercase();
            let o_norm = object.trim().to_ascii_lowercase();
            let _ = st.ownership.remove_matching(resource, |k| {
                matches!(
                    k,
                    OwnedKind::EphemeralAce { principal: p, object: o }
                    if *p == p_norm && *o == o_norm
                )
            });
        }
        Ok(removed)
    }

    fn add_principal(
        &self,
        resource: &str,
        child: &str,
        parent: &str,
    ) -> Result<bool, ScriptError> {
        self.check_capability(resource, ResourceCapability::AceMutate)?;
        let mut st = self.inner.lock().expect("host lock");
        let added =
            st.ace
                .lock()
                .expect("ace lock")
                .add_principal(child, parent, Some(resource))?;
        if added {
            st.ownership.register(
                resource,
                OwnedKind::EphemeralPrincipal {
                    child: child.trim().to_ascii_lowercase(),
                    parent: parent.trim().to_ascii_lowercase(),
                },
            );
        }
        Ok(added)
    }

    fn remove_principal(
        &self,
        resource: &str,
        child: &str,
        parent: &str,
    ) -> Result<bool, ScriptError> {
        self.check_capability(resource, ResourceCapability::AceMutate)?;
        let mut st = self.inner.lock().expect("host lock");
        let removed =
            st.ace
                .lock()
                .expect("ace lock")
                .remove_principal(child, parent, Some(resource));
        if removed {
            let c_norm = child.trim().to_ascii_lowercase();
            let p_norm = parent.trim().to_ascii_lowercase();
            let _ = st.ownership.remove_matching(resource, |k| {
                matches!(
                    k,
                    OwnedKind::EphemeralPrincipal { child: c, parent: p }
                    if *c == c_norm && *p == p_norm
                )
            });
        }
        Ok(removed)
    }

    fn register_server_callback(
        &self,
        resource: &str,
        name: &str,
    ) -> Result<OwnedHandle, ScriptError> {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.len() > 64 {
            return Err(ScriptError::InvalidPayload(format!(
                "invalid server callback name '{name}'"
            )));
        }
        let mut st = self.inner.lock().expect("host lock");
        st.server_callbacks
            .insert(trimmed.to_owned(), resource.to_owned());
        let _ = st.ownership.remove_matching(
            resource,
            |k| matches!(k, OwnedKind::ServerCallback(n) if n == trimmed),
        );
        let handle = st
            .ownership
            .register(resource, OwnedKind::ServerCallback(trimmed.to_owned()));
        Ok(handle)
    }

    fn add_state_bag_change_handler(
        &self,
        resource: &str,
        watcher_id: u64,
    ) -> Result<OwnedHandle, ScriptError> {
        let mut st = self.inner.lock().expect("host lock");
        st.state_bag_watchers
            .insert(watcher_id, resource.to_owned());
        let handle = st
            .ownership
            .register(resource, OwnedKind::StateBagWatcher(watcher_id));
        Ok(handle)
    }

    fn remove_state_bag_change_handler(&self, resource: &str, watcher_id: u64) -> bool {
        let mut st = self.inner.lock().expect("host lock");
        let owned = st
            .state_bag_watchers
            .get(&watcher_id)
            .is_some_and(|owner| owner == resource);
        if !owned {
            return false;
        }
        st.state_bag_watchers.remove(&watcher_id);
        let _ = st.ownership.remove_matching(
            resource,
            |k| matches!(k, OwnedKind::StateBagWatcher(id) if *id == watcher_id),
        );
        true
    }

    fn get_current_resource_name(&self) -> Option<String> {
        self.inner
            .lock()
            .expect("host lock")
            .current_resource_name
            .clone()
    }

    fn register_nui_callback(
        &self,
        resource: &str,
        name: &str,
    ) -> Result<OwnedHandle, ScriptError> {
        self.check_capability(resource, ResourceCapability::Nui)?;
        let trimmed = name.trim();
        if trimmed.is_empty()
            || trimmed.len() > 64
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'))
        {
            return Err(ScriptError::InvalidPayload(format!(
                "invalid NUI callback name '{name}'"
            )));
        }
        let mut st = self.inner.lock().expect("host lock");
        st.nui_callbacks
            .insert(trimmed.to_owned(), resource.to_owned());
        let _ = st.ownership.remove_matching(
            resource,
            |k| matches!(k, OwnedKind::NuiCallback(n) if n == trimmed),
        );
        let handle = st
            .ownership
            .register(resource, OwnedKind::NuiCallback(trimmed.to_owned()));
        Ok(handle)
    }

    fn loading_screen_op(&self, resource: &str, op: LoadingScreenOp) -> Result<(), ScriptError> {
        if let LoadingScreenOp::Message(json) = &op {
            let t = json.trim();
            let shaped = (t.starts_with('{') && t.ends_with('}'))
                || (t.starts_with('[') && t.ends_with(']'));
            if !shaped || json.len() > MAX_NUI_JSON_BYTES || json.contains('\0') {
                return Err(ScriptError::InvalidPayload(
                    "SendLoadingScreenMessage takes a JSON object or array".to_owned(),
                ));
            }
        }
        let mut st = self.inner.lock().expect("host lock");
        if st.loading_screen_ops.len() < MAX_LOADING_SCREEN_OPS {
            st.loading_screen_ops.push((resource.to_owned(), op));
        }
        Ok(())
    }

    fn send_nui_message(&self, resource: &str, payload_json: &str) -> Result<(), ScriptError> {
        self.check_capability(resource, ResourceCapability::Nui)?;
        if payload_json.len() > MAX_NUI_JSON_BYTES {
            return Err(ScriptError::PayloadTooLarge {
                got: payload_json.len(),
                max: MAX_NUI_JSON_BYTES,
            });
        }
        if payload_json.contains('\0') {
            return Err(ScriptError::InvalidPayload(
                "NUL byte in NUI message".to_owned(),
            ));
        }
        let trimmed = payload_json.trim();
        if !((trimmed.starts_with('{') && trimmed.ends_with('}'))
            || (trimmed.starts_with('[') && trimmed.ends_with(']')))
        {
            return Err(ScriptError::InvalidPayload(
                "SendNUIMessage payload must serialize to a JSON object or array".to_owned(),
            ));
        }
        let mut st = self.inner.lock().expect("host lock");
        if st.nui_messages.len() < 256 {
            st.nui_messages.push(NuiOutboundMessage {
                resource: resource.to_owned(),
                payload_json: trimmed.to_owned(),
            });
        }
        Ok(())
    }

    fn nui_focus_holders(&self) -> Vec<Arc<str>> {
        self.inner
            .lock()
            .expect("host lock")
            .ownership
            .nui_focus_holders()
    }

    fn set_nui_focus(
        &self,
        resource: &str,
        has_focus: bool,
        has_cursor: bool,
    ) -> Result<(), ScriptError> {
        self.check_capability(resource, ResourceCapability::Nui)?;
        let mut st = self.inner.lock().expect("host lock");
        if has_focus || has_cursor {
            let _ = st.ownership.acquire_nui_focus(resource);
        } else {
            let _ = st.ownership.release_nui_focus(resource);
        }
        if st.nui_focus_updates.len() < 64 {
            st.nui_focus_updates.push(NuiFocusUpdate {
                resource: resource.to_owned(),
                has_focus,
                has_cursor,
            });
        }
        Ok(())
    }

    fn set_nui_zindex(&self, resource: &str, z_index: u32) -> Result<(), ScriptError> {
        self.check_capability(resource, ResourceCapability::Nui)?;
        let mut st = self.inner.lock().expect("host lock");
        st.nui_zindex_updates.retain(|(r, _)| r != resource);
        if st.nui_zindex_updates.len() < 64 {
            st.nui_zindex_updates.push((resource.to_owned(), z_index));
        }
        Ok(())
    }

    fn set_nui_focus_keep_input(
        &self,
        resource: &str,
        keep_input: bool,
    ) -> Result<(), ScriptError> {
        self.check_capability(resource, ResourceCapability::Nui)?;
        let mut st = self.inner.lock().expect("host lock");
        if st.nui_keep_input_updates.len() < 64 {
            st.nui_keep_input_updates.push(NuiFocusKeepInputUpdate {
                resource: resource.to_owned(),
                keep_input,
            });
        }
        Ok(())
    }

    fn dispose_resource(&self, resource: &str) -> DisposalReport {
        let mut st = self.inner.lock().expect("host lock");
        let report = st.ownership.dispose_resource(resource);
        if !st.player_flag_owners.is_empty() {
            st.disposed_flag_writers.insert(resource.to_owned());
        }
        st.commands.retain(|_, c| c.resource != resource);
        st.key_mappings.retain(|k| k.resource != resource);
        st.settings_tab_ops.retain(|(r, _)| r != resource);
        st.blips.retain(|_, b| b.resource != resource);
        st.world_markers.retain(|_, m| m.resource != resource);
        st.world_texts.retain(|_, t| t.resource != resource);
        st.server_callbacks.retain(|_, owner| owner != resource);
        st.nui_callbacks.retain(|_, owner| owner != resource);
        st.state_bag_watchers.retain(|_, owner| owner != resource);
        st.instance_env_ops.purge_resource(resource);
        st.instance_var_ops.purge_resource(resource);
        st.kvp_find_handles.clear_resource(resource);
        st.net_event_limiter.remove_resource(resource);
        st.resource_capabilities.remove(resource);
        let _ = st.ace.lock().expect("ace lock").revoke_resource(resource);
        for (_, kind) in &report.disposed {
            match kind {
                OwnedKind::EphemeralVehicle(net_id) if st.world_ops.len() < 512 => {
                    st.world_ops
                        .push(ServerWorldOp::DeleteServerVehicle { net_id: *net_id });
                }
                OwnedKind::WorldProp(net_id) if st.world_ops.len() < 512 => {
                    st.world_ops
                        .push(ServerWorldOp::DeleteWorldProp { net_id: *net_id });
                }
                OwnedKind::ServerPed(net_id) if st.world_ops.len() < 512 => {
                    st.world_ops
                        .push(ServerWorldOp::DeleteServerPed { net_id: *net_id });
                }
                _ => {}
            }
        }
        if report.released_nui_focus {
            st.nui_focus_updates.push(NuiFocusUpdate {
                resource: resource.to_owned(),
                has_focus: false,
                has_cursor: false,
            });
            st.nui_keep_input_updates.push(NuiFocusKeepInputUpdate {
                resource: resource.to_owned(),
                keep_input: false,
            });
        }
        report
    }

    fn log(&self, resource: &str, message: &str) {
        let mut st = self.inner.lock().expect("host lock");
        if st.logs.len() >= MAX_LOGS_PER_TICK {
            return;
        }
        let clean = truncate_utf8(message, MAX_LOG_LINE_BYTES).to_owned();
        st.logs.push((resource.to_owned(), clean));
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}
