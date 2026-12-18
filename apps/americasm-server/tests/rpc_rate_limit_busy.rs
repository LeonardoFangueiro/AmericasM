//! T-015 regression tests: rate-limited `__am:rpc:req` NetEvents must fail fast
//! with an immediate `(req_id, false, "busy")` RPC error reply (< 100 ms) instead
//! of dropping silently and forcing `lib.callback.await` to wait out its 10 s timeout,
//! while never executing the callback handler and still applying the existing strike policy.

use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{
    BagTarget, BagValue, ClientEvent, ClientTransport, ConnectionStatus, EventTarget, PlayerId,
    PlayerIdentity,
};
use americasm_scripting::{
    EVENT_RPC_REQUEST, EVENT_RPC_RESPONSE, ScriptValue, decode_script_args, encode_script_args,
};
use americasm_server::{Server, ServerConfig};

mod common;

fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_t015_{}_{}_{}",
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

fn build_rpc_test_server(tag: &str) -> (Server, PathBuf) {
    let dir = unique_temp_dir(tag);
    let res_root = dir.join("resources");
    let demo_res = res_root.join("t015-rpc-test");
    fs::create_dir_all(demo_res.join("server")).expect("mkdir test resource");
    fs::write(
        demo_res.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "t015-rpc-test"
version = "1.0.0"
author = "IntegrationTest"

[scripts]
server = ["server/main.lua"]
"#,
    )
    .expect("write resource.toml");
    fs::write(
        demo_res.join("server/main.lua"),
        r#"
GlobalState.t015_handler_calls = 0
GlobalState.t015_flood_events = 0

AddEventHandler("OnSuspiciousAction", function(src, category, details)
    if category == "flood" then
        GlobalState.t015_flood_events = (GlobalState.t015_flood_events or 0) + 1
    end
end)

RegisterServerCallback("t015:echo", function(src, tag)
    local count = (GlobalState.t015_handler_calls or 0) + 1
    GlobalState.t015_handler_calls = count
    return {
        ok = true,
        who = src,
        tag = tostring(tag or ""),
        count = count,
    }
end)
"#,
    )
    .expect("write server/main.lua");

    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        max_players: 8,
        name: format!("T015 Test ({tag})"),
        tick_rate_hz: 50,
        resources_dir: res_root,
        ensured_resources: vec!["t015-rpc-test".to_owned()],
        enable_anticheat: false,
        allow_loopback_admin: false,
        // Keep RateLimitPolicy::default() untouched (event_burst=24, events_per_sec=12).
        // The watchdog is not under test here.
        lua_sandbox: common::roomy_lua(),
        ..ServerConfig::default()
    };
    let server = Server::bind(cfg).expect("bind server");
    (server, dir)
}

fn pump_until<F>(
    server: &mut Server,
    client: &mut ClientTransport,
    events: &mut Vec<ClientEvent>,
    timeout: Duration,
    mut pred: F,
) -> bool
where
    F: FnMut(&Server, &ClientTransport, &[ClientEvent]) -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let now = Instant::now();
        server.step(now);
        events.extend(client.poll().events);
        if pred(server, client, events) {
            return true;
        }
        thread::sleep(Duration::from_millis(2));
    }
    false
}

fn connect_client(server: &mut Server, nick: &str) -> (ClientTransport, Vec<ClientEvent>) {
    let addr = server.local_addr().to_string();
    let mut client = ClientTransport::new();
    client.set_identity(PlayerIdentity::generate().expect("generate identity"));
    client.connect(&addr, nick, 0x1001).expect("connect");
    let mut events = Vec::new();
    assert!(
        pump_until(
            server,
            &mut client,
            &mut events,
            Duration::from_secs(3),
            |_, c, _| c.status() == ConnectionStatus::Connected,
        ),
        "client '{nick}' failed to connect"
    );
    events.clear();
    (client, events)
}

fn find_rpc_reply(events: &[ClientEvent], expected_req_id: i64) -> Option<Vec<ScriptValue>> {
    events.iter().find_map(|ev| {
        if let ClientEvent::NetEvent {
            name,
            sender_id,
            payload,
            ..
        } = ev
            && name == EVENT_RPC_RESPONSE
            && *sender_id == PlayerId::SERVER
            && let Ok(args) = decode_script_args(payload)
            && args.first() == Some(&ScriptValue::Int(expected_req_id))
        {
            Some(args)
        } else {
            None
        }
    })
}

fn encode_rpc_req(req_id: i64, callback: &str, arg: &str) -> Vec<u8> {
    encode_script_args(&[
        ScriptValue::Int(req_id),
        ScriptValue::Str(callback.to_owned()),
        ScriptValue::Array(vec![ScriptValue::Str(arg.to_owned())]),
    ])
    .expect("encode __am:rpc:req")
}

