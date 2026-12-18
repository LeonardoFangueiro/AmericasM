//! Integration tests for V3 ConVars (`set`/`setr`/`sets`, `server.toml`, `server.cfg`,
//! live console commands, `GlobalState["__convar:<key>"]` replication, `GET /v1/convars`
//! secret redaction) and Per-Resource Persistent SQLite WAL KVP (`resource_kvp` persistence
//! across restarts, strict Resource A vs Resource B isolation, Lua + JS parity).

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use americasm_proto::{BagTarget, BagValue};
use americasm_scripting::{CONVAR_STATE_BAG_PREFIX, ConVarScope, KvpBridge, KvpValue};
use americasm_server::{Server, ServerCommand, ServerConfig, ServerDb};

mod common;

fn make_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_v3_kvp_cv_{tag}_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn http_get(addr: &str, path: &str, bearer: Option<&str>) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(tok) = bearer {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    let _ = stream.read_to_string(&mut raw);
    let status = raw
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let body = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    (status, body)
}

#[test]
fn server_toml_and_cfg_convar_parsing_backward_compatible() {
    // 1. V2 server.toml without any convar sections still parses cleanly
    let v2_toml = r#"
name = "Legacy V2 Server"
max_players = 32
"#;
    let v2_cfg = ServerConfig::parse_toml(v2_toml);
    assert_eq!(v2_cfg.name, "Legacy V2 Server");
    assert!(v2_cfg.convars.is_empty());
    assert!(v2_cfg.replicated_convars.is_empty());
    assert!(v2_cfg.server_info_convars.is_empty());

    // 2. V3 server.toml with [convars], [replicated_convars], [server_info_convars]
    let v3_toml = r#"
name = "V3 RP Server"
max_players = 64

[convars]
sv_db_password = "hidden-password"
sv_economy_tax = "7"

[replicated_convars]
sv_rp_mode = "strict"
sv_voice_range = "15"

[server_info_convars]
sv_project_name = "AmericasM V3"
sv_locale = "en-US"
"#;
    let v3_cfg = ServerConfig::parse_toml(v3_toml);
    assert_eq!(
        v3_cfg.convars.get("sv_db_password").map(String::as_str),
        Some("hidden-password")
    );
    assert_eq!(
        v3_cfg.convars.get("sv_economy_tax").map(String::as_str),
        Some("7")
    );
    assert_eq!(
        v3_cfg
            .replicated_convars
            .get("sv_rp_mode")
            .map(String::as_str),
        Some("strict")
    );
    assert_eq!(
        v3_cfg
            .server_info_convars
            .get("sv_project_name")
            .map(String::as_str),
        Some("AmericasM V3")
    );

    // 3. server.cfg set / setr / sets parsing
    let cfg_text = r#"
set sv_secret_token "tok_abc"
setr sv_hud_style "minimal"
sets sv_banner "Welcome to AmericasM"
"#;
    let parsed_cfg = ServerConfig::parse_cfg(cfg_text);
    assert_eq!(
        parsed_cfg
            .convars
            .get("sv_secret_token")
            .map(String::as_str),
        Some("tok_abc")
    );
    assert_eq!(
        parsed_cfg
            .replicated_convars
            .get("sv_hud_style")
            .map(String::as_str),
        Some("minimal")
    );
    assert_eq!(
        parsed_cfg
            .server_info_convars
            .get("sv_banner")
            .map(String::as_str),
        Some("Welcome to AmericasM")
    );
}

