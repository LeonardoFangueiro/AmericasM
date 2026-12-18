//! Lossless bounded conversions between [`ScriptValue`] / [`BagValue`] and `mlua::Value`.

use std::collections::BTreeMap;

use americasm_proto::{BagTarget, BagValue, NetEntityId, PlayerId};
use americasm_scripting::{
    BAG_STRUCTURED_MAGIC, MAX_VALUE_DEPTH, ScriptError, ScriptValue, decode_script_value,
};
use mlua::{Lua, Value};

/// Hard cap on total Lua nodes traversed during a single `lua_to_script_value` conversion
/// to prevent host-side RAM exhaustion outside the Lua VM's 16 MiB memory limit.
pub const MAX_LUA_CONVERT_NODES: usize = 4_096;

/// Converts an `mlua::Value` into a bounded [`ScriptValue`].
///
/// Explicitly rejects non-serializable Lua types (`Function`, `Thread`, `UserData`,
/// `LightUserData`, `Error`) instead of silently coercing them to `Null`.
pub fn lua_to_script_value(val: Value, depth: usize) -> Result<ScriptValue, mlua::Error> {
    let mut nodes = 0usize;
    lua_to_script_value_budgeted(val, depth, &mut nodes, None)
}

/// Turns a Lua function into a value that can cross resources (a function reference).
pub(crate) type FunctionToValue<'a> =
    &'a dyn Fn(mlua::Function) -> Result<ScriptValue, mlua::Error>;

/// Like [`lua_to_script_value`], but functions (also inside tables) go through `func`
/// instead of failing. Only for values that stay inside this process.
pub(crate) fn lua_to_script_value_with(
    val: Value,
    func: FunctionToValue<'_>,
) -> Result<ScriptValue, mlua::Error> {
    let mut nodes = 0usize;
    lua_to_script_value_budgeted(val, 0, &mut nodes, Some(func))
}

fn lua_to_script_value_budgeted(
    val: Value,
    depth: usize,
    nodes: &mut usize,
    func: Option<FunctionToValue<'_>>,
) -> Result<ScriptValue, mlua::Error> {
    if depth > MAX_VALUE_DEPTH {
        return Err(mlua::Error::RuntimeError(format!(
            "table nesting depth exceeds {MAX_VALUE_DEPTH}"
        )));
    }
    *nodes = nodes.saturating_add(1);
    if *nodes > MAX_LUA_CONVERT_NODES {
        return Err(mlua::Error::RuntimeError(format!(
            "Lua value exceeds maximum conversion node limit ({MAX_LUA_CONVERT_NODES})"
        )));
    }
    match val {
        Value::Nil => Ok(ScriptValue::Null),
        Value::Boolean(b) => Ok(ScriptValue::Bool(b)),
        Value::Integer(i) => Ok(ScriptValue::Int(i)),
        Value::Number(n) => {
            if !n.is_finite() {
                return Err(mlua::Error::RuntimeError(
                    "non-finite number cannot be serialized".to_owned(),
                ));
            }
            Ok(ScriptValue::Float(n))
        }
        Value::String(s) => match s.to_str() {
            Ok(utf8) => Ok(ScriptValue::Str(utf8.to_owned())),
            Err(_) => Ok(ScriptValue::Bytes(s.as_bytes().to_vec())),
        },
        Value::Table(t) => {
            // Detect sequential 1..=N array vs string-keyed map (bounded by remaining node budget).
            let remaining = MAX_LUA_CONVERT_NODES.saturating_sub(*nodes);
            let mut is_array = true;
            let mut count = 0usize;
            for pair in t.clone().pairs::<Value, Value>() {
                let (k, _) = pair?;
                count += 1;
                if count > remaining {
                    return Err(mlua::Error::RuntimeError(format!(
                        "Lua value exceeds maximum conversion node limit ({MAX_LUA_CONVERT_NODES})"
                    )));
                }
                match k {
                    Value::Integer(i) if i >= 1 && (i as usize) == count => {}
                    _ => {
                        is_array = false;
                        break;
                    }
                }
            }
            if is_array && count > 0 {
                let mut arr = Vec::with_capacity(count);
                for v in t.sequence_values::<Value>() {
                    arr.push(lua_to_script_value_budgeted(v?, depth + 1, nodes, func)?);
                }
                Ok(ScriptValue::Array(arr))
            } else {
                let mut map = BTreeMap::new();
                for pair in t.pairs::<Value, Value>() {
                    let (k, v) = pair?;
                    let key_str = match k {
                        Value::String(s) => s.to_str()?.to_owned(),
                        Value::Integer(i) => i.to_string(),
                        Value::Number(n) => n.to_string(),
                        Value::Boolean(b) => b.to_string(),
                        _ => continue,
                    };
                    map.insert(
                        key_str,
                        lua_to_script_value_budgeted(v, depth + 1, nodes, func)?,
                    );
                }
                Ok(ScriptValue::Map(map))
            }
        }
        Value::Function(f) if func.is_some() => func.map_or(Ok(ScriptValue::Null), |g| g(f)),
        Value::Function(_) => Err(mlua::Error::RuntimeError(
            "cannot pass Lua function across VM or network boundary; use RegisterServerCallback or resource.toml [imports]"
                .to_owned(),
        )),
        Value::Thread(_) => Err(mlua::Error::RuntimeError(
            "cannot pass Lua coroutine thread across VM or network boundary".to_owned(),
        )),
        Value::UserData(_) => Err(mlua::Error::RuntimeError(
            "cannot pass Lua userdata across VM or network boundary".to_owned(),
        )),
        Value::LightUserData(_) => Err(mlua::Error::RuntimeError(
            "cannot pass Lua light userdata across VM or network boundary".to_owned(),
        )),
        Value::Error(err) => Err(mlua::Error::RuntimeError(format!(
            "cannot pass Lua error across VM or network boundary: {err}"
        ))),
        Value::Other(_) => Err(mlua::Error::RuntimeError(
            "cannot pass unsupported Lua value across VM or network boundary".to_owned(),
        )),
    }
}

