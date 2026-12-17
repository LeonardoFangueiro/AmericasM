//! Lua globals for FiveM-style controls and common pure helpers.
//!
//! Shared: `GetDistanceBetweenCoords`, `Vdist`, `Vdist2`, `GetHeadingFromVector_2d`,
//! `GetGameTimer`. Client: `IsControlPressed`, `IsControlJustPressed` (the numeric form, the
//! older `IsControlJustPressed("E")` string form still works), `IsControlJustReleased`,
//! `IsControlReleased`, the `IsDisabledControl*` reads, `GetControlNormal`,
//! `GetDisabledControlNormal`, `DisableControlAction`, `EnableControlAction`,
//! `DisableAllControlActions`, `IsInputDisabled`, `IsUsingKeyboard`, `GetFrameTime`,
//! `GetFrameCount`. The state behind them is [`crate::controls::ControlState`].

use std::sync::{Arc, Mutex, MutexGuard};

use americasm_scripting::ScriptSide;
use mlua::{Function, Lua, Value};

use crate::controls::{
    ControlState, RawKeyRead, distance, distance2, game_timer_ms, heading_from_vector_2d, key_name_vk,
};

pub type SharedControls = Arc<Mutex<ControlState>>;

fn lock(s: &SharedControls) -> MutexGuard<'_, ControlState> {
    s.lock().unwrap_or_else(|p| p.into_inner())
}

/// A Lua number as a control id (`38`, `38.0`), `None` for anything else.
fn int_arg(v: &Value) -> Option<i64> {
    match v {
        Value::Integer(i) => Some(*i),
        Value::Number(n) if n.is_finite() && n.fract() == 0.0 => Some(*n as i64),
        _ => None,
    }
}

fn num(v: &Value) -> f64 {
    match v {
        Value::Integer(i) => *i as f64,
        Value::Number(n) => *n,
        _ => 0.0,
    }
}

fn truthy(v: &Value) -> bool {
    !matches!(v, Value::Nil | Value::Boolean(false))
}

