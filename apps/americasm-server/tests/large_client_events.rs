//! One `TriggerClientEvent` larger than a network event (900 bytes) reaches the client whole:
//! the server sends it in `__am:frag` pieces and the client puts them back together.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use americasm_proto::{ClientEvent, ClientTransport, ConnectionStatus};
use americasm_scripting::event_fragments::{EVENT_FRAGMENT, Reassembler};
use americasm_scripting::{ScriptValue, decode_script_args};
use americasm_server::{Server, ServerConfig};

/// On `big:ask(size)` the server answers with one `big:one` event carrying `size` bytes.
const SERVER_LUA: &str = r#"
RegisterNetEvent("big:ask", function(size)
    local s = {}
    for i = 1, size do
        s[i] = string.char(65 + i % 26)
    end
    TriggerClientEvent("big:one", source, size, table.concat(s), { nested = { ok = true } })
end)
"#;

fn temp_resources() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "am_large_client_events_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let dir = root.join("bigone");
    std::fs::create_dir_all(dir.join("server")).unwrap();
    std::fs::write(
        dir.join("resource.toml"),
        "[resource]\nname = \"bigone\"\nversion = \"0.1.0\"\nauthor = \"test\"\n\
         dependencies = []\n\n[scripts]\nserver = [\"server/main.lua\"]\n",
    )
    .unwrap();
    std::fs::write(dir.join("server/main.lua"), SERVER_LUA).unwrap();
    root
}

fn bind_server(root: &Path) -> Server {
    Server::bind(ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        tick_rate_hz: 50,
        resources_dir: root.to_path_buf(),
        ensured_resources: vec!["bigone".to_owned()],
        lua_sandbox: americasm_script_lua::sandbox::LuaSandboxConfig {
            hard_budget_us: 20_000,
            warn_budget_us: 20_000,
            ..ServerConfig::default().lua_sandbox
        },
        ..ServerConfig::default()
    })
    .expect("bind server")
}

#[test]
fn a_client_event_over_one_network_event_arrives_whole() {
    let root = temp_resources();
    let mut server = bind_server(&root);
    let addr = server.local_addr().to_string();
    let mut client = ClientTransport::new();
    client.connect(&addr, "big", 0).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && client.status() != ConnectionStatus::Connected {
        server.step(Instant::now());
        let _ = client.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(client.status(), ConnectionStatus::Connected);

    for size in [5_000_i64, 40_000] {
        let ask = americasm_scripting::encode_script_args(&[ScriptValue::Int(size)]).unwrap();
        client.send_net_event("big:ask", &ask).unwrap();
        let mut pieces = 0usize;
        let mut whole = None;
        let mut r = Reassembler::default();
        let deadline = Instant::now() + Duration::from_secs(20);
        while whole.is_none() && Instant::now() < deadline {
            server.step(Instant::now());
            for ev in client.poll().events {
                let ClientEvent::NetEvent { name, payload, .. } = ev else {
                    continue;
                };
                assert_ne!(name, "big:one", "the oversized event is not sent as one");
                if name == EVENT_FRAGMENT {
                    pieces += 1;
                    if let Some(done) = r.push(&payload, Instant::now()) {
                        whole = Some(done);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let (name, payload) = whole.unwrap_or_else(|| panic!("{size} bytes: event arrives"));
        assert_eq!(name, "big:one");
        assert!(pieces > 1, "{size} bytes travel in pieces");
        let args = decode_script_args(&payload).expect("arguments decode");
        assert_eq!(args[0], ScriptValue::Int(size));
        let ScriptValue::Str(body) = &args[1] else {
            panic!("body {:?}", args[1]);
        };
        assert_eq!(body.len(), usize::try_from(size).unwrap());
        assert!(body.starts_with("BCD"));
        assert!(matches!(&args[2], ScriptValue::Map(_)));
    }
    let _ = std::fs::remove_dir_all(&root);
}
