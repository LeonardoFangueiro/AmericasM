//! Integration tests for T-022: Server-authoritative weapon drops & pickups.
//!
//! Covers:
//! - Simultaneous `E` pickup arbitration race (2 players -> exactly 1 winner, 0 duplicates)
//! - `disable_sp_economy` ownership enforcement + 1.5 m pickup distance check
//! - Late joiner receiving full active ground-drop list
//! - Drop expiry despawning cleanly for all peers and late joiners
//! - Configurable drop-on-death (`drop_weapon_on_death = true` vs `false`)
//! - Cancellable script events `OnWeaponDrop` and `OnWeaponPickup` (+ post hooks)

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::game_weapons::DEFAULT_PISTOL_ITEM;
use americasm_proto::{
    BagTarget, BagValue, ClientEvent, ClientTransport, ConnectionStatus, EVENT_WEAPON_DROP_REMOVE,
    EVENT_WEAPON_DROP_REQUEST, EVENT_WEAPON_DROP_SPAWN, EVENT_WEAPON_DROP_SYNC,
    EVENT_WEAPON_PICKUP_DENIED, EVENT_WEAPON_PICKUP_REQUEST, PlayerDied, PlayerId, PlayerIdentity,
    PlayerState, WeaponDrop, WeaponDropRemove, WeaponDropRemoveReason, WeaponDropRequest,
    WeaponDropSyncChunk, WeaponFireEvent, WeaponPickupDenied, WeaponPickupDeniedReason,
    WeaponPickupRequest, player_flags,
};
use americasm_server::{Server, ServerCommand, ServerConfig};

mod common;

fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_t022_{}_{}_{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = fs::create_dir_all(&dir);
    dir
}

fn connect_client(server: &mut Server, addr: SocketAddr, nick: &str) -> (ClientTransport, PlayerId) {
    let mut client = ClientTransport::new();
    client.set_identity(PlayerIdentity::generate().expect("identity"));
    client
        .connect(&addr.to_string(), nick, 0x1001)
        .expect("connect");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut settled_at = None;
    while Instant::now() < deadline {
        server.step(Instant::now());
        let _ = client.poll();
        if client.status() == ConnectionStatus::Connected && settled_at.is_none() {
            settled_at = Some(Instant::now());
        }
        if settled_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(80)) {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(client.status(), ConnectionStatus::Connected, "{nick} connect");
    let pid = client.local_player_id().expect("local player id");
    (client, pid)
}

fn step_and_drain(
    server: &mut Server,
    clients: &mut [&mut ClientTransport],
    duration: Duration,
    now_override: Option<Instant>,
) -> Vec<Vec<ClientEvent>> {
    let mut collected: Vec<Vec<ClientEvent>> = vec![Vec::new(); clients.len()];
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        server.step(now_override.unwrap_or_else(Instant::now));
        for (idx, c) in clients.iter_mut().enumerate() {
            let out = c.poll();
            collected[idx].extend(out.events);
        }
        thread::sleep(Duration::from_millis(2));
    }
    collected
}

/// Upper bound for a wait on something that must arrive. A wait that succeeds returns the moment
/// its condition holds; the bound only stops a broken build from hanging the test.
const WAIT_CAP: Duration = Duration::from_secs(20);

/// Steps the server (at `now_override`, else the real clock) and polls every client, collecting
/// their events, until `done` holds for what was collected or `WAIT_CAP` passes. Use it instead of
/// [`step_and_drain`] when the test waits for an event: it does not guess how long the round trip
/// takes. Returns the collected events and whether `done` held.
fn step_until(
    server: &mut Server,
    clients: &mut [&mut ClientTransport],
    now_override: Option<Instant>,
    mut done: impl FnMut(&[Vec<ClientEvent>]) -> bool,
) -> (Vec<Vec<ClientEvent>>, bool) {
    let mut collected: Vec<Vec<ClientEvent>> = vec![Vec::new(); clients.len()];
    let deadline = Instant::now() + WAIT_CAP;
    while Instant::now() < deadline {
        server.step(now_override.unwrap_or_else(Instant::now));
        for (idx, c) in clients.iter_mut().enumerate() {
            collected[idx].extend(c.poll().events);
        }
        if done(&collected) {
            return (collected, true);
        }
        thread::sleep(Duration::from_millis(2));
    }
    (collected, false)
}

fn place_player(client: &mut ClientTransport, pid: PlayerId, pos: [f32; 3], weapon_hash: u32) {
    client
        .send_local_state(&PlayerState {
            player_id: pid,
            pos,
            weapon_hash,
            ..PlayerState::default()
        })
        .expect("send local state");
}

fn grant_weapon(server: &mut Server, pid: PlayerId, hash: u32) {
    let cmd = ServerCommand::parse(&format!("giveweapon {} 0x{:08x}", pid.raw(), hash))
        .expect("parse giveweapon")
        .expect("cmd");
    let (out, _) = server.execute_command(cmd);
    assert!(out.contains("Granted weapon"), "giveweapon output: {out}");
}

fn extract_spawns(events: &[ClientEvent]) -> Vec<WeaponDrop> {
    events
        .iter()
        .filter_map(|ev| match ev {
            ClientEvent::NetEvent { name, payload, .. } if name == EVENT_WEAPON_DROP_SPAWN => {
                WeaponDrop::decode(payload)
            }
            _ => None,
        })
        .collect()
}

fn extract_removes(events: &[ClientEvent]) -> Vec<WeaponDropRemove> {
    events
        .iter()
        .filter_map(|ev| match ev {
            ClientEvent::NetEvent { name, payload, .. } if name == EVENT_WEAPON_DROP_REMOVE => {
                WeaponDropRemove::decode(payload)
            }
            _ => None,
        })
        .collect()
}

fn extract_sync_drops(events: &[ClientEvent]) -> Vec<WeaponDrop> {
    let mut out = Vec::new();
    for ev in events {
        if let ClientEvent::NetEvent { name, payload, .. } = ev
            && name == EVENT_WEAPON_DROP_SYNC
            && let Some(chunk) = WeaponDropSyncChunk::decode(payload)
        {
            if chunk.clear_existing {
                out.clear();
            }
            out.extend(chunk.drops);
        }
    }
    out
}

fn count_give_weapon(events: &[ClientEvent], hash: u32) -> usize {
    events
        .iter()
        .filter(|ev| match ev {
            ClientEvent::NetEvent { name, payload, .. } if name == "combat:give_weapon" => {
                americasm_scripting::decode_script_args(payload)
                    .ok()
                    .and_then(|a| match a.first() {
                        Some(americasm_scripting::ScriptValue::Int(h)) => {
                            Some((*h as u32) == hash)
                        }
                        _ => None,
                    })
                    .unwrap_or(false)
            }
            _ => false,
        })
        .count()
}

fn count_remove_weapon(events: &[ClientEvent], hash: u32) -> usize {
    events
        .iter()
        .filter(|ev| match ev {
            ClientEvent::NetEvent { name, payload, .. } if name == "combat:remove_weapon" => {
                americasm_scripting::decode_script_args(payload)
                    .ok()
                    .and_then(|a| match a.first() {
                        Some(americasm_scripting::ScriptValue::Int(h)) => {
                            Some((*h as u32) == hash)
                        }
                        _ => None,
                    })
                    .unwrap_or(false)
            }
            _ => false,
        })
        .count()
}

