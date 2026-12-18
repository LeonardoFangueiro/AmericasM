//! Pure-Rust N-player multiplayer wire protocol (`LMP2` ChaCha20-Poly1305 AEAD +
//! Ed25519 identity + X25519 forward-secret handshake), State Bags, server browser/LAN
//! discovery, reliable UDP client transport, snapshot interpolation, and `multiplayer.ini`.
//!
//! Contains **zero** unsafe code and **zero** game-memory references.

#![forbid(unsafe_code)]

pub mod action_sync;
pub mod asi_sign;
pub mod browser;
pub mod client;
pub mod codec;
pub mod combat_sync;
pub mod compat;
pub mod config;
pub mod crypto;
pub mod game_weapons;
pub mod identity;
pub mod impair;
pub mod instance_state;
pub mod interp;
pub mod lmp3;
pub mod net_timeline;
pub mod ped_catalog;
pub mod player_block;
pub mod presentation;
pub mod quant;
pub mod reliability;
pub mod script_audio;
pub mod server_info;
pub mod shared_npc;
pub mod staff;
pub mod spawn_control;
pub mod state_bag;
pub mod sync;
pub mod types;
pub mod explosion_sync;
pub mod facet;
pub mod vehicle_condition;
pub mod vehicle_deform;
pub mod vehicle_ext;
pub mod vehicle_shot;
pub mod weapon_drops;

