//! T-015 regression tests: rate-limited `__am:rpc:req` NetEvents must fail fast
//! with an immediate `(req_id, false, "busy")` RPC error reply (answered by the very next
//! server step, not after a timer) instead of dropping silently and forcing
//! `lib.callback.await` to wait out its 10 s timeout, while never executing the callback
//! handler and still applying the existing strike policy.
//!
//! The server's token bucket refills against the `now` it is stepped with. These tests step it
//! with a [`ServerClock`] that only moves when a test says so, so how many tokens are left
//! never depends on how long the machine took between two statements.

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

/// Upper bound for every "this must arrive" wait. A passing wait returns as soon as its
/// condition holds; the bound only keeps a broken build from hanging.
const WAIT_CAP: Duration = Duration::from_secs(20);

/// Server steps (2 ms of real sleep each) a busy reply may take after the request was sent:
/// the reply is produced by the step that reads the request, so one or two are enough. Counting
/// steps instead of milliseconds keeps the check independent of how fast the machine is.
const MAX_STEPS_TO_REPLY: usize = 25;

/// The `now` the server is stepped with. It advances by `tick` per step (so connect timers see
/// time pass) and can be frozen or moved explicitly.
struct ServerClock {
    base: Instant,
    elapsed: Duration,
    tick: Duration,
}

impl ServerClock {
    fn new() -> Self {
        Self {
            base: Instant::now(),
            elapsed: Duration::ZERO,
            tick: Duration::from_millis(2),
        }
    }

    fn now(&self) -> Instant {
        self.base + self.elapsed
    }

    /// Stops the clock: no token bucket refills until [`Self::advance`].
    fn freeze(&mut self) {
        self.tick = Duration::ZERO;
    }

    /// Lets the clock run again, 2 ms per server step.
    fn unfreeze(&mut self) {
        self.tick = Duration::from_millis(2);
    }

    fn advance(&mut self, by: Duration) {
        self.elapsed += by;
    }
}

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

/// Steps the server (at the clock's `now`) and polls the client until `pred` holds. Returns the
/// number of steps it took, or `None` when `WAIT_CAP` of real time passed first.
fn pump_until<F>(
    server: &mut Server,
    client: &mut ClientTransport,
    events: &mut Vec<ClientEvent>,
    clock: &mut ServerClock,
    mut pred: F,
) -> Option<usize>
where
    F: FnMut(&Server, &ClientTransport, &[ClientEvent]) -> bool,
{
    let deadline = Instant::now() + WAIT_CAP;
    let mut steps = 0;
    while Instant::now() < deadline {
        server.step(clock.now());
        steps += 1;
        clock.elapsed += clock.tick;
        events.extend(client.poll().events);
        if pred(server, client, events) {
            return Some(steps);
        }
        thread::sleep(Duration::from_millis(2));
    }
    None
}

