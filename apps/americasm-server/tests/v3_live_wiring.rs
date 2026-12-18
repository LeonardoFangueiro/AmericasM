//! Wave 5 V3 Live Server Integration & Cross-Fork Compatibility Tests.
//!
//! Proves:
//! 1. V2 (`caps = 0`) and V3 (`LMP3`) clients coexist seamlessly on a V3 server (zero handshake breakage).
//! 2. OneSync Infinity 80 m spatial hash grid, 4-tier LOD, `entityEnteredScope`/`entityLeftScope`
//!    Lua hooks, and monotonic `owner_epoch` fencing.
//! 3. Anti-Cheat v2 live movement hooks (0 false positives on normal movement, structured finding +
//!    `.ampcap` clip metadata on blatant teleport), `QueueGraceTable`, `SaltedBanMatcher`, and
//!    `pcap start`/`pcap stop`/`backup` console commands.
//! 4. WebPanel v3 endpoints (`GET /v1/anticheat`, `GET /v1/onesync`, `POST /v1/backup`, `GET /metrics`)
//!    with 0 CSS `gradient(`.
//! 5. `GetPlayerIdentifiers(pid)` Lua native, optional Ed25519 `.sig.json` signed resource policy,
//!    and Masterlist v2 `SignedServerHeartbeat` emission.

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{
    AsiReleaseSignature, ClientEvent, ClientTransport, ConnectionStatus, Lmp3Capabilities,
    NetEntityId, PlayerIdentity, PlayerState, VehicleEpochUpdateWire, VehicleExtendedDelta,
    VehicleLookRecipe, VehicleState, VoiceFrame, VoiceRange, player_flags, sign_asi_file,
    veh_ext_dirty,
};
use americasm_scripting::ScriptValue;
use americasm_server::{
    BUILTIN_PANEL_CSS, BUILTIN_PANEL_HTML, BUILTIN_PANEL_JS, EVENT_LMP3_ACK, EVENT_LMP3_HELLO,
    OneSyncPopulationMode, Server, ServerCommand, ServerConfig, VehicleAuthError,
    admin_http_request, encode_lmp3_caps_payload, parse_lmp3_caps_payload,
};

mod common;

fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_v3_wire_{}_{}_{}",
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

fn step_pair(
    server: &mut Server,
    clients: &mut [&mut ClientTransport],
    iters: usize,
    sleep_ms: u64,
) -> Vec<Vec<ClientEvent>> {
    let mut all_events: Vec<Vec<ClientEvent>> = (0..clients.len()).map(|_| Vec::new()).collect();
    for _ in 0..iters {
        let now = Instant::now();
        server.step(now);
        for (idx, c) in clients.iter_mut().enumerate() {
            let out = c.poll();
            all_events[idx].extend(out.events);
        }
        if sleep_ms > 0 {
            thread::sleep(Duration::from_millis(sleep_ms));
        }
    }
    all_events
}