pub use action_sync::{
    ActionSyncError, ENTITY_ATTACHMENT_EDGE_WIRE_SIZE, EntityAttachmentEdge, HitReaction,
    MAX_ACTION_COORD_ABS, MAX_ATTACHMENT_OFFSET_M, MAX_EXPLOSION_CAMERA_SHAKE,
    MAX_EXPLOSION_DAMAGE_SCALE, MAX_EXPLOSION_RADIUS_M, MAX_EXPLOSION_TYPE, MAX_HIT_IMPULSE_ABS,
    MAX_LANDING_GEAR_STATE, MAX_PROJECTILE_FUSE_MS, MAX_PROJECTILE_SPEED_MPS, MAX_ROOF_STATE,
    PedActionFlags, PedActionStateV2, SYNCED_EXPLOSION_WIRE_SIZE, SYNCED_PROJECTILE_WIRE_SIZE,
    SyncedExplosionEvent, SyncedProjectileEvent, TRAFFIC_LIGHT_CYCLE_MS, TRAFFIC_LIGHT_GREEN_MS,
    TRAFFIC_LIGHT_YELLOW_MS, TrafficLightPhase, VEHICLE_PHYSICS_V2_WIRE_SIZE,
    VehiclePhysicsStateV2, dequantize_q8, quantize_q8, vehicle_light_flags, vehicle_siren,
};
pub use asi_sign::{
    ASI_RELEASE_DOMAIN, AsiReleaseSignature, AsiSignError, MAX_ASI_FILENAME_LEN,
    MAX_ASI_SIDECAR_BYTES, MAX_ASI_VERSION_LEN, asi_release_transcript, sign_asi_bytes,
    sign_asi_file, verify_asi_bytes, verify_asi_file_with_sidecar,
};
pub use browser::{
    DEFAULT_MASTERLIST_PORT, HEARTBEAT_MAX_SKEW_SECS, LanServerEntry, MAX_SERVER_DESCRIPTION_CHARS,
    MAX_SERVER_DISCORD_URL_LEN, MAX_SERVER_IMAGE_URL_LEN, MAX_SERVER_WEBSITE_URL_LEN,
    ServerListing, ServerLocale, ServerMetadata, ServerPrivacy,
    SignedHeartbeat, discover_lan_servers, normalize_language_tag, parse_server_locale,
    encode_server_listings_json, encode_server_listings_json_verified,
    encode_server_listings_json_with, parse_server_listings_json,
    parse_server_listings_with_links,
    parse_verified_endpoints_json, sanitize_discord_invite_url,
    sanitize_https_public_url, sanitize_server_description,
};
pub use client::{
    ClientEvent, ClientSession, ClientSummary, ClientTransport, ConnectionStatus,
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_IDLE_TIMEOUT, InterpStats, MAX_REMOTE_PLAYERS, PollOutput,
    TransportError, WorldSyncEvent, normalize_server_endpoint,
};
pub use codec::{
    CodecError, DecodedPacket, MAX_COMPACT_STATES_PER_PACKET, MAX_COMPACT_VEHICLES_PER_PACKET,
    MAX_STATE_BAGS_PER_BATCH, SkippedPacket, append_compact_player_state_wire,
    append_compact_player_state_wire_v3, append_compact_vehicle_state_wire,
    append_player_state_wire, begin_compact_state_snapshot, begin_compact_state_snapshot_v3,
    begin_compact_vehicle_snapshot, decode_packet, decode_packet_compat, encode_ack_only_into,
    encode_packet, encode_packet_into, encode_reliable_msg_into, encode_state_snapshot_into,
    encode_state_snapshot_preencoded_into, encode_vehicle_snapshot_indexed_into,
    encode_vehicle_snapshot_into, encode_voice_frame_into, estimate_state_bag_delta_wire_len,
    finish_compact_snapshot_packet, pack_pos_compact_7b, pack_pos_submm_10b, pack_quat35_5b,
    patch_packet_header_in_place, reliable_tag_known, undecodable_reliable_header,
    unpack_pos_compact_7b, unpack_pos_submm_10b, unpack_quat35_5b, unreliable_tag_known,
};
pub use codec::{append_vehicle_inputs_ext, vehicle_inputs_ext_len};
pub use compat::{
    BUILD_INFO_MAGIC, BuildInfo, CompatReport, EVENT_COMPAT_BUILD, FORK_ID, HOST_ENV,
    MAX_BUILD_INFO_LEN, MAX_BUILD_INFO_STR_LEN, WIRE_SCHEMA_REV, WIRE_SCHEMA_REV_TOLERANT,
    host_runtime_name, local_host_runtime,
};
pub use config::{DEFAULT_PUBLIC_MASTERLIST_URL, MpConfig, parse_u64_hex_or_dec};
pub use crypto::{
    COOKIE_EPOCH_SECS, CryptoError, DEFAULT_GAME_BUILD_HASH, KnownServerMeta, KnownServersStore,
    LMP2_DATA_HEADER_SIZE, LMP2_MAGIC, LMP2_TAG_SIZE, LMP2_VERSION, Lmp2Frame,
    MAX_WIRE_PACKET_SIZE, MIN_DISCOVER_FRAME_BYTES, RELEASE_VERSION, ReplayWindow,
    ServerHandshakeContext, ServerHandshakeResult, SessionCipher, TofuError, TofuOutcome,
    client_finish_handshake, decode_ed25519_pubkey_hex, encode_client_auth,
    encode_client_auth_with_reconnect_token, encode_client_hello,
    encode_discover_request, encode_discover_response, encode_ed25519_pubkey_hex,
    encode_handshake_reject, encode_server_challenge, encode_server_hello, generate_random_8,
    generate_x25519_keypair, handshake_transcript_hash, handshake_transcript_hash_with_context,
    parse_client_auth_reconnect_token, parse_lmp2_frame, server_hello_digest,
};
pub use identity::{
    IDENTITY_PREFIX, IdentityError, PlayerIdentity, PlayerIdentityId, verify_ed25519_strict,
};
pub use impair::{
    DEFAULT_IMPAIR_MTU, ImpairedUdpSocket, ImpairmentStats, NetImpairmentConfig, WanImpairmentProxy,
};
pub use interp::{
    DEFAULT_INTERP_DELAY_MS, DEFAULT_SNAPSHOT_INTERVAL_MS, InterpolatedState, MAX_EXTRAPOLATION_MS,
    RemotePlayer, lerp_angle,
};
pub use lmp3::{
    EVENT_LMP3_BAG_PRUNE, EVENT_LMP3_ENTITY_SPAWN_ACK, EVENT_LMP3_OWNERSHIP_EPOCH,
    EVENT_LMP3_RECONNECT_TOKEN, EVENT_LMP3_SERVER_RESTARTING, EVENT_LMP3_VEHICLE_EPOCH_UPDATE,
    LMP3_CAP_TLV_LEN, LMP3_CAP_TLV_MAGIC, LMP3_RECONNECT_TOKEN_TRAILER_MAGIC, LMP3_VERSION,
    Lmp3Capabilities,
    MAX_BAG_PRUNE_TARGETS_PER_EVENT, MAX_ENTITY_SPAWN_ACKS_PER_EVENT,
    MAX_RECONNECT_TOKEN_IDENTITY_LEN, MAX_SERVER_RESTART_REASON_LEN, OwnershipEpochWire,
    ProtocolNegotiation, RECONNECT_TOKEN_DOMAIN, ReconnectPriorityToken, ServerRestarting,
    VehicleEpochUpdateWire, decode_capability_tlv, decode_entity_spawn_ack_payload,
    decode_scoped_bag_prune_payload, encode_capability_tlv, encode_entity_spawn_ack_payloads,
    encode_scoped_bag_prune_payloads, negotiate_capabilities, negotiate_protocol,
};
pub use vehicle_ext::{
    EVENT_LMP3_VEHICLE_EXT, MAX_VEHICLE_PLATE_LEN, VehicleExtendedDelta, VehicleExtendedState,
    VehicleLookRecipe, normalize_rage9_vehicle_health, sanitize_vehicle_plate, veh_ext_dirty,
};
pub use weapon_drops::{
    DEFAULT_WEAPON_DROP_EXPIRY_SECS, DEFAULT_WEAPON_DROP_PROP_MODEL_NAME,
    EVENT_WEAPON_DROP_REMOVE, EVENT_WEAPON_DROP_REQUEST, EVENT_WEAPON_DROP_SPAWN,
    EVENT_WEAPON_DROP_SYNC, EVENT_WEAPON_PICKUP_DENIED, EVENT_WEAPON_PICKUP_REQUEST,
    MAX_WEAPON_DROP_AMMO,
    MAX_WEAPON_DROP_ATTACHMENTS, MAX_WEAPON_DROP_SYNC_CHUNK_BYTES, MIN_WEAPON_DROP_EXPIRY_SECS,
    WEAPON_DROP_TAG_DIST_M, WEAPON_DROP_WIRE_VERSION, WEAPON_PICKUP_RANGE_M, WeaponDrop,
    WeaponDropRemove, WeaponDropRemoveReason, WeaponDropRequest, WeaponDropSyncChunk,
    WeaponPickupDenied, WeaponPickupDeniedReason, WeaponPickupRequest,
    default_weapon_drop_prop_model, encode_weapon_drop_sync_chunks,
    is_within_pickup_range, sanitize_attachments,
};
pub use net_timeline::{
    MAX_RELAY_EXTRAPOLATION_MS, RENDER_DELAY_MAX_MS, RENDER_DELAY_MIN_MS, RenderClock,
    SenderTimeline, angular_velocity_between, integrate_angular_velocity,
    quat_from_rotation_columns, relay_age_ms, resample_player_state, resample_vehicle_state,
};
pub use player_block::{
    BLOCK_UPDATE_WIRE_SIZE, BlockChannels, BlockError, BlockRosterPacket, BlockRosterPeer,
    BlockSyncEntry, BlockSyncPacket, BlockUpdatePacket, EVENT_PLAYER_BLOCK_ROSTER,
    EVENT_PLAYER_BLOCK_SYNC, EVENT_PLAYER_BLOCK_UPDATE, MAX_BLOCK_DISPLAY_NAME_LEN,
    MAX_BLOCK_STORE_BYTES, MAX_BLOCK_SYNC_ENTRIES_PER_PACKET, MAX_BLOCKED_PLAYERS_PER_SERVER,
    MAX_ROSTER_PEERS_PER_PACKET, MAX_TRACKED_SERVERS, MessageOrigin, OPAQUE_BLOCK_ID_BYTES,
    OPAQUE_BLOCK_ID_PREFIX, OpaqueBlockId, PLAYER_BLOCK_WIRE_VERSION, SERVER_BLOCK_SCOPE_BYTES,
    SERVER_BLOCK_SCOPE_PREFIX, ServerBlockScope, ServerBlockSecret, classify_chat_origin,
    classify_script_chat_origin, decode_block_roster, decode_block_sync, decode_block_update,
    encode_block_roster_chunks, encode_block_sync_chunks, encode_block_update,
    is_essential_channel_label, sanitize_block_display_name,
};
pub use presentation::{
    CAP_PRESENTATION_SYNC, ClientPlaybackState, DEFAULT_DRIFT_DEADBAND_MS, DEFAULT_DRIFT_MAX_SLEW,
    DEFAULT_DRIFT_SNAP_MS, DriftCorrectionConfig, EVENT_PRESENTATION_SYNC, LateArrivalPolicy,
    MAX_ACTIVE_CLIENT_PRESENTATIONS, MAX_CLIENT_PRESENTATION_TOMBSTONES,
    MAX_PENDING_REORDER_CONTROLS, MAX_PRESENTATION_META_LEN, MAX_PRESENTATION_TAG_LEN,
    MAX_PRESENTATION_WIRE_BYTES, PRESENTATION_RTT_WINDOW, PRESENTATION_WIRE_VERSION,
    PresentationCancelReason, PresentationCodecError, PresentationControlCaps,
    PresentationEventSpec, PresentationFrameEvent, PresentationHookSample, PresentationKind,
    PresentationPlayerStats, PresentationTimelinePlayer, PresentationWireMsg,
    evaluate_hook_sample, negotiate_presentation_capabilities, peer_supports_presentation_sync,
};
pub use quant::{
    DELTA_FRAME_HEADER_SIZE, DELTA_POS16_MAX_METERS, DeltaPos16, EntityDelta, EntityDeltaFrame,
    EntitySnapshot, MAX_ENTITIES_PER_DELTA_FRAME, QuantError, UNCOMPRESSED_ENTITY_WIRE_SIZE,
    encode_uncompressed_snapshot_frame, entity_dirty, pack_quat_40, pack_vel_16,
    quat_angular_error_rad, unpack_quat_40, unpack_vel_16,
};
pub use reliability::{
    DEFAULT_RESEND_INTERVAL, MAX_IN_FLIGHT, MAX_IN_FLIGHT_BYTES, MAX_RETRANSMITS_PER_TICK,
    ReliableChannel, ReliableError,
};
pub use script_audio::{
    EVENT_SCRIPT_AUDIO, EVENT_SERVER_PED_DAMAGE, MAX_SCRIPT_AUDIO_FADE_SECS, MAX_SCRIPT_AUDIO_STR,
    ScriptAudioCmd,
};
pub use server_info::{
    MAX_SERVER_INFO_PLAYER_NAME_LEN, MAX_SERVER_INFO_PLAYERS, MAX_SERVER_INFO_RESOURCE_NAME_LEN,
    MAX_SERVER_INFO_RESOURCES, ReportedResource, SERVER_INFO_MIN_INTERVAL_SECS,
    SERVER_INFO_REFRESH_SECS, ServerInfoReport, is_valid_resource_name,
};
pub use shared_npc::{
    EVENT_LMP3_NPC_ASSIGN, EVENT_LMP3_NPC_DAMAGE, EVENT_LMP3_NPC_DESPAWN, LocalNpcBatch,
    LocalNpcEntry, MAX_NPC_ASSIGNS_PER_EVENT, MAX_NPC_COORD_ABS, MAX_NPC_DESPAWNS_PER_EVENT,
    MAX_NPC_SPEED_MPS, MAX_NPCS_PER_LOCAL_BATCH, MAX_NPCS_PER_SNAPSHOT_PACKET,
    MAX_OWNED_NPCS_PER_PLAYER, NpcAssignment, NpcDamageWire, SHARED_NPC_MIGRATION_HYSTERESIS_M,
    SHARED_NPC_OWNER_STALE_SECS,
    SHARED_NPC_SCOPE_RADIUS_M, SharedNpcState, decode_npc_assignments, decode_npc_despawns,
    encode_npc_assignments, encode_npc_despawns, npc_flags, npc_vel_is_nonzero,
    pack_npc_heading_i16, pack_npc_pos_9b, pack_npc_vel_6b, unpack_npc_heading_i16,
    unpack_npc_pos_9b, unpack_npc_vel_6b,
};
pub use state_bag::{
    BagTarget, BagValue, MAX_BAG_BYTES_LEN, MAX_BAG_KEY_LEN, MAX_BAG_STR_LEN,
    MAX_CLIENT_BAG_VALUE_BYTES, MAX_CLIENT_KEYS_PER_PLAYER, MAX_CLIENT_STATE_BAG_ENTRIES,
    MAX_STATE_BAG_ENTRIES, StateBagDelta, StateBagError, StateBagStore,
};
pub use sync::{
    AnimSync, AppearanceSetting, CharacterAppearance, CharacterCreateRequest, CharacterResult, DamageAck, DoorState,
    MAX_VEHICLE_SEATS, MAX_VEHICLES_PER_SNAPSHOT_PACKET, MAX_VOICE_PAYLOAD_BYTES,
    OwnershipTransfer, PlayerDied, ServerRespawn, ShopAppearanceRequest, ShopKind, ShopZone,
    VehicleInputs, VehicleState, VoiceFrame, VoiceRange, WeaponFireEvent, WorldEnvState,
    vehicle_flags,
};
pub use types::{
    BotMode, DEFAULT_MAX_PLAYERS, DEFAULT_PORT, EVENT_ADMIN_BOT_ADD, EVENT_ADMIN_BOT_CLEAR,
    EVENT_VEHICLE_REMOVED, EventTarget, ForceTeleport, HIGH_DEFAULT_MAX_PLAYERS,
    MAX_ALLOWED_PLAYERS, MAX_EVENT_PAYLOAD_LEN, MAX_MANIFEST_FILES_PER_PACKET,
    MAX_MANIFEST_PATH_LEN, MAX_MANIFEST_RESOURCE_LEN, MAX_PACKET_SIZE, MAX_PEERS_IN_WELCOME,
    MAX_RESOURCES_IN_WELCOME, MAX_STATES_PER_SNAPSHOT_PACKET, MAX_STRING_LEN,
    MAX_VEHICLES_REMOVED_PER_EVENT, MIN_SUPPORTED_PROTOCOL_VERSION, NPC_MODELS, NetEntityId,
    PACKET_HEADER_SIZE, PLAYER_STATE_WIRE_SIZE, PROTOCOL_MAGIC, PROTOCOL_VERSION, Packet,
    PacketHeader, PacketPayload, PeerInfo, PlayerId, PlayerState, ReliableLane, ReliableMsg,
    ResourceManifestFile, ResourceManifestPacket, STANDARD_DEFAULT_MAX_PLAYERS,
    STORY_SWITCHES_BAG_KEY, ServerInfo, ServerProfile, SpDisableSwitches, UnreliableMsg,
    decode_admin_bot_add, decode_vehicle_removed, encode_admin_bot_add, encode_vehicle_removed,
    header_flags, hidden_from_others, npc_model_for_index, npc_model_name, player_flags,
    protocol_version_supported,
};

