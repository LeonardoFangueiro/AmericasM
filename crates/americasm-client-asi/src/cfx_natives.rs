//! The client's answers to the FiveM natives of `americasm_script_lua::CFX_HOST_NATIVES`.
//!
//! [`GameCfx::call`] dispatches by name. Each answer reads (or changes) the game's memory or the
//! client's own state; a name this build cannot answer returns `None`, and the script gets the
//! name's default.

use americasm_script_lua::{CfxArg, CfxHost};
use americasm_scripting::ScriptValue;

/// The client's [`CfxHost`].
#[derive(Default)]
pub struct GameCfx;

impl CfxHost for GameCfx {
    fn call(&self, name: &str, args: &[CfxArg]) -> Option<Vec<ScriptValue>> {
        let arg = |i: usize| {
            args.get(i)
                .cloned()
                .unwrap_or(CfxArg::Value(ScriptValue::Null))
        };
        match name {
            "MumbleIsActive" => Some(vec![ScriptValue::Bool(crate::runtime::voice_active())]),
            "MumbleSetActive" => {
                crate::runtime::request_script_voice_active(arg(0).flag());
                Some(vec![])
            }
            "GetCurrentServerEndpoint" => Some(vec![ScriptValue::Str(
                crate::runtime::script_server_endpoint()?,
            )]),
            "SetTextChatEnabled" => {
                crate::overlay_input::set_script_chat_enabled(arg(0).flag());
                Some(vec![ScriptValue::Bool(true)])
            }
            "SetMpGamerTagsVisibleDistance" => {
                crate::overlay_ui::set_script_nametag_distance(arg(0).num()? as f32);
                Some(vec![])
            }
            "GetWorldCoordFromScreenCoord" => {
                let (sx, sy) = (arg(0).num()? as f32, arg(1).num()? as f32);
                let cam = crate::overlay_d3d12::live_camera_snapshot(false)?;
                let (origin, dir) = screen_ray(&cam.view_proj, cam.cam_pos, cam.cam_fwd, sx, sy)?;
                Some(vec![vec3(origin), vec3(dir)])
            }
            "GetNuiCursorPosition" => {
                let (x, y) = cursor_in_game_window()?;
                Some(vec![ScriptValue::Int(x.into()), ScriptValue::Int(y.into())])
            }
            "GetPedDensityMultiplier" => density(PED_DENSITY),
            "GetScenarioPedDensityMultiplier" => density(SCENARIO_PED_DENSITY),
            "GetRandomVehicleDensityMultiplier" => density(RANDOM_VEHICLE_DENSITY),
            "GetParkedVehicleDensityMultiplier" => density(PARKED_VEHICLE_DENSITY),
            "GetAmbientVehicleRangeMultiplier" => density(AMBIENT_VEHICLE_RANGE),
            "GetTimecycleModifierStrength" => density(TIMECYCLE_STRENGTH),
            "GetVehicleDensityMultiplier" => {
                // `SET_VEHICLE_DENSITY_MULTIPLIER_THIS_FRAME` lowers both of these.
                let random = read_game_f32(RANDOM_VEHICLE_DENSITY)?;
                let parked = read_game_f32(PARKED_VEHICLE_DENSITY)?;
                Some(vec![ScriptValue::Float(f64::from(random.min(parked)))])
            }
            "GetVehicleTypeRaw" => vehicle_read(&arg(0), |m, _, _, veh| {
                m.u8(veh + cv::VEHICLE_TYPE)
                    .map(|t| ScriptValue::Int(t.into()))
            }),
            "GetVehicleNumberOfWheels" => vehicle_read(&arg(0), |m, t, _, veh| {
                cv::wheels(m, t, veh).map(|w| ScriptValue::Int(w.len() as i64))
            }),
            "GetVehicleWheelHealth" => {
                let i = arg(1).int()?;
                vehicle_read(&arg(0), |m, t, _, veh| {
                    cv::tyre_health(m, cv::wheel(m, t, veh, i)?).map(float)
                })
            }
            "GetVehicleWheelSteeringAngle" => wheel_f32(&arg(0), arg(1).int()?, cv::WHEEL_STEER),
            "GetVehicleWheelTireColliderSize" => {
                wheel_f32(&arg(0), arg(1).int()?, cv::WHEEL_RADIUS)
            }
            "GetVehicleWheelFlags" => {
                let i = arg(1).int()?;
                vehicle_read(&arg(0), |m, t, _, veh| {
                    let w = cv::wheel(m, t, veh, i)?;
                    m.u32(w + cv::WHEEL_FLAGS)
                        .map(|f| ScriptValue::Int(f.into()))
                })
            }
            "GetVehicleTopSpeedModifier" => {
                comp_f32(&arg(0), cv::SLOT_PHYSICAL, cv::TOP_SPEED_MODIFIER)
            }
            "GetVehicleCheatPowerIncrease" => {
                comp_f32(&arg(0), cv::SLOT_CHEAT_POWER, cv::CHEAT_POWER)
            }
            "IsVehicleAlarmSet" => vehicle_read(&arg(0), |m, t, _, veh| {
                let comp = cv::comp_in_slot(m, t, veh, cv::SLOT_ALARM)?;
                m.u32(comp + cv::ALARM_BITS)
                    .map(|b| ScriptValue::Bool(b & 1 != 0))
            }),
            "GetVehicleIndicatorLights" => vehicle_read(&arg(0), |_, _, a, veh| {
                use americasm_proto::sync::vehicle_flags::{INDICATOR_LEFT, INDICATOR_RIGHT};
                // SAFETY: the script tick thread, with the live vehicle under the script lock.
                let flags =
                    unsafe { crate::world_sync::read_vehicle_light_keys(a.base, &a.cv, veh) }?;
                let mut out = 0;
                if flags & INDICATOR_LEFT != 0 {
                    out |= 1;
                }
                if flags & INDICATOR_RIGHT != 0 {
                    out |= 2;
                }
                Some(ScriptValue::Int(out))
            }),
            _ => None,
        }
    }
}

