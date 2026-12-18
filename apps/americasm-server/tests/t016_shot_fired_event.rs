use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{
    BagTarget, BagValue, ClientEvent, ClientTransport, ConnectionStatus, PlayerState,
    WeaponFireEvent,
};
use americasm_server::{RateLimitPolicy, Server, ServerConfig};

mod common;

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
        thread::sleep(Duration::from_millis(5));
    }
    false
}

fn make_temp_resource_dir(tag: &str, lua_source: &str) -> std::path::PathBuf {
    let unique = format!(
        "americasm_t016_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    );
    let tmp_dir = std::env::temp_dir().join(unique);
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let res_dir = tmp_dir.join("resources");
    let mod_dir = res_dir.join("shot_listener");
    std::fs::create_dir_all(&mod_dir).unwrap();
    std::fs::write(
        mod_dir.join("resource.toml"),
        "[resource]\nname = \"shot_listener\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server.lua\"]\n",
    )
    .unwrap();
    std::fs::write(mod_dir.join("server.lua"), lua_source).unwrap();
    tmp_dir
}

fn bag_int(server: &Server, key: &str) -> Option<i64> {
    match server.state_bags().get(BagTarget::Global, key) {
        Some(BagValue::Int(v)) => Some(*v),
        Some(BagValue::Float(v)) => Some(*v as i64),
        _ => None,
    }
}

fn bag_float(server: &Server, key: &str) -> Option<f64> {
    match server.state_bags().get(BagTarget::Global, key) {
        Some(BagValue::Float(v)) => Some(*v),
        Some(BagValue::Int(v)) => Some(*v as f64),
        _ => None,
    }
}

fn bag_bool(server: &Server, key: &str) -> Option<bool> {
    match server.state_bags().get(BagTarget::Global, key) {
        Some(BagValue::Bool(v)) => Some(*v),
        _ => None,
    }
}

#[test]
fn shot_claim_emits_single_script_event_for_miss_and_hit() {
    let lua = r#"
local ev_count = 0

AddEventHandler("americasm:shotFired", function(src, data)
    ev_count = ev_count + 1
    GlobalState.shot_events = ev_count
    GlobalState.last_src = src
    GlobalState.last_data_source = data.source
    GlobalState.last_weapon = data.weaponHash
    GlobalState.last_x = data.x
    GlobalState.last_y = data.y
    GlobalState.last_z = data.z
    GlobalState.last_hit = data.hit
    GlobalState.last_victim = data.victimId or 0
    GlobalState.last_victim_nil = (data.victimId == nil)
    GlobalState.last_count = data.count
end)
"#;
    let tmp_dir = make_temp_resource_dir("miss_hit", lua);
    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        allow_loopback_admin: false,
        resources_dir: tmp_dir.join("resources"),
        ensured_resources: vec!["shot_listener".to_owned()],
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    cfg.sanitize();
    let mut server = Server::bind(cfg).unwrap();
    let addr = server.local_addr().to_string();

    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    alice.connect(&addr, "AliceShot", 0x11).unwrap();
    bob.connect(&addr, "BobShot", 0x22).unwrap();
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

    alice
        .send_local_state(&PlayerState {
            pos: [10.0, 20.0, 30.0],
            ..PlayerState::default()
        })
        .unwrap();
    bob.send_local_state(&PlayerState {
        pos: [10.0, 30.0, 30.0],
        ..PlayerState::default()
    })
    .unwrap();
    for _ in 0..8 {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        thread::sleep(Duration::from_millis(5));
    }

    // 1. Miss shot claim -> exactly one `americasm:shotFired` event with hit=false, victimId=nil, count=1.
    let pistol_hash: u32 = 0x1b06_d571;
    alice
        .send_weapon_fire(&WeaponFireEvent {
            shooter_id: alice_id,
            shot_seq: 1,
            client_time_ms: 0,
            weapon_hash: pistol_hash,
            origin: [10.0, 20.0, 30.2],
            dir: [1.0, 0.0, 0.0],
            claimed_target: None,
            claimed_hit_pos: [0.0; 3],
            headshot: false,
        })
        .unwrap();

    assert!(
        pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            &mut logs,
            Duration::from_secs(2),
            |srv, _, _| bag_int(srv, "shot_events") == Some(1),
        ),
        "miss shot claim must emit americasm:shotFired"
    );
    // Pump briefly to ensure no duplicate event is emitted.
    for _ in 0..10 {
        server.step(Instant::now());
        let _ = alice.poll();
        let _ = bob.poll();
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(bag_int(&server, "shot_events"), Some(1));
    assert_eq!(bag_int(&server, "last_src"), Some(i64::from(alice_id.raw())));
    assert_eq!(
        bag_int(&server, "last_data_source"),
        Some(i64::from(alice_id.raw()))
    );
    assert_eq!(bag_int(&server, "last_weapon"), Some(i64::from(pistol_hash)));
    assert!((bag_float(&server, "last_x").unwrap() - 10.0).abs() < 0.01);
    assert!((bag_float(&server, "last_y").unwrap() - 20.0).abs() < 0.01);
    assert!((bag_float(&server, "last_z").unwrap() - 30.0).abs() < 0.01);
    assert_eq!(bag_bool(&server, "last_hit"), Some(false));
    assert_eq!(bag_bool(&server, "last_victim_nil"), Some(true));
    assert_eq!(bag_int(&server, "last_count"), Some(1));

    // 2. Validated hit shot claim -> exactly one more `americasm:shotFired` event with hit=true, victimId=bob_id, count=1.
    thread::sleep(Duration::from_millis(160));
    alice
        .send_weapon_fire(&WeaponFireEvent {
            shooter_id: alice_id,
            shot_seq: 2,
            client_time_ms: 0,
            weapon_hash: pistol_hash,
            origin: [10.0, 20.0, 30.2],
            dir: [0.0, 1.0, 0.0],
            claimed_target: Some(bob_id),
            claimed_hit_pos: [10.0, 30.0, 30.2],
            headshot: false,
        })
        .unwrap();

    assert!(
        pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            &mut logs,
            Duration::from_secs(2),
            |srv, _, _| bag_int(srv, "shot_events") == Some(2),
        ),
        "hit shot claim must emit americasm:shotFired"
    );
    assert_eq!(bag_int(&server, "shot_events"), Some(2));
    assert_eq!(bag_int(&server, "last_src"), Some(i64::from(alice_id.raw())));
    assert_eq!(bag_int(&server, "last_weapon"), Some(i64::from(pistol_hash)));
    assert_eq!(bag_bool(&server, "last_hit"), Some(true));
    assert_eq!(bag_bool(&server, "last_victim_nil"), Some(false));
    assert_eq!(bag_int(&server, "last_victim"), Some(i64::from(bob_id.raw())));
    assert_eq!(bag_int(&server, "last_count"), Some(1));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn full_auto_30_shots_per_sec_coalesces_to_at_most_10_events_per_sec_preserving_count() {
    let lua = r#"
local ev_count = 0
local total_shots = 0
local max_batch = 0

AddEventHandler("americasm:shotFired", function(src, data)
    ev_count = ev_count + 1
    total_shots = total_shots + data.count
    if data.count > max_batch then
        max_batch = data.count
    end
    GlobalState.shot_events = ev_count
    GlobalState.total_shots = total_shots
    GlobalState.max_batch = max_batch
end)
"#;
    let tmp_dir = make_temp_resource_dir("coalesce_30hz", lua);
    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        allow_loopback_admin: false,
        enable_anticheat: false,
        resources_dir: tmp_dir.join("resources"),
        ensured_resources: vec!["shot_listener".to_owned()],
        rate_limit: RateLimitPolicy {
            event_burst: 64.0,
            events_per_sec: 64.0,
            ..RateLimitPolicy::default()
        },
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    cfg.anticheat.enabled = false;
    cfg.sanitize();
    let mut server = Server::bind(cfg).unwrap();
    let addr = server.local_addr().to_string();

    let mut alice = ClientTransport::new();
    alice.connect(&addr, "AliceAuto", 0x33).unwrap();
    let mut logs = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    ));
    let alice_id = alice.local_player_id().unwrap();
    alice
        .send_local_state(&PlayerState {
            pos: [5.0, 5.0, 2.0],
            ..PlayerState::default()
        })
        .unwrap();
    for _ in 0..6 {
        server.step(Instant::now());
        let _ = alice.poll();
        thread::sleep(Duration::from_millis(5));
    }

    // Fire 30 shots over ~1.0 second (~33 ms cadence) using an SMG.
    let smg_hash: u32 = 0x1353_2244;
    let total_to_fire: u32 = 30;
    let start = Instant::now();
    for i in 0..total_to_fire {
        let target_time = start + Duration::from_millis(u64::from(i) * 33);
        while Instant::now() < target_time {
            server.step(Instant::now());
            let _ = alice.poll();
            thread::sleep(Duration::from_millis(2));
        }
        alice
            .send_weapon_fire(&WeaponFireEvent {
                shooter_id: alice_id,
                shot_seq: i + 1,
                client_time_ms: 0,
                weapon_hash: smg_hash,
                origin: [5.0, 5.0, 2.2],
                dir: [0.0, 1.0, 0.0],
                claimed_target: None,
                claimed_hit_pos: [0.0; 3],
                headshot: false,
            })
            .unwrap();
        server.step(Instant::now());
        let _ = alice.poll();
    }

    // Wait for trailing coalesced shots to flush cleanly.
    assert!(
        pump_until(
            &mut server,
            &mut [&mut alice],
            &mut logs,
            Duration::from_secs(2),
            |srv, _, _| bag_int(srv, "total_shots") == Some(i64::from(total_to_fire)),
        ),
        "all 30 shots must be accounted for via count (got {:?})",
        bag_int(&server, "total_shots")
    );

    let events = bag_int(&server, "shot_events").unwrap();
    let max_batch = bag_int(&server, "max_batch").unwrap();
    assert!(
        events <= 12,
        "30 shots/s over 1s must coalesce to <= ~10 events/s (got {events} events)"
    );
    assert!(
        max_batch >= 2,
        "coalesced rapid-fire events must report count >= 2 (got max_batch={max_batch})"
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn trailing_coalesced_shots_flush_on_disconnect_before_player_dropped() {
    let lua = r#"
local total_shots = 0
local shots_at_drop = -1

AddEventHandler("americasm:shotFired", function(src, data)
    total_shots = total_shots + data.count
    GlobalState.total_shots = total_shots
end)

AddEventHandler("playerDropped", function(src, reason)
    shots_at_drop = total_shots
    GlobalState.shots_at_drop = shots_at_drop
end)
"#;
    let tmp_dir = make_temp_resource_dir("disconnect_flush", lua);
    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        allow_loopback_admin: false,
        enable_anticheat: false,
        resources_dir: tmp_dir.join("resources"),
        ensured_resources: vec!["shot_listener".to_owned()],
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    cfg.anticheat.enabled = false;
    cfg.sanitize();
    let mut server = Server::bind(cfg).unwrap();
    let addr = server.local_addr().to_string();

    let mut alice = ClientTransport::new();
    alice.connect(&addr, "AliceLeave", 0x44).unwrap();
    let mut logs = vec![Vec::new()];
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_secs(2),
        |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
    ));
    let alice_id = alice.local_player_id().unwrap();
    alice
        .send_local_state(&PlayerState {
            pos: [1.0, 2.0, 3.0],
            ..PlayerState::default()
        })
        .unwrap();
    for _ in 0..6 {
        server.step(Instant::now());
        let _ = alice.poll();
        thread::sleep(Duration::from_millis(5));
    }

    // Fire 3 shots immediately in < 10 ms: shot 1 emits immediately, shots 2-3 buffer.
    for seq in 1..=3 {
        alice
            .send_weapon_fire(&WeaponFireEvent {
                shooter_id: alice_id,
                shot_seq: seq,
                client_time_ms: 0,
                weapon_hash: 0x1353_2244,
                origin: [1.0, 2.0, 3.2],
                dir: [0.0, 1.0, 0.0],
                claimed_target: None,
                claimed_hit_pos: [0.0; 3],
                headshot: false,
            })
            .unwrap();
    }
    // Pump briefly so the server processes all 3 WeaponFire packets (still well under 100 ms!).
    assert!(pump_until(
        &mut server,
        &mut [&mut alice],
        &mut logs,
        Duration::from_millis(60),
        |srv, _, _| bag_int(srv, "total_shots") == Some(1),
    ));
    // Kick immediately before the 100 ms coalescing window elapses.
    assert!(server.kick(alice_id, "disconnect flush test"));
    server.step(Instant::now());

    assert_eq!(
        bag_int(&server, "total_shots"),
        Some(3),
        "trailing buffered shots must flush on disconnect"
    );
    assert_eq!(
        bag_int(&server, "shots_at_drop"),
        Some(3),
        "trailing shots must flush BEFORE playerDropped fires"
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}