/// Where the Character Creator stands a new player's ped while they make their character:
/// standing position and heading in radians, measured in-game in a bright, quiet spot with room
/// for the Creator camera. The client moves the ped there and back; the server accepts those two
/// moves for players without a finished character. `None` keeps the ped where it spawned.
///
/// A downtown rooftop (roof at z 81.21, ped stands 1.05 m above it), facing the camera with the
/// skyline behind. Picked in game on 2026-12-11 from four rooftops and the old Harbor courtyard:
/// open roof, front-lit at the Creator's fixed 1 PM. The first pick 8 m north-east had a roof
/// duct between camera and ped once the roof fully streamed in; this spot has 10 m of open roof.
pub const CREATOR_STAGE: Option<([f32; 3], f32)> =
    Some(([-822.0, -676.0, 82.26], std::f32::consts::PI));

/// How close to [`CREATOR_STAGE`] a position counts as on the stage, across the ground.
pub const CREATOR_STAGE_RADIUS_M: f32 = 6.0;

/// How far above or below [`CREATOR_STAGE`] a position still counts as on the stage. The first
/// position the game reports after the move can still carry the old height for a frame (seen
/// live on 2026-12-11: z 66.7 under the rooftop stage at 82.3, which the anticheat snapped back).
pub const CREATOR_STAGE_HEIGHT_M: f32 = 30.0;