#[test]
fn rate_limited_rpc_fails_fast_with_busy_without_executing_handler_and_keeps_strikes() {
    let (mut server, dir) = build_rpc_test_server("busy_fast_fail");
    let (mut alice, mut events) = connect_client(&mut server, "Alice");

    // 1. Baseline: a normal RPC succeeds and runs the handler once.
    let ok_req = encode_rpc_req(1, "t015:echo", "baseline");
    alice
        .send_net_event_to(EventTarget::Server, EVENT_RPC_REQUEST, &ok_req)
        .expect("send baseline rpc");
    assert!(
        pump_until(
            &mut server,
            &mut alice,
            &mut events,
            Duration::from_secs(1),
            |_, _, evs| find_rpc_reply(evs, 1).is_some(),
        ),
        "baseline RPC must succeed"
    );
    let baseline_reply = find_rpc_reply(&events, 1).expect("baseline reply");
    assert_eq!(baseline_reply.get(1), Some(&ScriptValue::Bool(true)));
    assert_eq!(
        server
            .state_bags()
            .get(BagTarget::Global, "t015_handler_calls"),
        Some(&BagValue::Int(1)),
        "baseline RPC must execute handler exactly once"
    );

    // 2. Exhaust the per-client NetEvent token bucket (default event_burst=24, events_per_sec=12)
    //    using ordinary chatty script events, then immediately send an RPC request.
    events.clear();
    for i in 0..24u32 {
        let noise = format!("noise-{i}");
        alice
            .send_net_event_to(EventTarget::Server, "t015:chatty", noise.as_bytes())
            .expect("send noise event");
    }
    let flood_req = encode_rpc_req(42, "t015:echo", "under-flood");
    let sent_at = Instant::now();
    alice
        .send_net_event_to(EventTarget::Server, EVENT_RPC_REQUEST, &flood_req)
        .expect("send rate-limited rpc");

    let got_reply = pump_until(
        &mut server,
        &mut alice,
        &mut events,
        Duration::from_millis(250),
        |_, _, evs| find_rpc_reply(evs, 42).is_some(),
    );
    let elapsed = sent_at.elapsed();
    eprintln!(
        "[T-015] rate-limited __am:rpc:req reply: arrived={} elapsed_ms={:.2}",
        got_reply,
        elapsed.as_secs_f64() * 1000.0
    );

    assert!(
        got_reply,
        "rate-limited __am:rpc:req must receive immediate __am:rpc:res instead of timing out"
    );
    assert!(
        elapsed < Duration::from_millis(100),
        "busy RPC error reply must arrive in < 100 ms, took {:?}",
        elapsed
    );

    let busy_reply = find_rpc_reply(&events, 42).expect("busy reply for req 42");
    assert_eq!(busy_reply.first(), Some(&ScriptValue::Int(42)));
    assert_eq!(busy_reply.get(1), Some(&ScriptValue::Bool(false)));
    assert_eq!(
        busy_reply.get(2),
        Some(&ScriptValue::Str("busy".to_owned())),
        "rate-limited RPC reply error reason must be 'busy'"
    );
    assert_eq!(
        server
            .state_bags()
            .get(BagTarget::Global, "t015_handler_calls"),
        Some(&BagValue::Int(1)),
        "rate-limited RPC must NEVER execute the server callback handler"
    );

    // 3. Strike action must STILL fire on rate-limited `__am:rpc:req` (suspicious flood hook +
    //    kick once sustained drops reach `FLOOD_KICK_DROPS`).
    assert!(
        matches!(
            server
                .state_bags()
                .get(BagTarget::Global, "t015_flood_events"),
            Some(BagValue::Int(n)) if *n >= 1
        ),
        "apply_client_strike_action must still fire OnSuspiciousAction('flood') on rate-limited RPC"
    );
    let flood_count = americasm_server::security::FLOOD_KICK_DROPS + 40;
    for i in 0..flood_count {
        let req = encode_rpc_req(1000 + i64::from(i), "t015:echo", "strike-burst");
        let _ = alice.send_net_event_to(EventTarget::Server, EVENT_RPC_REQUEST, &req);
        if i % 50 == 49 {
            server.step(Instant::now());
            events.extend(alice.poll().events);
        }
    }
    let kicked = pump_until(
        &mut server,
        &mut alice,
        &mut events,
        Duration::from_secs(2),
        |srv, c, evs| {
            srv.client_count() == 0
                || c.status() == ConnectionStatus::Disconnected
                || evs
                    .iter()
                    .any(|e| matches!(e, ClientEvent::Disconnected { .. }))
        },
    );
    assert!(
        kicked,
        "continued flooding with __am:rpc:req must still hit FLOOD_KICK_DROPS and kick the client"
    );
    // Only the few requests admitted by natural 12/s bucket refill during the flood window may
    // have run the handler; the ~400+ rate-limited RPCs must never execute it.
    let final_calls = match server
        .state_bags()
        .get(BagTarget::Global, "t015_handler_calls")
    {
        Some(BagValue::Int(n)) => *n,
        other => panic!("unexpected t015_handler_calls value: {other:?}"),
    };
    assert!(
        final_calls < 60,
        "rate-limited RPCs during strike flood must not execute handler (got {final_calls} calls out of {flood_count})"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rate_limited_rpc_recovers_after_backoff_window() {
    let (mut server, dir) = build_rpc_test_server("busy_retry_recovery");
    let (mut alice, mut events) = connect_client(&mut server, "Alice");

    // Exhaust the 24-token event bucket completely.
    for i in 0..25u32 {
        let noise = format!("burst-{i}");
        alice
            .send_net_event_to(EventTarget::Server, "t015:chatty", noise.as_bytes())
            .expect("send noise");
    }

    // Attempt 1 under flood: must fail fast with "busy".
    let req1 = encode_rpc_req(100, "t015:echo", "first-try");
    let t0 = Instant::now();
    alice
        .send_net_event_to(EventTarget::Server, EVENT_RPC_REQUEST, &req1)
        .expect("send req 100");
    assert!(
        pump_until(
            &mut server,
            &mut alice,
            &mut events,
            Duration::from_millis(100),
            |_, _, evs| find_rpc_reply(evs, 100).is_some(),
        ),
        "first attempt under flood must receive busy reply in < 100 ms"
    );
    let busy_elapsed = t0.elapsed();
    let r1 = find_rpc_reply(&events, 100).expect("reply 100");
    assert_eq!(r1.get(1), Some(&ScriptValue::Bool(false)));
    assert_eq!(r1.get(2), Some(&ScriptValue::Str("busy".to_owned())));
    assert_eq!(
        server
            .state_bags()
            .get(BagTarget::Global, "t015_handler_calls"),
        Some(&BagValue::Int(0)),
        "handler must not run on busy reply"
    );

    // Wait 300 ms (within americasm-lib's 250-400 ms jittered retry window) so tokens refill.
    thread::sleep(Duration::from_millis(300));

    // Attempt 2 after backoff: must succeed cleanly.
    let req2 = encode_rpc_req(101, "t015:echo", "retry-ok");
    alice
        .send_net_event_to(EventTarget::Server, EVENT_RPC_REQUEST, &req2)
        .expect("send req 101");
    assert!(
        pump_until(
            &mut server,
            &mut alice,
            &mut events,
            Duration::from_secs(1),
            |_, _, evs| find_rpc_reply(evs, 101).is_some(),
        ),
        "retry after 300 ms backoff must succeed"
    );
    let total_elapsed = t0.elapsed();
    let r2 = find_rpc_reply(&events, 101).expect("reply 101");
    assert_eq!(r2.get(1), Some(&ScriptValue::Bool(true)));
    assert_eq!(
        server
            .state_bags()
            .get(BagTarget::Global, "t015_handler_calls"),
        Some(&BagValue::Int(1)),
        "handler must execute once on the successful retry"
    );
    eprintln!(
        "[T-015] busy_reply_ms={:.2} total_retry_answer_ms={:.2}",
        busy_elapsed.as_secs_f64() * 1000.0,
        total_elapsed.as_secs_f64() * 1000.0
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rate_limited_malformed_or_non_server_rpc_emits_no_spurious_reply() {
    let (mut server, dir) = build_rpc_test_server("busy_malformed");
    let (mut alice, mut events) = connect_client(&mut server, "Alice");

    for i in 0..25u32 {
        let noise = format!("burst-{i}");
        alice
            .send_net_event_to(EventTarget::Server, "t015:chatty", noise.as_bytes())
            .expect("send noise");
    }

    // Malformed payload targeting Server + valid payload targeting Broadcast must NOT elicit replies.
    alice
        .send_net_event_to(EventTarget::Server, EVENT_RPC_REQUEST, &[0xff, 0x00, 0x01])
        .expect("send malformed rpc");
    let wrong_target = encode_rpc_req(777, "t015:echo", "broadcast");
    alice
        .send_net_event_to(EventTarget::Broadcast, EVENT_RPC_REQUEST, &wrong_target)
        .expect("send broadcast rpc");

    pump_until(
        &mut server,
        &mut alice,
        &mut events,
        Duration::from_millis(80),
        |_, _, _| false,
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ClientEvent::NetEvent { name, .. } if name == EVENT_RPC_RESPONSE)),
        "malformed or non-server-targeted __am:rpc:req must not elicit __am:rpc:res"
    );

    let _ = fs::remove_dir_all(&dir);
}
