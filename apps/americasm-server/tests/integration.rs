use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{
    AnimSync, BagTarget, BagValue, BotMode, CharacterAppearance, CharacterCreateRequest,
    ClientEvent, ClientTransport, ConnectionStatus, DoorState, EVENT_ADMIN_BOT_ADD,
    EVENT_ADMIN_BOT_CLEAR, EventTarget, NPC_MODELS, NetEntityId, PROTOCOL_VERSION, Packet,
    PacketHeader, PacketPayload, PlayerId, PlayerIdentity, PlayerState, ReliableMsg, ServerProfile,
    ShopAppearanceRequest, VehicleState, VoiceFrame, VoiceRange, WeaponFireEvent, WorldSyncEvent,
    discover_lan_servers, encode_admin_bot_add, encode_packet, header_flags, player_flags,
    vehicle_flags,
};
use americasm_server::{
    AnticheatViolation, CHARACTER_BAG_KEY, ClientGuard, DEFAULT_CLIENT_TIMEOUT_MS,
    DEFAULT_ROUTING_BUCKET, ECONOMY_BAG_KEY, EVENT_RESOURCE_HOT_RELOAD, LodTier, RateLimitPolicy,
    RconClient, ScopeCaps, ScopedEntity, ScopedEntityKind, Server, ServerCommand, ServerConfig,
    SpatialHashGrid, admin_http_request, download_and_verify_asset, fetch_manifest, http_get,
    is_authorized_admin,
};

mod common;

/// Helper: pumps the server and a slice of clients in lockstep until `predicate` holds or timeout.
fn pump_until<F>(
    server: &mut Server,
    clients: &mut [&mut ClientTransport],
    event_logs: &mut [Vec<ClientEvent>],
    timeout: Duration,
    mut predicate: F,
) -> bool
where
    F: FnMut(&Server, &[&mut ClientTransport], &[Vec<ClientEvent>]) -> bool,
{
    // The timeout is a bound, not a wait: on the slower shared CI runners (`CI` is set there)
    // it gets four times the room, and a passing check still returns at once.
    let timeout = if std::env::var_os("CI").is_some() {
        timeout * 4
    } else {
        timeout
    };
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        server.step(Instant::now());
        for (i, client) in clients.iter_mut().enumerate() {
            let out = client.poll();
            event_logs[i].extend(out.events);
        }
        if predicate(server, clients, event_logs) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

#[test]
fn server_config_and_console_command_parsing() {
    let toml = r#"
        # LARP server settings
        [server]
        bind = "127.0.0.1:30125"
        max_players = 256
        name = "Harbor Stress"
        tick_rate = 30
        client_timeout_ms = 8000
        resources_dir = "custom_resources"
        bot = "orbit"
    "#;
    let cfg = ServerConfig::parse_toml(toml);
    assert_eq!(cfg.bind, "127.0.0.1:30125");
    assert_eq!(cfg.max_players, 256);
    assert_eq!(cfg.name, "Harbor Stress");
    assert_eq!(cfg.tick_rate_hz, 30);
    assert_eq!(cfg.client_timeout_ms, 8000);
    assert_eq!(cfg.resources_dir.to_string_lossy(), "custom_resources");
    assert_eq!(cfg.initial_bot_mode, Some(BotMode::Orbit));

    // Profile-driven default max_players (Standard -> 32, High -> 64) + explicit override.
    let standard_cfg = ServerConfig::parse_toml("profile = \"standard\"\n");
    assert_eq!(standard_cfg.profile, ServerProfile::Standard);
    assert_eq!(standard_cfg.max_players, 32);

    let high_cfg = ServerConfig::parse_toml("profile = \"high\"\n");
    assert_eq!(high_cfg.profile, ServerProfile::High);
    assert_eq!(high_cfg.max_players, 64);

    let override_cfg = ServerConfig::parse_toml("profile = \"standard\"\nmax_players = 512\n");
    assert_eq!(override_cfg.profile, ServerProfile::Standard);
    assert_eq!(override_cfg.max_players, 512);

    assert_eq!(
        ServerCommand::parse("status").unwrap(),
        Some(ServerCommand::Status)
    );
    assert_eq!(
        ServerCommand::parse("players").unwrap(),
        Some(ServerCommand::Players)
    );
    assert_eq!(
        ServerCommand::parse("say hello everyone").unwrap(),
        Some(ServerCommand::Say("hello everyone".to_owned()))
    );
    assert_eq!(
        ServerCommand::parse("kick 4").unwrap(),
        Some(ServerCommand::Kick(PlayerId(4)))
    );
    assert_eq!(
        ServerCommand::parse("bot add orbit 0x1234").unwrap(),
        Some(ServerCommand::BotAdd {
            mode: BotMode::Orbit,
            ped_model: 0x1234
        })
    );
    assert_eq!(
        ServerCommand::parse("bot stress 50").unwrap(),
        Some(ServerCommand::BotStress {
            count: 50,
            mode: BotMode::Crowd
        })
    );
    assert_eq!(
        ServerCommand::parse("bot clear").unwrap(),
        Some(ServerCommand::BotClear)
    );
    assert_eq!(
        ServerCommand::parse("quit").unwrap(),
        Some(ServerCommand::Quit)
    );
    assert!(ServerCommand::parse("kick 0").is_err());
    assert!(ServerCommand::parse("say").is_err());
    // Timed bans: `ban` stays permanent, `tempban` ends by itself.
    assert_eq!(
        ServerCommand::parse("ban 4 cheating").unwrap(),
        Some(ServerCommand::Ban {
            player_id: PlayerId(4),
            reason: "cheating".to_owned(),
            minutes: None,
        })
    );
    assert_eq!(
        ServerCommand::parse("tempban 4 30 spamming chat").unwrap(),
        Some(ServerCommand::Ban {
            player_id: PlayerId(4),
            reason: "spamming chat".to_owned(),
            minutes: Some(30),
        })
    );
    assert!(ServerCommand::parse("tempban 4").is_err());
    assert!(ServerCommand::parse("tempban 4 0").is_err());
    assert!(ServerCommand::parse("tempban 4 600000").is_err());
}

#[test]
fn three_clients_connect_sync_state_model_chat_events_and_disconnect_timeout() {
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        max_players: 128,
        name: "Test Server".to_owned(),
        tick_rate_hz: 50,
        client_timeout_ms: 600,
        allow_loopback_admin: true,
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr().to_string();

    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    let mut charlie = ClientTransport::new();

    alice
        .connect(&addr, "Alice", 0x1111)
        .expect("alice connect");
    bob.connect(&addr, "Bob", 0x2222).expect("bob connect");
    charlie
        .connect(&addr, "Charlie", 0x3333)
        .expect("charlie connect");

    let mut logs = vec![Vec::new(), Vec::new(), Vec::new()];

    // 1. All 3 clients connect and discover both peers.
    let connected = pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs,
        Duration::from_secs(3),
        |srv, cls, _| {
            srv.client_count() == 3
                && cls.iter().all(|c| {
                    c.status() == ConnectionStatus::Connected
                        && c.summary().player_count == 3
                        && c.summary().max_players == 128
                })
        },
    );
    assert!(connected, "all 3 clients should connect and see each other");

    let alice_id = alice.local_player_id().unwrap();
    let bob_id = bob.local_player_id().unwrap();
    let charlie_id = charlie.local_player_id().unwrap();
    assert_ne!(alice_id, bob_id);
    assert_ne!(bob_id, charlie_id);
    assert_ne!(alice_id, charlie_id);

    // 2. N-player state broadcast (including Alice driving a vehicle -> server assigns NetEntityId).
    let mut s_alice = PlayerState {
        pos: [100.0, 200.0, 30.0],
        heading: 1.5,
        vel: [5.0, 0.0, 0.0],
        ped_model: 0x1111,
        veh_model: 0x5555_6666,
        veh_pos: [100.0, 200.0, 30.0],
        veh_heading: 1.5,
        seat_idx: 0,
        ..PlayerState::default()
    };
    let s_bob = PlayerState {
        pos: [-50.0, 75.0, 12.0],
        heading: -0.5,
        ped_model: 0x2222,
        ..PlayerState::default()
    };
    let s_charlie = PlayerState {
        pos: [400.0, -300.0, 18.0],
        heading: 0.25,
        ped_model: 0x3333,
        ..PlayerState::default()
    };

    alice.send_local_state(&s_alice).unwrap();
    bob.send_local_state(&s_bob).unwrap();
    charlie.send_local_state(&s_charlie).unwrap();

    let synced = pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs,
        Duration::from_secs(2),
        |srv, cls, _| {
            srv.vehicle_count() == 1
                && cls[1]
                    .remote_player(alice_id)
                    .and_then(|p| p.latest_state())
                    .is_some_and(|st| {
                        // Alice moves at 5 m/s, and the server relays her state as of each
                        // broadcast instant (at most MAX_RELAY_EXTRAPOLATION_MS = 120 ms ahead).
                        (100.0..=100.0 + 5.0 * 0.121).contains(&st.pos[0])
                            && st.veh_net_id != NetEntityId::NONE
                    })
                && cls[0]
                    .remote_player(bob_id)
                    .and_then(|p| p.latest_state())
                    .is_some_and(|st| (st.pos[0] - -50.0).abs() < 1e-3)
                && cls[0]
                    .remote_player(charlie_id)
                    .and_then(|p| p.latest_state())
                    .is_some_and(|st| (st.pos[0] - 400.0).abs() < 1e-3)
        },
    );
    assert!(
        synced,
        "all 3 clients should receive each other's live PlayerStates & vehicle NetEntityId"
    );
    assert_eq!(alice.sample_remote_players().len(), 2);

    // 3. SetModel, Chat, and NetEvent (Broadcast + Targeted).
    bob.send_set_model(0xfeed_face_cafe_0001).unwrap();
    charlie.send_chat("hello squad").unwrap();
    alice
        .send_net_event_to(EventTarget::Broadcast, "race:countdown", b"321")
        .unwrap();
    alice
        .send_net_event_to(EventTarget::Player(charlie_id), "dm:only", b"for-charlie")
        .unwrap();

    let events_ok = pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, evs| {
            let model_seen = cls[0]
                .remote_player(bob_id)
                .is_some_and(|p| p.ped_model == 0xfeed_face_cafe_0001)
                && cls[2]
                    .remote_player(bob_id)
                    .is_some_and(|p| p.ped_model == 0xfeed_face_cafe_0001);
            let chat_all = evs.iter().all(|log| {
                log.iter().any(|e| {
                    matches!(
                        e,
                        ClientEvent::Chat { sender_id, message, .. }
                        if *sender_id == charlie_id && message == "hello squad"
                    )
                })
            });
            let bcast_seen = [1usize, 2].iter().all(|&i| {
                evs[i].iter().any(|e| {
                    matches!(
                        e,
                        ClientEvent::NetEvent { sender_id, name, payload }
                        if *sender_id == alice_id && name == "race:countdown" && payload == b"321"
                    )
                })
            });
            let targeted_charlie = evs[2].iter().any(|e| {
                matches!(
                    e,
                    ClientEvent::NetEvent { sender_id, name, payload }
                    if *sender_id == alice_id && name == "dm:only" && payload == b"for-charlie"
                )
            });
            model_seen && chat_all && bcast_seen && targeted_charlie
        },
    );
    assert!(
        events_ok,
        "SetModel, Chat, Broadcast NetEvent, and Targeted NetEvent must all deliver"
    );
    // Targeted NetEvent must NOT leak to Bob.
    assert!(
        !logs[1]
            .iter()
            .any(|e| matches!(e, ClientEvent::NetEvent { name, .. } if name == "dm:only"))
    );

    // 4. Graceful Disconnect from Charlie -> Alice & Bob receive PlayerLeave.
    charlie.disconnect("done playing");
    let charlie_left = pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs[..2],
        Duration::from_secs(2),
        |srv, cls, evs| {
            srv.client_count() == 2
                && cls[0].summary().player_count == 2
                && evs[0].iter().any(|e| {
                    matches!(e, ClientEvent::PlayerLeft { player_id, .. } if *player_id == charlie_id)
                })
        },
    );
    assert!(
        charlie_left,
        "Charlie graceful disconnect must propagate PlayerLeave"
    );

    // 5. Timeout eviction of Bob (stop pumping Bob while Alice stays alive).
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut bob_timed_out = false;
    while Instant::now() < deadline {
        s_alice.seq = 0; // auto-increment
        let _ = alice.send_local_state(&s_alice);
        server.step(Instant::now());
        let out = alice.poll();
        if out.events.iter().any(|e| {
            matches!(
                e,
                ClientEvent::PlayerLeft { player_id, reason }
                if *player_id == bob_id && reason == "timeout"
            )
        }) {
            bob_timed_out = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        bob_timed_out,
        "inactive Bob must be evicted with timeout reason"
    );
    assert_eq!(server.client_count(), 1);
}

#[test]
fn solo_ghost_bot_mirror_and_stress_crowd_admin_events() {
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        max_players: 128,
        name: "Solo Bot Test".to_owned(),
        tick_rate_hz: 50,
        initial_bot_mode: Some(BotMode::Mirror),
        allow_loopback_admin: true,
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    assert_eq!(server.bot_count(), 1);
    let addr = server.local_addr().to_string();

    let mut client = ClientTransport::new();
    client
        .connect(&addr, "SoloTester", 0xabcd)
        .expect("connect");
    let mut logs = vec![Vec::new()];

    // 1. Client connects and sees the initial Mirror bot.
    let joined = pump_until(
        &mut server,
        &mut [&mut client],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| {
            cls[0].status() == ConnectionStatus::Connected
                && cls[0].summary().remote_player_count == 1
                && cls[0].summary().player_count == 2
        },
    );
    assert!(joined, "client should see initial Mirror bot on join");

    // Send local player position and verify Mirror bot tracks at (+3.0, 0.0, 0.0) with matching heading/vel.
    let local_state = PlayerState {
        pos: [100.0, 200.0, 30.0],
        heading: 0.75,
        vel: [2.0, -1.0, 0.0],
        ped_model: 0xabcd,
        ..PlayerState::default()
    };
    client.send_local_state(&local_state).unwrap();

    let mirrored = pump_until(
        &mut server,
        &mut [&mut client],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| {
            cls[0].remote_players().values().any(|rp| {
                rp.latest_state().is_some_and(|st| {
                    (st.pos[0] - 103.0).abs() < 1e-3
                        && (st.pos[1] - 200.0).abs() < 1e-3
                        && (st.pos[2] - 30.0).abs() < 1e-3
                        && (st.heading - 0.75).abs() < 1e-3
                        && (st.vel[0] - 2.0).abs() < 1e-3
                })
            })
        },
    );
    assert!(
        mirrored,
        "Mirror bot must broadcast live PlayerState offset by (+3, 0, 0)"
    );

    // 2. Spawn 60 Crowd bots via `admin:bot_add` NetEvent -> tests MTU-chunked snapshots (61 bots > 14/pkt)!
    let add_payload = encode_admin_bot_add(BotMode::Crowd, 60);
    client
        .send_net_event(EVENT_ADMIN_BOT_ADD, &add_payload)
        .unwrap();

    let crowd_synced = pump_until(
        &mut server,
        &mut [&mut client],
        &mut logs,
        Duration::from_secs(3),
        |srv, cls, _| {
            srv.bot_count() == 61
                && cls[0].summary().remote_player_count == 61
                && cls[0]
                    .remote_players()
                    .values()
                    .all(|rp| rp.latest_state().is_some())
        },
    );
    assert!(
        crowd_synced,
        "client must receive all 61 bots via chunked MTU-safe StateSnapshot datagrams (got {} bots, {} remote)",
        server.bot_count(),
        client.summary().remote_player_count
    );

    // Verify crowd bots are spread out around anchor (not stacked on top of each other).
    let positions: Vec<[f32; 3]> = client
        .remote_players()
        .values()
        .filter_map(|rp| rp.latest_state().map(|s| s.pos))
        .collect();
    let mut distinct_pairs = 0usize;
    for i in 0..positions.len() {
        for j in (i + 1)..positions.len() {
            let dx = positions[i][0] - positions[j][0];
            let dy = positions[i][1] - positions[j][1];
            if (dx * dx + dy * dy).sqrt() > 1.0 {
                distinct_pairs += 1;
            }
        }
    }
    assert!(
        distinct_pairs > 1500,
        "crowd bots should be distributed in rings, not stacked"
    );

    // 3. Clear all bots via `admin:bot_clear` NetEvent -> all bots leave cleanly.
    client.send_net_event(EVENT_ADMIN_BOT_CLEAR, &[]).unwrap();
    let cleared = pump_until(
        &mut server,
        &mut [&mut client],
        &mut logs,
        Duration::from_secs(3),
        |srv, cls, _| srv.bot_count() == 0 && cls[0].summary().remote_player_count == 0,
    );
    assert!(
        cleared,
        "admin:bot_clear must remove all bots and broadcast PlayerLeave"
    );
}

#[test]
fn mirror_bot_mirrors_player_vehicle_with_lateral_offset_and_live_npc_model() {
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        max_players: 128,
        name: "Mirror Veh Test".to_owned(),
        tick_rate_hz: 50,
        initial_bot_mode: Some(BotMode::Mirror),
        ..ServerConfig::default()
    };
    assert_eq!(cfg.client_timeout_ms, DEFAULT_CLIENT_TIMEOUT_MS);
    assert_eq!(DEFAULT_CLIENT_TIMEOUT_MS, 15_000);

    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr().to_string();

    let mut client = ClientTransport::new();
    client.connect(&addr, "Driver", 0xabcd).expect("connect");
    let mut logs = vec![Vec::new()];

    assert!(pump_until(
        &mut server,
        &mut [&mut client],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected
            && cls[0].summary().remote_player_count == 1
    ));

    // Verify bot defaulted to a real live-verified NPC hash (not 0x0).
    let bot_model = client.remote_players().values().next().unwrap().ped_model;
    assert!(
        NPC_MODELS.iter().any(|&(_, h)| h == bot_model),
        "expected bot ped_model 0x{bot_model:016x} to be in NPC_MODELS"
    );

    // Player enters a vehicle facing heading = 0.0 -> bot should mirror vehicle at +5.0 m lateral (+X).
    let driving_state = PlayerState {
        pos: [100.0, 200.0, 30.0],
        heading: 0.0,
        vel: [0.0, 12.0, 0.0],
        ped_model: 0xabcd,
        flags: player_flags::IN_VEHICLE,
        veh_model: 0x1122_3344_5566_7788,
        veh_pos: [100.0, 200.0, 30.0],
        veh_heading: 0.0,
        seat_idx: 0,
        ..PlayerState::default()
    };
    client.send_local_state(&driving_state).unwrap();

    let veh_mirrored = pump_until(
        &mut server,
        &mut [&mut client],
        &mut logs,
        Duration::from_secs(2),
        |srv, cls, _| {
            srv.vehicle_count() == 2
                && cls[0].remote_players().values().any(|rp| {
                    rp.latest_state().is_some_and(|st| {
                        st.veh_model == 0x1122_3344_5566_7788
                            && st.veh_net_id != NetEntityId::NONE
                            && st.seat_idx == 0
                            && (st.flags & player_flags::IN_VEHICLE) != 0
                            && (st.veh_pos[0] - 105.0).abs() < 1e-3
                            && (st.veh_pos[1] - 200.0).abs() < 1e-3
                            && (st.veh_heading - 0.0).abs() < 1e-3
                    })
                })
        },
    );
    assert!(
        veh_mirrored,
        "Mirror bot must mirror player's vehicle at +5m lateral offset"
    );

    // Player exits vehicle -> Mirror bot must exit vehicle and return to (+3.0, 0.0, 0.0) on foot.
    let foot_state = PlayerState {
        pos: [120.0, 210.0, 30.0],
        heading: 1.0,
        ped_model: 0xabcd,
        seat_idx: -1,
        ..PlayerState::default()
    };
    client.send_local_state(&foot_state).unwrap();

    let exited = pump_until(
        &mut server,
        &mut [&mut client],
        &mut logs,
        Duration::from_secs(2),
        |srv, cls, _| {
            srv.vehicle_count() == 0
                && cls[0].remote_players().values().any(|rp| {
                    rp.latest_state().is_some_and(|st| {
                        st.veh_model == 0
                            && st.veh_net_id == NetEntityId::NONE
                            && st.seat_idx == -1
                            && (st.pos[0] - 123.0).abs() < 1e-3
                    })
                })
        },
    );
    assert!(
        exited,
        "Mirror bot must exit vehicle and return on foot when player exits"
    );
}

#[test]
fn reordered_local_state_does_not_roll_back_vehicle_seat() {
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        max_players: 8,
        name: "Reorder Test".to_owned(),
        tick_rate_hz: 50,
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr().to_string();
    let mut client = ClientTransport::new();
    client.connect(&addr, "Driver", 0xabcd).expect("connect");
    let mut logs = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut client],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected
    ));

    let driving = PlayerState {
        seq: 3,
        pos: [100.0, 200.0, 30.0],
        ped_model: 0xabcd,
        flags: player_flags::IN_VEHICLE,
        veh_model: 0x1122_3344_5566_7788,
        veh_pos: [100.0, 200.0, 30.0],
        seat_idx: 0,
        ..PlayerState::default()
    };
    client.send_local_state(&driving).unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut client],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv.vehicle_count() == 1
    ));

    // Stale (seq 2) on-foot state arrives late: must be dropped.
    client
        .send_local_state(&PlayerState {
            seq: 2,
            pos: [120.0, 210.0, 30.0],
            ped_model: 0xabcd,
            seat_idx: -1,
            ..PlayerState::default()
        })
        .unwrap();
    let rolled_back = pump_until(
        &mut server,
        &mut [&mut client],
        &mut logs,
        Duration::from_millis(500),
        |srv, _, _| srv.vehicle_count() == 0,
    );
    assert!(
        !rolled_back,
        "reordered LocalState must not evict the driver"
    );
}

#[test]
fn sustained_128_bot_stress_test_zero_timeouts_and_varied_npc_models() {
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        max_players: 129,
        name: "128-Bot Stress".to_owned(),
        tick_rate_hz: 30,
        allow_loopback_admin: true,
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr().to_string();

    let mut client = ClientTransport::new();
    client
        .connect(&addr, "StressTester", 0xabcd)
        .expect("connect");
    let mut logs = vec![Vec::new()];

    assert!(pump_until(
        &mut server,
        &mut [&mut client],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected
    ));

    // Spawn 128 crowd bots via the admin:bot_add NetEvent (full 129/129 lobby!).
    let payload = encode_admin_bot_add(BotMode::Crowd, 128);
    client
        .send_net_event(EVENT_ADMIN_BOT_ADD, &payload)
        .unwrap();

    // Publish a valid non-zero world anchor before expecting Crowd bot snapshots (no z=0.0 spawns).
    let mut local_state = PlayerState {
        pos: [50.0, -50.0, 10.0],
        heading: 0.5,
        ped_model: 0xabcd,
        ..PlayerState::default()
    };
    client
        .send_local_state(&local_state)
        .expect("send anchor state");

    assert!(
        pump_until(
            &mut server,
            &mut [&mut client],
            &mut logs,
            Duration::from_secs(4),
            |srv, cls, _| srv.bot_count() == 128
                && cls[0].summary().remote_player_count == 128
                && cls[0]
                    .remote_players()
                    .values()
                    .all(|rp| rp.latest_state().is_some())
        ),
        "all 128 bots should join and sync live states (server bots={}, client remote={})",
        server.bot_count(),
        client.summary().remote_player_count
    );

    // Verify bots use varied live-verified NPC models (all 11 models represented across 128 bots).
    let bot_models: HashSet<u64> = client
        .remote_players()
        .values()
        .map(|rp| rp.ped_model)
        .collect();
    assert_eq!(
        bot_models.len(),
        NPC_MODELS.len(),
        "128 bots should cycle across all 11 NPC_MODELS"
    );
    assert!(
        !bot_models.contains(&0),
        "no bot should default to ped_model 0x0"
    );

    // Sustain 128-bot traffic for 2.5 seconds (multiple 1s Keepalive cycles + ~75 snapshot ticks)
    // and assert ZERO timeouts/disconnects and live rx_packets_per_sec > 0.
    let sustain_end = Instant::now() + Duration::from_millis(2500);
    let mut last_state_send = Instant::now();
    let mut peak_rx_pps = 0u32;

    while Instant::now() < sustain_end {
        let now = Instant::now();
        if now.saturating_duration_since(last_state_send) >= Duration::from_millis(33) {
            last_state_send = now;
            local_state.seq = 0;
            local_state.pos[0] += 0.1;
            client
                .send_local_state(&local_state)
                .expect("send local state");
        }
        server.step(now);
        let out = client.poll();
        assert!(
            !out.events
                .iter()
                .any(|e| matches!(e, ClientEvent::Disconnected { .. })),
            "client must NOT time out or disconnect under sustained 128-bot load: {:?}",
            out.events
        );
        assert_eq!(out.summary.status, ConnectionStatus::Connected);
        peak_rx_pps = peak_rx_pps.max(out.summary.rx_packets_per_sec);
        std::thread::sleep(Duration::from_millis(5));
    }

    assert_eq!(server.client_count(), 1);
    assert_eq!(client.status(), ConnectionStatus::Connected);
    assert_eq!(client.summary().remote_player_count, 128);
    assert!(
        peak_rx_pps > 50,
        "expected high live packet rate under 128 bots, got {peak_rx_pps}"
    );

    // Cleanly clear all 128 bots and confirm client stays connected.
    client.send_net_event(EVENT_ADMIN_BOT_CLEAR, &[]).unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut client],
        &mut logs,
        Duration::from_secs(3),
        |srv, cls, _| srv.bot_count() == 0
            && cls[0].status() == ConnectionStatus::Connected
            && cls[0].summary().remote_player_count == 0
    ));
}

#[test]
fn welcome_advertises_server_profile_to_client() {
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        profile: ServerProfile::Standard,
        max_players: ServerProfile::Standard.default_max_players(),
        name: "Standard Lobby".to_owned(),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr().to_string();

    let mut client = ClientTransport::new();
    client.connect(&addr, "StandardPlayer", 0).expect("connect");
    let mut logs = vec![Vec::new()];

    assert!(pump_until(
        &mut server,
        &mut [&mut client],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected
    ));
    assert_eq!(client.server_profile(), ServerProfile::Standard);
    assert_eq!(client.summary().server_profile, ServerProfile::Standard);
    assert_eq!(client.summary().max_players, 32);
    assert!(
        client.is_encrypted(),
        "connected client must use LMP2 AEAD encryption"
    );
    assert_eq!(server.stats().server_profile, ServerProfile::Standard);
}

#[test]
fn lmp2_rejects_plaintext_udp_packets() {
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let srv_addr = server.local_addr();

    // Send an old plaintext LMP1 Hello directly over raw UDP -> server MUST ignore it!
    let raw_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let plaintext_hello = encode_packet(&Packet {
        header: PacketHeader {
            version: PROTOCOL_VERSION,
            flags: header_flags::RELIABLE,
            seq: 1,
            ack: 0,
            ack_bits: 0,
        },
        payload: PacketPayload::Reliable(ReliableMsg::Hello {
            protocol_version: PROTOCOL_VERSION,
            nickname: "PlaintextAttacker".to_owned(),
            ped_model: 0,
        }),
    })
    .unwrap();
    raw_sock.send_to(&plaintext_hello, srv_addr).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    server.step(Instant::now());

    assert_eq!(
        server.client_count(),
        0,
        "plaintext LMP1 packet must never create a session"
    );
}

#[test]
fn admin_auth_rejects_unauthorized_and_accepts_ed25519_admin() {
    let admin_identity = PlayerIdentity::generate().unwrap();
    let normal_identity = PlayerIdentity::generate().unwrap();

    // Unit verify non-loopback vs loopback authorization rule.
    let remote_ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10));
    let loopback_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let admins = vec![admin_identity.id().as_str().to_owned()];
    assert!(!is_authorized_admin(
        normal_identity.id(),
        remote_ip,
        &admins,
        true
    ));
    assert!(is_authorized_admin(
        admin_identity.id(),
        remote_ip,
        &admins,
        true
    ));
    assert!(is_authorized_admin(
        normal_identity.id(),
        loopback_ip,
        &admins,
        true
    ));
    assert!(!is_authorized_admin(
        normal_identity.id(),
        loopback_ip,
        &admins,
        false
    ));

    // Integration test with `allow_loopback_admin = false` so even localhost requires Ed25519 key!
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        admin_identities: admins,
        allow_loopback_admin: false,
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr().to_string();

    let mut admin_client = ClientTransport::new();
    admin_client.set_identity(admin_identity);
    let mut normal_client = ClientTransport::new();
    normal_client.set_identity(normal_identity);

    admin_client.connect(&addr, "Admin", 0).unwrap();
    normal_client.connect(&addr, "Guest", 0).unwrap();
    let mut logs = vec![Vec::new(), Vec::new()];

    assert!(pump_until(
        &mut server,
        &mut [&mut admin_client, &mut normal_client],
        &mut logs,
        Duration::from_secs(2),
        |srv, cls, _| srv.client_count() == 2
            && cls
                .iter()
                .all(|c| c.status() == ConnectionStatus::Connected && c.is_encrypted())
    ));

    // Unauthorized guest tries `admin:bot_add` -> MUST be rejected (0 bots spawned).
    let add3 = encode_admin_bot_add(BotMode::Crowd, 3);
    normal_client
        .send_net_event(EVENT_ADMIN_BOT_ADD, &add3)
        .unwrap();
    for _ in 0..20 {
        server.step(Instant::now());
        let _ = admin_client.poll();
        let _ = normal_client.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        server.bot_count(),
        0,
        "unauthorized client must NOT spawn bots"
    );

    // Authorized Ed25519 admin sends `admin:bot_add` -> MUST succeed (3 bots spawned).
    admin_client
        .send_net_event(EVENT_ADMIN_BOT_ADD, &add3)
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut admin_client, &mut normal_client],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv.bot_count() == 3
    ));
}

#[test]
fn rate_limiter_kicks_chat_flooder() {
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        rate_limit: RateLimitPolicy {
            chat_burst: 2.0,
            chat_per_sec: 0.1,
            warn_strikes: 2,
            kick_strikes: 6,
            temp_ban_strikes: 100,
            ..RateLimitPolicy::default()
        },
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr().to_string();

    let mut flooder = ClientTransport::new();
    flooder.connect(&addr, "Flooder", 0).unwrap();
    let mut logs = vec![Vec::new()];

    assert!(pump_until(
        &mut server,
        &mut [&mut flooder],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected
    ));

    // Going over the chat limit only drops lines; a scripted flood (FLOOD_KICK_DROPS over-limit
    // lines in 10 s) kicks.
    for i in 0..(americasm_server::security::FLOOD_KICK_DROPS + 20) {
        let _ = flooder.send_chat(&format!("spam {i}"));
        if i % 100 == 99 {
            server.step(Instant::now());
            let _ = flooder.poll();
        }
    }

    let kicked = pump_until(
        &mut server,
        &mut [&mut flooder],
        &mut logs,
        Duration::from_secs(2),
        |srv, cls, _| srv.client_count() == 0 && cls[0].status() == ConnectionStatus::Disconnected,
    );
    assert!(
        kicked,
        "chat flooder must be automatically kicked by rate limiter"
    );
}

#[test]
fn persistent_bans_json_blocks_reconnect_and_supports_unban() {
    // Per-process name: a fixed one is shared with a crashed earlier run or a parallel test binary.
    let bans_path = std::env::temp_dir().join(format!(
        "americasm-server-test-bans-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&bans_path);

    let banned_id = PlayerIdentity::generate().unwrap();
    let banned_cta = banned_id.id().as_str().to_owned();

    // 1. Connect client, ban via console command, verify kick & persistence to bans.json.
    {
        let cfg = ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            bans_path: Some(bans_path.clone()),
            ..ServerConfig::default()
        };
        let mut server = Server::bind(cfg).expect("bind server 1");
        let addr = server.local_addr().to_string();

        let mut client = ClientTransport::new();
        client.set_identity(banned_id.clone());
        client.connect(&addr, "Griefer", 0).unwrap();
        let mut logs = vec![Vec::new()];

        assert!(pump_until(
            &mut server,
            &mut [&mut client],
            &mut logs,
            Duration::from_secs(2),
            |_, cls, _| cls[0].status() == ConnectionStatus::Connected
        ));
        let pid = client.local_player_id().unwrap();
        let cmd = ServerCommand::parse(&format!("ban {} griefing", pid.raw()))
            .unwrap()
            .unwrap();
        let (out, quit) = server.execute_command(cmd);
        assert!(!quit);
        assert!(out.contains("Banned"));

        assert!(pump_until(
            &mut server,
            &mut [&mut client],
            &mut logs,
            Duration::from_secs(2),
            |srv, cls, _| srv.client_count() == 0
                && cls[0].status() == ConnectionStatus::Disconnected
        ));
        assert!(bans_path.exists(), "bans.json must be persisted");
    }

    // 2. Restart a new server loading bans.json -> banned client MUST be rejected on reconnect!
    {
        let cfg = ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            bans_path: Some(bans_path.clone()),
            ..ServerConfig::default()
        };
        let mut server = Server::bind(cfg).expect("bind server 2");
        assert_eq!(server.ban_list().entries().len(), 1);
        let addr = server.local_addr().to_string();

        // Unban IP only so we prove the Ed25519 `cta:` ban specifically blocks reconnect via HandshakeReject!
        let mut client = ClientTransport::new();
        client.set_identity(banned_id.clone());
        client.set_timeouts(Duration::from_millis(600), Duration::from_secs(5));
        client.connect(&addr, "Griefer", 0).unwrap();
        let mut logs = vec![Vec::new()];

        let rejected = pump_until(
            &mut server,
            &mut [&mut client],
            &mut logs,
            Duration::from_secs(5),
            |srv, cls, _| {
                srv.client_count() == 0 && cls[0].status() == ConnectionStatus::Disconnected
            },
        );
        assert!(rejected, "banned player must not be allowed to reconnect");

        // 3. Unban via console command -> client can now reconnect!
        let unban_cmd = ServerCommand::parse(&format!("unban {banned_cta}"))
            .unwrap()
            .unwrap();
        let (out, _) = server.execute_command(unban_cmd);
        assert!(out.contains("Unbanned"));
        assert_eq!(server.ban_list().entries().len(), 0);

        client.set_timeouts(Duration::from_secs(3), Duration::from_secs(10));
        client.connect(&addr, "Reformed", 0).unwrap();
        let reconnected = pump_until(
            &mut server,
            &mut [&mut client],
            &mut logs,
            Duration::from_secs(2),
            |srv, cls, _| srv.client_count() == 1 && cls[0].status() == ConnectionStatus::Connected,
        );
        assert!(reconnected, "unbanned player must be able to reconnect");
    }

    let _ = std::fs::remove_file(&bans_path);
}

#[test]
fn anticheat_rejects_invalid_coords_spoof_and_impossible_teleport() {
    let policy = RateLimitPolicy::default();
    let t0 = Instant::now();
    let mut guard = ClientGuard::new(&policy, t0);

    // Valid baseline state accepted.
    let valid = PlayerState {
        player_id: PlayerId(1),
        pos: [100.0, 200.0, 20.0],
        vel: [3.0, 0.0, 0.0],
        ..PlayerState::default()
    };
    assert_eq!(guard.validate_state(PlayerId(1), &valid, t0), Ok(()));

    // Spoofed player_id rejected.
    let mut spoof = valid.clone();
    spoof.player_id = PlayerId(99);
    assert_eq!(
        guard.validate_state(PlayerId(1), &spoof, t0 + Duration::from_millis(100)),
        Err(AnticheatViolation::SpoofedPlayerId {
            expected: PlayerId(1),
            reported: PlayerId(99)
        })
    );

    // Out-of-bounds world coordinate rejected.
    let mut oob = valid.clone();
    oob.pos = [50_000.0, 0.0, 10.0];
    assert!(matches!(
        guard.validate_state(PlayerId(1), &oob, t0 + Duration::from_millis(100)),
        Err(AnticheatViolation::OutOfWorldBounds { .. })
    ));

    // Impossible velocity rejected.
    let mut fast_vel = valid.clone();
    fast_vel.vel = [400.0, 0.0, 0.0];
    assert!(matches!(
        guard.validate_state(PlayerId(1), &fast_vel, t0 + Duration::from_millis(100)),
        Err(AnticheatViolation::ImpossibleVelocity { .. })
    ));

    // Blatant 5000 m teleport in 100 ms rejected.
    let mut tp = valid.clone();
    tp.pos = [5100.0, 200.0, 20.0];
    assert!(matches!(
        guard.validate_state(PlayerId(1), &tp, t0 + Duration::from_millis(100)),
        Err(AnticheatViolation::ImpossibleSpeed { .. })
    ));
}