/// Converts a [`ScriptValue`] into an `mlua::Value` inside `lua`.
pub fn script_to_lua_value(lua: &Lua, val: &ScriptValue) -> Result<Value, mlua::Error> {
    script_to_lua_value_inner(lua, val, None)
}

/// Turns a map into a Lua value of its own (`Some`), or leaves it to the plain conversion.
pub(crate) type MapToLua<'a> =
    &'a dyn Fn(&Lua, &BTreeMap<String, ScriptValue>) -> Result<Option<Value>, mlua::Error>;

/// Like [`script_to_lua_value`], but every map (also nested) is offered to `map` first.
pub(crate) fn script_to_lua_value_with(
    lua: &Lua,
    val: &ScriptValue,
    map: MapToLua<'_>,
) -> Result<Value, mlua::Error> {
    script_to_lua_value_inner(lua, val, Some(map))
}

fn script_to_lua_value_inner(
    lua: &Lua,
    val: &ScriptValue,
    hook: Option<MapToLua<'_>>,
) -> Result<Value, mlua::Error> {
    match val {
        ScriptValue::Null => Ok(Value::Nil),
        ScriptValue::Bool(b) => Ok(Value::Boolean(*b)),
        ScriptValue::Int(i) => Ok(Value::Integer(*i)),
        ScriptValue::Float(f) => Ok(Value::Number(*f)),
        ScriptValue::Str(s) => Ok(Value::String(lua.create_string(s)?)),
        ScriptValue::Bytes(b) => Ok(Value::String(lua.create_string(b)?)),
        ScriptValue::Array(items) => {
            let tbl = lua.create_table_with_capacity(items.len(), 0)?;
            for (i, item) in items.iter().enumerate() {
                tbl.set(i + 1, script_to_lua_value_inner(lua, item, hook)?)?;
            }
            Ok(Value::Table(tbl))
        }
        ScriptValue::Map(map) => {
            if let Some(h) = hook
                && let Some(v) = h(lua, map)?
            {
                return Ok(v);
            }
            let tbl = lua.create_table_with_capacity(0, map.len())?;
            for (k, v) in map {
                tbl.set(k.as_str(), script_to_lua_value_inner(lua, v, hook)?)?;
            }
            Ok(Value::Table(tbl))
        }
    }
}

/// Converts an `mlua::Value` directly into a wire-safe [`BagValue`].
pub fn lua_to_bag_value(val: Value) -> Result<BagValue, mlua::Error> {
    let sv = lua_to_script_value(val, 0)?;
    sv.to_bag_value()
        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))
}

/// Converts a [`BagValue`] into an `mlua::Value`, automatically restoring
/// [`BAG_STRUCTURED_MAGIC`]-framed structured tables/arrays.
pub fn bag_to_lua_value(lua: &Lua, val: &BagValue) -> Result<Value, mlua::Error> {
    match val {
        BagValue::Null => Ok(Value::Nil),
        BagValue::Bool(b) => Ok(Value::Boolean(*b)),
        BagValue::Int(i) => Ok(Value::Integer(*i)),
        BagValue::Float(f) => Ok(Value::Number(*f)),
        BagValue::Str(s) => Ok(Value::String(lua.create_string(s)?)),
        BagValue::Bytes(b) => {
            if let Some(payload) = b.strip_prefix(BAG_STRUCTURED_MAGIC)
                && let Ok(decoded) = decode_script_value(payload)
            {
                return script_to_lua_value(lua, &decoded);
            }
            Ok(Value::String(lua.create_string(b)?))
        }
    }
}

/// Formats a [`BagTarget`] into its canonical Lua bag name (`"global"`, `"player:<id>"`, `"entity:<id>"`).
pub fn format_bag_target(target: BagTarget) -> String {
    match target {
        BagTarget::Global => "global".to_owned(),
        BagTarget::Player(pid) => format!("player:{}", pid.raw()),
        BagTarget::Entity(nid) => format!("entity:{}", nid.raw()),
    }
}

/// Parses resource-based bag target strings: `"global"`, `"player:<id>"`, or `"entity:<net_id>"`.
pub fn parse_bag_target(spec: &str) -> Result<BagTarget, ScriptError> {
    let s = spec.trim();
    if s.eq_ignore_ascii_case("global") {
        return Ok(BagTarget::Global);
    }
    if let Some(rest) = s.strip_prefix("player:") {
        let id = rest
            .parse::<u16>()
            .map_err(|_| ScriptError::InvalidPayload(format!("invalid player bag '{spec}'")))?;
        return Ok(BagTarget::Player(PlayerId(id)));
    }
    if let Some(rest) = s.strip_prefix("entity:") {
        let id = rest
            .parse::<u32>()
            .map_err(|_| ScriptError::InvalidPayload(format!("invalid entity bag '{spec}'")))?;
        return Ok(BagTarget::Entity(NetEntityId(id)));
    }
    Err(ScriptError::InvalidPayload(format!(
        "unknown state bag target '{spec}' (expected 'global', 'player:<id>', or 'entity:<id>')"
    )))
}
