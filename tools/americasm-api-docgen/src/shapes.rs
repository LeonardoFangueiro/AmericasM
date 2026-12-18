//! Structured shapes for `americasm-api.json`: named table types (the fields of tables that
//! functions return or take and that events pass), names for return values, overloads of
//! functions with more than one call form, and a parser for the `returns` strings.
//!
//! Field lists here are taken from the code that builds or reads each table (see the comments);
//! the `shapes_match_the_api` test fails when a referenced function, parameter or event is
//! renamed, so a stale entry breaks the build instead of going wrong quietly.

/// One field of a table type.
#[derive(Clone, Copy, Debug)]
pub struct Field {
    pub name: &'static str,
    pub ty: &'static str,
    pub optional: bool,
    pub description: &'static str,
}

/// A named table type.
#[derive(Clone, Copy, Debug)]
pub struct TypeDef {
    pub name: &'static str,
    pub description: &'static str,
    /// `table[]` of this type rather than one table.
    pub fields: &'static [Field],
}

const fn f(name: &'static str, ty: &'static str, description: &'static str) -> Field {
    Field {
        name,
        ty,
        optional: false,
        description,
    }
}

const fn o(name: &'static str, ty: &'static str, description: &'static str) -> Field {
    Field {
        name,
        ty,
        optional: true,
        description,
    }
}

/// Where a type is used.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Slot<'a> {
    /// The n-th return value (from 0) of a function.
    Return(&'a str, usize),
    /// A parameter of a function, by its documented name.
    Param(&'a str, &'a str),
    /// A parameter of a built-in event, by name.
    EventParam(&'a str, &'a str),
}

