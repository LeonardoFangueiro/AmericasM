//! Server peds that players can shoot (`ped_damage`) and per-player audio (`audio`), end to end
//! over real UDP: Lua resource -> server checks -> clients.

use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{
    BagTarget, BagValue, ClientTransport, ConnectionStatus, NetEntityId, NpcDamageWire, PlayerId,
    PlayerState, ScriptAudioCmd,
};
use americasm_scripting::encode_script_args;
use americasm_server::{SERVER_PED_META_BAG_KEY, Server, ServerConfig};

mod common;

const PISTOL: u32 = 0x1b06_d571;

fn scaled(timeout: Duration) -> Duration {
    if std::env::var_os("CI").is_some() {
        timeout * 4
    } else {
        timeout
    }
}

fn pump_step(
    server: &mut Server,
    clients: &mut [&mut ClientTransport],
    audio: &mut [Vec<ScriptAudioCmd>],
    now: Instant,
) {
    server.step(now);
    for (i, c) in clients.iter_mut().enumerate() {
        let _ = c.poll();
        audio[i].extend(c.drain_script_audio());
    }
}

/// Steps the server and polls every client until `done` holds or the time runs out.
fn pump_until(
    server: &mut Server,
    clients: &mut [&mut ClientTransport],
    audio: &mut [Vec<ScriptAudioCmd>],
    timeout: Duration,
    mut done: impl FnMut(&Server, &[&mut ClientTransport], &[Vec<ScriptAudioCmd>]) -> bool,
) -> bool {
    let deadline = Instant::now() + scaled(timeout);
    while Instant::now() < deadline {
        pump_step(server, clients, audio, Instant::now());
        if done(server, clients, audio) {
            return true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    false
}

/// Steps the server and clients for `dur` without checking anything.
fn pump_for(
    server: &mut Server,
    clients: &mut [&mut ClientTransport],
    audio: &mut [Vec<ScriptAudioCmd>],
    dur: Duration,
) {
    let _ = pump_until(server, clients, audio, dur, |_, _, _| false);
}

fn temp_root(tag: &str) -> PathBuf {
    let unique = format!(
        "americasm_ped_audio_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    );
    let dir = std::env::temp_dir().join(unique);
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn write_resource(root: &Path, name: &str, extra_manifest: &str, lua: &str) {
    let dir = root.join("resources").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("resource.toml"),
        format!(
            "[resource]\napi_version = 2\nname = \"{name}\"\nversion = \"1.0.0\"\n{extra_manifest}\
             [scripts]\nserver = [\"server.lua\"]\n"
        ),
    )
    .unwrap();
    std::fs::write(dir.join("server.lua"), lua).unwrap();
}

fn start_server(root: &Path, resources: &[&str]) -> Server {
    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        allow_loopback_admin: false,
        tick_rate_hz: 50,
        enable_anticheat: false,
        resources_dir: root.join("resources"),
        ensured_resources: resources.iter().map(|r| (*r).to_owned()).collect(),
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    cfg.sanitize();
    Server::bind(cfg).expect("bind server")
}

fn global(server: &Server, key: &str) -> Option<BagValue> {
    server.state_bags().get(BagTarget::Global, key).cloned()
}

fn global_int(server: &Server, key: &str) -> Option<i64> {
    match global(server, key)? {
        BagValue::Int(v) => Some(v),
        BagValue::Float(v) => Some(v as i64),
        _ => None,
    }
}

fn global_float(server: &Server, key: &str) -> Option<f64> {
    match global(server, key)? {
        BagValue::Float(v) => Some(v),
        BagValue::Int(v) => Some(v as f64),
        _ => None,
    }
}

fn global_bool(server: &Server, key: &str) -> Option<bool> {
    match global(server, key)? {
        BagValue::Bool(v) => Some(v),
        _ => None,
    }
}

fn ped_id(server: &Server, key: &str) -> NetEntityId {
    let id = global_int(server, key).unwrap_or_else(|| panic!("{key} must hold a ped id"));
    NetEntityId(u32::try_from(id).expect("ped id fits u32"))
}

/// The `ped:meta` JSON a client holds for `ped`, if it has one.
fn client_meta(client: &ClientTransport, ped: NetEntityId) -> Option<String> {
    match client
        .state_bags()
        .get(BagTarget::Entity(ped), SERVER_PED_META_BAG_KEY)
    {
        Some(BagValue::Str(s)) => Some(s.clone()),
        _ => None,
    }
}

fn hit(net_id: NetEntityId, attacker: PlayerId, damage: u8, pos: [f32; 3]) -> NpcDamageWire {
    NpcDamageWire {
        net_id,
        owner_epoch: 0,
        attacker,
        damage,
        // The server uses the weapon it knows the attacker holds, not this one.
        weapon_hash: 0x05fc_3c11,
        hit_pos: pos,
    }
}

fn send_cmd(client: &mut ClientTransport, name: &str) {
    let args = encode_script_args(&[]).unwrap();
    client.send_net_event(name, &args).unwrap();
}

fn connect(server: &mut Server, name: &str, key: u8) -> ClientTransport {
    let addr = server.local_addr().to_string();
    let mut client = ClientTransport::new();
    client.connect(&addr, name, u64::from(key)).unwrap();
    let mut audio = vec![Vec::new()];
    assert!(
        pump_until(
            server,
            &mut [&mut client],
            &mut audio,
            Duration::from_secs(2),
            |_, cls, _| cls[0].status() == ConnectionStatus::Connected,
        ),
        "{name} connects"
    );
    client
}

const PEDFIGHT_LUA: &str = r#"
GlobalState.ped = SpawnServerPed(0x0000aaaa, 10.0, 20.0, 30.0, 0.0, { max_health = 200, death_seconds = 1 })
GlobalState.tank = SpawnServerPed(0x0000aaaa, 12.0, 20.0, 30.0, 0.0, { max_health = 10000, death_seconds = 0 })
GlobalState.armored = SpawnServerPed(0x0000aaaa, 11.0, 20.0, 30.0, 0.0, { invincible = true })
GlobalState.far = SpawnServerPed(0x0000aaaa, 10.0, 21.0, 30.0, 0.0, { routing_bucket = 7 })

local hits = {}
AddEventHandler("pedDamaged", function(netId, attacker, weapon, damage, left, lethal)
    hits[netId] = (hits[netId] or 0) + 1
    GlobalState["hits_" .. netId] = hits[netId]
    GlobalState.last_attacker = attacker
    GlobalState.last_weapon = weapon
    GlobalState.last_damage = damage
    GlobalState.last_left = left
    GlobalState.last_lethal = lethal
    GlobalState.last_read = GetPedHealth(netId)
end)
AddEventHandler("pedDied", function(netId, killer, weapon)
    GlobalState["died_" .. netId] = killer
    GlobalState["died_weapon_" .. netId] = weapon
    GlobalState["dead_read_" .. netId] = IsPedDead(netId)
end)
RegisterNetEvent("t:kill_tank", function()
    GlobalState.kill_ok = SetPedHealth(GlobalState.tank, 0)
end)
RegisterNetEvent("t:heal_tank", function()
    GlobalState.heal_ok = SetPedHealth(GlobalState.tank, 5000)
end)
local probes = 0
RegisterNetEvent("t:probe", function()
    GlobalState.probe_tank = GetPedHealth(GlobalState.tank) or -1
    GlobalState.probe_tank_dead = IsPedDead(GlobalState.tank)
    GlobalState.probe_armored = GetPedHealth(GlobalState.armored) or -1
    GlobalState.probe_far = GetPedHealth(GlobalState.far) or -1
    probes = probes + 1
    GlobalState.probes = probes
end)
"#;

const INTRUDER_LUA: &str = r#"
RegisterNetEvent("t:steal", function()
    GlobalState.steal_ok = SetPedHealth(GlobalState.tank, 0)
    GlobalState.steal_read_nil = GetPedHealth(GlobalState.tank) == nil
end)
"#;

const NOCAP_LUA: &str = r#"
GlobalState.plain = SpawnServerPed(0x0000aaaa, 13.0, 20.0, 30.0, 0.0)
GlobalState.nocap_err = not pcall(SetPedHealth, GlobalState.plain, 10)
GlobalState.noaudio_err = not pcall(SetPlayerGameVolume, 1, 0.5)
AddEventHandler("pedDamaged", function()
    GlobalState.plain_hit = true
end)
"#;

#[test]
fn ped_hits_follow_server_rules_and_reach_only_the_owner() {
    let root = temp_root("peds");
    write_resource(
        &root,
        "pedfight",
        "[capabilities]\nentity_spawn = true\nped_damage = true\n",
        PEDFIGHT_LUA,
    );
    write_resource(
        &root,
        "intruder",
        "[capabilities]\nped_damage = true\n",
        INTRUDER_LUA,
    );
    write_resource(
        &root,
        "nocap",
        "[capabilities]\nentity_spawn = true\n",
        NOCAP_LUA,
    );
    let mut server = start_server(&root, &["pedfight", "intruder", "nocap"]);
    assert_eq!(server.server_ped_count(), 5);
    assert_eq!(global_bool(&server, "nocap_err"), Some(true), "ped_damage is required");
    assert_eq!(global_bool(&server, "noaudio_err"), Some(true), "audio is required");
    let ped = ped_id(&server, "ped");
    let tank = ped_id(&server, "tank");
    let armored = ped_id(&server, "armored");
    let far = ped_id(&server, "far");
    let plain = ped_id(&server, "plain");

    let mut alice = connect(&mut server, "AlicePed", 0x31);
    let mut bob = connect(&mut server, "BobPed", 0x32);
    let alice_id = alice.local_player_id().unwrap();
    let mut audio = vec![Vec::new(), Vec::new()];
    let at_peds = PlayerState {
        pos: [10.0, 20.0, 30.0],
        weapon_hash: PISTOL,
        ..PlayerState::default()
    };
    alice.send_local_state(&at_peds).unwrap();
    bob.send_local_state(&at_peds).unwrap();
    pump_for(&mut server, &mut [&mut alice, &mut bob], &mut audio, Duration::from_millis(200));

    // Both players see the peds with full health, and that they can be hurt.
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut audio,
        Duration::from_secs(2),
        |_, cls, _| cls.iter().all(|c| client_meta(c, ped)
            .is_some_and(|m| m.contains("\"hp\":100") && m.contains("\"dmg\":true"))),
    ));
    let plain_meta = client_meta(&alice, plain).expect("plain ped replicated");
    assert!(plain_meta.contains("\"dmg\":false"), "{plain_meta}");

    // 1. A pistol hit asking for 80% is capped at the pistol's 50% of a 200 pool.
    alice
        .send_server_ped_damage(&hit(ped, alice_id, 80, [10.0, 20.0, 30.0]))
        .unwrap();
    assert!(
        pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            &mut audio,
            Duration::from_secs(2),
            |srv, _, _| global_int(srv, &format!("hits_{}", ped.raw())) == Some(1),
        ),
        "pedDamaged must fire for a valid hit"
    );
    assert_eq!(global_int(&server, "last_attacker"), Some(i64::from(alice_id.raw())));
    assert_eq!(global_int(&server, "last_weapon"), Some(i64::from(PISTOL)));
    assert_eq!(global_float(&server, "last_damage"), Some(100.0));
    assert_eq!(global_float(&server, "last_left"), Some(100.0));
    assert_eq!(global_bool(&server, "last_lethal"), Some(false));
    assert_eq!(
        global_float(&server, "last_read"),
        Some(100.0),
        "GetPedHealth inside pedDamaged already shows the hit"
    );
    assert!(
        pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            &mut audio,
            Duration::from_secs(2),
            |_, cls, _| cls
                .iter()
                .all(|c| client_meta(c, ped).is_some_and(|m| m.contains("\"hp\":50"))),
        ),
        "both players see the new health"
    );

    // 2. Hits the server must refuse: invincible, another routing bucket, a ped whose
    //    resource lacks `ped_damage`. Then a second valid hit kills the ped.
    for target in [armored, far, plain] {
        alice
            .send_server_ped_damage(&hit(target, alice_id, 30, [10.0, 20.0, 30.0]))
            .unwrap();
    }
    alice
        .send_server_ped_damage(&hit(ped, alice_id, 80, [10.0, 20.0, 30.0]))
        .unwrap();
    assert!(
        pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            &mut audio,
            Duration::from_secs(2),
            |srv, _, _| global_int(srv, &format!("died_{}", ped.raw())).is_some(),
        ),
        "pedDied must fire for a lethal hit"
    );
    assert_eq!(global_int(&server, &format!("hits_{}", ped.raw())), Some(2));
    assert_eq!(global_bool(&server, "last_lethal"), Some(true));
    assert_eq!(global_float(&server, "last_left"), Some(0.0));
    assert_eq!(
        global_int(&server, &format!("died_{}", ped.raw())),
        Some(i64::from(alice_id.raw()))
    );
    assert_eq!(
        global_int(&server, &format!("died_weapon_{}", ped.raw())),
        Some(i64::from(PISTOL))
    );
    assert_eq!(global_bool(&server, &format!("dead_read_{}", ped.raw())), Some(true));
    for refused in [armored, far] {
        assert_eq!(global(&server, &format!("hits_{}", refused.raw())), None);
    }
    assert_eq!(global(&server, "plain_hit"), None, "a ped without ped_damage takes no hits");
    assert!(
        pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            &mut audio,
            Duration::from_secs(2),
            |_, cls, _| cls
                .iter()
                .all(|c| client_meta(c, ped).is_some_and(|m| m.contains("\"dead\":true"))),
        ),
        "both players see the ped die"
    );

    // 3. The body goes away after `death_seconds` (1 s).
    assert!(
        pump_until(
            &mut server,
            &mut [&mut alice, &mut bob],
            &mut audio,
            Duration::from_secs(3),
            |srv, _, _| srv.server_ped_count() == 4,
        ),
        "the dead ped is removed after its body timer"
    );

    // 4. Another resource cannot change or read a ped it does not own.
    send_cmd(&mut alice, "t:steal");
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut audio,
        Duration::from_secs(2),
        |srv, _, _| global(srv, "steal_ok").is_some(),
    ));
    assert_eq!(global_bool(&server, "steal_ok"), Some(false));
    assert_eq!(global_bool(&server, "steal_read_nil"), Some(true));

    // 5. The owner kills the tank by script, a hit on the dead tank is refused, and the
    //    owner revives it.
    send_cmd(&mut alice, "t:kill_tank");
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut audio,
        Duration::from_secs(2),
        |srv, _, _| global_int(srv, &format!("died_{}", tank.raw())).is_some(),
    ));
    assert_eq!(global_bool(&server, "kill_ok"), Some(true));
    assert_eq!(global_int(&server, &format!("died_{}", tank.raw())), Some(0));
    alice
        .send_server_ped_damage(&hit(tank, alice_id, 10, [12.0, 20.0, 30.0]))
        .unwrap();
    send_cmd(&mut alice, "t:heal_tank");
    send_cmd(&mut alice, "t:probe");
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut audio,
        Duration::from_secs(2),
        |srv, _, _| global_int(srv, "probes") == Some(1),
    ));
    assert_eq!(global_bool(&server, "heal_ok"), Some(true));
    assert_eq!(global(&server, &format!("hits_{}", tank.raw())), None);
    assert_eq!(global_float(&server, "probe_tank"), Some(5000.0));
    assert_eq!(global_bool(&server, "probe_tank_dead"), Some(false));
    assert_eq!(global_float(&server, "probe_armored"), Some(100.0));
    assert_eq!(global_float(&server, "probe_far"), Some(100.0));
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut audio,
        Duration::from_secs(2),
        |_, cls, _| cls.iter().all(|c| client_meta(c, tank)
            .is_some_and(|m| m.contains("\"hp\":50") && m.contains("\"dead\":false"))),
    ));

    // 6. At most 16 hits a second count for one attacker.
    pump_for(&mut server, &mut [&mut alice, &mut bob], &mut audio, Duration::from_millis(1100));
    for _ in 0..20 {
        alice
            .send_server_ped_damage(&hit(tank, alice_id, 1, [12.0, 20.0, 30.0]))
            .unwrap();
    }
    pump_for(&mut server, &mut [&mut alice, &mut bob], &mut audio, Duration::from_millis(400));
    send_cmd(&mut alice, "t:probe");
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut audio,
        Duration::from_secs(2),
        |srv, _, _| global_int(srv, "probes") == Some(2),
    ));
    assert_eq!(global_int(&server, &format!("hits_{}", tank.raw())), Some(16));
    assert_eq!(global_float(&server, "probe_tank"), Some(5000.0 - 16.0 * 100.0));

    assert!(audio.iter().all(Vec::is_empty), "no audio commands were sent");
    alice.disconnect("done");
    bob.disconnect("done");
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}

