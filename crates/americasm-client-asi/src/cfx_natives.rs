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
        let arg = |i: usize| args.get(i).cloned().unwrap_or(CfxArg::Value(ScriptValue::Null));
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
            _ => None,
        }
    }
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
    ScriptValue::Array(v.iter().map(|c| ScriptValue::Float(f64::from(*c))).collect())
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
        assert!((d[1] - 1.0).abs() < 1e-4 && d[0].abs() < 1e-4 && d[2].abs() < 1e-4, "{d:?}");
        // A point 10 m along the ray through (0.75, 0.25) projects back to (0.75, 0.25).
        let (o, d) = screen_ray(&m, [1.0, 2.0, 3.0], [0.0, 1.0, 0.0], 0.75, 0.25).unwrap();
        let p = [o[0] + d[0] * 10.0, o[1] + d[1] * 10.0, o[2] + d[2] * 10.0];
        let (sx, sy, _) = crate::overlay_d3d12::world_to_screen(p, &m, 1.0, 1.0).unwrap();
        assert!((sx - 0.75).abs() < 1e-3 && (sy - 0.25).abs() < 1e-3, "{sx} {sy}");
    }

    #[test]
    fn a_flat_matrix_gives_no_ray() {
        assert!(screen_ray(&[[0.0; 4]; 4], [0.0; 3], [0.0, 1.0, 0.0], 0.5, 0.5).is_none());
        assert!(invert4(&[[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]]).is_some());
    }
}