#[test]
fn t022_simultaneous_pickup_race_has_single_winner_and_zero_duplicates() {
    let tmp = unique_temp_dir("race");
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: tmp.join("resources"),
        characters_path: Some(tmp.join("characters.json")),
        economy_path: Some(tmp.join("economy.json")),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        disable_sp_economy: true,
        builtin_character_creator: false,
        ..ServerConfig::default()
    })
    .expect("bind");
    let addr = server.local_addr();

    let (mut alice, alice_id) = connect_client(&mut server, addr, "Alice");
    let (mut bob, bob_id) = connect_client(&mut server, addr, "Bob");
    let (mut carol, carol_id) = connect_client(&mut server, addr, "Carol");

    // Grant pistol to Alice and place all three players within 1.0 m of each other.
    grant_weapon(&mut server, alice_id, DEFAULT_PISTOL_ITEM);
    place_player(&mut alice, alice_id, [100.0, 200.0, 10.0], DEFAULT_PISTOL_ITEM);
    place_player(&mut bob, bob_id, [100.8, 200.0, 10.0], 0);
    place_player(&mut carol, carol_id, [99.4, 200.0, 10.0], 0);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob, &mut carol],
        Duration::from_millis(120),
        None,
    );

    // Alice drops her pistol with 36 ammo and 2 attachments.
    let drop_req = WeaponDropRequest {
        weapon_hash: DEFAULT_PISTOL_ITEM,
        ammo: 36,
        attachments: vec![0xAA01, 0xBB02],
    };
    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &drop_req.encode())
        .expect("send drop req");
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob, &mut carol],
        Duration::from_millis(160),
        None,
    );

    assert_eq!(
        count_remove_weapon(&evs[0], DEFAULT_PISTOL_ITEM),
        1,
        "Alice must have weapon revoked on drop"
    );
    let alice_spawns = extract_spawns(&evs[0]);
    let bob_spawns = extract_spawns(&evs[1]);
    let carol_spawns = extract_spawns(&evs[2]);
    assert_eq!(alice_spawns.len(), 1, "Alice must see drop spawn");
    assert_eq!(bob_spawns.len(), 1, "Bob must see drop spawn");
    assert_eq!(carol_spawns.len(), 1, "Carol must see drop spawn");
    let drop = &bob_spawns[0];
    assert_eq!(drop.weapon_hash, DEFAULT_PISTOL_ITEM);
    assert_eq!(drop.ammo, 36);
    // Fix #1: client-fabricated attachments are never minted by the server.
    assert!(drop.attachments.is_empty());
    assert_eq!(drop.owner, alice_id);

    // Bob and Carol BOTH press E simultaneously in the exact same tick!
    let pickup_wire = WeaponPickupRequest { drop_id: drop.id }.encode();
    bob.send_net_event(EVENT_WEAPON_PICKUP_REQUEST, &pickup_wire)
        .expect("bob pickup");
    carol
        .send_net_event(EVENT_WEAPON_PICKUP_REQUEST, &pickup_wire)
        .expect("carol pickup");
    let race_evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob, &mut carol],
        Duration::from_millis(180),
        None,
    );

    let bob_won = count_give_weapon(&race_evs[1], DEFAULT_PISTOL_ITEM);
    let carol_won = count_give_weapon(&race_evs[2], DEFAULT_PISTOL_ITEM);
    assert_eq!(
        bob_won + carol_won,
        1,
        "exactly one player must win simultaneous pickup (bob={bob_won}, carol={carol_won})"
    );

    let expected_winner = if bob_won == 1 { bob_id } else { carol_id };
    for (idx, who) in [(0, "Alice"), (1, "Bob"), (2, "Carol")] {
        let rems = extract_removes(&race_evs[idx]);
        assert_eq!(rems.len(), 1, "{who} must receive WeaponDropRemove");
        assert_eq!(rems[0].drop_id, drop.id);
        assert_eq!(rems[0].reason, WeaponDropRemoveReason::PickedUp);
        assert_eq!(rems[0].picker_id, expected_winner);
    }

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t022_disable_sp_economy_ownership_and_range_enforced() {
    let tmp = unique_temp_dir("econ_range");
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: tmp.join("resources"),
        characters_path: Some(tmp.join("characters.json")),
        economy_path: Some(tmp.join("economy.json")),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        disable_sp_economy: true,
        builtin_character_creator: false,
        ..ServerConfig::default()
    })
    .expect("bind");
    let addr = server.local_addr();

    let (mut alice, alice_id) = connect_client(&mut server, addr, "Alice");
    let (mut bob, bob_id) = connect_client(&mut server, addr, "Bob");
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    place_player(&mut bob, bob_id, [15.0, 20.0, 5.0], 0); // 5.0 m away (> 1.5 m)
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(120),
        None,
    );

    // 1. Alice does NOT own the pistol yet -> drop MUST be rejected under disable_sp_economy = true.
    let drop_req = WeaponDropRequest {
        weapon_hash: DEFAULT_PISTOL_ITEM,
        ammo: 24,
        attachments: Vec::new(),
    };
    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &drop_req.encode())
        .expect("send unowned drop");
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(140),
        None,
    );
    assert!(
        extract_spawns(&evs[0]).is_empty(),
        "unowned weapon drop must be rejected when disable_sp_economy = true"
    );

    // 2. Grant GTA alias 0x1B06D571 (maps to DEFAULT_PISTOL_ITEM) and equip it -> Alice can now drop it!
    grant_weapon(&mut server, alice_id, 0x1B06_D571);
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(80),
        None,
    );
    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &drop_req.encode())
        .expect("send owned drop");
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(160),
        None,
    );
    let spawns = extract_spawns(&evs[1]);
    assert_eq!(spawns.len(), 1, "owned weapon drop must spawn");
    let drop_id = spawns[0].id;

    // 3. Alice cannot drop a second copy (ownership was revoked!).
    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &drop_req.encode())
        .expect("second drop");
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(120),
        None,
    );
    assert!(
        extract_spawns(&evs[0]).is_empty(),
        "second drop of already-revoked weapon must be rejected"
    );

    // 4. Bob is 5.0 m away (> 1.5 m) -> pickup MUST be rejected.
    bob.send_net_event(
        EVENT_WEAPON_PICKUP_REQUEST,
        &WeaponPickupRequest { drop_id }.encode(),
    )
    .expect("far pickup");
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(140),
        None,
    );
    assert_eq!(count_give_weapon(&evs[1], DEFAULT_PISTOL_ITEM), 0);
    assert!(extract_removes(&evs[1]).is_empty());

    // 5. Bob walks to 1.2 m away -> pickup succeeds!
    place_player(&mut bob, bob_id, [11.2, 20.0, 5.0], 0);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(100),
        None,
    );
    bob.send_net_event(
        EVENT_WEAPON_PICKUP_REQUEST,
        &WeaponPickupRequest { drop_id }.encode(),
    )
    .expect("near pickup");
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(160),
        None,
    );
    assert_eq!(count_give_weapon(&evs[1], DEFAULT_PISTOL_ITEM), 1);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t022_late_joiner_receives_active_ground_drop_list_and_expired_drops_despawn() {
    let tmp = unique_temp_dir("late_join_expiry");
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: tmp.join("resources"),
        characters_path: Some(tmp.join("characters.json")),
        economy_path: Some(tmp.join("economy.json")),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        disable_sp_economy: false,
        // Long enough that no real delay in this test can expire the drops by itself; the
        // expiry is driven by the server clock further down.
        weapon_drop_expiry_secs: 60,
        builtin_character_creator: false,
        ..ServerConfig::default()
    })
    .expect("bind");
    let addr = server.local_addr();

    let (mut alice, alice_id) = connect_client(&mut server, addr, "Alice");
    place_player(&mut alice, alice_id, [50.0, 60.0, 12.0], DEFAULT_PISTOL_ITEM);
    let _ = step_and_drain(&mut server, &mut [&mut alice], Duration::from_millis(100), None);

    // Alice drops pistol, then switches to Kozlov KZ-59 rifle and drops it too.
    let r1 = WeaponDropRequest {
        weapon_hash: DEFAULT_PISTOL_ITEM,
        ammo: 30,
        attachments: vec![0x11],
    };
    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &r1.encode())
        .unwrap();
    let (evs1, _) = step_until(&mut server, &mut [&mut alice], None, |evs| {
        !extract_spawns(&evs[0]).is_empty()
    });
    let mut spawns = extract_spawns(&evs1[0]);

    place_player(&mut alice, alice_id, [50.0, 60.0, 12.0], 0x5DD5_E66D);
    let _ = step_and_drain(&mut server, &mut [&mut alice], Duration::from_millis(80), None);
    let r2 = WeaponDropRequest {
        weapon_hash: 0x5DD5_E66D, // Kozlov KZ-59 rifle
        ammo: 90,
        attachments: vec![0x22, 0x33],
    };
    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &r2.encode())
        .unwrap();
    let (evs2, _) = step_until(&mut server, &mut [&mut alice], None, |evs| {
        !extract_spawns(&evs[0]).is_empty()
    });
    spawns.extend(extract_spawns(&evs2[0]));
    assert_eq!(spawns.len(), 2, "two drops must spawn");

    // Late joiner Dave connects AFTER both drops exist -> must receive sync list with both drops!
    let mut dave = ClientTransport::new();
    dave.set_identity(PlayerIdentity::generate().unwrap());
    dave.connect(&addr.to_string(), "Dave", 0x1001).unwrap();
    // The ground list reaches the joiner some steps after it is connected: wait for it.
    let (dave_events, _) = step_until(&mut server, &mut [&mut alice, &mut dave], None, |evs| {
        extract_sync_drops(&evs[1]).len() >= 2
    });
    let dave_events = &dave_events[1];
    let synced = extract_sync_drops(dave_events);
    assert_eq!(
        synced.len(),
        2,
        "late joiner must receive both active ground drops"
    );
    assert_eq!(synced[0].weapon_hash, DEFAULT_PISTOL_ITEM);
    assert_eq!(synced[0].ammo, 30);
    assert_eq!(synced[1].weapon_hash, 0x5DD5_E66D);
    assert_eq!(synced[1].ammo, 90);
    assert!(synced[1].attachments.is_empty());

    // Advance server clock past the 60 s expiry -> both drops must despawn cleanly for Alice & Dave!
    let future = Instant::now() + Duration::from_secs(70);
    let (exp_evs, _) = step_until(
        &mut server,
        &mut [&mut alice, &mut dave],
        Some(future),
        |evs| extract_removes(&evs[0]).len() >= 2 && extract_removes(&evs[1]).len() >= 2,
    );
    for (idx, who) in [(0, "Alice"), (1, "Dave")] {
        let rems = extract_removes(&exp_evs[idx]);
        assert_eq!(rems.len(), 2, "{who} must receive 2 expiry despawns");
        assert!(
            rems.iter()
                .all(|r| r.reason == WeaponDropRemoveReason::Expired)
        );
    }

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t022_drop_on_death_respects_config_switch() {
    for drop_on_death in [true, false] {
        let tmp = unique_temp_dir(if drop_on_death { "death_on" } else { "death_off" });
        let mut server = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            tick_rate_hz: 50,
            resources_dir: tmp.join("resources"),
            characters_path: Some(tmp.join("characters.json")),
            economy_path: Some(tmp.join("economy.json")),
            pcap_dir: tmp.join("netdumps"),
            backup_dir: tmp.join("backups"),
            disable_sp_economy: true,
            drop_weapon_on_death: drop_on_death,
            builtin_character_creator: false,
            ..ServerConfig::default()
        })
        .expect("bind");
        let addr = server.local_addr();

        let (mut alice, alice_id) = connect_client(&mut server, addr, "Alice");
        let (mut bob, bob_id) = connect_client(&mut server, addr, "Bob");
        grant_weapon(&mut server, alice_id, DEFAULT_PISTOL_ITEM);
        place_player(&mut alice, alice_id, [30.0, 40.0, 15.0], DEFAULT_PISTOL_ITEM);
        place_player(&mut bob, bob_id, [32.0, 40.0, 15.0], 0);
        let _ = step_and_drain(
            &mut server,
            &mut [&mut alice, &mut bob],
            Duration::from_millis(120),
            None,
        );

        alice
            .send_player_died(&PlayerDied {
                player_id: alice_id,
                killer_id: None,
                weapon_hash: 0,
                pos: [30.0, 40.0, 15.0],
            })
            .expect("send death");
        let evs = step_and_drain(
            &mut server,
            &mut [&mut alice, &mut bob],
            Duration::from_millis(180),
            None,
        );
        let spawns = extract_spawns(&evs[1]);
        if drop_on_death {
            assert_eq!(
                spawns.len(),
                1,
                "drop_weapon_on_death = true must drop held weapon on death"
            );
            assert_eq!(spawns[0].weapon_hash, DEFAULT_PISTOL_ITEM);
            assert_eq!(spawns[0].owner, alice_id);
        } else {
            assert!(
                spawns.is_empty(),
                "drop_weapon_on_death = false must NOT drop held weapon on death"
            );
        }

        let _ = fs::remove_dir_all(&tmp);
    }
}

