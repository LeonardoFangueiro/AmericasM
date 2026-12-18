//! `SetNetEventRateLimit` with real client transports, the real server and the real Lua and JS
//! runtimes (encrypted UDP on loopback).
//!
//! The limiter counts events per window of the `now` the server is stepped with. The fixture
//! steps it with a clock of its own that stands still while events are sent and only moves when
//! a test calls [`Fixture::advance`] (or while a client connects), so a window never splits or
//! expires because the machine was slow.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use americasm_proto::{ClientTransport, ConnectionStatus, PlayerId};
use americasm_scripting::{NetEventVerdict, ScriptValue};
use americasm_server::{Server, ServerConfig};

const WINDOW: Duration = Duration::from_millis(3_000);

/// Handles the events and counts calls by player; sets no limit itself.
const SHOP_LUA: &str = r#"
local calls, reports = {}, {}
local function count(t, key) t[key] = (t[key] or 0) + 1 end

for _, name in ipairs({ "shop:buy", "shop:sell", "js:save", "shop:free" }) do
    RegisterNetEvent(name, function() count(calls, name .. tostring(source)) end)
end
RegisterNetEvent("shop:local", function()
    for _ = 1, 10 do TriggerEvent("shop:buy") end
end)
AddEventHandler("onNetEventRateLimited", function(player, event)
    count(reports, event .. tostring(player))
end)
exports("calls", function(name, player) return calls[name .. tostring(player)] or 0 end)
exports("reports", function(name, player) return reports[name .. tostring(player)] or 0 end)
"#;

const GUARD_LUA: &str = r#"
SetNetEventRateLimit("shop:buy", 3, 3000)
SetNetEventRateLimit("shop:sell", 1, 3000.0)
for _, bad in ipairs({
    { nil, 1, 1000 }, { "", 1, 1000 }, { "__am:rpc:req", 1, 1000 }, { "x", 0, 1000 },
    { "x", 1.5, 1000 }, { "x", "3", 1000 }, { "x", 3 }, { "x", 3, -1 },
}) do
    local ok, err = pcall(SetNetEventRateLimit, bad[1], bad[2], bad[3])
    assert(not ok and tostring(err):find("SetNetEventRateLimit: ", 1, true), tostring(err))
end
"#;

const GUARD_JS: &str = r#"
let reports = 0;
SetNetEventRateLimit("js:save", 2, 3000);
AddEventHandler("onNetEventRateLimited", (player, event) => { reports += 1; });
exports.register("reports", () => reports);
exports.register("bad", () => { SetNetEventRateLimit("js:save", 0, 3000); });
"#;

fn write_resource(root: &Path, name: &str, runtime: &str, file: &str, source: &str) {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("resource.toml"),
        format!(
            "[resource]\nname = \"{name}\"\nversion = \"0.1.0\"\nauthor = \"test\"\n\
             runtime = \"{runtime}\"\n\n[scripts]\nserver = [\"{file}\"]\n"
        ),
    )
    .unwrap();
    std::fs::write(dir.join(file), source).unwrap();
}

struct Fixture {
    root: PathBuf,
    server: Server,
    clients: Vec<ClientTransport>,
    /// The `now` every server step uses.
    now: Instant,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("am_event_limit_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        write_resource(&root, "shop", "lua", "main.lua", SHOP_LUA);
        write_resource(&root, "guard", "lua", "main.lua", GUARD_LUA);
        write_resource(&root, "guardjs", "js", "main.js", GUARD_JS);
        let server = Server::bind(ServerConfig {
            bind: "127.0.0.1:0".to_owned(),
            tick_rate_hz: 50,
            resources_dir: root.clone(),
            ensured_resources: ["shop", "guard", "guardjs"].map(str::to_owned).to_vec(),
            // Keep the Lua watchdog out of an unoptimized build.
            lua_sandbox: americasm_script_lua::sandbox::LuaSandboxConfig {
                hard_budget_us: 20_000,
                warn_budget_us: 20_000,
                ..ServerConfig::default().lua_sandbox
            },
            ..ServerConfig::default()
        })
        .expect("bind server");
        let running = server.resource_manager().catalog().running();
        assert_eq!(running.len(), 3, "all resources start");
        Self {
            root,
            server,
            clients: Vec::new(),
            now: Instant::now(),
        }
    }

    /// Moves the server clock forward without waiting.
    fn advance(&mut self, by: Duration) {
        self.now += by;
    }

    fn connect(&mut self, name: &str) -> (usize, PlayerId) {
        let mut t = ClientTransport::new();
        t.connect(&self.server.local_addr().to_string(), name, 0)
            .unwrap();
        self.clients.push(t);
        let i = self.clients.len() - 1;
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline && self.clients[i].status() != ConnectionStatus::Connected {
            self.step();
            // Connecting is the one thing here that wants server time to pass.
            self.advance(Duration::from_millis(2));
        }
        assert_eq!(self.clients[i].status(), ConnectionStatus::Connected);
        (i, self.clients[i].local_player_id().unwrap())
    }