/// Installs the globals into one resource VM. Client controls go in only on the client side.
pub fn install(lua: &Lua, side: ScriptSide, controls: &SharedControls) -> mlua::Result<()> {
    let g = lua.globals();

    g.set(
        "GetDistanceBetweenCoords",
        lua.create_function(
            |_, (x1, y1, z1, x2, y2, z2, use_z): (Value, Value, Value, Value, Value, Value, Value)| {
                Ok(distance(
                    [num(&x1), num(&y1), num(&z1)],
                    [num(&x2), num(&y2), num(&z2)],
                    truthy(&use_z),
                ))
            },
        )?,
    )?;
    g.set(
        "Vdist",
        lua.create_function(
            |_, (x1, y1, z1, x2, y2, z2): (f64, f64, f64, f64, f64, f64)| {
                Ok(distance([x1, y1, z1], [x2, y2, z2], true))
            },
        )?,
    )?;
    g.set(
        "Vdist2",
        lua.create_function(
            |_, (x1, y1, z1, x2, y2, z2): (f64, f64, f64, f64, f64, f64)| {
                Ok(distance2([x1, y1, z1], [x2, y2, z2], true))
            },
        )?,
    )?;
    g.set(
        "GetHeadingFromVector_2d",
        lua.create_function(|_, (dx, dy): (f64, f64)| Ok(heading_from_vector_2d(dx, dy)))?,
    )?;
    g.set(
        "GetGameTimer",
        lua.create_function(|_, ()| Ok(game_timer_ms()))?,
    )?;

    if side != ScriptSide::Client {
        return Ok(());
    }

    type Read = fn(&mut ControlState, i64) -> bool;
    let reads: [(&str, Read); 7] = [
        ("IsControlPressed", ControlState::pressed),
        ("IsControlJustReleased", ControlState::just_released),
        ("IsControlReleased", |s, id| !s.pressed(id)),
        ("IsDisabledControlPressed", ControlState::raw_pressed),
        (
            "IsDisabledControlJustPressed",
            ControlState::raw_just_pressed,
        ),
        (
            "IsDisabledControlJustReleased",
            ControlState::raw_just_released,
        ),
        ("IsDisabledControlReleased", |s, id| !s.raw_pressed(id)),
    ];
    for (name, read) in reads {
        let c = controls.clone();
        g.set(
            name,
            lua.create_function(move |_, (_group, control): (Value, Value)| {
                Ok(int_arg(&control).is_some_and(|id| read(&mut lock(&c), id)))
            })?,
        )?;
    }

    // `IsControlJustPressed(group, control)`, or the older `IsControlJustPressed("E")`.
    {
        let c = controls.clone();
        let older: Option<Function> = g.get("IsControlJustPressed").ok();
        g.set(
            "IsControlJustPressed",
            lua.create_function(move |_, (first, control): (Value, Value)| {
                if let Value::String(name) = &first {
                    let name = name.to_string_lossy();
                    let by_older = match &older {
                        Some(f) => f.call::<bool>(name.clone()).unwrap_or(false),
                        None => false,
                    };
                    let by_key = key_name_vk(&name).is_some_and(|vk| lock(&c).key_just_pressed(vk));
                    return Ok(by_older || by_key);
                }
                Ok(int_arg(&control).is_some_and(|id| lock(&c).just_pressed(id)))
            })?,
        )?;
    }

    for (name, raw) in [
        ("GetControlNormal", false),
        ("GetDisabledControlNormal", true),
    ] {
        let c = controls.clone();
        g.set(
            name,
            lua.create_function(move |_, (_group, control): (Value, Value)| {
                Ok(int_arg(&control).map_or(0.0, |id| {
                    let mut s = lock(&c);
                    f64::from(if raw { s.raw_normal(id) } else { s.normal(id) })
                }))
            })?,
        )?;
    }

    {
        let c = controls.clone();
        g.set(
            "DisableControlAction",
            lua.create_function(
                move |_, (_group, control, disable): (Value, Value, Value)| {
                    if let Some(id) = int_arg(&control) {
                        // FiveM semantics: `DisableControlAction(g, c, false)` re-enables / does
                        // not disable; `true` or omitted (`nil`) disables for this tick.
                        if matches!(disable, Value::Boolean(false)) {
                            lock(&c).enable(id);
                        } else {
                            lock(&c).disable(id);
                        }
                    }
                    Ok(())
                },
            )?,
        )?;
    }
    {
        let c = controls.clone();
        g.set(
            "EnableControlAction",
            lua.create_function(move |_, (_group, control, enable): (Value, Value, Value)| {
                if let Some(id) = int_arg(&control) {
                    // `EnableControlAction(g, c, false)` disables, as the flag says.
                    if matches!(enable, Value::Boolean(false)) {
                        lock(&c).disable(id);
                    } else {
                        lock(&c).enable(id);
                    }
                }
                Ok(())
            })?,
        )?;
    }
    {
        let c = controls.clone();
        g.set(
            "DisableAllControlActions",
            lua.create_function(move |_, _group: Value| {
                lock(&c).disable_all();
                Ok(())
            })?,
        )?;
    }
    // Raw keys by Windows virtual key code (FiveM's `IS_RAW_KEY_*`).
    for (name, what, honor) in [
        ("IsRawKeyDown", RawKeyRead::Down, true),
        ("IsRawKeyUp", RawKeyRead::Up, true),
        ("IsRawKeyPressed", RawKeyRead::Pressed, true),
        ("IsRawKeyReleased", RawKeyRead::Released, true),
        ("IsDisabledRawKeyDown", RawKeyRead::Down, false),
        ("IsDisabledRawKeyUp", RawKeyRead::Up, false),
        ("IsDisabledRawKeyPressed", RawKeyRead::Pressed, false),
        ("IsDisabledRawKeyReleased", RawKeyRead::Released, false),
    ] {
        let c = controls.clone();
        g.set(
            name,
            lua.create_function(move |_, vk: Value| {
                Ok(int_arg(&vk).map_or(what == RawKeyRead::Up, |v| {
                    lock(&c).raw_key(v, what, honor)
                }))
            })?,
        )?;
    }
    {
        let c = controls.clone();
        g.set(
            "DisableRawKeyThisFrame",
            lua.create_function(move |_, vk: Value| {
                Ok(int_arg(&vk).is_some_and(|v| lock(&c).disable_raw_key(v)))
            })?,
        )?;
    }
    for name in ["IsInputDisabled", "IsUsingKeyboard"] {
        let c = controls.clone();
        g.set(
            name,
            lua.create_function(move |_, _pad: Value| Ok(lock(&c).using_keyboard()))?,
        )?;
    }
    {
        let c = controls.clone();
        g.set(
            "GetFrameTime",
            lua.create_function(move |_, ()| Ok(f64::from(lock(&c).tick_secs())))?,
        )?;
    }
    {
        let c = controls.clone();
        g.set(
            "GetFrameCount",
            lua.create_function(move |_, ()| Ok(lock(&c).frame_count() as i64))?,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controls::ControlFrame;
    use std::time::{Duration, Instant};

    fn vm(side: ScriptSide) -> (Lua, SharedControls) {
        let lua = Lua::new();
        let c: SharedControls = Arc::new(Mutex::new(ControlState::default()));
        install(&lua, side, &c).unwrap();
        (lua, c)
    }

    #[test]
    fn controls_from_lua() {
        let (lua, c) = vm(ScriptSide::Client);
        let t0 = Instant::now();
        {
            let mut s = lock(&c);
            let mut f = ControlFrame::default();
            f.set_key(0x45);
            f.set_key(0x51);
            s.feed(&f);
            s.begin_tick(t0);
        }
        let ok: bool = lua
            .load(
                r#"
                assert(IsControlJustPressed(0, 38) == true)
                assert(IsControlPressed(1, 51) == true)
                assert(IsControlJustPressed("E") == true)
                assert(IsControlJustPressed("G") == false)
                assert(IsControlJustPressed(0, 9999) == false)
                DisableControlAction(0, 44, true)
                assert(IsControlPressed(0, 44) == false)
                assert(IsDisabledControlPressed(0, 44) == true)
                assert(IsDisabledControlJustPressed(0, 44) == true)
                assert(IsControlReleased(0, 44) == true)
                assert(GetControlNormal(0, 38) == 1.0)
                assert(GetDisabledControlNormal(0, 44) == 1.0)
                assert(GetControlNormal(0, 44) == 0.0)
                DisableAllControlActions(0)
                EnableControlAction(0, 38, true)
                assert(IsControlPressed(0, 38) == true)
                assert(IsControlPressed(0, 51) == false)
                assert(IsUsingKeyboard(2) == true and IsInputDisabled(2) == true)
                assert(type(GetFrameTime()) == "number")
                assert(GetFrameCount() == 1)
                return true
                "#,
            )
            .eval()
            .unwrap();
        assert!(ok);
        assert!(lock(&c).block_masks(t0).blocks_vk(0x51));
        {
            let mut s = lock(&c);
            s.feed(&ControlFrame::default());
            s.begin_tick(t0 + Duration::from_millis(50));
        }
        let again: bool = lua
            .load("return IsControlJustPressed(0, 38) or IsControlPressed(0, 38)")
            .eval()
            .unwrap();
        assert!(!again);
    }

    #[test]
    fn raw_keys_read_virtual_keys_and_obey_disable() {
        let (lua, c) = vm(ScriptSide::Client);
        let t0 = Instant::now();
        {
            let mut s = lock(&c);
            let mut f = ControlFrame::default();
            // F (0x46) and Numpad 5 (0x65), which no control uses.
            f.set_key(0x46);
            f.set_key(0x65);
            s.feed(&f);
            s.begin_tick(t0);
        }
        let ok: bool = lua
            .load(
                r#"
                assert(IsRawKeyDown(0x65) == true and IsRawKeyPressed(0x65) == true)
                assert(IsRawKeyUp(0x65) == false and IsRawKeyReleased(0x65) == false)
                assert(IsRawKeyDown(0x47) == false and IsRawKeyUp(0x47) == true)
                assert(DisableRawKeyThisFrame(0x46) == true)
                assert(IsRawKeyDown(0x46) == false and IsRawKeyUp(0x46) == true)
                assert(IsRawKeyPressed(0x46) == false)
                assert(IsDisabledRawKeyDown(0x46) == true and IsDisabledRawKeyPressed(0x46) == true)
                assert(IsDisabledRawKeyUp(0x46) == false)
                assert(DisableRawKeyThisFrame(0) == false and DisableRawKeyThisFrame(300) == false)
                assert(IsRawKeyDown(-1) == false and IsRawKeyUp(999) == true)
                return true
                "#,
            )
            .eval()
            .unwrap();
        assert!(ok);
        {
            let mut s = lock(&c);
            s.feed(&ControlFrame::default());
            s.begin_tick(t0 + Duration::from_millis(20));
        }
        let ok: bool = lua
            .load(
                r#"
                -- The disable lasted one tick; both keys were let go.
                assert(IsRawKeyReleased(0x46) == true and IsRawKeyReleased(0x65) == true)
                assert(IsDisabledRawKeyReleased(0x46) == true)
                assert(IsRawKeyDown(0x46) == false)
                return true
                "#,
            )
            .eval()
            .unwrap();
        assert!(ok);
        // The raw reads need every virtual key polled.
        assert_eq!(crate::controls::polled_vks().len(), 254);
    }

    #[test]
    fn the_string_form_keeps_the_older_function() {
        let lua = Lua::new();
        lua.load("function IsControlJustPressed(name) return name == 'TAB' end")
            .exec()
            .unwrap();
        let c: SharedControls = Arc::new(Mutex::new(ControlState::default()));
        install(&lua, ScriptSide::Client, &c).unwrap();
        let (tab, e): (bool, bool) = lua
            .load("return IsControlJustPressed('TAB'), IsControlJustPressed('E')")
            .eval()
            .unwrap();
        assert!(tab && !e);
    }

    #[test]
    fn helpers_from_lua_on_the_server() {
        let (lua, _) = vm(ScriptSide::Server);
        let ok: bool = lua
            .load(
                r#"
                assert(math.abs(GetDistanceBetweenCoords(0,0,0, 3,4,12, true) - 13) < 1e-9)
                assert(math.abs(GetDistanceBetweenCoords(0,0,0, 3,4,12, false) - 5) < 1e-9)
                assert(math.abs(Vdist(0,0,0, 3,4,12) - 13) < 1e-9)
                assert(math.abs(Vdist2(0,0,0, 1,1,1) - 3) < 1e-9)
                assert(math.abs(GetHeadingFromVector_2d(-1, 0) - 90) < 1e-9)
                assert(math.type(GetGameTimer()) == "integer")
                assert(IsControlPressed == nil)
                return true
                "#,
            )
            .eval()
            .unwrap();
        assert!(ok);
    }

    #[test]
    fn disable_control_action_respects_false_flag() {
        let (lua, c) = vm(ScriptSide::Client);
        let t0 = Instant::now();
        {
            let mut s = lock(&c);
            let mut f = ControlFrame::default();
            f.set_key(0x51); // Q = 44
            f.set_key(0x45); // E = 38 / 51
            s.feed(&f);
            s.begin_tick(t0);
        }
        let ok: bool = lua
            .load(
                r#"
                -- `false` must NOT disable control 44.
                DisableControlAction(0, 44, false)
                assert(IsControlPressed(0, 44) == true)

                -- Disabling 44 then passing `false` re-enables it.
                DisableControlAction(0, 44, true)
                assert(IsControlPressed(0, 44) == false)
                DisableControlAction(0, 44, false)
                assert(IsControlPressed(0, 44) == true)

                -- Omitted 3rd arg still disables defensively.
                DisableControlAction(0, 44)
                assert(IsControlPressed(0, 44) == false)

                -- `DisableControlAction(0, 38, false)` re-enables after `DisableAllControlActions`.
                DisableAllControlActions(0)
                assert(IsControlPressed(0, 38) == false)
                DisableControlAction(0, 38, false)
                assert(IsControlPressed(0, 38) == true)
                return true
                "#,
            )
            .eval()
            .unwrap();
        assert!(ok);
        let masks = lock(&c).block_masks(t0);
        assert!(!masks.blocks_vk(0x45), "E kept enabled by DisableControlAction(0, 38, false)");
        assert!(masks.blocks_vk(0x51), "Q still blocked by DisableAllControlActions");
    }
}