const SFX_LUA: &str = r#"
RegisterNetEvent("t:audio", function()
    local src = source
    GlobalState.vol_ok = SetPlayerGameVolume(src, 0.25)
    GlobalState.mute_ok = SetPlayerAudioMuted(src, true)
    GlobalState.vol_read = GetPlayerGameVolume(src)
    GlobalState.mute_read = IsPlayerAudioMuted(src)
    local id = PlayPlayerSound(src, "sounds/ding.ogg", { volume = 0.5, loop = true, fadeIn = 2 })
    GlobalState.play_id = id or 0
    GlobalState.missing_id = PlayPlayerSound(src, "sounds/missing.ogg") or 0
    GlobalState.escape_nil = PlayPlayerSound(src, "../sfx/sounds/ding.ogg") == nil
    GlobalState.script_nil = PlayPlayerSound(src, "server.lua") == nil
    GlobalState.stop_ok = StopPlayerSound(src, id)
    StopAllPlayerSounds(src)
    GlobalState.audio_done = true
end)
RegisterNetEvent("t:spam", function()
    for _ = 1, 15 do
        PlayPlayerSound(source, "sounds/ding.ogg")
    end
    -- End marker on the same reliable lane as the plays.
    StopAllPlayerSounds(source)
    GlobalState.spam_done = true
end)
"#;