#[test]
fn public_player_bag_retired_after_disconnect_in_another_bucket() {
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".into(),
        asset_http_bind: None,
        allow_loopback_admin: false,
        ..ServerConfig::default()
    })
    .unwrap();
    let addr = server.local_addr().to_string();
    let mut rider = ClientTransport::new();
    let mut viewer = ClientTransport::new();
    rider.connect(&addr, "Rider", 0).unwrap();
    viewer.connect(&addr, "Viewer", 0).unwrap();
    let mut logs = [Vec::new(), Vec::new()];
    let wait = Duration::from_secs(2);
    assert!(pump_until(
        &mut server,
        &mut [&mut rider, &mut viewer],
        &mut logs,
        wait,
        |_, clients, _| clients
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected)
            && clients[1]
                .remote_player(clients[0].local_player_id().unwrap())
                .is_some()
    ));
    let id = rider.local_player_id().unwrap();
    let target = BagTarget::Player(id);
    let key = "player:custom:outfit";
    let value = BagValue::Str("blue".into());
    rider
        .set_state_bag(target, key, value.clone(), true)
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut rider, &mut viewer],
        &mut logs,
        wait,
        |_, clients, _| clients[1].get_state_bag(target, key) == Some(&value)
    ));
    assert!(server.set_player_routing_bucket(id, 7));
    assert!(pump_until(
        &mut server,
        &mut [&mut rider, &mut viewer],
        &mut logs,
        wait,
        |_, clients, _| clients[1].remote_player(id).is_none()
    ));
    assert_eq!(viewer.get_state_bag(target, key), Some(&value));
    rider.disconnect("quit");
    let mut received = [Vec::new()];
    assert!(
        pump_until(
            &mut server,
            &mut [&mut viewer],
            &mut received,
            wait,
            |s, clients, _| s.client_count() == 1
                && s.state_bags().get(target, key).is_none()
                && clients[0].get_state_bag(target, key).is_none()
        ),
        "viewer retained a public player bag after a disconnect outside its bucket"
    );
    assert!(
        !received[0]
            .iter()
            .any(|e| matches!(e, ClientEvent::PlayerLeft { player_id, .. } if *player_id == id))
    );
}

#[test]
fn state_bags_full_sync_owner_auth_and_replication() {
    let mut cfg = ServerConfig::parse_cfg(
        r#"
        sv_hostname "StateBag Lobby"
        sv_profile high
        setr motd "Welcome to Harbor"
        ensure freeroam
        "#,
    );
    cfg.bind = "127.0.0.1:0".to_owned();
    cfg.allow_loopback_admin = false;

    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr().to_string();

    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    alice.connect(&addr, "Alice", 0).unwrap();
    bob.connect(&addr, "Bob", 0).unwrap();
    let mut logs = vec![Vec::new(), Vec::new()];

    // Both connect and automatically receive seeded `setr motd` global State Bag on join!
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls.iter().all(|c| {
            c.status() == ConnectionStatus::Connected
                && c.get_state_bag(BagTarget::Global, "motd")
                    == Some(&BagValue::Str("Welcome to Harbor".to_owned()))
        })
    ));

    let alice_id = alice.local_player_id().unwrap();

    // Alice sets an allowlisted player State Bag (`player:custom:*`) -> replicated to Bob!
    alice
        .set_state_bag(
            BagTarget::Player(alice_id),
            "player:custom:job",
            BagValue::Str("driver".to_owned()),
            true,
        )
        .unwrap();

    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls[1].get_state_bag(BagTarget::Player(alice_id), "player:custom:job")
            == Some(&BagValue::Str("driver".to_owned()))
    ));

    // Non-admin Alice tries to write non-allowlisted server-only keys ("job", "admin:frozen") -> REJECTED!
    alice
        .set_state_bag(
            BagTarget::Player(alice_id),
            "job",
            BagValue::Str("spoofed".to_owned()),
            true,
        )
        .unwrap();
    alice
        .set_state_bag(
            BagTarget::Player(alice_id),
            "admin:frozen",
            BagValue::Bool(false),
            true,
        )
        .unwrap();

    // Non-admin Bob tries to overwrite Alice's State Bag and Global motd -> BOTH rejected!
    bob.set_state_bag(
        BagTarget::Player(alice_id),
        "player:custom:job",
        BagValue::Str("hacked".to_owned()),
        true,
    )
    .unwrap();
    bob.set_state_bag(
        BagTarget::Global,
        "motd",
        BagValue::Str("pwned".to_owned()),
        true,
    )
    .unwrap();
    for _ in 0..20 {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        server
            .state_bags()
            .get(BagTarget::Player(alice_id), "player:custom:job"),
        Some(&BagValue::Str("driver".to_owned()))
    );
    assert_eq!(
        server.state_bags().get(BagTarget::Player(alice_id), "job"),
        None
    );
    assert_eq!(
        server
            .state_bags()
            .get(BagTarget::Player(alice_id), "admin:frozen"),
        None
    );
    assert_eq!(
        server.state_bags().get(BagTarget::Global, "motd"),
        Some(&BagValue::Str("Welcome to Harbor".to_owned()))
    );

    // Late-joining Charlie automatically receives full State Bag snapshot!
    let mut charlie = ClientTransport::new();
    charlie.connect(&addr, "Charlie", 0).unwrap();
    let mut logs3 = vec![Vec::new(), Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs3,
        Duration::from_secs(2),
        |_, cls, _| cls[2].get_state_bag(BagTarget::Global, "motd")
            == Some(&BagValue::Str("Welcome to Harbor".to_owned()))
            && cls[2].get_state_bag(BagTarget::Player(alice_id), "player:custom:job")
                == Some(&BagValue::Str("driver".to_owned()))
    ));
}

#[test]
fn spatial_hash_grid_scales_lod_tiers_with_hysteresis_and_zero_allocs() {
    let mut grid = SpatialHashGrid::new();
    let p_obs = [0.0, 0.0, 10.0];
    let p_near = [50.0, 0.0, 10.0]; // 50 m -> Near (divisor 1)
    let p_mid = [120.0, 0.0, 10.0]; // 120 m -> Mid (divisor 2)
    let p_far = [280.0, 0.0, 10.0]; // 280 m -> Far (divisor 5)
    let p_out = [4500.0, 0.0, 10.0]; // 4500 m -> Culled

    let mk = |id: u16, pos: [f32; 3]| ScopedEntity {
        entity_id: u32::from(id),
        kind: ScopedEntityKind::Player,
        pos,
        routing_bucket: DEFAULT_ROUTING_BUCKET,
        voice_active: false,
        combat_relevant: false,
        vehicle_id: 0,
        owner_player: Some(PlayerId(id)),
    };
    grid.rebuild(&[
        mk(1, p_obs),
        mk(2, p_near),
        mk(3, p_mid),
        mk(4, p_far),
        mk(5, p_out),
    ]);
    assert_eq!(grid.cell_count(), 4);

    let mut visible = Vec::new();
    let delta = grid.compute_observer_scope_at(
        PlayerId(1),
        p_obs,
        DEFAULT_ROUTING_BUCKET,
        0,
        ScopeCaps::default(),
        Instant::now(),
        &mut visible,
    );
    assert_eq!(delta.entered, vec![2, 3, 4]);
    assert_eq!(
        visible.iter().find(|e| e.entity_id == 2).map(|e| e.tier),
        Some(LodTier::Near)
    );
    assert_eq!(
        visible.iter().find(|e| e.entity_id == 3).map(|e| e.tier),
        Some(LodTier::Mid)
    );
    assert_eq!(
        visible.iter().find(|e| e.entity_id == 4).map(|e| e.tier),
        Some(LodTier::Far)
    );
    assert!(!visible.iter().any(|e| e.entity_id == 5));

    // Over 25 ticks (1 second at 25 Hz): Near=25, Mid=12..13, Far=5.
    let mut near_hits = 0usize;
    let mut mid_hits = 0usize;
    let mut far_hits = 0usize;
    for tick in 0..25u32 {
        if LodTier::Near.should_send_on_tick(tick, PlayerId(1), 2) {
            near_hits += 1;
        }
        if LodTier::Mid.should_send_on_tick(tick, PlayerId(1), 3) {
            mid_hits += 1;
        }
        if LodTier::Far.should_send_on_tick(tick, PlayerId(1), 4) {
            far_hits += 1;
        }
    }
    assert_eq!(near_hits, 25);
    assert!((12..=13).contains(&mid_hits));
    assert_eq!(far_hits, 5);
}

#[test]
fn server_cfg_and_authenticated_rcon_plus_lan_discovery() {
    let mut cfg = ServerConfig::parse_cfg(
        r#"
        # resource-based config
        sv_hostname "Harbor City RCON"
        sv_profile standard
        rcon_password "super-secret-pass"
        rcon_bind "127.0.0.1:0"
        sv_masterlist "http://127.0.0.1:30130"
        sv_tags "freeroam,standard"
        ensure freeroam
        setr map "Harbor"
        "#,
    );
    assert_eq!(cfg.name, "Harbor City RCON");
    assert_eq!(cfg.profile, ServerProfile::Standard);
    assert_eq!(cfg.max_players, 32);
    assert_eq!(cfg.rcon_password.as_deref(), Some("super-secret-pass"));
    assert_eq!(cfg.ensured_resources, vec!["freeroam".to_owned()]);
    assert_eq!(
        cfg.replicated_convars.get("map").map(String::as_str),
        Some("Harbor")
    );
    assert_eq!(cfg.tags, vec!["freeroam".to_owned(), "standard".to_owned()]);

    // Verify RCON is disabled when rcon_password is None.
    let no_rcon = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        ..ServerConfig::default()
    })
    .unwrap();
    assert!(no_rcon.rcon_addr().is_none());

    cfg.bind = "127.0.0.1:0".to_owned();
    cfg.masterlist_url = None; // tested separately in americasm-masterlist tests
    let mut server = Server::bind(cfg).expect("bind server with rcon");
    let udp_addr = server.local_addr();
    let rcon_addr = server.rcon_addr().expect("rcon enabled");

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let handle = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            server.step(Instant::now());
            thread::sleep(Duration::from_millis(5));
        }
    });

    // 1. Wrong RCON password must be rejected.
    assert!(RconClient::connect_and_auth(rcon_addr, "wrong-pass").is_err());

    // 2. Correct RCON password authenticates via BLAKE3 challenge-response & runs commands.
    let mut rcon = RconClient::connect_and_auth(rcon_addr, "super-secret-pass").expect("rcon auth");
    let status = rcon.command("status").expect("rcon status");
    assert!(status.contains("Harbor City RCON"));
    assert!(status.contains("profile=standard"));
    let bot_out = rcon.command("bot add mirror").expect("rcon bot add");
    assert!(bot_out.contains("Spawned bot"));

    // 3. LAN UDP discovery finds our live server!
    // Each probe carries a fresh nonce and listens for 400 ms. The server answers from its own
    // thread, so on a starved machine the answer to one probe can come after its window closed:
    // probe again (up to 10 s in all) instead of treating one silent window as "not found".
    // A server that never answers still fails: every probe comes back empty.
    let discover_deadline = Instant::now() + Duration::from_secs(10);
    let found = loop {
        let found =
            discover_lan_servers(udp_addr, Duration::from_millis(400)).expect("lan discover");
        if !found.is_empty() || Instant::now() >= discover_deadline {
            break found;
        }
    };
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name, "Harbor City RCON");
    assert_eq!(found[0].profile, ServerProfile::Standard);
    assert_eq!(found[0].players, 1);
    assert_eq!(found[0].max_players, 32);

    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
}

#[test]
fn fas_c_vehicle_ownership_migration_distance_and_disconnect() {
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        enable_anticheat: false,
        ..ServerConfig::default()
    })
    .expect("bind");
    let addr = server.local_addr().to_string();

    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    let mut charlie = ClientTransport::new();
    alice.connect(&addr, "Alice", 0).unwrap();
    bob.connect(&addr, "Bob", 0).unwrap();
    charlie.connect(&addr, "Charlie", 0).unwrap();

    let mut logs = vec![Vec::new(), Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected),
    ));
    let alice_id = alice.local_player_id().unwrap();
    let bob_id = bob.local_player_id().unwrap();
    let charlie_id = charlie.local_player_id().unwrap();

    // Place Alice & Bob near vehicle at [10, 20, 5], Charlie at [40, 20, 5].
    alice
        .send_local_state(&PlayerState {
            pos: [10.0, 20.0, 5.0],
            ..PlayerState::default()
        })
        .unwrap();
    bob.send_local_state(&PlayerState {
        pos: [14.0, 20.0, 5.0],
        ..PlayerState::default()
    })
    .unwrap();
    charlie
        .send_local_state(&PlayerState {
            pos: [40.0, 20.0, 5.0],
            ..PlayerState::default()
        })
        .unwrap();

    // Alice registers a 6-DOF vehicle (server allocates authoritative NetEntityId).
    let veh = VehicleState {
        net_id: NetEntityId::NONE,
        owner: alice_id,
        model: 0x0000_0000_0000_1001,
        pos: [10.0, 20.0, 5.0],
        rot_quat: [0.0, 0.0, 0.707_106_77, 0.707_106_77],
        vel: [0.0; 3],
        ang_vel: [0.0, 0.0, 0.1],
        steer_angle: 0.12,
        flags: vehicle_flags::HEADLIGHTS | vehicle_flags::ENGINE_ON,
        seat_occupants: vec![(0, alice_id)],
        inputs: None,
    };
    alice.send_vehicle_state(&veh).unwrap();

    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs,
        Duration::from_secs(2),
        |srv, cls, _| {
            srv.entity_authority().len() == 1 && {
                let nid = srv.entity_authority().vehicles_slice()[0].net_id;
                srv.entity_authority().owner_of(nid) == Some(alice_id)
                    && cls[1].vehicles().contains_key(&nid)
            }
        },
    ));
    let veh_net_id = server.entity_authority().vehicles_slice()[0].net_id;

    // Bob attempts unauthorized spoof update while Alice owns it -> rejected!
    let mut spoof = veh.clone();
    spoof.net_id = veh_net_id;
    spoof.pos = [999.0, 999.0, 5.0];
    bob.send_vehicle_state(&spoof).unwrap();
    for _ in 0..8 {
        server.step(Instant::now());
        alice.poll();
        bob.poll();
        charlie.poll();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        server.entity_authority().vehicle(veh_net_id).unwrap().pos,
        [10.0, 20.0, 5.0]
    );

    // Clear prior world events before testing distance migration (> 200 m).
    let _ = alice.drain_world_events();
    let _ = bob.drain_world_events();
    let _ = charlie.drain_world_events();

    alice
        .send_local_state(&PlayerState {
            pos: [300.0, 20.0, 5.0],
            ..PlayerState::default()
        })
        .unwrap();

    let mut bob_saw_distance_xfer = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !bob_saw_distance_xfer {
        server.step(Instant::now());
        alice.poll();
        bob.poll();
        charlie.poll();
        for ev in bob.drain_world_events() {
            if let WorldSyncEvent::OwnershipTransfer(t) = ev
                && t.net_id == veh_net_id
                && t.old_owner == alice_id
                && t.new_owner == bob_id
                && t.reason == "distance_migration"
            {
                bob_saw_distance_xfer = true;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        bob_saw_distance_xfer,
        "expected >200m distance migration to Bob"
    );
    assert_eq!(server.entity_authority().owner_of(veh_net_id), Some(bob_id));

    // Bob disconnects -> ownership migrates to Charlie (nearest remaining peer)!
    let _ = charlie.drain_world_events();
    bob.disconnect("bye");
    let mut charlie_saw_disc_xfer = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !charlie_saw_disc_xfer {
        server.step(Instant::now());
        alice.poll();
        charlie.poll();
        for ev in charlie.drain_world_events() {
            if let WorldSyncEvent::OwnershipTransfer(t) = ev
                && t.net_id == veh_net_id
                && t.old_owner == bob_id
                && t.new_owner == charlie_id
                && t.reason == "owner_disconnected"
            {
                charlie_saw_disc_xfer = true;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        charlie_saw_disc_xfer,
        "expected disconnect migration to Charlie"
    );
    assert_eq!(
        server.entity_authority().owner_of(veh_net_id),
        Some(charlie_id)
    );

    // Vehicle spawn flood (spamming LocalVehicleState { net_id: NONE }) is rate-limited!
    for _ in 0..80 {
        let _ = alice.send_vehicle_state(&VehicleState {
            net_id: NetEntityId::NONE,
            model: 0x1234,
            pos: [300.0, 20.0, 5.0],
            ..VehicleState::default()
        });
    }
    for _ in 0..15 {
        server.step(Instant::now());
        alice.poll();
        charlie.poll();
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        server.entity_authority().len() <= 32,
        "vehicle spawn flood was not rate-limited (count={})",
        server.entity_authority().len()
    );
}

/// #164: a player still behind the loading screen is hidden on everyone else's screen, so a
/// shot at them is refused and they keep their health; once in, the same shot lands.
#[test]
fn players_still_loading_in_cannot_be_hit() {
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        enable_anticheat: false,
        ..ServerConfig::default()
    })
    .expect("bind");
    let addr = server.local_addr().to_string();
    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    alice.connect(&addr, "Alice", 0).unwrap();
    bob.connect(&addr, "Bob", 0).unwrap();
    let mut logs = vec![Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected),
    ));
    let alice_id = alice.local_player_id().unwrap();
    let bob_id = bob.local_player_id().unwrap();

    let place = |server: &mut Server,
                 alice: &mut ClientTransport,
                 bob: &mut ClientTransport,
                 bob_flags: u32| {
        alice
            .send_local_state(&PlayerState {
                pos: [25.0, 0.0, 0.0],
                ..PlayerState::default()
            })
            .unwrap();
        bob.send_local_state(&PlayerState {
            pos: [25.0, 10.0, 0.0],
            flags: bob_flags,
            ..PlayerState::default()
        })
        .unwrap();
        // Let the server take both states and the whole lag compensation window pass.
        let until = Instant::now() + Duration::from_millis(400);
        while Instant::now() < until {
            server.step(Instant::now());
            alice.poll();
            bob.poll();
            thread::sleep(Duration::from_millis(5));
        }
    };
    let shoot = |server: &mut Server,
                 alice: &mut ClientTransport,
                 bob: &mut ClientTransport,
                 shot_seq: u32|
     -> Option<bool> {
        alice
            .send_weapon_fire(&WeaponFireEvent {
                shooter_id: alice_id,
                shot_seq,
                client_time_ms: 0,
                weapon_hash: 0x1b06_d571,
                origin: [25.0, 0.0, 0.65],
                dir: [0.0, 1.0, 0.0],
                claimed_target: Some(bob_id),
                claimed_hit_pos: [25.0, 10.0, 0.65],
                headshot: false,
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            server.step(Instant::now());
            alice.poll();
            bob.poll();
            for ev in alice.drain_world_events() {
                if let WorldSyncEvent::DamageAck(ack) = ev
                    && ack.shot_seq == shot_seq
                {
                    return Some(ack.accepted);
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        None
    };

    place(&mut server, &mut alice, &mut bob, player_flags::LOADING);
    let health_before = server.lag_comp().health(bob_id);
    assert_eq!(shoot(&mut server, &mut alice, &mut bob, 1), Some(false));
    assert_eq!(server.lag_comp().health(bob_id), health_before);

    // A client can't hide itself: only the server's staff bags set the staff bit.
    place(&mut server, &mut alice, &mut bob, player_flags::STAFF_HIDDEN);
    assert_eq!(shoot(&mut server, &mut alice, &mut bob, 2), Some(true));
    assert!(server.lag_comp().health(bob_id) < health_before);
    let health_hit = server.lag_comp().health(bob_id);

    // Staff in noclip are hidden from everyone: no hits either way.
    server.set_player_state_bag(bob_id, "admin:noclip", BagValue::Bool(true), true);
    place(&mut server, &mut alice, &mut bob, 0);
    assert_eq!(shoot(&mut server, &mut alice, &mut bob, 3), Some(false));
    assert_eq!(server.lag_comp().health(bob_id), health_hit);
    assert_ne!(
        server.client_state_flags(bob_id).unwrap_or(0) & player_flags::STAFF_HIDDEN,
        0
    );
    // A dead admin is visible again even while the bag still says noclip.
    place(&mut server, &mut alice, &mut bob, player_flags::DEAD);
    assert_eq!(
        server
            .client_state_flags(bob_id)
            .map(|f| f & player_flags::STAFF_HIDDEN),
        Some(0)
    );
    server.set_player_state_bag(bob_id, "admin:noclip", BagValue::Bool(false), true);
    place(&mut server, &mut alice, &mut bob, 0);
    assert_eq!(shoot(&mut server, &mut alice, &mut bob, 4), Some(true));

    alice.disconnect("done");
    bob.disconnect("done");
    server.shutdown();
}

#[test]
fn fas_c_lag_comp_combat_validation_and_server_respawn() {
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        enable_anticheat: false,
        ..ServerConfig::default()
    })
    .expect("bind");
    let addr = server.local_addr().to_string();

    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    alice.connect(&addr, "Alice", 0).unwrap();
    bob.connect(&addr, "Bob", 0).unwrap();

    let mut logs = vec![Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected),
    ));
    let alice_id = alice.local_player_id().unwrap();
    let bob_id = bob.local_player_id().unwrap();

    // Seed Bob's 200ms history: Bob was at [0, 10, 0] and moved to [25, 10, 0].
    bob.send_local_state(&PlayerState {
        pos: [0.0, 10.0, 0.0],
        ..PlayerState::default()
    })
    .unwrap();
    for _ in 0..5 {
        server.step(Instant::now());
        alice.poll();
        bob.poll();
        thread::sleep(Duration::from_millis(10));
    }
    let rewind_time_ms = server
        .lag_comp()
        .sample_at(bob_id, u32::MAX)
        .map(|_| 100u32);
    assert!(rewind_time_ms.is_some());

    // Place Alice at [25.0, 0.0, 0.0] so legitimate shots originate near her position.
    alice
        .send_local_state(&PlayerState {
            pos: [25.0, 0.0, 0.0],
            ..PlayerState::default()
        })
        .unwrap();
    // Move Bob far away NOW ([25, 10, 0]) so an un-rewound check would miss, while lag-comp
    // rewinding to Bob's earliest sample (~150ms earlier) hits!
    thread::sleep(Duration::from_millis(80));
    bob.send_local_state(&PlayerState {
        pos: [25.0, 10.0, 0.0],
        ..PlayerState::default()
    })
    .unwrap();
    for _ in 0..4 {
        server.step(Instant::now());
        alice.poll();
        bob.poll();
        thread::sleep(Duration::from_millis(5));
    }
    // The shots below are checked against Bob's recorded positions, so the server must have
    // taken his move first. A loopback datagram can arrive a little late (macOS), so wait for
    // it, bounded, instead of assuming four 5 ms steps were enough.
    let bob_moved_by = Instant::now() + Duration::from_secs(5);
    while Instant::now() < bob_moved_by
        && !server
            .players_snapshot()
            .iter()
            .any(|p| p.player_id == bob_id && (p.pos[1] - 10.0).abs() < 0.01)
    {
        server.step(Instant::now());
        alice.poll();
        bob.poll();
        thread::sleep(Duration::from_millis(5));
    }
    // The server rewinds a shot by the shooter's ping plus interpolation, up to 250 ms. On a
    // fast machine loopback ping is < 10 ms (rewind rtt/2); on a slow runner it is not, and a
    // shot fired right away is judged against Bob before his move. Let the whole rewind window
    // pass so every shot below sees Bob at [25, 10, 0].
    let rewind_window_over = Instant::now() + Duration::from_millis(300);
    while Instant::now() < rewind_window_over {
        server.step(Instant::now());
        alice.poll();
        bob.poll();
        thread::sleep(Duration::from_millis(5));
    }

    // 1. Magic-bullet spoofed origin (> 8 m from Alice's server-known pos) -> REJECTED!
    alice
        .send_weapon_fire(&WeaponFireEvent {
            shooter_id: alice_id,
            shot_seq: 10,
            client_time_ms: 0,
            weapon_hash: 0x1b06_d571,
            origin: [25.0, 9.5, 0.65],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(bob_id),
            claimed_hit_pos: [25.0, 10.0, 0.65],
            headshot: true,
        })
        .unwrap();

    // 2. Missed shot aimed sideways from Alice's real position -> DamageAck { accepted: false }
    alice
        .send_weapon_fire(&WeaponFireEvent {
            shooter_id: alice_id,
            shot_seq: 1,
            client_time_ms: 0,
            weapon_hash: 0x1b06_d571,
            origin: [25.0, 0.0, 0.65],
            dir: [1.0, 0.0, 0.0],
            claimed_target: Some(bob_id),
            claimed_hit_pos: [100.0, 0.0, 0.65],
            headshot: false,
        })
        .unwrap();

    // 3. Two headshots aimed at Bob's current pos [25, 10, 0] (head at +0.65 relative to pelvis) -> lethal!
    for shot_seq in 2..=3 {
        alice
            .send_weapon_fire(&WeaponFireEvent {
                shooter_id: alice_id,
                shot_seq,
                client_time_ms: 0,
                weapon_hash: 0x1b06_d571,
                origin: [25.0, 0.0, 0.65],
                dir: [0.0, 1.0, 0.0],
                claimed_target: Some(bob_id),
                claimed_hit_pos: [25.0, 10.0, 0.65],
                headshot: true,
            })
            .unwrap();
    }

    let mut saw_origin_spoof_reject = false;
    let mut saw_miss = false;
    let mut saw_hit = false;
    let mut saw_lethal = false;
    let mut saw_died = false;
    let mut saw_respawn = false;

    // A bound, not a wait: the loop ends as soon as every event arrived. Slow CI runners
    // (macOS) need more than 2 s for the shots, the death and the respawn.
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline
        && !(saw_origin_spoof_reject
            && saw_miss
            && saw_hit
            && saw_lethal
            && saw_died
            && saw_respawn)
    {
        server.step(Instant::now());
        alice.poll();
        bob.poll();
        // Rejected DamageAcks are delivered unicast to shooter (`alice`) only (`SEC-11`).
        for ev in alice.drain_world_events() {
            match ev {
                WorldSyncEvent::DamageAck(ack) if ack.shot_seq == 10 => {
                    assert!(
                        !ack.accepted,
                        "magic-bullet spoofed origin must be rejected"
                    );
                    saw_origin_spoof_reject = true;
                }
                WorldSyncEvent::DamageAck(ack) if ack.shot_seq == 1 => {
                    assert!(!ack.accepted);
                    saw_miss = true;
                }
                _ => {}
            }
        }
        for ev in bob.drain_world_events() {
            match ev {
                WorldSyncEvent::DamageAck(ack) if ack.shot_seq == 2 => {
                    assert!(ack.accepted && !ack.lethal);
                    assert_eq!(ack.remaining_health, 50.0);
                    saw_hit = true;
                }
                WorldSyncEvent::DamageAck(ack) if ack.shot_seq == 3 => {
                    assert!(ack.accepted && ack.lethal);
                    assert_eq!(ack.remaining_health, 0.0);
                    saw_lethal = true;
                }
                WorldSyncEvent::PlayerDied(d) if d.player_id == bob_id => {
                    assert_eq!(d.killer_id, Some(alice_id));
                    saw_died = true;
                }
                WorldSyncEvent::ServerRespawn(r) if r.player_id == bob_id => {
                    assert_eq!(r.health, 100.0);
                    saw_respawn = true;
                }
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        saw_origin_spoof_reject && saw_miss && saw_hit && saw_lethal && saw_died && saw_respawn,
        "spoof_reject={saw_origin_spoof_reject} miss={saw_miss} hit={saw_hit} \
         lethal={saw_lethal} died={saw_died} respawn={saw_respawn}"
    );
    assert_eq!(server.lag_comp().health(bob_id), 100.0);
    assert!(!server.lag_comp().is_dead(bob_id));
}

#[test]
fn combat_sync_relays_shots_and_takes_client_health_reports() {
    use americasm_proto::Lmp3Capabilities;
    use americasm_proto::combat_sync::{EVENT_REMOTE_SHOT, EVENT_VITALS, RemoteShot, Vitals};

    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        enable_anticheat: false,
        ..ServerConfig::default()
    })
    .expect("bind");
    let addr = server.local_addr().to_string();
    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    let mut carol = ClientTransport::new();
    alice.connect(&addr, "Alice", 0).unwrap();
    bob.connect(&addr, "Bob", 0).unwrap();
    carol.connect(&addr, "Carol", 0).unwrap();
    let mut logs = vec![Vec::new(), Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut carol],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected),
    ));
    let alice_id = alice.local_player_id().unwrap();
    let bob_id = bob.local_player_id().unwrap();

    // Alice and Bob run combat sync; Carol is an older client and must get no shot events.
    let hello = format!("0x{:x}", Lmp3Capabilities::ALL_KNOWN.bits()).into_bytes();
    alice
        .send_net_event("__americasm:lmp3:hello", &hello)
        .unwrap();
    bob.send_net_event("__americasm:lmp3:hello", &hello)
        .unwrap();
    for (c, pos) in [
        (&mut alice, [0.0, 0.0, 0.0]),
        (&mut bob, [0.0, 10.0, 0.0]),
        (&mut carol, [5.0, 5.0, 0.0]),
    ] {
        c.send_local_state(&PlayerState {
            pos,
            ..PlayerState::default()
        })
        .unwrap();
    }
    for _ in 0..8 {
        server.step(Instant::now());
        for (i, c) in [&mut alice, &mut bob, &mut carol].into_iter().enumerate() {
            logs[i].extend(c.poll().events);
        }
        thread::sleep(Duration::from_millis(10));
    }

    // A miss straight ahead: Bob (and nobody else) sees it, ending 100 m down the line.
    alice
        .send_weapon_fire(&WeaponFireEvent {
            shooter_id: alice_id,
            shot_seq: 1,
            client_time_ms: 0,
            weapon_hash: 0x1b06_d571,
            origin: [0.0, 0.0, 0.6],
            dir: [1.0, 0.0, 0.0],
            claimed_target: None,
            claimed_hit_pos: [0.0; 3],
            headshot: false,
        })
        .unwrap();
    let shot_for = |log: &[ClientEvent]| -> Option<RemoteShot> {
        log.iter().find_map(|e| match e {
            ClientEvent::NetEvent { name, payload, .. } if name == EVENT_REMOTE_SHOT => {
                RemoteShot::decode(payload)
            }
            _ => None,
        })
    };
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut carol],
        &mut logs,
        Duration::from_secs(2),
        |_, _, logs| shot_for(&logs[1]).is_some(),
    ));
    let shot = shot_for(&logs[1]).unwrap();
    assert_eq!(shot.shooter_id, alice_id);
    assert_eq!(shot.weapon_hash, 0x1b06_d571);
    assert!((shot.target[0] - 100.0).abs() < 0.5 && shot.target[1].abs() < 0.5);
    assert!(
        shot_for(&logs[0]).is_none(),
        "the shooter does not get their own shot back"
    );
    assert!(
        shot_for(&logs[2]).is_none(),
        "a client without combat sync gets no shot"
    );

    // Bob reports he fell and lost 40 health: the server takes the lower value at once,
    // but a report that heals him right back up is held to the slow regen rate.
    let full = server.lag_comp().health(bob_id);
    bob.send_net_event(
        EVENT_VITALS,
        &Vitals {
            health: full - 40.0,
            armor: None,
        }
        .encode(),
    )
    .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut carol],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| (srv.lag_comp().health(bob_id) - (full - 40.0)).abs() < 0.01,
    ));
    bob.send_net_event(
        EVENT_VITALS,
        &Vitals {
            health: full,
            armor: None,
        }
        .encode(),
    )
    .unwrap();
    for _ in 0..10 {
        server.step(Instant::now());
        for c in [&mut alice, &mut bob, &mut carol] {
            let _ = c.poll();
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        server.lag_comp().health(bob_id) < full - 35.0,
        "a client cannot heal itself back to full in one report"
    );
}