#[test]
fn t022_script_events_and_cancel_event_gate_drop_and_pickup() {
    let tmp = unique_temp_dir("script_cancel");
    let res_dir = tmp.join("resources");
    let mod_dir = res_dir.join("drop-guard");
    fs::create_dir_all(&mod_dir).unwrap();
    fs::write(
        mod_dir.join("resource.toml"),
        "[resource]\nname = \"drop-guard\"\nversion = \"1.0.0\"\napi_version = 2\n\n[scripts]\nserver = [\"server.lua\"]\n",
    )
    .unwrap();
    fs::write(
        mod_dir.join("server.lua"),
        r#"
local blockDrop = true
local blockPickup = true

RegisterCommand("allow_drop", function()
    blockDrop = false
end, false)

RegisterCommand("allow_pickup", function()
    blockPickup = false
end, false)

AddEventHandler("OnWeaponDrop", function(playerId, data)
    GlobalState.last_drop_hook_player = playerId
    GlobalState.last_drop_hook_weapon = data.weaponHash
    GlobalState.last_drop_hook_reason = data.reason
    if blockDrop then
        CancelEvent()
    end
end)

AddEventHandler("weaponDropped", function(playerId, data)
    GlobalState.committed_drop_id = data.dropId
end)

AddEventHandler("OnWeaponPickup", function(playerId, data)
    GlobalState.last_pickup_hook_player = playerId
    GlobalState.last_pickup_hook_drop = data.dropId
    if blockPickup then
        CancelEvent()
    end
end)

AddEventHandler("weaponPickedUp", function(playerId, data)
    GlobalState.committed_pickup_player = playerId
    GlobalState.committed_pickup_drop = data.dropId
end)
"#,
    )
    .unwrap();

    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: res_dir,
        ensured_resources: vec!["drop-guard".to_owned()],
        characters_path: Some(tmp.join("characters.json")),
        economy_path: Some(tmp.join("economy.json")),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        disable_sp_economy: true,
        builtin_character_creator: false,
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    })
    .expect("bind");
    let addr = server.local_addr();

    let (mut alice, alice_id) = connect_client(&mut server, addr, "Alice");
    let (mut bob, bob_id) = connect_client(&mut server, addr, "Bob");
    grant_weapon(&mut server, alice_id, DEFAULT_PISTOL_ITEM);
    place_player(&mut alice, alice_id, [10.0, 10.0, 5.0], DEFAULT_PISTOL_ITEM);
    place_player(&mut bob, bob_id, [10.5, 10.0, 5.0], 0);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(120),
        None,
    );

    // 1. OnWeaponDrop calls CancelEvent() -> drop blocked, Alice keeps weapon!
    let drop_req = WeaponDropRequest {
        weapon_hash: DEFAULT_PISTOL_ITEM,
        ammo: 40,
        attachments: vec![0x7777],
    };
    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &drop_req.encode())
        .unwrap();
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(160),
        None,
    );
    assert!(
        extract_spawns(&evs[1]).is_empty(),
        "canceled OnWeaponDrop must prevent spawn"
    );
    assert_eq!(
        count_remove_weapon(&evs[0], DEFAULT_PISTOL_ITEM),
        0,
        "canceled OnWeaponDrop must NOT revoke weapon"
    );
    assert_eq!(
        bob.state_bags().get(BagTarget::Global, "last_drop_hook_reason"),
        Some(&BagValue::Str("drop".to_owned()))
    );

    // 2. Allow drop -> Alice drops weapon -> weaponDropped fires!
    assert_eq!(
        server.dispatch_player_command(PlayerId::SERVER, "allow_drop", &[], "/allow_drop"),
        Ok(true)
    );
    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &drop_req.encode())
        .unwrap();
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(160),
        None,
    );
    let spawns = extract_spawns(&evs[1]);
    assert_eq!(spawns.len(), 1, "allowed OnWeaponDrop must spawn");
    let drop_id = spawns[0].id;
    assert_eq!(
        bob.state_bags().get(BagTarget::Global, "committed_drop_id"),
        Some(&BagValue::Int(i64::from(drop_id)))
    );

    // 3. OnWeaponPickup calls CancelEvent() -> drop stays on ground, Bob does NOT receive weapon!
    let pickup_wire = WeaponPickupRequest { drop_id }.encode();
    bob.send_net_event(EVENT_WEAPON_PICKUP_REQUEST, &pickup_wire)
        .unwrap();
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(160),
        None,
    );
    assert_eq!(
        count_give_weapon(&evs[1], DEFAULT_PISTOL_ITEM),
        0,
        "canceled OnWeaponPickup must not grant weapon"
    );
    assert!(
        extract_removes(&evs[1]).is_empty(),
        "canceled OnWeaponPickup must keep drop on ground"
    );

    // 4. Allow pickup -> Bob picks up the still-present drop -> weaponPickedUp fires!
    assert_eq!(
        server.dispatch_player_command(PlayerId::SERVER, "allow_pickup", &[], "/allow_pickup"),
        Ok(true)
    );
    bob.send_net_event(EVENT_WEAPON_PICKUP_REQUEST, &pickup_wire)
        .unwrap();
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(160),
        None,
    );
    assert_eq!(count_give_weapon(&evs[1], DEFAULT_PISTOL_ITEM), 1);
    assert_eq!(extract_removes(&evs[1]).len(), 1);
    assert_eq!(
        bob.state_bags()
            .get(BagTarget::Global, "committed_pickup_player"),
        Some(&BagValue::Int(i64::from(bob_id.raw())))
    );
    assert_eq!(
        bob.state_bags()
            .get(BagTarget::Global, "committed_pickup_drop"),
        Some(&BagValue::Int(i64::from(drop_id)))
    );

    let _ = fs::remove_dir_all(&tmp);
}