use crate::cfx_vehicle::{self as cv, CompTables, GameMem, Mem, VehicleAccess};

fn float(v: f32) -> ScriptValue {
    ScriptValue::Float(f64::from(v))
}

/// One value read from the vehicle given as argument `a`.
fn vehicle_read(
    a: &CfxArg,
    f: impl FnOnce(&GameMem, CompTables, &VehicleAccess, usize) -> Option<ScriptValue>,
) -> Option<Vec<ScriptValue>> {
    cv::with_vehicle(a.entity()?, f).map(|v| vec![v])
}

/// A finite `f32` at `off` in the component in `slot` of the vehicle given as argument `a`.
fn comp_f32(a: &CfxArg, slot: usize, off: usize) -> Option<Vec<ScriptValue>> {
    vehicle_read(a, |m, t, _, veh| {
        cv::finite(m.f32(cv::comp_in_slot(m, t, veh, slot)? + off)).map(float)
    })
}

/// A finite `f32` at `off` in wheel `index` of the vehicle given as argument `a`.
fn wheel_f32(a: &CfxArg, index: i64, off: usize) -> Option<Vec<ScriptValue>> {
    vehicle_read(a, |m, t, _, veh| {
        cv::finite(m.f32(cv::wheel(m, t, veh, index)? + off)).map(float)
    })
}

/// The game's base address, set once the client attached to the game.
static GAME_BASE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Records the game's base address for the reads below.
pub fn set_game_base(base: usize) {
    GAME_BASE.store(base, std::sync::atomic::Ordering::Relaxed);
}

/// A game global found through the one instruction of a small game function that reads or
/// writes it: `rva` is the instruction, `opcode` its first four bytes, and a 32-bit offset from
/// the end of the 8-byte instruction follows. On another build the bytes differ and nothing is
/// read.
#[derive(Clone, Copy, Debug)]
pub struct RipGlobal {
    pub rva: usize,
    pub opcode: [u8; 4],
}

