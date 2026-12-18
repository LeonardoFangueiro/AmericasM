//! Live Webpanel-to-Server End-to-End Integration Test.
//!
//! Exercises the exact HTTP/JSON Admin REST contract used by `apps/americasm-webpanel` against a live
//! `americasm-server` with connected LMP2 AEAD clients, verifying `/v1/bans`, `/v1/unban`,
//! `/v1/console` (incl. `403` quit guard), and `GET/POST /v1/switches` (including the new
//! `disable_sp_criminal_profile` & `disable_sp_story_hud` story-purge switches + live client
//! `cta:server_policy` / `GlobalState.server_policy` / `WorldEnvState` replication + audit trail).

use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use americasm_proto::{
    BagTarget, BagValue, ClientEvent, ClientTransport, ConnectionStatus, MAX_BAG_STR_LEN,
    ServerProfile,
};
use americasm_server::{EVENT_SERVER_POLICY, Server, ServerConfig, admin_http_request};

mod common;

const TEST_PED_MODEL: u64 = 0x0000_0000_0000_1001;

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("cta_{tag}_{}_{}", std::process::id(), nanos));
    let _ = fs::create_dir_all(&dir);
    dir
}

#[test]
fn webpanel_to_server_e2e_bans_console_and_story_purge_switches() {
    let tmp = unique_temp_dir("webpanel_e2e");
    let res_root = tmp.join("resources");
    let bans_path = tmp.join("bans.json");
    let audit_path = tmp.join("admin_audit.jsonl");

    // Seed one minimal Lua 5.4 resource so console/resource inspection works end-to-end.
    let mod_dir = res_root.join("cta-e2e-mod");
    fs::create_dir_all(mod_dir.join("server")).expect("mkdir server");
    fs::write(
        mod_dir.join("resource.toml"),
        "[resource]\nname = \"cta-e2e-mod\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\"]\n",
    )
    .expect("write resource.toml");
    fs::write(mod_dir.join("server/main.lua"), "GlobalState.e2e = true\n").expect("write lua");

    let api_token = "webpanel-e2e-bearer-2026";
    let mut server = Server::bind(ServerConfig {
        name: "Harbor E2E Panel Server".to_owned(),
        bind: "127.0.0.1:0".to_owned(),
        profile: ServerProfile::High,
        max_players: 64,
        tick_rate_hz: 50,
        resources_dir: res_root,
        ensured_resources: vec!["cta-e2e-mod".to_owned()],
        bans_path: Some(bans_path.clone()),
        admin_audit_path: Some(audit_path.clone()),
        admin_api_token: Some(api_token.to_owned()),
        admin_api_bind: "127.0.0.1:0".to_owned(),
        ..ServerConfig::default()
    })
    .expect("bind server");

    let udp_addr = server.local_addr().to_string();
    let api_addr = server.admin_http_addr().expect("admin_http bound");

    // Connect two real LMP2 AEAD clients: Observer stays connected; Griefer gets banned & unbanned.
    let mut observer = ClientTransport::new();
    let mut griefer = ClientTransport::new();
    observer
        .connect(&udp_addr, "Observer", TEST_PED_MODEL)
        .expect("observer connect");
    griefer
        .connect(&udp_addr, "Griefer", TEST_PED_MODEL + 1)
        .expect("griefer connect");

    for _ in 0..40 {
        server.step(Instant::now());
        let _ = observer.poll();
        let _ = griefer.poll();
        if observer.status() == ConnectionStatus::Connected
            && griefer.status() == ConnectionStatus::Connected
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(observer.status(), ConnectionStatus::Connected);
    assert_eq!(griefer.status(), ConnectionStatus::Connected);
    let griefer_pid = griefer.local_player_id().expect("griefer pid").raw();
    let griefer_cta = griefer
        .identity_id()
        .expect("griefer cta id")
        .as_str()
        .to_owned();

    let griefer_cta_worker = griefer_cta.clone();
    let worker = thread::spawn(move || {
        let (warn, _) = admin_http_request(
            api_addr,
            "POST",
            "/v1/warn",
            Some(api_token),
            Some(&format!(
                r#"{{"player_id":{griefer_pid},"actor":"moderator","reason":"Private warning"}}"#
            )),
        )
        .unwrap();
        assert_eq!(warn, 200);
        let (status, warnings) = admin_http_request(
            api_addr,
            "GET",
            "/v1/players/history?type=warn&q=private%20warning",
            Some(api_token),
            None,
        )
        .unwrap();
        assert_eq!(status, 200);
        assert!(warnings.contains(&griefer_cta_worker));
        assert!(warnings.contains(r#""actor":"moderator""#));
        assert!(!warnings.contains("Observer"));

        // 1. Ban Griefer -> verify GET /v1/bans -> Unban via POST /v1/unban -> verify empty!
        let (st_ban, _) = admin_http_request(
            api_addr,
            "POST",
            "/v1/ban",
            Some(api_token),
            Some(&format!(
                r#"{{"player_id":{griefer_pid},"reason":"e2e ban test"}}"#
            )),
        )
        .expect("POST /v1/ban");
        assert_eq!(st_ban, 200);

        let (st_bans, bans_json) =
            admin_http_request(api_addr, "GET", "/v1/bans", Some(api_token), None)
                .expect("GET /v1/bans");
        assert_eq!(st_bans, 200);
        assert!(bans_json.contains(&griefer_cta_worker));
        assert!(bans_json.contains("e2e ban test"));

        let (st_unban, unban_json) = admin_http_request(
            api_addr,
            "POST",
            "/v1/unban",
            Some(api_token),
            Some(&format!(r#"{{"target":"{griefer_cta_worker}"}}"#)),
        )
        .expect("POST /v1/unban");
        assert_eq!(st_unban, 200, "unban_json={unban_json}");
        assert!(unban_json.contains("\"removed\":true"));

        let (st_bans_after, bans_after) =
            admin_http_request(api_addr, "GET", "/v1/bans", Some(api_token), None)
                .expect("GET /v1/bans after");
        assert_eq!(st_bans_after, 200);
        assert!(!bans_after.contains(&griefer_cta_worker));

        // 3. POST /v1/console: safe commands succeed, `quit`/`stop` blocked with 403!
        let (st_con, con_json) = admin_http_request(
            api_addr,
            "POST",
            "/v1/console",
            Some(api_token),
            Some(r#"{"command":"resources"}"#),
        )
        .expect("POST /v1/console resources");
        assert_eq!(st_con, 200, "con_json={con_json}");
        assert!(con_json.contains("\"ok\":true") && con_json.contains("cta-e2e-mod"));

        let (st_con_stop, _) = admin_http_request(
            api_addr,
            "POST",
            "/v1/console",
            Some(api_token),
            Some(r#"{"command":"stop"}"#),
        )
        .expect("POST /v1/console stop");
        assert_eq!(
            st_con_stop, 403,
            "bare `stop` (Quit) must be blocked over HTTP"
        );

        // 4. GET /v1/switches defaults: new story-purge flags MUST default to `true`!
        let (st_sw_get, sw_get) =
            admin_http_request(api_addr, "GET", "/v1/switches", Some(api_token), None)
                .expect("GET /v1/switches");
        assert_eq!(st_sw_get, 200, "sw_get={sw_get}");
        assert!(sw_get.contains("\"profile\":\"high\""));
        assert!(sw_get.contains("\"disable_sp_criminal_profile\":true"));
        assert!(sw_get.contains("\"disable_sp_story_hud\":true"));
        assert!(sw_get.contains("\"disable_wanted\":false"));
        assert!(sw_get.contains("\"server_controls_population\":false"));

        // 5. POST /v1/switches: live toggle story-purge + gameplay policy flags!
        let (st_sw_post, sw_post) = admin_http_request(
            api_addr,
            "POST",
            "/v1/switches",
            Some(api_token),
            Some(
                r#"{"disable_sp_criminal_profile":false,"disable_sp_story_hud":false,"disable_wanted":true,"server_controls_time_weather":true,"server_controls_population":true,"disable_sp_economy":true,"server_controls_respawn":true}"#,
            ),
        )
        .expect("POST /v1/switches");
        assert_eq!(st_sw_post, 200, "sw_post={sw_post}");
        assert!(sw_post.contains("\"ok\":true"));
        assert!(sw_post.contains("\"disable_sp_criminal_profile\":false"));
        assert!(sw_post.contains("\"disable_sp_story_hud\":false"));
        assert!(sw_post.contains("\"disable_wanted\":true"));
        assert!(sw_post.contains("\"server_controls_population\":true"));

        // 6. GET /v1/audit confirms every admin mutation was audited!
        let (st_aud, aud_json) =
            admin_http_request(api_addr, "GET", "/v1/audit?limit=20", Some(api_token), None)
                .expect("GET /v1/audit");
        assert_eq!(st_aud, 200);
        assert!(aud_json.contains("\"action\":\"ban\""));
        assert!(aud_json.contains("\"action\":\"unban\""));
        assert!(aud_json.contains("\"action\":\"console\""));
        assert!(aud_json.contains("\"action\":\"console_blocked\""));
        assert!(aud_json.contains("\"action\":\"switches\""));

        // 7. Constant-time auth gate + SEC-15 5-strike lockout across all routes.
        for (method, path, body) in [
            ("GET", "/v1/bans", None),
            ("POST", "/v1/unban", Some(r#"{"target":"cta:00"}"#)),
            ("POST", "/v1/console", Some(r#"{"command":"status"}"#)),
            ("GET", "/v1/switches", None),
            (
                "POST",
                "/v1/switches",
                Some(r#"{"disable_sp_story_hud":false}"#),
            ),
        ] {
            let (st, _) = admin_http_request(api_addr, method, path, Some("bad-token"), body)
                .expect("unauth request");
            assert_eq!(st, 401, "{method} {path} must reject invalid Bearer token");
        }
        // 6th request after 5 failed tokens must be throttled with 429 even with valid token.
        let (st_locked, _) =
            admin_http_request(api_addr, "GET", "/v1/status", Some(api_token), None)
                .expect("locked request");
        assert_eq!(
            st_locked, 429,
            "6th request after 5 failed auth attempts must return 429"
        );
    });

    let mut observer_events = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(8);
    while !worker.is_finished() && Instant::now() < deadline {
        server.step(Instant::now());
        observer_events.extend(observer.poll().events);
        let _ = griefer.poll();
        thread::sleep(Duration::from_millis(5));
    }
    worker.join().expect("webpanel E2E assertions passed");

    for _ in 0..15 {
        server.step(Instant::now());
        observer_events.extend(observer.poll().events);
        thread::sleep(Duration::from_millis(5));
    }

    // Verify server state & live client replication (including new story-purge flags!).
    assert!(!server.sp_switches().disable_sp_criminal_profile);
    assert!(!server.sp_switches().disable_sp_story_hud);
    assert!(server.sp_switches().disable_wanted);
    assert!(server.sp_switches().server_controls_population);
    assert!(observer.world_env().server_controls_population);

    assert!(
        observer_events.iter().any(|ev| matches!(
            ev,
            ClientEvent::NetEvent { name, payload, .. }
                if name == EVENT_SERVER_POLICY
                    && std::str::from_utf8(payload).is_ok_and(|s| {
                        s.contains("\"disable_sp_criminal_profile\":false")
                            && s.contains("\"disable_sp_story_hud\":false")
                    })
        )),
        "Observer client must receive cta:server_policy NetEvent with story-purge flags"
    );

    match observer
        .state_bags()
        .get(BagTarget::Global, "server_policy")
    {
        Some(BagValue::Str(s)) => {
            assert!(
                s.len() <= MAX_BAG_STR_LEN,
                "GlobalState.server_policy ({} B) must fit MAX_BAG_STR_LEN ({MAX_BAG_STR_LEN})",
                s.len()
            );
            assert!(s.contains("\"disable_sp_criminal_profile\":false"));
            assert!(s.contains("\"disable_sp_story_hud\":false"));
            assert!(s.contains("\"disable_wanted\":true"));
        }
        other => panic!("expected GlobalState.server_policy Str, got {other:?}"),
    }

    // Verify bans.json & admin_audit.jsonl persisted cleanly on disk.
    let bans_disk = fs::read_to_string(&bans_path).expect("read bans.json");
    assert!(!bans_disk.contains(&griefer_cta));
    let audit_disk = fs::read_to_string(&audit_path).expect("read admin_audit.jsonl");
    assert!(audit_disk.contains("disable_sp_criminal_profile"));
    assert!(audit_disk.contains("disable_sp_story_hud"));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn webpanel_world_policy_starts_with_configured_pvp() {
    for (setting, expected) in [
        ("", true),
        ("enable_pvp = true", true),
        ("enable_pvp = false", false),
    ] {
        let token = format!("policy-test-{}", std::process::id());
        let mut server = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            asset_http_bind: None,
            admin_api_bind: "127.0.0.1:0".to_owned(),
            admin_api_token: Some(token.clone()),
            ..ServerConfig::parse_toml(&format!("[world]\n{setting}\n"))
        })
        .expect("bind isolated policy server");
        let addr = server.admin_http_addr().expect("admin address");
        let worker = thread::spawn(move || {
            admin_http_request(addr, "GET", "/v1/world-policy", Some(&token), None)
        });
        let deadline = Instant::now() + Duration::from_secs(6);
        while !worker.is_finished() && Instant::now() < deadline {
            server.step(Instant::now());
            thread::sleep(Duration::from_millis(5));
        }
        let (status, body) = worker.join().unwrap().expect("read startup policy");
        server.shutdown();
        assert_eq!(status, 200, "{body}");
        assert!(
            body.contains(&format!(r#""pvp_friendly_fire":{expected}"#)),
            "unexpected policy for {setting:?}: {body}"
        );
    }
}

#[test]
fn webpanel_world_policy_roundtrip_1_to_1_alignment() {
    let tmp = unique_temp_dir("world_policy_e2e");
    let audit_path = tmp.join("admin_audit.jsonl");
    let api_token = "world-policy-bearer-2026";

    let mut server = Server::bind(ServerConfig {
        name: "Harbor City World Policy E2E".to_owned(),
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        admin_audit_path: Some(audit_path.clone()),
        admin_api_token: Some(api_token.to_owned()),
        admin_api_bind: "127.0.0.1:0".to_owned(),
        ..ServerConfig::default()
    })
    .expect("bind server");

    let udp_addr = server.local_addr().to_string();
    let api_addr = server.admin_http_addr().expect("admin_http bound");

    let mut observer = ClientTransport::new();
    observer
        .connect(&udp_addr, "WorldObserver", TEST_PED_MODEL)
        .expect("observer connect");
    for _ in 0..40 {
        server.step(Instant::now());
        let _ = observer.poll();
        if observer.status() == ConnectionStatus::Connected {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(observer.status(), ConnectionStatus::Connected);

    let worker = thread::spawn(move || {
        // 1. Auth gate (401) + invalid weather rejected (400).
        let (st_unauth, _) =
            admin_http_request(api_addr, "GET", "/v1/world-policy", Some("bad"), None).unwrap();
        assert_eq!(st_unauth, 401);
        let (st_bad_w, _) = admin_http_request(
            api_addr,
            "POST",
            "/v1/world-policy",
            Some(api_token),
            Some(r#"{"weather":"METEOR_SHOWER"}"#),
        )
        .unwrap();
        assert_eq!(st_bad_w, 400);

        // 2. Round-trip ALL 10 World & Presets controls 1:1!
        let payload = concat!(
            r#"{"traffic_density":35,"ped_density":45,"enable_police":false,"#,
            r#""purge_story":true,"disable_sp_economy":true,"pvp_friendly_fire":false,"#,
            r#""clock_frozen":true,"clock_hour":17,"clock_minute":42,"weather":"RAIN"}"#
        );
        let (st_post, post_json) = admin_http_request(
            api_addr,
            "POST",
            "/v1/world-policy",
            Some(api_token),
            Some(payload),
        )
        .unwrap();
        assert_eq!(st_post, 200, "post_json={post_json}");
        assert!(post_json.contains(r#""ok":true"#));

        let (st_get, get_json) =
            admin_http_request(api_addr, "GET", "/v1/world-policy", Some(api_token), None).unwrap();
        assert_eq!(st_get, 200, "get_json={get_json}");
        for expected in [
            r#""traffic_density":35"#,
            r#""ped_density":45"#,
            r#""enable_police":false"#,
            r#""purge_story":true"#,
            r#""disable_sp_economy":true"#,
            r#""pvp_friendly_fire":false"#,
            r#""clock_frozen":true"#,
            r#""clock_hour":17"#,
            r#""clock_minute":42"#,
            r#""weather":"RAIN""#,
        ] {
            assert!(
                get_json.contains(expected),
                "GET /v1/world-policy missing {expected}: {get_json}"
            );
        }
    });

    let deadline = Instant::now() + Duration::from_secs(6);
    while !worker.is_finished() && Instant::now() < deadline {
        server.step(Instant::now());
        let _ = observer.poll();
        thread::sleep(Duration::from_millis(5));
    }
    worker.join().expect("world-policy HTTP worker passed");

    for _ in 0..15 {
        server.step(Instant::now());
        let _ = observer.poll();
        thread::sleep(Duration::from_millis(5));
    }

    // Verify live client received WorldEnvState + GlobalState["world:policy"]!
    let env = observer.world_env();
    assert_eq!(env.hour, 17);
    assert_eq!(env.minute, 42);
    assert!(env.freeze_clock);
    assert!(env.server_controls_population);
    assert!((env.population_density - 0.45).abs() < 1e-3);
    assert!(server.sp_switches().disable_wanted);
    assert!(server.sp_switches().disable_sp_economy);
    assert!(matches!(
        observer.state_bags().get(BagTarget::Global, "world:policy"),
        Some(BagValue::Str(s)) if s.contains(r#""weather":"RAIN""#) && s.contains(r#""pvp_friendly_fire":false"#)
    ));

    let audit_disk = fs::read_to_string(&audit_path).expect("read admin_audit.jsonl");
    assert!(audit_disk.contains(r#""action":"world_policy""#));

    observer.disconnect("done");
    server.shutdown();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn v2_4_resmon_live_logs_db_fallback_and_builtin_localhost_webpanel_setup() {
    use americasm_server::{
        BUILTIN_PANEL_CSS, DEFAULT_DB_FILENAME, LEGACY_DB_FILENAME, OneSyncPopulationMode,
        ServerVisibility, SetupWizardConfig, WorldPreset, ensure_admin_token_file,
        format_startup_summary_card, render_server_toml, resolve_default_db_path,
    };

    let tmp = std::env::temp_dir().join(format!(
        "americasm_v24_panel_e2e_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let fresh_dir = tmp.join("fresh");
    let legacy_dir = tmp.join("legacy");
    let res_dir = tmp.join("resources");
    let demo_res = res_dir.join("v24-demo");
    fs::create_dir_all(&fresh_dir).unwrap();
    fs::create_dir_all(&legacy_dir).unwrap();
    fs::create_dir_all(demo_res.join("server")).unwrap();

    // 1. Default DB filename `americasm.db` for fresh servers + automatic fallback to existing `cta_server.db`!
    assert_eq!(
        resolve_default_db_path(&fresh_dir),
        fresh_dir.join(DEFAULT_DB_FILENAME)
    );
    fs::write(legacy_dir.join(LEGACY_DB_FILENAME), b"").unwrap();
    assert_eq!(
        resolve_default_db_path(&legacy_dir),
        legacy_dir.join(LEGACY_DB_FILENAME)
    );
    // Once `americasm.db` exists alongside `cta_server.db`, `americasm.db` takes precedence.
    fs::write(legacy_dir.join(DEFAULT_DB_FILENAME), b"").unwrap();
    assert_eq!(
        resolve_default_db_path(&legacy_dir),
        legacy_dir.join(DEFAULT_DB_FILENAME)
    );

    // 2. Setup wizard TOML renderer, admin_token.txt helper, and startup summary card.
    let setup = SetupWizardConfig {
        name: "Harbor City V2.4".to_owned(),
        preset: WorldPreset::RpStarter,
        max_players: 48,
        visibility: ServerVisibility::PublicWhitelisted,
        bind: "0.0.0.0:30120".to_owned(),
        onesync_population_mode: OneSyncPopulationMode::Full,
        web_panel_bind: "127.0.0.1:40120".to_owned(),
    };
    let rendered = render_server_toml(&setup);
    let parsed = ServerConfig::parse_toml(&rendered);
    assert_eq!(parsed.name, "Harbor City V2.4");
    assert_eq!(parsed.preset, WorldPreset::RpStarter);
    assert_eq!(parsed.max_players, 48);
    assert_eq!(parsed.visibility, ServerVisibility::PublicWhitelisted);
    assert!(parsed.whitelist_only);
    assert_eq!(parsed.onesync_population_mode, OneSyncPopulationMode::Full);
    assert_eq!(parsed.web_panel_bind.as_deref(), Some("127.0.0.1:40120"));
    assert_eq!(
        ServerConfig::parse_toml("web_panel_bind = \"\"\n").web_panel_bind,
        None
    );

    let tok_file = tmp.join("admin_token.txt");
    let (tok1, created1) = ensure_admin_token_file(&tok_file).unwrap();
    assert!(created1);
    assert_eq!(tok1.len(), 64);
    let (tok2, created2) = ensure_admin_token_file(&tok_file).unwrap();
    assert!(!created2);
    assert_eq!(tok1, tok2);

    let card = format_startup_summary_card(
        "Harbor City V2.4",
        "0.0.0.0:30120",
        Some("http://127.0.0.1:40120"),
        Some(&tok_file),
        Some(&fresh_dir.join("americasm.db")),
        19,
        48,
        americasm_proto::ServerProfile::High,
        OneSyncPopulationMode::Full,
    );
    assert!(card.contains("http://127.0.0.1:40120"));
    assert!(card.contains("/setup"));
    assert!(card.contains("americasm.db"));
    assert!(card.contains("19 running"));

    // 3. Built-in panel CSS MUST have ZERO CSS `gradient(`!
    assert!(
        !BUILTIN_PANEL_CSS.to_ascii_lowercase().contains("gradient("),
        "built-in panel CSS must stay strictly Flat Industrial with zero gradient("
    );

    // 4. Auto-disable check: default ServerConfig never binds web_panel port 40120!
    {
        let disabled_srv = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            lua_sandbox: common::roomy_lua(),
            ..ServerConfig::default()
        })
        .unwrap();
        assert!(disabled_srv.web_panel_addr().is_none());
    }

    // 5. Live server with built-in localhost Web Admin Panel + `/setup` + `/v1/resmon` + `/v1/logs`!
    fs::write(
        demo_res.join("resource.toml"),
        "[resource]\napi_version = 2\nname = \"v24-demo\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server/main.lua\"]\n",
    )
    .unwrap();
    fs::write(
        demo_res.join("server/main.lua"),
        "print('v24 resmon demo boot')\nRegisterCommand('pingdemo', function() end)\n",
    )
    .unwrap();

    let cfg_file = tmp.join("server.toml");
    let api_token = tok1.clone();
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        name: "V2.4 Panel Server".to_owned(),
        tick_rate_hz: 50,
        resources_dir: res_dir.clone(),
        ensured_resources: vec!["v24-demo".to_owned()],
        admin_api_token: Some(api_token.clone()),
        admin_api_bind: "127.0.0.1:0".to_owned(),
        web_panel_bind: Some("127.0.0.1:0".to_owned()),
        config_path: Some(cfg_file.clone()),
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    })
    .expect("bind v24 server with built-in web panel");
    // Pump a few ticks so tick EMA & log buffer populate.
    for _ in 0..4 {
        server.step(Instant::now());
        thread::sleep(Duration::from_millis(25));
    }
    server
        .log_buffer()
        .push("WARN", "test", "v24 custom warning line");

    let api_addr = server.admin_http_addr().expect("admin_http bound");
    let panel_addr = server.web_panel_addr().expect("web_panel bound");
    let tok_for_thread = api_token.clone();

    let worker = thread::spawn(move || {
        // 5a. Unauthenticated GET /v1/resmon and GET /v1/logs MUST return 401!
        let (st_unauth_rm, _) =
            admin_http_request(api_addr, "GET", "/v1/resmon", None, None).unwrap();
        assert_eq!(st_unauth_rm, 401);
        let (st_unauth_lg, _) =
            admin_http_request(api_addr, "GET", "/v1/logs", None, None).unwrap();
        assert_eq!(st_unauth_lg, 401);

        // 5b. Authenticated GET /v1/resmon returns tick health + v24-demo metrics + handles!
        let (st_rm, rm_body) =
            admin_http_request(api_addr, "GET", "/v1/resmon", Some(&tok_for_thread), None).unwrap();
        assert_eq!(st_rm, 200, "rm_body={rm_body}");
        assert!(rm_body.contains(r#""tick_ema_us":"#));
        assert!(rm_body.contains(r#""name":"v24-demo""#));
        assert!(
            rm_body.contains(r#""handles":1"#),
            "expected 1 command handle: {rm_body}"
        );

        // 5c. Authenticated GET /v1/logs cursor tailing!
        let (st_lg, lg_body) = admin_http_request(
            api_addr,
            "GET",
            "/v1/logs?since=0&limit=50",
            Some(&tok_for_thread),
            None,
        )
        .unwrap();
        assert_eq!(st_lg, 200, "lg_body={lg_body}");
        assert!(
            lg_body.contains("v24 resmon demo boot"),
            "lg_body={lg_body}"
        );
        assert!(
            lg_body.contains("v24 custom warning line"),
            "lg_body={lg_body}"
        );

        // 5d. Built-in localhost Web Admin Panel serves `/`, `/setup`, `/panel.css`, `/panel.js`, `/health`!
        let (st_idx, idx_html) = admin_http_request(panel_addr, "GET", "/", None, None).unwrap();
        assert_eq!(st_idx, 200);
        assert!(idx_html.contains("AmericasM Localhost Admin Panel"));

        let (st_setup_page, setup_html) =
            admin_http_request(panel_addr, "GET", "/setup", None, None).unwrap();
        assert_eq!(st_setup_page, 200);
        assert!(setup_html.contains("AmericasM First-Run Setup Wizard"));

        let (st_css, css_body) =
            admin_http_request(panel_addr, "GET", "/panel.css", None, None).unwrap();
        assert_eq!(st_css, 200);
        assert!(!css_body.to_ascii_lowercase().contains("gradient("));

        let (st_js, js_body) =
            admin_http_request(panel_addr, "GET", "/panel.js", None, None).unwrap();
        assert_eq!(st_js, 200);
        assert!(js_body.contains("/v1/resmon"));

        // 5e. Built-in `/v1/setup` requires Bearer auth and persists `server.toml`!
        let (st_su_401, _) =
            admin_http_request(panel_addr, "GET", "/v1/setup", None, None).unwrap();
        assert_eq!(st_su_401, 401);
        let (st_su_post, su_body) = admin_http_request(
            panel_addr,
            "POST",
            "/v1/setup",
            Some(&tok_for_thread),
            Some(r#"{"name":"Wizard City","preset":"rp-starter","max_players":32,"visibility":"private","onesync_population_mode":"full"}"#),
        )
        .unwrap();
        assert_eq!(st_su_post, 200, "su_body={su_body}");
        assert!(su_body.contains(r#""saved_file":true"#));
        assert!(su_body.contains(r#""name":"Wizard City""#));
    });

    let deadline = Instant::now() + Duration::from_secs(6);
    while !worker.is_finished() && Instant::now() < deadline {
        server.step(Instant::now());
        thread::sleep(Duration::from_millis(5));
    }
    worker
        .join()
        .expect("v24 webpanel & resmon HTTP worker passed");

    let written_toml =
        fs::read_to_string(&cfg_file).expect("POST /v1/setup must write server.toml");
    assert!(written_toml.contains(r#"name = "Wizard City""#));
    assert!(written_toml.contains(r#"onesync_population_mode = "full""#));

    server.shutdown();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn v2_polish_step7_wanted_police_replicates_via_world_env_and_global_state_bag() {
    use americasm_proto::{BagTarget, BagValue, ClientTransport, ConnectionStatus, PlayerIdentity};
    use americasm_server::{Server, ServerConfig};

    for expected in [false, true] {
        let mut server = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            enable_wanted_police: expected,
            ..ServerConfig::default()
        })
        .expect("bind server");
        let addr = server.local_addr().to_string();

        let mut client = ClientTransport::new();
        client.set_identity(PlayerIdentity::generate().unwrap());
        client.connect(&addr, "Tester", 0x1234).unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            server.step(Instant::now());
            let _ = client.poll();
            if client.status() == ConnectionStatus::Connected
                && client
                    .get_state_bag(BagTarget::Global, "world:wanted_police")
                    .is_some()
            {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(client.status(), ConnectionStatus::Connected);
        assert_eq!(
            client.world_env().enable_wanted_police,
            expected,
            "WorldEnvState.enable_wanted_police must replicate {expected}"
        );
        assert_eq!(
            client.get_state_bag(BagTarget::Global, "world:wanted_police"),
            Some(&BagValue::Bool(expected)),
            "GlobalState['world:wanted_police'] must replicate {expected}"
        );
        client.disconnect("done");
        server.shutdown();
    }
}

#[test]
fn player_history_survives_restart_and_filters_by_identity() {
    let dir = unique_temp_dir("player_history");
    let bind = || {
        Server::bind(ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            db_path: Some(dir.join("server.db")),
            admin_api_bind: "127.0.0.1:0".to_owned(),
            admin_api_token: Some("history-test-only".to_owned()),
            resources_dir: dir.join("resources"),
            ..ServerConfig::default()
        })
        .unwrap()
    };
    let mut server = bind();
    let mut client = ClientTransport::new();
    client
        .connect(&server.local_addr().to_string(), "Casey", TEST_PED_MODEL)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    while client.status() != ConnectionStatus::Connected && Instant::now() < deadline {
        server.step(Instant::now());
        let _ = client.poll();
        thread::sleep(Duration::from_millis(5));
    }
    let id = client.local_player_id().unwrap();
    let identity = client.identity_id().unwrap().as_str().to_owned();
    assert!(server.ban_player(id, "timeout", Some(Duration::from_secs(120))));
    assert!(server.unban(&identity));
    assert!(!server.unban(&identity));
    server.flush_db().unwrap();
    server.shutdown();
    drop(server);
    let mut reopened = bind();
    let addr = reopened.admin_http_addr().unwrap();
    let worker = thread::spawn(move || {
        let path = "/v1/players/history";
        let get =
            |path| admin_http_request(addr, "GET", path, Some("history-test-only"), None).unwrap();
        assert_eq!(
            admin_http_request(addr, "GET", path, None, None).unwrap().0,
            401
        );
        let (status, json) = get(path);
        assert_eq!(status, 200, "{json}");
        assert_eq!(json.matches("\"event_type\"").count(), 3, "{json}");
        assert!(json.starts_with("[{") && json.ends_with("}]"));
        assert!(json.find("\"unban\"").unwrap() < json.find("\"ban\"").unwrap());
        assert_eq!(json.matches(&identity).count(), 3);
        assert!(!json.contains("127.0.0.1"));
        let (_, ban) = get("/v1/players/history?q=ca%73Ey&type=ban");
        assert_eq!(ban.matches("\"event_type\"").count(), 1);
        assert!(ban.contains("\"duration_secs\":120") && ban.contains("timeout"));
        assert_eq!(get("/v1/players/history?q=unknown").1, "[]");
        let (_, last) = get("/v1/players/history?limit=1");
        assert_eq!(last.matches("\"event_type\"").count(), 1);
        assert!(last.contains("\"unban\""));
    });
    let deadline = Instant::now() + Duration::from_secs(6);
    while !worker.is_finished() && Instant::now() < deadline {
        reopened.step(Instant::now());
        thread::sleep(Duration::from_millis(5));
    }
    worker.join().unwrap();
    reopened.shutdown();
    drop(reopened);
    fs::remove_dir_all(dir).unwrap();
}