/// Named table types.
pub const TYPES: &[TypeDef] = &[
    // apps/americasm-server/src/server.rs: the explosionEvent hook map.
    TypeDef {
        name: "ExplosionEventData",
        description: "The `data` of `explosionEvent(sender, data)` (FiveM layout).",
        fields: &[
            f("posX", "number", "World X of the explosion."),
            f("posY", "number", "World Y of the explosion."),
            f("posZ", "number", "World Z of the explosion."),
            f("explosionType", "integer", "The game's explosion type."),
            f(
                "damageScale",
                "number",
                "Always 0.0 (damage is handled by the server).",
            ),
            f("cameraShake", "number", "Always 1.0."),
            f("isAudible", "boolean", "Always true."),
            f("isInvisible", "boolean", "Always false."),
        ],
    },
    // apps/americasm-server/src/server.rs: fivem_weapon_damage_data.
    TypeDef {
        name: "WeaponDamageEventData",
        description: "The `data` of `weaponDamageEvent(sender, data)` (FiveM layout). The hit is on a player.",
        fields: &[
            f(
                "hitGlobalId",
                "integer",
                "Server id of the player who was hit.",
            ),
            f("hitGlobalIds", "integer[]", "The same id as a list."),
            f("weaponType", "integer", "Weapon hash."),
            f("weaponDamage", "number", "Damage the server applies."),
            f("hitComponent", "integer", "The bone that was hit."),
            f("damageType", "integer", "Always 3 (bullet)."),
            f(
                "willKill",
                "boolean",
                "Always false; use playerDied for deaths.",
            ),
        ],
    },
    // apps/americasm-server/src/server.rs: build_weapon_drop_script_map.
    TypeDef {
        name: "WeaponDropData",
        description: "The `data` of `OnWeaponDrop`, `weaponDropped`, `OnWeaponPickup` and `weaponPickedUp`.",
        fields: &[
            o(
                "dropId",
                "integer",
                "Id of the weapon on the ground (not set in OnWeaponDrop, before it exists).",
            ),
            f("weaponHash", "integer", "Weapon hash."),
            f("ammo", "integer", "Ammunition in the weapon."),
            f("attachments", "integer[]", "Attachment hashes."),
            f("x", "number", "World X."),
            f("y", "number", "World Y."),
            f("z", "number", "World Z."),
            f(
                "ownerId",
                "integer",
                "Server id of the player who dropped it.",
            ),
            o("reason", "string", "Why it was dropped (drop events only)."),
            o(
                "expiresAtMs",
                "integer",
                "When it disappears, in server milliseconds (not set in OnWeaponDrop).",
            ),
        ],
    },
    TypeDef {
        name: "ShotFiredData",
        description: "The `data` of `americasm:shotFired(source, data)`, coalesced to about 10 per second per player.",
        fields: &[
            f("source", "integer", "Server id of the shooter."),
            f("weaponHash", "integer", "Weapon hash."),
            f("x", "number", "World X of the shot."),
            f("y", "number", "World Y of the shot."),
            f("z", "number", "World Z of the shot."),
            f("hit", "boolean", "True when the shot hit a player."),
            o(
                "victimId",
                "integer",
                "Server id of the player hit; nil on a miss.",
            ),
            f("count", "integer", "Shots folded into this event."),
        ],
    },
    // crates/americasm-script-lua/src/lib.rs: the deferrals table of playerConnecting.
    TypeDef {
        name: "Deferrals",
        description: "The `deferrals` of `playerConnecting`. Call `defer()` first to hold the player, `update(text)` to show progress and `done()` (or `done(reason)` to refuse).",
        fields: &[
            f(
                "defer",
                "fun()",
                "Holds the connection until done is called.",
            ),
            f(
                "update",
                "fun(message: string)",
                "Shows a message on the player's loading screen.",
            ),
            f(
                "done",
                "fun(reason?: string)",
                "Lets the player in, or refuses them with a reason.",
            ),
        ],
    },
    // crates/americasm-script-lua/src/lib.rs: GetVehicleState.
    TypeDef {
        name: "VehicleState",
        description: "A car's tracked state (GetVehicleState).",
        fields: &[
            f("model", "integer", "Model hash."),
            f("x", "number", "World X."),
            f("y", "number", "World Y."),
            f("z", "number", "World Z."),
            f("heading", "number", "Heading."),
            f("speed", "number", "Speed."),
            f(
                "occupants",
                "table<integer, integer>",
                "Seat (0 is the driver) to player id.",
            ),
            o(
                "lights",
                "integer",
                "0 off or game-controlled, 1 low beam, 2 high beam. Nil for a car known only from a player's report.",
            ),
            o(
                "indicators",
                "{ left: boolean, right: boolean }",
                "Indicator state. Nil for a car known only from a player's report.",
            ),
            o(
                "engine_on",
                "boolean",
                "False after SetVehicleEngineOn(false). Nil for a car known only from a player's report.",
            ),
            o(
                "gear",
                "integer",
                "Current gear (0 reverse, 1 first). Client only, while the gearbox is awake.",
            ),
        ],
    },
    // crates/americasm-script-lua/src/lib.rs: GetShopZones / GetCurrentShopZone.
    TypeDef {
        name: "ShopZone",
        description: "A clothing or barber shop zone registered by the server.",
        fields: &[
            f("id", "string", "Zone id."),
            f("name", "string", "Display name."),
            f(
                "kind",
                "string",
                "Shop kind, for example clothing or barber.",
            ),
            f("x", "number", "World X of the centre."),
            f("y", "number", "World Y of the centre."),
            f("z", "number", "World Z of the centre."),
            f("radius", "number", "Radius in metres."),
        ],
    },
    TypeDef {
        name: "ScreenEffect",
        description: "A running full-screen effect (GetScreenEffects).",
        fields: &[
            f("hash", "integer", "Effect name hash."),
            f("group", "string", "The part of the game that plays it."),
            f("strength", "number", "0 to 1."),
            f("stopping", "boolean", "True while it fades out."),
        ],
    },
    TypeDef {
        name: "RadioState",
        description: "The game's own radio for this player (GetPlayerRadioState).",
        fields: &[
            f(
                "known",
                "boolean",
                "False when this game build's radio cannot be read.",
            ),
            f("inVehicle", "boolean", "True in a vehicle."),
            f("on", "boolean", "True while the radio plays."),
            f(
                "station",
                "integer",
                "The playing station's name hash (0 when off; a passenger reads 0).",
            ),
            f(
                "custom",
                "boolean",
                "True while it is the server's own station.",
            ),
        ],
    },
    // crates/americasm-script-lua/src/lib.rs: GetOwnedWeapons.
    TypeDef {
        name: "OwnedWeapon",
        description: "A weapon or handheld item the local player can draw (GetOwnedWeapons).",
        fields: &[
            f("hash", "integer", "Weapon hash."),
            f("group", "string", "pistol, rifle, ... or gadget."),
            f("label", "string", "Name of a gadget (empty for weapons)."),
            f("held", "boolean", "True for the one in the player's hands."),
        ],
    },
    // crates/americasm-script-lua/src/lib.rs: mysql_outcome_to_lua (writes).
    TypeDef {
        name: "MySqlWriteResult",
        description: "What MySqlExecute returns for a write. A SELECT returns a list of row tables instead.",
        fields: &[
            f("affectedRows", "integer", "Rows written."),
            f(
                "insertId",
                "integer",
                "Id of the inserted row (0 when nothing was inserted).",
            ),
            f("changedRows", "integer", "Rows changed (0 for an insert)."),
        ],
    },
    TypeDef {
        name: "Notice",
        description: "A notification for Notify and NotifyPlayer.",
        fields: &[
            o("title", "string", "Title line."),
            f(
                "description",
                "string",
                "Text (also accepted as `text` or `message`).",
            ),
            o(
                "type",
                "string",
                "info (or inform), success, warning or error.",
            ),
            o("duration", "integer", "How long it shows, in milliseconds."),
        ],
    },
    TypeDef {
        name: "AudioStreamOptions",
        description: "Options of PlayAudioStream.",
        fields: &[
            o("volume", "number", "0.0 to 1.0, default 1."),
            o("fadeIn", "number", "Fade-in in seconds."),
            o(
                "coords",
                "vector3",
                "Place the sound at this point in the world.",
            ),
            o(
                "entity",
                "integer",
                "Place the sound on a vehicle or player ped.",
            ),
            o("range", "number", "Range in metres for a placed sound."),
        ],
    },
    TypeDef {
        name: "ServerVehicleOptions",
        description: "Options of SpawnServerVehicle.",
        fields: &[
            o("plate", "string", "Number plate text."),
            o("color_primary", "integer", "Primary colour index."),
            o("color_secondary", "integer", "Secondary colour index."),
            o("body_health", "number", "Body health."),
            o("engine_health", "number", "Engine health."),
            o("locked", "boolean", "Doors locked."),
            o("owner_identity", "string", "Identity that owns the car."),
            o("routing_bucket", "integer", "Routing bucket."),
            o("persist", "boolean", "Keep the car across restarts."),
        ],
    },
    TypeDef {
        name: "WorldMarkerOptions",
        description: "Options of RegisterWorldMarker.",
        fields: &[
            f("x", "number", "World X."),
            f("y", "number", "World Y."),
            f("z", "number", "World Z."),
            o("kind", "integer|string", "Marker kind."),
            o("scale", "number", "Size."),
            o("color", "table", "Colour."),
            o("drawDist", "number", "Draw distance in metres."),
        ],
    },
    TypeDef {
        name: "WorldPropOptions",
        description: "Options of SpawnWorldProp.",
        fields: &[
            o("frozen", "boolean", "Keep the prop in place."),
            o("routing_bucket", "integer", "Routing bucket."),
            o("persist", "boolean", "Keep the prop across restarts."),
            o("meta_json", "string", "Data of your own, as JSON."),
        ],
    },
    TypeDef {
        name: "ServerPedOptions",
        description: "Options of SpawnServerPed. The health options need the ped_damage capability.",
        fields: &[
            o("routing_bucket", "integer", "Routing bucket."),
            o("frozen", "boolean", "Keep the ped in place."),
            o("invincible", "boolean", "Takes no damage."),
            o("scenario", "string", "Scenario the ped plays."),
            o("meta_json", "string", "Data of your own, as JSON."),
            o("max_health", "number", "Maximum health."),
            o("health", "number", "Starting health."),
            o("death_seconds", "number", "Seconds a dead ped stays."),
        ],
    },
    TypeDef {
        name: "PlayerSoundOptions",
        description: "Options of PlayPlayerSound.",
        fields: &[
            o("volume", "number", "0.0 to 1.0, default 1.0."),
            o("loop", "boolean", "Play in a loop."),
            o("fadeIn", "number", "Fade-in in seconds (up to 30)."),
        ],
    },
    TypeDef {
        name: "AppearancePatch",
        description: "Appearance fields for SetPlayerAppearance; give any of them.",
        fields: &[
            o("model", "string|integer", "Ped model."),
            o("hair", "integer", "Hair style."),
            o("hairColor", "integer", "Hair colour."),
            o("beard", "integer", "Beard style."),
            o("eyebrows", "integer", "Eyebrow style."),
            o("top", "integer", "Top."),
            o("pants", "integer", "Trousers."),
            o("shoes", "integer", "Shoes."),
            o("accessories", "table", "Accessories."),
        ],
    },
    TypeDef {
        name: "SettingsSection",
        description: "A section of AddSettingsTab.",
        fields: &[
            f("title", "string", "Section title."),
            f("rows", "SettingsRow[]", "The rows of the section."),
        ],
    },
    TypeDef {
        name: "SettingsRow",
        description: "A row of a SettingsSection.",
        fields: &[
            f("id", "string", "Row id, passed back on change."),
            f("label", "string", "Row label."),
            o("description", "string", "Help text."),
            f("type", "string", "Control type."),
            o("value", "any", "Current value."),
            o("options", "table", "Choices for a choice row."),
            o("min", "number", "Lowest value for a slider."),
            o("max", "number", "Highest value for a slider."),
            o("off", "string", "Label of the off state."),
            o("on", "string", "Label of the on state."),
        ],
    },
];