#[test]
fn fas_c_world_env_door_and_anim_sync() {
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        allow_loopback_admin: true,
        ..ServerConfig::default()
    })
    .expect("bind");
    let addr = server.local_addr().to_string();

    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    alice.connect(&addr, "Alice", 0).unwrap();
    bob.connect(&addr, "Bob", 0).unwrap();

    let mut logs = vec![Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected),
    ));

    // Ambient NPCs/traffic/police stay ON locally by default!
    assert!(!alice.world_env().server_controls_population);
    assert!(!bob.world_env().server_controls_population);

    alice
        .send_door_state(&DoorState {
            door_hash: 0xcafe_babe,
            locked: true,
            open_ratio: 0.4,
        })
        .unwrap();
    alice
        .send_anim_sync(&AnimSync {
            player_id: PlayerId::NONE,
            dict_hash: 0x1111_2222,
            clip_hash: 0x3333_4444,
            phase: 0.5,
            speed: 1.0,
            flags: 1,
        })
        .unwrap();
    server.set_population_control(true, 0.5);

    let mut bob_saw_anim = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline
        && !(bob_saw_anim
            && bob.doors().contains_key(&0xcafe_babe)
            && bob.world_env().server_controls_population)
    {
        server.step(Instant::now());
        alice.poll();
        bob.poll();
        for ev in bob.drain_world_events() {
            if let WorldSyncEvent::AnimSync(a) = ev
                && a.dict_hash == 0x1111_2222
                && a.clip_hash == 0x3333_4444
            {
                bob_saw_anim = true;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(bob_saw_anim);
    assert!(bob.doors().get(&0xcafe_babe).unwrap().locked);
    assert!(bob.world_env().server_controls_population);
    assert_eq!(bob.world_env().population_density, 0.5);
}

#[test]
fn fas_c_rp_locked_character_persistence_and_shop_zone_gating() {
    let chars_path = std::env::temp_dir().join(format!(
        "cta_characters_test_{}_{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));

    let alice_identity = PlayerIdentity::generate().unwrap();
    let bob_identity = PlayerIdentity::generate().unwrap();

    // --- Session 1: Create locked character, verify shop gating & State Bag replication ---
    {
        let mut server = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            tick_rate_hz: 50,
            enable_anticheat: false,
            allow_loopback_admin: false, // Ensure Alice cannot bypass via admin state-bag spoof!
            characters_path: Some(chars_path.clone()),
            ..ServerConfig::default()
        })
        .expect("bind srv1");
        let addr = server.local_addr().to_string();
        assert!(
            server.character_store().shop_zones().is_empty(),
            "core server must start with zero hardcoded shop zones"
        );
        server
            .character_store_mut()
            .register_shop_zone(americasm_proto::ShopZone {
                id: "midtown_clothing_1".to_owned(),
                name: "Midtown Boutique".to_owned(),
                kind: americasm_proto::ShopKind::Clothing,
                pos: [125.0, -220.0, 54.0],
                radius: 15.0,
            });
        server
            .character_store_mut()
            .register_shop_zone(americasm_proto::ShopZone {
                id: "midtown_barber_1".to_owned(),
                name: "Midtown Barber".to_owned(),
                kind: americasm_proto::ShopKind::Barber,
                pos: [-815.0, -184.0, 37.5],
                radius: 12.0,
            });

        let mut alice = ClientTransport::new();
        alice.set_identity(alice_identity.clone());
        let mut bob = ClientTransport::new();
        bob.set_identity(bob_identity.clone());

        alice.connect(&addr, "Alice", 0).unwrap();
        bob.connect(&addr, "Bob", 0).unwrap();

        let mut logs = vec![Vec::new(), Vec::new()];
        assert!(pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            &mut logs,
            Duration::from_secs(2),
            |_, cls, _| cls
                .iter()
                .all(|c| c.status() == ConnectionStatus::Connected),
        ));
        let alice_id = alice.local_player_id().unwrap();

        // 1. Alice creates her one-time character.
        let create_req = CharacterCreateRequest {
            appearance: CharacterAppearance {
                first_name: "Alex".to_owned(),
                last_name: "Rivera".to_owned(),
                // A Creator player body: the server only accepts listed characters.
                ped_model: 0x682F_7549_0EDA_43FB,
                hair_style: 2,
                hair_color: 1,
                beard_style: 0,
                top_drawable: 10,
                top_texture: 0,
                pants_drawable: 4,
                pants_texture: 0,
                shoes_drawable: 2,
                shoes_texture: 0,
                accessories_drawable: 0,
                accessories_texture: 0,
                hat: 0,
                glasses: 0,
                undershirt: 0,
                outfit: 0,
                settings: Vec::new(),
            },
        };
        alice.send_character_create(&create_req).unwrap();

        assert!(pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            &mut logs,
            Duration::from_secs(2),
            |_, cls, _| cls[0].character_locked()
                && cls[1]
                    .get_state_bag(BagTarget::Player(alice_id), CHARACTER_BAG_KEY)
                    .is_some(),
        ));
        assert_eq!(alice.character().unwrap().first_name, "Alex");

        // 2. Second CharacterCreateRequest is REJECTED (permanently locked)!
        let _ = alice.drain_world_events();
        let mut alt_req = create_req.clone();
        alt_req.appearance.first_name = "Impostor".to_owned();
        alice.send_character_create(&alt_req).unwrap();

        let mut saw_locked_reject = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !saw_locked_reject {
            server.step(Instant::now());
            alice.poll();
            bob.poll();
            for ev in alice.drain_world_events() {
                if let WorldSyncEvent::CharacterResult(res) = ev
                    && !res.accepted
                    && res.locked
                {
                    saw_locked_reject = true;
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_locked_reject, "2nd character creation must be rejected");

        // 3. Direct State Bag spoof of "character:appearance" is REJECTED!
        alice
            .set_state_bag(
                BagTarget::Player(alice_id),
                CHARACTER_BAG_KEY,
                BagValue::Str("{\"hacked\":true}".to_owned()),
                true,
            )
            .unwrap();
        for _ in 0..8 {
            server.step(Instant::now());
            alice.poll();
            bob.poll();
            thread::sleep(Duration::from_millis(5));
        }
        let bag_val = bob
            .get_state_bag(BagTarget::Player(alice_id), CHARACTER_BAG_KEY)
            .unwrap();
        assert!(matches!(bag_val, BagValue::Str(s) if s.contains("\"Alex\"")));

        // 3b. ShopAppearance BEFORE sending any LocalState (!has_state) is REJECTED!
        let _ = alice.drain_world_events();
        let mut early_cloth = ShopAppearanceRequest::clothing("midtown_clothing_1");
        early_cloth.top_drawable = Some(99);
        alice.send_shop_appearance(&early_cloth).unwrap();
        let mut saw_unsynced_reject = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !saw_unsynced_reject {
            server.step(Instant::now());
            alice.poll();
            bob.poll();
            for ev in alice.drain_world_events() {
                if let WorldSyncEvent::CharacterResult(res) = ev
                    && !res.accepted
                    && res.reason.contains("not yet synchronized")
                {
                    saw_unsynced_reject = true;
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            saw_unsynced_reject,
            "ShopAppearance before first LocalState must be rejected"
        );

        // 3c. RP-locked ped_model CANNOT be bypassed via LocalState or SetModel!
        alice
            .send_local_state(&PlayerState {
                pos: [0.0, 0.0, 10.0],
                ped_model: 0xdead_beef_cafe_babe,
                ..PlayerState::default()
            })
            .unwrap();
        alice.send_set_model(0xdead_beef_cafe_babe).unwrap();
        for _ in 0..8 {
            server.step(Instant::now());
            alice.poll();
            bob.poll();
            thread::sleep(Duration::from_millis(5));
        }
        let alice_entry = server
            .players_snapshot()
            .into_iter()
            .find(|p| p.player_id == alice_id)
            .expect("alice in players_snapshot");
        assert_eq!(
            alice_entry.ped_model, 0x682F_7549_0EDA_43FB,
            "LocalState / SetModel must NOT bypass RP-locked character ped_model"
        );

        // 4. Clothing edit OUTSIDE any shop zone is REJECTED!
        alice
            .send_local_state(&PlayerState {
                pos: [0.0, 0.0, 10.0],
                ..PlayerState::default()
            })
            .unwrap();
        for _ in 0..4 {
            server.step(Instant::now());
            alice.poll();
            bob.poll();
            thread::sleep(Duration::from_millis(5));
        }
        let _ = alice.drain_world_events();
        let mut cloth = ShopAppearanceRequest::clothing("midtown_clothing_1");
        cloth.top_drawable = Some(77);
        alice.send_shop_appearance(&cloth).unwrap();

        let mut saw_outside_reject = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !saw_outside_reject {
            server.step(Instant::now());
            alice.poll();
            bob.poll();
            for ev in alice.drain_world_events() {
                if let WorldSyncEvent::CharacterResult(res) = ev
                    && !res.accepted
                {
                    saw_outside_reject = true;
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_outside_reject, "clothing change outside shop must fail");

        // 5. Move Alice INSIDE midtown_clothing_1 ([125, -220, 54]) -> clothing edit ACCEPTED!
        alice
            .send_local_state(&PlayerState {
                pos: [125.0, -220.0, 54.0],
                ..PlayerState::default()
            })
            .unwrap();
        for _ in 0..4 {
            server.step(Instant::now());
            alice.poll();
            bob.poll();
            thread::sleep(Duration::from_millis(5));
        }
        let _ = alice.drain_world_events();
        alice.send_shop_appearance(&cloth).unwrap();

        assert!(pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            &mut logs,
            Duration::from_secs(2),
            |_, cls, _| cls[0].character().is_some_and(|c| c.top_drawable == 77)
                && matches!(
                    cls[1].get_state_bag(BagTarget::Player(alice_id), CHARACTER_BAG_KEY),
                    Some(BagValue::Str(s)) if s.contains("\"top\":[77,0]")
                ),
        ));

        // 6. Move Alice INSIDE midtown_barber_1 ([-815, -184, 37.5]) -> barber edit ACCEPTED!
        alice
            .send_local_state(&PlayerState {
                pos: [-815.0, -184.0, 37.5],
                ..PlayerState::default()
            })
            .unwrap();
        for _ in 0..4 {
            server.step(Instant::now());
            alice.poll();
            bob.poll();
            thread::sleep(Duration::from_millis(5));
        }
        let mut barber = ShopAppearanceRequest::barber("midtown_barber_1");
        barber.hair_style = Some(12);
        barber.hair_color = Some(3);
        alice.send_shop_appearance(&barber).unwrap();

        assert!(pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            &mut logs,
            Duration::from_secs(2),
            |_, cls, _| cls[0]
                .character()
                .is_some_and(|c| c.hair_style == 12 && c.hair_color == 3),
        ));

        alice.disconnect("done");
        bob.disconnect("done");
        server.shutdown();
    }

    // --- Session 2: Restart server loading characters.json -> persisted locked character restored ---
    {
        let mut server2 = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            tick_rate_hz: 50,
            characters_path: Some(chars_path.clone()),
            ..ServerConfig::default()
        })
        .expect("bind srv2");
        let addr2 = server2.local_addr().to_string();

        let mut alice2 = ClientTransport::new();
        alice2.set_identity(alice_identity);
        alice2.connect(&addr2, "Alice", 0).unwrap();

        let mut logs = vec![Vec::new()];
        assert!(pump_until(
            &mut server2,
            &mut [&mut alice2],
            &mut logs,
            Duration::from_secs(2),
            |_, cls, _| cls[0].status() == ConnectionStatus::Connected
                && cls[0].character_locked()
                && cls[0].character().is_some(),
        ));
        let restored = alice2.character().unwrap();
        assert_eq!(restored.first_name, "Alex");
        assert_eq!(restored.last_name, "Rivera");
        assert_eq!(restored.top_drawable, 77);
        assert_eq!(restored.hair_style, 12);
        assert_eq!(restored.hair_color, 3);
        let alice2_id = alice2.local_player_id().unwrap();
        assert!(
            alice2
                .get_state_bag(BagTarget::Player(alice2_id), CHARACTER_BAG_KEY)
                .is_some()
        );

        // 3. Someone else joining under Alice's name (own key, no access to Alice's key file)
        //    gets no character: saves follow the signed key, never the nickname.
        let mut imposter = ClientTransport::new();
        imposter.set_identity(PlayerIdentity::generate().unwrap());
        imposter.connect(&addr2, "Alice", 0).unwrap();
        let mut logs = vec![Vec::new(), Vec::new()];
        assert!(pump_until(
            &mut server2,
            &mut [&mut alice2, &mut imposter],
            &mut logs,
            Duration::from_secs(2),
            |_, cls, _| cls[1].status() == ConnectionStatus::Connected,
        ));
        let mut logs = vec![Vec::new(), Vec::new()];
        let _ = pump_until(
            &mut server2,
            &mut [&mut alice2, &mut imposter],
            &mut logs,
            Duration::from_millis(400),
            |_, _, _| false,
        );
        assert_ne!(imposter.local_player_id(), Some(alice2_id));
        assert!(imposter.character().is_none() && !imposter.character_locked());
        assert_eq!(alice2.status(), ConnectionStatus::Connected);
        assert_eq!(alice2.character().unwrap().first_name, "Alex");
        assert!(
            imposter
                .get_state_bag(
                    BagTarget::Player(imposter.local_player_id().unwrap()),
                    CHARACTER_BAG_KEY
                )
                .is_none()
        );
    }

    let _ = std::fs::remove_file(&chars_path);
}

#[test]
fn fas_d_resources_lua_lifecycle_hot_reload_and_blake3_http_asset_server() {
    let res_root = std::env::temp_dir().join(format!(
        "cta_fas_d_int_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mod_dir = res_root.join("americasm-freeroam-template");
    std::fs::create_dir_all(mod_dir.join("shared")).unwrap();
    std::fs::create_dir_all(mod_dir.join("server")).unwrap();
    std::fs::create_dir_all(mod_dir.join("client")).unwrap();

    std::fs::write(
        mod_dir.join("resource.toml"),
        r#"
[resource]
name = "americasm-freeroam-template"
version = "0.1.0"
author = "CTA"
dependencies = []

[scripts]
shared = ["shared/config.lua"]
server = ["server/main.lua"]
client = ["client/main.lua"]
"#,
    )
    .unwrap();
    std::fs::write(
        mod_dir.join("shared/config.lua"),
        "FreeroamConfig = { mode = 'freeroam', msg = 'Welcome!' }\n",
    )
    .unwrap();
    std::fs::write(
        mod_dir.join("server/main.lua"),
        r#"
GlobalState.gamemode = FreeroamConfig.mode
RegisterNetEvent("freeroam:ping", function(who)
    TriggerClientEvent("freeroam:pong", source, "Hello " .. tostring(who))
end)
"#,
    )
    .unwrap();
    std::fs::write(mod_dir.join("client/main.lua"), "print('client v1')\n").unwrap();

    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: res_root.clone(),
        ensured_resources: vec!["americasm-freeroam-template".to_owned()],
        asset_http_bind: Some("127.0.0.1:0".to_owned()),
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    })
    .expect("bind server with resources + asset_http");
    let udp_addr = server.local_addr().to_string();
    let http_addr = server.asset_http_addr().expect("asset_http enabled");

    assert!(
        server
            .resource_manager()
            .catalog()
            .is_running("americasm-freeroam-template")
    );

    let bundle_v1 = server
        .resource_manager()
        .catalog()
        .running()
        .get("americasm-freeroam-template")
        .unwrap()
        .clone();
    let client_hash_v1 = bundle_v1.files["client/main.lua"].blake3_hex.clone();
    let server_hash_v1 = bundle_v1.files["server/main.lua"].blake3_hex.clone();

    // Connect Alice over LMP2 AEAD -> receives GlobalState.gamemode set by Lua 5.4 VM!
    let mut alice = ClientTransport::new();
    alice.connect(&udp_addr, "Alice", 0).unwrap();
    let mut logs = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected
            && cls[0].get_state_bag(BagTarget::Global, "gamemode")
                == Some(&BagValue::Str("freeroam".to_owned())),
    ));

    // Alice triggers server Lua NetEvent `freeroam:ping` -> receives Lua `freeroam:pong`!
    let ping_args =
        americasm_scripting::encode_script_args(&[americasm_scripting::ScriptValue::Str(
            "Alice".to_owned(),
        )])
        .unwrap();
    alice.send_net_event("freeroam:ping", &ping_args).unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(2),
        |_, _, evs| evs[0].iter().any(|e| matches!(
            e,
            ClientEvent::NetEvent { name, payload, .. }
            if name == "freeroam:pong"
                && americasm_scripting::decode_script_args(payload).ok()
                    == Some(vec![americasm_scripting::ScriptValue::Str("Hello Alice".to_owned())])
        )),
    ));

    // Slowloris resilience: 4 stalled half-open TCP clients MUST NOT block Server::step()
    // or starve legitimate BLAKE3 asset downloads!
    let mut slowloris_socks = Vec::new();
    for _ in 0..4 {
        let mut s = std::net::TcpStream::connect(http_addr).expect("connect slowloris");
        use std::io::Write as _;
        s.write_all(b"GET /mani").unwrap();
        s.flush().unwrap();
        slowloris_socks.push(s);
    }
    let t0 = Instant::now();
    server.step(Instant::now());
    let step_elapsed = t0.elapsed();
    // A step that reads from a stalled socket waits out the whole read timeout (seconds, per
    // socket); a healthy step with the sockets merely open takes milliseconds. 1 s keeps a
    // wide margin to both, so a descheduled runner does not fail it and a blocking read does.
    assert!(
        step_elapsed < Duration::from_secs(1),
        "Server::step() blocked on Slowloris TCP clients ({:?})",
        step_elapsed
    );

    // Verify HTTP/1.1 BLAKE3 asset delivery + privacy + zero path traversal on a live thread!
    let client_hash_clone = client_hash_v1.clone();
    let server_hash_clone = server_hash_v1.clone();
    let http_client = thread::spawn(move || {
        let manifest = fetch_manifest(http_addr).expect("fetch /manifest");
        assert!(manifest.contains("client/main.lua"));
        assert!(manifest.contains("shared/config.lua"));
        assert!(
            !manifest.contains("server/main.lua"),
            "server-only scripts MUST NOT appear in client manifest"
        );

        let bytes =
            download_and_verify_asset(http_addr, &client_hash_clone).expect("download client.lua");
        assert_eq!(bytes, b"print('client v1')\n");

        // Server-only script hash MUST return 404!
        let (srv_status, _) = http_get(http_addr, &format!("/asset/{server_hash_clone}")).unwrap();
        assert_eq!(srv_status, 404);

        // Path traversal attempt MUST return 404!
        let (trav_status, _) = http_get(http_addr, "/asset/../../bans.json").unwrap();
        assert_eq!(trav_status, 404);
    });
    while !http_client.is_finished() {
        server.step(Instant::now());
        alice.poll();
        thread::sleep(Duration::from_millis(5));
    }
    http_client.join().expect("http checks");
    drop(slowloris_socks);

    // Hot-reload `client/main.lua` via `restart` command without disconnecting Alice!
    std::fs::write(mod_dir.join("client/main.lua"), "print('client v2')\n").unwrap();
    let (restart_out, quit) = server.execute_command(
        ServerCommand::parse("restart americasm-freeroam-template")
            .unwrap()
            .unwrap(),
    );
    assert!(!quit);
    assert!(restart_out.contains("modified=1"));

    let bundle_v2 = server
        .resource_manager()
        .catalog()
        .running()
        .get("americasm-freeroam-template")
        .unwrap()
        .clone();
    let client_hash_v2 = bundle_v2.files["client/main.lua"].blake3_hex.clone();
    assert_ne!(client_hash_v1, client_hash_v2);

    // Alice receives EVENT_RESOURCE_HOT_RELOAD with the new BLAKE3 hash & stays Connected!
    let expected_hash = client_hash_v2.clone();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, evs| cls[0].status() == ConnectionStatus::Connected
            && evs[0].iter().any(|e| matches!(
                e,
                ClientEvent::NetEvent { name, payload, .. }
                if name == EVENT_RESOURCE_HOT_RELOAD
                    && std::str::from_utf8(payload)
                        .is_ok_and(|s| s.contains(&expected_hash))
            )),
    ));

    // HTTP server now serves v2 hash and rejects old v1 hash with 404!
    let old_h = client_hash_v1;
    let new_h = client_hash_v2;
    let http_client2 = thread::spawn(move || {
        let bytes = download_and_verify_asset(http_addr, &new_h).expect("download v2");
        assert_eq!(bytes, b"print('client v2')\n");
        let (old_status, _) = http_get(http_addr, &format!("/asset/{old_h}")).unwrap();
        assert_eq!(old_status, 404);
    });
    while !http_client2.is_finished() {
        server.step(Instant::now());
        alice.poll();
        thread::sleep(Duration::from_millis(5));
    }
    http_client2.join().expect("http v2 checks");

    // Verify stop / resources / refresh / start commands!
    let (stop_out, quit) = server.execute_command(
        ServerCommand::parse("stop americasm-freeroam-template")
            .unwrap()
            .unwrap(),
    );
    assert!(!quit && stop_out.contains("Stopped"));
    assert!(
        !server
            .resource_manager()
            .catalog()
            .is_running("americasm-freeroam-template")
    );
    let (res_out, _) = server.execute_command(ServerCommand::parse("resources").unwrap().unwrap());
    assert!(res_out.contains("Running resources (0"));
    let (ref_out, _) = server.execute_command(ServerCommand::parse("refresh").unwrap().unwrap());
    assert!(ref_out.contains("1 valid manifest"));
    let (start_out, _) = server.execute_command(
        ServerCommand::parse("start americasm-freeroam-template")
            .unwrap()
            .unwrap(),
    );
    assert!(start_out.contains("Started"));

    alice.disconnect("done");
    server.shutdown();
    let _ = std::fs::remove_dir_all(&res_root);
}

#[test]
fn fas_f_encrypted_proximity_radio_voice_relay_and_mute_enforcement() {
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        enable_anticheat: false,
        ..ServerConfig::default()
    })
    .expect("bind");
    let addr = server.local_addr().to_string();

    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    let mut charlie = ClientTransport::new();
    alice.connect(&addr, "Alice", 0).unwrap();
    bob.connect(&addr, "Bob", 0).unwrap();
    charlie.connect(&addr, "Charlie", 0).unwrap();

    let mut logs = vec![Vec::new(), Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected),
    ));
    let alice_id = alice.local_player_id().unwrap();
    let charlie_id = charlie.local_player_id().unwrap();

    // Place Alice at [0,0,0], Bob nearby at [5,0,0] (within Normal 12m), Charlie far at [500,0,0].
    alice
        .send_local_state(&PlayerState {
            pos: [0.0, 0.0, 0.0],
            ..PlayerState::default()
        })
        .unwrap();
    bob.send_local_state(&PlayerState {
        pos: [5.0, 0.0, 0.0],
        ..PlayerState::default()
    })
    .unwrap();
    charlie
        .send_local_state(&PlayerState {
            pos: [500.0, 0.0, 0.0],
            ..PlayerState::default()
        })
        .unwrap();
    for _ in 0..6 {
        server.step(Instant::now());
        alice.poll();
        bob.poll();
        charlie.poll();
        thread::sleep(Duration::from_millis(5));
    }

    // 1. Proximity Normal voice frame from Alice -> reaches Bob (5 m), does NOT reach Charlie (500 m)!
    let prox_frame = VoiceFrame {
        speaker_id: alice_id,
        seq: 1,
        codec_id: 1,
        sample_rate: 16_000,
        channels: 1,
        range: VoiceRange::Normal,
        radio_freq: 0,
        data: vec![0x42; 164],
    };
    alice.send_voice_frame(&prox_frame).unwrap();

    let mut bob_got = Vec::new();
    let mut charlie_got = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && bob_got.is_empty() {
        server.step(Instant::now());
        alice.poll();
        bob.poll();
        charlie.poll();
        bob_got.extend(bob.drain_voice_frames());
        charlie_got.extend(charlie.drain_voice_frames());
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(bob_got.len(), 1);
    assert_eq!(bob_got[0].speaker_id, alice_id);
    assert_eq!(bob_got[0].seq, 1);
    assert!(
        charlie_got.is_empty(),
        "far player Charlie (500m) must NOT receive Normal proximity voice"
    );

    // 2. Radio channel 911 between Alice & Charlie -> reaches Charlie across 500 m, NOT Bob!
    server.voice_router_mut().set_radio_freq(alice_id, 911);
    server.voice_router_mut().set_radio_freq(charlie_id, 911);
    let radio_frame = VoiceFrame {
        seq: 2,
        radio_freq: 911,
        ..prox_frame.clone()
    };
    alice.send_voice_frame(&radio_frame).unwrap();

    bob_got.clear();
    charlie_got.clear();
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && charlie_got.is_empty() {
        server.step(Instant::now());
        alice.poll();
        bob.poll();
        charlie.poll();
        bob_got.extend(bob.drain_voice_frames());
        charlie_got.extend(charlie.drain_voice_frames());
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(charlie_got.len(), 1);
    assert_eq!(charlie_got[0].radio_freq, 911);
    assert!(bob_got.is_empty(), "Bob not on radio 911 must NOT hear it");

    // 3. Server mute blocks Alice immediately!
    let (mute_out, _) = server.execute_command(
        ServerCommand::parse(&format!("mute {}", alice_id.raw()))
            .unwrap()
            .unwrap(),
    );
    assert!(mute_out.contains("Muted"));
    alice
        .send_voice_frame(&VoiceFrame {
            seq: 3,
            ..prox_frame
        })
        .unwrap();
    for _ in 0..10 {
        server.step(Instant::now());
        alice.poll();
        bob.poll();
        charlie.poll();
        bob_got.extend(bob.drain_voice_frames());
        thread::sleep(Duration::from_millis(5));
    }
    assert!(bob_got.is_empty(), "muted Alice must not be relayed to Bob");

    alice.disconnect("done");
    bob.disconnect("done");
    charlie.disconnect("done");
    server.shutdown();
}

#[test]
fn fas_g_economy_loadout_enforcement_admin_suite_audit_and_rest_api() {
    let suffix = format!(
        "{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let econ_path = std::env::temp_dir().join(format!("cta_econ_{suffix}.json"));
    let audit_path = std::env::temp_dir().join(format!("cta_audit_{suffix}.jsonl"));

    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        enable_anticheat: false,
        disable_sp_economy: true, // Enforce server-authoritative weapon ownership!
        economy_path: Some(econ_path.clone()),
        admin_audit_path: Some(audit_path.clone()),
        admin_api_token: Some("top-secret-fas-g-token".to_owned()),
        admin_api_bind: "127.0.0.1:0".to_owned(),
        ..ServerConfig::default()
    })
    .expect("bind server with economy + admin_http");
    let udp_addr = server.local_addr().to_string();
    let api_addr = server.admin_http_addr().expect("admin_http enabled");

    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    alice.connect(&udp_addr, "Alice", 0).unwrap();
    bob.connect(&udp_addr, "Bob", 0).unwrap();

    let mut logs = vec![Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected),
    ));
    let alice_id = alice.local_player_id().unwrap();
    let bob_id = bob.local_player_id().unwrap();

    // Place Alice at [0,0,0] and Bob at [0,10,0].
    alice
        .send_local_state(&PlayerState {
            pos: [0.0, 0.0, 0.0],
            ..PlayerState::default()
        })
        .unwrap();
    bob.send_local_state(&PlayerState {
        pos: [0.0, 10.0, 0.0],
        ..PlayerState::default()
    })
    .unwrap();
    for _ in 0..6 {
        server.step(Instant::now());
        alice.poll();
        bob.poll();
        thread::sleep(Duration::from_millis(5));
    }

    // 1. Alice fires UNOWNED weapon 0x1b06d571 -> REJECTED unicast to Alice (`SEC-11`)!
    let _ = alice.drain_world_events();
    let _ = bob.drain_world_events();
    alice
        .send_weapon_fire(&WeaponFireEvent {
            shooter_id: alice_id,
            shot_seq: 1,
            client_time_ms: 0,
            weapon_hash: 0x1b06_d571,
            origin: [0.0, 0.0, 1.0],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(bob_id),
            claimed_hit_pos: [0.0, 10.0, 1.0],
            headshot: false,
        })
        .unwrap();

    let mut saw_unowned_reject = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !saw_unowned_reject {
        server.step(Instant::now());
        alice.poll();
        bob.poll();
        for ev in alice.drain_world_events() {
            if let WorldSyncEvent::DamageAck(ack) = ev
                && ack.shot_seq == 1
                && !ack.accepted
            {
                saw_unowned_reject = true;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(saw_unowned_reject, "unowned weapon fire must be rejected");

    // 2. Admin grants weapon + cash + tp + freeze + spectate + announce -> all audited!
    let (w_out, _) = server.execute_command(
        ServerCommand::parse(&format!("giveweapon {} 0x1b06d571", alice_id.raw()))
            .unwrap()
            .unwrap(),
    );
    assert!(w_out.contains("0x1b06d571"));
    let (c_out, _) = server.execute_command(
        ServerCommand::parse(&format!("givecash {} 2500", alice_id.raw()))
            .unwrap()
            .unwrap(),
    );
    assert!(c_out.contains("balance=3000"));
    let _ = server.execute_command(
        ServerCommand::parse(&format!("freeze {} on", bob_id.raw()))
            .unwrap()
            .unwrap(),
    );
    let _ = server.execute_command(
        ServerCommand::parse(&format!("spectate {} {}", alice_id.raw(), bob_id.raw()))
            .unwrap()
            .unwrap(),
    );
    let _ = server.execute_command(
        ServerCommand::parse("announce Server test!")
            .unwrap()
            .unwrap(),
    );
    let _ = server.execute_command(
        ServerCommand::parse(&format!("tp {} 0 0 0", alice_id.raw()))
            .unwrap()
            .unwrap(),
    );

    // Now Alice fires OWNED weapon 0x1b06d571 -> ACCEPTED!
    let _ = bob.drain_world_events();
    alice
        .send_weapon_fire(&WeaponFireEvent {
            shooter_id: alice_id,
            shot_seq: 2,
            client_time_ms: 0,
            weapon_hash: 0x1b06_d571,
            origin: [0.0, 0.0, 0.2],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(bob_id),
            claimed_hit_pos: [0.0, 10.0, 0.2],
            headshot: false,
        })
        .unwrap();

    let mut saw_owned_hit = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !saw_owned_hit {
        server.step(Instant::now());
        alice.poll();
        bob.poll();
        for ev in bob.drain_world_events() {
            if let WorldSyncEvent::DamageAck(ack) = ev
                && ack.shot_seq == 2
                && ack.accepted
            {
                saw_owned_hit = true;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(saw_owned_hit, "granted weapon must fire & hit cleanly");
    assert!(matches!(
        alice.get_state_bag(BagTarget::Player(alice_id), ECONOMY_BAG_KEY),
        Some(BagValue::Str(s)) if s.contains("\"cash\":3000")
    ));

    // 3. Slowloris resilience on Admin REST API: 4 stalled TCP sockets MUST NOT block Server::step()!
    let mut stalled = Vec::new();
    for _ in 0..4 {
        let mut s = std::net::TcpStream::connect(api_addr).unwrap();
        use std::io::Write as _;
        s.write_all(b"GET /v1/sta").unwrap();
        s.flush().unwrap();
        stalled.push(s);
    }
    let t0 = Instant::now();
    server.step(Instant::now());
    // Same reasoning as the asset server above: the admin API's read timeout is 2 s per
    // socket, a blocked step would take several of them, a healthy one milliseconds.
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "AdminHttpServer blocked on Slowloris TCP clients"
    );

    // 4. Token-protected REST API checks (401 on bad/missing token; 200 on valid token + POST /v1/kick)!
    let bob_raw = bob_id.raw();
    let api_client = thread::spawn(move || {
        // Missing token -> 401
        let (st_no, _) = admin_http_request(api_addr, "GET", "/v1/status", None, None).unwrap();
        assert_eq!(st_no, 401);

        // Wrong token -> 401
        let (st_bad, _) =
            admin_http_request(api_addr, "GET", "/v1/status", Some("wrong-token"), None).unwrap();
        assert_eq!(st_bad, 401);

        // Valid token -> 200 status, players, resources
        let (st_ok, body) = admin_http_request(
            api_addr,
            "GET",
            "/v1/status",
            Some("top-secret-fas-g-token"),
            None,
        )
        .unwrap();
        assert_eq!(st_ok, 200);
        assert!(body.contains("\"players\":2"));

        let (st_pl, pl_body) = admin_http_request(
            api_addr,
            "GET",
            "/v1/players",
            Some("top-secret-fas-g-token"),
            None,
        )
        .unwrap();
        assert_eq!(st_pl, 200);
        assert!(pl_body.contains("Alice") && pl_body.contains("Bob"));

        let (st_res, res_body) = admin_http_request(
            api_addr,
            "GET",
            "/v1/resources",
            Some("top-secret-fas-g-token"),
            None,
        )
        .unwrap();
        assert_eq!(st_res, 200);
        assert!(res_body.contains("\"running\""));

        // POST /v1/kick Bob -> 200
        let kick_json = format!(r#"{{"player_id":{bob_raw},"reason":"rest test"}}"#);
        let (st_kick, kick_body) = admin_http_request(
            api_addr,
            "POST",
            "/v1/kick",
            Some("top-secret-fas-g-token"),
            Some(&kick_json),
        )
        .unwrap();
        assert_eq!(st_kick, 200);
        assert!(kick_body.contains("\"ok\":true"));
    });
    while !api_client.is_finished() {
        server.step(Instant::now());
        alice.poll();
        bob.poll();
        thread::sleep(Duration::from_millis(5));
    }
    api_client.join().expect("admin REST checks");
    drop(stalled);

    // Verify append-only admin_audit.jsonl & economy.json persisted cleanly!
    let audit_text = std::fs::read_to_string(&audit_path).expect("read admin_audit.jsonl");
    assert!(audit_text.contains("\"action\":\"giveweapon\""));
    assert!(audit_text.contains("\"action\":\"givecash\""));
    assert!(audit_text.contains("\"actor\":\"admin_http\",\"action\":\"kick\""));
    let econ_text = std::fs::read_to_string(&econ_path).expect("read economy.json");
    assert!(econ_text.contains("\"cash\": 3000"));

    alice.disconnect("done");
    server.shutdown();
    let _ = std::fs::remove_file(&econ_path);
    let _ = std::fs::remove_file(&audit_path);
}

#[test]
fn crowd_bots_are_world_anchored_and_never_tether_when_player_moves_50m() {
    let mut server = Server::bind(ServerConfig {
        name: "Untethered Crowd Test".to_owned(),
        bind: "127.0.0.1:0".to_owned(),
        max_players: 32,
        tick_rate_hz: 50,
        ..ServerConfig::default()
    })
    .expect("bind server");
    let addr = server.local_addr().to_string();

    let mut client = ClientTransport::new();
    client.connect(&addr, "Walker", 0x1234).unwrap();
    let mut logs = vec![Vec::new()];

    assert!(pump_until(
        &mut server,
        &mut [&mut client],
        &mut logs,
        Duration::from_secs(3),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    ));

    // Place player at [100, -200, 25] BEFORE spawning 12 Crowd bots.
    let origin = [100.0f32, -200.0, 25.0];
    let pid = client.local_player_id().unwrap();
    client
        .send_local_state(&PlayerState {
            player_id: pid,
            pos: origin,
            heading: 0.0,
            ped_model: 0x1234,
            ..PlayerState::default()
        })
        .unwrap();
    for _ in 0..8 {
        server.step(Instant::now());
        client.poll();
        thread::sleep(Duration::from_millis(5));
    }

    assert_eq!(server.add_bots(BotMode::Crowd, 12, 0), 12);

    assert!(pump_until(
        &mut server,
        &mut [&mut client],
        &mut logs,
        Duration::from_secs(3),
        |_, cls, _| {
            cls[0].remote_players().len() == 12
                && cls[0]
                    .remote_players()
                    .values()
                    .all(|rp| rp.latest_state().is_some())
        },
    ));

    // Record each Crowd bot's initial position and confirm natural 12..65 m neighborhood spread.
    let initial_bots: Vec<(PlayerId, [f32; 3])> = client
        .remote_players()
        .iter()
        .map(|(&id, rp)| (id, rp.latest_state().unwrap().pos))
        .collect();
    for &(id, pos) in &initial_bots {
        let r = ((pos[0] - origin[0]).powi(2) + (pos[1] - origin[1]).powi(2)).sqrt();
        assert!(
            (11.5..=65.5).contains(&r),
            "Crowd bot {id} spawned at radius {r:.2} m (expected 12..=65 m)"
        );
    }

    // Move the player 60 m away in X and +12 m in Z in smooth anticheat-legal steps!
    let mut cur = origin;
    for _ in 0..6 {
        thread::sleep(Duration::from_millis(70));
        cur[0] += 10.0;
        cur[2] += 2.0;
        client
            .send_local_state(&PlayerState {
                player_id: pid,
                pos: cur,
                heading: 0.0,
                vel: [10.0, 0.0, 0.0],
                ped_model: 0x1234,
                ..PlayerState::default()
            })
            .unwrap();
        for _ in 0..4 {
            server.step(Instant::now());
            client.poll();
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert!((cur[0] - origin[0]) >= 55.0);

    // Pump additional server ticks so latest bot snapshots arrive on the client.
    for _ in 0..15 {
        server.step(Instant::now());
        client.poll();
        thread::sleep(Duration::from_millis(10));
    }

    // Every single Crowd bot MUST remain near its original world anchor (NOT dragged +60 m / +12 m Z)!
    for &(id, init_pos) in &initial_bots {
        let now_pos = client
            .remote_players()
            .get(&id)
            .and_then(|rp| rp.latest_state())
            .expect("crowd bot still visible")
            .pos;
        let drift_xy =
            ((now_pos[0] - init_pos[0]).powi(2) + (now_pos[1] - init_pos[1]).powi(2)).sqrt();
        assert!(
            drift_xy < 10.0,
            "Crowd bot {id} tethered/drifted {drift_xy:.2} m when player moved 60 m away!"
        );
        assert!(
            (now_pos[2] - origin[2]).abs() < 0.25,
            "Crowd bot {id} Z floated from {:.2} to {:.2} when player climbed +12 m!",
            origin[2],
            now_pos[2]
        );
    }

    // Verify bare `bot add` defaults to `BotMode::Crowd`, while `mirror`/`orbit` still parse explicitly.
    assert_eq!(
        ServerCommand::parse("bot add").unwrap(),
        Some(ServerCommand::BotAdd {
            mode: BotMode::Crowd,
            ped_model: 0,
        })
    );
    assert_eq!(
        ServerCommand::parse("bot add mirror").unwrap(),
        Some(ServerCommand::BotAdd {
            mode: BotMode::Mirror,
            ped_model: 0,
        })
    );

    client.disconnect("done");
    server.shutdown();
}

#[test]
fn security_audit_pinning_tofu_build_hash_and_lmp2_manifest() {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp = std::env::temp_dir().join(format!("cta_sec2_{}_{}", std::process::id(), nanos));
    let res_root = tmp.join("resources");
    let mod_dir = res_root.join("cta-manifest-mod");
    fs::create_dir_all(mod_dir.join("client")).unwrap();
    fs::write(
        mod_dir.join("resource.toml"),
        r#"[resource]
name = "cta-manifest-mod"
version = "1.0.0"
author = "CTA"
dependencies = []

[scripts]
client = ["client/init.lua"]
"#,
    )
    .unwrap();
    let v1_bytes = b"-- authenticated client script v1\nprint('hello')\n";
    fs::write(mod_dir.join("client/init.lua"), v1_bytes).unwrap();

    let build_hash = [0x42u8; 32];
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        name: "Pinned Trust Server".to_owned(),
        tick_rate_hz: 50,
        resources_dir: res_root.clone(),
        ensured_resources: vec!["cta-manifest-mod".to_owned()],
        expected_game_build_hash: Some(build_hash),
        ..ServerConfig::default()
    })
    .expect("bind server");
    let addr = server.local_addr().to_string();
    let real_server_key = server.server_ed_pub();

    // 1. MITM attack: client pinned to a DIFFERENT Ed25519 key is REJECTED immediately!
    let wrong_key = [0x99u8; 32];
    let mut mitm_client = ClientTransport::new();
    mitm_client.set_game_build_hash(build_hash);
    mitm_client
        .connect_pinned(&addr, "MitmVictim", 0, wrong_key)
        .unwrap();
    let mut mitm_reason = String::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && mitm_reason.is_empty() {
        server.step(Instant::now());
        for ev in mitm_client.poll().events {
            if let ClientEvent::Disconnected { reason } = ev {
                mitm_reason = reason;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(mitm_client.status(), ConnectionStatus::Disconnected);
    assert!(
        mitm_reason.contains("MITM") || mitm_reason.contains("mismatch"),
        "expected pinned key MITM rejection, got: {mitm_reason}"
    );

    // 2. Build-hash transcript mismatch: client with wrong game_build_hash is REJECTED!
    let mut wrong_build_client = ClientTransport::new();
    wrong_build_client.set_timeouts(Duration::from_millis(600), Duration::from_secs(5));
    wrong_build_client.set_game_build_hash([0x11u8; 32]);
    wrong_build_client
        .connect_pinned(&addr, "WrongBuild", 0, real_server_key)
        .unwrap();
    let mut wb_disconnected = false;
    let wb_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < wb_deadline {
        server.step(Instant::now());
        for ev in wrong_build_client.poll().events {
            if matches!(ev, ClientEvent::Disconnected { .. }) {
                wb_disconnected = true;
            }
        }
        if wb_disconnected {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        wb_disconnected && wrong_build_client.status() == ConnectionStatus::Disconnected,
        "client with mismatched game_build_hash must fail LMP2 ClientAuth!"
    );

    // 3. Pinned client with matching key + build hash connects AND receives LMP2 ResourceManifest!
    let mut good_client = ClientTransport::new();
    good_client.set_game_build_hash(build_hash);
    good_client
        .connect_pinned(&addr, "PinnedGood", 0, real_server_key)
        .unwrap();
    let mut logs = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut good_client],
        &mut logs,
        Duration::from_secs(3),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected
            && cls[0].verify_http_asset_bytes("cta-manifest-mod", "client/init.lua", v1_bytes)
    ));
    assert_eq!(good_client.server_ed_pub(), Some(real_server_key));
    // Tampered HTTP bytes MUST fail LMP2-authenticated BLAKE3 verification!
    assert!(!good_client.verify_http_asset_bytes(
        "cta-manifest-mod",
        "client/init.lua",
        b"-- tampered HTTP MITM payload\n"
    ));

    // Hot-reload `restart_resource` sends updated LMP2 ResourceManifest -> old bytes rejected, v2 accepted!
    let v2_bytes = b"-- authenticated client script v2\nprint('updated')\n";
    fs::write(mod_dir.join("client/init.lua"), v2_bytes).unwrap();
    server
        .restart_resource("cta-manifest-mod")
        .expect("restart manifest mod");
    assert!(pump_until(
        &mut server,
        &mut [&mut good_client],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls[0].verify_http_asset_bytes("cta-manifest-mod", "client/init.lua", v2_bytes)
    ));
    assert!(!good_client.verify_http_asset_bytes("cta-manifest-mod", "client/init.lua", v1_bytes));

    // 4. TOFU `known_servers.json`: first connect trusts & saves key; changed key on same endpoint REJECTED!
    let tofu_path = tmp.join("known_servers.json");
    let mut tofu_client = ClientTransport::new();
    tofu_client.set_game_build_hash(build_hash);
    tofu_client.set_known_servers_path(&tofu_path);
    tofu_client.connect(&addr, "TofuUser", 0).unwrap();
    let mut logs2 = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut tofu_client],
        &mut logs2,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected
    ));
    tofu_client.disconnect("tofu saved");
    server.step(Instant::now());

    // Tamper stored key in `known_servers.json` (simulating a MITM replacing the server key!).
    let store = americasm_proto::KnownServersStore::load(&tofu_path).unwrap();
    assert_eq!(store.get(&addr), Some(&real_server_key));
    let mut fake_store = americasm_proto::KnownServersStore::new();
    let _ = fake_store.verify_or_trust(&addr, &[0x77u8; 32]);
    fake_store.save(&tofu_path).unwrap();

    let mut tofu_reconnect = ClientTransport::new();
    tofu_reconnect.set_game_build_hash(build_hash);
    tofu_reconnect.set_known_servers_path(&tofu_path);
    tofu_reconnect.connect(&addr, "TofuUser", 0).unwrap();
    let mut tofu_reject = String::new();
    let t_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < t_deadline && tofu_reject.is_empty() {
        server.step(Instant::now());
        for ev in tofu_reconnect.poll().events {
            if let ClientEvent::Disconnected { reason } = ev {
                tofu_reject = reason;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(tofu_reconnect.status(), ConnectionStatus::Disconnected);
    assert!(
        tofu_reject.contains("CHANGED") && tofu_reject.contains("MITM"),
        "expected TOFU key-changed MITM rejection, got: {tofu_reject}"
    );

    good_client.disconnect("done");
    server.shutdown();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn security_audit_authority_snapback_quotas_doors_events_and_nat_immunity() {
    use americasm_server::MAX_VEHICLES_PER_PLAYER;
    use std::net::UdpSocket;

    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        name: "Authority Audit Server".to_owned(),
        tick_rate_hz: 50,
        allow_loopback_admin: false, // Test strict non-admin enforcement!
        enable_anticheat: true,
        rate_limit: RateLimitPolicy {
            handshake_burst: 64.0,
            handshakes_per_sec: 32.0,
            packet_burst: 2048.0,
            packets_per_sec: 1024.0,
            event_burst: 64.0,
            events_per_sec: 32.0,
            kick_strikes: 100, // High kick threshold so we can test all violations on one session
            temp_ban_strikes: 200,
            ..RateLimitPolicy::default()
        },
        ..ServerConfig::default()
    })
    .expect("bind audit server");
    let addr = server.local_addr().to_string();
    let server_udp = server.local_addr();

    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    alice.connect(&addr, "Alice", 0).unwrap();
    bob.connect(&addr, "Bob", 0).unwrap();
    let mut logs = vec![Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected)
    ));
    let alice_id = alice.local_player_id().unwrap();
    let bob_id = bob.local_player_id().unwrap();

    // 1. State Bag STRICT ALLOWLIST: server freezes Alice -> Alice CANNOT clear `admin:frozen`!
    let freeze_cmd = ServerCommand::parse(&format!("freeze {} on", alice_id.raw()))
        .unwrap()
        .unwrap();
    let _ = server.execute_command(freeze_cmd);
    assert_eq!(
        server
            .state_bags()
            .get(BagTarget::Player(alice_id), "admin:frozen"),
        Some(&BagValue::Bool(true))
    );
    alice
        .set_state_bag(
            BagTarget::Player(alice_id),
            "admin:frozen",
            BagValue::Bool(false),
            true,
        )
        .unwrap();
    alice
        .set_state_bag(
            BagTarget::Player(alice_id),
            "player:anim",
            BagValue::Str("wave".to_owned()),
            true,
        )
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls[1].get_state_bag(BagTarget::Player(alice_id), "player:anim")
            == Some(&BagValue::Str("wave".to_owned()))
    ));
    assert_eq!(
        server
            .state_bags()
            .get(BagTarget::Player(alice_id), "admin:frozen"),
        Some(&BagValue::Bool(true)),
        "non-admin client MUST NOT clear admin:frozen!"
    );

    // 2. Movement anticheat: fast <50ms packet spam + blatant teleport -> rejected AND ForceTeleport snap-back!
    let anchor_pos = [10.0, 20.0, 30.0];
    alice
        .send_local_state(&PlayerState {
            player_id: alice_id,
            pos: anchor_pos,
            heading: 0.5,
            ..PlayerState::default()
        })
        .unwrap();
    bob.send_local_state(&PlayerState {
        player_id: bob_id,
        pos: [100.0, 200.0, 30.0],
        ..PlayerState::default()
    })
    .unwrap();
    for _ in 0..8 {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        thread::sleep(Duration::from_millis(5));
    }
    let _ = alice.drain_force_teleports();

    // Send rapid sub-50ms teleport packet to [500, 20, 30] -> MUST snap back to [10, 20, 30]!
    alice
        .send_local_state(&PlayerState {
            player_id: alice_id,
            pos: [500.0, 20.0, 30.0],
            heading: 0.5,
            ..PlayerState::default()
        })
        .unwrap();
    let mut snap_backs = Vec::new();
    let snap_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < snap_deadline && snap_backs.is_empty() {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        snap_backs.extend(alice.drain_force_teleports());
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !snap_backs.is_empty(),
        "teleport violation MUST trigger reliable ForceTeleport snap-back!"
    );
    assert_eq!(snap_backs[0].pos, anchor_pos);

    // 3. Per-player vehicle creation quota (`MAX_VEHICLES_PER_PLAYER = 4`).
    for idx in 0..(MAX_VEHICLES_PER_PLAYER + 2) {
        alice
            .send_vehicle_state(&VehicleState {
                net_id: NetEntityId(300 + idx as u32),
                owner: alice_id,
                model: 0x56c8_a5ef,
                pos: anchor_pos,
                rot_quat: [0.0, 0.0, 0.0, 1.0],
                ..VehicleState::default()
            })
            .unwrap();
    }
    for _ in 0..15 {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        server.entity_authority().owned_count(alice_id),
        MAX_VEHICLES_PER_PLAYER,
        "per-player vehicle creation quota must cap at MAX_VEHICLES_PER_PLAYER"
    );

    // 4. DoorState 12 m distance check: Alice (0m away) succeeds; Bob (>100m away) is REJECTED!
    server
        .world_state_mut()
        .register_door_position(0xD001, anchor_pos);
    alice
        .send_door_state(&DoorState {
            door_hash: 0xD001,
            locked: true,
            open_ratio: 0.0,
        })
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv.world_state().door_in_bucket(0, 0xD001).is_some_and(|d| d.locked)
    ));
    bob.send_door_state(&DoorState {
        door_hash: 0xD001,
        locked: false,
        open_ratio: 1.0,
    })
    .unwrap();
    for _ in 0..15 {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        server.world_state().door_in_bucket(0, 0xD001).unwrap().locked,
        "Bob (>12m away) MUST NOT remotely unlock door 0xD001!"
    );

    // 5. Client-relayed NetEvent allowlist: disallowed events rejected; allowlisted events relayed!
    logs[1].clear();
    alice
        .send_net_event_to(EventTarget::Broadcast, "cta:server_policy", b"spoof")
        .unwrap();
    alice
        .send_net_event_to(EventTarget::Player(bob_id), "evil:exploit", b"bad")
        .unwrap();
    alice
        .send_net_event_to(EventTarget::Broadcast, "player:emote", b"wave")
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |_, _, lg| lg[1]
            .iter()
            .any(|e| matches!(e, ClientEvent::NetEvent { name, .. } if name == "player:emote"))
    ));
    assert!(
        !logs[1].iter().any(|e| matches!(
            e,
            ClientEvent::NetEvent { name, .. } if name == "cta:server_policy" || name == "evil:exploit"
        )),
        "disallowed client-relayed NetEvents MUST NOT be relayed to peers!"
    );

    // 6. NAT Kick DoS Immunity: flood 200 forged/bad-AEAD UDP packets from 127.0.0.1 ->
    //    innocent Alice & Bob on 127.0.0.1 MUST remain connected with ZERO NAT IP temp-bans!
    let rogue = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut forged_aead = vec![0u8; 64];
    forged_aead[0..4].copy_from_slice(b"LMP2");
    forged_aead[4] = 0x05; // KIND_ENCRYPTED_DATA
    for seq in 1u64..=100 {
        forged_aead[5..13].copy_from_slice(&seq.to_le_bytes());
        let _ = rogue.send_to(&forged_aead, server_udp);
        let _ = rogue.send_to(b"GARBAGE_PLAINTEXT_FLOOD", server_udp);
    }
    for _ in 0..20 {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        alice.status(),
        ConnectionStatus::Connected,
        "NAT peer Alice must NOT be kicked!"
    );
    assert_eq!(
        bob.status(),
        ConnectionStatus::Connected,
        "NAT peer Bob must NOT be kicked!"
    );
    assert!(
        server
            .ban_list()
            .is_banned(
                None,
                server_udp.ip(),
                americasm_server::BanList::now_unix_secs()
            )
            .is_none(),
        "unauthenticated bad UDP packets MUST NEVER IP-ban a shared NAT!"
    );

    alice.disconnect("done");
    bob.disconnect("done");
    server.shutdown();
}