#[test]
fn audio_commands_reach_only_the_target_player() {
    let root = temp_root("audio");
    write_resource(
        &root,
        "sfx",
        "[capabilities]\naudio = true\nstream = true\n[stream]\nassets = [\"sounds/ding.ogg\"]\n",
        SFX_LUA,
    );
    let sounds = root.join("resources/sfx/sounds");
    std::fs::create_dir_all(&sounds).unwrap();
    std::fs::write(sounds.join("ding.ogg"), b"OggS test bytes").unwrap();
    let mut server = start_server(&root, &["sfx"]);

    let mut alice = connect(&mut server, "AliceSfx", 0x41);
    let mut bob = connect(&mut server, "BobSfx", 0x42);
    let mut audio = vec![Vec::new(), Vec::new()];

    send_cmd(&mut alice, "t:audio");
    assert!(pump_until(
        &mut server,
        &mut [&mut alice, &mut bob],
        &mut audio,
        Duration::from_secs(2),
        |srv, _, au| global_bool(srv, "audio_done") == Some(true)
            && au[0]
                .iter()
                .any(|c| matches!(c, ScriptAudioCmd::StopAll { .. })),
    ));
    assert_eq!(global_bool(&server, "vol_ok"), Some(true));
    assert_eq!(global_bool(&server, "mute_ok"), Some(true));
    assert_eq!(global_float(&server, "vol_read"), Some(0.25));
    assert_eq!(global_bool(&server, "mute_read"), Some(true));
    assert_eq!(global_bool(&server, "escape_nil"), Some(true));
    assert_eq!(global_bool(&server, "script_nil"), Some(true));
    assert_eq!(global_bool(&server, "stop_ok"), Some(true));
    let play_id = u32::try_from(global_int(&server, "play_id").unwrap()).unwrap();
    assert_ne!(play_id, 0);
    assert_ne!(global_int(&server, "missing_id"), Some(0));

    let sfx = "sfx".to_owned();
    assert_eq!(
        audio[0],
        vec![
            ScriptAudioCmd::Volume {
                resource: sfx.clone(),
                volume: 0.25,
            },
            ScriptAudioCmd::Mute {
                resource: sfx.clone(),
                muted: true,
            },
            ScriptAudioCmd::Play {
                resource: sfx.clone(),
                sound_id: play_id,
                file: "sounds/ding.ogg".to_owned(),
                volume: 0.5,
                looped: true,
                fade_in: 2.0,
            },
            ScriptAudioCmd::Stop {
                resource: sfx.clone(),
                sound_id: play_id,
            },
            ScriptAudioCmd::StopAll { resource: sfx },
        ],
        "a file the resource does not ship is never sent"
    );
    assert!(audio[1].is_empty(), "the other player gets nothing");

    // The limit counts broadcast ticks. A slow host can advance fewer than one
    // window in a wall-clock second, leaving the first play charged to this burst.
    audio[0].clear();
    let mut clients = [&mut alice, &mut bob];
    let start = server.stats().server_tick;
    let window = server.config().tick_rate_hz;
    for _ in 0..window {
        let now = server.next_broadcast_at();
        pump_step(&mut server, &mut clients, &mut audio, now);
    }
    assert_eq!(
        server.stats().server_tick.wrapping_sub(start),
        u32::from(window)
    );
    send_cmd(clients[0], "t:spam");
    let deadline = Instant::now() + scaled(Duration::from_secs(2));
    while !matches!(audio[0].last(), Some(ScriptAudioCmd::StopAll { .. })) {
        assert!(Instant::now() < deadline, "missing end of audio burst");
        let now = server.next_broadcast_at();
        pump_step(&mut server, &mut clients, &mut audio, now);
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(global_bool(&server, "spam_done"), Some(true));
    let plays = audio[0]
        .iter()
        .filter(|c| matches!(c, ScriptAudioCmd::Play { .. }))
        .count();
    assert_eq!(plays, 10);
    assert!(audio[1].is_empty());

    alice.disconnect("done");
    bob.disconnect("done");
    server.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}