/// Where a new character lands after pressing Create: the sidewalk outside the airport
/// terminal's E1 entrance doors, under the canopy, clear of the road and the canopy columns.
/// Tested in game on 2026-12-11: the ped stands at z 10.19 (sidewalk 9.14). Heading 0 faces
/// north along the terminal front with the doors on the left; a freshly unfrozen ped turns back
/// to that heading anyway, so another heading would show as a spin on arrival.
/// A server that sets its own join spawn (spawnmanager `/setdefaultspawn` or `amspawn_default`)
/// lands new characters there instead. `None` returns them to where the Creator opened.
pub const NEW_CHARACTER_SPAWN: Option<([f32; 3], f32)> = Some(([-2309.5, -718.0, 10.25], 0.0));

/// Landing spots around [`NEW_CHARACTER_SPAWN`] as (east, north) offsets in metres, so new
/// players who press Create at the same time do not land inside each other (seen live on
/// 2026-12-11). They lie between the canopy columns (east) and the terminal glass (west), 1.5 m
/// apart, all north of the first spot: south of it are the entrance doors, where a player put
/// 1.5 m west and 1.5 m south was pushed up onto the door canopy (z 15.6) live. The client moves
/// a player who still ends up on top of something to [`NEW_CHARACTER_SPAWN`] itself.
pub const NEW_CHARACTER_SLOTS: [[f32; 2]; 6] = [
    [0.0, 0.0],
    [-1.5, 0.0],
    [0.0, 1.5],
    [-1.5, 1.5],
    [0.0, 3.0],
    [-1.5, 3.0],
];