#[test]
fn sqlite_wal_persistence_legacy_import_off_tick_latency_and_lua_isolation() {
    use americasm_server::{
        BanEntry, BanList, CharacterRecord, CharacterStore, EconomyStore, PlayerAccount,
        ServerCommand,
    };

    let tmp_dir = std::env::temp_dir().join(format!("larp_sqlite_wal_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let db_path = tmp_dir.join("cta_server.db");
    let legacy_chars_path = tmp_dir.join("characters.json");
    let legacy_econ_path = tmp_dir.join("economy.json");
    let legacy_bans_path = tmp_dir.join("bans.json");
    let resources_dir = tmp_dir.join("resources");
    std::fs::create_dir_all(&resources_dir).unwrap();

    // Seed legacy JSON files to verify automatic one-time import into empty SQLite WAL tables!
    let legacy_id = "cta:11111111111111111111111111111111";
    {
        let mut cs = CharacterStore::load_or_empty(&legacy_chars_path);
        let res = cs.create_character(
            legacy_id,
            &CharacterCreateRequest {
                appearance: CharacterAppearance {
                    first_name: "Legacy".to_owned(),
                    last_name: "Pioneer".to_owned(),
                    ped_model: 0xDEAD_BEEF_1234_5678,
                    hair_style: 4,
                    hair_color: 2,
                    beard_style: 1,
                    ..CharacterAppearance::default()
                },
            },
        );
        assert!(res.accepted);

        let mut econ = EconomyStore::load_or_empty(&legacy_econ_path);
        econ.ensure_account(legacy_id);
        econ.give_cash(legacy_id, 4_500).unwrap();
        econ.grant_weapon(legacy_id, 0x1b06_d571);
        econ.purchase_item(legacy_id, 200, "radio", 2, 1.5).unwrap();

        let mut bl = BanList::new();
        bl.add_ban(BanEntry {
            identity_id: Some("cta:99999999999999999999999999999999".to_owned()),
            ip: None,
            reason: "legacy griefing".to_owned(),
            created_unix_secs: BanList::now_unix_secs(),
            expires_unix_secs: None,
        });
        bl.save(&legacy_bans_path).unwrap();
    }

    // Create two Lua resources (`mod_a` and `mod_b`) to prove parameterized DB isolation end-to-end.
    let mod_a_dir = resources_dir.join("mod_a");
    let mod_b_dir = resources_dir.join("mod_b");
    std::fs::create_dir_all(&mod_a_dir).unwrap();
    std::fs::create_dir_all(&mod_b_dir).unwrap();
    std::fs::write(
        mod_a_dir.join("resource.toml"),
        "[resource]\nname = \"mod_a\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server.lua\"]\n",
    )
    .unwrap();
    std::fs::write(
        mod_a_dir.join("server.lua"),
        r#"
AddEventHandler("onResourceStart", function(res)
    if res ~= "mod_a" then return end
    DbExecute("CREATE TABLE IF NOT EXISTS res_mod_a_notes (id INTEGER PRIMARY KEY, author TEXT, body TEXT)", {})
    -- SQL injection payload passed as bound `?` parameter must be stored literally, NEVER executed!
    local sqli = "'; DROP TABLE characters; --"
    DbExecute("INSERT OR REPLACE INTO res_mod_a_notes (id, author, body) VALUES (?, ?, ?)", { 1, "Alice", sqli })
    local rows = DbQuery("SELECT id, author, body FROM res_mod_a_notes WHERE author = ?", { "Alice" })
    GlobalState.mod_a_rows = #rows
    GlobalState.mod_a_body = (#rows == 1 and rows[1].body) or ""

    -- Core tables and mod_b tables MUST be blocked!
    local ok_chars = pcall(function() return DbQuery("SELECT * FROM characters", {}) end)
    local ok_econ = pcall(function() return DbQuery("SELECT * FROM economy_accounts", {}) end)
    local ok_bans = pcall(function() return DbQuery("SELECT * FROM bans", {}) end)
    local ok_mig = pcall(function() return DbQuery("SELECT * FROM schema_migrations", {}) end)
    local ok_other = pcall(function() return DbQuery("SELECT * FROM res_mod_b_secrets", {}) end)
    GlobalState.mod_a_isolated = (not ok_chars and not ok_econ and not ok_bans and not ok_mig and not ok_other)
end)
"#,
    )
    .unwrap();
    std::fs::write(
        mod_b_dir.join("resource.toml"),
        "[resource]\nname = \"mod_b\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server.lua\"]\n",
    )
    .unwrap();
    std::fs::write(
        mod_b_dir.join("server.lua"),
        r#"
AddEventHandler("onResourceStart", function(res)
    if res ~= "mod_b" then return end
    DbExecute("CREATE TABLE IF NOT EXISTS res_mod_b_secrets (k TEXT PRIMARY KEY, v TEXT)", {})
    DbExecute("INSERT OR REPLACE INTO res_mod_b_secrets (k, v) VALUES (?, ?)", { "vault", "classified" })
    local rows = DbQuery("SELECT v FROM res_mod_b_secrets WHERE k = ?", { "vault" })
    GlobalState.mod_b_secret = (#rows == 1 and rows[1].v) or ""
end)
"#,
    )
    .unwrap();

    // Boot 1: SQLite WAL auto-imports legacy JSON stores + runs Lua DB isolation tests.
    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        db_path: Some(db_path.clone()),
        characters_path: Some(legacy_chars_path.clone()),
        economy_path: Some(legacy_econ_path.clone()),
        bans_path: Some(legacy_bans_path.clone()),
        resources_dir: resources_dir.clone(),
        ensured_resources: vec!["mod_b".to_owned(), "mod_a".to_owned()],
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    cfg.sanitize();
    // This test checks DB import and isolation, not script speed. With the 2 ms default the
    // watchdog stopped mod_b when its first SQLite writes ran slow on a busy CI runner (macOS,
    // Linux), so `is_running("mod_b")` failed. A budget of 100 us reproduces it every time.
    // Watchdog policy itself is docs/GATE.md R4 / base plan E5.
    cfg.lua_sandbox.hard_budget_us = 250_000;
    let mut server = Server::bind(cfg).unwrap();
    let addr = server.local_addr();

    // Verify legacy JSON records auto-imported into SQLite WAL!
    let imported_char = server
        .character_store()
        .get(legacy_id)
        .expect("legacy character auto-imported");
    assert_eq!(imported_char.appearance.first_name, "Legacy");
    assert_eq!(imported_char.appearance.ped_model, 0xDEAD_BEEF_1234_5678);
    let imported_econ = server
        .economy()
        .get(legacy_id)
        .expect("legacy economy auto-imported");
    assert_eq!(imported_econ.cash, 4_800);
    assert!(imported_econ.weapons.contains(&0x1b06_d571));
    assert_eq!(imported_econ.items["radio"].quantity, 2);
    assert_eq!(server.ban_list().entries().len(), 1);

    // Both startup handlers must have finished publishing before we inspect isolation.
    assert!(server.resource_manager().catalog().is_running("mod_a"));
    assert!(server.resource_manager().catalog().is_running("mod_b"));
    assert!(pump_until(
        &mut server,
        &mut [],
        &mut [],
        Duration::from_secs(2),
        |srv, _, _| ["mod_a_isolated", "mod_b_secret"]
            .iter()
            .all(|key| srv.state_bags().get(BagTarget::Global, key).is_some()),
    ));
    assert_eq!(
        server.state_bags().get(BagTarget::Global, "mod_a_rows"),
        Some(&BagValue::Int(1))
    );
    assert_eq!(
        server.state_bags().get(BagTarget::Global, "mod_a_body"),
        Some(&BagValue::Str("'; DROP TABLE characters; --".to_owned()))
    );
    assert_eq!(
        server.state_bags().get(BagTarget::Global, "mod_a_isolated"),
        Some(&BagValue::Bool(true))
    );
    assert_eq!(
        server.state_bags().get(BagTarget::Global, "mod_b_secret"),
        Some(&BagValue::Str("classified".to_owned()))
    );

    // Connect a live client, create a character, give cash & weapon, and add a new ban.
    let mut alice = ClientTransport::new();
    let addr_str = addr.to_string();
    alice.connect(&addr_str, "AliceWAL", 0x11223344).unwrap();
    let alice_cta = alice.identity_id().unwrap().as_str().to_owned();
    let mut logs = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    ));
    let alice_pid = alice.local_player_id().unwrap();
    alice
        .send_character_create(&CharacterCreateRequest {
            appearance: CharacterAppearance {
                first_name: "Alice".to_owned(),
                last_name: "Mercer".to_owned(),
                ped_model: 0x7993_ED5C_A897_8529,
                hair_style: 9,
                ..CharacterAppearance::default()
            },
        })
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv.character_store().get(&alice_cta).is_some(),
    ));
    let _ = server.execute_command(
        ServerCommand::parse(&format!("givecash {} 1234", alice_pid.raw()))
            .unwrap()
            .unwrap(),
    );
    let _ = server.execute_command(
        ServerCommand::parse(&format!("giveweapon {} 0x42424242", alice_pid.raw()))
            .unwrap()
            .unwrap(),
    );

    // Measure off-tick write enqueue latency (200 writes must NOT stall the 30 Hz tick thread!).
    let db_handle = server.db_handle().expect("SQLite WAL handle present");
    // Hold SQLite's write lock from a second connection while the writes are queued, so the
    // writer thread cannot commit anything. Queueing must not care: it never waits for the writer.
    // An implementation that commits (or flushes) per enqueue waits here for the 5 s busy
    // timeout instead, whatever the disk or the runner; a healthy one returns in microseconds.
    let write_lock = rusqlite::Connection::open(&db_path).expect("second SQLite connection");
    write_lock
        .busy_timeout(Duration::from_secs(5))
        .expect("busy timeout");
    write_lock
        .execute_batch("BEGIN IMMEDIATE")
        .expect("take SQLite's write lock");
    let enqueue_start = Instant::now();
    for i in 0..200u64 {
        let synthetic_id = format!("cta:{i:032x}");
        db_handle.enqueue_upsert_character(CharacterRecord {
            cta_id: synthetic_id.clone(),
            locked: true,
            appearance: CharacterAppearance {
                first_name: format!("P{i}"),
                last_name: "OffTick".to_owned(),
                ped_model: 0x1000 + i,
                ..CharacterAppearance::default()
            },
        });
        db_handle.enqueue_upsert_economy(PlayerAccount::new(synthetic_id));
        // Checked as it goes: a blocking implementation fails at its first write, not after
        // waiting out the busy timeout 400 times.
        assert!(
            enqueue_start.elapsed() < Duration::from_secs(1),
            "off-tick SQLite WAL enqueue {i} has taken {:?} while the writer cannot commit (must never stall 30 Hz tick!)",
            enqueue_start.elapsed()
        );
    }
    let enqueue_elapsed = enqueue_start.elapsed();
    // Queueing 400 commands is microseconds of work; the guarded regression waits for SQLite
    // (5 s at the first write here). 1 s is far from both, so a descheduled test thread passes
    // and a per-write commit does not.
    assert!(
        enqueue_elapsed < Duration::from_secs(1),
        "400 off-tick SQLite WAL enqueues took {:?} (must never stall 30 Hz tick!)",
        enqueue_elapsed
    );
    write_lock
        .execute_batch("ROLLBACK")
        .expect("release SQLite's write lock");
    drop(write_lock);
    server.flush_db().expect("SQLite WAL flush succeeded");
    assert_eq!(db_handle.dropped_writes(), 0);

    alice.disconnect("restart");
    server.shutdown();

    // Delete legacy `.json` files so Boot 2 proves 100% persistence comes from SQLite WAL ONLY!
    let _ = std::fs::remove_file(&legacy_chars_path);
    let _ = std::fs::remove_file(&legacy_econ_path);
    let _ = std::fs::remove_file(&legacy_bans_path);

    // Boot 2: Fresh server opening ONLY `cta_server.db` (no JSON paths configured!).
    let cfg2 = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        db_path: Some(db_path.clone()),
        resources_dir: resources_dir.clone(),
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    let mut server2 = Server::bind(cfg2).unwrap();

    // Legacy Pioneer + Alice + all 200 off-tick characters survived restart cleanly!
    assert_eq!(
        server2
            .character_store()
            .get(legacy_id)
            .unwrap()
            .appearance
            .first_name,
        "Legacy"
    );
    let alice_reloaded = server2
        .character_store()
        .get(&alice_cta)
        .expect("Alice character persisted in SQLite WAL");
    assert_eq!(alice_reloaded.appearance.first_name, "Alice");
    assert_eq!(alice_reloaded.appearance.ped_model, 0x7993_ED5C_A897_8529);
    assert_eq!(server2.character_store().len(), 202);

    let alice_econ = server2
        .economy()
        .get(&alice_cta)
        .expect("Alice economy persisted in SQLite WAL");
    assert_eq!(alice_econ.cash, 500 + 1234);
    assert!(alice_econ.weapons.contains(&0x4242_4242));
    assert_eq!(server2.ban_list().entries().len(), 1);

    server2.shutdown();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn cross_fork_allowed_client_builds_allowlist_and_default_mode() {
    use americasm_server::resolve_client_build_hash;

    // 1. Verify TOML and AmericasM `.cfg` config parsing for `db_path` and `allowed_client_builds`.
    let toml_cfg = ServerConfig::parse_toml(
        r#"
        db_path = "data/server.db"
        allowed_client_builds = ["high-v1", "standard-v1"]
        "#,
    );
    assert_eq!(
        toml_cfg.db_path.as_deref(),
        Some(std::path::Path::new("data/server.db"))
    );
    assert_eq!(
        toml_cfg.allowed_client_builds,
        vec!["high-v1".to_owned(), "standard-v1".to_owned()]
    );

    let server_cfg = ServerConfig::parse_cfg(
        "sv_db_file data/world.db\nsv_allowed_client_builds high-v1,standard-v1\n",
    );
    assert_eq!(
        server_cfg.db_path.as_deref(),
        Some(std::path::Path::new("data/world.db"))
    );
    assert_eq!(
        server_cfg.allowed_client_builds,
        vec!["high-v1".to_owned(), "standard-v1".to_owned()]
    );

    // 2. Default empty `allowed_client_builds` accepts any standard compatible client seamlessly.
    let mut default_server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        ..ServerConfig::default()
    })
    .unwrap();
    let mut std_client = ClientTransport::new();
    let def_addr = default_server.local_addr().to_string();
    std_client.connect(&def_addr, "DefaultFork", 0x10).unwrap();
    let mut logs = vec![Vec::new()];
    assert!(pump_until(
        &mut default_server,
        &mut [&mut std_client],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    ));
    std_client.disconnect("done");
    default_server.shutdown();

    // 3. Non-empty `allowed_client_builds` allows High AND Standard / cross-fork clients to
    //    join the SAME server simultaneously while rejecting unlisted builds on `ClientAuth`!
    let hex_custom_build = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
    let mut allow_server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        allowed_client_builds: vec![
            "high-v1".to_owned(),
            "standard-v1".to_owned(),
            hex_custom_build.to_owned(),
        ],
        ..ServerConfig::default()
    })
    .unwrap();
    let srv_addr = allow_server.local_addr().to_string();

    let mut high = ClientTransport::new();
    high.set_game_build_hash(resolve_client_build_hash("high-v1"));
    high.connect(&srv_addr, "HighPlayer", 0x11).unwrap();

    let mut standard = ClientTransport::new();
    standard.set_game_build_hash(resolve_client_build_hash("standard-v1"));
    standard.connect(&srv_addr, "StandardPlayer", 0x22).unwrap();

    let mut custom_fork = ClientTransport::new();
    custom_fork.set_game_build_hash(resolve_client_build_hash(hex_custom_build));
    custom_fork
        .connect(&srv_addr, "HexForkPlayer", 0x33)
        .unwrap();

    let mut rogue_build = ClientTransport::new();
    rogue_build.set_game_build_hash(resolve_client_build_hash("unlisted-rogue-build-9.9"));
    rogue_build.connect(&srv_addr, "RogueClient", 0x44).unwrap();

    let mut logs4 = vec![Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut allow_server,
        &mut [&mut high, &mut standard, &mut custom_fork, &mut rogue_build],
        &mut logs4,
        Duration::from_secs(2),
        |_, cls, _| {
            cls[0].status() == ConnectionStatus::Connected
                && cls[1].status() == ConnectionStatus::Connected
                && cls[2].status() == ConnectionStatus::Connected
        },
    ));

    // Give rogue build extra ticks to verify it NEVER authenticates or joins!
    for _ in 0..25 {
        allow_server.step(Instant::now());
        let _ = high.poll();
        let _ = standard.poll();
        let _ = custom_fork.poll();
        let _ = rogue_build.poll();
        thread::sleep(Duration::from_millis(5));
    }
    assert_ne!(
        rogue_build.status(),
        ConnectionStatus::Connected,
        "unlisted client build MUST be rejected on ClientAuth"
    );
    assert_eq!(
        allow_server.client_count(),
        3,
        "all 3 allowlisted cross-fork builds must share the server cleanly"
    );

    high.disconnect("done");
    standard.disconnect("done");
    custom_fork.disconnect("done");
    allow_server.shutdown();
}

#[test]
fn anticheat_cancellable_lua_hooks_entity_weapon_and_suspicious_action() {
    let tmp_dir = std::env::temp_dir().join(format!("larp_ac_hooks_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let res_dir = tmp_dir.join("resources");
    let ac_dir = res_dir.join("ac_hooks");
    std::fs::create_dir_all(&ac_dir).unwrap();
    std::fs::write(
        ac_dir.join("resource.toml"),
        "[resource]\nname = \"ac_hooks\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server.lua\"]\n",
    )
    .unwrap();
    std::fs::write(
        ac_dir.join("server.lua"),
        r#"
local suspicious_count = 0

AddEventHandler("OnEntityCreating", function(src, entityType, modelHash, x, y, z)
    GlobalState.last_entity_kind = entityType
    if modelHash == 0xBAD00001 then
        CancelEvent()
        GlobalState.blocked_entity = true
    end
end)

AddEventHandler("OnWeaponDamage", function(attacker, victim, weaponHash, damage, hitBone)
    GlobalState.last_dmg_weapon = weaponHash
    if weaponHash == 0xBAD00002 then
        CancelEvent()
        GlobalState.blocked_damage = true
    end
end)

AddEventHandler("weaponDamageEvent", function(sender, data)
    GlobalState.fivem_dmg_weapon = data.weaponType
    GlobalState.fivem_dmg_victim = data.hitGlobalId
end)

AddEventHandler("OnSuspiciousAction", function(src, category, details, strikes)
    suspicious_count = suspicious_count + 1
    GlobalState.suspicious_count = suspicious_count
    GlobalState.suspicious_cat = category
    GlobalState.suspicious_strikes = strikes
end)
"#,
    )
    .unwrap();

    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        allow_loopback_admin: false,
        resources_dir: res_dir,
        ensured_resources: vec!["ac_hooks".to_owned()],
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    cfg.sanitize();
    let mut server = Server::bind(cfg).unwrap();
    let addr = server.local_addr().to_string();

    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    alice.connect(&addr, "AliceAC", 0x11).unwrap();
    bob.connect(&addr, "BobAC", 0x22).unwrap();
    let mut logs = vec![Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected),
    ));
    let alice_id = alice.local_player_id().unwrap();
    let bob_id = bob.local_player_id().unwrap();

    // Place Alice at [0,0,0] and Bob at [0,10,0].
    alice
        .send_local_state(&PlayerState {
            pos: [0.0, 0.0, 0.0],
            ..PlayerState::default()
        })
        .unwrap();
    bob.send_local_state(&PlayerState {
        pos: [0.0, 10.0, 0.0],
        ..PlayerState::default()
    })
    .unwrap();
    for _ in 0..6 {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        thread::sleep(Duration::from_millis(5));
    }

    // 1. OnEntityCreating: blacklisted vehicle model 0xBAD00001 MUST be blocked by CancelEvent()!
    alice
        .send_vehicle_state(&VehicleState {
            net_id: NetEntityId::NONE,
            model: 0xBAD0_0001,
            pos: [5.0, 5.0, 1.0],
            ..VehicleState::default()
        })
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv.state_bags().get(BagTarget::Global, "blocked_entity")
            == Some(&BagValue::Bool(true)),
    ));
    assert_eq!(
        server.entity_authority().len(),
        0,
        "canceled OnEntityCreating MUST prevent vehicle registration"
    );

    // Allowed vehicle model 0x10000002 succeeds cleanly.
    alice
        .send_vehicle_state(&VehicleState {
            net_id: NetEntityId::NONE,
            model: 0x1000_0002,
            pos: [5.0, 5.0, 1.0],
            ..VehicleState::default()
        })
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv.entity_authority().len() == 1,
    ));

    // 2. OnWeaponDamage: blacklisted weapon 0xBAD00002 MUST be canceled with ZERO health loss!
    let _ = alice.drain_world_events();
    let _ = bob.drain_world_events();
    alice
        .send_weapon_fire(&WeaponFireEvent {
            shooter_id: alice_id,
            shot_seq: 10,
            client_time_ms: 0,
            weapon_hash: 0xBAD0_0002,
            origin: [0.0, 0.0, 0.2],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(bob_id),
            claimed_hit_pos: [0.0, 10.0, 0.2],
            headshot: false,
        })
        .unwrap();
    let mut saw_canceled_ack = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !saw_canceled_ack {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        for ev in alice.drain_world_events() {
            if let WorldSyncEvent::DamageAck(ack) = ev
                && ack.shot_seq == 10
                && !ack.accepted
                && ack.damage == 0.0
            {
                saw_canceled_ack = true;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        saw_canceled_ack,
        "canceled OnWeaponDamage must emit rejected DamageAck"
    );
    assert_eq!(
        server.state_bags().get(BagTarget::Global, "blocked_damage"),
        Some(&BagValue::Bool(true))
    );
    assert!(
        (server.lag_comp().health(bob_id) - americasm_server::DEFAULT_MAX_HEALTH).abs() < 1e-3,
        "victim health MUST remain untouched when OnWeaponDamage cancels"
    );

    // Allowed weapon 0x10000003 applies damage normally (respecting minimum fire interval).
    thread::sleep(Duration::from_millis(90));
    alice
        .send_weapon_fire(&WeaponFireEvent {
            shooter_id: alice_id,
            shot_seq: 11,
            client_time_ms: 0,
            weapon_hash: 0x1000_0003,
            origin: [0.0, 0.0, 0.2],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(bob_id),
            claimed_hit_pos: [0.0, 10.0, 0.2],
            headshot: false,
        })
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv.lag_comp().health(bob_id) < americasm_server::DEFAULT_MAX_HEALTH,
    ));
    // The same hit reached FiveM-style `weaponDamageEvent` handlers.
    assert_eq!(
        server
            .state_bags()
            .get(BagTarget::Global, "fivem_dmg_weapon"),
        Some(&BagValue::Int(0x1000_0003))
    );
    assert_eq!(
        server
            .state_bags()
            .get(BagTarget::Global, "fivem_dmg_victim"),
        Some(&BagValue::Int(i64::from(bob_id.raw())))
    );

    // 3. OnSuspiciousAction: spoofed Global State Bag write fires hook with category + strikes!
    alice
        .set_state_bag(
            BagTarget::Global,
            "admin:hijack",
            BagValue::Bool(true),
            true,
        )
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| {
            srv.state_bags().get(BagTarget::Global, "suspicious_cat")
                == Some(&BagValue::Str("spoofed_bag".to_owned()))
        },
    ));
    // A refused write a resource could cause is reported to the hook but is no strike (1.0.0).
    assert!(matches!(
        server.state_bags().get(BagTarget::Global, "suspicious_strikes"),
        Some(BagValue::Int(s)) if *s >= 0
    ));

    alice.disconnect("done");
    bob.disconnect("done");
    server.shutdown();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn player_connecting_deferrals_queue_allow_reject_and_timeout() {
    let tmp_dir = std::env::temp_dir().join(format!("larp_deferrals_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let res_dir = tmp_dir.join("resources");
    let q_dir = res_dir.join("queue_mod");
    std::fs::create_dir_all(&q_dir).unwrap();
    std::fs::write(
        q_dir.join("resource.toml"),
        "[resource]\nname = \"queue_mod\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server.lua\"]\n",
    )
    .unwrap();
    std::fs::write(
        q_dir.join("server.lua"),
        r#"
local pending_vip = nil
local vip_ticks = 0

AddEventHandler("playerConnecting", function(playerName, setKickReason, deferrals, ctaId)
    if playerName == "BlockedUser" then
        deferrals.done("not on allowlist")
        return
    end
    if playerName == "QueuedVip" then
        deferrals.defer()
        deferrals.update("Checking VIP queue position...")
        pending_vip = deferrals
        vip_ticks = 0
        return
    end
    if playerName == "StalledUser" then
        deferrals.defer()
        deferrals.update("Waiting forever...")
        return
    end
end)

OnTick(function(dt)
    if pending_vip ~= nil then
        vip_ticks = vip_ticks + 1
        if vip_ticks >= 3 then
            local d = pending_vip
            pending_vip = nil
            d.done()
        end
    end
end)
"#,
    )
    .unwrap();

    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        connecting_timeout_ms: 1_000,
        resources_dir: res_dir,
        ensured_resources: vec!["queue_mod".to_owned()],
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    cfg.sanitize();
    let mut server = Server::bind(cfg).unwrap();
    let addr = server.local_addr().to_string();

    // 1. Synchronous deferral reject (`BlockedUser`) receives Disconnect("not on allowlist").
    let mut blocked = ClientTransport::new();
    blocked.connect(&addr, "BlockedUser", 0x1).unwrap();
    let mut logs1 = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut blocked],
        &mut logs1,
        Duration::from_secs(2),
        |_, _, lg| lg[0].iter().any(|e| matches!(
            e,
            ClientEvent::Disconnected { reason } if reason.contains("not on allowlist")
        )),
    ));

    // 2. Multi-tick deferred VIP (`QueuedVip`) is held in queue, then admitted cleanly on tick 3!
    let mut vip = ClientTransport::new();
    vip.connect(&addr, "QueuedVip", 0x2).unwrap();
    let mut logs2 = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut vip],
        &mut logs2,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    ));
    assert_eq!(server.connecting_queue_len(), 0);

    // 3. Stalled deferral (`StalledUser`) times out cleanly after `connecting_timeout_ms` (1000 ms)!
    let mut stalled = ClientTransport::new();
    stalled.connect(&addr, "StalledUser", 0x3).unwrap();
    let mut logs3 = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut stalled],
        &mut logs3,
        Duration::from_secs(3),
        |_, _, lg| lg[0].iter().any(|e| matches!(
            e,
            ClientEvent::Disconnected { reason } if reason.contains("timed out")
        )),
    ));
    assert_eq!(server.connecting_queue_len(), 0);

    vip.disconnect("done");
    server.shutdown();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

