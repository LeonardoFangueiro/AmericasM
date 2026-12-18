//! Private State Bag keys (`SetPlayerStatePrivate`) end to end over real UDP: the owner gets the
//! value, no other client ever does.

use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{
    BagTarget, BagValue, ClientTransport, Lmp3Capabilities, PlayerState, StateBagDelta,
};
use americasm_server::{EVENT_LMP3_HELLO, Server, ServerConfig, encode_lmp3_caps_payload};

mod common;

const LUA: &str = r#"
local steps = {
    -- Private before its first write: the same tick is enough.
    first = function(src, bag)
        SetStateBag(bag, "job:salary", 1200, true)
        SetPlayerStatePrivate(src, "job:salary")
    end,
    update = function(_, bag) SetStateBag(bag, "job:salary", 1300, true) end,
    show = function(_, bag) SetStateBag(bag, "job:title", "medic", true) end,
    hide = function(src) SetPlayerStatePrivate(src, "job:title", true) end,
    hidden_update = function(_, bag) SetStateBag(bag, "job:title", "agent", true) end,
    publish = function(src) SetPlayerStatePrivate(src, "job:title", false) end,
    -- Public again and server-only in one tick: the last private value must not slip out.
    retire = function(src, bag)
        SetStateBag(bag, "job:salary", 1400, false)
        SetPlayerStatePrivate(src, "job:salary", false)
    end,
    own = function(src) SetPlayerStatePrivate(src, "player:custom:note") end,
    bad = function(src)
        GlobalState.bad_id = not pcall(SetPlayerStatePrivate, 0, "k")
        GlobalState.bad_key = not pcall(SetPlayerStatePrivate, src, "")
    end,
}
RegisterNetEvent("t:step")
AddEventHandler("t:step", function(name)
    local bag = "player:" .. source
    steps[name](source, bag)
    GlobalState.read = GetStateBag(bag, "job:salary")
    GlobalState.done = name
end)
AddStateBagChangeHandler("job:salary", "player:", function(_, _, value)
    GlobalState.handler = value
end)
"#;

struct Peer {
    client: ClientTransport,
    seen: Vec<StateBagDelta>,
}

impl Peer {
    fn values(&self, key: &str) -> Vec<BagValue> {
        self.seen
            .iter()
            .filter(|d| d.key == key)
            .map(|d| d.value.clone())
            .collect()
    }
}

struct World {
    server: Server,
    peers: Vec<Peer>,
    scoped: bool,
}

impl World {
    fn new(tag: &str, scoped: bool) -> Self {
        let root = std::env::temp_dir().join(format!(
            "americasm_private_state_{tag}_{}",
            std::process::id()
        ));
        let dir = root.join("resources").join("jobs");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("resource.toml"),
            "[resource]\napi_version = 2\nname = \"jobs\"\nversion = \"1.0.0\"\n\
             [scripts]\nserver = [\"server.lua\"]\n",
        )
        .unwrap();
        std::fs::write(dir.join("server.lua"), LUA).unwrap();
        let mut cfg = ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            allow_loopback_admin: false,
            tick_rate_hz: 50,
            enable_anticheat: false,
            resources_dir: root.join("resources"),
            ensured_resources: vec!["jobs".to_owned()],
            lua_sandbox: common::roomy_lua(),
            ..ServerConfig::default()
        };
        cfg.sanitize();
        let server = Server::bind(cfg).expect("bind server");
        let _ = std::fs::remove_dir_all(&root);
        Self {
            server,
            peers: Vec::new(),
            scoped,
        }
    }

    fn poll(&mut self) {
        self.server.step(Instant::now());
        for p in &mut self.peers {
            let _ = p.client.poll();
            p.seen.extend(p.client.drain_state_bag_deltas());
        }
        thread::sleep(Duration::from_millis(3));
    }

    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(self) {
            assert!(Instant::now() < deadline, "timed out: {what}");
            self.poll();
        }
    }

    /// Long enough for a join, its deferred bags and any stray update to arrive.
    fn settle(&mut self) {
        let end = Instant::now() + Duration::from_millis(700);
        while Instant::now() < end {
            self.poll();
        }
    }

    fn join(&mut self, name: &str) -> usize {
        let mut client = ClientTransport::new();
        client.set_bag_notifications(true);
        let i = self.peers.len();
        client
            .connect(&self.server.local_addr().to_string(), name, 0x40 + i as u64)
            .unwrap();
        self.peers.push(Peer {
            client,
            seen: Vec::new(),
        });
        self.until("join", |w| w.peers[i].client.local_player_id().is_some());
        let client = &mut self.peers[i].client;
        if self.scoped {
            let caps = encode_lmp3_caps_payload(Lmp3Capabilities::CLIENT_IMPLEMENTED);
            client.send_net_event(EVENT_LMP3_HELLO, &caps).unwrap();
        }
        client
            .send_local_state(&PlayerState {
                pos: [10.0 + i as f32, 20.0, 30.0],
                seq: 1,
                ..PlayerState::default()
            })
            .unwrap();
        self.settle();
        i
    }

    /// Runs one script step for the first player and lets its results arrive.
    fn step(&mut self, name: &str) {
        let args = americasm_scripting::encode_script_args(&[americasm_scripting::ScriptValue::Str(
            name.to_owned(),
        )])
        .unwrap();
        self.peers[0].client.send_net_event("t:step", &args).unwrap();
        self.until(name, |w| {
            w.global("done") == Some(BagValue::Str(name.to_owned()))
        });
        self.settle();
    }

    fn global(&self, key: &str) -> Option<BagValue> {
        self.server.state_bags().get(BagTarget::Global, key).cloned()
    }

    fn held(&self, i: usize, key: &str) -> Option<BagValue> {
        let alice = self.peers[0].client.local_player_id().unwrap();
        self.peers[i]
            .client
            .get_state_bag(BagTarget::Player(alice), key)
            .cloned()
    }
}

