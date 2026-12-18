//! `SetPlayerSpawnHold`, `SetPlayerInvincible` and `americasm:playerReady` on a live server.

use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::spawn_control::PLAYER_READY_EVENT;
use americasm_proto::{
    BagTarget, BagValue, ClientTransport, ConnectionStatus, PlayerId, PlayerState, WeaponFireEvent,
};
use americasm_server::{Server, ServerConfig};

const PISTOL: u32 = 0x1b06_d571;

fn pump(server: &mut Server, clients: &mut [&mut ClientTransport], ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        server.step(Instant::now());
        for c in clients.iter_mut() {
            let _ = c.poll();
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn pump_until(
    server: &mut Server,
    clients: &mut [&mut ClientTransport],
    mut done: impl FnMut(&Server) -> bool,
) -> bool {
    let secs = if std::env::var_os("CI").is_some() {
        8
    } else {
        2
    };
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        server.step(Instant::now());
        for c in clients.iter_mut() {
            let _ = c.poll();
        }
        if done(server) {
            return true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    false
}

fn global_int(server: &Server, key: &str) -> Option<i64> {
    match server.state_bags().get(BagTarget::Global, key) {
        Some(BagValue::Int(v)) => Some(*v),
        Some(BagValue::Float(v)) => Some(*v as i64),
        _ => None,
    }
}

fn global_bool(server: &Server, key: &str) -> Option<bool> {
    match server.state_bags().get(BagTarget::Global, key) {
        Some(BagValue::Bool(v)) => Some(*v),
        _ => None,
    }
}

fn server_with(tag: &str, lua: &str) -> (Server, std::path::PathBuf) {
    let tmp = std::env::temp_dir().join(format!(
        "americasm_spawn_control_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let res = tmp.join("resources").join("spawn_ctl");
    std::fs::create_dir_all(&res).unwrap();
    std::fs::write(
        res.join("resource.toml"),
        "[resource]\nname = \"spawn_ctl\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server.lua\"]\n",
    )
    .unwrap();
    std::fs::write(res.join("server.lua"), lua).unwrap();
    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        allow_loopback_admin: false,
        enable_anticheat: false,
        resources_dir: tmp.join("resources"),
        ensured_resources: vec!["spawn_ctl".to_owned()],
        ..ServerConfig::default()
    };
    cfg.sanitize();
    (Server::bind(cfg).unwrap(), tmp)
}

fn shoot(from: &mut ClientTransport, shooter: PlayerId, victim: PlayerId, seq: u32) {
    from.send_weapon_fire(&WeaponFireEvent {
        shooter_id: shooter,
        shot_seq: seq,
        client_time_ms: 0,
        weapon_hash: PISTOL,
        origin: [10.0, 20.0, 30.2],
        dir: [0.0, 1.0, 0.0],
        claimed_target: Some(victim),
        claimed_hit_pos: [10.0, 30.0, 30.2],
        headshot: false,
    })
    .unwrap();
}

#[test]
fn spawn_hold_blocks_hits_until_player_ready_releases_it() {
    let lua = r#"
local shots, ready = 0, 0
AddEventHandler("playerJoining", function()
    SetPlayerSpawnHold(source, true)
end)
AddEventHandler("americasm:shotFired", function(src, data)
    shots = shots + 1
    GlobalState.shots = shots
    GlobalState.last_hit = data.hit
end)
AddEventHandler("americasm:playerReady", function()
    ready = ready + 1
    GlobalState.ready = ready
    GlobalState.ready_src = source
    GlobalState.held_at_ready = IsPlayerSpawnHeld(source)
    SetPlayerSpawnHold(source, false)
end)
"#;
    let (mut server, tmp) = server_with("hold", lua);
    let addr = server.local_addr().to_string();
    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    alice.connect(&addr, "AliceHold", 0x31).unwrap();
    bob.connect(&addr, "BobHold", 0x32).unwrap();
    let mut both = [&mut alice, &mut bob];
    let connected = {
        let end = Instant::now() + Duration::from_secs(8);
        loop {
            server.step(Instant::now());
            for c in both.iter_mut() {
                let _ = c.poll();
            }
            if both
                .iter()
                .all(|c| c.status() == ConnectionStatus::Connected)
            {
                break true;
            }
            if Instant::now() > end {
                break false;
            }
            thread::sleep(Duration::from_millis(5));
        }
    };
    assert!(connected);
    let alice_id = both[0].local_player_id().unwrap();
    let bob_id = both[1].local_player_id().unwrap();
    for (c, y) in both.iter_mut().zip([20.0, 30.0]) {
        c.send_local_state(&PlayerState {
            pos: [10.0, y, 30.0],
            ..PlayerState::default()
        })
        .unwrap();
    }
    assert!(pump_until(&mut server, &mut both, |s| s
        .spawn_guard(bob_id)
        .held
        && s.spawn_guard(alice_id).held));

    // Held: a hit on Bob is refused (and Alice, held too, deals none).
    shoot(both[0], alice_id, bob_id, 1);
    assert!(pump_until(&mut server, &mut both, |s| global_int(
        s, "shots"
    ) == Some(1)));
    assert_eq!(global_bool(&server, "last_hit"), Some(false));

    // Bob's client says it is in: resources hear it once, with `source`, and release him.
    let payload = americasm_scripting::encode_script_args(&[]).unwrap();
    both[1]
        .send_script_event(PLAYER_READY_EVENT, &payload)
        .unwrap();
    both[1]
        .send_script_event(PLAYER_READY_EVENT, &payload)
        .unwrap();
    assert!(
        pump_until(&mut server, &mut both, |s| !s.spawn_guard(bob_id).held),
        "playerReady did not release the hold"
    );
    pump(&mut server, &mut both, 150);
    assert_eq!(global_int(&server, "ready"), Some(1));
    assert_eq!(
        global_int(&server, "ready_src"),
        Some(i64::from(bob_id.raw()))
    );
    assert_eq!(global_bool(&server, "held_at_ready"), Some(true));

    // Alice is still held, so she deals no damage; once she is ready too, the hit lands.
    thread::sleep(Duration::from_millis(160));
    shoot(both[0], alice_id, bob_id, 2);
    assert!(pump_until(&mut server, &mut both, |s| global_int(
        s, "shots"
    ) == Some(2)));
    assert_eq!(global_bool(&server, "last_hit"), Some(false));
    both[0]
        .send_script_event(PLAYER_READY_EVENT, &payload)
        .unwrap();
    assert!(pump_until(&mut server, &mut both, |s| !s
        .spawn_guard(alice_id)
        .held));
    thread::sleep(Duration::from_millis(160));
    shoot(both[0], alice_id, bob_id, 3);
    assert!(pump_until(&mut server, &mut both, |s| global_int(
        s, "shots"
    ) == Some(3)));
    assert_eq!(global_bool(&server, "last_hit"), Some(true));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn invincible_player_takes_no_hits_until_turned_off() {
    let lua = r#"
local shots = 0
AddEventHandler("americasm:shotFired", function(src, data)
    shots = shots + 1
    GlobalState.shots = shots
    GlobalState.last_hit = data.hit
end)
AddEventHandler("playerJoining", function()
    if GetPlayersCount() == 2 then
        for _, id in ipairs(GetPlayers()) do
            SetPlayerInvincible(tonumber(id), true)
        end
    end
end)
"#;
    let (mut server, tmp) = server_with("inv", lua);
    let addr = server.local_addr().to_string();
    let mut alice = ClientTransport::new();
    let mut bob = ClientTransport::new();
    alice.connect(&addr, "AliceInv", 0x41).unwrap();
    bob.connect(&addr, "BobInv", 0x42).unwrap();
    let mut both = [&mut alice, &mut bob];
    let end = Instant::now() + Duration::from_secs(8);
    while !both
        .iter()
        .all(|c| c.status() == ConnectionStatus::Connected)
    {
        assert!(Instant::now() < end, "clients did not connect");
        server.step(Instant::now());
        for c in both.iter_mut() {
            let _ = c.poll();
        }
        thread::sleep(Duration::from_millis(5));
    }
    let alice_id = both[0].local_player_id().unwrap();
    let bob_id = both[1].local_player_id().unwrap();
    for (c, y) in both.iter_mut().zip([20.0, 30.0]) {
        c.send_local_state(&PlayerState {
            pos: [10.0, y, 30.0],
            ..PlayerState::default()
        })
        .unwrap();
    }
    assert!(pump_until(&mut server, &mut both, |s| s
        .spawn_guard(bob_id)
        .takes_no_damage()));
    // Invincible is not held: Alice may still shoot, Bob takes nothing.
    assert!(!server.spawn_guard(alice_id).held);
    shoot(both[0], alice_id, bob_id, 1);
    assert!(pump_until(&mut server, &mut both, |s| global_int(
        s, "shots"
    ) == Some(1)));
    assert_eq!(global_bool(&server, "last_hit"), Some(false));

    let _ = std::fs::remove_dir_all(&tmp);
}