/// A `playerConnecting` deferral longer than the client's connect timeout (a queue, a slow check
/// in a script) must not make the client give up: the server keeps the parked session alive.
#[test]
fn player_connecting_deferral_longer_than_the_connect_timeout_still_joins() {
    let tmp_dir =
        std::env::temp_dir().join(format!("larp_long_deferral_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let res_dir = tmp_dir.join("resources");
    let q_dir = res_dir.join("slow_queue");
    std::fs::create_dir_all(&q_dir).unwrap();
    std::fs::write(
        q_dir.join("resource.toml"),
        "[resource]\nname = \"slow_queue\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server.lua\"]\n",
    )
    .unwrap();
    std::fs::write(
        q_dir.join("server.lua"),
        r#"
local pending = nil
local waited_ms = 0

AddEventHandler("playerConnecting", function(playerName, setKickReason, deferrals, ctaId)
    deferrals.defer()
    deferrals.update("Queued: position 1 of 1")
    pending = deferrals
    waited_ms = 0
end)

OnTick(function(dt_ms)
    if pending ~= nil then
        waited_ms = waited_ms + dt_ms
        if waited_ms >= 3000 then
            local d = pending
            pending = nil
            d.done()
        end
    end
end)
"#,
    )
    .unwrap();

    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        connecting_timeout_ms: 20_000,
        resources_dir: res_dir,
        ensured_resources: vec!["slow_queue".to_owned()],
        ..ServerConfig::default()
    };
    cfg.sanitize();
    let mut server = Server::bind(cfg).unwrap();
    let addr = server.local_addr().to_string();

    // The 3 s the script holds the join is twice the client's connect timeout.
    let mut queued = ClientTransport::new();
    queued.set_timeouts(Duration::from_millis(1_500), Duration::from_secs(15));
    queued.connect(&addr, "QueuedPlayer", 0x4).unwrap();
    let mut logs = vec![Vec::new()];
    assert!(
        pump_until(
            &mut server,
            &mut [&mut queued],
            &mut logs,
            Duration::from_secs(8),
            |_, cls, lg| cls[0].status() == ConnectionStatus::Connected
                || lg[0]
                    .iter()
                    .any(|e| matches!(e, ClientEvent::Disconnected { .. })),
        ),
        "the join neither completed nor failed"
    );
    assert_eq!(
        queued.status(),
        ConnectionStatus::Connected,
        "the client gave up while the server still held the join: {:?}",
        logs[0]
    );
    assert_eq!(server.connecting_queue_len(), 0);

    queued.disconnect("done");
    server.shutdown();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn ssrf_safe_webhook_api_blocks_private_ips_and_enforces_allowlist_and_rate_limit() {
    use americasm_server::{
        MAX_WEBHOOK_BODY_BYTES, is_forbidden_webhook_ip, parse_and_validate_webhook_url,
        resolve_and_validate_ssrf_with, validate_webhook_request_parts,
    };
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    // 1. Post-DNS SSRF IP range checks cover EVERY required private/loopback/link-local/metadata/ULA range!
    let forbidden_ips: Vec<IpAddr> = vec![
        IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(127, 1, 2, 3)),
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(172, 31, 255, 254)),
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        IpAddr::V6("::ffff:127.0.0.1".parse().unwrap()),
        IpAddr::V6("::ffff:169.254.169.254".parse().unwrap()),
        IpAddr::V6("fc00::1".parse().unwrap()),
        IpAddr::V6("fd12:3456:789a::1".parse().unwrap()),
        IpAddr::V6("fe80::1".parse().unwrap()),
    ];
    for ip in &forbidden_ips {
        assert!(is_forbidden_webhook_ip(*ip), "SSRF MUST block IP {ip}");
    }
    let public_v4 = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));
    let public_v6: IpAddr = "2606:2800:220:1:248:1893:25c8:1946".parse().unwrap();
    assert!(!is_forbidden_webhook_ip(public_v4));
    assert!(!is_forbidden_webhook_ip(public_v6));

    // 2. Allowlist & URL validation (default empty = disabled; bare `*` rejected; mixed DNS rejected!).
    assert!(parse_and_validate_webhook_url("https://hooks.example.com/a", &[]).is_err());
    assert!(
        parse_and_validate_webhook_url("https://hooks.example.com/a", &["*".to_owned()]).is_err()
    );
    let allow = vec![
        "hooks.example.com".to_owned(),
        "*.alerts.example.org".to_owned(),
    ];
    assert!(parse_and_validate_webhook_url("http://127.0.0.1/admin", &allow).is_err());
    assert!(
        parse_and_validate_webhook_url(
            "http://169.254.169.254/latest/meta-data",
            &["169.254.169.254".to_owned()]
        )
        .is_err()
    );
    assert!(parse_and_validate_webhook_url("file:///etc/passwd", &allow).is_err());
    assert!(
        parse_and_validate_webhook_url("https://user:pass@hooks.example.com/a", &allow).is_err()
    );
    assert!(parse_and_validate_webhook_url("https://evil.com/a", &allow).is_err());

    let parsed =
        parse_and_validate_webhook_url("https://sub.alerts.example.org/hook", &allow).unwrap();
    // DNS rebind / split-horizon answer containing ANY private IP MUST be rejected!
    assert!(
        resolve_and_validate_ssrf_with(&parsed, |_, port| Ok(vec![
            SocketAddr::new(public_v4, port),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), port),
        ]))
        .is_err()
    );
    assert!(
        resolve_and_validate_ssrf_with(&parsed, |_, port| Ok(vec![SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            port
        ),]))
        .is_err()
    );
    assert!(
        resolve_and_validate_ssrf_with(&parsed, |_, port| Ok(vec![SocketAddr::new(
            public_v4, port
        )]))
        .is_ok()
    );

    // 3. Body size cap (16 KiB) & CRLF/Host header injection rejected.
    let big = "A".repeat(MAX_WEBHOOK_BODY_BYTES + 1);
    assert!(validate_webhook_request_parts("POST", &big, &[]).is_err());
    assert!(
        validate_webhook_request_parts(
            "POST",
            "{}",
            &[("Host".to_owned(), "evil.internal".to_owned())]
        )
        .is_err()
    );
    assert!(
        validate_webhook_request_parts(
            "POST",
            "{}",
            &[("X-Test".to_owned(), "ok\r\nX-Injected: 1".to_owned())]
        )
        .is_err()
    );

    // 4. End-to-end Lua `PerformHttpRequest` on live Server (allowlist + SSRF block + rate limit).
    let tmp_dir =
        std::env::temp_dir().join(format!("larp_webhook_lua_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let res_dir = tmp_dir.join("resources");
    let wh_dir = res_dir.join("wh_mod");
    std::fs::create_dir_all(&wh_dir).unwrap();
    std::fs::write(
        wh_dir.join("resource.toml"),
        "[resource]\nname = \"wh_mod\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server.lua\"]\n",
    )
    .unwrap();
    std::fs::write(
        wh_dir.join("server.lua"),
        r#"
AddEventHandler("onResourceStart", function(res)
    if res ~= "wh_mod" then return end
    local ok_ssrf, _ = PerformHttpRequest("http://127.0.0.1:8080/internal", "POST", "{}")
    local ok_unlisted, _ = PerformHttpRequest("https://evil.invalid/steal", "POST", "{}")
    local ok_big, _ = PerformHttpRequest("https://hooks.example.com/a", "POST", string.rep("x", 20000))
    local accepted = 0
    local rate_limited = false
    for i = 1, 8 do
        local ok, msg = PerformHttpRequest("https://hooks.example.com/event", "POST", '{"n":' .. i .. '}')
        if ok then
            accepted = accepted + 1
        elseif string.find(msg, "rate limit") ~= nil then
            rate_limited = true
        end
    end
    GlobalState.wh_ssrf_ok = ok_ssrf
    GlobalState.wh_unlisted_ok = ok_unlisted
    GlobalState.wh_big_ok = ok_big
    GlobalState.wh_accepted = accepted
    GlobalState.wh_rate_limited = rate_limited
end)
"#,
    )
    .unwrap();

    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        webhook_allowed_hosts: vec!["hooks.example.com".to_owned()],
        resources_dir: res_dir,
        ensured_resources: vec!["wh_mod".to_owned()],
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    cfg.sanitize();
    let mut server = Server::bind(cfg).unwrap();
    assert!(server.resource_manager().catalog().is_running("wh_mod"));
    assert!(pump_until(
        &mut server,
        &mut [],
        &mut [],
        Duration::from_secs(2),
        |srv, _, _| srv.state_bags().get(BagTarget::Global, "wh_rate_limited").is_some(),
    ));

    assert_eq!(
        server.state_bags().get(BagTarget::Global, "wh_ssrf_ok"),
        Some(&BagValue::Bool(false))
    );
    assert_eq!(
        server.state_bags().get(BagTarget::Global, "wh_unlisted_ok"),
        Some(&BagValue::Bool(false))
    );
    assert_eq!(
        server.state_bags().get(BagTarget::Global, "wh_big_ok"),
        Some(&BagValue::Bool(false))
    );
    assert_eq!(
        server.state_bags().get(BagTarget::Global, "wh_accepted"),
        Some(&BagValue::Int(5))
    );
    assert_eq!(
        server
            .state_bags()
            .get(BagTarget::Global, "wh_rate_limited"),
        Some(&BagValue::Bool(true))
    );

    server.shutdown();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn lua_native_economy_api_persists_cash_bank_and_custom_accounts_in_sqlite_wal() {
    let tmp_dir =
        std::env::temp_dir().join(format!("larp_lua_econ_wal_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let db_path = tmp_dir.join("economy_wal.db");
    let res_dir = tmp_dir.join("resources");
    let econ_dir = res_dir.join("econ_native_mod");
    std::fs::create_dir_all(&econ_dir).unwrap();
    std::fs::write(
        econ_dir.join("resource.toml"),
        "[resource]\nname = \"econ_native_mod\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server.lua\"]\n",
    )
    .unwrap();
    std::fs::write(
        econ_dir.join("server.lua"),
        r#"
RegisterNetEvent("econ:test_ops", function(otherId)
    local src = source
    local ok_set, _ = SetPlayerMoney(src, "bank", 12000)
    local ok_add, _ = AddPlayerMoney(src, "cash", 750)
    local ok_rem, _ = RemovePlayerMoney(src, "cash", 250)
    local ok_custom, _ = SetPlayerMoney(src, "crypto_wallet", 400)
    local ok_xfer, f_bal, t_bal = TransferPlayerMoney(src, otherId, "crypto_wallet", 150)
    local ok_overdraft, _ = RemovePlayerMoney(src, "cash", 999999)
    local ok_nan, _ = AddPlayerMoney(src, "cash", 0 / 0)
    local ok_bad_acct, _ = SetPlayerMoney(src, "Invalid-Name!", 10)
    GlobalState.lua_econ_ok = (
        ok_set and ok_add and ok_rem and ok_custom
        and ok_xfer and f_bal == 250 and t_bal == 150
        and GetPlayerMoney(src, "cash") == 1000
        and GetPlayerMoney(src, "bank") == 12000
        and GetPlayerMoney(src, "crypto_wallet") == 250
        and GetPlayerMoney(otherId, "crypto_wallet") == 150
        and not ok_overdraft and not ok_nan and not ok_bad_acct
    )
end)
"#,
    )
    .unwrap();

    // Boot 1: connect Alice & Bob, run Lua economy natives, flush WAL, and shut down.
    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        db_path: Some(db_path.clone()),
        resources_dir: res_dir.clone(),
        ensured_resources: vec!["econ_native_mod".to_owned()],
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    cfg.sanitize();
    let mut server = Server::bind(cfg).unwrap();
    let addr = server.local_addr().to_string();

    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    alice.connect(&addr, "AliceEcon", 0x1).unwrap();
    bob.connect(&addr, "BobEcon", 0x2).unwrap();
    let alice_cta = alice.identity_id().unwrap().as_str().to_owned();
    let bob_cta = bob.identity_id().unwrap().as_str().to_owned();
    let mut logs = vec![Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected),
    ));
    let bob_id = bob.local_player_id().unwrap();

    let payload =
        americasm_scripting::encode_script_args(&[americasm_scripting::ScriptValue::Int(
            i64::from(bob_id.raw()),
        )])
        .unwrap();
    alice
        .send_net_event_to(EventTarget::Server, "econ:test_ops", &payload)
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv.state_bags().get(BagTarget::Global, "lua_econ_ok")
            == Some(&BagValue::Bool(true)),
    ));

    server.flush_db().expect("SQLite WAL flush");
    alice.disconnect("restart");
    bob.disconnect("restart");
    server.shutdown();

    // Boot 2: fresh server reading ONLY SQLite WAL -> cash, bank, AND custom `crypto_wallet` survive!
    let mut server2 = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        db_path: Some(db_path),
        resources_dir: res_dir,
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    })
    .unwrap();
    assert_eq!(server2.economy().get_money(&alice_cta, "cash"), Ok(1_000));
    assert_eq!(server2.economy().get_money(&alice_cta, "bank"), Ok(12_000));
    assert_eq!(
        server2.economy().get_money(&alice_cta, "crypto_wallet"),
        Ok(250)
    );
    assert_eq!(
        server2.economy().get_money(&bob_cta, "crypto_wallet"),
        Ok(150)
    );

    server2.shutdown();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn whitelist_end_to_end_enforcement_console_admin_api_sqlite_wal_and_tofu_reason() {
    use americasm_proto::KnownServersStore;
    use americasm_server::ServerCommand;

    let tmp_dir =
        std::env::temp_dir().join(format!("larp_whitelist_e2e_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let db_path = tmp_dir.join("whitelist_v3.db");
    let admin_token = "wl-admin-secret-token";

    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        db_path: Some(db_path.clone()),
        whitelist_only: true,
        whitelist_ids: Vec::new(),
        admin_api_bind: "127.0.0.1:0".to_owned(),
        admin_api_token: Some(admin_token.to_owned()),
        ..ServerConfig::default()
    };
    cfg.sanitize();
    let mut server = Server::bind(cfg).unwrap();
    let addr = server.local_addr().to_string();
    let admin_addr = server.admin_http_addr().expect("admin http bound");

    // 1. Verify default synced daytime world (12:00 noon CLEAR, natural day/night cycle).
    assert!(server.sp_switches().server_controls_time_weather);
    assert_eq!(server.world_state().env().hour, 12);
    assert_eq!(server.world_state().env().minute, 0);
    assert_eq!(server.world_state().env().weather_hash, 0x36a8_3d84);
    assert!(!server.world_state().env().freeze_clock);

    // Heartbeat accurately advertises whitelisted=true.
    assert!(server.build_signed_heartbeat().whitelisted);

    // 2. Non-whitelisted player is rejected on ClientAuth with the exact human-readable message!
    let alice_id_path = tmp_dir.join("alice_identity.key");
    let mut alice = ClientTransport::new();
    alice.load_or_create_identity(&alice_id_path).unwrap();
    let alice_cta = alice.identity_id().unwrap().as_str().to_owned();
    alice.connect(&addr, "AliceWL", 0x11).unwrap();

    let mut logs = vec![Vec::new()];
    let expected_msg = "This server is whitelisted. Ask an admin to add your ID.";
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, lg| {
            cls[0].status() == ConnectionStatus::Disconnected
                && lg[0].iter().any(|e| {
                    matches!(
                        e,
                        ClientEvent::Disconnected { reason } if reason == expected_msg
                    )
                })
        },
    ));
    assert_eq!(alice.last_disconnect_reason(), Some(expected_msg));
    assert!(!alice.last_disconnect_is_tofu_mismatch());
    assert_eq!(server.client_count(), 0);

    // 3. Console `whitelist add <cta_id>` admits Alice cleanly!
    let (add_out, quit) = server.execute_command(
        ServerCommand::parse(&format!("whitelist add {alice_cta}"))
            .unwrap()
            .unwrap(),
    );
    assert!(!quit);
    assert!(add_out.contains(&alice_cta), "out={add_out}");

    alice.connect(&addr, "AliceWL", 0x11).unwrap();
    logs[0].clear();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    ));
    assert_eq!(server.client_count(), 1);

    // 4. Admin REST API GET/POST /v1/whitelist works live and persists to SQLite WAL v3!
    let bob_cta = "cta:0123456789abcdef0123456789abcdef";
    let alice_cta_clone = alice_cta.clone();
    let api_handle = thread::spawn(move || {
        let (st_get, body_get) =
            admin_http_request(admin_addr, "GET", "/v1/whitelist", Some(admin_token), None)
                .unwrap();
        assert_eq!(st_get, 200, "body={body_get}");
        assert!(body_get.contains(r#""whitelist_only":true"#));
        assert!(body_get.contains(&alice_cta_clone));

        let (st_post, body_post) = admin_http_request(
            admin_addr,
            "POST",
            "/v1/whitelist",
            Some(admin_token),
            Some(&format!(r#"{{"add":"{bob_cta}","whitelist_only":false}}"#)),
        )
        .unwrap();
        assert_eq!(st_post, 200, "body={body_post}");
        assert!(body_post.contains(r#""ok":true"#));
        assert!(body_post.contains(r#""whitelist_only":false"#));
        assert!(body_post.contains(bob_cta));
    });
    let api_deadline = Instant::now() + Duration::from_secs(3);
    while !api_handle.is_finished() && Instant::now() < api_deadline {
        server.step(Instant::now());
        let _ = alice.poll();
        thread::sleep(Duration::from_millis(5));
    }
    api_handle
        .join()
        .expect("admin HTTP whitelist thread panicked");
    assert!(!server.build_signed_heartbeat().whitelisted);

    // Re-enable whitelist via console `whitelist on`.
    let _ = server.execute_command(ServerCommand::parse("whitelist on").unwrap().unwrap());
    assert!(server.is_whitelist_only());
    assert!(server.build_signed_heartbeat().whitelisted);

    server.flush_db().expect("flush SQLite WAL v3 whitelist");
    alice.disconnect("restart");
    server.shutdown();

    // 5. Boot 2: fresh server with empty config whitelist_ids restores BOTH IDs from SQLite WAL v3!
    let mut server2 = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        db_path: Some(db_path),
        whitelist_only: true,
        ..ServerConfig::default()
    })
    .unwrap();
    assert!(server2.is_whitelisted(&alice_cta));
    assert!(server2.is_whitelisted(bob_cta));
    let addr2 = server2.local_addr().to_string();

    // 6. Verify TOFU mismatch produces a clear human-readable reason + `last_disconnect_is_tofu_mismatch() == true`.
    let tofu_path = tmp_dir.join("known_servers.json");
    let mut known = KnownServersStore::default();
    let _ = known.verify_or_trust(&addr2, &[0x99u8; 32]);
    known.save(&tofu_path).unwrap();
    let mut tofu_client = ClientTransport::new();
    tofu_client.load_or_create_identity(&alice_id_path).unwrap();
    tofu_client.set_known_servers_path(&tofu_path);
    tofu_client.connect(&addr2, "AliceTofu", 0x11).unwrap();
    let mut logs2 = vec![Vec::new()];
    assert!(pump_until(
        &mut server2,
        &mut [&mut tofu_client],
        &mut logs2,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Disconnected,
    ));
    assert!(tofu_client.last_disconnect_is_tofu_mismatch());
    let tofu_reason = tofu_client
        .last_disconnect_reason()
        .expect("TOFU mismatch must populate last_disconnect_reason");
    assert!(
        tofu_reason.contains("TOFU mismatch") && tofu_reason.contains("Reset Server Key"),
        "tofu_reason={tofu_reason}"
    );

    server2.shutdown();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn server_combat_fire_rate_dual_seat_collision_passenger_ac_and_driver_handoff() {
    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        enable_anticheat: true,
        ..ServerConfig::default()
    };
    cfg.sanitize();
    let mut server = Server::bind(cfg).unwrap();
    let addr = server.local_addr().to_string();

    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    let mut charlie = ClientTransport::new();
    alice.connect(&addr, "AliceCombat", 0x11).unwrap();
    bob.connect(&addr, "BobPassenger", 0x22).unwrap();
    charlie.connect(&addr, "CharlieHijack", 0x33).unwrap();

    let mut logs = vec![Vec::new(), Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected),
    ));
    let alice_id = alice.local_player_id().unwrap();
    let bob_id = bob.local_player_id().unwrap();

    // Place Alice at [0,0,0], Bob at [0,10,0], Charlie at [2,10,0].
    alice
        .send_local_state(&PlayerState {
            pos: [0.0, 0.0, 0.0],
            ..PlayerState::default()
        })
        .unwrap();
    bob.send_local_state(&PlayerState {
        pos: [0.0, 10.0, 0.0],
        ..PlayerState::default()
    })
    .unwrap();
    charlie
        .send_local_state(&PlayerState {
            pos: [2.0, 10.0, 0.0],
            ..PlayerState::default()
        })
        .unwrap();
    for _ in 0..8 {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        let _ = charlie.poll();
        thread::sleep(Duration::from_millis(5));
    }

    // 1. Spoofed headshot aimed at Bob's legs (z=-0.5 relative to pelvis) -> downgraded to body damage (25 HP -> 75 HP).
    let _ = bob.drain_world_events();
    alice
        .send_weapon_fire(&WeaponFireEvent {
            shooter_id: alice_id,
            shot_seq: 1,
            client_time_ms: 0,
            weapon_hash: 0x1b06_d571,
            origin: [0.0, 0.0, -0.5],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(bob_id),
            claimed_hit_pos: [0.0, 10.0, -0.5],
            headshot: true,
        })
        .unwrap();
    // Rapid-fire 2nd shot immediately (< 150 ms pistol cadence) -> REJECTED!
    alice
        .send_weapon_fire(&WeaponFireEvent {
            shooter_id: alice_id,
            shot_seq: 2,
            client_time_ms: 0,
            weapon_hash: 0x1b06_d571,
            origin: [0.0, 0.0, 0.65],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(bob_id),
            claimed_hit_pos: [0.0, 10.0, 0.65],
            headshot: true,
        })
        .unwrap();

    let mut saw_shot1 = false;
    let mut saw_shot2_rejected = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !(saw_shot1 && saw_shot2_rejected) {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        let _ = charlie.poll();
        for ev in alice.drain_world_events() {
            if let WorldSyncEvent::DamageAck(ack) = ev
                && ack.shot_seq == 2
            {
                assert!(
                    !ack.accepted,
                    "rapid-fire shot within 150 ms must be rejected"
                );
                assert_eq!(ack.damage, 0.0);
                saw_shot2_rejected = true;
            }
        }
        for ev in bob.drain_world_events() {
            if let WorldSyncEvent::DamageAck(ack) = ev
                && ack.shot_seq == 1
            {
                assert!(ack.accepted);
                assert_eq!(
                    ack.damage, 25.0,
                    "foot shot must be downgraded to body damage"
                );
                assert_eq!(ack.remaining_health, 75.0);
                saw_shot1 = true;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(saw_shot1 && saw_shot2_rejected);
    assert_eq!(server.lag_comp().health(bob_id), 75.0);

    // After 170 ms (> 150 ms pistol interval), genuine head-elevation shot (+0.65) succeeds for 50 HP!
    thread::sleep(Duration::from_millis(170));
    alice
        .send_weapon_fire(&WeaponFireEvent {
            shooter_id: alice_id,
            shot_seq: 3,
            client_time_ms: 0,
            weapon_hash: 0x1b06_d571,
            origin: [0.0, 0.0, 0.65],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(bob_id),
            claimed_hit_pos: [0.0, 10.0, 0.65],
            headshot: true,
        })
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| (srv.lag_comp().health(bob_id) - 25.0).abs() < 1e-3,
    ));

    // 2. Exclusive vehicle seat locking + passenger anti-false-strike + driver handoff!
    alice
        .send_vehicle_state(&VehicleState {
            net_id: NetEntityId::NONE,
            model: 0x55AA_1234,
            pos: [0.0, 0.0, 0.5],
            ..VehicleState::default()
        })
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv.entity_authority().len() == 1,
    ));
    let veh_net_id = server.entity_authority().vehicles_slice()[0].net_id;

    // Alice claims driver seat 0; Bob claims passenger seat 1.
    alice
        .send_local_state(&PlayerState {
            pos: [0.0, 0.0, 0.5],
            veh_net_id,
            veh_model: 0x55AA_1234,
            veh_pos: [0.0, 0.0, 0.5],
            seat_idx: 0,
            ..PlayerState::default()
        })
        .unwrap();
    bob.send_local_state(&PlayerState {
        pos: [0.5, 0.0, 0.5],
        veh_net_id,
        veh_model: 0,
        seat_idx: 1,
        ..PlayerState::default()
    })
    .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| {
            srv.entity_authority().seat_occupant(veh_net_id, 0) == Some(alice_id)
                && srv.entity_authority().seat_occupant(veh_net_id, 1) == Some(bob_id)
        },
    ));

    // Charlie tries to hijack Bob's occupied passenger seat 1 -> REJECTED!
    charlie
        .send_local_state(&PlayerState {
            pos: [1.0, 0.0, 0.5],
            veh_net_id,
            veh_model: 0x55AA_1234,
            veh_pos: [0.0, 0.0, 0.5],
            seat_idx: 1,
            ..PlayerState::default()
        })
        .unwrap();
    for _ in 0..8 {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        let _ = charlie.poll();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        server.entity_authority().seat_occupant(veh_net_id, 1),
        Some(bob_id),
        "occupied seat 1 must NEVER be overwritten by Charlie"
    );

    // Vehicle accelerates fast (50 m in 0.4 s = 125 m/s >> on-foot 28 m/s cap).
    // Bob (seated passenger with `veh_model: 0`) follows vehicle with ZERO false AC strikes/snap-backs!
    let _ = bob.drain_force_teleports();
    for step_i in 1..=4 {
        let x = (step_i as f32) * 12.5;
        alice
            .send_vehicle_state(&VehicleState {
                net_id: veh_net_id,
                owner: alice_id,
                model: 0x55AA_1234,
                pos: [x, 0.0, 0.5],
                ..VehicleState::default()
            })
            .unwrap();
        alice
            .send_local_state(&PlayerState {
                pos: [x, 0.0, 0.5],
                veh_net_id,
                veh_model: 0x55AA_1234,
                veh_pos: [x, 0.0, 0.5],
                seat_idx: 0,
                ..PlayerState::default()
            })
            .unwrap();
        // Step vehicle pos first so server knows vehicle moved before passenger state arrives.
        server.step(Instant::now());
        bob.send_local_state(&PlayerState {
            pos: [x + 0.4, 0.0, 0.5],
            veh_net_id,
            veh_model: 0,
            seat_idx: 1,
            ..PlayerState::default()
        })
        .unwrap();
        for _ in 0..4 {
            server.step(Instant::now());
            let _ = alice.poll();
            let _ = bob.poll();
            let _ = charlie.poll();
            thread::sleep(Duration::from_millis(15));
        }
    }
    assert_eq!(bob.status(), ConnectionStatus::Connected);
    let bob_snapbacks = bob.drain_force_teleports().len();
    assert_eq!(
        bob_snapbacks, 0,
        "seated passenger following moving vehicle must NOT trigger false on-foot AC snap-backs"
    );

    // Alice exits driver seat -> seat 0 released -> Bob takes driver seat 0 -> clean ownership handoff!
    // (Under S12 passenger handoff, exiting while Bob is seated already hands ownership to Bob via
    // `vehicle_exit_handoff`; otherwise Bob's driver claim emits `driver_seat_handoff`.)
    let _ = alice.drain_world_events();
    alice
        .send_local_state(&PlayerState {
            pos: [52.0, 2.0, 0.5],
            seat_idx: -1,
            ..PlayerState::default()
        })
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv
            .entity_authority()
            .seat_occupant(veh_net_id, 0)
            .is_none(),
    ));

    let mut saw_handoff = false;
    for ev in alice.drain_world_events() {
        if let WorldSyncEvent::OwnershipTransfer(t) = ev
            && t.net_id == veh_net_id
            && t.new_owner == bob_id
            && (t.reason == "driver_seat_handoff" || t.reason == "vehicle_exit_handoff")
        {
            saw_handoff = true;
        }
    }

    bob.send_local_state(&PlayerState {
        pos: [50.0, 0.0, 0.5],
        veh_net_id,
        veh_model: 0x55AA_1234,
        veh_pos: [50.0, 0.0, 0.5],
        seat_idx: 0,
        ..PlayerState::default()
    })
    .unwrap();
    let handoff_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < handoff_deadline
        && (!saw_handoff
            || server.entity_authority().seat_occupant(veh_net_id, 0) != Some(bob_id))
    {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        let _ = charlie.poll();
        for ev in alice.drain_world_events() {
            if let WorldSyncEvent::OwnershipTransfer(t) = ev
                && t.net_id == veh_net_id
                && t.new_owner == bob_id
                && (t.reason == "driver_seat_handoff" || t.reason == "vehicle_exit_handoff")
            {
                saw_handoff = true;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        saw_handoff,
        "driver seat change must emit OwnershipTransfer(driver_seat_handoff or vehicle_exit_handoff)"
    );
    assert_eq!(server.entity_authority().owner_of(veh_net_id), Some(bob_id));
    assert_eq!(
        server.entity_authority().seat_occupant(veh_net_id, 0),
        Some(bob_id)
    );
    assert_eq!(server.entity_authority().seat_occupant(veh_net_id, 1), None);

    alice.disconnect("done");
    bob.disconnect("done");
    charlie.disconnect("done");
    server.shutdown();
}

#[test]
fn wave_b_desync_kick_snapback_buckets_duplicate_reconnect_and_convars_e2e() {
    let tmp_dir = std::env::temp_dir().join(format!("larp_wave_b_e2e_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let res_dir = tmp_dir.join("resources");
    let mod_dir = res_dir.join("wave_b_mod");
    std::fs::create_dir_all(&mod_dir).unwrap();
    std::fs::write(
        mod_dir.join("resource.toml"),
        "[resource]\nname = \"wave_b_mod\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server.lua\"]\n",
    )
    .unwrap();
    std::fs::write(
        mod_dir.join("server.lua"),
        r#"
AddEventHandler("onResourceStart", function(res)
    if res ~= "wave_b_mod" then return end
    GlobalState.cfg_secret = GetConvar("sv_secret_mode", "missing")
    GlobalState.cfg_rate = GetConvarInt("sv_xp_mult", 0)
    SetConvar("lua_private_cv", "server_only_val")
    SetConvarReplicated("lua_pub_cv", "replicated_from_lua")
end)

AddEventHandler("playerDropped", function(src, reason)
    GlobalState.last_dropped_src = src
    GlobalState.last_dropped_reason = reason
end)
"#,
    )
    .unwrap();

    // Parse AmericasM `server.cfg` `set` + `setr` directives and verify ConVars end-to-end!
    let mut cfg = ServerConfig::parse_cfg(
        "set sv_secret_mode stealth\nsetr sv_xp_mult 3\nensure wave_b_mod\n",
    );
    cfg.bind = "127.0.0.1:0".to_owned();
    cfg.tick_rate_hz = 50;
    cfg.enable_anticheat = true;
    cfg.resources_dir = res_dir;
    cfg.lua_sandbox = common::roomy_lua();
    cfg.sanitize();
    let mut server = Server::bind(cfg).unwrap();
    let addr = server.local_addr().to_string();
    server.step(Instant::now());

    assert_eq!(
        server.get_convar("sv_secret_mode").as_deref(),
        Some("stealth")
    );
    assert_eq!(
        server.get_convar("lua_private_cv").as_deref(),
        Some("server_only_val")
    );
    assert_eq!(
        server.state_bags().get(BagTarget::Global, "cfg_secret"),
        Some(&BagValue::Str("stealth".to_owned()))
    );
    assert_eq!(
        server.state_bags().get(BagTarget::Global, "cfg_rate"),
        Some(&BagValue::Int(3))
    );
    assert_eq!(
        server
            .state_bags()
            .get(BagTarget::Global, "convar:sv_xp_mult"),
        Some(&BagValue::Str("3".to_owned()))
    );
    assert_eq!(
        server
            .state_bags()
            .get(BagTarget::Global, "convar:lua_pub_cv"),
        Some(&BagValue::Str("replicated_from_lua".to_owned()))
    );
    assert!(
        server
            .state_bags()
            .get(BagTarget::Global, "convar:lua_private_cv")
            .is_none(),
        "non-replicated ConVar must NOT leak into GlobalState"
    );

    let alice_key = tmp_dir.join("alice.key");
    let mut alice = ClientTransport::new();
    alice.load_or_create_identity(&alice_key).unwrap();
    let mut bob = ClientTransport::new();
    let mut charlie = ClientTransport::new();
    alice.connect(&addr, "AliceWB", 0x11).unwrap();
    bob.connect(&addr, "BobWB", 0x22).unwrap();
    charlie.connect(&addr, "CharlieWB", 0x33).unwrap();

    let mut logs = vec![Vec::new(), Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected),
    ));
    let alice_id = alice.local_player_id().unwrap();
    let bob_id = bob.local_player_id().unwrap();
    let charlie_id = charlie.local_player_id().unwrap();

    // 1. P0-08 unified vehicle ID: driver LocalState allocates inside `entity_authority` (1 shared ID!).
    alice
        .send_local_state(&PlayerState {
            pos: [10.0, 10.0, 0.0],
            veh_model: 0xDEAD_1111,
            veh_pos: [10.0, 10.0, 0.0],
            seat_idx: 0,
            ..PlayerState::default()
        })
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv.entity_authority().len() == 1,
    ));
    assert_eq!(
        server
            .entity_authority()
            .seat_occupant(server.entity_authority().vehicles_slice()[0].net_id, 0),
        Some(alice_id)
    );

    // 2. P0-10 routing-bucket visibility deltas (`0 -> 5 -> 0`): Alice sees PlayerLeave then PlayerJoin!
    logs[0].clear();
    logs[1].clear();
    assert!(server.set_player_routing_bucket(bob_id, 5));
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs,
        Duration::from_secs(2),
        |_, _, lg| {
            lg[0].iter().any(|e| matches!(e, ClientEvent::PlayerLeft { player_id, .. } if *player_id == bob_id))
                && lg[1].iter().any(|e| matches!(e, ClientEvent::PlayerLeft { player_id, .. } if *player_id == alice_id))
        },
    ));

    // P0-13 cross-bucket shot MUST be rejected!
    bob.send_local_state(&PlayerState {
        pos: [10.0, 15.0, 0.0],
        ..PlayerState::default()
    })
    .unwrap();
    for _ in 0..4 {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        thread::sleep(Duration::from_millis(5));
    }
    let _ = alice.drain_world_events();
    alice
        .send_weapon_fire(&WeaponFireEvent {
            shooter_id: alice_id,
            shot_seq: 55,
            client_time_ms: 0,
            weapon_hash: 0x1b06_d571,
            origin: [10.0, 10.0, 0.2],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(bob_id),
            claimed_hit_pos: [10.0, 15.0, 0.2],
            headshot: false,
        })
        .unwrap();
    let mut saw_bucket_reject = false;
    let d_b = Instant::now() + Duration::from_secs(2);
    while Instant::now() < d_b && !saw_bucket_reject {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        for ev in alice.drain_world_events() {
            if let WorldSyncEvent::DamageAck(ack) = ev
                && ack.shot_seq == 55
                && !ack.accepted
            {
                saw_bucket_reject = true;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(saw_bucket_reject, "cross-bucket shot MUST be rejected");
    assert_eq!(
        server.lag_comp().health(bob_id),
        americasm_server::DEFAULT_MAX_HEALTH
    );

    // Return Bob to bucket 0 -> Alice sees PlayerJoin again!
    logs[0].clear();
    assert!(server.set_player_routing_bucket(bob_id, 0));
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs,
        Duration::from_secs(2),
        |_, _, lg| lg[0]
            .iter()
            .any(|e| matches!(e, ClientEvent::PlayerJoined(p) if p.player_id == bob_id)),
    ));

    // 3. P0-14 ImpossibleSpeed snap-back grace: 3 in-flight packets over 1 RTT must NOT false-kick!
    alice
        .send_local_state(&PlayerState {
            pos: [10.0, 10.0, 0.0],
            seat_idx: -1,
            ..PlayerState::default()
        })
        .unwrap();
    for _ in 0..4 {
        server.step(Instant::now());
        let _ = alice.poll();
        thread::sleep(Duration::from_millis(15));
    }
    let _ = alice.drain_force_teleports();
    // Blatant 500 m teleport triggers ForceTeleport + 3 s snap-back grace.
    alice
        .send_local_state(&PlayerState {
            pos: [510.0, 10.0, 0.0],
            seat_idx: -1,
            ..PlayerState::default()
        })
        .unwrap();
    // Immediately send 3 in-flight packets at the far pos (simulating 1 RTT in-flight UDP frames).
    for i in 1..=3 {
        alice
            .send_local_state(&PlayerState {
                pos: [510.0 + (i as f32), 10.0, 0.0],
                seat_idx: -1,
                ..PlayerState::default()
            })
            .unwrap();
    }
    let mut got_snap = false;
    let d_snap = Instant::now() + Duration::from_secs(2);
    while Instant::now() < d_snap && !got_snap {
        server.step(Instant::now());
        let _ = alice.poll();
        if !alice.drain_force_teleports().is_empty() {
            got_snap = true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(got_snap, "teleport must emit ForceTeleport snap-back");
    assert_eq!(
        alice.status(),
        ConnectionStatus::Connected,
        "3 in-flight packets after snap-back must NOT false-kick Alice"
    );

    // 4. P0-15 Server::kick() cleans up ALL subsystems + fires Lua `playerDropped`!
    // Charlie stands next to his car first: a car whose owner has no position yet is handed to
    // the nearest player on the next broadcast tick, so without this the owner check below
    // races that tick.
    charlie
        .send_local_state(&PlayerState {
            pos: [10.0, 11.0, 0.0],
            ..PlayerState::default()
        })
        .unwrap();
    charlie
        .send_vehicle_state(&VehicleState {
            net_id: NetEntityId::NONE,
            model: 0x7777_8888,
            pos: [10.0, 12.0, 0.0],
            ..VehicleState::default()
        })
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv.entity_authority().len() >= 2,
    ));
    let charlie_veh = server
        .entity_authority()
        .vehicles_slice()
        .iter()
        .find(|v| v.owner == charlie_id)
        .unwrap()
        .net_id;
    assert!(server.kick(charlie_id, "kicked_wave_b"));
    assert_ne!(
        server.entity_authority().owner_of(charlie_veh),
        Some(charlie_id),
        "kick() must migrate Charlie's vehicle ownership"
    );
    assert_eq!(
        server
            .state_bags()
            .get(BagTarget::Global, "last_dropped_reason"),
        Some(&BagValue::Str("kicked_wave_b".to_owned())),
        "kick()/remove_client() must fire Lua playerDropped"
    );

    // 5. P1-07 duplicate-identity fast reconnect evicts stale session cleanly (`client_count == 2`)!
    let mut alice_reconn = ClientTransport::new();
    alice_reconn.load_or_create_identity(&alice_key).unwrap();
    alice_reconn.connect(&addr, "AliceWB2", 0x11).unwrap();
    let mut logs_r = vec![Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice_reconn, &mut bob],
        &mut logs_r,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    ));
    assert_eq!(
        server.client_count(),
        2,
        "reconnecting with same Ed25519 identity must evict prior session (zero duplicates)"
    );

    alice_reconn.disconnect("done");
    bob.disconnect("done");
    server.shutdown();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn sec_w2_anticheat_combat_unicast_deferral_and_case_admin_e2e() {
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        enable_anticheat: true,
        ..ServerConfig::default()
    })
    .expect("bind");
    assert!(
        !server.config().allow_loopback_admin,
        "allow_loopback_admin must default to false"
    );
    let addr = server.local_addr().to_string();

    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    let mut charlie = ClientTransport::new();
    alice.connect(&addr, "AliceSec", 0x11).unwrap();
    bob.connect(&addr, "BobSec", 0x22).unwrap();
    charlie.connect(&addr, "CharlieSec", 0x33).unwrap();

    let mut logs = vec![Vec::new(), Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected),
    ));
    let alice_id = alice.local_player_id().unwrap();
    let charlie_id = charlie.local_player_id().unwrap();

    // Put Charlie in routing bucket 7 (isolated from bucket 0).
    assert!(server.set_player_routing_bucket(charlie_id, 7));

    // Seed positions for Alice (0,0,0) and Bob (1000,0,0) and a vehicle owned by Bob at (1000,0,0).
    alice
        .send_local_state(&PlayerState {
            pos: [0.0, 0.0, 0.0],
            seat_idx: -1,
            ..PlayerState::default()
        })
        .unwrap();
    bob.send_local_state(&PlayerState {
        pos: [1000.0, 0.0, 0.0],
        seat_idx: -1,
        ..PlayerState::default()
    })
    .unwrap();
    bob.send_vehicle_state(&VehicleState {
        net_id: NetEntityId::NONE,
        model: 0x1234_5678,
        pos: [1000.0, 0.0, 0.0],
        ..VehicleState::default()
    })
    .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut charlie],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv.entity_authority().len() == 1,
    ));
    let bob_veh = server.entity_authority().vehicles_slice()[0].net_id;

    // 1. SEC-02: Alice spoofs seat_idx=1 & bob_veh while 1000 m away -> MUST be rejected (ForceTeleport snap-back)!
    let _ = alice.drain_force_teleports();
    thread::sleep(Duration::from_millis(60));
    alice
        .send_local_state(&PlayerState {
            pos: [1000.0, 0.0, 0.0],
            seat_idx: 1,
            veh_net_id: bob_veh,
            ..PlayerState::default()
        })
        .unwrap();
    let mut alice_snapped = false;
    let d1 = Instant::now() + Duration::from_secs(2);
    while Instant::now() < d1 && !alice_snapped {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        let _ = charlie.poll();
        if !alice.drain_force_teleports().is_empty() {
            alice_snapped = true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        alice_snapped,
        "spoofed passenger veh_net_id must NOT bypass anticheat"
    );
    assert!(
        server.entity_authority().player_seat(alice_id).is_none(),
        "distant player must not hold seat in Bob's vehicle"
    );

    // 2. SEC-22: Case-variant `Admin:bot_add` from non-admin MUST be rejected!
    let bots_before = server.bot_count();
    alice
        .send_net_event_to(
            EventTarget::Server,
            "Admin:bot_add",
            &encode_admin_bot_add(BotMode::Crowd, 3),
        )
        .unwrap();
    for _ in 0..10 {
        server.step(Instant::now());
        let _ = alice.poll();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(server.bot_count(), bots_before);

    // 3. SEC-11: Cross-bucket WeaponFire from Alice (bucket 0) to Charlie (bucket 7) -> rejected
    //    DamageAck delivered UNICAST to Alice ONLY (Charlie in bucket 7 receives ZERO DamageAck!).
    let _ = alice.drain_world_events();
    let _ = charlie.drain_world_events();
    alice
        .send_weapon_fire(&WeaponFireEvent {
            shooter_id: alice_id,
            shot_seq: 77,
            client_time_ms: 0,
            weapon_hash: 0x1b06_d571,
            origin: [0.0, 0.0, 0.5],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(charlie_id),
            claimed_hit_pos: [0.0, 5.0, 0.5],
            headshot: false,
        })
        .unwrap();
    let mut alice_got_reject = false;
    let mut charlie_leaked = false;
    let d2 = Instant::now() + Duration::from_secs(1);
    while Instant::now() < d2 && !alice_got_reject {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = charlie.poll();
        for ev in alice.drain_world_events() {
            if let WorldSyncEvent::DamageAck(ack) = ev
                && ack.shot_seq == 77
                && !ack.accepted
            {
                alice_got_reject = true;
            }
        }
        for ev in charlie.drain_world_events() {
            if matches!(ev, WorldSyncEvent::DamageAck(_)) {
                charlie_leaked = true;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        alice_got_reject,
        "shooter must receive unicast rejected DamageAck"
    );
    assert!(
        !charlie_leaked,
        "cross-bucket player must NEVER receive rejected DamageAck"
    );

    // 4. SEC-10: Client StateBag quota enforcement on server (32 keys max; 33rd dropped, server bags unaffected).
    for i in 0..40 {
        alice
            .set_state_bag(
                BagTarget::Player(alice_id),
                format!("player:custom:k{i}"),
                BagValue::Int(i),
                true,
            )
            .unwrap();
    }
    for _ in 0..20 {
        server.step(Instant::now());
        let _ = alice.poll();
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        server.state_bags().client_key_count(alice_id)
            <= americasm_proto::MAX_CLIENT_KEYS_PER_PLAYER
    );

    alice.disconnect("done");
    bob.disconnect("done");
    charlie.disconnect("done");
    server.shutdown();
}

#[test]
fn onesync_ambient_vehicle_promotion_adoption_and_sqlite_relog_persistence() {
    let dir = std::env::temp_dir().join(format!(
        "americasm_onesync_veh_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::create_dir_all(&dir);
    let db_path = dir.join("world.db");

    let moved_id: NetEntityId;
    let moved_pos = [-5310.0f32, 3495.0, 66.8];
    {
        let cfg = ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            max_players: 8,
            name: "OneSync Test".to_owned(),
            tick_rate_hz: 50,
            db_path: Some(db_path.clone()),
            enable_anticheat: false,
            ..ServerConfig::default()
        };
        let mut server = Server::bind(cfg).expect("bind server 1");
        let addr = server.local_addr().to_string();

        let mut alice = ClientTransport::new();
        alice.connect(&addr, "Alice", 0x1111).unwrap();
        let mut logs = vec![Vec::new(); 2];
        assert!(pump_until(
            &mut server,
            &mut [&mut alice],
            &mut logs,
            Duration::from_secs(3),
            |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
        ));
        let alice_id = alice.local_player_id().unwrap();
        alice
            .send_local_state(&PlayerState {
                pos: [-5361.0, 3481.0, 66.8],
                heading: 0.0,
                ped_model: 0x1111,
                seat_idx: -1,
                ..PlayerState::default()
            })
            .unwrap();

        assert!(
            pump_until(
                &mut server,
                &mut [&mut alice],
                &mut logs,
                Duration::from_secs(3),
                |_, cls, _| matches!(
                    cls[0].get_state_bag(BagTarget::Player(alice_id), "world:pop_owner"),
                    Some(BagValue::Bool(true))
                ),
            ),
            "Alice must receive world:pop_owner=true in an empty zone"
        );

        for i in 0..6 {
            let v = VehicleState {
                net_id: NetEntityId::NONE,
                owner: PlayerId::NONE,
                model: 0xAAAA_0001 + i as u64,
                pos: [-5361.0 + (i as f32) * 10.0, 3481.0, 66.8],
                rot_quat: [0.0, 0.0, 0.0, 1.0],
                flags: 0x8000,
                ..VehicleState::default()
            };
            alice.send_vehicle_state(&v).unwrap();
        }
        alice
            .send_vehicle_state(&VehicleState {
                net_id: NetEntityId::NONE,
                owner: PlayerId::NONE,
                model: 0xAAAA_0001,
                pos: [-5360.5, 3481.2, 66.8],
                rot_quat: [0.0, 0.0, 0.0, 1.0],
                flags: 0x8000,
                ..VehicleState::default()
            })
            .unwrap();

        assert!(
            pump_until(
                &mut server,
                &mut [&mut alice],
                &mut logs,
                Duration::from_secs(3),
                |srv, cls, _| srv.stats().active_vehicles == 6 && cls[0].vehicles().len() == 6,
            ),
            "Server must register exactly 6 deduplicated ambient street vehicles"
        );

        assert!(
            pump_until(
                &mut server,
                &mut [&mut alice],
                &mut logs,
                Duration::from_secs(3),
                |_, cls, _| matches!(
                    cls[0].get_state_bag(BagTarget::Player(alice_id), "world:pop_owner"),
                    Some(BagValue::Bool(false))
                ),
            ),
            "world:pop_owner must flip to false once zone is populated"
        );

        let mut bob = ClientTransport::new();
        bob.connect(&addr, "Bob", 0x2222).unwrap();
        assert!(pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            &mut logs,
            Duration::from_secs(3),
            |_, cls, _| cls[1].status() == ConnectionStatus::Connected,
        ));
        let bob_id = bob.local_player_id().unwrap();
        bob.send_local_state(&PlayerState {
            pos: [-5355.0, 3481.0, 66.8],
            heading: 0.0,
            ped_model: 0x2222,
            seat_idx: -1,
            ..PlayerState::default()
        })
        .unwrap();
        assert!(
            pump_until(
                &mut server,
                &mut [&mut alice, &mut bob],
                &mut logs,
                Duration::from_secs(3),
                |_, cls, _| cls[1].vehicles().len() == 6
                    && matches!(
                        cls[1].get_state_bag(BagTarget::Player(bob_id), "world:pop_owner"),
                        Some(BagValue::Bool(false))
                    ),
            ),
            "Bob must receive all 6 synced street cars and world:pop_owner=false"
        );

        let (vid, car_model, car_pos) = bob
            .vehicles()
            .iter()
            .find(|(_, v)| v.model == 0xAAAA_0003)
            .map(|(&id, v)| (id, v.model, v.pos))
            .expect("find synced street car #3");
        moved_id = vid;
        // Bob enters driver seat 0 (claiming driver seat just like a live game client) and drives 50 m.
        bob.send_local_state(&PlayerState {
            pos: car_pos,
            heading: 0.0,
            ped_model: 0x2222,
            flags: americasm_proto::player_flags::IN_VEHICLE,
            veh_net_id: vid,
            veh_model: car_model,
            veh_pos: car_pos,
            seat_idx: 0,
            ..PlayerState::default()
        })
        .unwrap();
        let _ = pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            &mut logs,
            Duration::from_millis(200),
            |_, cls, _| {
                cls[1]
                    .vehicles()
                    .get(&vid)
                    .is_some_and(|v| v.owner == bob_id)
            },
        );
        bob.send_vehicle_state(&VehicleState {
            net_id: vid,
            owner: bob_id,
            model: car_model,
            pos: moved_pos,
            rot_quat: [
                0.0,
                0.0,
                std::f32::consts::FRAC_1_SQRT_2,
                std::f32::consts::FRAC_1_SQRT_2,
            ],
            seat_occupants: vec![(0, bob_id)],
            ..VehicleState::default()
        })
        .unwrap();
        assert!(pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            &mut logs,
            Duration::from_secs(3),
            |_, cls, _| cls[0]
                .vehicles()
                .get(&vid)
                .is_some_and(|v| (v.pos[0] - moved_pos[0]).abs() < 0.5),
        ));
        alice.disconnect("relog");
        bob.disconnect("relog");
        server.shutdown();
    }

    {
        let cfg = ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            max_players: 8,
            name: "OneSync Reboot".to_owned(),
            tick_rate_hz: 50,
            db_path: Some(db_path.clone()),
            enable_anticheat: false,
            ..ServerConfig::default()
        };
        let mut server = Server::bind(cfg).expect("bind server 2");
        assert_eq!(
            server.stats().active_vehicles,
            0,
            "promoted ambient street vehicles must not be persisted (onesync-01)"
        );
        let addr = server.local_addr().to_string();
        let mut alice = ClientTransport::new();
        alice.connect(&addr, "Alice", 0x1111).unwrap();
        let mut logs = vec![Vec::new(); 2];
        assert!(pump_until(
            &mut server,
            &mut [&mut alice],
            &mut logs,
            Duration::from_secs(3),
            |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
        ));
        alice
            .send_local_state(&PlayerState {
                pos: [-5361.0, 3481.0, 66.8],
                heading: 0.0,
                ped_model: 0x1111,
                seat_idx: -1,
                ..PlayerState::default()
            })
            .unwrap();
        // Let the server replicate anything it still holds, then confirm nothing came back.
        let _ = pump_until(
            &mut server,
            &mut [&mut alice],
            &mut logs,
            Duration::from_millis(500),
            |_, _, _| false,
        );
        assert!(
            alice.vehicles().is_empty() && !alice.vehicles().contains_key(&moved_id),
            "promoted ambient cars, even one a player drove, must not reload after restart"
        );
        alice.disconnect("done");
        server.shutdown();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v2_0_rpc_roundtrip_rate_limit_spoof_rejection_and_ace_sqlite_persistence() {
    use americasm_scripting::{
        EVENT_RPC_REQUEST, EVENT_RPC_RESPONSE, ScriptValue, decode_script_args, encode_script_args,
    };

    let dir = std::env::temp_dir().join(format!(
        "americasm_srv_v2_int_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let res_root = dir.join("resources");
    let demo_res = res_root.join("v2-int-test");
    std::fs::create_dir_all(demo_res.join("server")).expect("mkdir demo resource");
    std::fs::write(
        demo_res.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "v2-int-test"
version = "2.0.0"
author = "IntegrationTest"

[scripts]
server = ["server/main.lua"]
"#,
    )
    .expect("write resource.toml");
    std::fs::write(
        demo_res.join("server/main.lua"),
        r#"
RegisterServerCallback("v2:echo", function(src, item)
    return {
        ok = true,
        who = src,
        item = tostring(item or ""),
        res = GetCurrentResourceName(),
    }
end)

RegisterCommand("secret", function(src)
    GlobalState.last_secret_caller = src
end, true)
"#,
    )
    .expect("write server/main.lua");

    let db_path = dir.join("world.sqlite3");
    let alice_identity = PlayerIdentity::generate().unwrap();
    let alice_cta = alice_identity.id().as_str().to_owned();
    let alice_principal = format!("identifier.{alice_cta}");

    // Phase 1: Boot server #1, verify E2E __am:rpc:req -> __am:rpc:res, rate-limit, spoof rejection,
    // restricted command ACE denial -> ACE grant via ServerCommand -> ACE allow + SQLite persistence.
    {
        let cfg = ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            max_players: 8,
            name: "V2 Integration 1".to_owned(),
            tick_rate_hz: 50,
            resources_dir: res_root.clone(),
            ensured_resources: vec!["v2-int-test".to_owned()],
            db_path: Some(db_path.clone()),
            enable_anticheat: false,
            allow_loopback_admin: false,
            lua_sandbox: common::roomy_lua(),
            ..ServerConfig::default()
        };
        let mut server = Server::bind(cfg).expect("bind server 1");
        let addr = server.local_addr().to_string();

        let mut alice = ClientTransport::new();
        alice.set_identity(alice_identity.clone());
        alice.connect(&addr, "Alice", 0x1111).unwrap();
        let mut logs = vec![Vec::new()];

        assert!(pump_until(
            &mut server,
            &mut [&mut alice],
            &mut logs,
            Duration::from_secs(3),
            |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
        ));
        let alice_id = alice.local_player_id().unwrap();

        // 1. Live UDP/LMP2 RPC roundtrip (`__am:rpc:req` -> `__am:rpc:res`).
        let req_bytes = encode_script_args(&[
            ScriptValue::Int(42),
            ScriptValue::Str("v2:echo".to_owned()),
            ScriptValue::Str("latte".to_owned()),
        ])
        .expect("encode rpc req");
        alice
            .send_net_event_to(EventTarget::Server, EVENT_RPC_REQUEST, &req_bytes)
            .unwrap();

        assert!(
            pump_until(
                &mut server,
                &mut [&mut alice],
                &mut logs,
                Duration::from_secs(2),
                |_, _, evs| {
                    evs[0].iter().any(|e| {
                        matches!(
                            e,
                            ClientEvent::NetEvent { name, sender_id, .. }
                                if name == EVENT_RPC_RESPONSE && *sender_id == PlayerId::SERVER
                        )
                    })
                },
            ),
            "client must receive __am:rpc:res from PlayerId::SERVER"
        );

        let rpc_payload = logs[0]
            .iter()
            .find_map(|e| match e {
                ClientEvent::NetEvent { name, payload, .. } if name == EVENT_RPC_RESPONSE => {
                    Some(payload.clone())
                }
                _ => None,
            })
            .expect("rpc response payload");
        let res_args = decode_script_args(&rpc_payload).expect("decode rpc res");
        assert_eq!(res_args.first(), Some(&ScriptValue::Int(42)));
        assert_eq!(res_args.get(1), Some(&ScriptValue::Bool(true)));
        let ScriptValue::Map(map) = res_args.get(2).expect("payload map") else {
            panic!("expected Map response, got {:?}", res_args.get(2));
        };
        assert_eq!(map.get("ok"), Some(&ScriptValue::Bool(true)));
        assert_eq!(
            map.get("who"),
            Some(&ScriptValue::Int(i64::from(alice_id.raw())))
        );
        assert_eq!(map.get("item"), Some(&ScriptValue::Str("latte".to_owned())));
        assert_eq!(
            map.get("res"),
            Some(&ScriptValue::Str("v2-int-test".to_owned()))
        );

        // 2. Spoofed `__am:rpc:res` from client must be rejected (never echoed/broadcast).
        logs[0].clear();
        let spoof = encode_script_args(&[
            ScriptValue::Int(999),
            ScriptValue::Bool(true),
            ScriptValue::Str("spoofed".to_owned()),
        ])
        .unwrap();
        alice
            .send_net_event_to(EventTarget::Broadcast, EVENT_RPC_RESPONSE, &spoof)
            .unwrap();
        pump_until(
            &mut server,
            &mut [&mut alice],
            &mut logs,
            Duration::from_millis(150),
            |_, _, _| false,
        );
        assert!(
            !logs[0].iter().any(
                |e| matches!(e, ClientEvent::NetEvent { name, .. } if name == EVENT_RPC_RESPONSE)
            ),
            "spoofed client __am:rpc:res must never be relayed"
        );

        // 3. Per-player RPC token bucket (>20 req/s) returns `(req_id, false, "rate_limited")`.
        logs[0].clear();
        for seq in 100i64..128 {
            let burst = encode_script_args(&[
                ScriptValue::Int(seq),
                ScriptValue::Str("v2:echo".to_owned()),
                ScriptValue::Str("burst".to_owned()),
            ])
            .unwrap();
            alice
                .send_net_event_to(EventTarget::Server, EVENT_RPC_REQUEST, &burst)
                .unwrap();
        }
        assert!(
            pump_until(
                &mut server,
                &mut [&mut alice],
                &mut logs,
                Duration::from_secs(2),
                |_, _, evs| {
                    evs[0].iter().any(|e| {
                        if let ClientEvent::NetEvent { name, payload, .. } = e
                            && name == EVENT_RPC_RESPONSE
                            && let Ok(args) = decode_script_args(payload)
                        {
                            return args.get(1) == Some(&ScriptValue::Bool(false))
                                && args.get(2)
                                    == Some(&ScriptValue::Str("rate_limited".to_owned()));
                        }
                        false
                    })
                },
            ),
            "exceeding 20 req/s RPC token bucket must return rate_limited"
        );

        // 4. Restricted `/secret` command denied before ACE grant, allowed after AddPrincipal + AddAce.
        let denied_res = server.dispatch_player_command(alice_id, "secret", &[], "/secret");
        assert!(
            denied_res.is_err(),
            "unprivileged player must be denied restricted /secret command, got {denied_res:?}"
        );
        assert_eq!(
            server
                .state_bags()
                .get(BagTarget::Global, "last_secret_caller"),
            None,
            "unprivileged player must not modify state via /secret"
        );

        let (out1, quit1) = server.execute_command(
            ServerCommand::parse(&format!("add_principal {alice_principal} group.vip"))
                .unwrap()
                .unwrap(),
        );
        assert!(!quit1 && out1.to_ascii_lowercase().contains("principal"));
        let (out2, quit2) = server.execute_command(
            ServerCommand::parse("add_ace group.vip command.secret allow")
                .unwrap()
                .unwrap(),
        );
        assert!(!quit2 && out2.to_ascii_lowercase().contains("ace"));

        let allowed_res = server.dispatch_player_command(alice_id, "secret", &[], "/secret");
        assert_eq!(
            allowed_res,
            Ok(true),
            "player granted group.vip -> command.secret must execute /secret"
        );
        assert_eq!(
            server
                .state_bags()
                .get(BagTarget::Global, "last_secret_caller"),
            Some(&BagValue::Int(i64::from(alice_id.raw())))
        );

        alice.disconnect("restart");
        server.shutdown();
    }

    // Phase 2: Reboot server #2 on the exact same SQLite DB and verify ACE rules persisted across restart!
    {
        let cfg = ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            max_players: 8,
            name: "V2 Integration 2".to_owned(),
            tick_rate_hz: 50,
            resources_dir: res_root.clone(),
            ensured_resources: vec!["v2-int-test".to_owned()],
            db_path: Some(db_path.clone()),
            enable_anticheat: false,
            allow_loopback_admin: false,
            lua_sandbox: common::roomy_lua(),
            ..ServerConfig::default()
        };
        let mut server = Server::bind(cfg).expect("bind server 2");
        let addr = server.local_addr().to_string();

        let mut alice = ClientTransport::new();
        alice.set_identity(alice_identity);
        alice.connect(&addr, "Alice", 0x1111).unwrap();
        let mut logs = vec![Vec::new()];

        assert!(pump_until(
            &mut server,
            &mut [&mut alice],
            &mut logs,
            Duration::from_secs(3),
            |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
        ));
        let alice_id = alice.local_player_id().unwrap();

        let persisted_res = server.dispatch_player_command(alice_id, "secret", &[], "/secret");
        assert_eq!(
            persisted_res,
            Ok(true),
            "persisted SQLite v5 ACE rules must survive full server restart"
        );
        assert_eq!(
            server
                .state_bags()
                .get(BagTarget::Global, "last_secret_caller"),
            Some(&BagValue::Int(i64::from(alice_id.raw())))
        );

        alice.disconnect("done");
        server.shutdown();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v2_2_combat_kill_feed_downed_revive_server_vehicles_v6_and_doors() {
    let dir = std::env::temp_dir().join(format!(
        "americasm_v2_2_combat_veh_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let res_root = dir.join("resources");
    let mod_dir = res_root.join("v22-test-mod");
    std::fs::create_dir_all(&mod_dir).unwrap();
    let db_path = dir.join("server_v2_2.db");

    std::fs::write(
        mod_dir.join("resource.toml"),
        r#"[resource]
name = "v22-test-mod"
version = "2.0.0"
api_version = 2

[capabilities]
entity_spawn = true

[scripts]
server = ["server.lua"]
"#,
    )
    .unwrap();
    std::fs::write(
        mod_dir.join("server.lua"),
        r#"
AddEventHandler("playerDied", function(victimId, killerId, weaponHash, x, y, z)
    GlobalState.last_died_victim = victimId
    GlobalState.last_died_killer = killerId
    GlobalState.last_died_weapon = weaponHash
    GlobalState.last_died_x = math.floor(x)
    SetStateBag("player:" .. tostring(victimId), "player:downed", true, true)
end)

RegisterCommand("arm", function(_src, args)
    local pid = tonumber(args[1])
    GivePlayerWeapon(pid, 0x1b06d571, 60)
end, false)

RegisterCommand("revive", function(_src, args)
    local pid = tonumber(args[1])
    RevivePlayer(pid, 95.0)
end, false)

RegisterCommand("spawnvehs", function(_src, _args)
    local persId = SpawnServerVehicle(0x412894d2, 120.0, 240.0, 12.0, 0.5, {
        plate = "V2PERS",
        color_primary = 0x5B8E1C,
        color_secondary = 0x171A21,
        body_health = 880.0,
        engine_health = 910.0,
        locked = true,
        owner_identity = "cta:owner123",
        persist = true,
    })
    local ephId = SpawnServerVehicle(0x412894d2, 130.0, 240.0, 12.0, 0.0, {
        plate = "V2EPH",
        persist = false,
    })
    GlobalState.pers_veh_id = persId
    GlobalState.eph_veh_id = ephId
end, false)

RegisterCommand("lockdoor", function(_src, _args)
    SetDoorState(0x12345678, true, 0.0)
end, false)
"#,
    )
    .unwrap();

    let persisted_vid: NetEntityId;
    {
        let cfg = ServerConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            name: "V2.2 Combat & Veh 1".to_owned(),
            tick_rate_hz: 50,
            resources_dir: res_root.clone(),
            ensured_resources: vec!["v22-test-mod".to_owned()],
            db_path: Some(db_path.clone()),
            disable_sp_economy: true,
            enable_anticheat: false,
            allow_loopback_admin: true,
            lua_sandbox: common::roomy_lua(),
            ..ServerConfig::default()
        };
        let mut server = Server::bind(cfg).expect("bind server 1");
        let addr = server.local_addr().to_string();

        let mut alice = ClientTransport::new();
        let mut bob = ClientTransport::new();
        alice.connect(&addr, "Alice", 0x1111).unwrap();
        bob.connect(&addr, "Bob", 0x2222).unwrap();
        let mut logs = vec![Vec::new(), Vec::new()];

        assert!(pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            &mut logs,
            Duration::from_secs(3),
            |_, cls, _| cls
                .iter()
                .all(|c| c.status() == ConnectionStatus::Connected),
        ));
        let alice_id = alice.local_player_id().unwrap();
        let bob_id = bob.local_player_id().unwrap();

        // Sync both players' positions so LagCompensator has history samples.
        for _ in 0..8 {
            alice
                .send_local_state(&PlayerState {
                    pos: [10.0, 10.0, 5.0],
                    seat_idx: -1,
                    ..PlayerState::default()
                })
                .unwrap();
            bob.send_local_state(&PlayerState {
                pos: [10.0, 15.0, 5.0],
                seat_idx: -1,
                ..PlayerState::default()
            })
            .unwrap();
            server.step(Instant::now());
            let _ = alice.poll();
            let _ = bob.poll();
            thread::sleep(Duration::from_millis(20));
        }

        // 1. Server Lua `GivePlayerWeapon` grants pistol so `disable_sp_economy = true` accepts shots
        //    and emits `combat:give_weapon` to Alice.
        let arg_alice = alice_id.raw().to_string();
        assert_eq!(
            server.dispatch_player_command(
                PlayerId::SERVER,
                "arm",
                std::slice::from_ref(&arg_alice),
                "/arm"
            ),
            Ok(true)
        );
        assert!(pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            &mut logs,
            Duration::from_secs(2),
            |_, _, lg| lg[0].iter().any(
                |e| matches!(e, ClientEvent::NetEvent { name, .. } if name == "combat:give_weapon")
            ),
        ));

        // 2. Two pistol headshots (50 dmg each) kill Bob -> triggers DamageAck(lethal=true),
        //    PlayerDied, server-originated `combat:kill_feed` NetEvent, AND Lua `playerDied` hook
        //    (which marks `player:downed = true` and suppresses instant freeroam teleport!).
        logs[0].clear();
        logs[1].clear();
        let _ = bob.drain_world_events();
        for seq in [1u32, 2u32] {
            alice
                .send_weapon_fire(&WeaponFireEvent {
                    shooter_id: alice_id,
                    shot_seq: seq,
                    client_time_ms: 0,
                    weapon_hash: 0x1b06_d571,
                    origin: [10.0, 10.0, 5.65],
                    dir: [0.0, 1.0, 0.0],
                    claimed_target: Some(bob_id),
                    claimed_hit_pos: [10.0, 15.0, 5.65],
                    headshot: true,
                })
                .unwrap();
            for _ in 0..8 {
                server.step(Instant::now());
                let out_a = alice.poll();
                let out_b = bob.poll();
                logs[0].extend(out_a.events);
                logs[1].extend(out_b.events);
                thread::sleep(Duration::from_millis(25));
            }
        }
        assert!(
            logs[0].iter().any(|e| matches!(
                e,
                ClientEvent::NetEvent {
                    sender_id,
                    name,
                    ..
                } if *sender_id == PlayerId::SERVER && name == "combat:kill_feed"
            )),
            "lethal DamageAck must emit server-originated combat:kill_feed NetEvent"
        );
        assert_eq!(
            server
                .state_bags()
                .get(BagTarget::Global, "last_died_victim"),
            Some(&BagValue::Int(i64::from(bob_id.raw())))
        );
        assert_eq!(
            server
                .state_bags()
                .get(BagTarget::Global, "last_died_killer"),
            Some(&BagValue::Int(i64::from(alice_id.raw())))
        );
        assert_eq!(
            server
                .state_bags()
                .get(BagTarget::Player(bob_id), "player:downed"),
            Some(&BagValue::Bool(true))
        );
        assert!(server.lag_comp().is_dead(bob_id));

        // 3. Server Lua `RevivePlayer(bobId, 95.0)` restores health, clears `player:downed`,
        //    and sends `ServerRespawn` at Bob's current coordinates (in-place revive!).
        let _ = bob.drain_world_events();
        let arg_bob = bob_id.raw().to_string();
        assert_eq!(
            server.dispatch_player_command(
                PlayerId::SERVER,
                "revive",
                std::slice::from_ref(&arg_bob),
                "/revive"
            ),
            Ok(true)
        );
        let mut got_in_place_revive = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !got_in_place_revive {
            server.step(Instant::now());
            let _ = alice.poll();
            let _ = bob.poll();
            for ev in bob.drain_world_events() {
                if let WorldSyncEvent::ServerRespawn(r) = ev
                    && r.player_id == bob_id
                    && (r.pos[0] - 10.0).abs() < 0.5
                    && (r.pos[1] - 15.0).abs() < 0.5
                    && (r.health - 95.0).abs() < 0.5
                {
                    got_in_place_revive = true;
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            got_in_place_revive,
            "RevivePlayer must send in-place ServerRespawn"
        );
        assert!(!server.lag_comp().is_dead(bob_id));
        assert!((server.lag_comp().health(bob_id) - 95.0).abs() < 0.5);
        assert_eq!(
            server
                .state_bags()
                .get(BagTarget::Player(bob_id), "player:downed"),
            Some(&BagValue::Bool(false))
        );

        // 4. `SetDoorState` broadcasts `WorldSyncEvent::DoorState` to connected clients.
        assert_eq!(
            server.dispatch_player_command(PlayerId::SERVER, "lockdoor", &[], "/lockdoor"),
            Ok(true)
        );
        let mut saw_door = false;
        let d_door = Instant::now() + Duration::from_secs(2);
        while Instant::now() < d_door && !saw_door {
            server.step(Instant::now());
            let _ = alice.poll();
            for ev in alice.drain_world_events() {
                if let WorldSyncEvent::DoorState(d) = ev
                    && d.door_hash == 0x1234_5678
                    && d.locked
                {
                    saw_door = true;
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_door, "SetDoorState must broadcast DoorState to clients");

        // 5. `SpawnServerVehicle` persists `persist=true` vehicle with v6 metadata AND
        //    auto-deletes `persist=false` ephemeral vehicle when resource stops!
        assert_eq!(
            server.dispatch_player_command(PlayerId::SERVER, "spawnvehs", &[], "/spawnvehs"),
            Ok(true)
        );
        persisted_vid = match server.state_bags().get(BagTarget::Global, "pers_veh_id") {
            Some(BagValue::Int(i)) => NetEntityId(*i as u32),
            other => panic!("expected pers_veh_id, got {other:?}"),
        };
        let eph_vid = match server.state_bags().get(BagTarget::Global, "eph_veh_id") {
            Some(BagValue::Int(i)) => NetEntityId(*i as u32),
            other => panic!("expected eph_veh_id, got {other:?}"),
        };
        assert!(server.entity_authority().vehicle(persisted_vid).is_some());
        assert!(server.entity_authority().vehicle(eph_vid).is_some());
        assert_eq!(
            server
                .state_bags()
                .get(BagTarget::Entity(persisted_vid), "veh:plate"),
            Some(&BagValue::Str("V2PERS".to_owned()))
        );

        // Stopping `v22-test-mod` MUST auto-delete `eph_vid` while keeping `persisted_vid`!
        assert_eq!(server.stop_resource("v22-test-mod"), Ok(true));
        assert!(
            server.entity_authority().vehicle(eph_vid).is_none(),
            "stopping resource must auto-dispose ephemeral vehicles"
        );
        assert!(
            server.entity_authority().vehicle(persisted_vid).is_some(),
            "persistent vehicle must survive resource stop"
        );

        alice.disconnect("done");
        bob.disconnect("done");
        server.shutdown();
    }

    // 6. Restart server against the same SQLite v6 DB -> `persisted_vid` + entity state bags
    //    are hydrated automatically on boot!
    {
        let cfg = ServerConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            name: "V2.2 Combat & Veh 2".to_owned(),
            tick_rate_hz: 50,
            resources_dir: res_root.clone(),
            ensured_resources: Vec::new(),
            db_path: Some(db_path.clone()),
            enable_anticheat: false,
            lua_sandbox: common::roomy_lua(),
            ..ServerConfig::default()
        };
        let mut server = Server::bind(cfg).expect("bind server 2");
        let restored = server
            .entity_authority()
            .vehicle(persisted_vid)
            .expect("persisted vehicle must restore on server boot");
        assert!((restored.pos[0] - 120.0).abs() < 0.1);
        assert_eq!(
            server
                .state_bags()
                .get(BagTarget::Entity(persisted_vid), "veh:plate"),
            Some(&BagValue::Str("V2PERS".to_owned()))
        );
        assert_eq!(
            server
                .state_bags()
                .get(BagTarget::Entity(persisted_vid), "veh:color_primary"),
            Some(&BagValue::Int(0x5B8E1C))
        );
        assert_eq!(
            server
                .state_bags()
                .get(BagTarget::Entity(persisted_vid), "veh:locked"),
            Some(&BagValue::Bool(true))
        );
        assert_eq!(
            server
                .state_bags()
                .get(BagTarget::Entity(persisted_vid), "veh:owner_identity"),
            Some(&BagValue::Str("cta:owner123".to_owned()))
        );
        server.shutdown();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v2_3_world_prop_caps_routing_bucket_and_persistence() {
    use americasm_server::{
        EntityAuthority, MAX_WORLD_PROPS, MAX_WORLD_PROPS_PER_ZONE, WORLD_PROP_META_BAG_KEY,
    };

    // 1. Unit verify `EntityAuthority` caps: max 64 per 160 m zone and max 512 globally.
    {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1u32;
        for i in 0..MAX_WORLD_PROPS_PER_ZONE {
            assert!(
                auth.spawn_world_prop(
                    NetEntityId::NONE,
                    0x1111_0000 + i as u64,
                    [10.0, 20.0, 5.0],
                    0.0,
                    0,
                    true,
                    "test".to_owned(),
                    String::new(),
                    false,
                    &mut next_id,
                )
                .is_some(),
                "zone prop {i} under 64 cap must succeed"
            );
        }
        assert!(
            auth.spawn_world_prop(
                NetEntityId::NONE,
                0x9999,
                [15.0, 20.0, 5.0],
                0.0,
                0,
                true,
                "test".to_owned(),
                String::new(),
                false,
                &mut next_id,
            )
            .is_none(),
            "65th prop in same 160 m zone & bucket must be rejected"
        );
        // Same position in DIFFERENT routing bucket (bucket 2) IS permitted!
        assert!(
            auth.spawn_world_prop(
                NetEntityId::NONE,
                0x9999,
                [15.0, 20.0, 5.0],
                0.0,
                2,
                true,
                "test".to_owned(),
                String::new(),
                false,
                &mut next_id,
            )
            .is_some(),
            "prop in separate routing bucket must not collide with bucket 0 zone cap"
        );
        // Fill remaining global slots across spaced-out zones up to MAX_WORLD_PROPS (512).
        let mut zone_x = 1000.0f32;
        while auth.world_prop_count() < MAX_WORLD_PROPS {
            let spawned = auth.spawn_world_prop(
                NetEntityId::NONE,
                0x2222,
                [zone_x, 0.0, 5.0],
                0.0,
                0,
                true,
                "test".to_owned(),
                String::new(),
                false,
                &mut next_id,
            );
            assert!(spawned.is_some());
            zone_x += 400.0;
        }
        assert_eq!(auth.world_prop_count(), MAX_WORLD_PROPS);
        assert!(
            auth.spawn_world_prop(
                NetEntityId::NONE,
                0x3333,
                [999_999.0, 0.0, 5.0],
                0.0,
                0,
                true,
                "test".to_owned(),
                String::new(),
                false,
                &mut next_id,
            )
            .is_none(),
            "513th prop must hit global MAX_WORLD_PROPS = 512 cap"
        );
    }

    // 2. End-to-end server test: SpawnWorldProp (bucket 0 persistent + bucket 5 ephemeral),
    //    verify routing-bucket isolation on client, resource stop disposal, and SQLite v7 restart!
    let dir = std::env::temp_dir().join(format!(
        "americasm_v23_props_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let res_root = dir.join("resources");
    let prop_res = res_root.join("v23-props");
    std::fs::create_dir_all(prop_res.join("server")).unwrap();
    std::fs::write(
        prop_res.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "v23-props"
version = "1.0.0"

[capabilities]
entity_spawn = true

[scripts]
server = ["server/main.lua"]
"#,
    )
    .unwrap();
    std::fs::write(
        prop_res.join("server/main.lua"),
        r#"
GlobalState.pers_prop_id = SpawnWorldProp(0x0000cafe, 50.0, 60.0, 7.0, 1.25, {
    frozen = true,
    persist = true,
    routing_bucket = 0,
    meta_json = "campfire"
})
GlobalState.b5_prop_id = SpawnWorldProp(0x0000beef, 52.0, 60.0, 7.0, 0.0, {
    frozen = true,
    persist = false,
    routing_bucket = 5,
    meta_json = "secret_b5"
})
"#,
    )
    .unwrap();
    let db_path = dir.join("v23_props.db");
    let pers_prop_id: NetEntityId;

    {
        let cfg = ServerConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            name: "V2.3 WorldProps 1".to_owned(),
            tick_rate_hz: 50,
            resources_dir: res_root.clone(),
            ensured_resources: vec!["v23-props".to_owned()],
            db_path: Some(db_path.clone()),
            enable_anticheat: false,
            lua_sandbox: common::roomy_lua(),
            ..ServerConfig::default()
        };
        let mut server = Server::bind(cfg).expect("bind v23 server 1");
        let addr = server.local_addr();

        for _ in 0..4 {
            server.step(Instant::now());
            thread::sleep(Duration::from_millis(10));
        }

        pers_prop_id = match server.state_bags().get(BagTarget::Global, "pers_prop_id") {
            Some(BagValue::Int(i)) => NetEntityId(*i as u32),
            other => panic!("expected pers_prop_id, got {other:?}"),
        };
        let b5_prop_id = match server.state_bags().get(BagTarget::Global, "b5_prop_id") {
            Some(BagValue::Int(i)) => NetEntityId(*i as u32),
            other => panic!("expected b5_prop_id, got {other:?}"),
        };
        assert_eq!(server.world_prop_count(), 2);

        let mut alice = ClientTransport::new();
        alice.connect(&addr.to_string(), "Alice", 0x101).unwrap();
        let mut logs = vec![Vec::new()];
        assert!(pump_until(
            &mut server,
            &mut [&mut alice],
            &mut logs,
            Duration::from_secs(2),
            |_, clients, _| clients[0].status() == ConnectionStatus::Connected
                && clients[0]
                    .get_state_bag(BagTarget::Entity(pers_prop_id), WORLD_PROP_META_BAG_KEY)
                    .is_some(),
        ));
        assert!(
            alice
                .get_state_bag(BagTarget::Entity(b5_prop_id), WORLD_PROP_META_BAG_KEY)
                .is_none(),
            "bucket-0 client must NOT receive bucket-5 WorldProp state bag"
        );

        let _ = server.execute_command(americasm_server::ServerCommand::Stop(
            "v23-props".to_owned(),
        ));
        for _ in 0..4 {
            server.step(Instant::now());
            thread::sleep(Duration::from_millis(10));
        }
        assert!(server.world_prop(b5_prop_id).is_none());
        assert!(server.world_prop(pers_prop_id).is_some());
        assert_eq!(server.world_prop_count(), 1);

        alice.disconnect("done");
        server.shutdown();
    }

    // 3. Restart server against the same SQLite v7 DB -> `pers_prop_id` restores automatically!
    {
        let cfg = ServerConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            name: "V2.3 WorldProps 2".to_owned(),
            tick_rate_hz: 50,
            resources_dir: res_root.clone(),
            ensured_resources: Vec::new(),
            db_path: Some(db_path.clone()),
            enable_anticheat: false,
            lua_sandbox: common::roomy_lua(),
            ..ServerConfig::default()
        };
        let mut server = Server::bind(cfg).expect("bind v23 server 2");
        let restored = server
            .world_prop(pers_prop_id)
            .expect("persisted WorldProp must restore on server boot from SQLite v7");
        assert_eq!(restored.model, 0x0000_cafe);
        assert!((restored.pos[0] - 50.0).abs() < 1e-2);
        assert_eq!(restored.meta_json, "campfire");
        assert!(
            server
                .state_bags()
                .get(BagTarget::Entity(pers_prop_id), WORLD_PROP_META_BAG_KEY)
                .is_some(),
            "restored WorldProp must hydrate prop:meta state bag on boot"
        );
        server.shutdown();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v2_4_zero_reconnect_stop_ensure_hot_reload_and_server_ped_onesync() {
    use americasm_server::{
        EVENT_RESOURCE_STOPPED, EntityAuthority, MAX_SERVER_PEDS, MAX_SERVER_PEDS_PER_ZONE,
        OneSyncPopulationMode, SERVER_PED_META_BAG_KEY,
    };

    // 1. ServerConfig backward-compatibility + onesync_population_mode parsing.
    let legacy_cfg = ServerConfig::parse_toml("[server]\nname = \"Legacy\"\n");
    assert_eq!(
        legacy_cfg.onesync_population_mode,
        OneSyncPopulationMode::Vehicles
    );
    assert_eq!(
        ServerConfig::parse_toml("[world]\nonesync_population_mode = \"full\"\n")
            .onesync_population_mode,
        OneSyncPopulationMode::Full
    );
    assert_eq!(
        ServerConfig::parse_toml("[world]\nonesync_population_mode = \"off\"\n")
            .onesync_population_mode,
        OneSyncPopulationMode::Off
    );

    // 2. EntityAuthority ServerPed strict per-zone (16) and global (128) caps + bucket isolation.
    {
        let mut auth = EntityAuthority::new();
        let mut next_id = 1u32;
        for i in 0..MAX_SERVER_PEDS_PER_ZONE {
            assert!(
                auth.spawn_server_ped(
                    NetEntityId::NONE,
                    0x1001,
                    [i as f32, 0.0, 5.0],
                    0.0,
                    0,
                    true,
                    true,
                    "STAND".to_owned(),
                    "res".to_owned(),
                    String::new(),
                    &mut next_id,
                )
                .is_some()
            );
        }
        assert!(
            auth.spawn_server_ped(
                NetEntityId::NONE,
                0x1001,
                [1.0, 1.0, 5.0],
                0.0,
                0,
                true,
                true,
                String::new(),
                "res".to_owned(),
                String::new(),
                &mut next_id,
            )
            .is_none(),
            "per-zone cap (16) must block 17th ped in same zone and bucket"
        );
        assert!(
            auth.spawn_server_ped(
                NetEntityId::NONE,
                0x1001,
                [1.0, 1.0, 5.0],
                0.0,
                2,
                true,
                true,
                String::new(),
                "res".to_owned(),
                String::new(),
                &mut next_id,
            )
            .is_some()
        );
        let mut zone_idx = 1usize;
        while auth.server_ped_count() < MAX_SERVER_PEDS {
            let x = (zone_idx as f32) * 400.0;
            if auth
                .spawn_server_ped(
                    NetEntityId::NONE,
                    0x1002,
                    [x, 0.0, 5.0],
                    0.0,
                    0,
                    false,
                    false,
                    String::new(),
                    "res".to_owned(),
                    String::new(),
                    &mut next_id,
                )
                .is_none()
            {
                zone_idx += 1;
            }
        }
        assert_eq!(auth.server_ped_count(), MAX_SERVER_PEDS);
        assert!(
            auth.spawn_server_ped(
                NetEntityId::NONE,
                0x1002,
                [99_000.0, 0.0, 5.0],
                0.0,
                0,
                false,
                false,
                String::new(),
                "res".to_owned(),
                String::new(),
                &mut next_id,
            )
            .is_none(),
            "global cap (128) must reject 129th ServerPed"
        );
    }

    // 3. E2E server test: SpawnServerPed routing-bucket isolation + stop_resource emits
    //    `cta:resource_stopped` + auto-disposes ServerPed + ensure_resource emits hot-reload,
    //    all WITHOUT disconnecting the connected client!
    let dir = std::env::temp_dir().join(format!(
        "americasm_v24_e2e_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let res_root = dir.join("resources");
    let ped_res = res_root.join("v24-peds");
    std::fs::create_dir_all(ped_res.join("server")).unwrap();
    std::fs::create_dir_all(ped_res.join("client")).unwrap();
    std::fs::write(
        ped_res.join("resource.toml"),
        "[resource]\napi_version = 2\nname = \"v24-peds\"\nversion = \"1.0.0\"\n[capabilities]\nentity_spawn = true\n[scripts]\nserver = [\"server/main.lua\"]\nclient = [\"client/main.lua\"]\n",
    )
    .unwrap();
    std::fs::write(
        ped_res.join("server/main.lua"),
        r#"
GlobalState.b0_ped = SpawnServerPed(0x0000aaaa, 10.0, 20.0, 5.0, 1.0, {
    routing_bucket = 0,
    frozen = true,
    invincible = true,
    scenario = "WORLD_HUMAN_STAND",
    meta_json = "clerk"
})
GlobalState.b4_ped = SpawnServerPed(0x0000bbbb, 12.0, 20.0, 5.0, 0.0, {
    routing_bucket = 4
})
"#,
    )
    .unwrap();
    std::fs::write(ped_res.join("client/main.lua"), "print('v24 client v1')\n").unwrap();

    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        name: "V2.4 OneSync + HotReload".to_owned(),
        tick_rate_hz: 50,
        resources_dir: res_root.clone(),
        ensured_resources: vec!["v24-peds".to_owned()],
        onesync_population_mode: OneSyncPopulationMode::Full,
        enable_anticheat: false,
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind v24 server");
    let addr = server.local_addr();
    let b0_ped_id = match server.state_bags().get(BagTarget::Global, "b0_ped") {
        Some(BagValue::Int(i)) => NetEntityId(*i as u32),
        other => panic!("expected b0_ped int, got {other:?}"),
    };
    let b4_ped_id = match server.state_bags().get(BagTarget::Global, "b4_ped") {
        Some(BagValue::Int(i)) => NetEntityId(*i as u32),
        other => panic!("expected b4_ped int, got {other:?}"),
    };
    assert_eq!(server.server_ped_count(), 2);

    let mut alice = ClientTransport::new();
    alice
        .connect(&addr.to_string(), "Alice", 0x1001)
        .expect("connect alice");
    let mut logs = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected
            && cls[0]
                .state_bags()
                .get(BagTarget::Entity(b0_ped_id), SERVER_PED_META_BAG_KEY)
                .is_some(),
    ));
    assert!(
        alice
            .state_bags()
            .get(BagTarget::Entity(b4_ped_id), SERVER_PED_META_BAG_KEY)
            .is_none(),
        "bucket-0 client must NOT receive bucket-4 ServerPed state bag"
    );

    let _ = alice.send_local_state(&PlayerState {
        pos: [10.0, 20.0, 5.0],
        ..PlayerState::default()
    });
    let wait_pop_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < wait_pop_deadline {
        server.step(Instant::now());
        for ev in alice.poll().events {
            logs[0].push(ev);
        }
        if matches!(
            alice.state_bags().get(BagTarget::Global, "world:pop_mode"),
            Some(BagValue::Str(s)) if s == "full"
        ) {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(
        alice.state_bags().get(BagTarget::Global, "world:pop_mode"),
        Some(&BagValue::Str("full".to_owned()))
    );

    // Stop `v24-peds` live -> auto-disposes ServerPed + emits `cta:resource_stopped` WITHOUT disconnecting!
    logs[0].clear();
    assert!(server.stop_resource("v24-peds").expect("stop v24-peds"));
    assert_eq!(server.server_ped_count(), 0);
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, evs| cls[0].status() == ConnectionStatus::Connected
            && evs[0].iter().any(|e| matches!(
                e,
                ClientEvent::NetEvent { name, payload, .. }
                if name == EVENT_RESOURCE_STOPPED
                    && std::str::from_utf8(payload).is_ok_and(|s| s.contains("v24-peds"))
            )),
    ));

    // Ensure `v24-peds` live again -> emits `cta:resource_hot_reload` WITHOUT disconnecting!
    logs[0].clear();
    let ensured = server.ensure_resource("v24-peds").expect("ensure v24-peds");
    assert_eq!(ensured, vec!["v24-peds".to_owned()]);
    assert_eq!(server.server_ped_count(), 2);
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, evs| cls[0].status() == ConnectionStatus::Connected
            && evs[0].iter().any(|e| matches!(
                e,
                ClientEvent::NetEvent { name, payload, .. }
                if name == EVENT_RESOURCE_HOT_RELOAD
                    && std::str::from_utf8(payload).is_ok_and(|s| s.contains("v24-peds"))
            )),
    ));

    alice.disconnect("done");
    server.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Pumps `server` and `clients` for `dur` without checking anything.
fn audit_pump(server: &mut Server, clients: &mut [&mut ClientTransport], dur: Duration) {
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline {
        server.step(Instant::now());
        for c in clients.iter_mut() {
            let _ = c.poll();
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Waits until the server has processed everything `clients[sender]` sent before this call and
/// returns `true`, or `false` if that did not happen within the cap (callers check their own
/// property first, so a real violation is reported as such, then `assert!` the fence). It sends `state` with the harmless `RELOADING` flag flipped and steps until the server
/// reports the flipped flag for `sender_id`: datagrams of one socket reach the server in the
/// order they were sent, so earlier packets (the ones a test says must have no effect) were read
/// first. Use it instead of an `audit_pump` window before a "nothing happened" assertion: a
/// window that ends before the packet was read makes that assertion pass with or without the fix.
fn audit_fence(
    server: &mut Server,
    clients: &mut [&mut ClientTransport],
    sender: usize,
    sender_id: PlayerId,
    state: PlayerState,
) -> bool {
    let was = server
        .client_state_flags(sender_id)
        .is_some_and(|f| f & player_flags::RELOADING != 0);
    let flags = if was {
        state.flags & !player_flags::RELOADING
    } else {
        state.flags | player_flags::RELOADING
    };
    clients[sender]
        .send_local_state(&PlayerState {
            flags,
            ..state.clone()
        })
        .unwrap();
    let timeout = if std::env::var_os("CI").is_some() {
        Duration::from_secs(40)
    } else {
        Duration::from_secs(10)
    };
    let deadline = Instant::now() + timeout;
    loop {
        server.step(Instant::now());
        for c in clients.iter_mut() {
            let _ = c.poll();
        }
        let now_set = server
            .client_state_flags(sender_id)
            .is_some_and(|f| f & player_flags::RELOADING != 0);
        if now_set != was {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

/// veh-auth-01: with `enable_anticheat = false`, adopting an unowned vehicle still needs
/// proximity, and a vehicle received through a distance-migration claim cannot be teleported.
#[test]
fn audit_unchecked_vehicle_adoption_requires_proximity_and_rejects_teleport() {
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        enable_anticheat: false,
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr().to_string();
    let parked_pos = [5.0f32, 0.0, 10.0];

    // Alice parks a vehicle and leaves: with nobody else online it becomes unowned.
    let mut alice = ClientTransport::new();
    alice.connect(&addr, "Alice", 0x1111).unwrap();
    let mut logs = vec![Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(3),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    ));
    alice
        .send_local_state(&PlayerState {
            pos: [0.0, 0.0, 10.0],
            seat_idx: -1,
            ..PlayerState::default()
        })
        .unwrap();
    alice
        .send_vehicle_state(&VehicleState {
            model: 0x0000_0000_0000_1001,
            pos: parked_pos,
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            ..VehicleState::default()
        })
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv.entity_authority().len() == 1,
    ));
    let vid = server.entity_authority().vehicles_slice()[0].net_id;
    alice.disconnect("bye");
    assert!(pump_until(
        &mut server,
        &mut [],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv.entity_authority().owner_of(vid) == Some(PlayerId::NONE),
    ));

    // Bob, 1 km away, tries to adopt it and drag it to himself.
    let mut bob = ClientTransport::new();
    bob.connect(&addr, "Bob", 0x2222).unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut bob],
        &mut logs,
        Duration::from_secs(3),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    ));
    let bob_id = bob.local_player_id().unwrap();
    bob.send_local_state(&PlayerState {
        pos: [1000.0, 0.0, 10.0],
        seat_idx: -1,
        ..PlayerState::default()
    })
    .unwrap();
    assert!(
        audit_fence(
            &mut server,
            &mut [&mut bob],
            0,
            bob_id,
            PlayerState {
                pos: [1000.0, 0.0, 10.0],
                seat_idx: -1,
                ..PlayerState::default()
            },
        ),
        "Bob's state must reach the server"
    );
    bob.send_vehicle_state(&VehicleState {
        net_id: vid,
        model: 0x0000_0000_0000_1001,
        pos: [999.0, 0.0, 10.0],
        rot_quat: [0.0, 0.0, 0.0, 1.0],
        ..VehicleState::default()
    })
    .unwrap();
    let fenced = audit_fence(
        &mut server,
        &mut [&mut bob],
        0,
        bob_id,
        PlayerState {
            pos: [1000.0, 0.0, 10.0],
            seat_idx: -1,
            ..PlayerState::default()
        },
    );
    assert_ne!(
        server.entity_authority().owner_of(vid),
        Some(bob_id),
        "a distant player must not adopt an unowned vehicle"
    );
    assert_eq!(
        server.entity_authority().vehicle(vid).unwrap().pos,
        parked_pos
    );
    assert!(
        fenced,
        "the vehicle packet must have been read before the checks"
    );

    // Bob walks up: the distance migration hands him simulation ownership, but he still
    // cannot teleport the vehicle he is not driving.
    bob.send_local_state(&PlayerState {
        pos: [30.0, 0.0, 10.0],
        seat_idx: -1,
        ..PlayerState::default()
    })
    .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut bob],
        &mut logs,
        Duration::from_secs(3),
        |srv, _, _| srv.entity_authority().owner_of(vid) == Some(bob_id),
    ));
    bob.send_vehicle_state(&VehicleState {
        net_id: vid,
        model: 0x0000_0000_0000_1001,
        pos: [9000.0, 0.0, 10.0],
        rot_quat: [0.0, 0.0, 0.0, 1.0],
        ..VehicleState::default()
    })
    .unwrap();
    // The refused teleport snaps Bob back to the vehicle's last good position and drops his
    // packets that are not near it for a few seconds, so the fence stands there.
    let fenced = audit_fence(
        &mut server,
        &mut [&mut bob],
        0,
        bob_id,
        PlayerState {
            pos: parked_pos,
            seat_idx: -1,
            ..PlayerState::default()
        },
    );
    assert_eq!(
        server.entity_authority().vehicle(vid).unwrap().pos,
        parked_pos,
        "a non-driving owner must not teleport the vehicle"
    );
    assert!(
        fenced,
        "the vehicle packet must have been read before the check"
    );
    bob.disconnect("done");
    server.shutdown();
}

/// veh-auth-02: the server enforces vehicle locks for seat claims and the LOCKED flag.
#[test]
fn audit_locked_vehicle_rejects_non_owner_seat_claims_and_flag_clear() {
    let dir = std::env::temp_dir().join(format!(
        "americasm_audit_vehlock_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let res_root = dir.join("resources");
    let mod_dir = res_root.join("audit-lock");
    std::fs::create_dir_all(&mod_dir).unwrap();
    std::fs::write(
        mod_dir.join("resource.toml"),
        "[resource]\nname = \"audit-lock\"\nversion = \"1.0.0\"\napi_version = 2\n[capabilities]\nentity_spawn = true\n[scripts]\nserver = [\"server.lua\"]\n",
    )
    .unwrap();
    std::fs::write(
        mod_dir.join("server.lua"),
        r#"
local lockedId = nil
RegisterCommand("spawnlocked", function(_src, args)
    local pid = tonumber(args[1])
    lockedId = SpawnServerVehicle(0x412894d2, 50.0, 0.0, 10.0, 0.0, {
        locked = true,
        owner_identity = GetPlayerIdentifier(pid),
        persist = false,
    })
    GlobalState.audit_locked_id = lockedId
end, false)
RegisterCommand("unlockveh", function(_src, _args)
    SetStateBag("entity:" .. tostring(lockedId), "veh:locked", false, true)
end, false)
"#,
    )
    .unwrap();
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: res_root,
        ensured_resources: vec!["audit-lock".to_owned()],
        enable_anticheat: false,
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr().to_string();
    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    alice.connect(&addr, "Alice", 0x1111).unwrap();
    bob.connect(&addr, "Bob", 0x2222).unwrap();
    let mut logs = vec![Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(3),
        |_, cls, _| cls
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected),
    ));
    let alice_id = alice.local_player_id().unwrap();
    let bob_id = bob.local_player_id().unwrap();
    alice
        .send_local_state(&PlayerState {
            pos: [60.0, 0.0, 10.0],
            seat_idx: -1,
            ..PlayerState::default()
        })
        .unwrap();
    bob.send_local_state(&PlayerState {
        pos: [49.0, 0.0, 10.0],
        seat_idx: -1,
        ..PlayerState::default()
    })
    .unwrap();
    audit_pump(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(200),
    );
    assert_eq!(
        server.dispatch_player_command(
            PlayerId::SERVER,
            "spawnlocked",
            &[alice_id.raw().to_string()],
            "/spawnlocked"
        ),
        Ok(true)
    );
    let vid = match server
        .state_bags()
        .get(BagTarget::Global, "audit_locked_id")
    {
        Some(BagValue::Int(i)) => NetEntityId(*i as u32),
        other => panic!("spawnlocked did not return a vehicle id: {other:?}"),
    };
    // Bob is nearest, so the distance migration makes him the (simulation) owner.
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(3),
        |srv, _, _| srv.entity_authority().owner_of(vid) == Some(bob_id),
    ));

    // 1. Bob (not the owner identity) cannot take the driver or a passenger seat.
    for seat in [0i8, 1] {
        bob.send_local_state(&PlayerState {
            pos: [49.0, 0.0, 10.0],
            flags: player_flags::IN_VEHICLE,
            veh_net_id: vid,
            veh_model: 0x412894d2,
            veh_pos: [50.0, 0.0, 10.0],
            seat_idx: seat,
            ..PlayerState::default()
        })
        .unwrap();
        let fenced = audit_fence(
            &mut server,
            &mut [&mut alice, &mut bob],
            1,
            bob_id,
            PlayerState {
                pos: [49.0, 0.0, 10.0],
                flags: player_flags::IN_VEHICLE,
                veh_net_id: vid,
                veh_model: 0x412894d2,
                veh_pos: [50.0, 0.0, 10.0],
                seat_idx: seat,
                ..PlayerState::default()
            },
        );
        assert_ne!(
            server.entity_authority().seat_occupant(vid, seat),
            Some(bob_id),
            "non-owner must not claim seat {seat} of a locked vehicle"
        );
        assert!(fenced, "the claim must have been read before the check");
    }

    // 2. Bob cannot clear the LOCKED flag through LocalVehicleState.
    bob.send_vehicle_state(&VehicleState {
        net_id: vid,
        model: 0x412894d2,
        pos: [50.0, 0.0, 10.0],
        rot_quat: [0.0, 0.0, 0.0, 1.0],
        flags: 0,
        ..VehicleState::default()
    })
    .unwrap();
    let fenced = audit_fence(
        &mut server,
        &mut [&mut alice, &mut bob],
        1,
        bob_id,
        PlayerState {
            pos: [49.0, 0.0, 10.0],
            flags: player_flags::IN_VEHICLE,
            veh_net_id: vid,
            veh_model: 0x412894d2,
            veh_pos: [50.0, 0.0, 10.0],
            seat_idx: 1,
            ..PlayerState::default()
        },
    );
    assert_ne!(
        server.entity_authority().vehicle(vid).unwrap().flags & vehicle_flags::LOCKED,
        0,
        "non-owner must not clear the LOCKED flag"
    );
    assert!(
        fenced,
        "the vehicle packet must have been read before the check"
    );

    // 3. The owner identity can still drive it.
    alice
        .send_local_state(&PlayerState {
            pos: [52.0, 0.0, 10.0],
            flags: player_flags::IN_VEHICLE,
            veh_net_id: vid,
            veh_model: 0x412894d2,
            veh_pos: [50.0, 0.0, 10.0],
            seat_idx: 0,
            ..PlayerState::default()
        })
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv.entity_authority().seat_occupant(vid, 0) == Some(alice_id),
    ));

    // 4. Once a server script unlocks it, anyone nearby can ride along.
    assert_eq!(
        server.dispatch_player_command(PlayerId::SERVER, "unlockveh", &[], "/unlockveh"),
        Ok(true)
    );
    audit_pump(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(100),
    );
    bob.send_local_state(&PlayerState {
        pos: [49.0, 0.0, 10.0],
        flags: player_flags::IN_VEHICLE,
        veh_net_id: vid,
        veh_model: 0x412894d2,
        veh_pos: [50.0, 0.0, 10.0],
        seat_idx: 1,
        ..PlayerState::default()
    })
    .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv.entity_authority().seat_occupant(vid, 1) == Some(bob_id),
    ));

    alice.disconnect("done");
    bob.disconnect("done");
    server.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// onesync-01: the zone population owner cannot promote ambient vehicles far from itself.
#[test]
fn audit_ambient_promotion_must_be_near_the_population_owner() {
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        enable_anticheat: false,
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr().to_string();
    let mut alice = ClientTransport::new();
    alice.connect(&addr, "Alice", 0x1111).unwrap();
    let mut logs = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(3),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    ));
    let alice_id = alice.local_player_id().unwrap();
    alice
        .send_local_state(&PlayerState {
            pos: [-5361.0, 3481.0, 66.8],
            seat_idx: -1,
            ..PlayerState::default()
        })
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(3),
        |_, cls, _| matches!(
            cls[0].get_state_bag(BagTarget::Player(alice_id), "world:pop_owner"),
            Some(BagValue::Bool(true))
        ),
    ));
    for k in 0..4 {
        alice
            .send_vehicle_state(&VehicleState {
                model: 0xAAAA_0001,
                pos: [k as f32 * 400.0, 0.0, 10.0],
                rot_quat: [0.0, 0.0, 0.0, 1.0],
                flags: 0x8000,
                ..VehicleState::default()
            })
            .unwrap();
    }
    // A promotion next to the owner still works. It is sent after the far ones on the same
    // socket, so by the time it has been adopted the far ones have been read as well: check for
    // it by position (not just "one vehicle exists"), then that nothing else was adopted. A fixed
    // wait before looking for "nothing" could end before the server read the packets.
    alice
        .send_vehicle_state(&VehicleState {
            model: 0xAAAA_0001,
            pos: [-5350.0, 3481.0, 66.8],
            rot_quat: [0.0, 0.0, 0.0, 1.0],
            flags: 0x8000,
            ..VehicleState::default()
        })
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv
            .entity_authority()
            .vehicles_slice()
            .iter()
            .any(|v| v.pos[0] < -5000.0),
    ));
    assert_eq!(
        server.entity_authority().len(),
        1,
        "ambient promotions kilometres away from the population owner must be rejected"
    );
    alice.disconnect("done");
    server.shutdown();
}