/// Where each type is used. `table[]` slots hold a list of the type.
pub const TYPE_REFS: &[(Slot<'static>, &str)] = &[
    (
        Slot::EventParam("explosionEvent", "data"),
        "ExplosionEventData",
    ),
    (
        Slot::EventParam("weaponDamageEvent", "data"),
        "WeaponDamageEventData",
    ),
    (Slot::EventParam("OnWeaponDrop", "data"), "WeaponDropData"),
    (Slot::EventParam("weaponDropped", "data"), "WeaponDropData"),
    (Slot::EventParam("OnWeaponPickup", "data"), "WeaponDropData"),
    (Slot::EventParam("weaponPickedUp", "data"), "WeaponDropData"),
    (
        Slot::EventParam("americasm:shotFired", "data"),
        "ShotFiredData",
    ),
    (
        Slot::EventParam("playerConnecting", "deferrals"),
        "Deferrals",
    ),
    (Slot::Return("GetVehicleState", 0), "VehicleState"),
    (Slot::Return("GetShopZones", 0), "ShopZone"),
    (Slot::Return("GetCurrentShopZone", 0), "ShopZone"),
    (Slot::Return("GetScreenEffects", 0), "ScreenEffect"),
    (Slot::Return("GetPlayerRadioState", 0), "RadioState"),
    (Slot::Return("GetOwnedWeapons", 0), "OwnedWeapon"),
    (Slot::Return("MySqlExecute", 0), "MySqlWriteResult"),
    (Slot::Param("Notify", "notice"), "Notice"),
    (Slot::Param("NotifyPlayer", "notice"), "Notice"),
    (Slot::Param("PlayAudioStream", "opts"), "AudioStreamOptions"),
    (
        Slot::Param("SpawnServerVehicle", "opts?"),
        "ServerVehicleOptions",
    ),
    (
        Slot::Param("RegisterWorldMarker", "opts"),
        "WorldMarkerOptions",
    ),
    (Slot::Param("SpawnWorldProp", "opts?"), "WorldPropOptions"),
    (Slot::Param("SpawnServerPed", "opts?"), "ServerPedOptions"),
    (
        Slot::Param("PlayPlayerSound", "opts?"),
        "PlayerSoundOptions",
    ),
    (
        Slot::Param("SetPlayerAppearance", "patch"),
        "AppearancePatch",
    ),
    (Slot::Param("AddSettingsTab", "sections"), "SettingsSection"),
];

/// Names (and descriptions) of the return values of functions that return more than one value.
pub const RETURN_NAMES: &[(&str, &[(&str, &str)])] = &[
    (
        "GetNuiCursorPosition",
        &[("x", "Pixels from the left."), ("y", "Pixels from the top.")],
    ),
    (
        "GetWorldCoordFromScreenCoord",
        &[
            ("worldVector", "The camera position."),
            ("normalVector", "Unit direction through the screen point."),
        ],
    ),
    (
        "GetPlayerCoords",
        &[("x", "World X."), ("y", "World Y."), ("z", "World Z.")],
    ),
    (
        "GetWorldTime",
        &[
            ("hour", "Hour (0-23)."),
            ("minute", "Minute."),
            ("second", "Second."),
            ("frozen", "True while the clock is frozen."),
        ],
    ),
    (
        "MySqlExecute",
        &[
            (
                "result",
                "Row tables for a SELECT, or a MySqlWriteResult for a write.",
            ),
            ("columns", "Column names in order (SELECT only)."),
        ],
    ),
    (
        "PerformHttpRequest",
        &[
            (
                "result",
                "Callback form: the request id (nil on error). Webhook form: true when queued.",
            ),
            ("message", "The error, or the webhook form's message."),
        ],
    ),
    (
        "WebSocketConnect",
        &[("id", "Socket id, or nil."), ("error", "Why it failed.")],
    ),
    (
        "WebSocketSend",
        &[("ok", "True when queued."), ("error", "Why it failed.")],
    ),
    (
        "WebSocketClose",
        &[("ok", "True when closing."), ("error", "Why it failed.")],
    ),
    (
        "GetPlayerMoney",
        &[
            ("balance", "The balance, or nil."),
            ("error", "Why it failed."),
        ],
    ),
    (
        "SetPlayerMoney",
        &[
            ("ok", "True when set."),
            ("balanceOrError", "New balance, or the error."),
        ],
    ),
    (
        "AddPlayerMoney",
        &[
            ("ok", "True when added."),
            ("balanceOrError", "New balance, or the error."),
        ],
    ),
    (
        "RemovePlayerMoney",
        &[
            ("ok", "True when removed."),
            ("balanceOrError", "New balance, or the error."),
        ],
    ),
    (
        "TransferPlayerMoney",
        &[
            ("ok", "True when moved."),
            ("fromBalanceOrError", "Sender's new balance, or the error."),
            ("toBalance", "Receiver's new balance."),
        ],
    ),
    (
        "AwaitServerCallback",
        &[
            ("ok", "True when the server answered."),
            ("result", "The answer, or the error."),
        ],
    ),
    (
        "GetPlayerVehicle",
        &[
            ("netId", "The car's network id (0 on foot)."),
            ("seat", "Seat (0 is the driver, -1 on foot)."),
        ],
    ),
    (
        "GetStreetNameAtCoord",
        &[
            ("street", "Street name hash."),
            ("crossing", "Crossing street hash (0 for none)."),
        ],
    ),
    (
        "World3dToScreen2d",
        &[
            ("onScreen", "True when the point is on screen."),
            ("x", "Normalized screen X."),
            ("y", "Normalized screen Y."),
        ],
    ),
    (
        "GetActiveScreenResolution",
        &[
            ("width", "Width in pixels."),
            ("height", "Height in pixels."),
        ],
    ),
    (
        "InvokeNative",
        &[
            ("result", "The native's result."),
            ("...", "Values of PointerValue* out-arguments."),
        ],
    ),
    (
        "InvokeNativeFloat",
        &[
            ("result", "The native's result."),
            ("...", "Values of PointerValue* out-arguments."),
        ],
    ),
    (
        "InvokeNativeBool",
        &[
            ("result", "The native's result."),
            ("...", "Values of PointerValue* out-arguments."),
        ],
    ),
    (
        "InvokeNativeVector",
        &[
            ("result", "The native's result."),
            ("...", "Values of PointerValue* out-arguments."),
        ],
    ),
    (
        "InvokeNativeString",
        &[
            ("result", "The native's result."),
            ("...", "Values of PointerValue* out-arguments."),
        ],
    ),
];

/// One call form of a function that has more than one.
#[derive(Clone, Copy, Debug)]
pub struct Overload {
    pub description: &'static str,
    pub params: &'static [(&'static str, &'static str, bool)],
    pub returns: &'static str,
}

/// Functions with more than one call form; `params` and `returns` of the main entry merge them.
pub const OVERLOADS: &[(&str, &[Overload])] = &[(
    "PerformHttpRequest",
    &[
        Overload {
            description: "Callback form: sends one request and later calls cb(status, body, headers, errorData).",
            params: &[
                ("url", "string", false),
                (
                    "cb",
                    "fun(status: integer, body: string, headers: table<string, string>, errorData: string?)",
                    false,
                ),
                ("method", "string", true),
                ("data", "string", true),
                ("headers", "table<string, string>", true),
            ],
            returns: "integer?, string?",
        },
        Overload {
            description: "Webhook form: queues a reliable webhook with retries.",
            params: &[
                ("url", "string", false),
                ("method", "string", true),
                ("body", "string", true),
                ("headers", "table<string, string>", true),
            ],
            returns: "boolean, string?",
        },
    ],
)];

/// One return value parsed from a `returns` string.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReturnValue {
    pub ty: String,
    pub optional: bool,
    pub variadic: bool,
}

