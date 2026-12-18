//! Multi-client end-to-end soak, chaos, and Admin REST API hardening tests for `americasm-server`.
//!
//! Spawns 24 real `ClientTransport` instances over loopback UDP with full LMP2 AEAD encryption,
//! exercises RP character locking, adversarial spoofing/anticheat, 6-DOF vehicle ownership
//! migration, chat + proximity/radio voice, live Lua 5.4 resource hot-reload, persistent
//! `identity.key` disconnect/reconnect, and verifies 0 panics, 0 dropped peers, 0 invisible
//! players, bounded queues, and consistent State Bags + `characters.json`.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use americasm_proto::{
    AnimSync, BagTarget, BagValue, CharacterAppearance, CharacterCreateRequest, ClientEvent,
    ClientTransport, ConnectionStatus, NetEntityId, PlayerId, PlayerIdentity, PlayerState,
    ServerProfile, ShopAppearanceRequest, ShopKind, VehicleState, VoiceFrame, VoiceRange,
    WeaponFireEvent, WorldSyncEvent,
};
use americasm_server::{
    CREATOR_ROUTING_BUCKET_BASE, CharacterStore, DEFAULT_ROUTING_BUCKET, EVENT_SERVER_POLICY,
    RateLimitPolicy, Server, ServerCommand, ServerConfig, admin_http_request,
};

mod common;

const NUM_CLIENTS: usize = 24;
const PED_MODEL_BASE: u64 = 0x0000_0000_0000_1001;
const SPOOF_MODEL: u64 = 0xdead_beef_cafe_babe;
const WEAPON_PISTOL: u32 = 0x1b06_d571;

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("cta_{tag}_{}_{}", std::process::id(), nanos));
    let _ = fs::create_dir_all(&dir);
    dir
}

fn write_soak_resource(res_root: &Path, version_str: &str) {
    let mod_dir = res_root.join("cta-soak-mod");
    fs::create_dir_all(mod_dir.join("shared")).expect("create shared");
    fs::create_dir_all(mod_dir.join("server")).expect("create server");
    fs::create_dir_all(mod_dir.join("client")).expect("create client");

    fs::write(
        mod_dir.join("resource.toml"),
        r#"[resource]
name = "cta-soak-mod"
version = "1.0.0"
author = "CTA"
dependencies = []

[scripts]
shared = ["shared/config.lua"]
server = ["server/main.lua"]
client = ["client/main.lua"]
"#,
    )
    .expect("write resource.toml");

    fs::write(
        mod_dir.join("shared/config.lua"),
        format!("SoakCfg = {{ version = '{version_str}' }}\n"),
    )
    .expect("write shared/config.lua");

    fs::write(
        mod_dir.join("server/main.lua"),
        r#"GlobalState.soak_version = SoakCfg.version
RegisterNetEvent("soak:ping", function(tag)
    TriggerClientEvent("soak:pong", source, SoakCfg.version .. ":" .. tostring(tag))
end)
"#,
    )
    .expect("write server/main.lua");

    fs::write(
        mod_dir.join("client/main.lua"),
        format!("-- client soak script {version_str}\n"),
    )
    .expect("write client/main.lua");
}

/// Scales single-IP loopback rate buckets for 24 concurrent clients sharing `127.0.0.1`
/// while preserving all per-client anticheat, strike, RP-lock, and AEAD checks.
fn loopback_soak_rate_policy() -> RateLimitPolicy {
    RateLimitPolicy {
        handshake_burst: 256.0,
        handshakes_per_sec: 128.0,
        packet_burst: 12_000.0,
        packets_per_sec: 8_000.0,
        ..RateLimitPolicy::default()
    }
}

fn step_all(
    server: &mut Server,
    clients: &mut [ClientTransport],
    rounds: usize,
    sleep_ms: u64,
    out_events: &mut [Vec<ClientEvent>],
    out_world: &mut [Vec<WorldSyncEvent>],
    out_voice: &mut [Vec<VoiceFrame>],
) {
    for _ in 0..rounds {
        server.step(Instant::now());
        for (i, c) in clients.iter_mut().enumerate() {
            let poll = c.poll();
            if i < out_events.len() {
                out_events[i].extend(poll.events);
            }
            if i < out_world.len() {
                out_world[i].extend(c.drain_world_events());
            }
            if i < out_voice.len() {
                out_voice[i].extend(c.drain_voice_frames());
            }
        }
        server.step(Instant::now());
        if sleep_ms > 0 {
            thread::sleep(Duration::from_millis(sleep_ms));
        }
    }
}

fn make_character_appearance(idx: usize) -> CharacterAppearance {
    CharacterAppearance {
        first_name: format!("Player{idx:02}"),
        last_name: "Harbor".to_owned(),
        // A listed character (the server refuses others), a different one per player.
        ped_model: americasm_proto::ped_catalog::PED_MODELS
            [idx % americasm_proto::ped_catalog::PED_MODELS.len()]
        .key,
        hair_style: (idx % 12) as u16,
        hair_color: (idx % 8) as u8,
        beard_style: 0,
        top_drawable: (10 + idx) as u16,
        top_texture: (idx % 4) as u8,
        pants_drawable: 5,
        pants_texture: 1,
        shoes_drawable: 3,
        shoes_texture: 0,
        accessories_drawable: 0,
        accessories_texture: 0,
        hat: 0,
        glasses: 0,
        undershirt: 0,
        outfit: 0,
        settings: Vec::new(),
    }
}

fn initial_pos(idx: usize) -> [f32; 3] {
    // Spread across Near (0..120m), Mid (120..350m), and Far (>400m) tiers!
    match idx % 3 {
        0 => [10.0 + (idx as f32) * 2.0, 15.0, 20.0],
        1 => [180.0 + (idx as f32) * 3.0, 40.0, 20.0],
        _ => [460.0 + (idx as f32) * 4.0, -120.0, 20.0],
    }
}

