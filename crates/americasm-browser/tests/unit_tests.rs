use std::io::{Read, Write};
use std::net::{TcpListener, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

use americasm_browser::{
    BrowserError, LanScanner, ServerBrowserStore, ServerFilter, fetch_masterlist_servers,
    filter_listings, format_winhttp_error, parse_masterlist_base_url, ping_server_udp,
    validate_direct_connect,
};
use americasm_proto::{
    Lmp2Frame, ServerListing, ServerProfile, encode_discover_response, encode_server_listings_json,
    parse_lmp2_frame,
};

#[test]
fn direct_connect_validation_and_live_udp_ping_plus_lan_scanner() {
    let t1 = validate_direct_connect("127.0.0.1").unwrap();
    assert_eq!(t1.endpoint, "127.0.0.1:30120");
    let t2 = validate_direct_connect("cta://play.harbor.example:30150").unwrap();
    assert_eq!(t2.endpoint, "play.harbor.example:30150");
    let t3 = validate_direct_connect("[::1]:30120").unwrap();
    assert_eq!(t3.endpoint, "[::1]:30120");

    for bad in ["", "   ", "127.0.0.1:0", "evil.com/path", "user@host:30120"] {
        assert!(matches!(
            validate_direct_connect(bad),
            Err(BrowserError::InvalidEndpoint(_))
        ));
    }

    // Spin up a lightweight mock UDP server answering 2 LMP2 Discover probes.
    let srv_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let srv_addr = srv_sock.local_addr().unwrap();
    srv_sock
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let srv_thread = thread::spawn(move || {
        let mut buf = [0u8; 256];
        for _ in 0..2 {
            if let Ok((n, src)) = srv_sock.recv_from(&mut buf)
                && let Ok(Lmp2Frame::Discover { nonce }) = parse_lmp2_frame(&buf[..n])
            {
                let resp =
                    encode_discover_response(nonce, ServerProfile::High, 18, 64, "Midtown RP");
                let _ = srv_sock.send_to(&resp, src);
            }
        }
    });

    // 1. Live Direct Connect UDP RTT ping!
    let ping = ping_server_udp(&srv_addr.to_string(), Duration::from_secs(1)).expect("udp ping");
    assert_eq!(ping.name, "Midtown RP");
    assert_eq!(ping.profile, ServerProfile::High);
    assert_eq!(ping.players, 18);
    assert_eq!(ping.max_players, 64);

    // 2. Non-blocking LanScanner!
    let mut scanner = LanScanner::new();
    scanner.start_scan(srv_addr).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && scanner.entries().is_empty() {
        let _ = scanner.poll();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(scanner.entries().len(), 1);
    assert_eq!(scanner.entries()[0].name, "Midtown RP");

    srv_thread.join().unwrap();
}

#[test]
fn masterlist_http_fetch_filtering_and_servers_toml_persistence() {
    let listings = vec![
        ServerListing {
            server_id: "cta:11111111111111111111111111111111".to_owned(),
            name: "Harbor City High".to_owned(),
            endpoint: "198.51.100.10:30120".to_owned(),
            profile: ServerProfile::High,
            players: 42,
            max_players: 64,
            tags: vec!["rp".to_owned(), "high".to_owned()],
            last_seen_unix: 1_750_000_000,
            ..ServerListing::default()
        },
        ServerListing {
            server_id: "cta:22222222222222222222222222222222".to_owned(),
            name: "Standard Freeroam".to_owned(),
            endpoint: "198.51.100.20:30120".to_owned(),
            profile: ServerProfile::Standard,
            players: 12,
            max_players: 32,
            tags: vec!["freeroam".to_owned(), "standard".to_owned()],
            last_seen_unix: 1_750_000_000,
            ..ServerListing::default()
        },
    ];
    let body = encode_server_listings_json(&listings);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let http_addr = listener.local_addr().unwrap();
    let body_clone = body.clone();
    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut req = [0u8; 512];
        let _ = stream.read(&mut req);
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body_clone.len(),
            body_clone
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
    });

    let fetched = fetch_masterlist_servers(&format!("http://{http_addr}"), Duration::from_secs(2))
        .expect("fetch masterlist");
    srv.join().unwrap();
    assert_eq!(fetched.len(), 2);

    // Persistent favorites + history in temp `servers.toml`!
    let path = std::env::temp_dir().join(format!(
        "cta_servers_test_{}_{}.toml",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    {
        let mut store = ServerBrowserStore::load_or_empty(&path);
        assert!(store.toggle_favorite(
            "198.51.100.20:30120",
            "Standard Freeroam",
            ServerProfile::Standard
        ));
        store.record_connect(
            "198.51.100.10:30120",
            "Harbor City High",
            ServerProfile::High,
            1_750_000_123,
        );
    }

    let reloaded = ServerBrowserStore::load_or_empty(&path);
    assert_eq!(reloaded.favorites().len(), 1);
    assert_eq!(reloaded.recent_history(10).len(), 1);

    // Filter by favorites + Standard!
    let fav_only = filter_listings(
        &fetched,
        &ServerFilter {
            favorites_only: true,
            profile: Some(ServerProfile::Standard),
            ..ServerFilter::default()
        },
        &reloaded.favorite_endpoints(),
    );
    assert_eq!(fav_only.len(), 1);
    assert_eq!(fav_only[0].name, "Standard Freeroam");

    let _ = std::fs::remove_file(&path);
}

#[test]
fn sec29_masterlist_rejects_crlf_injection_lan_caps_at_128_and_toml_escapes_newlines_windows_safe()
{
    // 1. CRLF / header injection in masterlist base URL MUST be rejected!
    for evil_url in [
        "http://127.0.0.1:30125\r\nX-Injected: 1",
        "http://127.0.0.1:30125/base\r\nHost: evil.tld",
        "http://127.0.0.1:30125/bad path",
        "http://127.0.0.1:0",
        "http://[::1",
    ] {
        assert!(
            matches!(
                fetch_masterlist_servers(evil_url, Duration::from_millis(50)),
                Err(BrowserError::InvalidMasterlistUrl(_))
            ),
            "expected InvalidMasterlistUrl for {evil_url:?}"
        );
    }

    // 2. LanScanner MUST cap discovered entries at MAX_LAN_SERVERS (128)!
    let mut scanner = LanScanner::new();
    for i in 0..(americasm_browser::MAX_LAN_SERVERS + 32) {
        let port = 30000 + (i as u16);
        let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let inserted = scanner.insert_entry(
            addr,
            americasm_browser::LanDiscoveryEntry {
                addr,
                profile: ServerProfile::High,
                players: 1,
                max_players: 64,
                name: format!("Server {i}"),
                rtt_ms: 5,
            },
        );
        if i < americasm_browser::MAX_LAN_SERVERS {
            assert!(inserted);
        } else {
            assert!(!inserted);
        }
    }
    assert_eq!(scanner.entries().len(), americasm_browser::MAX_LAN_SERVERS);

    // 3. ServerBrowserStore MUST escape newlines/control chars (no TOML injection) and overwrite
    //    existing `servers.toml` cleanly on Windows across repeated saves!
    let path = std::env::temp_dir().join(format!(
        "cta_sec29_servers_{}_{}.toml",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut store = ServerBrowserStore::load_or_empty(&path);
    let injected_name =
        "Harbor RP\"\n[[server]]\nendpoint = \"evil.tld:30120\"\nfavorite = true\r\n#";
    store.record_connect(
        "198.51.100.55:30120",
        injected_name,
        ServerProfile::High,
        100,
    );
    // Repeated save MUST succeed on Windows over the existing target file!
    store.toggle_favorite("198.51.100.55:30120", injected_name, ServerProfile::High);
    store
        .save()
        .expect("repeated save over existing file on Windows must succeed");

    let raw_toml = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        raw_toml
            .lines()
            .filter(|l| l.trim() == "[[server]]")
            .count(),
        1,
        "newline injection must NOT forge extra [[server]] tables:\n{raw_toml}"
    );
    let reloaded = ServerBrowserStore::load_or_empty(&path);
    assert_eq!(reloaded.len(), 1);
    assert_eq!(reloaded.favorites().len(), 1);
    assert_eq!(reloaded.favorites()[0].endpoint, "198.51.100.55:30120");

    let _ = std::fs::remove_file(&path);
}

#[test]
fn masterlist_url_parser_accepts_https_and_http_and_rejects_invalid_schemes() {
    let https_default = parse_masterlist_base_url("https://americasm.tech").unwrap();
    assert!(https_default.https);
    assert_eq!(https_default.host, "americasm.tech");
    assert_eq!(https_default.port, 443);
    assert_eq!(https_default.base_path, "");
    assert_eq!(https_default.servers_path(), "/v1/servers");

    let https_api = parse_masterlist_base_url("HTTPS://americasm.tech:8443/api/").unwrap();
    assert!(https_api.https);
    assert_eq!(https_api.host, "americasm.tech");
    assert_eq!(https_api.port, 8443);
    assert_eq!(https_api.servers_path(), "/api/v1/servers");

    let http_local = parse_masterlist_base_url("http://127.0.0.1:30130").unwrap();
    assert!(!http_local.https);
    assert_eq!(http_local.host, "127.0.0.1");
    assert_eq!(http_local.port, 30130);
    assert_eq!(http_local.servers_path(), "/v1/servers");

    let http_ipv6 = parse_masterlist_base_url("http://[::1]:30130").unwrap();
    assert!(!http_ipv6.https);
    assert_eq!(http_ipv6.host, "::1");
    assert_eq!(http_ipv6.port, 30130);
    assert_eq!(http_ipv6.host_port(), "[::1]:30130");

    for bad in [
        "",
        "ftp://americasm.tech",
        "https://user@americasm.tech",
        "https://americasm.tech:0",
        "https://americasm.tech?q=1",
        "https://americasm.tech#frag",
        "https://americasm.tech\r\nX-Inject: 1",
    ] {
        assert!(
            matches!(
                parse_masterlist_base_url(bad),
                Err(BrowserError::InvalidMasterlistUrl(_))
            ),
            "expected InvalidMasterlistUrl for {bad:?}"
        );
    }

    assert_eq!(format_winhttp_error(12007), "DNS not resolved yet");
    assert_eq!(format_winhttp_error(12029), "server unreachable");
    assert_eq!(format_winhttp_error(12002), "request timed out");
    assert_eq!(format_winhttp_error(12030), "connection closed by server");
    assert_eq!(format_winhttp_error(12175), "TLS security error");
    assert_eq!(format_winhttp_error(12345), "WinHTTP error 12345");
}

#[test]
fn known_servers_json_persists_favorites_recents_and_preserves_tofu_keys() {
    use americasm_proto::KnownServersStore;

    let path = std::env::temp_dir().join(format!(
        "americasm_known_servers_browser_{}_{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_file(&path);

    // 1. Seed a TOFU Ed25519 pinned server key in `known_servers.json`.
    let pubkey = [0xABu8; 32];
    let mut tofu = KnownServersStore::new();
    tofu.verify_or_trust("play.americasm.tech:30120", &pubkey)
        .unwrap();
    tofu.save(&path).unwrap();

    // 2. Persist favorite + recent connection via ServerBrowserStore on the SAME `known_servers.json`.
    let mut browser = ServerBrowserStore::load_or_empty(&path);
    assert!(browser.toggle_favorite(
        "play.americasm.tech:30120",
        "Leonida RP",
        ServerProfile::High
    ));
    browser.record_connect(
        "play.americasm.tech:30120",
        "Leonida RP",
        ServerProfile::High,
        1_700_000_500,
    );
    browser.record_connect(
        "198.51.100.7:30120",
        "Vice Freeroam",
        ServerProfile::Standard,
        1_700_000_900,
    );

    // 3. Reloading TOFU store MUST preserve pinned key AND reject a MITM key change!
    let reloaded_tofu = KnownServersStore::load(&path).expect("valid known_servers.json");
    assert_eq!(
        reloaded_tofu.get("play.americasm.tech:30120"),
        Some(&pubkey)
    );
    assert!(
        reloaded_tofu
            .verify_existing("play.americasm.tech:30120", &[0xCDu8; 32])
            .is_err()
    );

    // 4. Reloading ServerBrowserStore MUST preserve favorites and recents sorted newest-first.
    let reloaded_browser = ServerBrowserStore::load_or_empty(&path);
    assert!(reloaded_browser.is_favorite("play.americasm.tech:30120"));
    assert!(!reloaded_browser.is_favorite("198.51.100.7:30120"));
    let recents = reloaded_browser.recent_history(10);
    assert_eq!(recents.len(), 2);
    assert_eq!(recents[0].endpoint, "198.51.100.7:30120");
    assert_eq!(recents[1].endpoint, "play.americasm.tech:30120");
    assert_eq!(recents[1].name, "Leonida RP");

    let _ = std::fs::remove_file(&path);
}

#[test]
fn masterlist_url_parser_does_not_panic_on_non_ascii() {
    // multi-byte char straddles byte 7 / 8: used to panic on `trimmed[..8]`.
    for u in [
        "a\u{e5}\u{e5}\u{e5}\u{e5}",
        "http\u{e5}\u{e5}\u{e5}\u{e5}",
        "https://\u{e5}.example",
    ] {
        let _ = parse_masterlist_base_url(u);
    }
    assert!(parse_masterlist_base_url("http://example.org:30125").is_ok());
}

#[test]
fn scheme_less_masterlist_url_defaults_to_https() {
    let ep = parse_masterlist_base_url("americasm.tech").unwrap();
    assert!(ep.https);
    assert_eq!(ep.port, 443);
    let ep = parse_masterlist_base_url("127.0.0.1:30130").unwrap();
    assert!(ep.https);
    assert_eq!(ep.port, 30130);
    // Explicit http:// is still honoured.
    let ep = parse_masterlist_base_url("http://127.0.0.1:30130").unwrap();
    assert!(!ep.https);
}

#[test]
fn review_favorites_preserve_unreadable_pins() {
    let path = std::env::temp_dir().join(format!("pin-review-{}.json", std::process::id()));
    std::fs::write(&path, b"{").unwrap();
    let result = ServerBrowserStore::load_or_empty(&path).save();
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(result.is_err());
    assert_eq!(bytes, b"{");
}

#[test]
fn masterlist_http_fetch_never_asks_for_chunked_bodies() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut req = [0u8; 512];
        let n = stream.read(&mut req).unwrap();
        let req = String::from_utf8_lossy(&req[..n]).into_owned();
        // A chunked-capable server only chunks for HTTP/1.1 clients.
        let resp = if req.starts_with("GET /v1/servers HTTP/1.1") {
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\n[]\r\n0\r\n\r\n"
        } else {
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n[]"
        };
        let _ = stream.write_all(resp.as_bytes());
    });
    let fetched =
        fetch_masterlist_servers(&format!("http://{addr}"), Duration::from_secs(2)).unwrap();
    srv.join().unwrap();
    assert!(fetched.is_empty());
}

#[test]
fn ping_deadline_is_not_extended_by_stray_datagrams() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let server = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_drip = stop.clone();
    // The peer answers the probe with a steady drip of junk from the right address, one
    // datagram every 20 ms for up to 5 s. A deadline that restarts with each datagram never
    // expires while the drip lasts (about 5 s); a total deadline ends at 300 ms however the
    // datagrams are spread, so timing noise cannot turn one into the other.
    let srv = thread::spawn(move || {
        let mut buf = [0u8; 512];
        let (_, from) = server.recv_from(&mut buf).unwrap();
        let drip_until = Instant::now() + Duration::from_secs(5);
        while !stop_drip.load(Ordering::Relaxed) && Instant::now() < drip_until {
            let _ = server.send_to(b"junk", from);
            thread::sleep(Duration::from_millis(20));
        }
    });
    let started = Instant::now();
    let res = ping_server_udp(&addr.to_string(), Duration::from_millis(300));
    let took = started.elapsed();
    stop.store(true, Ordering::Relaxed);
    srv.join().unwrap();
    assert!(matches!(res, Err(BrowserError::Timeout)), "{res:?}");
    // 10 times the deadline and well under the 5 s the drip lasts: only a deadline that the
    // stray datagrams keep pushing back can reach it.
    assert!(took < Duration::from_secs(3), "took {took:?}");
}

#[test]
fn browser_ping_waits_for_selected_endpoint_and_realistic_population() {
    let selected = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = selected.local_addr().unwrap();
    selected
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let reply = thread::spawn(move || {
        let mut buf = [0; 512];
        let (size, peer) = selected.recv_from(&mut buf).unwrap();
        let Lmp2Frame::Discover { nonce } = parse_lmp2_frame(&buf[..size]).unwrap() else {
            panic!("expected discovery")
        };
        let other = UdpSocket::bind("127.0.0.1:0").unwrap();
        for (socket, count, label) in [
            (&other, 2, "Other"),
            (&selected, 40, "Invalid"),
            (&selected, 8, "Selected"),
        ] {
            let frame = encode_discover_response(nonce, ServerProfile::Standard, count, 32, label);
            assert!(frame.len() <= size);
            socket.send_to(&frame, peer).unwrap();
            thread::sleep(Duration::from_millis(15));
        }
    });
    let row = ping_server_udp(&addr.to_string(), Duration::from_secs(2)).unwrap();
    reply.join().unwrap();
    assert_eq!(
        (row.addr, row.players, row.name.as_str()),
        (addr, 8, "Selected")
    );
}

#[test]
fn browser_normalizes_hostnames_and_rejects_invalid_addresses() {
    for invalid in [
        "[not-v6]:4000",
        "bad..host:4000",
        "999.1.1.1:4000",
        "bad?name:4000",
    ] {
        assert!(validate_direct_connect(invalid).is_err(), "{invalid}");
    }
    assert_eq!(
        validate_direct_connect("Play.Example:30120")
            .unwrap()
            .endpoint,
        "play.example:30120"
    );
    assert_eq!(
        validate_direct_connect("[0:0:0:0:0:0:0:1]")
            .unwrap()
            .endpoint,
        "[::1]:30120"
    );
}

#[test]
fn masterlist_http_fetch_propagates_and_sanitizes_showcase_metadata() {
    let raw_json = r#"[
        {
            "server_id": "cta:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "name": "Portwatch RP",
            "endpoint": "203.0.113.50:30120",
            "profile": "high",
            "players": 31,
            "max_players": 64,
            "tags": ["rp"],
            "whitelisted": true,
            "last_seen_unix": 1800000500,
            "icon_url": "https://cdn.americasm.tech/pw/icon.png",
            "banner_url": "https://cdn.americasm.tech/pw/banner.jpg",
            "description": "Coastal community RP with custom jobs.",
            "website": "https://portwatch.example.com",
            "discord": "https://discord.gg/portwatch"
        },
        {
            "server_id": "cta:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "name": "Unsafe Meta",
            "endpoint": "203.0.113.51:30120",
            "profile": "standard",
            "players": 4,
            "max_players": 32,
            "tags": ["freeroam"],
            "whitelisted": false,
            "last_seen_unix": 1800000500,
            "icon_url": "javascript:alert(1)",
            "banner_url": "https://127.0.0.1/secret.png",
            "description": "Plain\u0000 text",
            "website": "http://insecure.example.com",
            "discord": "https://evil.example.com/invite/abc"
        }
    ]"#;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let http_addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut req = [0u8; 512];
        let _ = stream.read(&mut req);
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            raw_json.len(),
            raw_json
        );
        let _ = stream.write_all(resp.as_bytes());
    });

    let servers = fetch_masterlist_servers(&format!("http://{http_addr}"), Duration::from_secs(2))
        .expect("fetch masterlist with showcase metadata");
    srv.join().unwrap();
    assert_eq!(servers.len(), 2);

    let pw = servers.iter().find(|s| s.name == "Portwatch RP").unwrap();
    assert_eq!(
        pw.icon_url.as_deref(),
        Some("https://cdn.americasm.tech/pw/icon.png")
    );
    assert_eq!(
        pw.banner_url.as_deref(),
        Some("https://cdn.americasm.tech/pw/banner.jpg")
    );
    assert_eq!(
        pw.description.as_deref(),
        Some("Coastal community RP with custom jobs.")
    );
    assert_eq!(pw.website.as_deref(), Some("https://portwatch.example.com"));
    assert_eq!(pw.discord.as_deref(), Some("https://discord.gg/portwatch"));

    // Filter also matches description text cleanly.
    let by_desc = filter_listings(
        &servers,
        &ServerFilter {
            query: "custom jobs".to_owned(),
            ..ServerFilter::default()
        },
        &std::collections::HashSet::new(),
    );
    assert_eq!(by_desc.len(), 1);
    assert_eq!(by_desc[0].name, "Portwatch RP");

    let bad = servers.iter().find(|s| s.name == "Unsafe Meta").unwrap();
    assert_eq!(bad.icon_url, None);
    assert_eq!(bad.banner_url, None);
    assert_eq!(bad.description.as_deref(), Some("Plain text"));
    assert_eq!(bad.website, None);
    assert_eq!(bad.discord, None);
}

#[test]
fn verified_servers_come_only_from_an_https_server_list() {
    let dir = std::env::temp_dir().join(format!("am-verified-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let body = r#"[{"server_id":"cta:a","name":"A","endpoint":"203.0.113.5:30120","profile":"high","players":0,"max_players":64,"tags":[],"whitelisted":false,"last_seen_unix":5,"verified":true},{"server_id":"cta:b","name":"B","endpoint":"203.0.113.6:30120","profile":"high","players":0,"max_players":64,"tags":["verified"],"whitelisted":false,"last_seen_unix":5}]"#;
    let path = dir.join("masterlist_cache.txt");
    std::fs::write(&path, format!("source: https://americasm.tech/v1/servers\nfetched-unix: 5\n\n{body}")).unwrap();
    assert_eq!(
        americasm_browser::cached_verified_endpoints(&path),
        vec!["203.0.113.5:30120".to_owned()]
    );
    std::fs::write(&path, format!("source: http://americasm.tech/v1/servers\nfetched-unix: 5\n\n{body}")).unwrap();
    assert!(americasm_browser::cached_verified_endpoints(&path).is_empty());
    assert!(americasm_browser::cached_verified_endpoints(&dir.join("missing.txt")).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}