fn extract_give_weapon_ammo(events: &[ClientEvent], hash: u32) -> Vec<i64> {
    events
        .iter()
        .filter_map(|ev| match ev {
            ClientEvent::NetEvent { name, payload, .. } if name == "combat:give_weapon" => {
                let args = americasm_scripting::decode_script_args(payload).ok()?;
                match (args.first(), args.get(1)) {
                    (
                        Some(americasm_scripting::ScriptValue::Int(h)),
                        Some(americasm_scripting::ScriptValue::Int(ammo)),
                    ) if (*h as u32) == hash => Some(*ammo),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect()
}

/// Regression test for Fix #1:
/// Drop handler MUST require `req.weapon_hash == latest_state.weapon_hash`, ignore client-inflated
/// ammo (`9999`), and NEVER mint attachments the player does not have.
#[test]
fn t022_fix1_drop_rejects_unheld_weapon_and_strips_client_ammo_and_attachments() {
    let tmp = unique_temp_dir("fix1_trust");
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: tmp.join("resources"),
        characters_path: Some(tmp.join("characters.json")),
        economy_path: Some(tmp.join("economy.json")),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        disable_sp_economy: false,
        builtin_character_creator: false,
        ..ServerConfig::default()
    })
    .expect("bind");
    let addr = server.local_addr();

    let (mut alice, alice_id) = connect_client(&mut server, addr, "Alice");
    // Alice is holding ONLY DEFAULT_PISTOL_ITEM.
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    let _ = step_and_drain(&mut server, &mut [&mut alice], Duration::from_millis(120), None);

    // 1a. Client claims to drop a rifle (0x5DD5_E66D) it is NOT holding -> MUST be rejected.
    let spoofed_hash_req = WeaponDropRequest {
        weapon_hash: 0x5DD5_E66D,
        ammo: 9999,
        attachments: vec![0xAA01, 0xBB02],
    };
    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &spoofed_hash_req.encode())
        .expect("send unheld weapon drop");
    let evs = step_and_drain(&mut server, &mut [&mut alice], Duration::from_millis(140), None);
    assert!(
        extract_spawns(&evs[0]).is_empty(),
        "server must reject dropping a weapon hash that does not match latest_state.weapon_hash"
    );

    // 1b. Client drops the actually held pistol, claiming 9999 ammo & fabricated attachments ->
    // server must cap/derive ammo server-side and strip unowned attachments.
    let inflated_req = WeaponDropRequest {
        weapon_hash: DEFAULT_PISTOL_ITEM,
        ammo: 9999,
        attachments: vec![0xAA01, 0xBB02],
    };
    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &inflated_req.encode())
        .expect("send inflated drop");
    let evs = step_and_drain(&mut server, &mut [&mut alice], Duration::from_millis(160), None);
    let spawns = extract_spawns(&evs[0]);
    assert_eq!(spawns.len(), 1, "valid held weapon drop should spawn");
    assert!(
        spawns[0].ammo <= 180,
        "server must not trust client-inflated ammo (got {})",
        spawns[0].ammo
    );
    assert!(
        spawns[0].attachments.is_empty(),
        "server must not mint client-supplied attachments (got {:?})",
        spawns[0].attachments
    );

    let _ = fs::remove_dir_all(&tmp);
}