#[test]
fn soak_24_clients_chaos_and_stability() {
    let tmp = unique_temp_dir("soak24");
    let res_root = tmp.join("resources");
    let chars_path = tmp.join("characters.json");
    let econ_path = tmp.join("economy.json");
    let audit_path = tmp.join("admin_audit.jsonl");
    let keys_dir = tmp.join("keys");
    fs::create_dir_all(&keys_dir).expect("create keys dir");
    write_soak_resource(&res_root, "v1");

    let admin_token = "soak-secret-token-2026";
    let mut server = Server::bind(ServerConfig {
        name: "Harbor 24p Soak".to_owned(),
        bind: "127.0.0.1:0".to_owned(),
        profile: ServerProfile::High,
        max_players: 64,
        tick_rate_hz: 50,
        client_timeout_ms: 15_000,
        resources_dir: res_root.clone(),
        ensured_resources: vec!["cta-soak-mod".to_owned()],
        characters_path: Some(chars_path.clone()),
        economy_path: Some(econ_path),
        admin_audit_path: Some(audit_path.clone()),
        admin_api_token: Some(admin_token.to_owned()),
        admin_api_bind: "127.0.0.1:0".to_owned(),
        enable_anticheat: true,
        rate_limit: loopback_soak_rate_policy(),
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    })
    .expect("bind soak server");

    let udp_addr = server.local_addr().to_string();
    let api_addr = server.admin_http_addr().expect("admin API bound");

    // ---------------------------------------------------------------------
    // Phase 1: 24 concurrent real ClientTransport instances over LMP2 AEAD.
    // ---------------------------------------------------------------------
    let mut key_paths: Vec<PathBuf> = Vec::with_capacity(NUM_CLIENTS);
    let mut expected_cta_ids: Vec<String> = Vec::with_capacity(NUM_CLIENTS);
    let mut clients: Vec<ClientTransport> = Vec::with_capacity(NUM_CLIENTS);

    for i in 0..NUM_CLIENTS {
        let kp = keys_dir.join(format!("client_{i:02}.key"));
        let ident = PlayerIdentity::load_or_generate(&kp).expect("create persistent identity.key");
        expected_cta_ids.push(ident.id().as_str().to_owned());
        key_paths.push(kp);

        let mut c = ClientTransport::new();
        c.set_identity(ident);
        c.set_timeouts(Duration::from_secs(10), Duration::from_secs(15));
        c.connect(&udp_addr, format!("Soak{i:02}"), PED_MODEL_BASE + i as u64)
            .expect("client connect");
        clients.push(c);
    }

    let mut evs: Vec<Vec<ClientEvent>> = vec![Vec::new(); NUM_CLIENTS];
    let mut world_evs: Vec<Vec<WorldSyncEvent>> = vec![Vec::new(); NUM_CLIENTS];
    let mut voice_evs: Vec<Vec<VoiceFrame>> = vec![Vec::new(); NUM_CLIENTS];

    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        step_all(
            &mut server,
            &mut clients,
            2,
            5,
            &mut evs,
            &mut world_evs,
            &mut voice_evs,
        );
        if clients
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected)
        {
            break;
        }
    }

    assert_eq!(server.stats().real_players, NUM_CLIENTS);
    for (i, c) in clients.iter().enumerate() {
        assert_eq!(
            c.status(),
            ConnectionStatus::Connected,
            "client {i} failed to connect"
        );
        assert!(c.is_encrypted(), "client {i} MUST use LMP2 AEAD encryption");
        assert!(c.local_player_id().is_some());
    }

    // Send initial positions so every client has authoritative state & enters the spatial grid.
    for (i, c) in clients.iter_mut().enumerate() {
        let pid = c.local_player_id().expect("pid");
        c.send_local_state(&PlayerState {
            player_id: pid,
            pos: initial_pos(i),
            heading: 0.5,
            ped_model: PED_MODEL_BASE + i as u64,
            ..PlayerState::default()
        })
        .expect("send initial state");
    }
    step_all(
        &mut server,
        &mut clients,
        10,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );

    // ---------------------------------------------------------------------
    // Phase 2: All 24 clients create & permanently lock their RP characters.
    // ---------------------------------------------------------------------
    for (i, c) in clients.iter_mut().enumerate() {
        c.send_character_create(&CharacterCreateRequest {
            appearance: make_character_appearance(i),
        })
        .expect("send CharacterCreate");
    }
    step_all(
        &mut server,
        &mut clients,
        12,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );

    for (i, c) in clients.iter().enumerate() {
        assert!(
            c.character_locked(),
            "client {i} character must be RP-locked"
        );
        let app = c.character().expect("client character cached");
        assert_eq!(app.first_name, format!("Player{i:02}"));
    }

    // ---------------------------------------------------------------------
    // Phase 3: Adversarial Spoofing & Anticheat Chaos.
    // ---------------------------------------------------------------------
    for w in &mut world_evs {
        w.clear();
    }

    // 3a. Client 0 tries spoofed SetModel after RP lock -> MUST be ignored/kept locked.
    clients[0]
        .send_set_model(SPOOF_MODEL)
        .expect("send spoofed SetModel");

    // 3b. Client 1 tries ShopAppearance while FAR outside downtown_clothing_1 -> MUST reject!
    clients[1]
        .send_shop_appearance(&ShopAppearanceRequest {
            shop_id: "downtown_clothing_1".to_owned(),
            kind: ShopKind::Clothing,
            hair_style: None,
            hair_color: None,
            beard_style: None,
            top_drawable: Some(99),
            top_texture: Some(2),
            pants_drawable: None,
            pants_texture: None,
            shoes_drawable: None,
            shoes_texture: None,
            accessories_drawable: None,
            accessories_texture: None,
            hat: None,
            glasses: None,
            undershirt: None,
            outfit: None,
        })
        .expect("send out-of-range shop req");

    // 3c. Client 2 fires an UNOWNED weapon at Client 3 -> MUST be rejected (not owned in EconomyStore)!
    let p2_id = clients[2].local_player_id().expect("p2");
    let p3_id = clients[3].local_player_id().expect("p3");
    clients[2]
        .send_weapon_fire(&WeaponFireEvent {
            shooter_id: p2_id,
            shot_seq: 1,
            client_time_ms: 1000,
            weapon_hash: WEAPON_PISTOL,
            origin: initial_pos(2),
            dir: [1.0, 0.0, 0.0],
            claimed_target: Some(p3_id),
            claimed_hit_pos: initial_pos(3),
            headshot: true,
        })
        .expect("send unowned weapon fire");

    // 3d. Client 4 attempts an out-of-bounds teleport -> MUST be rejected by ClientGuard!
    let p4_id = clients[4].local_player_id().expect("p4");
    clients[4]
        .send_local_state(&PlayerState {
            player_id: p4_id,
            pos: [99_999.0, -99_999.0, 9_999.0],
            heading: 0.0,
            ped_model: PED_MODEL_BASE + 4,
            ..PlayerState::default()
        })
        .expect("send OOB teleport");

    step_all(
        &mut server,
        &mut clients,
        12,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );

    // Verify 3a: Client 0's authoritative ped_model on server is still locked, NOT SPOOF_MODEL!
    let snap = server.players_snapshot();
    let p0_id = clients[0].local_player_id().expect("p0");
    let p0_snap = snap
        .iter()
        .find(|p| p.player_id == p0_id)
        .expect("p0 in snapshot");
    assert_eq!(
        p0_snap.ped_model,
        make_character_appearance(0).ped_model,
        "spoofed SetModel must be blocked"
    );

    // Verify 3b: Client 1 received rejected CharacterResult and top_drawable unchanged.
    assert!(world_evs[1].iter().any(|e| matches!(
        e,
        WorldSyncEvent::CharacterResult(r) if !r.accepted && r.locked
    )));
    assert_eq!(clients[1].character().expect("c1 char").top_drawable, 11);

    // Verify 3c: Unowned weapon fire produced NO accepted DamageAck.
    assert!(
        !world_evs[2].iter().any(|e| matches!(
            e,
            WorldSyncEvent::DamageAck(a) if a.accepted
        )),
        "unowned weapon fire must never be accepted"
    );

    // Verify 3d: Client 4's server position remained within valid world bounds (not 99,999!).
    let p4_snap = snap
        .iter()
        .find(|p| p.player_id == p4_id)
        .expect("p4 in snapshot");
    assert!(
        p4_snap.pos[0].abs() < 1_000.0 && p4_snap.pos[2].abs() < 1_000.0,
        "out-of-bounds teleport must be rejected, got {:?}",
        p4_snap.pos
    );

    // Verify 3e: Core ships zero hardcoded shop zones; explicitly registered zone accepts edit!
    assert!(
        server.character_store().shop_zones().is_empty(),
        "core server must not pre-populate hardcoded shop zones"
    );
    let c5_pos = initial_pos(5);
    server
        .character_store_mut()
        .register_shop_zone(americasm_proto::ShopZone {
            id: "soak_boutique".to_owned(),
            name: "Soak Boutique".to_owned(),
            kind: ShopKind::Clothing,
            pos: c5_pos,
            radius: 10.0,
        });
    clients[5]
        .send_shop_appearance(&ShopAppearanceRequest {
            shop_id: "soak_boutique".to_owned(),
            kind: ShopKind::Clothing,
            hair_style: None,
            hair_color: None,
            beard_style: None,
            top_drawable: Some(77),
            top_texture: Some(3),
            pants_drawable: None,
            pants_texture: None,
            shoes_drawable: None,
            shoes_texture: None,
            accessories_drawable: None,
            accessories_texture: None,
            hat: None,
            glasses: None,
            undershirt: None,
            outfit: None,
        })
        .expect("send valid shop req");
    step_all(
        &mut server,
        &mut clients,
        10,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );
    assert_eq!(
        clients[5].character().expect("c5 char").top_drawable,
        77,
        "in-zone clothing purchase must succeed"
    );

    // ---------------------------------------------------------------------
    // Phase 4: Vehicles + Ownership Migration + Chat + Voice Frames.
    // ---------------------------------------------------------------------
    for e in &mut evs {
        e.clear();
    }
    for w in &mut world_evs {
        w.clear();
    }
    for v in &mut voice_evs {
        v.clear();
    }

    // Place Client 0 and Client 3 right next to [10, 15, 20] (Client 0 is already there; Client 3 is at [16, 15, 20]).
    let veh_pos = [12.0, 15.0, 20.0];
    let p3_pos = initial_pos(3);
    assert!((p3_pos[0] - veh_pos[0]).abs() < 20.0);

    // Client 0 spawns a vehicle at veh_pos (server allocates authoritative NetEntityId).
    let veh = VehicleState {
        net_id: NetEntityId::NONE,
        owner: p0_id,
        model: 0x56c8_a5ef,
        pos: veh_pos,
        rot_quat: [0.0, 0.0, 0.0, 1.0],
        vel: [5.0, 0.0, 0.0],
        ang_vel: [0.0; 3],
        steer_angle: 0.1,
        flags: 1,
        seat_occupants: vec![(0, p0_id)],
        inputs: None,
    };
    clients[0].send_vehicle_state(&veh).expect("send veh");
    step_all(
        &mut server,
        &mut clients,
        8,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );
    let veh_net_id = server
        .entity_authority()
        .vehicles_slice()
        .first()
        .expect("server allocated vehicle")
        .net_id;

    // Client 3 (non-owner) attempts to spoof the vehicle -> MUST be rejected!
    let mut spoof_veh = veh.clone();
    spoof_veh.net_id = veh_net_id;
    spoof_veh.pos = [500.0, 500.0, 20.0];
    clients[3]
        .send_vehicle_state(&spoof_veh)
        .expect("send spoofed veh");
    step_all(
        &mut server,
        &mut clients,
        6,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );
    assert_eq!(
        server.entity_authority().owner_of(veh_net_id),
        Some(p0_id),
        "non-owner must not hijack vehicle"
    );

    // Walk Client 0 >230m away in smooth 30m steps (with >=60ms dt so anticheat allows legitimate travel!)
    // so vehicle migrates to the nearest peer (Client 3 / Client 6)!
    let mut pos0 = initial_pos(0);
    for step_i in 1..=10 {
        thread::sleep(Duration::from_millis(60));
        pos0[0] += 28.0;
        clients[0]
            .send_local_state(&PlayerState {
                player_id: p0_id,
                pos: pos0,
                heading: 0.0,
                vel: [20.0, 0.0, 0.0],
                ped_model: PED_MODEL_BASE,
                ..PlayerState::default()
            })
            .expect("walk c0 away");
        step_all(
            &mut server,
            &mut clients,
            2,
            5,
            &mut evs,
            &mut world_evs,
            &mut voice_evs,
        );
        if server.entity_authority().owner_of(veh_net_id) != Some(p0_id) {
            break;
        }
        let _ = step_i;
    }
    let new_owner = server
        .entity_authority()
        .owner_of(veh_net_id)
        .expect("vehicle still tracked");
    assert_ne!(
        new_owner, p0_id,
        "vehicle ownership must migrate away when owner moves >200m"
    );
    assert!(
        world_evs
            .iter()
            .any(|we| we.iter().any(|e| matches!(e, WorldSyncEvent::OwnershipTransfer(t) if t.net_id == veh_net_id && t.new_owner == new_owner))),
        "clients must receive OwnershipTransfer event"
    );

    // Chat + Encrypted Proximity & Radio Voice frames.
    clients[3].send_chat("Soak check 1-2-3").expect("send chat");
    // Client 3 speaks on proximity (Normal 12m); Client 6 is at [22, 15, 20] (within 6m of Client 3 [16, 15, 20]).
    clients[3]
        .send_voice_frame(&VoiceFrame {
            speaker_id: p3_id,
            seq: 1,
            codec_id: 1,
            sample_rate: 16_000,
            channels: 1,
            range: VoiceRange::Normal,
            radio_freq: 0,
            data: vec![0x5A; 48],
        })
        .expect("send proximity voice");
    step_all(
        &mut server,
        &mut clients,
        10,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );

    assert!(
        evs[6].iter().any(|e| matches!(
            e,
            ClientEvent::Chat { message, .. } if message == "Soak check 1-2-3"
        )),
        "peer must receive broadcast chat"
    );
    assert!(
        voice_evs[6]
            .iter()
            .any(|vf| vf.speaker_id == p3_id && vf.data.len() == 48),
        "nearby peer must receive proximity VoiceFrame"
    );

    // ---------------------------------------------------------------------
    // Phase 5: Live Lua 5.4 Resource `restart` Hot-Reload via Admin REST API!
    // ---------------------------------------------------------------------
    for e in &mut evs {
        e.clear();
    }
    write_soak_resource(&res_root, "v2");

    // Issue POST /v1/resource/restart from a helper thread while server steps!
    let api_handle = thread::spawn(move || {
        admin_http_request(
            api_addr,
            "POST",
            "/v1/resource/restart",
            Some(admin_token),
            Some(r#"{"resource":"cta-soak-mod"}"#),
        )
    });
    for _ in 0..30 {
        step_all(
            &mut server,
            &mut clients,
            1,
            5,
            &mut evs,
            &mut world_evs,
            &mut voice_evs,
        );
        if api_handle.is_finished() {
            break;
        }
    }
    let (st_restart, body_restart) = api_handle
        .join()
        .expect("api thread join")
        .expect("restart HTTP ok");
    assert_eq!(st_restart, 200, "restart failed: {body_restart}");
    assert!(body_restart.contains("\"ok\":true"));

    step_all(
        &mut server,
        &mut clients,
        15,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );

    // ALL 24 clients MUST remain connected (zero disconnects on hot reload!) and see v2 State Bag!
    for (i, c) in clients.iter().enumerate() {
        assert_eq!(
            c.status(),
            ConnectionStatus::Connected,
            "client {i} must not disconnect on Lua hot-reload"
        );
        assert_eq!(
            c.state_bags().get(BagTarget::Global, "soak_version"),
            Some(&BagValue::Str("v2".to_owned())),
            "client {i} must receive updated GlobalState.soak_version=v2"
        );
        assert!(
            evs[i].iter().any(|e| matches!(
                e,
                ClientEvent::NetEvent { name, .. } if name == "cta:resource_hot_reload"
            )),
            "client {i} must receive cta:resource_hot_reload event"
        );
    }

    // ---------------------------------------------------------------------
    // Phase 6: Disconnect & Reconnect 6 clients with persistent identity.key!
    // ---------------------------------------------------------------------
    for c in &mut clients[18..NUM_CLIENTS] {
        c.disconnect("planned reconnect");
    }
    step_all(
        &mut server,
        &mut clients,
        12,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );
    assert_eq!(server.stats().real_players, 18);

    // Reconnect clients 18..24 using their exact persisted `identity.key` files!
    for i in 18..NUM_CLIENTS {
        let ident = PlayerIdentity::load_or_generate(&key_paths[i]).expect("reload persistent key");
        assert_eq!(ident.id().as_str(), expected_cta_ids[i]);
        clients[i].set_identity(ident);
        clients[i]
            .connect(&udp_addr, format!("Soak{i:02}"), PED_MODEL_BASE + i as u64)
            .expect("reconnect client");
    }

    let reconn_deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < reconn_deadline {
        step_all(
            &mut server,
            &mut clients,
            2,
            5,
            &mut evs,
            &mut world_evs,
            &mut voice_evs,
        );
        if clients
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected)
        {
            break;
        }
    }
    assert_eq!(server.stats().real_players, NUM_CLIENTS);

    // Verify reconnected client 18 still has its locked character from characters.json
    // (trying to create a brand new character MUST be rejected as locked!).
    world_evs[18].clear();
    clients[18]
        .send_character_create(&CharacterCreateRequest {
            appearance: CharacterAppearance {
                first_name: "Impostor".to_owned(),
                ..make_character_appearance(18)
            },
        })
        .expect("send duplicate CharacterCreate");

    // ---------------------------------------------------------------------
    // Phase 7: Sustained tick movement -> ZERO invisible players & consistency!
    // ---------------------------------------------------------------------
    for tick in 0..25 {
        for (i, c) in clients.iter_mut().enumerate() {
            let pid = c.local_player_id().expect("pid");
            let mut p = if i == 0 { pos0 } else { initial_pos(i) };
            p[1] += (tick as f32) * 0.25;
            c.send_local_state(&PlayerState {
                player_id: pid,
                pos: p,
                heading: (tick as f32) * 0.1,
                vel: [0.0, 2.0, 0.0],
                ped_model: PED_MODEL_BASE + i as u64,
                ..PlayerState::default()
            })
            .expect("send soak state");
        }
        step_all(
            &mut server,
            &mut clients,
            2,
            10,
            &mut evs,
            &mut world_evs,
            &mut voice_evs,
        );
    }

    assert!(
        world_evs[18].iter().any(|e| matches!(
            e,
            WorldSyncEvent::CharacterResult(r) if !r.accepted && r.locked
        )),
        "reconnected persistent identity must keep locked character"
    );

    // CRITICAL INVARIANT: 0 dropped peers & 0 invisible players across ALL 24 clients!
    let all_ids: BTreeSet<PlayerId> = clients
        .iter()
        .map(|c| c.local_player_id().expect("connected pid"))
        .collect();
    assert_eq!(all_ids.len(), NUM_CLIENTS);

    for (i, c) in clients.iter().enumerate() {
        assert_eq!(c.status(), ConnectionStatus::Connected);
        let my_id = c.local_player_id().expect("my_id");
        assert_eq!(
            c.remote_players().len(),
            NUM_CLIENTS - 1,
            "ZERO invisible players violated on client {i}: saw {} / {}",
            c.remote_players().len(),
            NUM_CLIENTS - 1
        );
        for (&rid, rp) in c.remote_players() {
            assert_ne!(rid, my_id);
            assert!(all_ids.contains(&rid));
            assert_ne!(
                rp.ped_model, 0,
                "remote peer {rid} on client {i} has ped_model=0"
            );
            let st = rp
                .latest_state()
                .expect("remote peer must have received live state snapshot");
            assert!(
                st.pos.iter().all(|v| v.is_finite()),
                "non-finite remote pos on client {i}"
            );
        }
        assert_eq!(
            c.state_bags().get(BagTarget::Global, "soak_version"),
            Some(&BagValue::Str("v2".to_owned()))
        );
        assert!(c.state_bags().len() <= 4096, "StateBagStore bounded");
    }

    // Verify `characters.json` persisted on disk cleanly with all 24 locked records + shop edit!
    let reloaded = CharacterStore::load_or_empty(&chars_path);
    assert_eq!(reloaded.len(), NUM_CLIENTS);
    for (i, cta_id) in expected_cta_ids.iter().enumerate() {
        let rec = reloaded.get(cta_id).expect("persisted character record");
        assert!(rec.locked);
        assert_eq!(rec.appearance.first_name, format!("Player{i:02}"));
        if i == 5 {
            assert_eq!(rec.appearance.top_drawable, 77);
        }
    }

    // Clean up temp directory.
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn admin_rest_api_full_endpoints_and_hardening() {
    let tmp = unique_temp_dir("admin_api");
    let res_root = tmp.join("resources");
    let audit_path = tmp.join("admin_audit.jsonl");
    write_soak_resource(&res_root, "v1");

    let token = "rest-hardening-secret-99";
    let mut server = Server::bind(ServerConfig {
        name: "Admin API Hardening".to_owned(),
        bind: "127.0.0.1:0".to_owned(),
        profile: ServerProfile::High,
        max_players: 64,
        tick_rate_hz: 50,
        resources_dir: res_root,
        ensured_resources: vec!["cta-soak-mod".to_owned()],
        admin_audit_path: Some(audit_path.clone()),
        admin_api_token: Some(token.to_owned()),
        admin_api_bind: "127.0.0.1:0".to_owned(),
        ..ServerConfig::default()
    })
    .expect("bind server");

    let udp_addr = server.local_addr().to_string();
    let api_addr = server.admin_http_addr().expect("admin_http bound");

    // Connect 1 real client and lock its RP character so we can verify `/v1/players` + `/v1/announce`.
    let mut client = ClientTransport::new();
    client
        .connect(&udp_addr, "AdminObserver", PED_MODEL_BASE)
        .expect("connect");

    let mut received_chats: Vec<String> = Vec::new();
    for _ in 0..40 {
        server.step(Instant::now());
        let out = client.poll();
        for ev in out.events {
            if let ClientEvent::Chat { message, .. } = ev {
                received_chats.push(message);
            }
        }
        if client.status() == ConnectionStatus::Connected {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(client.status(), ConnectionStatus::Connected);

    client
        .send_character_create(&CharacterCreateRequest {
            appearance: make_character_appearance(0),
        })
        .expect("create char");
    for _ in 0..15 {
        server.step(Instant::now());
        let _ = client.poll();
        if client.character_locked() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(client.character_locked());

    // Open a Slowloris partial socket that sends incomplete headers and never finishes!
    let mut slowloris = TcpStream::connect(api_addr).expect("slowloris connect");
    slowloris.write_all(b"GET /v1/aud").expect("partial write");

    // Run authenticated & adversarial HTTP requests on a worker thread while server steps non-blocking.
    let worker = thread::spawn(move || {
        // 1. Multi-byte UTF-8 Authorization header MUST return 401 and NEVER panic!
        {
            let mut s = TcpStream::connect(api_addr).expect("utf8 auth conn");
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            s.write_all(
                format!(
                    "GET /v1/audit HTTP/1.1\r\nHost: {api_addr}\r\nAuthorization: \u{00e5}\u{00e4}\u{00f6}\u{00e5}\u{00e4}\u{00f6}\u{00e5}\u{00e4}\u{00f6}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .expect("write utf8 auth");
            let mut resp = String::new();
            let _ = s.read_to_string(&mut resp);
            assert!(
                resp.starts_with("HTTP/1.1 401"),
                "expected 401 on UTF-8 auth header, got: {resp}"
            );
        }

        // 2. Huge Content-Length overflow attempt MUST NOT panic and returns 413 Payload Too Large!
        {
            let mut s = TcpStream::connect(api_addr).expect("overflow conn");
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            s.write_all(
                format!(
                    "POST /v1/announce HTTP/1.1\r\nHost: {api_addr}\r\nContent-Length: 18446744073709551615\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .expect("write overflow req");
            let _ = s.shutdown(std::net::Shutdown::Write);
            let mut resp = String::new();
            let _ = s.read_to_string(&mut resp);
            assert!(
                resp.starts_with("HTTP/1.1 413") || resp.starts_with("HTTP/1.1 401"),
                "expected 413/401 on unauth overflow req, got: {resp}"
            );
        }

        // 3. GET /v1/players -> includes rp_locked:true
        let (st_pl, pl_body) =
            admin_http_request(api_addr, "GET", "/v1/players", Some(token), None)
                .expect("GET /v1/players");
        assert_eq!(st_pl, 200);
        assert!(pl_body.contains("\"rp_locked\":true"), "pl_body={pl_body}");

        // 4. POST /v1/announce -> broadcasts server announcement
        let (st_ann, ann_body) = admin_http_request(
            api_addr,
            "POST",
            "/v1/announce",
            Some(token),
            Some(r#"{"message":"Server maintenance in 5 minutes"}"#),
        )
        .expect("POST /v1/announce");
        assert_eq!(st_ann, 200, "ann_body={ann_body}");
        assert!(ann_body.contains("\"ok\":true"));

        // Empty announcement -> 400
        let (st_bad_ann, _) = admin_http_request(
            api_addr,
            "POST",
            "/v1/announce",
            Some(token),
            Some(r#"{"message":"   "}"#),
        )
        .expect("POST empty announce");
        assert_eq!(st_bad_ann, 400);

        // 5. POST /v1/resource/stop -> stops cta-soak-mod
        let (st_stop, stop_body) = admin_http_request(
            api_addr,
            "POST",
            "/v1/resource/stop",
            Some(token),
            Some(r#"{"resource":"cta-soak-mod"}"#),
        )
        .expect("POST /v1/resource/stop");
        assert_eq!(st_stop, 200, "stop_body={stop_body}");
        assert!(stop_body.contains("\"stopped\":true"));

        // 6. POST /v1/resource/start -> starts cta-soak-mod again
        let (st_start, start_body) = admin_http_request(
            api_addr,
            "POST",
            "/v1/resource/start",
            Some(token),
            Some(r#"{"resource":"cta-soak-mod"}"#),
        )
        .expect("POST /v1/resource/start");
        assert_eq!(st_start, 200, "start_body={start_body}");
        assert!(start_body.contains("\"ok\":true"));
        assert!(start_body.contains("cta-soak-mod"));

        // 7. GET /v1/resources -> running + discovered + metrics
        let (st_res, res_body) =
            admin_http_request(api_addr, "GET", "/v1/resources", Some(token), None)
                .expect("GET /v1/resources");
        assert_eq!(st_res, 200);
        assert!(res_body.contains("\"running\":[\"cta-soak-mod\"]"));
        assert!(res_body.contains("\"metrics\":["), "res_body={res_body}");

        // 8. GET /v1/audit?limit=10 -> contains announce, stop_resource, start_resource receipts
        let (st_aud, aud_body) =
            admin_http_request(api_addr, "GET", "/v1/audit?limit=10", Some(token), None)
                .expect("GET /v1/audit");
        assert_eq!(st_aud, 200, "aud_body={aud_body}");
        assert!(
            aud_body.contains("\"action\":\"announce\""),
            "aud_body={aud_body}"
        );
        assert!(
            aud_body.contains("\"action\":\"stop_resource\""),
            "aud_body={aud_body}"
        );
        assert!(
            aud_body.contains("\"action\":\"start_resource\""),
            "aud_body={aud_body}"
        );
    });

    let start = Instant::now();
    while !worker.is_finished() && start.elapsed() < Duration::from_secs(8) {
        server.step(Instant::now());
        let out = client.poll();
        for ev in out.events {
            if let ClientEvent::Chat { message, .. } = ev {
                received_chats.push(message);
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    worker.join().expect("admin API worker assertions passed");

    // Drain final announcement chat on client.
    for _ in 0..15 {
        server.step(Instant::now());
        let out = client.poll();
        for ev in out.events {
            if let ClientEvent::Chat { message, .. } = ev {
                received_chats.push(message);
            }
        }
        if received_chats
            .iter()
            .any(|m| m == "Server maintenance in 5 minutes")
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        received_chats
            .iter()
            .any(|m| m == "Server maintenance in 5 minutes"),
        "connected client must receive POST /v1/announce chat"
    );

    // Verify `admin_audit.jsonl` was written to disk cleanly.
    let audit_disk = fs::read_to_string(&audit_path).expect("read admin_audit.jsonl");
    assert!(audit_disk.contains("\"action\":\"announce\""));
    assert!(audit_disk.contains("\"action\":\"stop_resource\""));
    assert!(audit_disk.contains("\"action\":\"start_resource\""));

    drop(slowloris);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn admin_rest_api_bans_console_and_switches() {
    let tmp = unique_temp_dir("admin_2g");
    let res_root = tmp.join("resources");
    let bans_path = tmp.join("bans.json");
    let audit_path = tmp.join("admin_audit.jsonl");
    write_soak_resource(&res_root, "v1");

    let token = "webpanel-2g-secret-token";
    let mut server = Server::bind(ServerConfig {
        name: "Admin 2G Policy Server".to_owned(),
        bind: "127.0.0.1:0".to_owned(),
        profile: ServerProfile::High,
        max_players: 64,
        tick_rate_hz: 50,
        resources_dir: res_root,
        ensured_resources: vec!["cta-soak-mod".to_owned()],
        bans_path: Some(bans_path.clone()),
        admin_audit_path: Some(audit_path.clone()),
        admin_api_token: Some(token.to_owned()),
        admin_api_bind: "127.0.0.1:0".to_owned(),
        ..ServerConfig::default()
    })
    .expect("bind server");

    let udp_addr = server.local_addr().to_string();
    let api_addr = server.admin_http_addr().expect("admin_http bound");

    // Connect two clients: Alice stays connected to observe `cta:server_policy`; Bob gets banned & unbanned.
    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    alice
        .connect(&udp_addr, "Alice", PED_MODEL_BASE)
        .expect("alice connect");
    bob.connect(&udp_addr, "Bob", PED_MODEL_BASE + 1)
        .expect("bob connect");

    for _ in 0..40 {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        if alice.status() == ConnectionStatus::Connected
            && bob.status() == ConnectionStatus::Connected
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(alice.status(), ConnectionStatus::Connected);
    assert_eq!(bob.status(), ConnectionStatus::Connected);
    let bob_pid = bob.local_player_id().expect("bob pid").raw();
    let bob_cta = bob.identity_id().expect("bob cta id").as_str().to_owned();

    let bob_cta_for_worker = bob_cta.clone();
    let worker = thread::spawn(move || {
        // 1. Unauthorized GET /v1/bans & /v1/switches & POST /v1/console -> 401.
        let (st_unauth_b, _) =
            admin_http_request(api_addr, "GET", "/v1/bans", None, None).expect("unauth bans");
        assert_eq!(st_unauth_b, 401);
        let (st_unauth_s, _) =
            admin_http_request(api_addr, "GET", "/v1/switches", Some("wrong"), None)
                .expect("unauth switches");
        assert_eq!(st_unauth_s, 401);

        // 2. POST /v1/ban Bob -> GET /v1/bans lists Bob -> POST /v1/unban Bob -> GET /v1/bans empty!
        let (st_ban, ban_body) = admin_http_request(
            api_addr,
            "POST",
            "/v1/ban",
            Some(token),
            Some(&format!(
                r#"{{"player_id":{bob_pid},"reason":"chaos test"}}"#
            )),
        )
        .expect("ban bob");
        assert_eq!(st_ban, 200, "ban_body={ban_body}");

        let (st_bans, bans_body) =
            admin_http_request(api_addr, "GET", "/v1/bans", Some(token), None).expect("get bans");
        assert_eq!(st_bans, 200);
        assert!(
            bans_body.contains(&bob_cta_for_worker) && bans_body.contains("chaos test"),
            "bans_body={bans_body}"
        );

        let (st_unban, unban_body) = admin_http_request(
            api_addr,
            "POST",
            "/v1/unban",
            Some(token),
            Some(&format!(r#"{{"target":"{bob_cta_for_worker}"}}"#)),
        )
        .expect("unban bob");
        assert_eq!(st_unban, 200, "unban_body={unban_body}");
        assert!(unban_body.contains("\"removed\":true"));

        let (st_unban_again, _) = admin_http_request(
            api_addr,
            "POST",
            "/v1/unban",
            Some(token),
            Some(&format!(r#"{{"target":"{bob_cta_for_worker}"}}"#)),
        )
        .expect("unban missing");
        assert_eq!(st_unban_again, 404);

        let (st_bans_after, bans_after) =
            admin_http_request(api_addr, "GET", "/v1/bans", Some(token), None)
                .expect("get bans after unban");
        assert_eq!(st_bans_after, 200);
        assert!(!bans_after.contains(&bob_cta_for_worker));

        // 3. POST /v1/console executes safe commands and blocks `quit`/`stop` (403)!
        let (st_cmd, cmd_body) = admin_http_request(
            api_addr,
            "POST",
            "/v1/console",
            Some(token),
            Some(r#"{"command":"status"}"#),
        )
        .expect("console status");
        assert_eq!(st_cmd, 200, "cmd_body={cmd_body}");
        assert!(cmd_body.contains("\"ok\":true") && cmd_body.contains("Admin 2G Policy Server"));

        let (st_quit, quit_body) = admin_http_request(
            api_addr,
            "POST",
            "/v1/console",
            Some(token),
            Some(r#"{"command":"quit"}"#),
        )
        .expect("console quit blocked");
        assert_eq!(st_quit, 403, "quit_body={quit_body}");

        // 4. GET /v1/switches & POST /v1/switches live toggle!
        let (st_sw_get, sw_get_body) =
            admin_http_request(api_addr, "GET", "/v1/switches", Some(token), None)
                .expect("get switches");
        assert_eq!(st_sw_get, 200, "sw_get_body={sw_get_body}");
        assert!(sw_get_body.contains("\"profile\":\"high\""));
        assert!(sw_get_body.contains("\"disable_wanted\":false"));
        assert!(sw_get_body.contains("\"server_controls_population\":false"));

        let (st_sw_post, sw_post_body) = admin_http_request(
            api_addr,
            "POST",
            "/v1/switches",
            Some(token),
            Some(r#"{"disable_wanted":true,"server_controls_time_weather":true,"server_controls_population":true,"disable_sp_economy":true,"server_controls_respawn":true}"#),
        )
        .expect("post switches");
        assert_eq!(st_sw_post, 200, "sw_post_body={sw_post_body}");
        assert!(sw_post_body.contains("\"ok\":true"));
        assert!(sw_post_body.contains("\"disable_wanted\":true"));
        assert!(sw_post_body.contains("\"server_controls_population\":true"));
        assert!(sw_post_body.contains("\"disable_sp_economy\":true"));
    });

    let mut alice_events = Vec::new();
    let mut alice_world = Vec::new();
    let start = Instant::now();
    while !worker.is_finished() && start.elapsed() < Duration::from_secs(8) {
        server.step(Instant::now());
        alice_events.extend(alice.poll().events);
        alice_world.extend(alice.drain_world_events());
        let _ = bob.poll();
        thread::sleep(Duration::from_millis(5));
    }
    worker.join().expect("2G admin API assertions passed");

    // Step briefly so Alice receives `cta:server_policy` + `GlobalState.server_policy` + `WorldEnvState`.
    for _ in 0..15 {
        server.step(Instant::now());
        alice_events.extend(alice.poll().events);
        alice_world.extend(alice.drain_world_events());
        thread::sleep(Duration::from_millis(5));
    }

    assert!(server.sp_switches().disable_wanted);
    assert!(server.sp_switches().server_controls_population);
    assert!(server.sp_switches().disable_sp_economy);

    // Connected client MUST receive live `cta:server_policy` NetEvent + replicated GlobalState + WorldEnvState!
    assert!(
        alice_events.iter().any(|ev| matches!(
            ev,
            ClientEvent::NetEvent { name, payload, .. }
                if name == EVENT_SERVER_POLICY
                    && std::str::from_utf8(payload).is_ok_and(|s| s.contains("\"disable_wanted\":true"))
        )),
        "Alice must receive live cta:server_policy NetEvent"
    );
    match alice.state_bags().get(BagTarget::Global, "server_policy") {
        Some(BagValue::Str(s)) => {
            assert!(s.contains("\"disable_wanted\":true"));
            assert!(s.contains("\"server_controls_respawn\":true"));
        }
        other => panic!("expected GlobalState.server_policy Str, got {other:?}"),
    }
    assert!(
        alice.world_env().server_controls_population,
        "WorldEnvState.server_controls_population must sync live on switch toggle"
    );

    // Verify audit log recorded unban, console, console_blocked, and switches!
    let audit_disk = fs::read_to_string(&audit_path).expect("read audit");
    assert!(audit_disk.contains("\"action\":\"unban\""));
    assert!(audit_disk.contains("\"action\":\"console\""));
    assert!(audit_disk.contains("\"action\":\"console_blocked\""));
    assert!(audit_disk.contains("\"action\":\"switches\""));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn soak_64_clients_high_cap_and_reconnect_wave() {
    const CAP_CLIENTS: usize = 64;
    let tmp = unique_temp_dir("soak64");
    let res_root = tmp.join("resources");
    let keys_dir = tmp.join("keys");
    fs::create_dir_all(&keys_dir).expect("create keys dir");
    write_soak_resource(&res_root, "v1");

    let rate_limit = RateLimitPolicy {
        handshake_burst: 512.0,
        handshakes_per_sec: 256.0,
        packet_burst: 40_000.0,
        packets_per_sec: 25_000.0,
        ..RateLimitPolicy::default()
    };

    let mut server = Server::bind(ServerConfig {
        name: "Harbor 64p High Cap".to_owned(),
        bind: "127.0.0.1:0".to_owned(),
        profile: ServerProfile::High,
        max_players: CAP_CLIENTS as u16,
        tick_rate_hz: 50,
        client_timeout_ms: 20_000,
        resources_dir: res_root.clone(),
        ensured_resources: vec!["cta-soak-mod".to_owned()],
        rate_limit,
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    })
    .expect("bind 64p server");

    let udp_addr = server.local_addr().to_string();
    let mut key_paths: Vec<PathBuf> = Vec::with_capacity(CAP_CLIENTS);
    let mut clients: Vec<ClientTransport> = Vec::with_capacity(CAP_CLIENTS);
    let mut evs: Vec<Vec<ClientEvent>> = vec![Vec::new(); CAP_CLIENTS];
    let mut world_evs: Vec<Vec<WorldSyncEvent>> = vec![Vec::new(); CAP_CLIENTS];
    let mut voice_evs: Vec<Vec<VoiceFrame>> = vec![Vec::new(); CAP_CLIENTS];

    // Connect 64 real ClientTransport instances in 4 waves of 16 to avoid OS loopback UDP buffer drops.
    for wave in 0..4 {
        let start_i = wave * 16;
        let end_i = start_i + 16;
        for i in start_i..end_i {
            let kp = keys_dir.join(format!("p64_{i:02}.key"));
            let ident = PlayerIdentity::load_or_generate(&kp).expect("identity");
            key_paths.push(kp);
            let mut c = ClientTransport::new();
            c.set_identity(ident);
            c.set_timeouts(Duration::from_secs(12), Duration::from_secs(20));
            c.connect(&udp_addr, format!("SX{i:02}"), PED_MODEL_BASE + i as u64)
                .expect("connect 64p client");
            clients.push(c);
        }
        let wave_deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < wave_deadline {
            step_all(
                &mut server,
                &mut clients,
                2,
                4,
                &mut evs,
                &mut world_evs,
                &mut voice_evs,
            );
            if clients
                .iter()
                .all(|c| c.status() == ConnectionStatus::Connected)
            {
                break;
            }
        }
    }

    assert_eq!(server.stats().real_players, CAP_CLIENTS);
    for (i, c) in clients.iter().enumerate() {
        assert_eq!(
            c.status(),
            ConnectionStatus::Connected,
            "client {i} not connected"
        );
        assert!(c.is_encrypted(), "client {i} not LMP2 encrypted");
    }

    // Live Lua 5.4 hot-reload while all 64 clients are active!
    write_soak_resource(&res_root, "v2");
    server
        .restart_resource("cta-soak-mod")
        .expect("hot-reload cta-soak-mod with 64 clients");
    step_all(
        &mut server,
        &mut clients,
        10,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );

    // Reconnect wave: disconnect 8 clients (56..64), step, then reconnect with persistent keys!
    for c in &mut clients[56..CAP_CLIENTS] {
        c.disconnect("64p wave reconnect");
    }
    step_all(
        &mut server,
        &mut clients,
        10,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );
    assert_eq!(server.stats().real_players, 56);

    for i in 56..CAP_CLIENTS {
        let ident = PlayerIdentity::load_or_generate(&key_paths[i]).expect("reload key");
        clients[i].set_identity(ident);
        clients[i]
            .connect(&udp_addr, format!("SX{i:02}"), PED_MODEL_BASE + i as u64)
            .expect("reconnect wave client");
    }
    let reconn_deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < reconn_deadline {
        step_all(
            &mut server,
            &mut clients,
            2,
            4,
            &mut evs,
            &mut world_evs,
            &mut voice_evs,
        );
        if clients
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected)
        {
            break;
        }
    }
    assert_eq!(server.stats().real_players, CAP_CLIENTS);

    // Sustained movement across Near/Mid/Far tiers so Pass 2 compact snapshots propagate 63/63 peers!
    for tick in 0..30 {
        for (i, c) in clients.iter_mut().enumerate() {
            let pid = c.local_player_id().expect("pid");
            let mut p = initial_pos(i);
            p[1] += (tick as f32) * 0.2;
            c.send_local_state(&PlayerState {
                player_id: pid,
                pos: p,
                heading: (tick as f32) * 0.05,
                vel: [0.0, 1.5, 0.0],
                ped_model: PED_MODEL_BASE + i as u64,
                ..PlayerState::default()
            })
            .expect("send 64p state");
        }
        // Drain client sockets thoroughly each tick so localhost UDP buffers never drop snapshots.
        step_all(
            &mut server,
            &mut clients,
            3,
            12,
            &mut evs,
            &mut world_evs,
            &mut voice_evs,
        );
    }

    // Final invariants across ALL 64 clients: 0 dropped peers, 63/63 visible peers, consistent State Bags!
    let all_ids: BTreeSet<PlayerId> = clients
        .iter()
        .map(|c| c.local_player_id().expect("pid"))
        .collect();
    assert_eq!(all_ids.len(), CAP_CLIENTS);

    for (i, c) in clients.iter().enumerate() {
        assert_eq!(
            c.status(),
            ConnectionStatus::Connected,
            "client {i} dropped!"
        );
        assert_eq!(
            c.remote_players().len(),
            CAP_CLIENTS - 1,
            "ZERO invisible players violated on 64p client {i}: saw {} / {}",
            c.remote_players().len(),
            CAP_CLIENTS - 1
        );
        for (&rid, rp) in c.remote_players() {
            assert!(all_ids.contains(&rid));
            assert_ne!(
                rp.ped_model, 0,
                "64p client {i} sees peer {rid} with ped_model=0"
            );
            let st = rp
                .latest_state()
                .expect("64p remote peer must have received live state snapshot");
            assert!(st.pos.iter().all(|v| v.is_finite()));
        }
        assert_eq!(
            c.state_bags().get(BagTarget::Global, "soak_version"),
            Some(&BagValue::Str("v2".to_owned())),
            "64p client {i} missing consistent GlobalState.soak_version=v2"
        );
    }

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn routing_buckets_dimension_isolation_creator_and_lua() {
    let tmp = unique_temp_dir("routing_buckets");
    let res_root = tmp.join("resources");
    let chars_path = tmp.join("characters.json");
    let mod_dir = res_root.join("cta-bucket-mod");
    fs::create_dir_all(mod_dir.join("server")).expect("create bucket mod server dir");
    fs::write(
        mod_dir.join("resource.toml"),
        r#"[resource]
name = "cta-bucket-mod"
version = "1.0.0"
author = "CTA"
dependencies = []

[scripts]
server = ["server/buckets.lua"]
"#,
    )
    .expect("write bucket resource.toml");
    fs::write(
        mod_dir.join("server/buckets.lua"),
        r#"
RegisterNetEvent("bucket:return_pair", function(target_pid, target_veh)
    local prev = GetPlayerRoutingBucket(target_pid)
    GlobalState.lua_prev_bucket = prev
    SetPlayerRoutingBucket(target_pid, 0)
    SetEntityRoutingBucket(target_veh, 0)
    GlobalState.lua_new_bucket = GetPlayerRoutingBucket(target_pid)
end)
"#,
    )
    .expect("write server/buckets.lua");

    let mut server = Server::bind(ServerConfig {
        name: "Routing Bucket Dimension Server".to_owned(),
        bind: "127.0.0.1:0".to_owned(),
        max_players: 16,
        tick_rate_hz: 50,
        resources_dir: res_root,
        ensured_resources: vec!["cta-bucket-mod".to_owned()],
        characters_path: Some(chars_path),
        isolate_character_creator_bucket: true,
        rate_limit: RateLimitPolicy {
            handshake_burst: 64.0,
            handshakes_per_sec: 32.0,
            packet_burst: 2048.0,
            packets_per_sec: 1024.0,
            ..RateLimitPolicy::default()
        },
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    })
    .expect("bind routing bucket server");

    let addr = server.local_addr().to_string();
    let mut clients: Vec<ClientTransport> = (0..3).map(|_| ClientTransport::new()).collect();
    let mut evs: Vec<Vec<ClientEvent>> = vec![Vec::new(); 3];
    let mut world_evs: Vec<Vec<WorldSyncEvent>> = vec![Vec::new(); 3];
    let mut voice_evs: Vec<Vec<VoiceFrame>> = vec![Vec::new(); 3];

    let names = ["Alice", "Bob", "Charlie"];
    for (i, c) in clients.iter_mut().enumerate() {
        let ident = PlayerIdentity::load_or_generate(&tmp.join(format!("id_{i}.key")))
            .expect("generate identity");
        c.set_identity(ident);
        c.connect(&addr, names[i], PED_MODEL_BASE + i as u64)
            .expect("connect");
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        step_all(
            &mut server,
            &mut clients,
            2,
            4,
            &mut evs,
            &mut world_evs,
            &mut voice_evs,
        );
        if clients
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected)
        {
            break;
        }
    }
    for (i, c) in clients.iter().enumerate() {
        assert_eq!(
            c.status(),
            ConnectionStatus::Connected,
            "client {i} connected"
        );
    }
    let alice_id = clients[0].local_player_id().expect("alice id");
    let bob_id = clients[1].local_player_id().expect("bob id");
    let charlie_id = clients[2].local_player_id().expect("charlie id");

    // 1. Creator bucket isolation: players without a persisted character start in 10_000 + player_id.
    assert_eq!(
        server.player_routing_bucket(alice_id),
        Some(CREATOR_ROUTING_BUCKET_BASE + u32::from(alice_id.raw()))
    );
    assert_eq!(
        server.player_routing_bucket(bob_id),
        Some(CREATOR_ROUTING_BUCKET_BASE + u32::from(bob_id.raw()))
    );
    assert_eq!(
        server.player_routing_bucket(charlie_id),
        Some(CREATOR_ROUTING_BUCKET_BASE + u32::from(charlie_id.raw()))
    );

    // Send positions at identical coordinates while in private Creator buckets -> ZERO cross-bucket snapshots!
    for _ in 0..8 {
        for (i, c) in clients.iter_mut().enumerate() {
            let pid = c.local_player_id().expect("pid");
            c.send_local_state(&PlayerState {
                player_id: pid,
                pos: [100.0, 200.0, 30.0],
                ped_model: PED_MODEL_BASE + i as u64,
                ..PlayerState::default()
            })
            .expect("send creator state");
        }
        step_all(
            &mut server,
            &mut clients,
            2,
            5,
            &mut evs,
            &mut world_evs,
            &mut voice_evs,
        );
    }
    for (i, c) in clients.iter().enumerate() {
        for (&rid, rp) in c.remote_players() {
            assert!(
                rp.latest_state().is_none(),
                "client {i} in private Creator bucket must NOT receive snapshot for peer {rid}"
            );
        }
    }

    // 2. CharacterCreate auto-returns each player to DEFAULT_ROUTING_BUCKET (0).
    for (i, c) in clients.iter_mut().enumerate() {
        c.send_character_create(&CharacterCreateRequest {
            appearance: make_character_appearance(i),
        })
        .expect("send character create");
    }
    step_all(
        &mut server,
        &mut clients,
        10,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );
    assert_eq!(
        server.player_routing_bucket(alice_id),
        Some(DEFAULT_ROUTING_BUCKET)
    );
    assert_eq!(
        server.player_routing_bucket(bob_id),
        Some(DEFAULT_ROUTING_BUCKET)
    );
    assert_eq!(
        server.player_routing_bucket(charlie_id),
        Some(DEFAULT_ROUTING_BUCKET)
    );

    for _ in 0..10 {
        for (i, c) in clients.iter_mut().enumerate() {
            let pid = c.local_player_id().expect("pid");
            c.send_local_state(&PlayerState {
                player_id: pid,
                pos: [100.0 + i as f32, 200.0, 30.0],
                ped_model: PED_MODEL_BASE + i as u64,
                ..PlayerState::default()
            })
            .expect("send bucket 0 state");
        }
        step_all(
            &mut server,
            &mut clients,
            2,
            5,
            &mut evs,
            &mut world_evs,
            &mut voice_evs,
        );
    }
    for (i, c) in clients.iter().enumerate() {
        assert_eq!(
            c.remote_players().len(),
            2,
            "client {i} sees both peers in bucket 0"
        );
        for (&rid, rp) in c.remote_players() {
            assert_ne!(
                rp.ped_model, 0,
                "client {i} sees peer {rid} with ped_model != 0"
            );
            assert!(
                rp.latest_state().is_some(),
                "client {i} must receive live state for peer {rid} in bucket 0"
            );
        }
    }

    // 3. Move Charlie into routing bucket 7 via console command (`bucket <id> <bucket>`).
    let cmd = ServerCommand::parse(&format!("bucket {} 7", charlie_id.raw()))
        .expect("parse console bucket command")
        .expect("non-empty command");
    let (cmd_out, should_quit) = server.execute_command(cmd);
    assert!(!should_quit);
    assert!(cmd_out.contains("bucket 7"), "cmd_out={cmd_out}");
    assert_eq!(server.player_routing_bucket(charlie_id), Some(7));
    step_all(
        &mut server,
        &mut clients,
        8,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );
    assert_eq!(
        clients[0]
            .state_bags()
            .get(BagTarget::Player(charlie_id), "routing_bucket"),
        Some(&BagValue::Int(7)),
        "Player(charlie).routing_bucket State Bag must replicate bucket 7"
    );

    // AnimSync must stay inside the sender's routing bucket (Alice/Bob in 0, Charlie in 7).
    for w in world_evs.iter_mut() {
        w.clear();
    }
    let anim = AnimSync {
        player_id: alice_id,
        dict_hash: 1,
        clip_hash: 2,
        phase: 0.0,
        speed: 1.0,
        flags: 0,
    };
    clients[0].send_anim_sync(&anim).expect("alice anim sync");
    step_all(
        &mut server,
        &mut clients,
        8,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );
    let got_anim =
        |w: &Vec<WorldSyncEvent>| w.iter().any(|e| matches!(e, WorldSyncEvent::AnimSync(_)));
    assert!(
        got_anim(&world_evs[1]),
        "bob (same bucket) must receive alice AnimSync"
    );
    assert!(
        !got_anim(&world_evs[2]),
        "charlie (bucket 7) must NOT receive alice AnimSync"
    );

    // Smoothly walk Alice to [110, 200, 30], Bob to [135, 200, 30] in bucket 0,
    // and Charlie to [155, 255, 30] in bucket 7 (realistic speeds respecting anticheat!).
    for tick in 1..=8 {
        thread::sleep(Duration::from_millis(60));
        let t = tick as f32 / 8.0;
        clients[0]
            .send_local_state(&PlayerState {
                player_id: alice_id,
                pos: [100.0 + 14.0 * t, 200.0, 30.0],
                ped_model: PED_MODEL_BASE,
                ..PlayerState::default()
            })
            .expect("alice move");
        clients[1]
            .send_local_state(&PlayerState {
                player_id: bob_id,
                pos: [101.0 + 38.0 * t, 200.0, 30.0],
                ped_model: PED_MODEL_BASE + 1,
                ..PlayerState::default()
            })
            .expect("bob move");
        clients[2]
            .send_local_state(&PlayerState {
                player_id: charlie_id,
                pos: [102.0 + 57.0 * t, 200.0 + 55.0 * t, 30.0],
                ped_model: PED_MODEL_BASE + 2,
                ..PlayerState::default()
            })
            .expect("charlie move");
        step_all(
            &mut server,
            &mut clients,
            2,
            5,
            &mut evs,
            &mut world_evs,
            &mut voice_evs,
        );
    }

    // Alice & Bob see each other's new positions, but NOT Charlie's [155+, 255, 30].
    let bob_seen_by_alice = clients[0]
        .remote_players()
        .get(&bob_id)
        .and_then(|p| p.latest_state())
        .expect("alice sees bob");
    assert!(
        bob_seen_by_alice.pos[0] > 130.0,
        "alice must track bob in bucket 0"
    );
    // P0-10: routing-bucket split sends `PlayerLeave` deltas so zero frozen ghosts remain!
    assert!(
        clients[0].remote_players().get(&charlie_id).is_none(),
        "alice in bucket 0 must NOT keep a frozen ghost for Charlie in bucket 7"
    );
    assert!(
        clients[2].remote_players().get(&alice_id).is_none(),
        "charlie in bucket 7 must NOT keep a frozen ghost for Alice in bucket 0"
    );

    // 4. Vehicle snapshot isolation + same-bucket ownership migration (server-allocated NetEntityIds).
    clients[0]
        .send_vehicle_state(&VehicleState {
            net_id: NetEntityId::NONE,
            owner: alice_id,
            model: 0x56c8_a5ef,
            pos: [110.0, 200.0, 30.0],
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            ..VehicleState::default()
        })
        .expect("alice spawns v0");
    clients[2]
        .send_vehicle_state(&VehicleState {
            net_id: NetEntityId::NONE,
            owner: charlie_id,
            model: 0x7777_1234,
            pos: [155.0, 255.0, 30.0],
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            ..VehicleState::default()
        })
        .expect("charlie spawns v7");
    step_all(
        &mut server,
        &mut clients,
        10,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );
    let v0_id = server
        .entity_authority()
        .vehicles_slice()
        .iter()
        .find(|v| v.owner == alice_id)
        .expect("v0 allocated")
        .net_id;
    let v7_id = server
        .entity_authority()
        .vehicles_slice()
        .iter()
        .find(|v| v.owner == charlie_id)
        .expect("v7 allocated")
        .net_id;

    assert_eq!(server.entity_routing_bucket(v0_id), Some(0));
    assert_eq!(server.entity_routing_bucket(v7_id), Some(7));
    assert!(
        clients[1].vehicles().contains_key(&v0_id),
        "Bob (bucket 0) sees V0"
    );
    assert!(
        !clients[1].vehicles().contains_key(&v7_id),
        "Bob (bucket 0) must NOT see V7"
    );
    assert!(
        !clients[0].vehicles().contains_key(&v7_id),
        "Alice (bucket 0) must NOT see V7"
    );
    assert!(
        clients[2].vehicles().contains_key(&v7_id),
        "Charlie (bucket 7) sees V7"
    );
    assert!(
        !clients[2].vehicles().contains_key(&v0_id),
        "Charlie (bucket 7) must NOT see V0"
    );

    // Place Charlie RIGHT ON TOP of V0 [110, 200, 30] while still in bucket 7, and walk Alice >230m away.
    // Ownership of V0 MUST migrate to Bob (bucket 0, 25m away), NEVER to Charlie (bucket 7, 0m away)!
    for step in 1..=4 {
        thread::sleep(Duration::from_millis(60));
        let t = step as f32 / 4.0;
        let c_pos = [
            155.0 + (110.0 - 155.0) * t,
            255.0 + (200.0 - 255.0) * t,
            30.0,
        ];
        clients[2]
            .send_local_state(&PlayerState {
                player_id: charlie_id,
                pos: c_pos,
                ped_model: PED_MODEL_BASE + 2,
                ..PlayerState::default()
            })
            .expect("move charlie onto v0 coords in bucket 7");
        step_all(
            &mut server,
            &mut clients,
            2,
            5,
            &mut evs,
            &mut world_evs,
            &mut voice_evs,
        );
    }
    let mut a_pos = [114.0, 200.0, 30.0];
    for _ in 0..10 {
        thread::sleep(Duration::from_millis(60));
        a_pos[0] += 28.0;
        clients[0]
            .send_local_state(&PlayerState {
                player_id: alice_id,
                pos: a_pos,
                ped_model: PED_MODEL_BASE,
                ..PlayerState::default()
            })
            .expect("walk alice far away");
        step_all(
            &mut server,
            &mut clients,
            2,
            5,
            &mut evs,
            &mut world_evs,
            &mut voice_evs,
        );
        if server.entity_authority().owner_of(v0_id) != Some(alice_id) {
            break;
        }
    }
    assert_eq!(
        server.entity_authority().owner_of(v0_id),
        Some(bob_id),
        "V0 ownership must migrate to Bob (bucket 0), NEVER Charlie (bucket 7)"
    );

    // 5. Voice isolation: proximity stays in-bucket, tuned radio crosses buckets!
    for vf in &mut voice_evs {
        vf.clear();
    }
    // Move Bob right next to Charlie's coordinates [110, 200, 30] (still different buckets: 0 vs 7).
    for step in 1..=3 {
        thread::sleep(Duration::from_millis(60));
        let t = step as f32 / 3.0;
        clients[1]
            .send_local_state(&PlayerState {
                player_id: bob_id,
                pos: [139.0 + (111.0 - 139.0) * t, 200.0, 30.0],
                ped_model: PED_MODEL_BASE + 1,
                ..PlayerState::default()
            })
            .expect("bob next to charlie coords");
        step_all(
            &mut server,
            &mut clients,
            2,
            5,
            &mut evs,
            &mut world_evs,
            &mut voice_evs,
        );
    }

    clients[2]
        .send_voice_frame(&VoiceFrame {
            speaker_id: charlie_id,
            seq: 10,
            codec_id: 1,
            sample_rate: 16_000,
            channels: 1,
            range: VoiceRange::Shout,
            radio_freq: 0,
            data: vec![0xAA; 32],
        })
        .expect("charlie proximity voice");
    step_all(
        &mut server,
        &mut clients,
        6,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );
    assert!(
        voice_evs[1].is_empty(),
        "Bob (bucket 0) must NOT hear Charlie's (bucket 7) proximity voice even 1m away"
    );

    // Tune Alice (bucket 0) & Charlie (bucket 7) to radio freq 77 -> radio DOES cross buckets!
    server.voice_router_mut().set_radio_freq(alice_id, 77);
    server.voice_router_mut().set_radio_freq(charlie_id, 77);
    clients[2]
        .send_voice_frame(&VoiceFrame {
            speaker_id: charlie_id,
            seq: 11,
            codec_id: 1,
            sample_rate: 16_000,
            channels: 1,
            range: VoiceRange::Normal,
            radio_freq: 77,
            data: vec![0xBB; 32],
        })
        .expect("charlie radio voice");
    step_all(
        &mut server,
        &mut clients,
        6,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );
    assert!(
        voice_evs[0]
            .iter()
            .any(|vf| vf.speaker_id == charlie_id && vf.radio_freq == 77 && vf.data == [0xBB; 32]),
        "Alice (bucket 0) MUST hear Charlie's (bucket 7) tuned radio transmission"
    );
    assert!(
        voice_evs[1].is_empty(),
        "Bob (not tuned to radio 77) must NOT hear Charlie's radio transmission"
    );

    // 6. Lua 5.4 `GetPlayerRoutingBucket` + `SetPlayerRoutingBucket` + `SetEntityRoutingBucket`.
    let payload = americasm_scripting::encode_script_args(&[
        americasm_scripting::ScriptValue::Int(i64::from(charlie_id.raw())),
        americasm_scripting::ScriptValue::Int(i64::from(v7_id.raw())),
    ])
    .expect("encode Lua script args");
    clients[0]
        .send_net_event("bucket:return_pair", &payload)
        .expect("trigger Lua bucket:return_pair");
    step_all(
        &mut server,
        &mut clients,
        10,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );

    assert_eq!(server.player_routing_bucket(charlie_id), Some(0));
    assert_eq!(server.entity_routing_bucket(v7_id), Some(0));
    assert_eq!(
        clients[0]
            .state_bags()
            .get(BagTarget::Global, "lua_prev_bucket"),
        Some(&BagValue::Int(7))
    );
    assert_eq!(
        clients[0]
            .state_bags()
            .get(BagTarget::Global, "lua_new_bucket"),
        Some(&BagValue::Int(0))
    );

    // Charlie sends a fresh move in bucket 0 -> Bob immediately sees Charlie's updated pos + ped_model != 0 AND V7!
    clients[2]
        .send_local_state(&PlayerState {
            player_id: charlie_id,
            pos: [112.0, 202.0, 30.0],
            ped_model: PED_MODEL_BASE + 2,
            ..PlayerState::default()
        })
        .expect("charlie fresh move in bucket 0");
    step_all(
        &mut server,
        &mut clients,
        10,
        5,
        &mut evs,
        &mut world_evs,
        &mut voice_evs,
    );

    let charlie_after = clients[1]
        .remote_players()
        .get(&charlie_id)
        .expect("bob sees charlie after return to bucket 0");
    assert_ne!(
        charlie_after.ped_model, 0,
        "0 invisible players on bucket re-entry"
    );
    let st_after = charlie_after
        .latest_state()
        .expect("fresh state after return");
    assert!(
        (st_after.pos[0] - 112.0).abs() < 1.0 && (st_after.pos[1] - 202.0).abs() < 1.0,
        "bob must receive Charlie's live bucket-0 position after return, got {:?}",
        st_after.pos
    );
    assert!(
        clients[1]
            .vehicles()
            .get(&v7_id)
            .is_some_and(|v| v.model == 0x7777_1234),
        "Bob (bucket 0) must immediately see V7 with non-zero model after SetEntityRoutingBucket(v7, 0)"
    );

    let _ = fs::remove_dir_all(&tmp);
}

/// Deterministic XorShift64 PRNG for reproducible WAN chaos injection.
struct WanPrng(u64);

impl WanPrng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WanDir {
    ClientToServer,
    ServerToClient,
}

struct DelayedDatagram {
    deliver_at: Instant,
    dir: WanDir,
    client_idx: usize,
    payload: Vec<u8>,
}

/// Deterministic in-process WAN impairment proxy injecting 5% random UDP drops,
/// 80–160 ms one-way latency/jitter, and genuine out-of-order delivery across
/// 16 independent per-client upstream sockets (so `Server` sees 16 distinct peers).
struct WanChaosProxy {
    server_addr: SocketAddr,
    client_facing: Vec<UdpSocket>,
    server_facing: Vec<UdpSocket>,
    client_addrs: Vec<Option<SocketAddr>>,
    last_c2s_deliver: Vec<Option<Instant>>,
    last_s2c_deliver: Vec<Option<Instant>>,
    queue: Vec<DelayedDatagram>,
    rng: WanPrng,
    drop_pct: u64,
    min_delay_ms: u64,
    max_delay_ms: u64,
    dropped_c2s: u64,
    dropped_s2c: u64,
    delivered_c2s: u64,
    delivered_s2c: u64,
    reordered: u64,
}

impl WanChaosProxy {
    fn new(
        num_clients: usize,
        server_addr: SocketAddr,
        seed: u64,
        drop_pct: u64,
        min_delay_ms: u64,
        max_delay_ms: u64,
    ) -> Self {
        let mut client_facing = Vec::with_capacity(num_clients);
        let mut server_facing = Vec::with_capacity(num_clients);
        for _ in 0..num_clients {
            let cf = UdpSocket::bind("127.0.0.1:0").expect("bind proxy client-facing");
            cf.set_nonblocking(true).expect("nonblocking cf");
            let sf = UdpSocket::bind("127.0.0.1:0").expect("bind proxy server-facing");
            sf.set_nonblocking(true).expect("nonblocking sf");
            client_facing.push(cf);
            server_facing.push(sf);
        }
        Self {
            server_addr,
            client_facing,
            server_facing,
            client_addrs: vec![None; num_clients],
            last_c2s_deliver: vec![None; num_clients],
            last_s2c_deliver: vec![None; num_clients],
            queue: Vec::with_capacity(2048),
            rng: WanPrng(seed),
            drop_pct,
            min_delay_ms,
            max_delay_ms,
            dropped_c2s: 0,
            dropped_s2c: 0,
            delivered_c2s: 0,
            delivered_s2c: 0,
            reordered: 0,
        }
    }

    fn client_endpoint(&self, idx: usize) -> String {
        self.client_facing[idx]
            .local_addr()
            .expect("proxy local addr")
            .to_string()
    }

    fn pump(&mut self, now: Instant) {
        let mut buf = [0u8; 2048];
        let span = self.max_delay_ms.saturating_sub(self.min_delay_ms) + 1;

        for idx in 0..self.client_facing.len() {
            // Ingest C -> S datagrams
            loop {
                match self.client_facing[idx].recv_from(&mut buf) {
                    Ok((len, src)) => {
                        self.client_addrs[idx] = Some(src);
                        if self.rng.next_u64() % 100 < self.drop_pct {
                            self.dropped_c2s += 1;
                            continue;
                        }
                        let delay_ms = self.min_delay_ms + (self.rng.next_u64() % span);
                        let deliver_at = now + Duration::from_millis(delay_ms);
                        if let Some(prev) = self.last_c2s_deliver[idx]
                            && deliver_at < prev
                        {
                            self.reordered += 1;
                        }
                        self.last_c2s_deliver[idx] = Some(deliver_at);
                        self.queue.push(DelayedDatagram {
                            deliver_at,
                            dir: WanDir::ClientToServer,
                            client_idx: idx,
                            payload: buf[..len].to_vec(),
                        });
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }

            // Ingest S -> C datagrams
            loop {
                match self.server_facing[idx].recv_from(&mut buf) {
                    Ok((len, _src)) => {
                        if self.rng.next_u64() % 100 < self.drop_pct {
                            self.dropped_s2c += 1;
                            continue;
                        }
                        let delay_ms = self.min_delay_ms + (self.rng.next_u64() % span);
                        let deliver_at = now + Duration::from_millis(delay_ms);
                        if let Some(prev) = self.last_s2c_deliver[idx]
                            && deliver_at < prev
                        {
                            self.reordered += 1;
                        }
                        self.last_s2c_deliver[idx] = Some(deliver_at);
                        self.queue.push(DelayedDatagram {
                            deliver_at,
                            dir: WanDir::ServerToClient,
                            client_idx: idx,
                            payload: buf[..len].to_vec(),
                        });
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }

        // Flush all datagrams whose jittered delivery time has arrived.
        let mut i = 0;
        while i < self.queue.len() {
            if self.queue[i].deliver_at <= now {
                let dgram = self.queue.swap_remove(i);
                match dgram.dir {
                    WanDir::ClientToServer => {
                        let _ = self.server_facing[dgram.client_idx]
                            .send_to(&dgram.payload, self.server_addr);
                        self.delivered_c2s += 1;
                    }
                    WanDir::ServerToClient => {
                        if let Some(dst) = self.client_addrs[dgram.client_idx] {
                            let _ =
                                self.client_facing[dgram.client_idx].send_to(&dgram.payload, dst);
                            self.delivered_s2c += 1;
                        }
                    }
                }
            } else {
                i += 1;
            }
        }
    }
}

#[test]
fn soak_wan_5pct_loss_jitter_and_reordering() {
    const WAN_CLIENTS: usize = 16;
    const WAN_VEHICLES: usize = 4;
    const WAN_BAGS: usize = 8;

    let tmp = unique_temp_dir("wan_chaos");
    let mut server = Server::bind(ServerConfig {
        name: "WAN 5% Loss + 80-160ms Jitter Chaos Server".to_owned(),
        bind: "127.0.0.1:0".to_owned(),
        max_players: 32,
        tick_rate_hz: 50,
        rate_limit: RateLimitPolicy {
            handshake_burst: 128.0,
            handshakes_per_sec: 64.0,
            packet_burst: 4096.0,
            packets_per_sec: 2048.0,
            ..RateLimitPolicy::default()
        },
        ..ServerConfig::default()
    })
    .expect("bind WAN chaos server");

    // 5% random UDP drops + 80–160 ms one-way latency/jitter + natural out-of-order delivery!
    let mut proxy = WanChaosProxy::new(
        WAN_CLIENTS,
        server.local_addr(),
        0x5741_4E5F_4348_414F,
        5,
        80,
        160,
    );

    let mut clients: Vec<ClientTransport> =
        (0..WAN_CLIENTS).map(|_| ClientTransport::new()).collect();
    for (i, c) in clients.iter_mut().enumerate() {
        let ident = PlayerIdentity::load_or_generate(&tmp.join(format!("wan_{i}.key")))
            .expect("wan identity");
        c.set_identity(ident);
        c.connect(
            &proxy.client_endpoint(i),
            format!("WanPlayer{i:02}"),
            PED_MODEL_BASE + i as u64,
        )
        .expect("start WAN LMP2 connect");
    }

    // Phase 1: Complete all 16 LMP2 AEAD handshakes THROUGH 5% loss + 80-160ms jitter!
    let connect_deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < connect_deadline {
        let now = Instant::now();
        proxy.pump(now);
        server.step(now);
        proxy.pump(Instant::now());
        for c in &mut clients {
            let _ = c.poll();
        }
        if clients
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected)
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    for (i, c) in clients.iter().enumerate() {
        assert_eq!(
            c.status(),
            ConnectionStatus::Connected,
            "WAN client {i} failed LMP2 handshake under 5% loss + 80-160ms jitter"
        );
        assert!(
            c.is_encrypted(),
            "WAN client {i} must be LMP2 AEAD encrypted"
        );
    }
    assert_eq!(server.stats().real_players, WAN_CLIENTS);

    // Phase 2: Sustained 7s WAN chaos soak (~140 server ticks @ 50 Hz -> exceeds both
    // PLAYER_MODEL_REFRESH_DIVISOR=90 and VEHICLE_MODEL_REFRESH_DIVISOR=60 so any dropped
    // initial `first_sync` model packet MUST recover via periodic refresh!).
    //
    // A vehicle model reaches an observer in the first record and then once per 2 s refresh, each
    // in a datagram the proxy drops with 5% probability. Within 7 s a car has only 3-4 such
    // chances per observer, so with 16 x 4 (observer, car) pairs about 1 run in 125 would lose
    // every chance for one pair (measured: 0.8% expected, 0.4-0.6% seen). The soak therefore
    // keeps running, bounded and still under the same chaos, until every client holds every
    // model: at least 3 more refresh periods (>= 6 chances per pair) before the assert fails.
    let soak_start = Instant::now();
    let soak_duration = Duration::from_millis(7_000);
    let model_recovery_deadline = Duration::from_millis(13_000);
    let models_converged = |clients: &[ClientTransport]| {
        clients.iter().all(|c| {
            (0..WAN_VEHICLES).all(|v| {
                c.vehicles()
                    .values()
                    .any(|veh| veh.model == 0x56c8_a500 + v as u64)
            })
        })
    };
    let mut last_send = Instant::now() - Duration::from_millis(25);
    let mut tick_idx: u32 = 0;
    let mut bags_pushed: usize = 0;

    while soak_start.elapsed() < soak_duration
        || (!models_converged(&clients) && soak_start.elapsed() < model_recovery_deadline)
    {
        let now = Instant::now();
        if now.duration_since(last_send) >= Duration::from_millis(25) {
            last_send = now;
            tick_idx = tick_idx.wrapping_add(1);

            for (i, c) in clients.iter_mut().enumerate() {
                let pid = c.local_player_id().expect("wan pid");
                let base_x = (i % 4) as f32 * 8.0;
                let base_y = (i / 4) as f32 * 8.0;
                c.send_local_state(&PlayerState {
                    player_id: pid,
                    pos: [base_x + (tick_idx as f32) * 0.15, base_y, 20.0],
                    heading: (tick_idx as f32) * 0.04,
                    vel: [1.5, 0.0, 0.0],
                    ped_model: PED_MODEL_BASE + i as u64,
                    ..PlayerState::default()
                })
                .expect("send WAN local state");

                if i < WAN_VEHICLES {
                    let expected_model = 0x56c8_a500 + i as u64;
                    let assigned_vid = server
                        .entity_authority()
                        .vehicles_slice()
                        .iter()
                        .find(|v| v.owner == pid && v.model == expected_model)
                        .map(|v| v.net_id);
                    // Create once after player state has landed (>160 ms); retry only after 400 ms so no duplicate NONE creates race.
                    if assigned_vid.is_some() || tick_idx % 16 == 8 {
                        c.send_vehicle_state(&VehicleState {
                            net_id: assigned_vid.unwrap_or(NetEntityId::NONE),
                            owner: pid,
                            model: expected_model,
                            pos: [base_x + 4.0 + (tick_idx as f32) * 0.1, base_y + 2.0, 20.0],
                            rot_quat: [0.0, 0.0, 0.0, 1.0],
                            vel: [2.0, 0.0, 0.0],
                            ..VehicleState::default()
                        })
                        .expect("send WAN vehicle state");
                    }
                }
            }

            // Push global State Bag updates staggered across the chaos window.
            if bags_pushed < WAN_BAGS && tick_idx % 8 == 1 {
                server.set_global_state_bag(
                    format!("wan_bag_{bags_pushed}"),
                    BagValue::Int(1000 + bags_pushed as i64),
                );
                bags_pushed += 1;
            }
        }

        proxy.pump(now);
        server.step(now);
        proxy.pump(Instant::now());
        for c in &mut clients {
            let _ = c.poll();
        }
        thread::sleep(Duration::from_millis(5));
    }

    // Drain any in-flight reliable retransmits / delayed jitter packets for 700ms (still under 5% drop + jitter!).
    let drain_end = Instant::now() + Duration::from_millis(700);
    while Instant::now() < drain_end {
        let now = Instant::now();
        proxy.pump(now);
        server.step(now);
        proxy.pump(Instant::now());
        for c in &mut clients {
            let _ = c.poll();
        }
        thread::sleep(Duration::from_millis(5));
    }

    // Verify chaos actually happened: real drops in BOTH directions + real packet reordering!
    assert!(
        proxy.dropped_c2s > 0 && proxy.dropped_s2c > 0,
        "WAN proxy must drop packets in both directions (c2s={}, s2c={})",
        proxy.dropped_c2s,
        proxy.dropped_s2c
    );
    assert!(
        proxy.reordered > 0,
        "WAN proxy must reorder packets under 80-160ms jitter (reordered={})",
        proxy.reordered
    );

    // Final invariants across ALL 16 LMP2 AEAD clients:
    // 0 disconnects, 0 replay-window lockouts, 15/15 peers with non-zero ped_model,
    // 4/4 vehicles with non-zero model, and 8/8 converged GlobalState bags!
    assert_eq!(
        server.stats().real_players,
        WAN_CLIENTS,
        "0 disconnects on server"
    );
    for (i, c) in clients.iter().enumerate() {
        assert_eq!(
            c.status(),
            ConnectionStatus::Connected,
            "WAN client {i} disconnected under 5% loss + 80-160ms jitter!"
        );
        assert!(c.is_encrypted(), "WAN client {i} lost LMP2 encryption");
        assert_eq!(
            c.remote_players().len(),
            WAN_CLIENTS - 1,
            "WAN client {i} saw only {}/{} peers (model recovery / replay window check)",
            c.remote_players().len(),
            WAN_CLIENTS - 1
        );
        for (&rid, rp) in c.remote_players() {
            assert_ne!(
                rp.ped_model, 0,
                "WAN client {i} sees peer {rid} with ped_model=0 (periodic model refresh failed!)"
            );
            let st = rp
                .latest_state()
                .expect("WAN remote peer must have live PlayerState");
            assert!(st.pos.iter().all(|v| v.is_finite()));
        }
        for v_idx in 0..WAN_VEHICLES {
            let expected_model = 0x56c8_a500 + v_idx as u64;
            let veh = c
                .vehicles()
                .values()
                .find(|v| v.model == expected_model)
                .unwrap_or_else(|| {
                    panic!("WAN client {i} missing vehicle model 0x{expected_model:x} after 5% loss + jitter soak")
                });
            assert_eq!(veh.model, expected_model);
        }
        for b in 0..WAN_BAGS {
            assert_eq!(
                c.state_bags()
                    .get(BagTarget::Global, &format!("wan_bag_{b}")),
                Some(&BagValue::Int(1000 + b as i64)),
                "WAN client {i} failed to converge on GlobalState.wan_bag_{b}"
            );
        }
    }

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn soak_32_clients_wan_3pct_loss_100ms_rtt_jitter_reordering_and_nat_rebind() {
    use americasm_proto::{NetImpairmentConfig, WanImpairmentProxy};

    const CLIENTS_32: usize = 32;
    const NAT_REBIND_COUNT: usize = 8;
    const VEHICLES_4: usize = 4;
    const BAGS_8: usize = 8;
    const EGRESS_CAP_BPS: u32 = 48_000; // 48 KiB/s explicit per-client bandwidth cap!

    let tmp = unique_temp_dir("wan32_nat_rebind");
    let mut server = Server::bind(ServerConfig {
        name: "32p WAN 3% Loss + 100ms RTT + NAT Rebind Server".to_owned(),
        bind: "127.0.0.1:0".to_owned(),
        max_players: 64,
        tick_rate_hz: 50,
        max_egress_bytes_per_sec: EGRESS_CAP_BPS,
        rate_limit: RateLimitPolicy {
            handshake_burst: 256.0,
            handshakes_per_sec: 128.0,
            packet_burst: 8192.0,
            packets_per_sec: 4096.0,
            ..RateLimitPolicy::default()
        },
        ..ServerConfig::default()
    })
    .expect("bind 32p WAN server");

    let server_udp = server.local_addr();
    let mut proxy = WanImpairmentProxy::new(
        CLIENTS_32,
        server_udp,
        NetImpairmentConfig {
            loss_pct: 3.0,
            rtt_ms: 100,
            jitter_ms: 20,
            reorder_pct: 5.0,
            duplicate_pct: 1.0,
            mtu_bytes: 1280,
            seed: 0x3257_414E_5F4E_4154,
        },
    )
    .expect("create WanImpairmentProxy");

    let mut clients: Vec<ClientTransport> =
        (0..CLIENTS_32).map(|_| ClientTransport::new()).collect();
    for (i, c) in clients.iter_mut().enumerate() {
        let ident = PlayerIdentity::load_or_generate(&tmp.join(format!("w32_{i}.key")))
            .expect("generate identity");
        c.set_identity(ident);
        let ep = proxy.client_endpoint(i).expect("proxy endpoint");
        c.connect(&ep, format!("W32_{i:02}"), PED_MODEL_BASE + i as u64)
            .expect("start 32p WAN LMP2 connect");
    }

    // Phase 1: Establish all 32 LMP2 AEAD sessions through 3% loss + 100ms RTT + ±20ms jitter.
    let connect_deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < connect_deadline {
        let now = Instant::now();
        proxy.pump(now);
        server.step(now);
        proxy.pump(Instant::now());
        for c in &mut clients {
            let _ = c.poll();
        }
        if clients
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected)
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    for (i, c) in clients.iter().enumerate() {
        assert_eq!(
            c.status(),
            ConnectionStatus::Connected,
            "32p WAN client {i} failed handshake under 3% loss + 100ms RTT"
        );
        assert!(c.is_encrypted());
    }
    assert_eq!(server.stats().real_players, CLIENTS_32);

    // Phase 2: Sustained 3.0 s chaos soak with live mid-session NAT IP:port rebinding on 8 clients!
    let soak_start = Instant::now();
    let soak_duration = Duration::from_millis(3_000);
    let mut last_send = Instant::now() - Duration::from_millis(25);
    let mut tick_idx: u32 = 0;
    let mut bags_pushed: usize = 0;
    let mut rebind_done = false;
    let mut expected_rebound_addrs: Vec<(PlayerId, SocketAddr)> = Vec::new();

    // The bags go out every 8th send tick. A slow machine (the macOS CI runner) fits fewer
    // ticks into the 3 s, so the soak also runs, bounded, until all of them were pushed.
    while soak_start.elapsed() < soak_duration
        || (bags_pushed < BAGS_8 && soak_start.elapsed() < Duration::from_secs(15))
    {
        let now = Instant::now();

        // At ~900ms into the soak, live-rebind 8 clients' upstream NAT ports AND launch a forged spoof attempt!
        if !rebind_done && soak_start.elapsed() >= Duration::from_millis(900) {
            rebind_done = true;
            for (i, c) in clients.iter().enumerate().take(NAT_REBIND_COUNT) {
                let pid = c.local_player_id().expect("pid");
                let new_addr = proxy.rebind_client_nat(i).expect("rebind NAT port");
                expected_rebound_addrs.push((pid, new_addr));
            }
            // Forged off-path spoofed NAT rebind with invalid AEAD tag -> MUST NOT hijack or disconnect!
            let rogue = UdpSocket::bind("127.0.0.1:0").expect("bind rogue");
            let mut fake_aead = vec![0u8; 72];
            fake_aead[0..4].copy_from_slice(b"LMP2");
            fake_aead[4] = 0x05;
            for k in 1u64..=10 {
                fake_aead[13..21].copy_from_slice(&k.to_le_bytes());
                let _ = rogue.send_to(&fake_aead, server_udp);
            }
        }

        if now.duration_since(last_send) >= Duration::from_millis(25) {
            last_send = now;
            tick_idx = tick_idx.wrapping_add(1);

            for (i, c) in clients.iter_mut().enumerate() {
                let pid = c.local_player_id().expect("pid");
                let bx = (i % 8) as f32 * 6.0;
                let by = (i / 8) as f32 * 6.0;
                c.send_local_state(&PlayerState {
                    player_id: pid,
                    pos: [bx + (tick_idx as f32) * 0.12, by, 20.0],
                    heading: (tick_idx as f32) * 0.03,
                    vel: [1.2, 0.0, 0.0],
                    ped_model: PED_MODEL_BASE + i as u64,
                    ..PlayerState::default()
                })
                .expect("send 32p local state");

                if i < VEHICLES_4 {
                    let expected_model = 0x56c8_b000 + i as u64;
                    let assigned_vid = server
                        .entity_authority()
                        .vehicles_slice()
                        .iter()
                        .find(|v| v.owner == pid && v.model == expected_model)
                        .map(|v| v.net_id);
                    if assigned_vid.is_some() || tick_idx <= 2 || tick_idx.is_multiple_of(8) {
                        c.send_vehicle_state(&VehicleState {
                            net_id: assigned_vid.unwrap_or(NetEntityId::NONE),
                            owner: pid,
                            model: expected_model,
                            pos: [bx + 3.0 + (tick_idx as f32) * 0.1, by + 2.0, 20.0],
                            rot_quat: [0.0, 0.0, 0.0, 1.0],
                            vel: [1.5, 0.0, 0.0],
                            ..VehicleState::default()
                        })
                        .expect("send 32p vehicle");
                    }
                }
            }

            if bags_pushed < BAGS_8 && tick_idx % 8 == 1 {
                server.set_global_state_bag(
                    format!("wan32_bag_{bags_pushed}"),
                    BagValue::Int(2000 + bags_pushed as i64),
                );
                bags_pushed += 1;
            }
        }

        proxy.pump(now);
        server.step(now);
        proxy.pump(Instant::now());
        for c in &mut clients {
            let _ = c.poll();
        }
        thread::sleep(Duration::from_millis(5));
    }

    // Drain in-flight jittered/retransmitted datagrams for 700 ms (still under 3% loss + 100ms RTT!).
    let drain_end = Instant::now() + Duration::from_millis(700);
    while Instant::now() < drain_end {
        let now = Instant::now();
        proxy.pump(now);
        server.step(now);
        proxy.pump(Instant::now());
        for c in &mut clients {
            let _ = c.poll();
        }
        thread::sleep(Duration::from_millis(5));
    }
    // Under 3% loss a reliable update sent near the end can need several retransmits, and a
    // slow CI machine runs fewer pump rounds in the fixed window. Keep pumping, bounded, until
    // every client has what the checks below expect: they test delivery, not machine speed.
    let settle_end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < settle_end
        && !clients.iter().all(|c| {
            c.remote_players().len() == CLIENTS_32 - 1
                && (0..VEHICLES_4).all(|v_idx| {
                    let model = 0x56c8_b000 + v_idx as u64;
                    c.vehicles().values().any(|v| v.model == model)
                })
                && (0..BAGS_8).all(|b| {
                    c.state_bags()
                        .get(BagTarget::Global, &format!("wan32_bag_{b}"))
                        == Some(&BagValue::Int(2000 + b as i64))
                })
        })
    {
        let now = Instant::now();
        proxy.pump(now);
        server.step(now);
        proxy.pump(Instant::now());
        for c in &mut clients {
            let _ = c.poll();
        }
        thread::sleep(Duration::from_millis(5));
    }
    let total_elapsed_s = soak_start.elapsed().as_secs_f64();

    // 1. Verify genuine WAN impairment + 1280 MTU compliance + authenticated NAT rebinding!
    let stats = proxy.stats();
    assert!(
        stats.tx_dropped > 0 && stats.rx_dropped > 0,
        "expected simulated 3% drops in both directions: {stats:?}"
    );
    assert!(
        stats.tx_reordered + stats.rx_reordered > 0,
        "expected out-of-order delivery under ±20ms jitter + 5% reorder: {stats:?}"
    );
    assert!(
        stats.tx_duplicated + stats.rx_duplicated > 0,
        "expected 1% packet duplication: {stats:?}"
    );
    assert_eq!(
        stats.tx_mtu_dropped + stats.rx_mtu_dropped,
        0,
        "ALL LMP2 wire packets must strictly respect 1280 B MTU cap: {stats:?}"
    );
    assert!(
        server.nat_rebinds() >= NAT_REBIND_COUNT as u64,
        "all {NAT_REBIND_COUNT} live NAT port rebinds must roam cleanly (got {})",
        server.nat_rebinds()
    );
    for (pid, expected_addr) in expected_rebound_addrs {
        assert_eq!(
            server.client_addr(pid),
            Some(expected_addr),
            "rebound session {pid} must now be mapped to its new NAT address"
        );
    }

    // 2. Verify ALL 32 clients stayed connected, acked baselines, stayed within bandwidth cap,
    //    and experienced ZERO starvation (31/31 peers w/ ped_model != 0, 4/4 vehicles, 8/8 State Bags)!
    assert_eq!(server.stats().real_players, CLIENTS_32);
    // Max allowed snapshot egress bytes over the soak + connect + drain window (with generous burst margin).
    let max_expected_bytes =
        ((f64::from(EGRESS_CAP_BPS) * (total_elapsed_s + 2.5)) as u64) + 24_576;

    for (i, c) in clients.iter().enumerate() {
        let pid = c.local_player_id().expect("pid");
        assert_eq!(
            c.status(),
            ConnectionStatus::Connected,
            "32p WAN client {i} disconnected!"
        );
        assert!(c.is_encrypted());
        assert!(
            server.client_acked_snapshot_tick(pid).unwrap_or(0) > 0,
            "32p WAN client {i} must report acked_snapshot_tick to server"
        );
        let egress = server.client_egress_bytes(pid).unwrap_or(0);
        assert!(
            egress > 0 && egress <= max_expected_bytes,
            "32p WAN client {i} egress {egress} B exceeded bounded cap {max_expected_bytes} B"
        );
        assert_eq!(
            c.remote_players().len(),
            CLIENTS_32 - 1,
            "32p WAN client {i} saw only {}/{} peers (starvation/visibility check)",
            c.remote_players().len(),
            CLIENTS_32 - 1
        );
        for (&rid, rp) in c.remote_players() {
            assert_ne!(
                rp.ped_model, 0,
                "32p client {i} sees peer {rid} with ped_model=0"
            );
            let st = rp
                .latest_state()
                .expect("32p remote peer must have live PlayerState");
            assert!(st.pos.iter().all(|v| v.is_finite()));
        }
        for v_idx in 0..VEHICLES_4 {
            let expected_model = 0x56c8_b000 + v_idx as u64;
            let veh = c
                .vehicles()
                .values()
                .find(|v| v.model == expected_model)
                .unwrap_or_else(|| {
                    panic!("32p WAN client {i} missing vehicle model 0x{expected_model:x}")
                });
            assert_eq!(veh.model, expected_model);
        }
        for b in 0..BAGS_8 {
            assert_eq!(
                c.state_bags()
                    .get(BagTarget::Global, &format!("wan32_bag_{b}")),
                Some(&BagValue::Int(2000 + b as i64)),
                "32p WAN client {i} missing GlobalState.wan32_bag_{b}"
            );
        }
    }

    let _ = fs::remove_dir_all(&tmp);
}