fn private_keys_reach_only_their_owner(tag: &str, scoped: bool) {
    let text = |s: &str| BagValue::Str(s.to_owned());
    let mut w = World::new(tag, scoped);
    w.join("Alice");
    w.join("Bob");

    w.step("first");
    assert_eq!(w.held(0, "job:salary"), Some(BagValue::Int(1200)));
    assert_eq!(w.global("read"), Some(BagValue::Int(1200)), "server scripts read it");
    w.step("update");
    assert_eq!(w.held(0, "job:salary"), Some(BagValue::Int(1300)));
    assert_eq!(w.global("handler"), Some(BagValue::Int(1300)), "handlers still fire");
    w.step("show");
    assert_eq!(w.held(1, "job:title"), Some(text("medic")), "a public key still reaches Bob");

    // Public to private: Bob loses it and sees no later value. Alice never loses it.
    w.step("hide");
    assert_eq!(w.held(0, "job:title"), Some(text("medic")));
    assert_eq!(w.held(1, "job:title"), None);
    w.step("hidden_update");
    assert_eq!(w.held(0, "job:title"), Some(text("agent")));

    // Someone who joins later gets neither key.
    w.join("Carol");
    assert!(w.peers[2].values("job:title").is_empty());
    assert_eq!(w.peers[1].values("job:title"), [text("medic"), BagValue::Null]);
    assert!(!w.peers[0].values("job:title").contains(&BagValue::Null));

    // Private to public: everyone gets the current value.
    w.step("publish");
    for i in 0..3 {
        assert_eq!(w.held(i, "job:title"), Some(text("agent")), "client {i}");
    }

    w.step("retire");
    assert_eq!(w.global("read"), Some(BagValue::Int(1400)));
    for i in [1, 2] {
        assert!(w.peers[i].values("job:salary").is_empty(), "client {i} saw the salary");
    }
    w.step("bad");
    assert_eq!(w.global("bad_id"), Some(BagValue::Bool(true)));
    assert_eq!(w.global("bad_key"), Some(BagValue::Bool(true)));
}

#[test]
fn private_keys_reach_only_their_owner_unscoped() {
    private_keys_reach_only_their_owner("all", false);
}

#[test]
fn private_keys_reach_only_their_owner_scoped() {
    private_keys_reach_only_their_owner("scoped", true);
}

#[test]
fn clients_cannot_change_who_sees_a_key() {
    let mut w = World::new("writes", false);
    w.join("Alice");
    w.join("Bob");
    let alice = BagTarget::Player(w.peers[0].client.local_player_id().unwrap());
    w.step("first");
    let write = |w: &mut World, n: i64, replicated: bool| {
        w.peers[0]
            .client
            .set_state_bag(alice, "player:custom:note", BagValue::Int(n), replicated)
            .unwrap();
        w.until("own write", |w| {
            w.server.state_bags().get(alice, "player:custom:note") == Some(&BagValue::Int(n))
        });
        w.settle();
    };
    // A key Alice wrote in public turns private: Bob loses it, and she can still write it.
    write(&mut w, 1, true);
    assert_eq!(w.peers[1].values("player:custom:note"), [BagValue::Int(1)]);
    w.step("own");
    assert_eq!(w.held(0, "player:custom:note"), Some(BagValue::Int(1)));

    // Whatever flag she sends, it stays private.
    for (n, replicated) in [(2, true), (3, false)] {
        write(&mut w, n, replicated);
    }
    // Neither she nor Bob may write a key that is not client-writable, private or not.
    for i in [0, 1] {
        let _ = w.peers[i]
            .client
            .set_state_bag(alice, "job:salary", BagValue::Int(9), true);
        w.settle();
    }
    assert_eq!(
        w.server.state_bags().get(alice, "job:salary"),
        Some(&BagValue::Int(1200))
    );
    assert_eq!(
        w.peers[1].values("player:custom:note"),
        [BagValue::Int(1), BagValue::Null]
    );
    assert!(w.peers[1].values("job:salary").is_empty());
}
