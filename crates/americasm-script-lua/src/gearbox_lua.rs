//! Client Lua access to a car's gearbox: `GetVehicleGear`, `SetVehicleGear`,
//! `GetVehicleHighGear`, `SetVehicleHighGear`, `GetVehicleGearRatio` and `SetVehicleGearRatio`.
//!
//! A vehicle is a network ID (a synced car the client shows) or a handle from
//! `GetVehicleNativeHandle` or `InvokeNativeHandle`. Gears count from 0, which is reverse; the
//! first forward gear is 1. The reading and writing is the client's job
//! ([`VehicleGearboxHost`]); this module checks the script's values and turns the answers into
//! Lua values. Changes are the client's own: they are not synced to other players.

use std::sync::Arc;

use mlua::{Lua, Table, Value};

use crate::natives_lua::HANDLE_KEY;
use crate::{BridgeState, LockRecover, LuaScriptRuntime};

/// Largest gear ratio, either way, a script may set.
pub const MAX_GEAR_RATIO: f64 = 100.0;

/// A car's gearbox as the game holds it now.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GearboxState {
    /// The gear the car is in (0 is reverse).
    pub gear: u32,
    /// The gear the car is shifting to (the same as `gear` when it is not shifting).
    pub next_gear: u32,
    /// The highest gear the car shifts up to.
    pub high_gear: u32,
    /// One ratio per gear, reverse first.
    pub ratios: Vec<f32>,
}

/// The client's access to a car's gearbox, called on the thread that runs the VM. `vehicle` is
/// the game's 16-byte handle. Every method answers `None` or `false` for a handle that is not a
/// car with a gearbox, and for a gear the car does not have.
pub trait VehicleGearboxHost: Send + Sync {
    /// The car's gearbox now.
    fn read(&self, vehicle: [u64; 2]) -> Option<GearboxState>;
    /// Puts the car in `gear`.
    fn set_gear(&self, vehicle: [u64; 2], gear: u32) -> bool;
    /// Sets only the gear the car is in, leaving the gear it is shifting to.
    fn set_current_gear(&self, vehicle: [u64; 2], gear: u32) -> bool;
    /// Sets only the gear the car is shifting to.
    fn set_next_gear(&self, vehicle: [u64; 2], gear: u32) -> bool;
    /// Makes `gear` the highest gear the car shifts up to.
    fn set_high_gear(&self, vehicle: [u64; 2], gear: u32) -> bool;
    /// Sets the ratio of one gear.
    fn set_gear_ratio(&self, vehicle: [u64; 2], gear: u32, ratio: f32) -> bool;
}

/// The game handle of a vehicle given as a network ID or a native handle table.
fn vehicle_handle(br: &BridgeState, raw: &Value) -> Option<[u64; 2]> {
    let handle = match raw {
        Value::Table(t) if t.raw_get::<bool>(HANDLE_KEY).unwrap_or(false) => [
            t.raw_get::<i64>(1).unwrap_or(0) as u64,
            t.raw_get::<i64>(2).unwrap_or(0) as u64,
        ],
        other => {
            let net = u32::try_from(whole_number(other)?).ok()?;
            br.entity_handles.vehicles.get(&net).copied()?
        }
    };
    (handle != [0, 0]).then_some(handle)
}

/// An integer, or a float with no fraction.
fn whole_number(raw: &Value) -> Option<i64> {
    match raw {
        Value::Integer(i) => Some(*i),
        Value::Number(n) if n.is_finite() && n.fract() == 0.0 => Some(*n as i64),
        _ => None,
    }
}

/// A gear number from a script: a whole number from 0 up.
pub(crate) fn gear_arg(raw: &Value) -> Option<u32> {
    u32::try_from(whole_number(raw)?).ok()
}

/// A gear ratio from a script: finite, not 0, and at most [`MAX_GEAR_RATIO`] either way.
pub(crate) fn ratio_arg(raw: &Value) -> Option<f32> {
    let r = match raw {
        Value::Integer(i) => *i as f64,
        Value::Number(n) => *n,
        _ => return None,
    };
    (r.is_finite() && r != 0.0 && r.abs() <= MAX_GEAR_RATIO).then_some(r as f32)
}

impl LuaScriptRuntime {
    /// Attaches (or clears) the client's gearbox access behind the gearbox functions.
    pub fn set_gearbox_host(&self, host: Option<Arc<dyn VehicleGearboxHost>>) {
        self.bridge.lock_recover().gearbox = host;
    }