/// Where a new character with player id `player_slot` lands after Create: a spot from
/// [`NEW_CHARACTER_SLOTS`] around [`NEW_CHARACTER_SPAWN`].
pub fn new_character_landing(player_slot: u16) -> Option<([f32; 3], f32)> {
    NEW_CHARACTER_SPAWN.map(|(base, heading)| {
        let o = NEW_CHARACTER_SLOTS[usize::from(player_slot) % NEW_CHARACTER_SLOTS.len()];
        ([base[0] + o[0], base[1] + o[1], base[2]], heading)
    })
}

/// Whether `pos` is on the Character Creator stage.
pub fn on_creator_stage(pos: [f32; 3]) -> bool {
    CREATOR_STAGE.is_some_and(|(stage, _)| {
        let d = [pos[0] - stage[0], pos[1] - stage[1], pos[2] - stage[2]];
        d[0] * d[0] + d[1] * d[1] <= CREATOR_STAGE_RADIUS_M * CREATOR_STAGE_RADIUS_M
            && d[2].abs() <= CREATOR_STAGE_HEIGHT_M
    })
}

/// Where a client first spawns after the save-free boot (Starlet Motel parking lot). Clients
/// spread around it by up to 2 m.
pub const BOOT_SPAWN_POS: [f32; 3] = [-5351.0, 3492.5, 66.8];