/// `vmovss [rip+x], xmm0`.
const STORE_XMM0: [u8; 4] = [0xc5, 0xfa, 0x11, 0x05];
/// `vmovss xmm1, [rip+x]`.
const LOAD_XMM1: [u8; 4] = [0xc5, 0xfa, 0x10, 0x0d];

/// The ped density multiplier, written by the setter behind
/// `SET_PED_DENSITY_MULTIPLIER_THIS_FRAME` (0x20E10293D13ADD21).
pub const PED_DENSITY: RipGlobal = RipGlobal {
    rva: 0x3B6_D4F0,
    opcode: STORE_XMM0,
};
/// `SET_SCENARIO_PED_DENSITY_MULTIPLIER_THIS_FRAME` (0x5E3FC76785AA9EBC) keeps the lowest.
pub const SCENARIO_PED_DENSITY: RipGlobal = RipGlobal {
    rva: 0x3B6_D520,
    opcode: LOAD_XMM1,
};
/// `SET_RANDOM_VEHICLE_DENSITY_MULTIPLIER_THIS_FRAME` (0x6F1E15F3E06E2BBB) keeps the lowest.
pub const RANDOM_VEHICLE_DENSITY: RipGlobal = RipGlobal {
    rva: 0x95_C720,
    opcode: LOAD_XMM1,
};
/// `SET_PARKED_VEHICLE_DENSITY_MULTIPLIER_THIS_FRAME` (0xC729E2B501205689) keeps the lowest.
pub const PARKED_VEHICLE_DENSITY: RipGlobal = RipGlobal {
    rva: 0x95_C760,
    opcode: LOAD_XMM1,
};
/// `SET_AMBIENT_VEHICLE_RANGE_MULTIPLIER_THIS_FRAME` (0xFA3FF61B2CBDA50C).
pub const AMBIENT_VEHICLE_RANGE: RipGlobal = RipGlobal {
    rva: 0x310_9200,
    opcode: STORE_XMM0,
};

/// The timecycle modifier's strength, written by the setter behind
/// `SET_TIMECYCLE_MODIFIER_STRENGTH` (0x3AB3C0C80248B363); the modifier index is the `i32` just
/// before it (`GET_TIMECYCLE_MODIFIER_INDEX` reads it).
pub const TIMECYCLE_STRENGTH: RipGlobal = RipGlobal {
    rva: 0x3C2_3670,
    opcode: STORE_XMM0,
};

/// The global's RVA from the instruction's 8 bytes, or `None` when they are not `g.opcode`.
pub fn rip_target(g: RipGlobal, insn: [u8; 8]) -> Option<usize> {
    if insn[..4] != g.opcode {
        return None;
    }
    let rel = i32::from_le_bytes([insn[4], insn[5], insn[6], insn[7]]);
    (g.rva as i64 + 8 + i64::from(rel)).try_into().ok()
}

/// The `f32` at global `g` in the running game, when the bytes match and the value is finite.
fn read_game_f32(g: RipGlobal) -> Option<f32> {
    use crate::discovery::is_readable_range;
    let base = GAME_BASE.load(std::sync::atomic::Ordering::Relaxed);
    if base == 0 || !is_readable_range(base + g.rva, 8) {
        return None;
    }
    // SAFETY: 8 readable bytes of the game's code.
    let insn = unsafe { ((base + g.rva) as *const [u8; 8]).read_unaligned() };
    let at = base + rip_target(g, insn)?;
    if !is_readable_range(at, 4) {
        return None;
    }
    // SAFETY: 4 readable bytes; the game writes this float on the same thread.
    let v = unsafe { (at as *const f32).read_unaligned() };
    v.is_finite().then_some(v)
}

fn density(g: RipGlobal) -> Option<Vec<ScriptValue>> {
    Some(vec![ScriptValue::Float(f64::from(read_game_f32(g)?))])
}

