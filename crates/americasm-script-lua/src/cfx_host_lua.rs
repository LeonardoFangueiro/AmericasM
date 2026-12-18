//! FiveM client natives the client answers itself, from the game's memory or its own state,
//! behind one host call ([`CfxHost`]).
//!
//! Each name in [`CFX_HOST_NATIVES`] becomes a client global. The global checks the script's
//! entity arguments (a vehicle network ID, a player's server ID for a character, or a handle
//! from `GetVehicleNativeHandle` / `InvokeNativeHandle`), turns them into the game's 16-byte
//! handle, and hands the call to the client. Without the client's answer (no game, a handle
//! that is gone, an address the client could not find) the global returns the name's default
//! (`false`, `0`, `0.0`, `""` or `nil`), as FiveM does for an entity that does not exist.

use std::sync::Arc;

use americasm_scripting::ScriptValue;
use mlua::{Lua, MultiValue, Table, Value};

use crate::convert::{lua_to_script_value, script_to_lua_value};
use crate::natives_lua::HANDLE_KEY;
use crate::{BridgeState, LockRecover, LuaScriptRuntime};

/// One argument of a host native, after the entity arguments were turned into handles.
#[derive(Clone, Debug, PartialEq)]
pub enum CfxArg {
    /// A game entity's 16-byte handle.
    Entity([u64; 2]),
    /// Any other value, as the script gave it.
    Value(ScriptValue),
}

impl CfxArg {
    /// The entity handle, if this is one.
    pub fn entity(&self) -> Option<[u64; 2]> {
        match self {
            CfxArg::Entity(h) => Some(*h),
            CfxArg::Value(_) => None,
        }
    }

    /// A number (integer or float), if this is one.
    pub fn num(&self) -> Option<f64> {
        match self {
            CfxArg::Value(ScriptValue::Int(i)) => Some(*i as f64),
            CfxArg::Value(ScriptValue::Float(f)) if f.is_finite() => Some(*f),
            _ => None,
        }
    }

    /// A whole number, if this is one (a float without a fraction counts).
    pub fn int(&self) -> Option<i64> {
        match self {
            CfxArg::Value(ScriptValue::Int(i)) => Some(*i),
            CfxArg::Value(ScriptValue::Float(f)) if f.is_finite() && f.fract() == 0.0 => {
                Some(*f as i64)
            }
            _ => None,
        }
    }

    /// A boolean (`nil` is false, a number is true unless 0), as FiveM reads a `BOOL`.
    pub fn flag(&self) -> bool {
        match self {
            CfxArg::Value(ScriptValue::Bool(b)) => *b,
            CfxArg::Value(ScriptValue::Int(i)) => *i != 0,
            CfxArg::Value(ScriptValue::Float(f)) => *f != 0.0,
            CfxArg::Value(ScriptValue::Null) => false,
            _ => true,
        }
    }

    /// A string, if this is one.
    pub fn str(&self) -> Option<&str> {
        match self {
            CfxArg::Value(ScriptValue::Str(s)) => Some(s),
            _ => None,
        }
    }
}

/// The client's answers to [`CFX_HOST_NATIVES`], called on the thread that runs the VM.
pub trait CfxHost: Send + Sync {
    /// Runs native `name` with `args` (entity arguments already turned into handles). `None`
    /// when the client cannot answer it now; the script then gets the name's default.
    fn call(&self, name: &str, args: &[CfxArg]) -> Option<Vec<ScriptValue>>;
}

/// What a script gets when the client gives no answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CfxDefault {
    False,
    Zero,
    ZeroF,
    /// `1.0`, for multipliers the game resets to one every frame.
    OneF,
    Empty,
    Nil,
    /// Two zeros (a pixel position).
    Zero2,
    /// Two zero vectors (a ray: start and direction).
    ZeroVec2,
}

impl CfxDefault {
    fn values(self) -> Vec<ScriptValue> {
        let zero_vec = || ScriptValue::Array(vec![ScriptValue::Float(0.0); 3]);
        match self {
            CfxDefault::False => vec![ScriptValue::Bool(false)],
            CfxDefault::Zero => vec![ScriptValue::Int(0)],
            CfxDefault::ZeroF => vec![ScriptValue::Float(0.0)],
            CfxDefault::OneF => vec![ScriptValue::Float(1.0)],
            CfxDefault::Empty => vec![ScriptValue::Str(String::new())],
            CfxDefault::Nil => vec![ScriptValue::Null],
            CfxDefault::Zero2 => vec![ScriptValue::Int(0), ScriptValue::Int(0)],
            CfxDefault::ZeroVec2 => vec![zero_vec(), zero_vec()],
        }
    }
}

/// One host native: its name, which arguments are entities (`v` a vehicle, `p` a character,
/// `e` any entity, `-` a plain value; one letter per argument, the rest are plain), and the
/// default answer.
pub type CfxNativeSpec = (&'static str, &'static str, CfxDefault);

