use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use americasm_server::{Server, ServerConfig};

mod common;

fn unique_temp_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "americasm_f16_live_{tag}_{}_{}",
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn send_admin_http(
    addr: SocketAddr,
    token: &str,
    method: &str,
    path: &str,
    body: &str,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect admin http");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write request");
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).expect("read response");
    let text = String::from_utf8_lossy(&resp).into_owned();
    let (head, resp_body) = text.split_once("\r\n\r\n").expect("valid HTTP response");
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .expect("HTTP status code");
    (status, resp_body.to_owned())
}

#[test]
fn f16_live_apply_and_reset_propagate_convars_and_notify_running_lua_resource() {
    let root = unique_temp_dir("apply");
    let res_dir = root.join("resources").join("f16-live-test");
    fs::create_dir_all(res_dir.join("server")).expect("create resource dirs");

    fs::write(
        res_dir.join("resource.toml"),
        r#"[resource]
api_version = 2
name = "f16-live-test"
version = "1.0.0"
author = "AmericasM Test"
description = "F16 live config apply integration test resource"
dependencies = []

[scripts]
server = ["server/main.lua"]
"#,
    )
    .expect("write resource.toml");

    fs::write(
        res_dir.join("config_schema.toml"),
        r#"[schema]
version = 1
description = "Verifies live apply propagation into running Lua resources."

[[fields]]
key = "paycheck_amount"
label = "Paycheck Amount"
description = "Live-configurable payout amount"
section = "Economy"
type = "integer"
default = 250
min = 50
max = 5000
step = 1
apply = "live"
role = "admin"

[[fields]]
key = "greeting_tag"
label = "Greeting Tag"
description = "Live-configurable tag"
section = "Display"
type = "text"
default = "initial_tag"
min_len = 2
max_len = 32
pattern = "identifier"
apply = "live"
role = "moderator"
"#,
    )
    .expect("write config_schema.toml");

    fs::write(
        res_dir.join("server").join("main.lua"),
        r#"AddEventHandler("onResourceConfigChanged", function(resName, values)
    if resName ~= "f16-live-test" or type(values) ~= "table" then
        return
    end
    local cvarVal = GetConvar("f16-live-test.paycheck_amount", "missing")
    local tagVal = GetConvar("f16-live-test.greeting_tag", "missing")
    SetConvar(
        "f16_live_observed",
        tostring(values.paycheck_amount) .. "|" .. tostring(values.greeting_tag) .. "|" .. cvarVal .. "|" .. tagVal
    )
end)
"#,
    )
    .expect("write server/main.lua");

    let mut cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        admin_api_bind: "127.0.0.1:0".to_owned(),
        admin_api_token: Some("f16-live-secret-token".to_owned()),
        asset_http_bind: None,
        web_panel_bind: None,
        db_path: Some(root.join("server.sqlite")),
        resources_dir: root.join("resources"),
        ensured_resources: vec!["f16-live-test".to_owned()],
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    cfg.sanitize();

    let mut server = Server::bind(cfg).expect("bind test server");
    let admin_addr = server.admin_http_addr().expect("admin http bound");

    // Startup hydration seeds defaults as ServerOnly ConVars.
    assert_eq!(
        server.get_convar("f16-live-test.paycheck_amount").as_deref(),
        Some("250")
    );
    assert_eq!(
        server.get_convar("f16-live-test.greeting_tag").as_deref(),
        Some("initial_tag")
    );

    // 1. Live apply via real Admin HTTP POST /v1/ops/resource-config/apply.
    let apply_body = r#"{"resource":"f16-live-test","values":{"paycheck_amount":777,"greeting_tag":"live_updated"},"reason":"QA F16 live test"}"#;
    let client_handle = thread::spawn(move || {
        send_admin_http(
            admin_addr,
            "f16-live-secret-token",
            "POST",
            "/v1/ops/resource-config/apply",
            apply_body,
        )
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    while !client_handle.is_finished() && Instant::now() < deadline {
        server.step(Instant::now());
        thread::sleep(Duration::from_millis(5));
    }
    let (status, resp_body) = client_handle.join().expect("http thread");
    assert_eq!(status, 200, "unexpected apply response: {resp_body}");
    assert!(
        resp_body.contains(r#""paycheck_amount""#) && resp_body.contains(r#""live_applied_keys""#),
        "expected live_applied_keys in response: {resp_body}"
    );

    // Ensure pending apply + Lua event side effects are processed on server tick.
    for _ in 0..3 {
        server.step(Instant::now());
    }

    assert_eq!(
        server.get_convar("f16-live-test.paycheck_amount").as_deref(),
        Some("777"),
        "F16 live apply must update ServerOnly ConVar immediately"
    );
    assert_eq!(
        server.get_convar("f16-live-test.greeting_tag").as_deref(),
        Some("live_updated")
    );
    assert_eq!(
        server.get_convar("f16_live_observed").as_deref(),
        Some("777|live_updated|777|live_updated"),
        "running Lua resource must receive onResourceConfigChanged and read updated ConVars live"
    );

    // 2. Live reset via real Admin HTTP POST /v1/ops/resource-config/reset restores defaults live.
    let reset_body = r#"{"resource":"f16-live-test","reason":"QA F16 reset test"}"#;
    let reset_handle = thread::spawn(move || {
        send_admin_http(
            admin_addr,
            "f16-live-secret-token",
            "POST",
            "/v1/ops/resource-config/reset",
            reset_body,
        )
    });
    let deadline2 = Instant::now() + Duration::from_secs(5);
    while !reset_handle.is_finished() && Instant::now() < deadline2 {
        server.step(Instant::now());
        thread::sleep(Duration::from_millis(5));
    }
    let (reset_status, reset_resp) = reset_handle.join().expect("reset thread");
    assert_eq!(reset_status, 200, "unexpected reset response: {reset_resp}");
    for _ in 0..3 {
        server.step(Instant::now());
    }
    assert_eq!(
        server.get_convar("f16-live-test.paycheck_amount").as_deref(),
        Some("250")
    );
    assert_eq!(
        server.get_convar("f16_live_observed").as_deref(),
        Some("250|initial_tag|250|initial_tag")
    );

    drop(server);
    let _ = fs::remove_dir_all(&root);
}