/// The mouse cursor in the game window's client area, in pixels (the NUI pages cover it).
#[cfg(windows)]
fn cursor_in_game_window() -> Option<(i32, i32)> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let hwnd = crate::overlay_d3d12::captured_game_hwnd();
    if hwnd == 0 {
        return None;
    }
    let mut p = POINT { x: 0, y: 0 };
    // SAFETY: plain Win32 queries on the game's window.
    let ok = unsafe {
        GetCursorPos(&mut p) != 0 && ScreenToClient(hwnd as *mut core::ffi::c_void, &mut p) != 0
    };
    ok.then_some((p.x, p.y))
}

#[cfg(not(windows))]
fn cursor_in_game_window() -> Option<(i32, i32)> {
    None
}

/// A `vector3` for a script.
fn vec3(v: [f32; 3]) -> ScriptValue {
    ScriptValue::Array(
        v.iter()
            .map(|c| ScriptValue::Float(f64::from(*c)))
            .collect(),
    )
}

/// The inverse of a 4x4 matrix, or `None` when it has none.
fn invert4(m: &[[f32; 4]; 4]) -> Option<[[f32; 4]; 4]> {
    let mut a = [[0f64; 8]; 4];
    for r in 0..4 {
        for c in 0..4 {
            a[r][c] = f64::from(m[r][c]);
        }
        a[r][4 + r] = 1.0;
    }
    for col in 0..4 {
        let pivot = (col..4).max_by(|&x, &y| a[x][col].abs().total_cmp(&a[y][col].abs()))?;
        if a[pivot][col].abs() < 1e-12 {
            return None;
        }
        a.swap(col, pivot);
        let p = a[col][col];
        for v in &mut a[col] {
            *v /= p;
        }
        for r in 0..4 {
            if r != col {
                let f = a[r][col];
                if f != 0.0 {
                    let row = a[col];
                    for (v, rv) in a[r].iter_mut().zip(row) {
                        *v -= f * rv;
                    }
                }
            }
        }
    }
    let mut out = [[0f32; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            out[r][c] = a[r][4 + c] as f32;
        }
    }
    Some(out)
}