#[test]
fn live_console_convars_replication_and_admin_http_redaction() {
    let tmp = make_temp_dir("admin_convars");
    let res_dir = tmp.join("resources");
    fs::create_dir_all(&res_dir).unwrap();

    let mut cfg = ServerConfig::parse_toml(
        r#"
bind = "127.0.0.1:0"
admin_api_bind = "127.0.0.1:0"
admin_api_token = "v3-admin-secret-token"
asset_http_bind = "127.0.0.1:0"

[convars]
sv_db_dsn = "postgres://user:pass@localhost/db"
sv_api_key = "sk-live-12345"
sv_internal_rate = "12"

[replicated_convars]
sv_rp_mode = "hardcore"

[server_info_convars]
sv_project = "AmericasM V3"
"#,
    );
    cfg.resources_dir = res_dir;
    cfg.db_path = Some(tmp.join("americasm.db"));

    let mut server = Server::bind(cfg).unwrap();
    let admin_addr = server.admin_http_addr().unwrap().to_string();

    // 1. Boot replication: Replicated is in GlobalState["__convar:<key>"], ServerOnly & ServerInfo are NOT!
    assert_eq!(
        server.state_bags().get(
            BagTarget::Global,
            &format!("{CONVAR_STATE_BAG_PREFIX}sv_rp_mode")
        ),
        Some(&BagValue::Str("hardcore".to_owned()))
    );
    assert!(
        server
            .state_bags()
            .get(
                BagTarget::Global,
                &format!("{CONVAR_STATE_BAG_PREFIX}sv_db_dsn")
            )
            .is_none(),
        "ServerOnly convar MUST NEVER replicate into GlobalState!"
    );
    assert!(
        server
            .state_bags()
            .get(
                BagTarget::Global,
                &format!("{CONVAR_STATE_BAG_PREFIX}sv_project")
            )
            .is_none(),
        "ServerInfo convar must not replicate under __convar:"
    );

    // 2. Live console commands: set, setr, sets, get, convars
    let (out_set, _) = server.execute_command(
        ServerCommand::parse("set sv_auth_secret my-super-secret")
            .unwrap()
            .unwrap(),
    );
    assert!(
        out_set.contains("[REDACTED]"),
        "console set should redact secret: {out_set}"
    );
    assert!(
        server
            .state_bags()
            .get(
                BagTarget::Global,
                &format!("{CONVAR_STATE_BAG_PREFIX}sv_auth_secret")
            )
            .is_none()
    );

    let (out_setr, _) = server.execute_command(
        ServerCommand::parse("setr sv_weather_lock CLEAR")
            .unwrap()
            .unwrap(),
    );
    assert!(out_setr.contains("setr sv_weather_lock = CLEAR"));
    assert_eq!(
        server.state_bags().get(
            BagTarget::Global,
            &format!("{CONVAR_STATE_BAG_PREFIX}sv_weather_lock")
        ),
        Some(&BagValue::Str("CLEAR".to_owned()))
    );

    let (out_sets, _) = server.execute_command(
        ServerCommand::parse("sets sv_region US-East")
            .unwrap()
            .unwrap(),
    );
    assert!(out_sets.contains("sets sv_region = US-East"));

    let (out_get, _) = server.execute_command(
        ServerCommand::parse("get sv_weather_lock")
            .unwrap()
            .unwrap(),
    );
    assert_eq!(out_get, "sv_weather_lock = CLEAR");

    let (out_list, _) = server.execute_command(ServerCommand::parse("convars").unwrap().unwrap());
    assert!(out_list.contains("[setr] sv_weather_lock = CLEAR"));
    assert!(out_list.contains("[sets] sv_region = US-East"));
    assert!(
        !out_list.contains("my-super-secret"),
        "convars list must redact secret: {out_list}"
    );
    assert!(
        !out_list.contains("sk-live-12345"),
        "convars list must redact api key: {out_list}"
    );

    // 3. GET /v1/convars requires Bearer auth & redacts sensitive ServerOnly keys!
    let srv_addr_unauth = admin_addr.clone();
    let h_unauth = std::thread::spawn(move || http_get(&srv_addr_unauth, "/v1/convars", None));
    let deadline = Instant::now() + Duration::from_secs(2);
    while !h_unauth.is_finished() && Instant::now() < deadline {
        server.step(Instant::now());
        std::thread::sleep(Duration::from_millis(5));
    }
    let (st_unauth, _) = h_unauth.join().unwrap();
    assert_eq!(st_unauth, 401, "GET /v1/convars must require Bearer auth");

    let srv_addr_auth = admin_addr.clone();
    let h_auth = std::thread::spawn(move || {
        http_get(&srv_addr_auth, "/v1/convars", Some("v3-admin-secret-token"))
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while !h_auth.is_finished() && Instant::now() < deadline {
        server.step(Instant::now());
        std::thread::sleep(Duration::from_millis(5));
    }
    let (st_auth, body) = h_auth.join().unwrap();
    assert_eq!(st_auth, 200);
    assert!(
        body.contains(r#""key":"sv_rp_mode","value":"hardcore","scope":"replicated""#),
        "{body}"
    );
    assert!(body.contains(r#""key":"sv_internal_rate","value":"12","scope":"server_only","replicated":false,"redacted":false"#), "{body}");
    assert!(body.contains(r#""key":"sv_db_dsn","value":"[REDACTED]","scope":"server_only","replicated":false,"redacted":true"#), "{body}");
    assert!(body.contains(r#""key":"sv_api_key","value":"[REDACTED]","scope":"server_only","replicated":false,"redacted":true"#), "{body}");
    assert!(body.contains(r#""key":"sv_auth_secret","value":"[REDACTED]","scope":"server_only","replicated":false,"redacted":true"#), "{body}");
    assert!(
        !body.contains("postgres://user:pass@localhost/db"),
        "DSN leaked: {body}"
    );
    assert!(!body.contains("sk-live-12345"), "API key leaked: {body}");
    assert!(
        !body.contains("my-super-secret"),
        "Auth secret leaked: {body}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn server_sqlite_kvp_persists_across_restarts_with_lua_js_parity_and_isolation() {
    let tmp = make_temp_dir("sqlite_kvp");
    let db_path = tmp.join("americasm.db");
    let res_dir = tmp.join("resources");

    // Resource A (Lua) + Resource B (JS)
    let res_a = res_dir.join("kvp-lua-res");
    fs::create_dir_all(&res_a).unwrap();
    fs::write(
        res_a.join("resource.toml"),
        "[resource]\nname = \"kvp-lua-res\"\nversion = \"1.0.0\"\n[scripts]\nserver = [\"server.lua\"]\n",
    )
    .unwrap();
    fs::write(
        res_a.join("server.lua"),
        r#"
local prev = GetResourceKvpInt("boot_count")
SetResourceKvpInt("boot_count", prev + 1)
SetResourceKvp("owner", "lua-res-a")
SetResourceKvpFloat("multiplier", 1.75)
GlobalState.lua_boot_count = GetResourceKvpInt("boot_count")
GlobalState.lua_owner = GetResourceKvpString("owner")
GlobalState.lua_mult = GetResourceKvpFloat("multiplier")
"#,
    )
    .unwrap();

    let res_b = res_dir.join("kvp-js-res");
    fs::create_dir_all(&res_b).unwrap();
    fs::write(
        res_b.join("resource.toml"),
        "[resource]\nname = \"kvp-js-res\"\nversion = \"1.0.0\"\nruntime = \"js\"\n[scripts]\nserver = [\"server.js\"]\n",
    )
    .unwrap();
    fs::write(
        res_b.join("server.js"),
        r#"
let prev = GetResourceKvpInt("boot_count");
SetResourceKvpInt("boot_count", prev + 10);
SetResourceKvp("owner", "js-res-b");
exports.register("stats", () => ({
    bootCount: GetResourceKvpInt("boot_count"),
    owner: GetResourceKvpString("owner"),
    seesLuaMult: GetResourceKvpFloat("multiplier"),
}));
"#,
    )
    .unwrap();

    // Boot #1: write KVP from both Lua and JS resources
    {
        let cfg = ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            asset_http_bind: None,
            resources_dir: res_dir.clone(),
            db_path: Some(db_path.clone()),
            lua_sandbox: common::roomy_lua(),
            ..Default::default()
        };
        let mut server = Server::bind(cfg).unwrap();
        server.start_resource("kvp-lua-res").unwrap();
        server.start_resource("kvp-js-res").unwrap();
        server.step(Instant::now());

        assert_eq!(
            server.state_bags().get(BagTarget::Global, "lua_boot_count"),
            Some(&BagValue::Int(1))
        );
        assert_eq!(
            server.state_bags().get(BagTarget::Global, "lua_owner"),
            Some(&BagValue::Str("lua-res-a".to_owned()))
        );
    }

    // Boot #2 (simulated server restart): SQLite WAL `resource_kvp` MUST persist!
    {
        let cfg = ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            asset_http_bind: None,
            resources_dir: res_dir.clone(),
            db_path: Some(db_path.clone()),
            lua_sandbox: common::roomy_lua(),
            ..Default::default()
        };
        let mut server = Server::bind(cfg).unwrap();
        server.start_resource("kvp-lua-res").unwrap();
        server.start_resource("kvp-js-res").unwrap();
        server.step(Instant::now());

        assert_eq!(
            server.state_bags().get(BagTarget::Global, "lua_boot_count"),
            Some(&BagValue::Int(2)),
            "Lua resource KVP must persist across server restart!"
        );
    }

    // Direct SQLite WAL verification of strict Resource A vs Resource B isolation
    {
        let (mut db, snap) = ServerDb::open(&db_path, None, None, None).unwrap();
        assert_eq!(
            snap.schema_version,
            americasm_server::CURRENT_SCHEMA_VERSION
        );
        let h = db.handle();
        assert_eq!(
            h.get_kvp("kvp-lua-res", "boot_count").unwrap(),
            Some(KvpValue::Int(2))
        );
        assert_eq!(
            h.get_kvp("kvp-js-res", "boot_count").unwrap(),
            Some(KvpValue::Int(20))
        );
        assert_eq!(
            h.get_kvp("kvp-lua-res", "owner").unwrap(),
            Some(KvpValue::String("lua-res-a".to_owned()))
        );
        assert_eq!(
            h.get_kvp("kvp-js-res", "owner").unwrap(),
            Some(KvpValue::String("js-res-b".to_owned()))
        );
        assert_eq!(h.get_kvp("kvp-js-res", "multiplier").unwrap(), None);
        db.shutdown().unwrap();
    }

    // Also verify ConVarScope downgrade removes replicated bag key
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        asset_http_bind: None,
        resources_dir: res_dir,
        ..Default::default()
    };
    let mut server = Server::bind(cfg).unwrap();
    server
        .set_convar_scoped("sv_toggle", "public", ConVarScope::Replicated)
        .unwrap();
    assert_eq!(
        server.state_bags().get(
            BagTarget::Global,
            &format!("{CONVAR_STATE_BAG_PREFIX}sv_toggle")
        ),
        Some(&BagValue::Str("public".to_owned()))
    );
    server
        .set_convar_scoped("sv_toggle", "now-private", ConVarScope::ServerOnly)
        .unwrap();
    assert!(
        server
            .state_bags()
            .get(
                BagTarget::Global,
                &format!("{CONVAR_STATE_BAG_PREFIX}sv_toggle")
            )
            .is_none(),
        "downgrading convar to ServerOnly must remove it from GlobalState"
    );

    let _ = fs::remove_dir_all(&tmp);
}
