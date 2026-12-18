//! Built-in events the engine raises, with their arguments, for typed `AddEventHandler`
//! in the LuaLS stubs and the TypeScript declarations.
//!
//! The `events_are_raised_by_the_engine` test checks that every name here still appears in
//! the server or client source, so a renamed event fails the build instead of going stale.

/// Which side raises an event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EventSide {
    Server,
    Client,
    Shared,
}

impl EventSide {
    pub fn tag(self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::Client => "client",
            Self::Shared => "shared",
        }
    }
}

/// One built-in event: its handler's parameters as `(name, Lua type)`.
#[derive(Clone, Copy, Debug)]
pub struct BuiltinEvent {
    pub name: &'static str,
    pub side: EventSide,
    /// `CancelEvent()` in a handler stops the action.
    pub cancellable: bool,
    pub params: &'static [(&'static str, &'static str)],
    pub description: &'static str,
}

const fn ev(
    name: &'static str,
    side: EventSide,
    cancellable: bool,
    params: &'static [(&'static str, &'static str)],
    description: &'static str,
) -> BuiltinEvent {
    BuiltinEvent {
        name,
        side,
        cancellable,
        params,
        description,
    }
}

use EventSide::{Client, Server, Shared};

/// Every event the engine raises for scripts.
pub const BUILTIN_EVENTS: &[BuiltinEvent] = &[
    ev("onResourceStart", Shared, false, &[("resourceName", "string")], "A resource started (this one included)."),
    ev("onResourceStop", Shared, false, &[("resourceName", "string")], "A resource is stopping. Clean up here."),
    ev("onClientResourceStart", Client, false, &[("resourceName", "string")], "A resource started on this client."),
    ev("americasm:playerReady", Client, false, &[("x", "number"), ("y", "number"), ("z", "number"), ("heading", "number")], "The local player is in the world, on the server's spawn, as their saved character with no swap left. Once per connection."),
    ev("onClientResourceStop", Client, false, &[("resourceName", "string")], "A resource stopped on this client."),
    ev("playerConnecting", Server, true, &[("name", "string"), ("setKickReason", "fun(reason: string)"), ("deferrals", "table")], "A player is connecting. Use deferrals (defer, update, done) to hold or refuse them; `source` is their id."),
    ev("playerJoining", Server, false, &[("source", "integer"), ("name", "string")], "A player has fully joined."),
    ev("americasm:playerReady", Server, false, &[("source", "integer")], "The player is in the world, on the server's spawn, as their saved character with no swap left. Once per connection; release a SetPlayerSpawnHold here."),
    ev("playerDropped", Server, false, &[("source", "integer"), ("reason", "string")], "A player left or was kicked."),
    ev("onNetEventRateLimited", Server, false, &[("player", "integer"), ("eventName", "string")], "A player went over a SetNetEventRateLimit limit; the extra events were dropped. Raised at most once per window (and once a second) for each player and event."),
    ev("playerDied", Server, false, &[("victimId", "integer"), ("killerId", "integer"), ("weaponHash", "integer"), ("x", "number"), ("y", "number"), ("z", "number")], "The server confirmed a player death."),
    ev("OnWeaponDamage", Server, true, &[("attacker", "integer"), ("victim", "integer"), ("weaponHash", "integer"), ("damage", "number"), ("hitBone", "integer")], "A player hit another player. Cancel to block the damage."),
    ev("weaponDamageEvent", Server, true, &[("sender", "integer"), ("data", "table")], "`OnWeaponDamage` with its details in a table."),
    ev("OnEntityCreating", Server, true, &[("source", "integer"), ("entityType", "string"), ("modelHash", "integer"), ("x", "number"), ("y", "number"), ("z", "number")], "A client wants to create an entity. Cancel to refuse it."),
    ev("explosionEvent", Server, true, &[("sender", "integer"), ("data", "table")], "A client caused an explosion. Cancel to stop it."),
    ev("OnSuspiciousAction", Server, false, &[("source", "integer"), ("category", "string"), ("details", "string"), ("strikes", "integer")], "Anti-cheat flagged a player."),
    ev("OnWeaponDrop", Server, true, &[("source", "integer"), ("data", "table")], "A player is about to drop a weapon. Cancel to keep it in their hands."),
    ev("weaponDropped", Server, false, &[("source", "integer"), ("data", "table")], "A weapon was dropped on the ground."),
    ev("OnWeaponPickup", Server, true, &[("source", "integer"), ("data", "table")], "A player is about to pick up a weapon. Cancel to refuse it."),
    ev("weaponPickedUp", Server, false, &[("source", "integer"), ("data", "table")], "A weapon was picked up."),
    ev("americasm:shotFired", Server, false, &[("source", "integer"), ("data", "table")], "A player fired. `data` is { source, weaponHash, x, y, z, hit, victimId, count }, coalesced to about 10 per second per player."),
    ev("onResourceConfigChanged", Server, false, &[("resourceName", "string"), ("values", "table<string, any>")], "A resource's settings were changed in the panel."),
    ev("pedDamaged", Server, false, &[("netId", "integer"), ("attacker", "integer"), ("weaponHash", "integer"), ("damage", "number"), ("remaining", "number"), ("lethal", "boolean")], "A player hit a server ped of this resource (needs the ped_damage capability)."),
    ev("pedDied", Server, false, &[("netId", "integer"), ("killer", "integer"), ("weaponHash", "integer")], "A server ped of this resource died."),
    ev("onWebSocketOpen", Server, false, &[("id", "integer")], "A WebSocket opened by this resource connected."),
    ev("onWebSocketMessage", Server, false, &[("id", "integer"), ("data", "string"), ("isBinary", "boolean")], "A message arrived on one of this resource's WebSockets."),
    ev("onWebSocketError", Server, false, &[("id", "integer"), ("message", "string")], "A WebSocket of this resource failed."),
    ev("onWebSocketClose", Server, false, &[("id", "integer"), ("code", "integer"), ("reason", "string")], "A WebSocket of this resource closed (1006 when the link dropped)."),
    ev("americasm:settingChanged", Client, false, &[("tab", "string"), ("row", "string"), ("value", "any")], "The player changed a row in one of this resource's settings tabs."),
];

