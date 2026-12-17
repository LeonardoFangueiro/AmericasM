//! The server name (over the v1 heartbeat limit it dropped the server off the list, and over the
//! wire limit it blocked every join) and the resource-set tags of the v1 heartbeat (a long game
//! type made the whole heartbeat unverifiable).
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use americasm_proto::{ClientTransport, ConnectionStatus};
use americasm_server::{
    MAX_SERVER_NAME_BYTES, Server, ServerConfig, SetupWizardConfig, WorldPreset, render_server_toml,
};

fn tmpdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "server_name_tags_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(d.join("resources")).unwrap();
    d
}

/// The generated Freeroam configuration (anticheat on), no resources, files under `tmp`.
fn gen_cfg(tmp: &Path) -> ServerConfig {
    let mut cfg = ServerConfig::parse_toml(&render_server_toml(&SetupWizardConfig {
        preset: WorldPreset::Freeroam,
        ..Default::default()
    }));
    cfg.bind = "127.0.0.1:0".to_owned();
    cfg.admin_api_bind = "127.0.0.1:0".to_owned();
    cfg.asset_http_bind = None;
    cfg.masterlist_url = None;
    cfg.web_panel_bind = None;
    cfg.allow_loopback_admin = false;
    cfg.resources_dir = tmp.join("resources");
    cfg.ensured_resources.clear();
    cfg.enabled_resources.clear();
    cfg.db_path = Some(tmp.join("db.sqlite"));
    cfg.bans_path = Some(tmp.join("bans.json"));
    cfg.characters_path = Some(tmp.join("characters.json"));
    cfg.economy_path = Some(tmp.join("economy.json"));
    cfg.admin_audit_path = Some(tmp.join("audit.log"));
    cfg
}

fn connect(server: &mut Server, nick: &str) -> ClientTransport {
    let addr = server.local_addr().to_string();
    let mut c = ClientTransport::new();
    c.connect(&addr, nick, 0x1111).unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end && c.status() != ConnectionStatus::Connected {
        server.step(Instant::now());
        let _ = c.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        c.status(),
        ConnectionStatus::Connected,
        "{nick:?} did not join"
    );
    c
}

/// A server name over the v1 heartbeat limit (128 bytes) is cut when the configuration is
/// sanitised, with control characters removed; a short name and the default are untouched.
#[test]
fn server_name_is_cut_to_the_heartbeat_limit() {
    let mut cfg = ServerConfig::parse_toml(&format!("[server]\nname = \"{}\"\n", "y".repeat(300)));
    cfg.sanitize();
    assert_eq!(cfg.name.len(), MAX_SERVER_NAME_BYTES);

    let mut cfg = ServerConfig {
        name: "é".repeat(100),
        ..ServerConfig::default()
    };
    cfg.sanitize();
    assert!(
        cfg.name.len() <= MAX_SERVER_NAME_BYTES && cfg.name.chars().all(|c| c == 'é'),
        "{:?}",
        cfg.name
    );

    let mut cfg = ServerConfig {
        name: "My\u{7} Server\u{202E}".to_owned(),
        ..ServerConfig::default()
    };
    cfg.sanitize();
    assert_eq!(cfg.name, "My Server");

    // Joiners and direction marks that some scripts need are kept.
    let persian = "\u{645}\u{06cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}";
    let mut cfg = ServerConfig {
        name: persian.to_owned(),
        ..ServerConfig::default()
    };
    cfg.sanitize();
    assert_eq!(cfg.name, persian);

    let mut cfg = ServerConfig {
        name: "Normal server".to_owned(),
        ..ServerConfig::default()
    };
    cfg.sanitize();
    assert_eq!(cfg.name, "Normal server");
}

/// With a 129 to 300 byte name in the configuration players can still join and the v1
/// heartbeat still verifies (before, 256+ blocked every join and 129+ failed the heartbeat).
#[test]
fn long_server_name_still_joins_and_heartbeat_verifies() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    for len in [129usize, 200, 300] {
        let tmp = tmpdir("cfg1");
        let mut cfg = gen_cfg(&tmp);
        cfg.name = "x".repeat(len);
        let mut server = Server::bind(cfg).expect("bind");
        assert_eq!(
            server.build_signed_heartbeat().verify(now),
            Ok(()),
            "heartbeat with a {len} byte name"
        );
        let mut c = connect(&mut server, "Alice");
        c.disconnect("done");
        server.shutdown();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

/// A long game type used to make the v1 heartbeat unverifiable, so the server vanished
/// from the list. Values that do not fit are left out, the heartbeat stays valid.
#[test]
fn v1_heartbeat_stays_valid_with_long_gametype_and_mapname() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    for gt in [
        "Freeroam",
        "Freeroam Roleplay",
        "Freeroam Roleplay Deathmatch",
        &"g".repeat(200),
    ] {
        let mut server = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            ..ServerConfig::default()
        })
        .unwrap();
        server.set_convar("gametype", gt, false).unwrap();
        server
            .set_convar("mapname", &"m".repeat(100), false)
            .unwrap();
        let hb = server.build_signed_heartbeat();
        assert_eq!(
            hb.verify(now),
            Ok(()),
            "gametype {gt:?}: tags {:?}",
            hb.tags
        );
        assert!(
            hb.tags.len() <= 16 && hb.tags.iter().all(|t| t.len() <= 32),
            "{:?}",
            hb.tags
        );
        // Tags that fit the v1 limit (32 bytes) are sent as before, including ones over the
        // v2 heartbeat's 24-character tag limit ("gametype:Freeroam Roleplay" is 26 bytes).
        if gt.len() + "gametype:".len() <= 32 {
            let expected = format!("gametype:{gt}");
            assert!(
                hb.tags.contains(&expected),
                "a tag that fits is sent: {:?}",
                hb.tags
            );
        }
    }
}

/// Configured tags that already fill the list leave no room for the resource-set ones.
#[test]
fn v1_heartbeat_never_exceeds_16_tags() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let tags: Vec<String> = (0..16).map(|i| format!("tag{i}")).collect();
    let mut server = Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tags,
        ..ServerConfig::default()
    })
    .unwrap();
    server.set_convar("gametype", "Freeroam", false).unwrap();
    server.set_convar("mapname", "Los Santos", false).unwrap();
    let hb = server.build_signed_heartbeat();
    assert_eq!(hb.tags.len(), 16, "{:?}", hb.tags);
    assert_eq!(hb.verify(now), Ok(()));
}