/// Regression test for Fix #2:
/// When `disable_sp_economy = false`, picking up a ground drop must give the weapon in-session
/// WITHOUT writing a permanent economy grant (`economy.json` must remain untouched).
#[test]
fn t022_fix2_pickup_with_economy_disabled_does_not_permanently_grant_in_economy() {
    let tmp = unique_temp_dir("fix2_econ_off");
    let econ_path = tmp.join("economy.json");
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: tmp.join("resources"),
        characters_path: Some(tmp.join("characters.json")),
        economy_path: Some(econ_path.clone()),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        disable_sp_economy: false,
        builtin_character_creator: false,
        ..ServerConfig::default()
    })
    .expect("bind");
    let addr = server.local_addr();

    let (mut alice, alice_id) = connect_client(&mut server, addr, "Alice");
    let (mut bob, bob_id) = connect_client(&mut server, addr, "Bob");
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    place_player(&mut bob, bob_id, [10.5, 20.0, 5.0], 0);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(120),
        None,
    );

    let drop_req = WeaponDropRequest {
        weapon_hash: DEFAULT_PISTOL_ITEM,
        ammo: 24,
        attachments: Vec::new(),
    };
    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &drop_req.encode())
        .unwrap();
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(160),
        None,
    );
    let drop_id = extract_spawns(&evs[1])[0].id;

    bob.send_net_event(
        EVENT_WEAPON_PICKUP_REQUEST,
        &WeaponPickupRequest { drop_id }.encode(),
    )
    .unwrap();
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(160),
        None,
    );
    assert_eq!(
        count_give_weapon(&evs[1], DEFAULT_PISTOL_ITEM),
        1,
        "Bob must still receive in-session combat:give_weapon"
    );

    // Persisted economy store must NOT have permanently granted DEFAULT_PISTOL_ITEM to Bob.
    let econ_raw = fs::read_to_string(&econ_path).unwrap_or_default();
    let pistol_dec = DEFAULT_PISTOL_ITEM.to_string();
    assert!(
        !econ_raw.contains(&pistol_dec),
        "pickup with disable_sp_economy = false must NOT write a permanent economy grant (economy.json={econ_raw})"
    );

    let _ = fs::remove_dir_all(&tmp);
}

/// Regression test for Fix #3:
/// With `disable_sp_economy = true`, dropping an owned pistol with client-reported `9999` ammo
/// and picking it back up must NOT mint ammo; ground ammo must come from server-tracked ammo
/// (and decrease as shots are fired).
#[test]
fn t022_fix3_economy_on_prevents_ammo_minting_on_drop_and_pickup() {
    let tmp = unique_temp_dir("fix3_ammo_mint");
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: tmp.join("resources"),
        characters_path: Some(tmp.join("characters.json")),
        economy_path: Some(tmp.join("economy.json")),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        disable_sp_economy: true,
        builtin_character_creator: false,
        ..ServerConfig::default()
    })
    .expect("bind");
    let addr = server.local_addr();

    let (mut alice, alice_id) = connect_client(&mut server, addr, "Alice");
    grant_weapon(&mut server, alice_id, DEFAULT_PISTOL_ITEM);
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    let _ = step_and_drain(&mut server, &mut [&mut alice], Duration::from_millis(120), None);

    // Drop owned pistol claiming 9999 ammo -> server must use server-tracked ammo, never 9999.
    let mint_req = WeaponDropRequest {
        weapon_hash: DEFAULT_PISTOL_ITEM,
        ammo: 9999,
        attachments: Vec::new(),
    };
    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &mint_req.encode())
        .unwrap();
    let evs = step_and_drain(&mut server, &mut [&mut alice], Duration::from_millis(160), None);
    let spawns = extract_spawns(&evs[0]);
    assert_eq!(spawns.len(), 1);
    let initial_ammo = spawns[0].ammo;
    assert!(
        initial_ammo > 0 && initial_ammo <= 180,
        "ground drop must use server-tracked ammo (got {initial_ammo})"
    );

    // Alice picks it back up -> receives the exact server-tracked ammo, not 9999.
    alice
        .send_net_event(
            EVENT_WEAPON_PICKUP_REQUEST,
            &WeaponPickupRequest {
                drop_id: spawns[0].id,
            }
            .encode(),
        )
        .unwrap();
    let evs = step_and_drain(&mut server, &mut [&mut alice], Duration::from_millis(160), None);
    let given = extract_give_weapon_ammo(&evs[0], DEFAULT_PISTOL_ITEM);
    assert_eq!(given, vec![i64::from(initial_ammo)]);

    // Re-equip, fire 3 shots (spaced > min fire interval), then drop claiming 9999 ammo again.
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    let _ = step_and_drain(&mut server, &mut [&mut alice], Duration::from_millis(80), None);
    for seq in 1..=3u32 {
        alice
            .send_weapon_fire(&WeaponFireEvent {
                shooter_id: alice_id,
                shot_seq: seq,
                client_time_ms: seq * 250,
                weapon_hash: DEFAULT_PISTOL_ITEM,
                origin: [10.0, 20.0, 5.5],
                dir: [1.0, 0.0, 0.0],
                claimed_target: None,
                claimed_hit_pos: [0.0; 3],
                headshot: false,
            })
            .unwrap();
        let _ = step_and_drain(&mut server, &mut [&mut alice], Duration::from_millis(220), None);
    }

    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &mint_req.encode())
        .unwrap();
    let evs = step_and_drain(&mut server, &mut [&mut alice], Duration::from_millis(160), None);
    let spawns2 = extract_spawns(&evs[0]);
    assert_eq!(spawns2.len(), 1);
    assert_eq!(
        spawns2[0].ammo,
        initial_ammo.saturating_sub(3),
        "server-tracked ammo must decrease as shots are fired"
    );

    let _ = fs::remove_dir_all(&tmp);
}

/// Regression test for Fix #4:
/// `drop_weapon_on_death` MUST default to `false`, so with `disable_sp_economy = true` and
/// default config, dying does NOT drop or permanently revoke the player's owned weapon.
#[test]
fn t022_fix4_drop_weapon_on_death_defaults_false_and_preserves_economy_weapon() {
    assert!(
        !ServerConfig::default().drop_weapon_on_death,
        "ServerConfig::default().drop_weapon_on_death must default to false"
    );

    let tmp = unique_temp_dir("fix4_default_death");
    let econ_path = tmp.join("economy.json");
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: tmp.join("resources"),
        characters_path: Some(tmp.join("characters.json")),
        economy_path: Some(econ_path.clone()),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        disable_sp_economy: true,
        builtin_character_creator: false,
        ..ServerConfig::default()
    })
    .expect("bind");
    let addr = server.local_addr();

    let (mut alice, alice_id) = connect_client(&mut server, addr, "Alice");
    let (mut bob, bob_id) = connect_client(&mut server, addr, "Bob");
    grant_weapon(&mut server, alice_id, DEFAULT_PISTOL_ITEM);
    place_player(&mut alice, alice_id, [30.0, 40.0, 15.0], DEFAULT_PISTOL_ITEM);
    place_player(&mut bob, bob_id, [31.0, 40.0, 15.0], 0);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(120),
        None,
    );

    alice
        .send_player_died(&PlayerDied {
            player_id: alice_id,
            killer_id: None,
            weapon_hash: 0,
            pos: [30.0, 40.0, 15.0],
        })
        .expect("send death");
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(180),
        None,
    );
    assert!(
        extract_spawns(&evs[1]).is_empty(),
        "default config must NOT drop held weapon on death"
    );
    assert_eq!(
        count_remove_weapon(&evs[0], DEFAULT_PISTOL_ITEM),
        0,
        "default config must NOT revoke economy weapon on death"
    );
    let econ_raw = fs::read_to_string(&econ_path).unwrap_or_default();
    assert!(
        econ_raw.contains(&DEFAULT_PISTOL_ITEM.to_string()),
        "Alice must still permanently own her pistol in economy.json after death when owner did not opt in"
    );

    let _ = fs::remove_dir_all(&tmp);
}