fn connect_client(server: &mut Server, addr: SocketAddr, nick: &str) -> ClientTransport {
    let id = PlayerIdentity::generate().expect("generate client identity");
    let mut client = ClientTransport::new();
    client.set_identity(id);
    client
        .connect(&addr.to_string(), nick, 0x1001)
        .expect("connect");
    for _ in 0..120 {
        let now = Instant::now();
        let _ = client.poll();
        server.step(now);
        if client.status() == ConnectionStatus::Connected {
            return client;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("client '{nick}' failed to connect to {addr}");
}

#[test]
fn v2_and_v3_clients_coexist_on_v3_server() {
    let tmp = unique_temp_dir("v2_v3_compat");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    // Legacy V2 client (never sends __americasm:lmp3:hello)
    let mut v2 = connect_client(&mut server, addr, "LegacyV2");
    // V3 client
    let mut v3 = connect_client(&mut server, addr, "ModernV3");

    let v2_pid = v2.local_player_id().expect("v2 pid");
    let v3_pid = v3.local_player_id().expect("v3 pid");

    // V3 client performs encrypted post-handshake LMP3 capability negotiation.
    let hello_payload = encode_lmp3_caps_payload(Lmp3Capabilities::ALL_KNOWN);
    v3.send_net_event(EVENT_LMP3_HELLO, &hello_payload)
        .expect("send lmp3 hello");
    let evs = step_pair(&mut server, &mut [&mut v2, &mut v3], 40, 5);

    let ack_caps = evs[1].iter().find_map(|ev| match ev {
        ClientEvent::NetEvent { name, payload, .. } if name == EVENT_LMP3_ACK => {
            parse_lmp3_caps_payload(payload)
        }
        _ => None,
    });
    assert_eq!(
        ack_caps,
        Some(Lmp3Capabilities::IMPLEMENTED),
        "V3 client must negotiate every implemented LMP3 capability, and only those"
    );
    assert!(
        !ack_caps.unwrap().contains(Lmp3Capabilities::ZSTD_FRAMES),
        "zstd frames are not implemented and must not be negotiated"
    );
    assert_eq!(
        server.client_lmp3_caps(v2_pid),
        Some(Lmp3Capabilities::NONE),
        "V2 client must stay cleanly in LMP2 fallback (caps == NONE)"
    );
    assert_eq!(
        server.client_lmp3_caps(v3_pid),
        Some(Lmp3Capabilities::IMPLEMENTED),
        "server must track V3 client negotiated caps"
    );

    // Both clients move and chat; V2 client must receive V3 snapshots and chat seamlessly.
    let s_v2 = PlayerState {
        pos: [10.0, 20.0, 30.0],
        seq: 1,
        ..PlayerState::default()
    };
    let _ = v2.send_local_state(&s_v2);

    let s_v3 = PlayerState {
        pos: [15.0, 25.0, 30.0],
        seq: 1,
        ..PlayerState::default()
    };
    let _ = v3.send_local_state(&s_v3);

    let _ = v2.send_chat("hello from V2");
    let _ = v3.send_chat("hello from V3");

    let evs2 = step_pair(&mut server, &mut [&mut v2, &mut v3], 50, 5);
    assert!(
        evs2[0]
            .iter()
            .any(|e| matches!(e, ClientEvent::Chat { message, .. } if message == "hello from V3")),
        "V2 client must receive V3 chat"
    );
    assert!(
        evs2[1]
            .iter()
            .any(|e| matches!(e, ClientEvent::Chat { message, .. } if message == "hello from V2")),
        "V3 client must receive V2 chat"
    );
    assert!(
        v2.remote_players().contains_key(&v3_pid),
        "V2 client must receive V3 player snapshots without breakage"
    );
    assert!(
        v3.remote_players().contains_key(&v2_pid),
        "V3 client must receive V2 player snapshots without breakage"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn onesync_infinity_scope_events_and_owner_epoch() {
    let tmp = unique_temp_dir("onesync_scope");
    let res_dir = tmp.join("resources").join("scope_watch");
    fs::create_dir_all(&res_dir).expect("mkdir");
    fs::write(
        res_dir.join("resource.toml"),
        r#"[resource]
name = "scope_watch"
version = "1.0.0"
api_version = 2

[scripts]
server = ["server.lua"]

[exports]
server = ["GetCounts"]
"#,
    )
    .expect("write manifest");
    fs::write(
        res_dir.join("server.lua"),
        r#"
local entered = 0
local left = 0
AddEventHandler("entityEnteredScope", function(observer, entId)
    entered = entered + 1
end)
AddEventHandler("entityLeftScope", function(observer, entId)
    left = left + 1
end)
exports("GetCounts", function()
    return entered .. ":" .. left
end)
"#,
    )
    .expect("write server.lua");

    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        resources_dir: tmp.join("resources"),
        ensured_resources: vec!["scope_watch".to_owned()],
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };

    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut c1 = connect_client(&mut server, addr, "Obs1");
    let mut c2 = connect_client(&mut server, addr, "Obs2");
    let p1 = c1.local_player_id().expect("p1");

    // Place both clients within 15 m (Near LOD) -> entityEnteredScope fires.
    let s1 = PlayerState {
        pos: [100.0, 100.0, 30.0],
        seq: 1,
        ..PlayerState::default()
    };
    let _ = c1.send_local_state(&s1);

    let mut s2 = PlayerState {
        pos: [110.0, 100.0, 30.0],
        seq: 1,
        ..PlayerState::default()
    };
    let _ = c2.send_local_state(&s2);

    let _ = step_pair(&mut server, &mut [&mut c1, &mut c2], 30, 5);

    // Move c2 beyond 350 m (> 300 m Culled) -> entityLeftScope fires.
    server.grant_anticheat_teleport_grace(
        c2.local_player_id().expect("p2"),
        [600.0, 600.0, 30.0],
        Instant::now(),
    );
    s2.pos = [600.0, 600.0, 30.0];
    s2.seq = 2;
    let _ = c2.send_local_state(&s2);
    let _ = step_pair(&mut server, &mut [&mut c1, &mut c2], 30, 5);

    let counts = server
        .resource_manager_mut()
        .call_export("scope_watch", "GetCounts", Vec::new())
        .expect("call GetCounts");
    let ScriptValue::Str(counts_str) = counts else {
        panic!("expected string from GetCounts, got {counts:?}");
    };
    let parts: Vec<u64> = counts_str
        .split(':')
        .map(|s| s.parse::<u64>().unwrap_or(0))
        .collect();
    assert!(
        parts[0] >= 2,
        "expected >=2 entityEnteredScope events, got {counts_str}"
    );
    assert!(
        parts[1] >= 2,
        "expected >=2 entityLeftScope events, got {counts_str}"
    );

    // Verify monotonic owner_epoch validation rejects stale epochs cleanly.
    let mut veh = VehicleState {
        net_id: NetEntityId::NONE,
        model: 0x5555,
        pos: [102.0, 100.0, 30.0],
        ..VehicleState::default()
    };
    let (veh_id, epoch1) = server
        .apply_vehicle_update_with_epoch(p1, 1, veh.clone(), 0.05)
        .expect("initial vehicle registration");
    assert_eq!(epoch1, 1);

    veh.net_id = veh_id;
    let stale_err = server
        .apply_vehicle_update_with_epoch(p1, 0, veh, 0.05)
        .expect_err("stale epoch 0 must be rejected when current epoch is 1");
    assert!(matches!(
        stale_err,
        VehicleAuthError::StaleEpoch {
            provided: 0,
            current: 1
        }
    ));

    let onesync_json = server.onesync_stats_json();
    assert!(onesync_json.contains(r#""mode":"infinity""#));
    assert!(onesync_json.contains(r#""stale_epoch_rejects_total":1"#));
    let prom = server.prometheus_metrics_text();
    assert!(prom.contains("americasm_onesync_spatial_entities"));
    assert!(prom.contains("americasm_onesync_scope_transitions_total"));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn anticheat_v2_live_hooks_grace_salted_bans_and_pcap() {
    let tmp = unique_temp_dir("ac_v2_live");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        max_players: 1,
        resources_dir: tmp.join("resources"),
        db_path: Some(tmp.join("server.db")),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };

    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut c1 = connect_client(&mut server, addr, "NormalRunner");
    let p1 = c1.local_player_id().expect("p1");

    // Start pcap capture via console command.
    let cmd = ServerCommand::parse("pcap start").expect("parse").unwrap();
    let (out, quit) = server.execute_command(cmd);
    assert!(!quit);
    assert!(out.contains("Started .ampcap"));

    // 1. Legitimate walking movement: MUST produce 0 false positives!
    for step_idx in 1..=6u32 {
        let st = PlayerState {
            pos: [step_idx as f32 * 0.4, 0.0, 30.0],
            vel: [4.0, 0.0, 0.0],
            seq: step_idx,
            ..PlayerState::default()
        };
        let _ = c1.send_local_state(&st);
        let _ = step_pair(&mut server, &mut [&mut c1], 6, 10);
    }
    assert_eq!(
        server.anticheat_findings().len(),
        0,
        "normal walking movement must suffer 0 false positives"
    );

    // 2. Blatant teleport jump (> 600 m in one tick): triggers AC v3 Teleport finding in safe default Log mode!
    let tp_st = PlayerState {
        pos: [800.0, 800.0, 30.0],
        seq: 100,
        ..PlayerState::default()
    };
    let _ = c1.send_local_state(&tp_st);
    let _ = step_pair(&mut server, &mut [&mut c1], 15, 5);
    assert!(
        !server.anticheat_findings().is_empty(),
        "blatant 800m teleport must record an Anti-Cheat v3 finding"
    );
    let first = &server.anticheat_findings()[0];
    assert_eq!(first.player_id, p1);
    assert_eq!(first.rule, "Teleport");
    assert_eq!(first.action, "Log");
    assert!(
        first.clip_path.is_some(),
        "AC finding must attach auto-captured .ampcap clip metadata"
    );

    // 2b. Walking on from the jump target and further jumps within the throttle window must not
    // flood findings/clips/audit lines (Warn mode re-anchors; emission is throttled per rule).
    for (i, x) in [800.4f32, 800.8, 1_600.0, 2_400.0].into_iter().enumerate() {
        let st = PlayerState {
            pos: [x, 800.0, 30.0],
            seq: 101 + i as u32,
            ..PlayerState::default()
        };
        let _ = c1.send_local_state(&st);
        let _ = step_pair(&mut server, &mut [&mut c1], 6, 5);
    }
    assert_eq!(
        server.anticheat_findings().len(),
        1,
        "one Warn-mode teleport burst must emit a single throttled finding"
    );

    // 3. Stop pcap & trigger SQLite hot backup via console commands.
    let (pcap_out, _) = server.execute_command(ServerCommand::parse("pcap stop").unwrap().unwrap());
    assert!(
        pcap_out.contains(".ampcap"),
        "pcap stop must write .ampcap file: {pcap_out}"
    );
    let (bk_out, _) = server.execute_command(ServerCommand::parse("backup").unwrap().unwrap());
    assert!(
        bk_out.contains("SQLite hot backup completed"),
        "backup command must succeed: {bk_out}"
    );

    // 4. SaltedBanMatcher rejects banned identity token without storing plaintext.
    let banned_id = PlayerIdentity::generate().expect("gen banned id");
    server.salted_bans_mut().add_ban_tokens(
        "ban-v3-1",
        "salted test ban",
        &[banned_id.id().as_str()],
    );
    assert!(
        server
            .salted_bans_mut()
            .match_tokens(&[banned_id.id().as_str()])
            .is_some()
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn webpanel_v3_endpoints_and_zero_gradients() {
    assert!(
        !BUILTIN_PANEL_CSS.to_ascii_lowercase().contains("gradient("),
        "Flat Industrial WebPanel CSS must contain 0 gradient("
    );
    assert!(
        !BUILTIN_PANEL_HTML
            .to_ascii_lowercase()
            .contains("gradient("),
        "Flat Industrial WebPanel HTML must contain 0 gradient("
    );
    assert!(
        !BUILTIN_PANEL_JS.to_ascii_lowercase().contains("gradient("),
        "Flat Industrial WebPanel JS must contain 0 gradient("
    );
    assert!(BUILTIN_PANEL_HTML.contains(r#"data-tab="onesync""#));
    assert!(BUILTIN_PANEL_HTML.contains(r#"data-tab="anticheat""#));
    assert!(BUILTIN_PANEL_HTML.contains(r#"id="btn-backup""#));

    let tmp = unique_temp_dir("webpanel_v3");
    let token = "v3-wire-test-admin-token-0123456789";
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        admin_api_bind: "127.0.0.1:0".to_owned(),
        admin_api_token: Some(token.to_owned()),
        resources_dir: tmp.join("resources"),
        db_path: Some(tmp.join("panel.db")),
        backup_dir: tmp.join("backups"),
        pcap_dir: tmp.join("netdumps"),
        ..ServerConfig::default()
    };

    let mut server = Server::bind(cfg).expect("bind server");
    let admin_addr = server.admin_http_addr().expect("admin addr");

    let (ac_status, ac_body) =
        run_http_against_server(&mut server, admin_addr, "GET", "/v1/anticheat", token, None);
    assert_eq!(ac_status, 200);
    assert!(ac_body.contains(r#""enabled":true"#));
    assert!(ac_body.contains(r#""violations_total":0"#));

    let (os_status, os_body) =
        run_http_against_server(&mut server, admin_addr, "GET", "/v1/onesync", token, None);
    assert_eq!(os_status, 200);
    assert!(os_body.contains(r#""max_peds_cap":64"#));
    assert!(os_body.contains(r#""max_vehicles_cap":64"#));

    let (bk_status, bk_body) = run_http_against_server(
        &mut server,
        admin_addr,
        "POST",
        "/v1/backup",
        token,
        Some("{}"),
    );
    assert_eq!(bk_status, 200);
    assert!(bk_body.contains(r#""ok":true"#));

    let _ = fs::remove_dir_all(&tmp);
}

fn run_http_against_server(
    server: &mut Server,
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: &str,
    body: Option<&str>,
) -> (u16, String) {
    let method_owned = method.to_owned();
    let path_owned = path.to_owned();
    let token_owned = token.to_owned();
    let body_owned = body.map(str::to_owned);
    let handle = thread::spawn(move || {
        admin_http_request(
            addr,
            &method_owned,
            &path_owned,
            Some(&token_owned),
            body_owned.as_deref(),
        )
        .expect("admin_http_request")
    });
    for _ in 0..200 {
        server.step(Instant::now());
        if handle.is_finished() {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    handle.join().expect("join http thread")
}

#[test]
fn get_player_identifiers_signed_resources_and_masterlist_v2() {
    let tmp = unique_temp_dir("ids_signed_ml2");
    let res_dir = tmp.join("resources").join("id_probe");
    fs::create_dir_all(&res_dir).expect("mkdir");
    let manifest_path = res_dir.join("resource.toml");
    fs::write(
        &manifest_path,
        r#"[resource]
name = "id_probe"
version = "1.0.0"
api_version = 2

[scripts]
server = ["server.lua"]

[exports]
server = ["ListIds"]
"#,
    )
    .expect("write manifest");
    fs::write(
        res_dir.join("server.lua"),
        r#"
exports("ListIds", function(pid)
    local ids = GetPlayerIdentifiers(pid)
    return table.concat(ids, ",")
end)
"#,
    )
    .expect("write lua");

    // 1. When require_signed_resources = true and no .sig.json exists, resource start MUST fail closed!
    let signer = PlayerIdentity::generate().expect("gen signer");
    let pub_hex: String = signer
        .verifying_key_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    let strict_cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        resources_dir: tmp.join("resources"),
        require_signed_resources: true,
        resource_signing_pubkeys: vec![pub_hex.clone()],
        masterlist_v2_enabled: true,
        masterlist_region: "US".to_owned(),
        masterlist_language: "en".to_owned(),
        masterlist_tags: vec!["roleplay".to_owned(), "v3".to_owned()],
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(strict_cfg).expect("bind strict server");

    let (start_out, _) = server.execute_command(ServerCommand::Start("id_probe".to_owned()));
    assert!(
        start_out.contains("failed Ed25519 .sig.json") || start_out.contains("Failed"),
        "unsigned resource must be rejected when require_signed_resources=true: {start_out}"
    );

    // 2. Manifest-only signature (without covering scripts) MUST be rejected;
    //    full bundle tree Ed25519 .sig.json starts cleanly!
    let manifest_only =
        sign_asi_file(&manifest_path, "1.0.0", &signer).expect("sign resource.toml");
    manifest_only
        .save_json(&AsiReleaseSignature::default_sidecar_path(&manifest_path))
        .expect("write manifest-only .sig.json");
    let (start_manifest_only, _) =
        server.execute_command(ServerCommand::Start("id_probe".to_owned()));
    assert!(
        start_manifest_only.contains("Failed"),
        "manifest-only signature must be rejected: {start_manifest_only}"
    );

    americasm_server::resource_mgr::sign_resource_bundle(&res_dir, "1.0.0", &signer)
        .expect("sign full resource bundle tree");
    let (start_ok, _) = server.execute_command(ServerCommand::Start("id_probe".to_owned()));
    assert!(
        start_ok.contains("Started"),
        "signed resource must start cleanly: {start_ok}"
    );

    // 3. Connect player, attach verified FederatedIdentity tokens, and verify GetPlayerIdentifiers(pid).
    let addr = server.local_addr();
    let c1 = connect_client(&mut server, addr, "FedUser");
    let p1 = c1.local_player_id().expect("p1");
    let attached = server
        .set_client_federated_identities(
            p1,
            &["discord:12345678901234567", "steam:11000010abcdef12"],
        )
        .expect("attach federated identities");
    assert_eq!(attached.len(), 2);

    let res = server
        .resource_manager_mut()
        .call_export(
            "id_probe",
            "ListIds",
            vec![ScriptValue::Int(i64::from(p1.raw()))],
        )
        .expect("call ListIds");
    let ScriptValue::Str(joined) = res else {
        panic!("expected string from ListIds, got {res:?}");
    };
    assert!(
        joined.starts_with("cta:"),
        "first identifier must be cta:<hex>: {joined}"
    );
    assert!(joined.contains("discord:12345678901234567"));
    assert!(joined.contains("steam:11000010abcdef12"));
    assert!(
        !joined.contains("ip:"),
        "player addresses stay out of scripts unless script_player_ips is set: {joined}"
    );

    // 4. Masterlist v2 SignedServerHeartbeat verification.
    let hb_v2 = server
        .build_signed_heartbeat_v2()
        .expect("build Masterlist v2 heartbeat");
    hb_v2
        .verify(hb_v2.payload.timestamp_s)
        .expect("Masterlist v2 heartbeat must pass Ed25519 verification");
    assert_eq!(hb_v2.payload.players, 1);
    assert_eq!(hb_v2.payload.region, "US");
    assert_eq!(hb_v2.payload.language, "en");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn script_player_ips_opt_in_exposes_canonical_ip_identifier_to_server_lua() {
    let tmp = std::env::temp_dir().join(format!(
        "americasm_v3_script_player_ips_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let res_dir = tmp.join("resources");
    let probe = res_dir.join("ip_probe");
    fs::create_dir_all(probe.join("server")).unwrap();
    fs::write(
        probe.join("resource.toml"),
        r#"[resource]
api_version = 2
name = "ip_probe"
version = "1.0.0"

[scripts]
server = ["server/main.lua"]

[exports]
server = ["InspectIds"]
"#,
    )
    .unwrap();
    fs::write(
        probe.join("server/main.lua"),
        r#"exports("InspectIds", function(pid)
    local all = table.concat(GetPlayerIdentifiers(pid), ",")
    local ip = GetPlayerIdentifierByType(pid, "ip") or ""
    local count = GetNumPlayerIdentifiers(pid)
    return all .. "|" .. ip .. "|" .. tostring(count)
end)
"#,
    )
    .unwrap();

    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        resources_dir: res_dir,
        script_player_ips: true,
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server with script_player_ips=true");
    let (start_out, _) = server.execute_command(ServerCommand::Start("ip_probe".to_owned()));
    assert!(
        start_out.contains("Started"),
        "ip_probe must start cleanly: {start_out}"
    );
    let addr = server.local_addr();
    let c1 = connect_client(&mut server, addr, "IpOptInUser");
    let p1 = c1.local_player_id().expect("p1");

    let res = server
        .resource_manager_mut()
        .call_export(
            "ip_probe",
            "InspectIds",
            vec![ScriptValue::Int(i64::from(p1.raw()))],
        )
        .expect("call InspectIds");
    let ScriptValue::Str(summary) = res else {
        panic!("expected string from InspectIds, got {res:?}");
    };
    let parts: Vec<&str> = summary.split('|').collect();
    assert_eq!(parts.len(), 3, "unexpected summary: {summary}");
    assert!(parts[0].starts_with("cta:"), "missing cta id: {summary}");
    assert!(
        parts[0].contains("ip:127.0.0.1"),
        "expected ip:127.0.0.1 when script_player_ips=true: {summary}"
    );
    assert_eq!(parts[1], "ip:127.0.0.1");
    assert_eq!(parts[2], "2");

    let _ = fs::remove_dir_all(&tmp);
}

fn negotiate_v3(server: &mut Server, client: &mut ClientTransport) {
    let hello_payload = encode_lmp3_caps_payload(Lmp3Capabilities::ALL_KNOWN);
    client
        .send_net_event(EVENT_LMP3_HELLO, &hello_payload)
        .expect("send lmp3 hello");
    let _ = step_pair(server, &mut [client], 25, 4);
}

#[test]
fn v3_entity_spawn_ack_and_ownership_epoch_fencing_live() {
    let tmp = unique_temp_dir("v3_epoch_spawn_ack");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut owner = connect_client(&mut server, addr, "EpochOwner");
    let mut peer = connect_client(&mut server, addr, "EpochPeer");
    negotiate_v3(&mut server, &mut owner);
    negotiate_v3(&mut server, &mut peer);
    let owner_pid = owner.local_player_id().expect("owner pid");
    let peer_pid = peer.local_player_id().expect("peer pid");

    // Owner starts at [0, 0, 10] and spawns a vehicle at [5, 0, 10].
    let _ = owner.send_local_state(&PlayerState {
        pos: [0.0, 0.0, 10.0],
        seq: 1,
        ..PlayerState::default()
    });
    let _ = peer.send_local_state(&PlayerState {
        pos: [120.0, 0.0, 10.0],
        seq: 1,
        ..PlayerState::default()
    });
    let _ = owner.send_vehicle_state(&VehicleState {
        net_id: NetEntityId::NONE,
        owner: owner_pid,
        model: americasm_server::rage9_archetype_hash("sultan"),
        pos: [5.0, 0.0, 10.0],
        rot_quat: [0.0, 0.0, 0.0, 1.0],
        ..VehicleState::default()
    });
    let _ = step_pair(&mut server, &mut [&mut owner, &mut peer], 30, 5);
    let veh_id = *owner
        .vehicles()
        .keys()
        .chain(peer.vehicles().keys())
        .next()
        .expect("vehicle must be spawned and replicated");
    assert_eq!(server.stats().active_vehicles, 1);

    // Move owner past 220 m migration radius (245 m away) and peer right next to the car (6 m) WITHOUT spawn ACK.
    server.grant_anticheat_teleport_grace(owner_pid, [250.0, 0.0, 10.0], Instant::now());
    server.grant_anticheat_teleport_grace(peer_pid, [6.0, 0.0, 10.0], Instant::now());
    let _ = owner.send_local_state(&PlayerState {
        pos: [250.0, 0.0, 10.0],
        seq: 2,
        ..PlayerState::default()
    });
    let _ = peer.send_local_state(&PlayerState {
        pos: [6.0, 0.0, 10.0],
        seq: 2,
        ..PlayerState::default()
    });
    let _ = step_pair(&mut server, &mut [&mut owner, &mut peer], 30, 5);

    // Without V3_ENTITY_SPAWN_ACK, ownership MUST NOT have migrated to peer!
    assert!(
        !server.client_spawned_entity(peer_pid, veh_id),
        "peer has not sent spawn ACK yet"
    );
    assert_eq!(
        peer.entity_owner_epoch(veh_id),
        None,
        "ownership must NOT migrate to V3 peer before EntitySpawnedAck"
    );

    // Now peer ACKs spawning the vehicle locally -> ownership migrates with monotonic epoch!
    peer.send_entity_spawn_ack(&[veh_id])
        .expect("send spawn ack");
    let _ = step_pair(&mut server, &mut [&mut owner, &mut peer], 35, 5);
    assert!(server.client_spawned_entity(peer_pid, veh_id));
    let new_epoch = peer
        .entity_owner_epoch(veh_id)
        .expect("peer must receive EVENT_LMP3_OWNERSHIP_EPOCH after migration");
    assert!(new_epoch >= 2, "owner_epoch must increment monotonically: {new_epoch}");

    // Old owner sends a stale-epoch update -> rejected cleanly and counted!
    let _ = owner.send_vehicle_epoch_update(&VehicleEpochUpdateWire {
        net_id: veh_id,
        owner_epoch: new_epoch - 1,
        model: americasm_server::rage9_archetype_hash("sultan"),
        pos: [999.0, 999.0, 10.0],
        rot_quat: [0.0, 0.0, 0.0, 1.0],
        vel: [0.0; 3],
    });
    // New owner sends a fresh-epoch update -> accepted!
    let _ = peer.send_vehicle_epoch_update(&VehicleEpochUpdateWire {
        net_id: veh_id,
        owner_epoch: new_epoch,
        model: americasm_server::rage9_archetype_hash("sultan"),
        pos: [12.0, 3.0, 10.0],
        rot_quat: [0.0, 0.0, 0.0, 1.0],
        vel: [1.0, 0.0, 0.0],
    });
    let _ = step_pair(&mut server, &mut [&mut owner, &mut peer], 30, 5);

    let pos = server.vehicle_pos(veh_id).expect("vehicle pos");
    assert!(
        (pos[0] - 12.0).abs() < 1.0 && (pos[1] - 3.0).abs() < 1.0,
        "fresh epoch update must win over stale owner update; got {pos:?}"
    );
    let stats_json = server.onesync_stats_json();
    assert!(
        !stats_json.contains(r#""stale_epoch_rejects_total":0"#),
        "stale epoch update must increment stale_epoch_rejects_total: {stats_json}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn v3_vehicle_extended_change_only_relay_and_scope_enter_catchup() {
    let tmp = unique_temp_dir("v3_veh_ext");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut owner = connect_client(&mut server, addr, "ExtOwner");
    let mut near_v3 = connect_client(&mut server, addr, "ExtNearV3");
    let mut far_v3 = connect_client(&mut server, addr, "ExtFarV3");
    negotiate_v3(&mut server, &mut owner);
    negotiate_v3(&mut server, &mut near_v3);
    negotiate_v3(&mut server, &mut far_v3);

    let owner_pid = owner.local_player_id().expect("owner pid");
    let far_pid = far_v3.local_player_id().expect("far pid");

    let _ = owner.send_local_state(&PlayerState {
        pos: [0.0, 0.0, 10.0],
        seq: 1,
        ..PlayerState::default()
    });
    let _ = near_v3.send_local_state(&PlayerState {
        pos: [20.0, 0.0, 10.0],
        seq: 1,
        ..PlayerState::default()
    });
    let _ = far_v3.send_local_state(&PlayerState {
        pos: [900.0, 0.0, 10.0],
        seq: 1,
        ..PlayerState::default()
    });
    let _ = owner.send_vehicle_state(&VehicleState {
        net_id: NetEntityId::NONE,
        owner: owner_pid,
        model: americasm_server::rage9_archetype_hash("cheetah"),
        pos: [5.0, 0.0, 10.0],
        rot_quat: [0.0, 0.0, 0.0, 1.0],
        ..VehicleState::default()
    });
    let _ = step_pair(&mut server, &mut [&mut owner, &mut near_v3, &mut far_v3], 30, 5);
    let veh_id = *near_v3
        .vehicles()
        .keys()
        .next()
        .expect("near_v3 must see vehicle");

    // Owner sends extended damage + plate + 5-category look recipe delta.
    let delta = VehicleExtendedDelta {
        net_id: veh_id,
        dirty_mask: veh_ext_dirty::ENGINE_HEALTH
            | veh_ext_dirty::TYRE_BURST_MASK
            | veh_ext_dirty::PLATE
            | veh_ext_dirty::LOOK_RECIPE,
        engine_health: 0.45,
        tyre_burst_mask: 0x05,
        plate: "VICE 86".to_owned(),
        look_recipe: VehicleLookRecipe {
            paint1_colour: 27,
            paint2_colour: 111,
            paint3_colour: 12,
            paint1_type: 1,
            livery_hash: 0x1122_3344_5566_7788,
        },
        ..VehicleExtendedDelta::default()
    };
    owner
        .send_vehicle_extended_delta(&delta)
        .expect("send veh ext");
    let _ = step_pair(&mut server, &mut [&mut owner, &mut near_v3, &mut far_v3], 30, 5);

    let near_ext = near_v3
        .vehicle_extended(veh_id)
        .expect("in-scope V3 peer must receive extended vehicle delta");
    assert!((near_ext.engine_health - 0.45).abs() < 0.01);
    assert_eq!(near_ext.tyre_burst_mask, 0x05);
    assert_eq!(near_ext.plate, "VICE 86");
    assert_eq!(near_ext.look_recipe.livery_hash, 0x1122_3344_5566_7788);
    assert!(
        far_v3.vehicle_extended(veh_id).is_none(),
        "out-of-scope V3 peer must NOT receive extended vehicle delta"
    );

    // Non-owner tampering must be silently ignored.
    let spoof = VehicleExtendedDelta {
        net_id: veh_id,
        dirty_mask: veh_ext_dirty::PLATE,
        plate: "HACKED".to_owned(),
        ..VehicleExtendedDelta::default()
    };
    let _ = near_v3.send_vehicle_extended_delta(&spoof);
    let _ = step_pair(&mut server, &mut [&mut owner, &mut near_v3, &mut far_v3], 20, 5);
    assert_eq!(
        server.vehicle_extended_state(veh_id).unwrap().plate,
        "VICE 86",
        "non-owner extended delta must be ignored"
    );

    // Far V3 peer enters scope -> lazily receives non-default extended state!
    server.grant_anticheat_teleport_grace(far_pid, [25.0, 0.0, 10.0], Instant::now());
    let _ = far_v3.send_local_state(&PlayerState {
        pos: [25.0, 0.0, 10.0],
        seq: 2,
        ..PlayerState::default()
    });
    let _ = step_pair(&mut server, &mut [&mut owner, &mut near_v3, &mut far_v3], 35, 5);
    let far_ext = far_v3
        .vehicle_extended(veh_id)
        .expect("V3 peer entering scope must lazily receive extended vehicle state");
    assert_eq!(far_ext.plate, "VICE 86");
    assert_eq!(far_ext.tyre_burst_mask, 0x05);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn v4_vehicle_deform_relays_from_owner_only_and_catches_up_on_scope_enter() {
    use americasm_proto::facet::{FACET_VEH_DEFORM, FacetDelta, FacetTarget};
    use americasm_proto::vehicle_deform::{assemble, encode_block};

    let tmp = unique_temp_dir("v4_veh_deform");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut owner = connect_client(&mut server, addr, "DentOwner");
    let mut near = connect_client(&mut server, addr, "DentNear");
    let mut far = connect_client(&mut server, addr, "DentFar");
    negotiate_v3(&mut server, &mut owner);
    negotiate_v3(&mut server, &mut near);
    negotiate_v3(&mut server, &mut far);
    let owner_pid = owner.local_player_id().expect("owner pid");
    let far_pid = far.local_player_id().expect("far pid");

    for (c, x) in [(&mut owner, 0.0), (&mut near, 20.0), (&mut far, 900.0)] {
        let _ = c.send_local_state(&PlayerState {
            pos: [x, 0.0, 10.0],
            seq: 1,
            ..PlayerState::default()
        });
    }
    let _ = owner.send_vehicle_state(&VehicleState {
        net_id: NetEntityId::NONE,
        owner: owner_pid,
        model: americasm_server::rage9_archetype_hash("cheetah"),
        pos: [5.0, 0.0, 10.0],
        rot_quat: [0.0, 0.0, 0.0, 1.0],
        ..VehicleState::default()
    });
    let _ = step_pair(&mut server, &mut [&mut owner, &mut near, &mut far], 30, 5);
    let veh_id = *near.vehicles().keys().next().expect("near must see vehicle");

    let target = FacetTarget::Entity(veh_id);
    let block = |payload: Vec<u8>| FacetDelta {
        target,
        facet: FACET_VEH_DEFORM,
        sub: 0,
        epoch: 0,
        seq: 0,
        payload,
    };
    let mut points = [[0i16; 3]; 64];
    points[7] = [0, -120, 30];
    owner
        .send_facets(vec![block(encode_block(64, &points))])
        .expect("send dent");
    let _ = step_pair(&mut server, &mut [&mut owner, &mut near, &mut far], 30, 5);
    assert!(
        near.facet_rev(target, FACET_VEH_DEFORM).is_some(),
        "in-scope peer must receive the dent"
    );
    let near_state = assemble(near.facet_subs(target, FACET_VEH_DEFORM));
    assert_eq!(near_state.point_count, 64);
    assert_eq!(near_state.offsets.get(&7), Some(&[0, -120, 30]));
    assert!(
        far.facet_rev(target, FACET_VEH_DEFORM).is_none(),
        "out-of-scope peer must not receive the dent"
    );

    // A bystander who neither drives nor owns the car must not be able to repair it.
    let _ = near.send_facets(vec![block(Vec::new())]);
    let _ = step_pair(&mut server, &mut [&mut owner, &mut near, &mut far], 20, 5);

    server.grant_anticheat_teleport_grace(far_pid, [25.0, 0.0, 10.0], Instant::now());
    let _ = far.send_local_state(&PlayerState {
        pos: [25.0, 0.0, 10.0],
        seq: 2,
        ..PlayerState::default()
    });
    let _ = step_pair(&mut server, &mut [&mut owner, &mut near, &mut far], 35, 5);
    assert!(
        far.facet_rev(target, FACET_VEH_DEFORM).is_some(),
        "peer entering scope must catch up on the dent"
    );
    let far_state = assemble(far.facet_subs(target, FACET_VEH_DEFORM));
    assert_eq!(
        far_state.offsets.get(&7),
        Some(&[0, -120, 30]),
        "a non-owner clear must be ignored"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn v4_broken_props_reach_the_bucket_replay_late_and_reset_on_bucket_change() {
    use americasm_proto::facet::{FACET_WORLD_PROP, FacetDelta, FacetTarget, encode_prop, prop_key};

    let tmp = unique_temp_dir("v4_world_prop");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut breaker = connect_client(&mut server, addr, "PropBreaker");
    let mut far = connect_client(&mut server, addr, "PropFar");
    negotiate_v3(&mut server, &mut breaker);
    negotiate_v3(&mut server, &mut far);
    let far_pid = far.local_player_id().expect("far pid");
    for (c, x) in [(&mut breaker, 0.0), (&mut far, 900.0)] {
        let _ = c.send_local_state(&PlayerState {
            pos: [x, 0.0, 10.0],
            seq: 1,
            ..PlayerState::default()
        });
    }
    let _ = step_pair(&mut server, &mut [&mut breaker, &mut far], 20, 5);

    let prop = |model: u32, pos: [f32; 3]| FacetDelta {
        target: FacetTarget::World(prop_key(model, pos)),
        facet: FACET_WORLD_PROP,
        sub: 0,
        epoch: 0,
        seq: 0,
        payload: encode_prop(model, pos),
    };
    let fence = prop(0x1234_5678, [12.0, 3.0, 10.0]);
    // Too far from the reporter, and a key that does not match its payload: both refused.
    let mut wrong_key = prop(0x1234_5678, [14.0, 3.0, 10.0]);
    wrong_key.target = FacetTarget::World(99);
    breaker
        .send_facets(vec![fence.clone(), prop(0x9999, [600.0, 0.0, 10.0]), wrong_key])
        .expect("send props");
    let _ = step_pair(&mut server, &mut [&mut breaker, &mut far], 30, 5);
    let seen = far.world_facets(FACET_WORLD_PROP);
    assert_eq!(seen.len(), 1, "only the nearby, well-keyed break is relayed: {seen:?}");
    assert_eq!(seen[0].1, fence.payload.as_slice());

    // A late joiner gets the break that happened before it came.
    let mut late = connect_client(&mut server, addr, "PropLate");
    negotiate_v3(&mut server, &mut late);
    let _ = late.send_local_state(&PlayerState {
        pos: [400.0, 0.0, 10.0],
        seq: 1,
        ..PlayerState::default()
    });
    let _ = step_pair(&mut server, &mut [&mut breaker, &mut far, &mut late], 40, 5);
    assert_eq!(late.world_facets(FACET_WORLD_PROP).len(), 1, "late joiner catches up");

    // Another bucket has its own world: the old breaks are reset.
    assert!(server.set_player_routing_bucket(far_pid, 7));
    let _ = step_pair(&mut server, &mut [&mut breaker, &mut far, &mut late], 40, 5);
    assert!(
        far.world_facets(FACET_WORLD_PROP).is_empty(),
        "a bucket change forgets the old bucket's breaks"
    );
    assert_eq!(late.world_facets(FACET_WORLD_PROP).len(), 1);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn v4_ped_anim_is_self_only_relays_in_scope_and_replays_on_scope_enter() {
    use americasm_proto::facet::{FACET_PED_ANIM, FacetDelta, FacetTarget, PedAnim};

    let tmp = unique_temp_dir("v4_ped_anim");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut actor = connect_client(&mut server, addr, "AnimActor");
    let mut near = connect_client(&mut server, addr, "AnimNear");
    let mut far = connect_client(&mut server, addr, "AnimFar");
    negotiate_v3(&mut server, &mut actor);
    negotiate_v3(&mut server, &mut near);
    negotiate_v3(&mut server, &mut far);
    let actor_pid = actor.local_player_id().expect("actor pid");
    let far_pid = far.local_player_id().expect("far pid");
    for (c, x) in [(&mut actor, 0.0), (&mut near, 20.0), (&mut far, 900.0)] {
        let _ = c.send_local_state(&PlayerState {
            pos: [x, 0.0, 10.0],
            seq: 1,
            ..PlayerState::default()
        });
    }
    let _ = step_pair(&mut server, &mut [&mut actor, &mut near, &mut far], 30, 5);

    let target = FacetTarget::Player(actor_pid);
    let anim = |payload: Vec<u8>| FacetDelta {
        target,
        facet: FACET_PED_ANIM,
        sub: 0,
        epoch: 0,
        seq: 0,
        payload,
    };
    let smoking = PedAnim {
        dict: "amb@world_human_smoking@male@idle_a".into(),
        clip: "idle_c".into(),
        flags: 49,
        duration_ms: -1,
        blend_in: 8.0,
    };
    actor
        .send_facets(vec![anim(smoking.encode())])
        .expect("send anim");
    let _ = step_pair(&mut server, &mut [&mut actor, &mut near, &mut far], 30, 5);
    let got = near.facet_subs(target, FACET_PED_ANIM);
    assert_eq!(got.len(), 1, "in-scope peer gets the animation");
    assert_eq!(PedAnim::decode(got[0].1), Some(smoking.clone()));
    assert!(far.facet_rev(target, FACET_PED_ANIM).is_none(), "out of scope");

    // Nobody can set or stop another player's animation.
    let _ = near.send_facets(vec![anim(Vec::new())]);
    let _ = step_pair(&mut server, &mut [&mut actor, &mut near, &mut far], 20, 5);

    server.grant_anticheat_teleport_grace(far_pid, [25.0, 0.0, 10.0], Instant::now());
    let _ = far.send_local_state(&PlayerState {
        pos: [25.0, 0.0, 10.0],
        seq: 2,
        ..PlayerState::default()
    });
    let _ = step_pair(&mut server, &mut [&mut actor, &mut near, &mut far], 35, 5);
    let late = far.facet_subs(target, FACET_PED_ANIM);
    assert_eq!(late.len(), 1, "a viewer coming into scope catches up");
    assert_eq!(PedAnim::decode(late[0].1), Some(smoking));

    actor.send_facets(vec![anim(Vec::new())]).expect("stop");
    let _ = step_pair(&mut server, &mut [&mut actor, &mut near, &mut far], 30, 5);
    assert!(near.facet_subs(target, FACET_PED_ANIM).is_empty(), "stop reaches viewers");
    assert!(far.facet_subs(target, FACET_PED_ANIM).is_empty());

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn v3_slim_seated_snapshot_hydrates_and_preserves_2_0_crossplay() {
    let tmp = unique_temp_dir("v3_slim_seated");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut driver = connect_client(&mut server, addr, "SlimDriver");
    let mut obs_v3 = connect_client(&mut server, addr, "SlimObsV3");
    let mut obs_v2 = connect_client(&mut server, addr, "LegacyObsV2");
    negotiate_v3(&mut server, &mut driver);
    negotiate_v3(&mut server, &mut obs_v3);
    // obs_v2 stays on legacy 2.0.0 (no EVENT_LMP3_HELLO).

    let driver_pid = driver.local_player_id().expect("driver pid");
    let sultan_hash = americasm_server::rage9_archetype_hash("sultan");

    let _ = driver.send_local_state(&PlayerState {
        pos: [10.0, 20.0, 30.0],
        seq: 1,
        ..PlayerState::default()
    });
    let _ = obs_v3.send_local_state(&PlayerState {
        pos: [15.0, 20.0, 30.0],
        seq: 1,
        ..PlayerState::default()
    });
    let _ = obs_v2.send_local_state(&PlayerState {
        pos: [18.0, 20.0, 30.0],
        seq: 1,
        ..PlayerState::default()
    });
    let _ = driver.send_vehicle_state(&VehicleState {
        net_id: NetEntityId::NONE,
        owner: driver_pid,
        model: sultan_hash,
        pos: [10.0, 20.0, 30.0],
        rot_quat: [0.0, 0.0, 0.0, 1.0],
        ..VehicleState::default()
    });
    let _ = step_pair(&mut server, &mut [&mut driver, &mut obs_v3, &mut obs_v2], 30, 5);
    let veh_id = *obs_v3
        .vehicles()
        .keys()
        .next()
        .expect("vehicle replicated");

    // Driver enters the vehicle and drives smoothly.
    let _ = driver.send_local_state(&PlayerState {
        pos: [10.5, 20.0, 30.0],
        flags: player_flags::IN_VEHICLE,
        veh_net_id: veh_id,
        seat_idx: 0,
        veh_model: sultan_hash,
        veh_pos: [10.5, 20.0, 30.0],
        seq: 2,
        ..PlayerState::default()
    });
    let _ = driver.send_vehicle_state(&VehicleState {
        net_id: veh_id,
        owner: driver_pid,
        model: sultan_hash,
        pos: [10.5, 20.0, 30.0],
        rot_quat: [0.0, 0.0, 0.0, 1.0],
        ..VehicleState::default()
    });
    let _ = step_pair(&mut server, &mut [&mut driver, &mut obs_v3, &mut obs_v2], 30, 5);

    // Both V3 (slim TAG_COMPACT_STATE_SNAPSHOT_V3 hydrated from vehicles) and V2 (full) see exact seat & model!
    let v3_view = obs_v3
        .remote_players()
        .get(&driver_pid)
        .and_then(|rp| rp.latest_state())
        .expect("V3 observer sees seated driver");
    assert_eq!(v3_view.veh_net_id, veh_id);
    assert_eq!(v3_view.seat_idx, 0);
    assert_eq!(v3_view.veh_model, sultan_hash);

    let v2_view = obs_v2
        .remote_players()
        .get(&driver_pid)
        .and_then(|rp| rp.latest_state())
        .expect("2.0 observer sees seated driver");
    assert_eq!(v2_view.veh_net_id, veh_id);
    assert_eq!(v2_view.seat_idx, 0);
    assert_eq!(v2_view.veh_model, sultan_hash);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn v3_graceful_restart_holding_and_signed_priority_reconnect_token_live() {
    let tmp = unique_temp_dir("v3_graceful_restart");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        max_players: 2,
        tick_rate_hz: 50,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let id_a = PlayerIdentity::generate().expect("id a");
    let id_a_str = id_a.id().as_str().to_owned();
    let mut client_a = ClientTransport::new();
    client_a.set_identity(id_a.clone());
    client_a.connect(&addr.to_string(), "PriorityA", 0x1001).expect("connect a");
    for _ in 0..100 {
        let _ = client_a.poll();
        server.step(Instant::now());
        if client_a.status() == ConnectionStatus::Connected {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(client_a.status(), ConnectionStatus::Connected);

    let mut client_b = connect_client(&mut server, addr, "PeerB");
    let _ = step_pair(&mut server, &mut [&mut client_a, &mut client_b], 15, 4);
    assert_eq!(server.client_count(), 2);

    // Announce graceful restart -> server signs per-player Ed25519 ReconnectPriorityToken.
    let issued = server.announce_graceful_restart(15, "Scheduled hotfix", 300, Instant::now());
    assert_eq!(issued.len(), 2);
    let _ = step_pair(&mut server, &mut [&mut client_a, &mut client_b], 25, 5);

    let notice = client_a
        .last_server_restarting()
        .expect("client A must receive ServerRestarting notice")
        .clone();
    assert_eq!(notice.reconnect_after_s, 15);
    assert_eq!(notice.reason, "Scheduled hotfix");
    let now_unix = americasm_server::bans::BanList::now_unix_secs();
    assert!(
        notice
            .priority_token
            .verify(&server.server_ed25519_pubkey(), &id_a_str, now_unix),
        "issued ReconnectPriorityToken must verify against server Ed25519 pubkey"
    );

    // Tampered token and wrong identity must be rejected; single-use nonce prevents replay.
    let mut forged = notice.priority_token.clone();
    forged.signature[0] ^= 0x80;
    assert!(!server.verify_and_grant_reconnect_token(&forged, &id_a_str, now_unix, Instant::now()));
    assert!(!server.verify_and_grant_reconnect_token(
        &notice.priority_token,
        "cta:someone_else",
        now_unix,
        Instant::now()
    ));
    assert!(server.verify_and_grant_reconnect_token(
        &notice.priority_token,
        &id_a_str,
        now_unix,
        Instant::now()
    ));
    assert!(
        !server.verify_and_grant_reconnect_token(
            &notice.priority_token,
            &id_a_str,
            now_unix,
            Instant::now()
        ),
        "replayed priority token nonce must be rejected"
    );

    // Player A disconnects cleanly; Stranger C fills the 2/2 server cap.
    client_a.disconnect("restarting");
    let _ = step_pair(&mut server, &mut [&mut client_b], 15, 5);
    let mut stranger_c = connect_client(&mut server, addr, "StrangerC");
    let _ = step_pair(&mut server, &mut [&mut client_b, &mut stranger_c], 15, 5);
    assert_eq!(server.client_count(), 2);

    // Stranger D (no priority token) is rejected because server is at 2/2 max_players!
    let mut stranger_d = ClientTransport::new();
    stranger_d.set_identity(PlayerIdentity::generate().expect("id d"));
    stranger_d
        .connect(&addr.to_string(), "StrangerD", 0x1001)
        .expect("connect d");
    for _ in 0..50 {
        let _ = stranger_d.poll();
        server.step(Instant::now());
        if stranger_d.status() == ConnectionStatus::Disconnected {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_ne!(
        stranger_d.status(),
        ConnectionStatus::Connected,
        "non-priority stranger must not bypass full 2/2 server"
    );

    // Returning Player A with its priority reconnect slot IS admitted despite full 2/2 cap!
    let mut client_a2 = ClientTransport::new();
    client_a2.set_identity(id_a);
    client_a2
        .connect(&addr.to_string(), "PriorityA", 0x1001)
        .expect("reconnect a");
    for _ in 0..100 {
        let _ = client_a2.poll();
        server.step(Instant::now());
        if client_a2.status() == ConnectionStatus::Connected {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        client_a2.status(),
        ConnectionStatus::Connected,
        "returning player with verified ReconnectPriorityToken must get guaranteed priority slot"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn v3_openmetrics_prometheus_endpoint_format_and_live_counters() {
    let tmp = unique_temp_dir("v3_openmetrics");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        web_panel_bind: Some("127.0.0.1:0".to_owned()),
        admin_api_token: Some("test_metrics_token_0123456789".to_owned()),
        tick_rate_hz: 50,
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();
    let admin_addr = server.admin_http_addr().expect("admin http addr");

    let mut c1 = connect_client(&mut server, addr, "MetricsP1");
    let mut c2 = connect_client(&mut server, addr, "MetricsP2");
    let p1 = c1.local_player_id().expect("p1");

    let _ = c1.send_local_state(&PlayerState {
        pos: [10.0, 10.0, 20.0],
        seq: 1,
        ..PlayerState::default()
    });
    let _ = c2.send_local_state(&PlayerState {
        pos: [14.0, 10.0, 20.0],
        seq: 1,
        ..PlayerState::default()
    });
    let _ = c1.send_voice_frame(&VoiceFrame {
        speaker_id: p1,
        seq: 1,
        codec_id: 0,
        sample_rate: 48_000,
        channels: 1,
        range: VoiceRange::Normal,
        radio_freq: 0,
        data: vec![0xAA; 64],
    });
    let _ = step_pair(&mut server, &mut [&mut c1, &mut c2], 30, 5);

    // Query live admin HTTP `GET /metrics` while stepping server so admin queue is drained.
    let token = "test_metrics_token_0123456789".to_owned();
    let handle = thread::spawn(move || {
        admin_http_request(admin_addr, "GET", "/metrics", Some(&token), None)
    });
    for _ in 0..80 {
        server.step(Instant::now());
        if handle.is_finished() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let (status, body) = handle.join().expect("join http").expect("GET /metrics");
    assert_eq!(status, 200);
    assert!(body.contains("# TYPE americasm_tick_duration_ms histogram"));
    assert!(body.contains("americasm_tick_duration_ms_bucket{le=\"10\"}"));
    assert!(body.contains("americasm_tick_duration_ms_count "));
    assert!(body.contains("americasm_players_online 2"));
    assert!(body.contains("# TYPE americasm_scoped_entities gauge"));
    assert!(body.contains("americasm_scoped_entities "));
    assert!(body.contains("# TYPE americasm_egress_bytes_total counter"));
    assert!(body.contains("americasm_egress_bytes_total{kind=\"sync\"} "));
    assert!(body.contains("americasm_egress_bytes_total{kind=\"voice\"} "));
    assert!(body.contains("americasm_replay_drops_total 0"));
    assert!(body.contains("# TYPE americasm_ac_events_total counter"));
    assert!(body.contains("americasm_ac_events_total "));

    let (sync_bytes, voice_bytes) = server.egress_bytes_totals();
    assert!(sync_bytes > 0, "expected >0 sync egress bytes");
    assert!(voice_bytes > 0, "expected >0 voice egress bytes");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn v3_separate_voice_and_sync_egress_budgets_five_speakers_never_starve_movement() {
    let tmp = unique_temp_dir("v3_voice_sync_budget");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        max_egress_bytes_per_sec: 16_384, // Tight sync cap to prove voice never drains it!
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();

    let mut listener = connect_client(&mut server, addr, "Listener");
    let listener_pid = listener.local_player_id().expect("listener pid");
    let mut speakers: Vec<ClientTransport> = (0..5)
        .map(|i| connect_client(&mut server, addr, &format!("Speaker{i}")))
        .collect();
    let speaker_pids: Vec<_> = speakers
        .iter()
        .map(|c| c.local_player_id().expect("speaker pid"))
        .collect();

    let _ = listener.send_local_state(&PlayerState {
        pos: [0.0, 0.0, 20.0],
        seq: 1,
        ..PlayerState::default()
    });
    for (i, sp) in speakers.iter_mut().enumerate() {
        let _ = sp.send_local_state(&PlayerState {
            pos: [5.0 + i as f32, 0.0, 20.0],
            seq: 1,
            ..PlayerState::default()
        });
    }
    for _ in 0..25 {
        server.step(Instant::now());
        let _ = listener.poll();
        for sp in &mut speakers {
            let _ = sp.poll();
        }
        thread::sleep(Duration::from_millis(5));
    }

    let mut total_voice_rx = 0usize;
    let budget_before = server
        .client_sync_egress_budget(listener_pid)
        .expect("listener budget");
    assert!(budget_before > 0.0);

    // All 5 speakers blast voice frames AND move smoothly across 40 ticks!
    for step in 2..42u32 {
        for (i, sp) in speakers.iter_mut().enumerate() {
            let _ = sp.send_voice_frame(&VoiceFrame {
                speaker_id: speaker_pids[i],
                seq: step,
                codec_id: 0,
                sample_rate: 48_000,
                channels: 1,
                range: VoiceRange::Normal,
                radio_freq: 0,
                data: vec![0x55; 96],
            });
            let _ = sp.send_local_state(&PlayerState {
                pos: [5.0 + i as f32 + (step as f32) * 0.08, 0.0, 20.0],
                vel: [4.0, 0.0, 0.0],
                seq: step,
                ..PlayerState::default()
            });
        }
        server.step(Instant::now());
        let _ = listener.poll();
        total_voice_rx += listener.drain_voice_frames().len();
        for sp in &mut speakers {
            let _ = sp.poll();
        }
        thread::sleep(Duration::from_millis(20));
    }

    let (sync_bytes, voice_bytes) = server.egress_bytes_totals();
    assert!(
        total_voice_rx > 0 && voice_bytes > 0,
        "5 speakers must deliver voice frames (rx={total_voice_rx}, voice_bytes={voice_bytes})"
    );
    assert!(sync_bytes > 0, "sync snapshots must keep flowing");
    // Every single one of the 5 moving speakers must have updated movement on the listener!
    for (i, &spid) in speaker_pids.iter().enumerate() {
        let pos = listener
            .remote_players()
            .get(&spid)
            .and_then(|rp| rp.latest_state())
            .map(|s| s.pos)
            .expect("listener must see speaker movement without voice starvation");
        assert!(
            pos[0] > 5.5 + i as f32,
            "speaker {i} movement must progress smoothly under 5-speaker voice load; got {pos:?}"
        );
    }

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn p0_2_pre_join_reconnect_priority_token_admits_returning_player_on_full_restarted_server() {
    let tmp = unique_temp_dir("p0_2_prejoin_reconnect_token");
    let key_path = tmp.join("server_identity.key");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        max_players: 1,
        tick_rate_hz: 50,
        server_key_path: Some(key_path.clone()),
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };

    // 1. First server process: VIP joins, server executes `graceful_restart`, issuing a signed token.
    let mut server1 = Server::bind(cfg.clone()).expect("bind server1");
    let addr1 = server1.local_addr();
    let vip_identity_path = tmp.join("vip_identity.key");
    let vip_identity = PlayerIdentity::load_or_generate(&vip_identity_path).unwrap();
    let mut vip = ClientTransport::new();
    vip.set_identity(vip_identity.clone());
    vip.connect(&addr1.to_string(), "VipPlayer", 0x1001).unwrap();
    for _ in 0..80 {
        server1.step(Instant::now());
        let _ = vip.poll();
        if vip.status() == ConnectionStatus::Connected {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(vip.status(), ConnectionStatus::Connected);

    let (cmd_out, _) = server1.execute_command(
        ServerCommand::parse("graceful_restart 10 hotfix")
            .unwrap()
            .unwrap(),
    );
    assert!(cmd_out.contains("issued 1 priority reconnect token"));
    for _ in 0..40 {
        server1.step(Instant::now());
        let _ = vip.poll();
        if vip.last_server_restarting().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let notice = vip
        .last_server_restarting()
        .expect("VIP must receive ServerRestarting with signed ReconnectPriorityToken")
        .clone();
    assert_eq!(notice.priority_token.identity_id, vip_identity.id().as_str());
    vip.disconnect("restarting");
    server1.shutdown();
    drop(server1);

    // 2. Full server process restart (same persisted Ed25519 key, empty in-memory grace tables!),
    //    and a newcomer fills the sole max_players=1 slot.
    let mut server2 = Server::bind(cfg).expect("bind server2");
    let addr2 = server2.local_addr();
    let mut newcomer = connect_client(&mut server2, addr2, "Newcomer");
    assert_eq!(server2.stats().real_players, 1);

    // 3. VIP reconnects using pre-join ClientAuth ReconnectPriorityToken trailer -> admitted despite full!
    let mut vip2 = ClientTransport::new();
    vip2.set_identity(vip_identity);
    vip2.set_reconnect_priority_token(Some(notice.priority_token));
    vip2.connect(&addr2.to_string(), "VipPlayer", 0x1001).unwrap();
    for _ in 0..80 {
        server2.step(Instant::now());
        let _ = vip2.poll();
        let _ = newcomer.poll();
        if vip2.status() == ConnectionStatus::Connected {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        vip2.status(),
        ConnectionStatus::Connected,
        "VIP with valid pre-join ReconnectPriorityToken must bypass full-server rejection after restart; summary={:?}",
        vip2.summary()
    );
    assert_eq!(server2.stats().real_players, 2);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn p1_7_and_p2_7_epoch_update_rejects_unregistered_spawn_and_spawn_ack_rejects_out_of_scope() {
    let tmp = unique_temp_dir("p1_7_p2_7_guards");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();
    let mut cli = connect_client(&mut server, addr, "GuardClient");
    negotiate_v3(&mut server, &mut cli);
    let pid = cli.local_player_id().unwrap();
    let _ = cli.send_local_state(&PlayerState {
        pos: [0.0, 0.0, 10.0],
        seq: 1,
        ..PlayerState::default()
    });
    let _ = step_pair(&mut server, &mut [&mut cli], 20, 5);

    // P1-7: Sending EVENT_LMP3_VEHICLE_EPOCH_UPDATE for a nonexistent net_id must NOT synthesize a vehicle!
    let _ = cli.send_vehicle_epoch_update(&VehicleEpochUpdateWire {
        net_id: NetEntityId(9999),
        owner_epoch: 1,
        model: americasm_server::rage9_archetype_hash("sultan"),
        pos: [1.0, 2.0, 10.0],
        rot_quat: [0.0, 0.0, 0.0, 1.0],
        vel: [0.0; 3],
    });
    // P2-7: Sending EVENT_LMP3_ENTITY_SPAWN_ACK for an out-of-scope / nonexistent net_id must be ignored!
    let _ = cli.send_entity_spawn_ack(&[NetEntityId(8888)]);
    let _ = step_pair(&mut server, &mut [&mut cli], 20, 5);

    assert_eq!(
        server.stats().active_vehicles,
        0,
        "unregistered vehicle must not be synthesized via EVENT_LMP3_VEHICLE_EPOCH_UPDATE"
    );
    assert!(
        !server.client_spawned_entity(pid, NetEntityId(8888)),
        "out-of-scope entity ID must not be inserted into spawned_entities"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn explosion_reaches_players_near_it_once() {
    use americasm_proto::explosion_sync::{EVENT_EXPLOSION, ExplosionReport};
    let tmp = unique_temp_dir("explosion_relay");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind server");
    let addr = server.local_addr();
    let mut seer = connect_client(&mut server, addr, "BoomSeer");
    let mut near = connect_client(&mut server, addr, "BoomNear");
    let mut far = connect_client(&mut server, addr, "BoomFar");
    for (c, x) in [(&mut seer, 0.0f32), (&mut near, 30.0), (&mut far, 2_000.0)] {
        let _ = c.send_local_state(&PlayerState {
            pos: [x, 0.0, 10.0],
            seq: 1,
            ..PlayerState::default()
        });
    }
    let _ = step_pair(&mut server, &mut [&mut seer, &mut near, &mut far], 20, 5);

    let blast = ExplosionReport {
        pos: [12.0, 3.0, 10.0],
        kind: 7,
        flags: 0,
    };
    seer.send_net_event(EVENT_EXPLOSION, &blast.encode())
        .expect("send explosion");
    // A second game that saw the same blast reports it too: it is one explosion.
    near.send_net_event(EVENT_EXPLOSION, &blast.encode())
        .expect("send explosion");
    // Far from its sender: refused.
    let far_off = ExplosionReport {
        pos: [900.0, 0.0, 10.0],
        ..blast
    };
    seer.send_net_event(EVENT_EXPLOSION, &far_off.encode())
        .expect("send explosion");
    let events = step_pair(&mut server, &mut [&mut seer, &mut near, &mut far], 30, 5);

    let got = |evs: &Vec<ClientEvent>| -> Vec<ExplosionReport> {
        evs.iter()
            .filter_map(|e| match e {
                ClientEvent::NetEvent { name, payload, .. } if name == EVENT_EXPLOSION => {
                    ExplosionReport::decode(payload).ok()
                }
                _ => None,
            })
            .collect()
    };
    assert_eq!(got(&events[1]), vec![blast], "the near player sees it once");
    assert!(
        got(&events[0]).is_empty(),
        "the reporter is not told its own"
    );
    assert!(got(&events[2]).is_empty(), "a player 2 km away is not told");
}