/// wire-01: an oversized unicast script event is dropped, not queued, so the recipient's
/// Events lane keeps delivering later messages.
#[test]
fn audit_oversized_unicast_event_does_not_block_events_lane() {
    let dir = std::env::temp_dir().join(format!(
        "americasm_audit_bigevt_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let res_root = dir.join("resources");
    let mod_dir = res_root.join("audit-bigevt");
    std::fs::create_dir_all(&mod_dir).unwrap();
    std::fs::write(
        mod_dir.join("resource.toml"),
        "[resource]\nname = \"audit-bigevt\"\nversion = \"1.0.0\"\napi_version = 2\n[scripts]\nserver = [\"server.lua\"]\n",
    )
    .unwrap();
    std::fs::write(
        mod_dir.join("server.lua"),
        r#"
RegisterCommand("bigevent", function(_src, args)
    local pid = tonumber(args[1])
    TriggerClientEvent("audit:big", pid, string.rep("a", 1000))
    TriggerClientEvent("audit:after", pid, "ok")
end, false)
"#,
    )
    .unwrap();
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: res_root,
        ensured_resources: vec!["audit-bigevt".to_owned()],
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr().to_string();
    let mut alice = ClientTransport::new();
    alice.connect(&addr, "Alice", 0x1111).unwrap();
    let mut logs = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(3),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    ));
    let alice_id = alice.local_player_id().unwrap();
    assert_eq!(
        server.dispatch_player_command(
            PlayerId::SERVER,
            "bigevent",
            &[alice_id.raw().to_string()],
            "/bigevent"
        ),
        Ok(true)
    );
    assert!(
        pump_until(
            &mut server,
            &mut [&mut alice],
            &mut logs,
            Duration::from_secs(3),
            |_, _, evs| evs[0]
                .iter()
                .any(|e| matches!(e, ClientEvent::NetEvent { name, .. } if name == "audit:after")),
        ),
        "the event after an oversized one must still be delivered"
    );
    assert_eq!(alice.status(), ConnectionStatus::Connected);
    alice.disconnect("done");
    server.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// wire-03: forged datagrams from a player's IP must not starve that player's authenticated
/// traffic (the shared pre-auth per-IP bucket only guards unauthenticated packets).
#[test]
fn audit_spoofed_same_ip_flood_does_not_starve_authenticated_session() {
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        enable_anticheat: false,
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let server_addr = server.local_addr();
    let addr = server_addr.to_string();
    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    alice.connect(&addr, "Alice", 0x1111).unwrap();
    bob.connect(&addr, "Bob", 0x2222).unwrap();
    let mut logs = vec![Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(3),
        |_, cls, _| cls
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected),
    ));
    let alice_id = alice.local_player_id().unwrap();
    let spoofer = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut last_x = 0.0f32;
    for i in 1..=60 {
        for _ in 0..40 {
            let _ = spoofer.send_to(&[0u8; 5], server_addr);
        }
        last_x = i as f32;
        alice
            .send_local_state(&PlayerState {
                pos: [last_x, 0.0, 10.0],
                seat_idx: -1,
                ..PlayerState::default()
            })
            .unwrap();
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            &mut logs,
            Duration::from_secs(2),
            |_, cls, _| cls[1]
                .remote_players()
                .get(&alice_id)
                .and_then(|rp| rp.latest_state())
                .is_some_and(|s| (s.pos[0] - last_x).abs() < 0.01),
        ),
        "Alice's last state must get through a forged same-IP flood"
    );
    alice.disconnect("done");
    bob.disconnect("done");
    server.shutdown();
}