/// Regression test for Fix #5:
/// Drop and pickup requests MUST be rate-limited per player.
#[test]
fn t022_fix5_drop_and_pickup_requests_are_rate_limited_per_player() {
    let tmp = unique_temp_dir("fix5_ratelimit");
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: tmp.join("resources"),
        characters_path: Some(tmp.join("characters.json")),
        economy_path: Some(tmp.join("economy.json")),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        disable_sp_economy: false,
        builtin_character_creator: false,
        ..ServerConfig::default()
    })
    .expect("bind");
    let addr = server.local_addr();

    let (mut alice, alice_id) = connect_client(&mut server, addr, "Alice");
    let (mut bob, bob_id) = connect_client(&mut server, addr, "Bob");
    let (mut carol, carol_id) = connect_client(&mut server, addr, "Carol");
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    place_player(&mut bob, bob_id, [10.2, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    place_player(&mut carol, carol_id, [10.4, 20.0, 5.0], 0);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob, &mut carol],
        Duration::from_millis(120),
        None,
    );

    // 1. Alice blasts 12 drop requests in rapid succession (re-arming each step).
    let drop_req = WeaponDropRequest {
        weapon_hash: DEFAULT_PISTOL_ITEM,
        ammo: 12,
        attachments: Vec::new(),
    };
    let mut alice_spawns = Vec::new();
    for _ in 0..12 {
        place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
        alice
            .send_net_event(EVENT_WEAPON_DROP_REQUEST, &drop_req.encode())
            .unwrap();
        let evs = step_and_drain(
            &mut server,
            &mut [&mut alice, &mut bob, &mut carol],
            Duration::from_millis(20),
            None,
        );
        alice_spawns.extend(extract_spawns(&evs[2]));
    }
    assert!(
        !alice_spawns.is_empty() && alice_spawns.len() < 10,
        "drop requests must be rate-limited per player (got {} spawns out of 12 burst)",
        alice_spawns.len()
    );

    // 2. Spawn enough drops via Alice + Bob (with cooldown spacing) so Carol can blast 10 pickups.
    let mut drop_ids: Vec<u32> = alice_spawns.iter().map(|d| d.id).collect();
    while drop_ids.len() < 10 {
        let _ = step_and_drain(
            &mut server,
            &mut [&mut alice, &mut bob, &mut carol],
            Duration::from_millis(600),
            None,
        );
        place_player(&mut bob, bob_id, [10.2, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
        let _ = step_and_drain(
            &mut server,
            &mut [&mut alice, &mut bob, &mut carol],
            Duration::from_millis(40),
            None,
        );
        bob.send_net_event(EVENT_WEAPON_DROP_REQUEST, &drop_req.encode())
            .unwrap();
        let evs = step_and_drain(
            &mut server,
            &mut [&mut alice, &mut bob, &mut carol],
            Duration::from_millis(80),
            None,
        );
        for d in extract_spawns(&evs[2]) {
            drop_ids.push(d.id);
        }
    }

    // Carol blasts 10 pickup requests in a single burst.
    for &id in drop_ids.iter().take(10) {
        carol
            .send_net_event(
                EVENT_WEAPON_PICKUP_REQUEST,
                &WeaponPickupRequest { drop_id: id }.encode(),
            )
            .unwrap();
    }
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob, &mut carol],
        Duration::from_millis(120),
        None,
    );
    let carol_pickups = count_give_weapon(&evs[2], DEFAULT_PISTOL_ITEM);
    assert!(
        carol_pickups > 0 && carol_pickups < 10,
        "pickup requests must be rate-limited per player (got {carol_pickups} out of 10 burst)"
    );

    let _ = fs::remove_dir_all(&tmp);
}

/// Regression test for Fix #6:
/// A single death that touches both the lethal `DamageAck` path and `PlayerDied` MUST drop the
/// victim's weapon at most ONCE (idempotent per death).
#[test]
fn t022_fix6_death_drop_is_idempotent_across_lethal_damage_and_player_died() {
    let tmp = unique_temp_dir("fix6_death_idem");
    let res_dir = tmp.join("resources");
    let mod_dir = res_dir.join("downed-stub");
    fs::create_dir_all(&mod_dir).unwrap();
    fs::write(
        mod_dir.join("resource.toml"),
        "[resource]\nname = \"downed-stub\"\nversion = \"1.0.0\"\napi_version = 2\n\n[scripts]\nserver = [\"server.lua\"]\n",
    )
    .unwrap();
    fs::write(
        mod_dir.join("server.lua"),
        r#"
AddEventHandler("playerDied", function(victimId)
    SetStateBag("player:" .. tostring(victimId), "player:downed", true, true)
end)

RegisterCommand("clear_downed", function(source, args)
    local target = tonumber(args[1])
    if target then
        SetStateBag("player:" .. tostring(target), "player:downed", false, true)
    end
end, false)
"#,
    )
    .unwrap();

    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: res_dir,
        ensured_resources: vec!["downed-stub".to_owned()],
        characters_path: Some(tmp.join("characters.json")),
        economy_path: Some(tmp.join("economy.json")),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        disable_sp_economy: false,
        drop_weapon_on_death: true,
        enable_pvp: true,
        builtin_character_creator: false,
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    })
    .expect("bind");
    let addr = server.local_addr();

    let (mut alice, alice_id) = connect_client(&mut server, addr, "Alice");
    let (mut bob, bob_id) = connect_client(&mut server, addr, "Bob");
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    place_player(&mut bob, bob_id, [15.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(160),
        None,
    );

    // Bob shoots Alice until lethal `DamageAck` triggers (headshots at close range).
    let mut total_spawns = Vec::new();
    let mut saw_lethal = false;
    for seq in 1..=10u32 {
        bob.send_weapon_fire(&WeaponFireEvent {
            shooter_id: bob_id,
            shot_seq: seq,
            client_time_ms: 0,
            weapon_hash: DEFAULT_PISTOL_ITEM,
            origin: [15.0, 20.0, 5.65],
            dir: [-1.0, 0.0, 0.0],
            claimed_target: Some(alice_id),
            claimed_hit_pos: [10.0, 20.0, 5.65],
            headshot: true,
        })
        .unwrap();
        let evs = step_and_drain(
            &mut server,
            &mut [&mut alice, &mut bob],
            Duration::from_millis(240),
            None,
        );
        total_spawns.extend(extract_spawns(&evs[1]));
        if evs[1].iter().any(|ev| {
            matches!(
                ev,
                ClientEvent::NetEvent { name, .. } if name == "combat:kill_feed"
            )
        }) {
            saw_lethal = true;
            break;
        }
    }
    assert!(saw_lethal, "Bob must kill Alice via lethal DamageAck");
    assert_eq!(
        total_spawns.len(),
        1,
        "lethal DamageAck must drop Alice's held weapon once"
    );

    // Clear `player:downed` (still dead in same life_generation, never revived), then deliver an
    // in-flight LocalState carrying her pistol + her client's PlayerDied report for the same death.
    assert_eq!(
        server.dispatch_player_command(
            PlayerId::SERVER,
            "clear_downed",
            &[alice_id.raw().to_string()],
            &format!("/clear_downed {}", alice_id.raw()),
        ),
        Ok(true)
    );
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(60),
        None,
    );
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(60),
        None,
    );
    alice
        .send_player_died(&PlayerDied {
            player_id: alice_id,
            killer_id: Some(bob_id),
            weapon_hash: DEFAULT_PISTOL_ITEM,
            pos: [10.0, 20.0, 5.0],
        })
        .expect("send duplicate PlayerDied for same death");
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(180),
        None,
    );
    total_spawns.extend(extract_spawns(&evs[1]));

    assert_eq!(
        total_spawns.len(),
        1,
        "one death must NOT drop twice across lethal DamageAck + PlayerDied (got {})",
        total_spawns.len()
    );

    let _ = fs::remove_dir_all(&tmp);
}