    /// One server step at the fixture clock, then every client polls.
    fn step(&mut self) {
        self.server.step(self.now);
        for c in &mut self.clients {
            let _ = c.poll();
        }
        std::thread::sleep(Duration::from_millis(1));
    }

    /// Sends `name` `n` times at once, then one `shop:free`, and waits until that arrives.
    fn send(&mut self, client: usize, name: &str, n: usize) {
        let player = self.clients[client].local_player_id().unwrap();
        let before = self.ask("shop", "calls", "shop:free", player);
        for name in std::iter::repeat_n(name, n).chain(["shop:free"]) {
            self.clients[client].send_net_event(name, &[]).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.ask("shop", "calls", "shop:free", player) == before {
            assert!(Instant::now() < deadline, "events arrive");
            self.step();
        }
    }

    fn ask(&mut self, resource: &str, export: &str, event: &str, player: PlayerId) -> i64 {
        let args = vec![
            ScriptValue::Str(event.to_owned()),
            ScriptValue::Int(i64::from(player.raw())),
        ];
        match self
            .server
            .resource_manager_mut()
            .call_export(resource, export, args)
        {
            Ok(ScriptValue::Int(n)) => n,
            other => panic!("{resource}:{export} -> {other:?}"),
        }
    }

    fn calls(&mut self, event: &str, player: PlayerId) -> i64 {
        self.ask("shop", "calls", event, player)
    }

    fn reports(&mut self, event: &str, player: PlayerId) -> i64 {
        self.ask("shop", "reports", event, player)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_limited_event_reaches_handlers_exactly_count_times_per_window() {
    let mut f = Fixture::new("window");
    let (a, a_id) = f.connect("Over");
    let (b, b_id) = f.connect("Under");

    f.send(a, "shop:buy", 8);
    f.send(b, "shop:buy", 2);
    assert_eq!(f.calls("shop:buy", a_id), 3, "the first three of eight");
    assert_eq!(f.reports("shop:buy", a_id), 1, "scripts hear of it once");
    assert_eq!(f.calls("shop:buy", b_id), 2, "the other player is unaffected");
    assert_eq!(f.reports("shop:buy", b_id), 0);

    // Events the server raises itself are neither counted nor dropped.
    f.send(a, "shop:local", 1);
    assert_eq!(f.calls("shop:buy", PlayerId(0)), 10);

    f.advance(WINDOW + Duration::from_millis(50));
    f.send(a, "shop:buy", 1);
    assert_eq!(f.calls("shop:buy", a_id), 4, "works again after the window");
    for c in &f.clients {
        assert_eq!(c.status(), ConnectionStatus::Connected, "nobody is kicked");
    }
}

#[test]
fn a_js_resource_sets_limits_and_hears_about_drops() {
    let mut f = Fixture::new("js");
    let (a, a_id) = f.connect("Js");
    f.send(a, "js:save", 5);
    assert_eq!(f.calls("js:save", a_id), 2);
    assert_eq!(f.reports("js:save", a_id), 1);
    assert_eq!(f.ask("guardjs", "reports", "", a_id), 1);

    let err = f
        .server
        .resource_manager_mut()
        .call_export("guardjs", "bad", Vec::new())
        .unwrap_err()
        .to_string();
    assert!(err.contains("count must be 1 to 1000, got 0"), "{err}");
}

#[test]
fn limits_end_with_their_resource_and_counts_with_the_player() {
    let mut f = Fixture::new("stop");
    let (a, a_id) = f.connect("Stop");
    f.send(a, "shop:buy", 5);
    f.send(a, "shop:sell", 2);
    assert_eq!(f.calls("shop:buy", a_id), 3);
    assert_eq!(f.calls("shop:sell", a_id), 1);

    // The restarted script limits only `shop:buy`, and starts counting anew.
    std::fs::write(
        f.root.join("guard/main.lua"),
        "SetNetEventRateLimit(\"shop:buy\", 1, 3000)\n",
    )
    .unwrap();
    f.server.restart_resource("guard").unwrap();
    f.send(a, "shop:buy", 3);
    f.send(a, "shop:sell", 3);
    assert_eq!(f.calls("shop:buy", a_id), 4);
    assert_eq!(f.calls("shop:sell", a_id), 4);

    let limited = |f: &Fixture| {
        f.server
            .resource_manager()
            .check_net_event_limit(a_id, "shop:buy", f.now)
            != NetEventVerdict::Allow
    };
    assert!(limited(&f));
    f.clients[a].disconnect("bye");
    let deadline = Instant::now() + Duration::from_secs(30);
    while f.server.client_count() > 0 {
        assert!(
            Instant::now() < deadline,
            "the server notices the player left"
        );
        f.step();
    }
    assert!(!limited(&f), "a player who left is forgotten");
    assert!(limited(&f));

    f.server.stop_resource("guard").unwrap();
    assert!(!limited(&f) && !limited(&f), "no limit after the stop");
}