/// How far across the ground from [`BOOT_SPAWN_POS`] still counts as the spawn spot.
pub const BOOT_SPAWN_RADIUS_M: f32 = 6.0;

/// Watch for delayed map collision from the first movement sample, not the handshake.
pub const SPAWN_LANDING_HOLD: std::time::Duration = std::time::Duration::from_secs(30);

/// Horizontal footprint of the initial spawn, including players below ground.
pub fn near_boot_spawn(pos: [f32; 3]) -> bool {
    let (dx, dy) = (pos[0] - BOOT_SPAWN_POS[0], pos[1] - BOOT_SPAWN_POS[1]);
    dx * dx + dy * dy <= BOOT_SPAWN_RADIUS_M * BOOT_SPAWN_RADIUS_M
}

/// Whether a move from `from` to `to` puts a player who fell under the boot spawn spot back
/// onto it. The ground there can stream in after the ped is placed, so the ped can drop
/// through it; the client then lifts it straight back up, which is not a teleport.
pub fn boot_spawn_recovery(from: [f32; 3], to: [f32; 3]) -> bool {
    near_boot_spawn(from)
        && near_boot_spawn(to)
        && from[2] < BOOT_SPAWN_POS[2] - 3.0
        && (to[2] - BOOT_SPAWN_POS[2]).abs() <= 3.0
}