/// Splits on commas outside `<>`, `()` and `{}`.
fn split_top(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut depth, mut start) = (0i32, 0usize);
    for (i, c) in s.char_indices() {
        match c {
            '<' | '(' | '{' => depth += 1,
            '>' | ')' | '}' => depth -= 1,
            ',' if depth == 0 => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(s[start..].trim());
    out.into_iter().filter(|p| !p.is_empty()).collect()
}

/// Parses `"boolean, integer | string"` into one value per result. `nil` (or nothing) is no
/// value; a trailing `?` or a `nil` member makes a value optional; `...` is any further values.
pub fn parse_returns(returns: &str) -> Vec<ReturnValue> {
    let r = returns.trim();
    if r.is_empty() || r == "nil" {
        return Vec::new();
    }
    split_top(r)
        .into_iter()
        .map(|part| {
            if part == "..." {
                return ReturnValue {
                    ty: "any".to_owned(),
                    optional: true,
                    variadic: true,
                };
            }
            let mut optional = false;
            let mut ty = part.to_owned();
            if let Some(stripped) = ty.strip_suffix('?') {
                optional = true;
                ty = stripped.to_owned();
            }
            let members: Vec<&str> = ty.split('|').map(str::trim).collect();
            if members.len() > 1 && members.contains(&"nil") {
                optional = true;
                ty = members
                    .into_iter()
                    .filter(|m| *m != "nil")
                    .collect::<Vec<_>>()
                    .join("|");
            } else {
                ty = members.join("|");
            }
            ReturnValue {
                ty,
                optional,
                variadic: false,
            }
        })
        .collect()
}

/// Parses an export parameter written as `"name: type"` (or `"name?: type"`, or a bare type).
pub fn parse_export_param(text: &str) -> (String, String, bool) {
    let text = text.trim();
    let (name, ty) = match text.split_once(':') {
        Some((n, t)) => (n.trim(), t.trim()),
        None => ("", text),
    };
    let mut optional = false;
    let name = match name.strip_suffix('?') {
        Some(n) => {
            optional = true;
            n
        }
        None => name,
    };
    let ty = match ty.strip_suffix('?') {
        Some(t) => {
            optional = true;
            t
        }
        None => ty,
    };
    (name.to_owned(), ty.to_owned(), optional)
}

/// The type used at `slot`, if any.
pub fn type_at(slot: Slot<'_>) -> Option<&'static str> {
    TYPE_REFS.iter().find(|(s, _)| *s == slot).map(|(_, t)| *t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use americasm_scripting::BUILTIN_API_DOCS;

    #[test]
    fn returns_parse_into_values() {
        assert!(parse_returns("nil").is_empty());
        let v = parse_returns("boolean, integer | string, integer?");
        assert_eq!(v.len(), 3);
        assert_eq!(v[1].ty, "integer|string");
        assert!(v[2].optional && !v[0].optional);
        let v = parse_returns("integer | nil, string?");
        assert_eq!(v[0].ty, "integer");
        assert!(v[0].optional);
        let v = parse_returns("table, ...");
        assert!(v[1].variadic);
        assert_eq!(parse_returns("table<string, any>").len(), 1);
    }

    #[test]
    fn export_params_parse() {
        assert_eq!(
            parse_export_param("src: integer"),
            ("src".to_owned(), "integer".to_owned(), false)
        );
        assert_eq!(
            parse_export_param("reason?: string"),
            ("reason".to_owned(), "string".to_owned(), true)
        );
        assert_eq!(
            parse_export_param("string"),
            (String::new(), "string".to_owned(), false)
        );
    }

    #[test]
    fn shapes_match_the_api() {
        let func = |n: &str| BUILTIN_API_DOCS.iter().find(|e| e.name == n);
        for (slot, ty) in TYPE_REFS {
            assert!(TYPES.iter().any(|t| t.name == *ty), "unknown type {ty}");
            match *slot {
                Slot::Return(name, i) => {
                    let e = func(name).unwrap_or_else(|| panic!("no function {name}"));
                    let r = parse_returns(e.returns);
                    assert!(
                        r.get(i).is_some_and(|v| v.ty.starts_with("table")),
                        "{name} return {i} is no table"
                    );
                }
                Slot::Param(name, p) => {
                    let e = func(name).unwrap_or_else(|| panic!("no function {name}"));
                    assert!(
                        e.params
                            .iter()
                            .any(|x| x.name == p && x.lua_type.contains("table")),
                        "{name} has no table param {p}"
                    );
                }
                Slot::EventParam(name, p) => {
                    let e = crate::events::BUILTIN_EVENTS
                        .iter()
                        .find(|e| e.name == name)
                        .unwrap_or_else(|| panic!("no event {name}"));
                    assert!(
                        e.params.iter().any(|(n, t)| *n == p && t.contains("table")),
                        "{name} has no table param {p}"
                    );
                }
            }
        }
        for t in TYPES {
            let used = TYPE_REFS.iter().any(|(_, n)| *n == t.name)
                || TYPES.iter().any(|o| {
                    o.fields
                        .iter()
                        .any(|f| f.ty.trim_end_matches("[]") == t.name)
                });
            assert!(used, "type {} is never used", t.name);
        }
        for (name, names) in RETURN_NAMES {
            let e = func(name).unwrap_or_else(|| panic!("no function {name}"));
            assert_eq!(
                parse_returns(e.returns).len(),
                names.len(),
                "{name} return names"
            );
        }
        for (name, _) in OVERLOADS {
            assert!(func(name).is_some(), "no function {name}");
        }
        // Every function with more than one return value has names.
        for e in BUILTIN_API_DOCS {
            if parse_returns(e.returns).len() > 1 {
                assert!(
                    RETURN_NAMES.iter().any(|(n, _)| *n == e.name),
                    "{} needs return names",
                    e.name
                );
            }
        }
    }
}