fn extract_pickup_denied(events: &[ClientEvent]) -> Vec<WeaponPickupDenied> {
    events
        .iter()
        .filter_map(|ev| match ev {
            ClientEvent::NetEvent { name, payload, .. } if name == EVENT_WEAPON_PICKUP_DENIED => {
                WeaponPickupDenied::decode(payload)
            }
            _ => None,
        })
        .collect()
}

fn pistol_drop_request() -> WeaponDropRequest {
    WeaponDropRequest {
        weapon_hash: DEFAULT_PISTOL_ITEM,
        ammo: 24,
        attachments: Vec::new(),
    }
}

/// A server without the saved economy: weapons are whatever the player's game holds.
fn economy_off_server(tmp: &std::path::Path, drop_weapon_on_death: bool) -> Server {
    Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: tmp.join("resources"),
        characters_path: Some(tmp.join("characters.json")),
        economy_path: Some(tmp.join("economy.json")),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        disable_sp_economy: false,
        drop_weapon_on_death,
        builtin_character_creator: false,
        ..ServerConfig::default()
    })
    .expect("bind")
}

#[test]
fn t022_drop_then_death_inside_one_round_trip_leaves_one_gun_on_the_ground() {
    let tmp = unique_temp_dir("drop_then_death");
    let mut server = economy_off_server(&tmp, true);
    let addr = server.local_addr();

    let (mut alice, alice_id) = connect_client(&mut server, addr, "Alice");
    let (mut bob, bob_id) = connect_client(&mut server, addr, "Bob");
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    place_player(&mut bob, bob_id, [12.0, 20.0, 5.0], 0);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(120),
        None,
    );

    // Alice presses the drop key. Her game has not heard back yet, so the state packets it
    // sends next still show the pistol in her hand, and then she dies.
    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &pistol_drop_request().encode())
        .expect("send drop");
    let mut spawns = Vec::new();
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(60),
        None,
    );
    spawns.extend(extract_spawns(&evs[1]));
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(60),
        None,
    );
    spawns.extend(extract_spawns(&evs[1]));
    alice
        .send_player_died(&PlayerDied {
            player_id: alice_id,
            killer_id: None,
            weapon_hash: 0,
            pos: [10.0, 20.0, 5.0],
        })
        .expect("send death");
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(200),
        None,
    );
    spawns.extend(extract_spawns(&evs[1]));

    assert_eq!(
        spawns.len(),
        1,
        "dropping a gun and dying a moment later must leave one gun, not two: {spawns:?}"
    );
    assert_eq!(spawns[0].owner, alice_id);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t022_two_quick_drop_presses_leave_one_gun_and_a_later_drop_still_works() {
    let tmp = unique_temp_dir("double_press");
    let mut server = economy_off_server(&tmp, false);
    let addr = server.local_addr();

    let (mut alice, alice_id) = connect_client(&mut server, addr, "Alice");
    let (mut bob, bob_id) = connect_client(&mut server, addr, "Bob");
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    place_player(&mut bob, bob_id, [12.0, 20.0, 5.0], 0);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(120),
        None,
    );

    // Two presses half a second apart, with stale "pistol in hand" packets in between.
    let mut spawns = Vec::new();
    for _ in 0..2 {
        alice
            .send_net_event(EVENT_WEAPON_DROP_REQUEST, &pistol_drop_request().encode())
            .expect("send drop");
        let evs = step_and_drain(
            &mut server,
            &mut [&mut alice, &mut bob],
            Duration::from_millis(200),
            None,
        );
        spawns.extend(extract_spawns(&evs[1]));
        place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
        let evs = step_and_drain(
            &mut server,
            &mut [&mut alice, &mut bob],
            Duration::from_millis(250),
            None,
        );
        spawns.extend(extract_spawns(&evs[1]));
    }
    assert_eq!(
        spawns.len(),
        1,
        "two quick presses must drop one gun: {spawns:?}"
    );

    // Her game catches up (empty hand). Later she holds a pistol again, taken from the game
    // world, and drops it: that is a new drop and must go through.
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], 0);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(1_100),
        None,
    );
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(80),
        None,
    );
    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &pistol_drop_request().encode())
        .expect("send later drop");
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(200),
        None,
    );
    assert_eq!(
        extract_spawns(&evs[1]).len(),
        1,
        "a drop after the game caught up must still work"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t022_picking_a_dropped_gun_back_up_allows_dropping_it_again_at_once() {
    let tmp = unique_temp_dir("repick_redrop");
    let mut server = economy_off_server(&tmp, false);
    let addr = server.local_addr();

    let (mut alice, alice_id) = connect_client(&mut server, addr, "Alice");
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice],
        Duration::from_millis(120),
        None,
    );

    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &pistol_drop_request().encode())
        .expect("send drop");
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice],
        Duration::from_millis(150),
        None,
    );
    let spawns = extract_spawns(&evs[0]);
    assert_eq!(spawns.len(), 1);

    // She picks it straight back up: the server hands her the gun again.
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], 0);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice],
        Duration::from_millis(60),
        None,
    );
    alice
        .send_net_event(
            EVENT_WEAPON_PICKUP_REQUEST,
            &WeaponPickupRequest {
                drop_id: spawns[0].id,
            }
            .encode(),
        )
        .expect("send pickup");
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice],
        Duration::from_millis(150),
        None,
    );
    assert_eq!(count_give_weapon(&evs[0], DEFAULT_PISTOL_ITEM), 1);

    // Dropping it again right away (well inside a second of the first drop) is a real drop.
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice],
        Duration::from_millis(60),
        None,
    );
    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &pistol_drop_request().encode())
        .expect("send second drop");
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice],
        Duration::from_millis(150),
        None,
    );
    assert_eq!(
        extract_spawns(&evs[0]).len(),
        1,
        "a gun the server handed back can be dropped again"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t022_pickup_that_cannot_be_saved_keeps_the_gun_on_the_ground_and_tells_the_player() {
    let tmp = unique_temp_dir("grant_fails");
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: tmp.join("resources"),
        characters_path: Some(tmp.join("characters.json")),
        economy_path: Some(tmp.join("economy.json")),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        disable_sp_economy: true,
        builtin_character_creator: false,
        ..ServerConfig::default()
    })
    .expect("bind");
    let addr = server.local_addr();

    let (mut alice, alice_id) = connect_client(&mut server, addr, "Alice");
    let (mut bob, bob_id) = connect_client(&mut server, addr, "Bob");
    grant_weapon(&mut server, alice_id, DEFAULT_PISTOL_ITEM);
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    place_player(&mut bob, bob_id, [11.0, 20.0, 5.0], 0);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(120),
        None,
    );
    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &pistol_drop_request().encode())
        .expect("send drop");
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(160),
        None,
    );
    let spawns = extract_spawns(&evs[1]);
    assert_eq!(spawns.len(), 1);
    let drop_id = spawns[0].id;

    // From here on the economy file cannot be written (a directory sits where the temporary
    // file goes), so the server cannot save that Bob now owns the pistol.
    let blocker = tmp.join("economy.json.tmp");
    fs::create_dir_all(&blocker).expect("block economy saves");

    bob.send_net_event(
        EVENT_WEAPON_PICKUP_REQUEST,
        &WeaponPickupRequest { drop_id }.encode(),
    )
    .expect("send pickup");
    // Wait for the refusal itself: it travels the same ordered lane as a hand-over or a removal
    // would, so once it is here those are not coming. A fixed window could end before any of
    // them had a chance to arrive.
    let (evs, _) = step_until(&mut server, &mut [&mut alice, &mut bob], None, |evs| {
        !extract_pickup_denied(&evs[1]).is_empty()
    });
    assert_eq!(
        count_give_weapon(&evs[1], DEFAULT_PISTOL_ITEM),
        0,
        "no gun is handed over when it cannot be saved"
    );
    assert!(
        extract_removes(&evs[0]).is_empty() && extract_removes(&evs[1]).is_empty(),
        "the gun must stay on the ground for everyone"
    );
    assert_eq!(
        extract_pickup_denied(&evs[1]),
        vec![WeaponPickupDenied {
            drop_id,
            reason: WeaponPickupDeniedReason::NotSaved,
        }],
        "the player who pressed the key is told"
    );
    assert!(
        extract_pickup_denied(&evs[0]).is_empty(),
        "nobody else is told"
    );

    // A player joining now still gets the gun in the ground list.
    let mut carol = ClientTransport::new();
    carol.set_identity(PlayerIdentity::generate().expect("identity"));
    carol
        .connect(&addr.to_string(), "Carol", 0x1001)
        .expect("connect");
    let (carol_events, _) = step_until(
        &mut server,
        &mut [&mut alice, &mut bob, &mut carol],
        None,
        |evs| extract_sync_drops(&evs[2]).iter().any(|d| d.id == drop_id),
    );
    assert!(
        extract_sync_drops(&carol_events[2])
            .iter()
            .any(|d| d.id == drop_id),
        "a late joiner still sees the gun on the ground"
    );

    // Saving works again: the next try takes the gun, once.
    fs::remove_dir_all(&blocker).expect("unblock economy saves");
    bob.send_net_event(
        EVENT_WEAPON_PICKUP_REQUEST,
        &WeaponPickupRequest { drop_id }.encode(),
    )
    .expect("send pickup again");
    let (evs, _) = step_until(&mut server, &mut [&mut alice, &mut bob], None, |evs| {
        count_give_weapon(&evs[1], DEFAULT_PISTOL_ITEM) >= 1 && !extract_removes(&evs[0]).is_empty()
    });
    assert_eq!(count_give_weapon(&evs[1], DEFAULT_PISTOL_ITEM), 1);
    let removes = extract_removes(&evs[0]);
    assert_eq!(removes.len(), 1);
    assert_eq!(removes[0].reason, WeaponDropRemoveReason::PickedUp);
    assert_eq!(removes[0].picker_id, bob_id);
    let saved = fs::read_to_string(tmp.join("economy.json")).expect("economy.json");
    assert!(
        saved.contains(&DEFAULT_PISTOL_ITEM.to_string()),
        "the pistol is saved to its new owner: {saved}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn t022_pickup_is_refused_while_seated_in_a_vehicle() {
    let tmp = unique_temp_dir("seated_pickup");
    let mut server = economy_off_server(&tmp, false);
    let addr = server.local_addr();

    let (mut alice, alice_id) = connect_client(&mut server, addr, "Alice");
    let (mut bob, bob_id) = connect_client(&mut server, addr, "Bob");
    place_player(&mut alice, alice_id, [10.0, 20.0, 5.0], DEFAULT_PISTOL_ITEM);
    place_player(&mut bob, bob_id, [11.0, 20.0, 5.0], 0);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(120),
        None,
    );
    alice
        .send_net_event(EVENT_WEAPON_DROP_REQUEST, &pistol_drop_request().encode())
        .expect("send drop");
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(160),
        None,
    );
    let spawns = extract_spawns(&evs[1]);
    assert_eq!(spawns.len(), 1);
    let drop_id = spawns[0].id;

    // Bob sits in a car parked right next to the gun (1 m away, inside pickup range).
    bob.send_local_state(&PlayerState {
        player_id: bob_id,
        pos: [11.0, 20.0, 5.0],
        flags: player_flags::IN_VEHICLE,
        ..PlayerState::default()
    })
    .expect("send seated state");
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(100),
        None,
    );
    bob.send_net_event(
        EVENT_WEAPON_PICKUP_REQUEST,
        &WeaponPickupRequest { drop_id }.encode(),
    )
    .expect("send seated pickup");
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(200),
        None,
    );
    assert_eq!(
        count_give_weapon(&evs[1], DEFAULT_PISTOL_ITEM),
        0,
        "a seated player must not get the gun"
    );
    assert!(extract_removes(&evs[0]).is_empty() && extract_removes(&evs[1]).is_empty());
    assert_eq!(
        extract_pickup_denied(&evs[1]),
        vec![WeaponPickupDenied {
            drop_id,
            reason: WeaponPickupDeniedReason::InVehicle,
        }]
    );

    // Out of the car, same spot: the pickup goes through.
    place_player(&mut bob, bob_id, [11.0, 20.0, 5.0], 0);
    let _ = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(100),
        None,
    );
    bob.send_net_event(
        EVENT_WEAPON_PICKUP_REQUEST,
        &WeaponPickupRequest { drop_id }.encode(),
    )
    .expect("send on-foot pickup");
    let evs = step_and_drain(
        &mut server,
        &mut [&mut alice, &mut bob],
        Duration::from_millis(200),
        None,
    );
    assert_eq!(count_give_weapon(&evs[1], DEFAULT_PISTOL_ITEM), 1);
    assert_eq!(extract_removes(&evs[0]).len(), 1);

    let _ = fs::remove_dir_all(&tmp);
}