#[cfg(test)]
mod landing_tests {
    use super::*;

    #[test]
    fn a_ped_lifted_back_onto_the_boot_spawn_is_a_recovery() {
        let fell = [-5352.7, 3491.5, 16.6];
        let back = [-5352.7, 3491.5, 66.8];
        assert!(boot_spawn_recovery(fell, back));
        assert!(!boot_spawn_recovery(back, fell));
        assert!(!boot_spawn_recovery(fell, [-5352.7, 3491.5, 120.0]));
        assert!(!boot_spawn_recovery([-5300.0, 3491.5, 16.6], back));
        assert!(!boot_spawn_recovery([-5352.7, 3491.5, 65.0], back));
    }

    /// #164: a player still behind the loading screen, or on the Creator stage, is left out
    /// of everyone else's world; walking about in it, they show.
    #[test]
    fn loading_players_are_hidden_from_others() {
        let street = [100.0, 200.0, 30.0];
        assert!(!hidden_from_others(street, 0));
        assert!(!hidden_from_others(street, player_flags::SPRINTING));
        assert!(hidden_from_others(street, player_flags::LOADING));
        assert!(hidden_from_others(street, player_flags::LOADING | player_flags::IN_VEHICLE));
        assert_eq!(player_flags::LOADING & player_flags::ACTIONS, 0);
        assert!(hidden_from_others(street, player_flags::STAFF_HIDDEN));
        assert_eq!(player_flags::STAFF_HIDDEN & (player_flags::ACTIONS | player_flags::LOADING), 0);
    }

    #[test]
    fn new_character_landings_are_apart_and_near_the_spawn() {
        let Some((base, _)) = NEW_CHARACTER_SPAWN else {
            return;
        };
        let spots: Vec<[f32; 3]> = (0..NEW_CHARACTER_SLOTS.len() as u16)
            .map(|i| new_character_landing(i).unwrap().0)
            .collect();
        for (i, a) in spots.iter().enumerate() {
            assert!(!on_creator_stage(*a));
            let d = ((a[0] - base[0]).powi(2) + (a[1] - base[1]).powi(2)).sqrt();
            assert!(d <= 3.5, "slot {i} is {d} m from the spawn");
            for b in &spots[i + 1..] {
                let d = ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt();
                assert!(d >= 1.4, "two landing slots are {d} m apart");
            }
        }
        assert_eq!(
            new_character_landing(NEW_CHARACTER_SLOTS.len() as u16).map(|l| l.0),
            Some(spots[0])
        );
    }
}