/// `GetWorldCoordFromScreenCoord(x, y)`: the camera position and the unit direction through
/// screen point `(x, y)` (0..1, top left 0,0) for the camera's `view_proj` (row vectors, as
/// `overlay_d3d12::world_to_screen` uses it).
fn screen_ray(
    view_proj: &[[f32; 4]; 4],
    cam_pos: [f32; 3],
    cam_fwd: [f32; 3],
    sx: f32,
    sy: f32,
) -> Option<([f32; 3], [f32; 3])> {
    if !sx.is_finite() || !sy.is_finite() {
        return None;
    }
    let inv = invert4(view_proj)?;
    let (nx, ny) = (sx * 2.0 - 1.0, 1.0 - sy * 2.0);
    // A point in front of the camera: try depths until one unprojects to a finite point
    // (reversed and infinite depth ranges put one end at infinity).
    for nz in [0.5f32, 0.9, 0.1, 0.99] {
        let clip = [nx, ny, nz, 1.0];
        let mut w = [0f32; 4];
        for (c, wc) in w.iter_mut().enumerate() {
            *wc = (0..4).map(|r| clip[r] * inv[r][c]).sum();
        }
        if !w[3].is_finite() || w[3].abs() < 1e-9 {
            continue;
        }
        let p = [w[0] / w[3], w[1] / w[3], w[2] / w[3]];
        let d = [p[0] - cam_pos[0], p[1] - cam_pos[1], p[2] - cam_pos[2]];
        let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
        if !len.is_finite() || len < 1e-4 {
            continue;
        }
        let mut dir = [d[0] / len, d[1] / len, d[2] / len];
        if dir[0] * cam_fwd[0] + dir[1] * cam_fwd[1] + dir[2] * cam_fwd[2] < 0.0 {
            dir = [-dir[0], -dir[1], -dir[2]];
        }
        return Some((cam_pos, dir));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A camera at (1, 2, 3) looking down +Y with a 90 degree view (row-vector view * proj).
    fn camera() -> [[f32; 4]; 4] {
        // View: world (x, y, z) -> view (x - 1, z - 3, y - 2) (view z is the depth).
        let view = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [-1.0, -3.0, -2.0, 1.0],
        ];
        // Perspective, depth 0..1 over near 0.1 .. far 1000, w = view z.
        let (n, f) = (0.1f32, 1000.0f32);
        let proj = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, f / (f - n), 1.0],
            [0.0, 0.0, -n * f / (f - n), 0.0],
        ];
        let mut m = [[0f32; 4]; 4];
        for r in 0..4 {
            for c in 0..4 {
                m[r][c] = (0..4).map(|k| view[r][k] * proj[k][c]).sum();
            }
        }
        m
    }

    #[test]
    fn the_screen_centre_looks_down_the_camera_and_points_project_back() {
        let m = camera();
        let (o, d) = screen_ray(&m, [1.0, 2.0, 3.0], [0.0, 1.0, 0.0], 0.5, 0.5).unwrap();
        assert_eq!(o, [1.0, 2.0, 3.0]);
        assert!(
            (d[1] - 1.0).abs() < 1e-4 && d[0].abs() < 1e-4 && d[2].abs() < 1e-4,
            "{d:?}"
        );
        // A point 10 m along the ray through (0.75, 0.25) projects back to (0.75, 0.25).
        let (o, d) = screen_ray(&m, [1.0, 2.0, 3.0], [0.0, 1.0, 0.0], 0.75, 0.25).unwrap();
        let p = [o[0] + d[0] * 10.0, o[1] + d[1] * 10.0, o[2] + d[2] * 10.0];
        let (sx, sy, _) = crate::overlay_d3d12::world_to_screen(p, &m, 1.0, 1.0).unwrap();
        assert!(
            (sx - 0.75).abs() < 1e-3 && (sy - 0.25).abs() < 1e-3,
            "{sx} {sy}"
        );
    }

    /// The bytes of build 1.0.2.1 point at the density globals the decompiler shows.
    #[test]
    fn density_globals_resolve_from_the_game_bytes() {
        let at = |g, b: [u8; 8]| rip_target(g, b);
        let store = |r: [u8; 4]| [0xc5, 0xfa, 0x11, 0x05, r[0], r[1], r[2], r[3]];
        let load = |r: [u8; 4]| [0xc5, 0xfa, 0x10, 0x0d, r[0], r[1], r[2], r[3]];
        assert_eq!(
            at(PED_DENSITY, store([0x88, 0x83, 0x26, 0x03])),
            Some(0x6DD_5880)
        );
        assert_eq!(
            at(SCENARIO_PED_DENSITY, load([0x64, 0x83, 0x26, 0x03])),
            Some(0x6DD_588C)
        );
        assert_eq!(
            at(RANDOM_VEHICLE_DENSITY, load([0xec, 0xb5, 0xb4, 0x09])),
            Some(0xA4A_7D14)
        );
        assert_eq!(
            at(PARKED_VEHICLE_DENSITY, load([0xb8, 0xb5, 0xb4, 0x09])),
            Some(0xA4A_7D20)
        );
        assert_eq!(
            at(AMBIENT_VEHICLE_RANGE, store([0x14, 0xeb, 0x39, 0x07])),
            Some(0xA4A_7D1C)
        );
        assert_eq!(
            at(TIMECYCLE_STRENGTH, store([0x90, 0x84, 0xf2, 0x06])),
            Some(0xAB4_BB08)
        );
        // Other bytes (another build) read nothing.
        assert_eq!(at(PED_DENSITY, load([0x88, 0x83, 0x26, 0x03])), None);
    }

    #[test]
    fn a_flat_matrix_gives_no_ray() {
        assert!(screen_ray(&[[0.0; 4]; 4], [0.0; 3], [0.0, 1.0, 0.0], 0.5, 0.5).is_none());
        assert!(
            invert4(&[
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [0.0, 0.0, 0.0, 1.0]
            ])
            .is_some()
        );
    }
}