fn connect_client(
    server: &mut Server,
    clock: &mut ServerClock,
    nick: &str,
) -> (ClientTransport, Vec<ClientEvent>) {
    let addr = server.local_addr().to_string();
    let mut client = ClientTransport::new();
    client.set_identity(PlayerIdentity::generate().expect("generate identity"));
    client.connect(&addr, nick, 0x1001).expect("connect");
    let mut events = Vec::new();
    assert!(
        pump_until(server, &mut client, &mut events, clock, |_, c, _| {
            c.status() == ConnectionStatus::Connected
        })
        .is_some(),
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
    let mut clock = ServerClock::new();
    let (mut alice, mut events) = connect_client(&mut server, &mut clock, "Alice");
    // From here on the token bucket only changes when this test spends tokens.
    clock.freeze();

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
            &mut clock,
            |_, _, evs| find_rpc_reply(evs, 1).is_some(),
        )
        .is_some(),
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
    //    using ordinary chatty script events, then immediately send an RPC request. The server
    //    clock is frozen, so no token comes back between the noise and the request.
    events.clear();
    for i in 0..24u32 {
        let noise = format!("noise-{i}");
        alice
            .send_net_event_to(EventTarget::Server, "t015:chatty", noise.as_bytes())
            .expect("send noise event");
    }
    let flood_req = encode_rpc_req(42, "t015:echo", "under-flood");
    alice
        .send_net_event_to(EventTarget::Server, EVENT_RPC_REQUEST, &flood_req)
        .expect("send rate-limited rpc");

    let steps_to_reply = pump_until(
        &mut server,
        &mut alice,
        &mut events,
        &mut clock,
        |_, _, evs| find_rpc_reply(evs, 42).is_some(),
    );
    eprintln!("[T-015] rate-limited __am:rpc:req reply after {steps_to_reply:?} server steps");

    let steps_to_reply = steps_to_reply.expect(
        "rate-limited __am:rpc:req must receive immediate __am:rpc:res instead of timing out",
    );
    assert!(
        steps_to_reply <= MAX_STEPS_TO_REPLY,
        "busy RPC error reply must come from the step that reads the request, took {steps_to_reply} steps"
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
    // The kick notice is sent through the same egress budget as the busy replies, which only
    // refills as server time passes: let the clock run (2 ms per step, so a few tokens come
    // back over the whole flood, never enough to matter against 400+ requests).
    clock.unfreeze();
    let flood_count = americasm_server::security::FLOOD_KICK_DROPS + 40;
    for i in 0..flood_count {
        let req = encode_rpc_req(1000 + i64::from(i), "t015:echo", "strike-burst");
        let _ = alice.send_net_event_to(EventTarget::Server, EVENT_RPC_REQUEST, &req);
        if i % 50 == 49 {
            server.step(clock.now());
            events.extend(alice.poll().events);
        }
    }
    let kicked = pump_until(
        &mut server,
        &mut alice,
        &mut events,
        &mut clock,
        |srv, c, evs| {
            srv.client_count() == 0
                || c.status() == ConnectionStatus::Disconnected
                || evs
                    .iter()
                    .any(|e| matches!(e, ClientEvent::Disconnected { .. }))
        },
    );
    assert!(
        kicked.is_some(),
        "continued flooding with __am:rpc:req must still hit FLOOD_KICK_DROPS and kick the client"
    );
    // Only the few requests admitted by the handful of tokens that came back while the server
    // clock ran for the flood may have run the handler; the ~400+ rate-limited RPCs must never
    // execute it.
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
    let mut clock = ServerClock::new();
    let (mut alice, mut events) = connect_client(&mut server, &mut clock, "Alice");
    clock.freeze();

    // Exhaust the 24-token event bucket completely.
    for i in 0..25u32 {
        let noise = format!("burst-{i}");
        alice
            .send_net_event_to(EventTarget::Server, "t015:chatty", noise.as_bytes())
            .expect("send noise");
    }

    // Attempt 1 under flood: must fail fast with "busy".
    let req1 = encode_rpc_req(100, "t015:echo", "first-try");
    alice
        .send_net_event_to(EventTarget::Server, EVENT_RPC_REQUEST, &req1)
        .expect("send req 100");
    let steps_to_busy = pump_until(
        &mut server,
        &mut alice,
        &mut events,
        &mut clock,
        |_, _, evs| find_rpc_reply(evs, 100).is_some(),
    )
    .expect("first attempt under flood must receive a busy reply");
    assert!(
        steps_to_busy <= MAX_STEPS_TO_REPLY,
        "first attempt under flood must receive its busy reply from the step that reads it, took {steps_to_busy} steps"
    );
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

    // Back off 300 ms (within americasm-lib's 250-400 ms jittered retry window) on the server's
    // clock: 12 tokens/s refill gives the bucket three tokens back. No real waiting involved.
    clock.advance(Duration::from_millis(300));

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
            &mut clock,
            |_, _, evs| find_rpc_reply(evs, 101).is_some(),
        )
        .is_some(),
        "retry after 300 ms backoff must succeed"
    );
    let r2 = find_rpc_reply(&events, 101).expect("reply 101");
    assert_eq!(r2.get(1), Some(&ScriptValue::Bool(true)));
    assert_eq!(
        server
            .state_bags()
            .get(BagTarget::Global, "t015_handler_calls"),
        Some(&BagValue::Int(1)),
        "handler must execute once on the successful retry"
    );
    eprintln!("[T-015] busy_reply_steps={steps_to_busy}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rate_limited_malformed_or_non_server_rpc_emits_no_spurious_reply() {
    let (mut server, dir) = build_rpc_test_server("busy_malformed");
    let mut clock = ServerClock::new();
    let (mut alice, mut events) = connect_client(&mut server, &mut clock, "Alice");
    clock.freeze();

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

    // Sentinel on the same ordered lane: a well-formed server-targeted request that is rate
    // limited too, so it gets a busy reply. The server reads the two requests above before this
    // one, so once its reply is here any reply they were going to get is here as well. This
    // replaces a fixed 80 ms wait, which proved nothing when the machine was slower than that.
    let sentinel = encode_rpc_req(778, "t015:echo", "sentinel");
    alice
        .send_net_event_to(EventTarget::Server, EVENT_RPC_REQUEST, &sentinel)
        .expect("send sentinel rpc");
    assert!(
        pump_until(
            &mut server,
            &mut alice,
            &mut events,
            &mut clock,
            |_, _, evs| find_rpc_reply(evs, 778).is_some(),
        )
        .is_some(),
        "the sentinel request must get its busy reply"
    );
    let replies: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, ClientEvent::NetEvent { name, .. } if name == EVENT_RPC_RESPONSE))
        .collect();
    assert_eq!(
        replies.len(),
        1,
        "only the sentinel may be answered; malformed or non-server-targeted __am:rpc:req must not elicit __am:rpc:res: {replies:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}