    /// Installs the gearbox functions (client only) for a resource.
    pub(crate) fn install_gearbox(&self, globals: &Table, lua: &Lua) -> mlua::Result<()> {
        type Bridge = Arc<std::sync::Mutex<BridgeState>>;
        // The vehicle's handle and the gearbox access, or `None` without either.
        fn resolve(bridge: &Bridge, raw: &Value) -> Option<([u64; 2], Arc<dyn VehicleGearboxHost>)> {
            let br = bridge.lock_recover();
            let host = br.gearbox.clone()?;
            Some((vehicle_handle(&br, raw)?, host))
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetVehicleGear",
                lua.create_function(move |_, raw: Value| {
                    Ok(resolve(&bridge, &raw)
                        .and_then(|(v, host)| host.read(v))
                        .map(|s| i64::from(s.gear)))
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetVehicleNextGear",
                lua.create_function(move |_, raw: Value| {
                    Ok(resolve(&bridge, &raw)
                        .and_then(|(v, host)| host.read(v))
                        .map(|s| i64::from(s.next_gear)))
                })?,
            )?;
        }
        {
            // The dashboard shows the gear the car is in; FiveM gives it as a float.
            let bridge = self.bridge.clone();
            globals.set(
                "GetVehicleDashboardCurrentGear",
                lua.create_function(move |_, raw: Value| {
                    Ok(resolve(&bridge, &raw)
                        .and_then(|(v, host)| host.read(v))
                        .map(|s| f64::from(s.gear)))
                })?,
            )?;
        }
        for (name, next) in [("SetVehicleCurrentGear", false), ("SetVehicleNextGear", true)] {
            let bridge = self.bridge.clone();
            globals.set(
                name,
                lua.create_function(move |_, (raw, gear): (Value, Value)| {
                    let Some(gear) = gear_arg(&gear) else {
                        return Ok(false);
                    };
                    Ok(resolve(&bridge, &raw).is_some_and(|(v, host)| {
                        if next {
                            host.set_next_gear(v, gear)
                        } else {
                            host.set_current_gear(v, gear)
                        }
                    }))
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetVehicleHighGear",
                lua.create_function(move |_, raw: Value| {
                    Ok(resolve(&bridge, &raw)
                        .and_then(|(v, host)| host.read(v))
                        .map(|s| i64::from(s.high_gear)))
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "GetVehicleGearRatio",
                lua.create_function(move |_, (raw, gear): (Value, Value)| {
                    let Some(gear) = gear_arg(&gear) else {
                        return Ok(None);
                    };
                    Ok(resolve(&bridge, &raw)
                        .and_then(|(v, host)| host.read(v))
                        .and_then(|s| s.ratios.get(gear as usize).copied())
                        .map(f64::from))
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "SetVehicleGear",
                lua.create_function(move |_, (raw, gear): (Value, Value)| {
                    let Some(gear) = gear_arg(&gear) else {
                        return Ok(false);
                    };
                    Ok(resolve(&bridge, &raw).is_some_and(|(v, host)| host.set_gear(v, gear)))
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "SetVehicleHighGear",
                lua.create_function(move |_, (raw, gear): (Value, Value)| {
                    let Some(gear) = gear_arg(&gear) else {
                        return Ok(false);
                    };
                    Ok(resolve(&bridge, &raw)
                        .is_some_and(|(v, host)| host.set_high_gear(v, gear)))
                })?,
            )?;
        }
        {
            let bridge = self.bridge.clone();
            globals.set(
                "SetVehicleGearRatio",
                lua.create_function(move |_, (raw, gear, ratio): (Value, Value, Value)| {
                    let (Some(gear), Some(ratio)) = (gear_arg(&gear), ratio_arg(&ratio)) else {
                        return Ok(false);
                    };
                    Ok(resolve(&bridge, &raw)
                        .is_some_and(|(v, host)| host.set_gear_ratio(v, gear, ratio)))
                })?,
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gears_are_whole_numbers_from_zero() {
        assert_eq!(gear_arg(&Value::Integer(0)), Some(0));
        assert_eq!(gear_arg(&Value::Integer(5)), Some(5));
        assert_eq!(gear_arg(&Value::Number(3.0)), Some(3));
        assert_eq!(gear_arg(&Value::Number(2.5)), None);
        assert_eq!(gear_arg(&Value::Integer(-1)), None);
        assert_eq!(gear_arg(&Value::Number(f64::NAN)), None);
        assert_eq!(gear_arg(&Value::Nil), None);
    }

    #[test]
    fn ratios_are_finite_non_zero_and_bounded() {
        assert_eq!(ratio_arg(&Value::Number(3.5)), Some(3.5));
        assert_eq!(ratio_arg(&Value::Number(-3.2)), Some(-3.2));
        assert_eq!(ratio_arg(&Value::Integer(2)), Some(2.0));
        assert_eq!(ratio_arg(&Value::Number(0.0)), None);
        assert_eq!(ratio_arg(&Value::Number(101.0)), None);
        assert_eq!(ratio_arg(&Value::Number(f64::INFINITY)), None);
        assert_eq!(ratio_arg(&Value::Number(f64::NAN)), None);
        assert_eq!(ratio_arg(&Value::Nil), None);
    }
}