/// The client natives the host answers.
pub const CFX_HOST_NATIVES: &[CfxNativeSpec] = &[
    // Voice.
    ("MumbleIsActive", "", CfxDefault::False),
    ("MumbleSetActive", "-", CfxDefault::Nil),
    // Session.
    ("GetCurrentServerEndpoint", "", CfxDefault::Nil),
    // Text chat.
    ("SetTextChatEnabled", "-", CfxDefault::False),
    // Overhead names.
    ("SetMpGamerTagsVisibleDistance", "-", CfxDefault::Nil),
    // Screen and camera.
    ("GetWorldCoordFromScreenCoord", "", CfxDefault::ZeroVec2),
    // NUI.
    ("GetNuiCursorPosition", "", CfxDefault::Zero2),
    // Population density, as the `*_THIS_FRAME` setters left it this frame.
    ("GetPedDensityMultiplier", "", CfxDefault::OneF),
    ("GetScenarioPedDensityMultiplier", "", CfxDefault::OneF),
    ("GetVehicleDensityMultiplier", "", CfxDefault::OneF),
    ("GetRandomVehicleDensityMultiplier", "", CfxDefault::OneF),
    ("GetParkedVehicleDensityMultiplier", "", CfxDefault::OneF),
    ("GetAmbientVehicleRangeMultiplier", "", CfxDefault::OneF),
    // Timecycle.
    ("GetTimecycleModifierStrength", "", CfxDefault::ZeroF),
    // A vehicle's parts, read from the game.
    ("GetVehicleTypeRaw", "v", CfxDefault::Zero),
    ("GetVehicleNumberOfWheels", "v", CfxDefault::Zero),
    ("GetVehicleWheelHealth", "v-", CfxDefault::ZeroF),
    ("GetVehicleWheelSteeringAngle", "v-", CfxDefault::ZeroF),
    ("GetVehicleWheelTireColliderSize", "v-", CfxDefault::ZeroF),
    ("GetVehicleWheelFlags", "v-", CfxDefault::Zero),
    ("GetVehicleIndicatorLights", "v", CfxDefault::Zero),
    ("GetVehicleTopSpeedModifier", "v", CfxDefault::ZeroF),
    ("GetVehicleCheatPowerIncrease", "v", CfxDefault::ZeroF),
    ("IsVehicleAlarmSet", "v", CfxDefault::False),
];

/// The game handle of an entity argument of kind `kind` (`v`, `p` or `e`).
fn entity_arg(br: &BridgeState, kind: u8, raw: &Value) -> Option<[u64; 2]> {
    if let Value::Table(t) = raw
        && t.raw_get::<bool>(HANDLE_KEY).unwrap_or(false)
    {
        let h = [
            t.raw_get::<i64>(1).unwrap_or(0) as u64,
            t.raw_get::<i64>(2).unwrap_or(0) as u64,
        ];
        return (h != [0, 0]).then_some(h);
    }
    let n = match raw {
        Value::Integer(i) => *i,
        Value::Number(f) if f.is_finite() && f.fract() == 0.0 => *f as i64,
        _ => return None,
    };
    let handles = &br.entity_handles;
    let vehicle = || {
        u32::try_from(n)
            .ok()
            .and_then(|id| handles.vehicles.get(&id).copied())
    };
    let ped = || {
        u16::try_from(n)
            .ok()
            .and_then(|id| handles.peds.get(&id).copied())
    };
    let h = match kind {
        b'v' => vehicle(),
        b'p' => ped(),
        _ => vehicle().or_else(ped),
    }?;
    (h != [0, 0]).then_some(h)
}

/// A value for the script: three numbers become a `vector3` when the script has one (the
/// FiveM compat layer adds it), so `v.x` works as in FiveM.
fn to_lua(lua: &Lua, v: &ScriptValue) -> mlua::Result<Value> {
    if let ScriptValue::Array(items) = v
        && items.len() == 3
        && let Ok(mlua::Value::Function(vector3)) = lua.globals().get::<Value>("vector3")
    {
        let num = |i: usize| match items[i] {
            ScriptValue::Float(f) => Some(f),
            ScriptValue::Int(n) => Some(n as f64),
            _ => None,
        };
        if let (Some(x), Some(y), Some(z)) = (num(0), num(1), num(2)) {
            return vector3.call::<Value>((x, y, z));
        }
    }
    script_to_lua_value(lua, v)
}

impl LuaScriptRuntime {
    /// Attaches (or clears) the client's answers behind [`CFX_HOST_NATIVES`].
    pub fn set_cfx_host(&self, host: Option<Arc<dyn CfxHost>>) {
        self.bridge.lock_recover().cfx_host = host;
    }

    /// Installs [`CFX_HOST_NATIVES`] (client only) for a resource.
    pub(crate) fn install_cfx_host(&self, globals: &Table, lua: &Lua) -> mlua::Result<()> {
        for &(name, kinds, default) in CFX_HOST_NATIVES {
            let bridge = self.bridge.clone();
            globals.set(
                name,
                lua.create_function(move |lua, args: MultiValue| {
                    let answer = {
                        let br = bridge.lock_recover();
                        let host = br.cfx_host.clone();
                        let mut out = Vec::with_capacity(args.len());
                        let mut ok = host.is_some();
                        for (i, raw) in args.iter().enumerate() {
                            match kinds.as_bytes().get(i) {
                                Some(k @ (b'v' | b'p' | b'e')) => match entity_arg(&br, *k, raw) {
                                    Some(h) => out.push(CfxArg::Entity(h)),
                                    None => {
                                        ok = false;
                                        break;
                                    }
                                },
                                _ => out.push(CfxArg::Value(
                                    lua_to_script_value(raw.clone(), 0)
                                        .unwrap_or(ScriptValue::Null),
                                )),
                            }
                        }
                        drop(br);
                        if ok {
                            host.and_then(|h| h.call(name, &out))
                        } else {
                            None
                        }
                    };
                    let values = answer.unwrap_or_else(|| default.values());
                    let mut mv = MultiValue::new();
                    for v in &values {
                        mv.push_back(to_lua(lua, v)?);
                    }
                    Ok(mv)
                })?,
            )?;
        }
        Ok(())
    }
}