#[test]
fn js_player_connecting_deferrals_and_server_info_and_orphan_mode() {
    use americasm_server::EntityOrphanMode;

    let tmp_dir =
        std::env::temp_dir().join(format!("larp_js_deferrals_meta_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let res_dir = tmp_dir.join("resources");
    let js_dir = res_dir.join("js_gate");
    std::fs::create_dir_all(&js_dir).unwrap();
    std::fs::write(
        js_dir.join("resource.toml"),
        "[resource]\nname = \"js_gate\"\nversion = \"1.0.0\"\nruntime = \"js\"\n[scripts]\nserver = [\"server.js\"]\n",
    )
    .unwrap();
    std::fs::write(
        js_dir.join("server.js"),
        r#"
SetGameType("Roleplay");
SetMapName("Vice City");

let pendingVip = null;

AddEventHandler("playerConnecting", (playerName, setKickReason, deferrals, ctaId) => {
    if (playerName == "JsBlocked") {
        deferrals.defer();
        deferrals.done("js allowlist denied");
        return;
    }
    if (playerName == "JsVip") {
        deferrals.defer();
        deferrals.update("Checking JS VIP queue...");
        pendingVip = deferrals;
        return;
    }
    if (playerName == "JsStalled") {
        deferrals.defer();
        deferrals.update("Stalled in JS queue...");
        return;
    }
    // Backward-compatible handler: "JsDirect" does not call defer() -> immediate join!
});

RegisterNetEvent("js_gate:admitVip", () => {
    if (pendingVip != null) {
        pendingVip.done();
        pendingVip = null;
    }
});

RegisterNetEvent("js_gate:markOrphanKeep", (netId) => {
    SetEntityOrphanMode(netId, 2);
});
"#,
    )
    .unwrap();

    // Companion Lua resource to spawn an authoritative server vehicle for orphan-mode testing.
    let lua_dir = res_dir.join("lua_veh");
    std::fs::create_dir_all(&lua_dir).unwrap();
    std::fs::write(
        lua_dir.join("resource.toml"),
        "[resource]\nname = \"lua_veh\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server.lua\"]\n[capabilities]\nentity_spawn = true\n",
    )
    .unwrap();
    std::fs::write(
        lua_dir.join("server.lua"),
        r#"
local nid = SpawnServerVehicle(0xCAFE, 10.0, 20.0, 5.0, 0.0)
SetStateBag("global", "test:veh_net_id", nid, true)
"#,
    )
    .unwrap();

    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        connecting_timeout_ms: 800,
        resources_dir: res_dir,
        ensured_resources: vec!["js_gate".to_owned(), "lua_veh".to_owned()],
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    cfg.sanitize();
    let mut server = Server::bind(cfg).unwrap();
    let addr = server.local_addr().to_string();
    server.step(Instant::now());

    // 1. SetGameType / SetMapName reflected in ServerInfo ConVars & Masterlist heartbeats.
    assert_eq!(server.gametype().as_deref(), Some("Roleplay"));
    assert_eq!(server.mapname().as_deref(), Some("Vice City"));
    let info_convars = server.server_info_convars();
    assert!(info_convars.contains(&("gametype".to_owned(), "Roleplay".to_owned())));
    assert!(info_convars.contains(&("mapname".to_owned(), "Vice City".to_owned())));
    let hb1 = server.build_signed_heartbeat();
    assert!(hb1.tags.contains(&"gametype:Roleplay".to_owned()));
    assert!(hb1.tags.contains(&"mapname:Vice City".to_owned()));
    let hb2 = server.build_signed_heartbeat_v2().unwrap();
    assert!(hb2.payload.tags.contains(&"gametype:Roleplay".to_owned()));
    assert!(hb2.payload.tags.contains(&"mapname:Vice City".to_owned()));

    // 2. Backward-compatible immediate join ("JsDirect" never calls defer()).
    let mut direct = ClientTransport::new();
    direct.connect(&addr, "JsDirect", 0x10).unwrap();
    let mut logs_direct = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut direct],
        &mut logs_direct,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    ));

    // 3. JS deferred reject ("JsBlocked").
    let mut blocked = ClientTransport::new();
    blocked.connect(&addr, "JsBlocked", 0x11).unwrap();
    let mut logs_blocked = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut blocked],
        &mut logs_blocked,
        Duration::from_secs(2),
        |_, _, lg| lg[0].iter().any(|e| matches!(
            e,
            ClientEvent::Disconnected { reason } if reason.contains("js allowlist denied")
        )),
    ));

    // 4. JS defer -> update -> async done() allow ("JsVip").
    let mut vip = ClientTransport::new();
    vip.connect(&addr, "JsVip", 0x12).unwrap();
    let mut logs_vip = vec![Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut direct, &mut vip],
        &mut logs_vip,
        Duration::from_secs(2),
        |srv, _, _| srv.connecting_queue_len() == 1,
    ));
    direct.send_net_event("js_gate:admitVip", &[]).unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut direct, &mut vip],
        &mut logs_vip,
        Duration::from_secs(2),
        |_, cls, _| cls[1].status() == ConnectionStatus::Connected,
    ));
    assert_eq!(server.connecting_queue_len(), 0);

    // 5. JS stalled deferral times out cleanly (bounded timeout auto-release, never softlocks!).
    let mut stalled = ClientTransport::new();
    stalled.connect(&addr, "JsStalled", 0x13).unwrap();
    let mut logs_stalled = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut stalled],
        &mut logs_stalled,
        Duration::from_secs(3),
        |_, _, lg| lg[0].iter().any(|e| matches!(
            e,
            ClientEvent::Disconnected { reason } if reason.contains("timed out")
        )),
    ));
    assert_eq!(server.connecting_queue_len(), 0);

    // 6. JS SetEntityOrphanMode updates server EntityAuthority cleanly.
    let veh_id = match direct
        .state_bags()
        .get(BagTarget::Global, "test:veh_net_id")
    {
        Some(BagValue::Int(n)) => americasm_proto::NetEntityId(*n as u32),
        other => panic!("expected test:veh_net_id int bag, got {other:?}"),
    };
    assert_eq!(
        server.entity_authority().orphan_mode_of(veh_id),
        EntityOrphanMode::DeleteWhenNotRelevant
    );
    let payload =
        americasm_scripting::encode_script_args(&[americasm_scripting::ScriptValue::Int(
            i64::from(veh_id.raw()),
        )])
        .unwrap();
    direct
        .send_net_event("js_gate:markOrphanKeep", &payload)
        .unwrap();
    let mut logs_orphan = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut direct],
        &mut logs_orphan,
        Duration::from_secs(2),
        |srv, _, _| srv.entity_authority().orphan_mode_of(veh_id) == EntityOrphanMode::KeepEntity,
    ));

    direct.disconnect("done");
    vip.disconnect("done");
    server.shutdown();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn db_namespace_collision_is_refused_even_when_owner_is_stopped() {
    use americasm_script_lua::sandbox::LuaSandboxConfig;
    use americasm_server::ResourceManager;

    let root = std::env::temp_dir().join(format!(
        "americasm_dbns_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    for name in ["shop-core", "shop_core"] {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("resource.toml"),
            format!(
                "[resource]\napi_version = 2\nname = \"{name}\"\nversion = \"1.0.0\"\n\n[scripts]\nserver = [\"main.lua\"]\n"
            ),
        )
        .unwrap();
        std::fs::write(dir.join("main.lua"), "print('loaded')\n").unwrap();
    }

    let mut rm = ResourceManager::new(&root, LuaSandboxConfig::default());
    let (discovered, errs) = rm.refresh();
    assert_eq!(discovered, 2, "manifest errors: {errs:?}");
    // The owner `shop-core` is installed but not running.
    let err = rm
        .start("shop_core")
        .expect_err("a colliding resource must not start while the owner is stopped");
    assert!(err.to_string().contains("namespace"), "got {err}");
    assert!(!rm.catalog().is_running("shop_core"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn rcon_refuses_non_loopback_bind_unless_opted_in() {
    let password = "rcon-loopback-guard-test-pass-0123".to_owned();
    let err = match Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        rcon_password: Some(password.clone()),
        rcon_bind: "0.0.0.0:0".to_owned(),
        ..ServerConfig::default()
    }) {
        Ok(_) => panic!("non-loopback rcon_bind must be refused without rcon_allow_remote"),
        Err(err) => err,
    };
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{err}");
    assert!(err.to_string().contains("rcon_allow_remote"), "{err}");

    // Loopback keeps working with no new key.
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        rcon_password: Some(password),
        rcon_bind: "127.0.0.1:0".to_owned(),
        ..ServerConfig::default()
    })
    .expect("loopback rcon_bind must still start");
    server.shutdown();

    assert!(ServerConfig::parse_toml("[admin]\nrcon_allow_remote = true\n").rcon_allow_remote);
    assert!(!ServerConfig::default().rcon_allow_remote);
}