fn note(e: &BuiltinEvent) -> String {
    let cancel = if e.cancellable { " Cancellable." } else { "" };
    format!("[{}] {}{}", e.side.tag(), e.description, cancel)
}

/// LuaLS lines placed right above `function AddEventHandler(...)`: one overload per event.
pub fn render_lua_overloads() -> String {
    let mut out = String::new();
    for e in BUILTIN_EVENTS {
        let params: Vec<String> = e
            .params
            .iter()
            .map(|(n, t)| format!("{n}: {t}"))
            .collect();
        out.push_str(&format!(
            "---@overload fun(eventName: \"{}\", handler: fun({}))\n",
            e.name,
            params.join(", ")
        ));
    }
    out
}

/// LuaLS alias listing every built-in event with its description.
pub fn render_lua_alias() -> String {
    let mut out = String::from("--- Events the engine raises. See AddEventHandler.\n---@alias AmericasmBuiltinEvent\n");
    for e in BUILTIN_EVENTS {
        out.push_str(&format!("---| \"{}\" # {}\n", e.name, note(e)));
    }
    out.push('\n');
    out
}

/// TypeScript event map interfaces plus typed `AddEventHandler` / `on` overloads.
pub fn render_ts() -> String {
    let mut out = String::from(
        "/** Events the engine raises, by name, with their handler signatures. */\n\
         interface AmericasmBuiltinEvents {\n",
    );
    for e in BUILTIN_EVENTS {
        let params: Vec<String> = e
            .params
            .iter()
            .map(|(n, t)| format!("{n}: {}", lua_to_ts(t)))
            .collect();
        let key = if e.name.contains(':') {
            format!("\"{}\"", e.name)
        } else {
            e.name.to_owned()
        };
        out.push_str(&format!(
            "  /** {} */\n  {key}: ({}) => void;\n",
            note(e),
            params.join(", ")
        ));
    }
    out.push_str(
        "}\n\n\
         /** Listens for a built-in event with typed arguments. */\n\
         declare function AddEventHandler<K extends keyof AmericasmBuiltinEvents>(eventName: K, handler: AmericasmBuiltinEvents[K]): void;\n\n",
    );
    out
}

fn lua_to_ts(t: &str) -> &'static str {
    match t {
        "string" => "string",
        "integer" | "number" => "number",
        "boolean" => "boolean",
        "fun(reason: string)" => "(reason: string) => void",
        "table<string, any>" => "Record<string, any>",
        "any" => "any",
        _ => "Record<string, any>",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn read_tree(dir: &Path, out: &mut String) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                read_tree(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push_str(&std::fs::read_to_string(&path).unwrap_or_default());
            }
        }
    }

    #[test]
    fn events_are_raised_by_the_engine() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut src = String::new();
        for dir in [
            "apps/americasm-server/src",
            "crates/americasm-client-asi/src",
            "crates/americasm-scripting/src",
            "crates/americasm-script-lua/src",
            // Event names shared by client and server live there (`spawn_control`).
            "crates/americasm-proto/src",
        ] {
            read_tree(&root.join(dir), &mut src);
        }
        for e in BUILTIN_EVENTS {
            assert!(
                src.contains(&format!("\"{}\"", e.name)),
                "event {} is no longer raised anywhere; update events.rs",
                e.name
            );
        }
    }
}