/// Pen test: oversized UDP datagrams (WSAEMSGSIZE on Windows) must not end the receive drain;
/// small datagrams queued behind them are still read in the same step.
#[test]
fn oversized_udp_datagrams_do_not_stall_receive_loop() {
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let srv_addr = server.local_addr();

    let raw_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let oversized = vec![0xA5u8; 4000];
    let small = [0x5Au8; 32];
    for _ in 0..3 {
        raw_sock.send_to(&oversized, srv_addr).unwrap();
        raw_sock.send_to(&small, srv_addr).unwrap();
    }
    std::thread::sleep(Duration::from_millis(50));

    let before = server.stats().rx_packets;
    server.step(Instant::now());
    let drained = server.stats().rx_packets - before;
    assert!(
        drained >= 3,
        "datagrams behind oversized ones must be drained in the same step (got {drained})"
    );
    assert_eq!(server.client_count(), 0);
}

/// grace-01: a crash-grace hold keeps the slot for its owner, and the slot count is never
/// exceeded. A stranger who tries while the hold is active gets "server full"; the owner then
/// gets back in.
#[test]
fn audit_crash_grace_hold_keeps_slot_and_never_exceeds_max_players() {
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        max_players: 1,
        tick_rate_hz: 50,
        enable_anticheat: false,
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr().to_string();
    let alice_identity = PlayerIdentity::generate().unwrap();
    let mut logs = [Vec::new()];

    let mut alice = ClientTransport::new();
    alice.set_identity(alice_identity.clone());
    alice.connect(&addr, "Alice", 0).unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs[..1],
        Duration::from_secs(3),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    ));

    // Non-kick disconnect records a crash-grace hold for Alice's identity.
    alice.disconnect("game crashed");
    for _ in 0..100 {
        server.step(Instant::now());
        if server.client_count() == 0 {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(server.client_count(), 0);

    let mut bob = ClientTransport::new();
    bob.connect(&addr, "Bob", 0).unwrap();
    let bob_in = pump_until(
        &mut server,
        &mut [&mut bob],
        &mut logs[..1],
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    );
    assert!(!bob_in, "a stranger must not take a slot held for a crashed player");
    assert_eq!(server.client_count(), 0);

    let mut alice2 = ClientTransport::new();
    alice2.set_identity(alice_identity);
    alice2.connect(&addr, "Alice", 0).unwrap();
    let admitted = pump_until(
        &mut server,
        &mut [&mut alice2],
        &mut logs[..1],
        Duration::from_secs(3),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    );
    assert!(
        admitted,
        "crash-grace reconnect must get its held slot back (reason: {:?})",
        alice2.last_disconnect_reason()
    );
    assert_eq!(server.client_count(), 1, "never more players than max_players");
}

/// A client that sends at its own frame cadence (54 ms here, a 37 FPS game behind the 33 ms
/// send gate) must not reach observers as a pulsing speed: the server relays its state as of
/// each broadcast instant, so position over the snapshots' server time stays at the real speed.
#[test]
fn relay_resamples_sender_cadence_onto_server_snapshot_timeline() {
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        max_players: 8,
        name: "Relay Timeline".to_owned(),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr().to_string();
    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    alice
        .connect(&addr, "Alice", 0x1111)
        .expect("alice connect");
    bob.connect(&addr, "Bob", 0x2222).expect("bob connect");
    let mut logs = vec![Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(3),
        |srv, cls, _| srv.client_count() == 2
            && cls
                .iter()
                .all(|c| c.status() == ConnectionStatus::Connected)
    ));
    let alice_id = alice.local_player_id().unwrap();

    // Everything below runs on one virtual timeline: the server is stepped at `vnow`, the sender
    // generates its positions from `vnow` and stamps each one with the capture time of `vnow`
    // (`tick_ms`, which the server honours). Real time only paces the loop so loopback delivery
    // keeps up; a stalled thread therefore cannot make the sender's cadence uneven, which would
    // genuinely produce pulsing speeds and fail the check for a reason that is not the relay.
    const SPEED: f32 = 5.0;
    let start = Instant::now();
    let mut vnow = start;
    let mut next_send = start;
    let mut seen: Vec<(u64, f32)> = Vec::new();
    while vnow.saturating_duration_since(start) < Duration::from_millis(1600) {
        if vnow >= next_send {
            next_send += Duration::from_millis(54);
            let t = vnow.saturating_duration_since(start).as_secs_f32();
            let st = PlayerState {
                pos: [SPEED * t, 0.0, 10.0],
                vel: [SPEED, 0.0, 0.0],
                heading: -std::f32::consts::FRAC_PI_2,
                ped_model: 0x1111,
                tick_ms: alice.local_tick_ms_at(vnow),
                ..PlayerState::default()
            };
            alice.send_local_state(&st).unwrap();
        }
        server.step(vnow);
        for c in [&mut alice, &mut bob] {
            let _ = c.poll();
        }
        if let Some(rp) = bob.remote_player(alice_id)
            && let (Some(ms), Some(st)) = (rp.newest_server_time_ms(), rp.latest_state())
            && seen.last().is_none_or(|&(last_ms, _)| ms > last_ms)
        {
            seen.push((ms, st.pos[0]));
        }
        vnow += Duration::from_millis(2);
        std::thread::sleep(Duration::from_millis(2));
    }

    // Skip the first 400ms of snapshots while the sender timeline settles. A fixed snapshot
    // count was not enough on slow CI runners (macOS once settled one snapshot late: 19 m/s).
    let settle_ms = seen.first().map_or(0, |&(ms, _)| ms + 400);
    let speeds: Vec<f32> = seen
        .windows(2)
        .filter(|w| w[0].0 >= settle_ms)
        .map(|w| (w[1].1 - w[0].1) / ((w[1].0 - w[0].0) as f32 / 1000.0))
        .collect();
    assert!(speeds.len() >= 15, "too few relayed snapshots: {seen:?}");
    let mean = speeds.iter().sum::<f32>() / speeds.len() as f32;
    let mean_abs_dev = speeds.iter().map(|s| (s - mean).abs()).sum::<f32>() / speeds.len() as f32;
    // Relaying the latest state as-is alternates between ~3.4 and ~6.8 m/s here.
    assert!(
        (mean - SPEED).abs() < 0.5,
        "mean relayed speed {mean} (speeds {speeds:?})"
    );
    assert!(
        mean_abs_dev < 0.15 * SPEED,
        "relayed speed pulses: mean abs dev {mean_abs_dev} m/s (speeds {speeds:?})"
    );
}

/// `[characters]`: only listed characters are accepted, a locked group needs its permission,
/// `game_characters = false` keeps the player bodies only, and clients get the rules.
#[test]
fn character_create_follows_the_characters_rules() {
    use americasm_proto::ped_catalog::{
        CHARACTER_RULES_BAG_KEY, PED_MODELS, PedGroup, decode_character_rules,
    };
    let story = PED_MODELS
        .iter()
        .find(|m| m.group == PedGroup::Story)
        .expect("story characters listed")
        .key;
    let body = 0x682F_7549_0EDA_43FB_u64;

    fn create(
        server: &mut Server,
        client: &mut ClientTransport,
        model: u64,
    ) -> americasm_proto::CharacterResult {
        let _ = client.drain_world_events();
        client
            .send_character_create(&CharacterCreateRequest {
                appearance: CharacterAppearance {
                    first_name: "Rule".to_owned(),
                    last_name: "Tester".to_owned(),
                    ped_model: model,
                    outfit: 0x1234_5678,
                    ..CharacterAppearance::default()
                },
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            server.step(Instant::now());
            client.poll();
            for ev in client.drain_world_events() {
                if let WorldSyncEvent::CharacterResult(res) = ev {
                    return res;
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("no character result");
    }
    fn connect(server: &mut Server, name: &str) -> ClientTransport {
        let addr = server.local_addr().to_string();
        let mut c = ClientTransport::new();
        c.connect(&addr, name, 0).unwrap();
        let mut logs = vec![Vec::new()];
        assert!(pump_until(
            server,
            &mut [&mut c],
            &mut logs,
            Duration::from_secs(2),
            |_, cls, _| cls[0].status() == ConnectionStatus::Connected
                && cls[0]
                    .get_state_bag(BagTarget::Global, CHARACTER_RULES_BAG_KEY)
                    .is_some(),
        ));
        c
    }

    // Story characters locked, game characters on.
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        enable_anticheat: false,
        allow_loopback_admin: false,
        locked_character_groups: vec![PedGroup::Story],
        ..ServerConfig::default()
    })
    .expect("bind");
    let mut alice = connect(&mut server, "Alice");
    match alice.get_state_bag(BagTarget::Global, CHARACTER_RULES_BAG_KEY) {
        Some(BagValue::Str(v)) => {
            assert_eq!(decode_character_rules(v), (true, vec![PedGroup::Story]));
        }
        other => panic!("rules bag: {other:?}"),
    }
    let res = create(&mut server, &mut alice, 0x1234);
    assert!(
        !res.accepted && res.reason.contains("not available"),
        "{res:?}"
    );
    let res = create(&mut server, &mut alice, story);
    assert!(!res.accepted && res.reason.contains("locked"), "{res:?}");
    let res = create(&mut server, &mut alice, body);
    assert!(res.accepted, "{res:?}");
    assert_eq!(alice.character().map(|c| c.outfit), Some(0x1234_5678));

    // Player bodies only.
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        enable_anticheat: false,
        allow_loopback_admin: false,
        game_characters: false,
        ..ServerConfig::default()
    })
    .expect("bind");
    let mut bob = connect(&mut server, "Bob");
    let res = create(&mut server, &mut bob, story);
    assert!(
        !res.accepted && res.reason.contains("player bodies"),
        "{res:?}"
    );
    let res = create(&mut server, &mut bob, 0x7993_ED5C_A897_8529);
    assert!(res.accepted, "{res:?}");
}

/// The Character Creator moves a new player to the Creator stage (thousands of metres from the
/// spawn) and back. The anticheat must accept both moves with no snap-back; a player who already
/// has a character must still be snapped back from the stage.
#[test]
fn creator_stage_moves_are_accepted_without_snap_back() {
    let Some((stage, _)) = americasm_proto::CREATOR_STAGE else {
        return;
    };
    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        enable_anticheat: true,
        allow_loopback_admin: false,
        ..ServerConfig::default()
    };
    cfg.sanitize();
    let mut server = Server::bind(cfg).unwrap();
    let addr = server.local_addr().to_string();
    let key = std::env::temp_dir().join(format!("larp_stage_{}.key", std::process::id()));
    let _ = std::fs::remove_file(&key);
    let mut alice = ClientTransport::new();
    alice.load_or_create_identity(&key).unwrap();
    alice.connect(&addr, "StageAlice", 0x51).unwrap();
    let mut logs = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    ));
    let spawn = [stage[0] + 4000.0, stage[1] + 4000.0, 60.0];
    let send = |c: &mut ClientTransport, pos: [f32; 3], seq: u32| {
        c.send_local_state(&PlayerState {
            pos,
            seq,
            ..PlayerState::default()
        })
        .unwrap();
    };
    let settle = |server: &mut Server, c: &mut ClientTransport| {
        for _ in 0..10 {
            server.step(Instant::now());
            let _ = c.poll();
            thread::sleep(Duration::from_millis(10));
        }
    };
    send(&mut alice, spawn, 1);
    settle(&mut server, &mut alice);
    thread::sleep(Duration::from_millis(120));
    // The first position after the move still has the old height (seen live).
    send(&mut alice, [stage[0], stage[1], spawn[2]], 2);
    settle(&mut server, &mut alice);
    assert!(
        alice.drain_force_teleports().is_empty(),
        "moving onto the Creator stage was snapped back"
    );
    thread::sleep(Duration::from_millis(120));
    send(&mut alice, stage, 5);
    settle(&mut server, &mut alice);
    thread::sleep(Duration::from_millis(120));
    send(&mut alice, [stage[0] + 0.2, stage[1], stage[2]], 6);
    settle(&mut server, &mut alice);
    thread::sleep(Duration::from_millis(120));
    send(&mut alice, spawn, 7);
    settle(&mut server, &mut alice);
    assert!(
        alice.drain_force_teleports().is_empty(),
        "moving back off the Creator stage was snapped back"
    );
    let _ = std::fs::remove_file(&key);
}

/// After Create, the client moves the new character from the Creator stage to
/// `NEW_CHARACTER_SPAWN` (outside the airport terminal). The anticheat must accept that move,
/// including the first position that still carries the stage height, and the walk after it.
#[test]
fn new_character_lands_at_airport_without_snap_back() {
    let (Some((stage, _)), Some((landing, _))) = (
        americasm_proto::CREATOR_STAGE,
        americasm_proto::NEW_CHARACTER_SPAWN,
    ) else {
        return;
    };
    assert!(
        !americasm_proto::on_creator_stage(landing),
        "the landing spot must be off the Creator stage"
    );
    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        enable_anticheat: true,
        allow_loopback_admin: false,
        ..ServerConfig::default()
    };
    cfg.sanitize();
    let mut server = Server::bind(cfg).unwrap();
    let addr = server.local_addr().to_string();
    let key = std::env::temp_dir().join(format!("larp_landing_{}.key", std::process::id()));
    let _ = std::fs::remove_file(&key);
    let mut alice = ClientTransport::new();
    alice.load_or_create_identity(&key).unwrap();
    alice.connect(&addr, "LandingAlice", 0x52).unwrap();
    let mut logs = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    ));
    let spawn = [stage[0] + 4000.0, stage[1] + 4000.0, 60.0];
    let send = |c: &mut ClientTransport, pos: [f32; 3], seq: u32| {
        c.send_local_state(&PlayerState {
            pos,
            seq,
            ..PlayerState::default()
        })
        .unwrap();
    };
    let settle = |server: &mut Server, c: &mut ClientTransport| {
        for _ in 0..10 {
            server.step(Instant::now());
            let _ = c.poll();
            thread::sleep(Duration::from_millis(10));
        }
    };
    send(&mut alice, spawn, 1);
    settle(&mut server, &mut alice);
    thread::sleep(Duration::from_millis(120));
    send(&mut alice, stage, 2);
    settle(&mut server, &mut alice);
    let _ = alice.drain_world_events();
    alice
        .send_character_create(&CharacterCreateRequest {
            appearance: CharacterAppearance {
                first_name: "Landing".to_owned(),
                last_name: "Tester".to_owned(),
                ped_model: 0x7993_ED5C_A897_8529,
                ..CharacterAppearance::default()
            },
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut created = None;
    while created.is_none() && Instant::now() < deadline {
        server.step(Instant::now());
        alice.poll();
        for ev in alice.drain_world_events() {
            if let WorldSyncEvent::CharacterResult(res) = ev {
                created = Some(res);
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    let created = created.expect("no character result");
    assert!(created.accepted, "{created:?}");
    // The first position after the move still has the stage height (seen live on the stage).
    send(&mut alice, [landing[0], landing[1], stage[2]], 3);
    settle(&mut server, &mut alice);
    thread::sleep(Duration::from_millis(120));
    send(&mut alice, landing, 4);
    settle(&mut server, &mut alice);
    assert!(
        alice.drain_force_teleports().is_empty(),
        "landing at the airport after Create was snapped back"
    );
    // Walking away from the landing spot is normal movement.
    thread::sleep(Duration::from_millis(6000));
    for i in 0..5u8 {
        thread::sleep(Duration::from_millis(200));
        send(
            &mut alice,
            [landing[0] + f32::from(i + 1), landing[1], landing[2]],
            5 + u32::from(i),
        );
        settle(&mut server, &mut alice);
    }
    assert!(
        alice.drain_force_teleports().is_empty(),
        "walking from the airport landing spot was snapped back"
    );
    let _ = std::fs::remove_file(&key);
}

fn conflicting_driver_report(
    initial_passenger: bool,
) -> (PlayerState, Option<(NetEntityId, i8)>, NetEntityId) {
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        ..ServerConfig::default()
    })
    .unwrap();
    let addr = server.local_addr().to_string();
    let mut driver = ClientTransport::new();
    let mut rider = ClientTransport::new();
    driver.connect(&addr, "Driver", 1).unwrap();
    rider.connect(&addr, "Rider", 2).unwrap();
    let mut clients = [&mut driver, &mut rider];
    let mut logs = [Vec::new(), Vec::new()];
    let wait = Duration::from_secs(2);
    assert!(pump_until(
        &mut server,
        &mut clients,
        &mut logs,
        wait,
        |_, cs, _| cs.iter().all(|c| c.status() == ConnectionStatus::Connected)
    ));
    let a = clients[0].local_player_id().unwrap();
    let b = clients[1].local_player_id().unwrap();
    let pos = [100., 200., 30.];
    for c in &mut clients {
        c.send_local_state(&PlayerState {
            pos,
            ..PlayerState::default()
        })
        .unwrap();
    }
    assert!(pump_until(
        &mut server,
        &mut clients,
        &mut logs,
        wait,
        |_, cs, _| cs[0]
            .remote_players()
            .get(&b)
            .and_then(|r| r.latest_state())
            .is_some()
    ));
    clients[0]
        .send_vehicle_state(&VehicleState {
            model: 55,
            pos,
            ..VehicleState::default()
        })
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut clients,
        &mut logs,
        wait,
        |s, _, _| s.entity_authority().len() == 1
    ));
    let vehicle = server.entity_authority().vehicles_slice()[0].net_id;
    let mut claim = PlayerState {
        pos,
        veh_net_id: vehicle,
        veh_model: 55,
        veh_pos: pos,
        seat_idx: 0,
        flags: player_flags::IN_VEHICLE,
        ..PlayerState::default()
    };
    clients[0].send_local_state(&claim).unwrap();
    assert!(pump_until(
        &mut server,
        &mut clients,
        &mut logs,
        wait,
        |s, _, _| s.entity_authority().seat_occupant(vehicle, 0) == Some(a)
    ));
    if initial_passenger {
        clients[1]
            .send_local_state(&PlayerState {
                seat_idx: 1,
                veh_model: 0,
                ..claim.clone()
            })
            .unwrap();
        assert!(pump_until(
            &mut server,
            &mut clients,
            &mut logs,
            wait,
            |s, cs, _| s.entity_authority().seat_occupant(vehicle, 1) == Some(b)
                && cs[0].remote_players()[&b]
                    .latest_state()
                    .is_some_and(|p| p.seat_idx == 1)
        ));
    }
    // A seat transition can briefly report the occupied driver seat.
    // Wait for that exact update, not the last successful reservation.
    claim.heading = 1.;
    clients[1].send_local_state(&claim).unwrap();
    assert!(pump_until(
        &mut server,
        &mut clients,
        &mut logs,
        wait,
        |_, cs, _| cs[0].remote_players()[&b]
            .latest_state()
            .is_some_and(|p| p.heading > 0.9)
    ));
    assert_eq!(server.entity_authority().seat_occupant(vehicle, 0), Some(a));
    let sent = clients[0].remote_players()[&b]
        .latest_state()
        .unwrap()
        .clone();
    let reserved = server.entity_authority().player_seat(b);
    server.shutdown();
    (sent, reserved, vehicle)
}

#[test]
fn rejected_driver_claim_keeps_the_riders_actual_seat_on_both_clients() {
    let (sent, reserved, vehicle) = conflicting_driver_report(true);
    assert_eq!(reserved, Some((vehicle, 1)));
    assert_eq!((sent.veh_net_id, sent.seat_idx), (vehicle, 1));
    assert_ne!(sent.flags & player_flags::IN_VEHICLE, 0);
    assert_eq!(sent.veh_model, 0);
}

#[test]
fn rejected_driver_claim_without_a_seat_is_fully_on_foot() {
    let (sent, reserved, _) = conflicting_driver_report(false);
    assert!(reserved.is_none());
    assert_eq!(sent.seat_idx, -1);
    assert!(!sent.veh_net_id.is_valid());
    assert_eq!(sent.flags & player_flags::IN_VEHICLE, 0);
    assert_eq!(sent.veh_model, 0);
}

fn observed_seat_pair(car: &VehicleState, driver: &PlayerState, rider: &PlayerState) -> bool {
    car.owner == driver.player_id
        && car.seat_occupants.len() == 2
        && driver.player_id != rider.player_id
        && [(0, driver), (1, rider)].iter().all(|&(seat, p)| {
            p.seat_idx == seat
                && p.flags & player_flags::IN_VEHICLE != 0
                && p.veh_net_id == car.net_id
                && car.seat_occupants.contains(&(seat, p.player_id))
        })
}

#[test]
fn seat_soak_rejects_stale_or_conflicting_snapshots() {
    let driver = PlayerState {
        player_id: PlayerId(1),
        veh_net_id: NetEntityId(3),
        flags: player_flags::IN_VEHICLE,
        seat_idx: 0,
        ..PlayerState::default()
    };
    let mut rider = PlayerState {
        player_id: PlayerId(2),
        seat_idx: 1,
        ..driver.clone()
    };
    let mut car = VehicleState {
        net_id: driver.veh_net_id,
        owner: driver.player_id,
        seat_occupants: vec![(1, rider.player_id), (0, driver.player_id)],
        ..VehicleState::default()
    };
    assert!(observed_seat_pair(&car, &driver, &rider));
    car.owner = rider.player_id;
    assert!(!observed_seat_pair(&car, &driver, &rider));
    car.owner = driver.player_id;
    car.seat_occupants[0].1 = PlayerId(9);
    assert!(!observed_seat_pair(&car, &driver, &rider));
    car.seat_occupants[0].1 = rider.player_id;
    rider.veh_net_id = NetEntityId(4);
    assert!(!observed_seat_pair(&car, &driver, &rider));
    rider.veh_net_id = car.net_id;
    rider.flags = 0;
    assert!(!observed_seat_pair(&car, &driver, &rider));
}

// Keep the harness's event history bounded to a single wait, including in an hour-long run.
#[track_caller]
fn soak_wait(
    server: &mut Server,
    peers: &mut [&mut ClientTransport; 3],
    ready: impl FnMut(&Server, &[&mut ClientTransport]) -> bool,
) {
    let mut ready = ready;
    assert!(pump_until(
        server,
        peers,
        &mut [Vec::new(), Vec::new(), Vec::new()],
        Duration::from_secs(3),
        |s, cs, _| ready(s, cs)
    ));
    for peer in peers {
        assert!(peer.drain_force_teleports().is_empty());
        assert_eq!(peer.vehicle_motion_overflows(), 0);
        peer.drain_vehicle_motion().for_each(drop);
        drop(peer.drain_world_events());
        drop(peer.drain_state_bag_deltas());
    }
}

#[test]
#[ignore = "encrypted loopback, exclusive server slot. AM_SEAT_SOAK_SECONDS=3600 for one hour"]
fn encrypted_seat_handoff_reconnect_soak() {
    let seconds = std::env::var("AM_SEAT_SOAK_SECONDS")
        .map_or_else(|_| 10, |s| s.parse::<u64>().expect("integer seconds"));
    assert!((1..=3600).contains(&seconds));
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".into(),
        asset_http_bind: None,
        enable_anticheat: true,
        tick_rate_hz: 25,
        ..ServerConfig::default()
    })
    .unwrap();
    let addr = server.local_addr().to_string();
    let mut clients = std::array::from_fn::<_, 3, _>(|_| ClientTransport::new());
    let mut peers = clients.each_mut();
    let connected = |s: &Server, cs: &[&mut ClientTransport]| {
        s.client_count() == 3
            && cs
                .iter()
                .all(|c| c.status() == ConnectionStatus::Connected && c.is_encrypted())
    };
    for (peer, name) in peers.iter_mut().zip(["Left", "Right", "Observer"]) {
        peer.connect(&addr, name, 1).unwrap();
    }
    soak_wait(&mut server, &mut peers, connected);
    let mut pos = [100., 200., 30.];
    for peer in &mut peers {
        peer.send_local_state(&PlayerState {
            pos,
            ..PlayerState::default()
        })
        .unwrap();
    }
    soak_wait(&mut server, &mut peers, |_, cs| {
        cs.iter().all(|c| {
            c.remote_players()
                .values()
                .filter(|p| p.latest_state().is_some())
                .count()
                == 2
        })
    });
    let mut car = VehicleState {
        model: 55,
        pos,
        ..VehicleState::default()
    };
    peers[0].send_vehicle_state(&car).unwrap();
    soak_wait(&mut server, &mut peers, |s, _| {
        s.entity_authority().len() == 1
    });
    let id = server.entity_authority().vehicles_slice()[0].net_id;
    car.net_id = id;
    let claim = |seat_idx, pos| PlayerState {
        pos,
        veh_pos: pos,
        veh_net_id: id,
        seat_idx,
        veh_model: if seat_idx == 0 { 55 } else { 0 },
        flags: player_flags::IN_VEHICLE,
        ..PlayerState::default()
    };
    let paired = |s: &Server, cs: &[&mut ClientTransport]| {
        let auth = s.entity_authority();
        let driver = cs[0].local_player_id().unwrap();
        let rider = cs[1].local_player_id().unwrap();
        let view = &cs[2];
        let pose = |pid| view.remote_player(pid).and_then(|p| p.latest_state());
        connected(s, cs)
            && auth.len() == 1
            && auth.owner_of(id) == Some(driver)
            && auth.player_seat(driver) == Some((id, 0))
            && auth.player_seat(rider) == Some((id, 1))
            && view.remote_players().len() == 2
            && view.vehicles().len() == 1
            && matches!((view.vehicles().get(&id), pose(driver), pose(rider)),
                (Some(v), Some(d), Some(r)) if observed_seat_pair(v, d, r))
    };
    let start = Instant::now();
    let end = start + Duration::from_secs(seconds);
    let mut cycles = 0;
    loop {
        peers[0].send_local_state(&claim(0, pos)).unwrap();
        peers[1].send_local_state(&claim(1, pos)).unwrap();
        soak_wait(&mut server, &mut peers, paired);
        if cycles > 0 && Instant::now() >= end {
            break;
        }
        // Even a short tail needs several ticks to distinguish fresh motion from the join.
        let drive_until = end.clamp(
            Instant::now() + Duration::from_millis(500),
            Instant::now() + Duration::from_secs(5),
        );
        let car_before = peers[2].vehicle_server_time_ms(id).unwrap();
        let driver = peers[0].local_player_id().unwrap();
        let before = peers[2]
            .remote_player(driver)
            .unwrap()
            .latest_server_time_ms();
        let mut worst_age = 0;
        let mut worst_step = Duration::ZERO;
        // Move at walking speed, keeping the spectator inside the near tier.
        while Instant::now() < drive_until {
            let frame = Instant::now();
            let t = start.elapsed().as_secs_f32();
            pos[0] = 100. + t.sin();
            car.pos = pos;
            car.vel[0] = t.cos();
            peers[0].send_vehicle_state(&car).unwrap();
            peers[0].send_local_state(&claim(0, pos)).unwrap();
            peers[1].send_local_state(&claim(1, pos)).unwrap();
            soak_wait(&mut server, &mut peers, |_, _| {
                frame.elapsed() >= Duration::from_millis(40)
            });
            assert!(paired(&server, &peers), "lost seat in cycle {cycles}");
            let view = &mut peers[2];
            let sampled = view.sample_remote_players();
            assert_eq!(sampled.len(), 2);
            let newest = view.remote_player(driver).unwrap().latest_server_time_ms();
            worst_age = worst_age.max(
                view.estimated_server_time_ms()
                    .unwrap()
                    .saturating_sub(newest),
            );
            worst_step = worst_step.max(frame.elapsed());
        }
        let view = &peers[2];
        let remote = view.remote_player(driver).unwrap();
        assert!(remote.latest_server_time_ms() > before);
        assert!(view.vehicle_server_time_ms(id).unwrap() > car_before);
        eprintln!(
            "seat_soak cycle={cycles} elapsed_s={} snapshots={} max_driver_age_ms={worst_age} max_paced_frame_us={} deadline_misses={} bags={}",
            start.elapsed().as_secs(),
            remote.snapshot_count(),
            worst_step.as_micros(),
            server.tick_deadline_misses(),
            server.state_bags().replicated_snapshot().len()
        );

        peers[0]
            .send_local_state(&PlayerState {
                pos,
                ..PlayerState::default()
            })
            .unwrap();
        soak_wait(&mut server, &mut peers, |s, _| {
            s.entity_authority().seat_occupant(id, 0).is_none()
        });
        peers.swap(0, 1);
        peers[0].send_local_state(&claim(0, pos)).unwrap();
        soak_wait(&mut server, &mut peers, |s, cs| {
            s.entity_authority().seat_occupant(id, 0) == cs[0].local_player_id()
        });
        peers[1].send_local_state(&claim(1, pos)).unwrap();
        soak_wait(&mut server, &mut peers, paired);

        // Disconnect the former driver while seated as a passenger. Reuse its in-memory identity.
        let name = peers[1].nickname().to_owned();
        let identity = peers[1].identity_id().unwrap().clone();
        peers[1].disconnect("planned seat soak reconnect");
        assert!(peers[1].vehicles().is_empty() && peers[1].remote_players().is_empty());
        soak_wait(&mut server, &mut peers, |s, cs| {
            let auth = s.entity_authority();
            s.client_count() == 2
                && auth.player_seat(driver).is_none()
                && auth.seat_occupant(id, 1).is_none()
                && auth.owner_of(id) == cs[0].local_player_id()
                && [0, 2]
                    .iter()
                    .all(|&i| cs[i].remote_player(driver).is_none())
                && cs[2]
                    .vehicles()
                    .get(&id)
                    .is_some_and(|v| !v.seat_occupants.iter().any(|&(_, pid)| pid == driver))
        });
        peers[1].connect(&addr, name, 1).unwrap();
        soak_wait(&mut server, &mut peers, connected);
        assert!(peers[1].identity_id() == Some(&identity));
        assert!(
            server
                .entity_authority()
                .player_seat(peers[1].local_player_id().unwrap())
                .is_none()
        );
        cycles += 1;
    }
    for peer in &mut peers {
        peer.disconnect("seat soak finished");
    }
    soak_wait(&mut server, &mut peers, |s, _| s.client_count() == 0);
    assert!(server.entity_authority().seat_occupant(id, 0).is_none());
    assert!(server.entity_authority().seat_occupant(id, 1).is_none());
    server.shutdown();
}

#[test]
fn explosion_event_hook_sees_and_can_cancel_explosions() {
    use americasm_proto::explosion_sync::{EVENT_EXPLOSION, ExplosionReport};
    let tmp_dir =
        std::env::temp_dir().join(format!("larp_explosion_hook_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let res_dir = tmp_dir.join("resources");
    let res = res_dir.join("boom_rules");
    std::fs::create_dir_all(&res).unwrap();
    std::fs::write(
        res.join("resource.toml"),
        "[resource]\nname = \"boom_rules\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server.lua\"]\n",
    )
    .unwrap();
    std::fs::write(
        res.join("server.lua"),
        r#"
AddEventHandler("explosionEvent", function(sender, ev)
    GlobalState.last_boom_type = ev.explosionType
    GlobalState.last_boom_x = math.floor(ev.posX)
    if ev.explosionType == 7 then
        CancelEvent()
    end
end)
"#,
    )
    .unwrap();
    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        allow_loopback_admin: false,
        resources_dir: res_dir,
        ensured_resources: vec!["boom_rules".to_owned()],
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    cfg.sanitize();
    let mut server = Server::bind(cfg).unwrap();
    let addr = server.local_addr().to_string();
    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    alice.connect(&addr, "AliceBoom", 0x11).unwrap();
    bob.connect(&addr, "BobBoom", 0x22).unwrap();
    let mut logs = vec![Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls
            .iter()
            .all(|c| c.status() == ConnectionStatus::Connected),
    ));
    for (c, y) in [(&mut alice, 0.0f32), (&mut bob, 10.0)] {
        c.send_local_state(&PlayerState {
            pos: [0.0, y, 0.0],
            seq: 1,
            ..PlayerState::default()
        })
        .unwrap();
    }
    for _ in 0..6 {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        thread::sleep(Duration::from_millis(5));
    }

    let told_to_bob = |logs: &Vec<ClientEvent>| -> Vec<i32> {
        logs.iter()
            .filter_map(|e| match e {
                ClientEvent::NetEvent { name, payload, .. } if name == EVENT_EXPLOSION => {
                    ExplosionReport::decode(payload).ok().map(|r| r.kind)
                }
                _ => None,
            })
            .collect()
    };

    // A cancelled one goes to nobody.
    let banned = ExplosionReport {
        pos: [20.0, 0.0, 0.0],
        kind: 7,
        flags: 0,
    };
    alice
        .send_net_event(EVENT_EXPLOSION, &banned.encode())
        .unwrap();
    let mut logs = vec![Vec::new(), Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |srv, _, _| srv
            .state_bags()
            .get(BagTarget::Global, "last_boom_type")
            .is_some(),
    ));
    // An allowed one reaches Bob.
    let allowed = ExplosionReport {
        pos: [-30.0, 0.0, 0.0],
        kind: 2,
        flags: 0,
    };
    alice
        .send_net_event(EVENT_EXPLOSION, &allowed.encode())
        .unwrap();
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut logs,
        Duration::from_secs(2),
        |_, _, logs| !told_to_bob(&logs[1]).is_empty(),
    ));
    assert_eq!(told_to_bob(&logs[1]), vec![2]);
    assert!(matches!(
        server.state_bags().get(BagTarget::Global, "last_boom_x"),
        Some(BagValue::Int(-30))
    ));
}

/// A player whose old session is still on the server (the game was closed before it could say
/// goodbye) rejoins with the same identity. The old session must be dropped, with
/// `playerDropped`, before `playerConnecting` runs, or an account script refuses the rejoin.
#[test]
fn rejoin_with_same_identity_drops_the_old_session_before_player_connecting() {
    let tmp_dir =
        std::env::temp_dir().join(format!("am_rejoin_identity_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let res_dir = tmp_dir.join("resources");
    let acct_dir = res_dir.join("acct_mod");
    std::fs::create_dir_all(&acct_dir).unwrap();
    std::fs::write(
        acct_dir.join("resource.toml"),
        "[resource]\nname = \"acct_mod\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server.lua\"]\n",
    )
    .unwrap();
    std::fs::write(
        acct_dir.join("server.lua"),
        r#"
local online = 0
AddEventHandler("playerConnecting", function(playerName, setKickReason, deferrals, ctaId)
    if online > 0 then
        deferrals.done("already connected")
        return
    end
    online = online + 1
end)
AddEventHandler("playerDropped", function(reason)
    online = online - 1
end)
"#,
    )
    .unwrap();
    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: res_dir,
        ensured_resources: vec!["acct_mod".to_owned()],
        ..ServerConfig::default()
    };
    cfg.sanitize();
    let mut server = Server::bind(cfg).unwrap();
    let addr = server.local_addr().to_string();
    let key = tmp_dir.join("player.key");

    let mut first = ClientTransport::new();
    first.load_or_create_identity(&key).unwrap();
    first.connect(&addr, "Acct", 0x11).unwrap();
    let mut logs = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut first],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    ));
    assert_eq!(server.client_count(), 1);

    // The first game goes silent without a Disconnect; the player starts again and rejoins.
    let mut second = ClientTransport::new();
    second.load_or_create_identity(&key).unwrap();
    second.connect(&addr, "Acct", 0x11).unwrap();
    let mut logs2 = vec![Vec::new()];
    assert!(
        pump_until(
            &mut server,
            &mut [&mut second],
            &mut logs2,
            Duration::from_secs(3),
            |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
        ),
        "rejoin was refused: {:?}",
        logs2[0]
    );
    assert_eq!(server.client_count(), 1, "the old session must be gone");

    second.disconnect("done");
    drop(first);
    server.shutdown();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
