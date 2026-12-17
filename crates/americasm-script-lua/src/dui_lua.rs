//! DUI natives for client scripts: `CreateDui`, `DestroyDui`, `SetDuiUrl`,
//! `SendDuiMessage`, `IsDuiAvailable`, `GetDuiHandle`, `CreateRuntimeTxd`,
//! `CreateRuntimeTextureFromDuiHandle` and `DrawSprite` for a DUI texture; plus the AmericasM
//! extension `SetDuiWorldQuad` / `ClearDuiWorldQuad` to show a DUI on a surface in the world.
//! `SendDuiMouseMove` / `Down` / `Up` / `Wheel` drive the page with the mouse, and
//! `DrawSpritePoly` shows a DUI texture on two world triangles that make up a quad.
//!
//! A DUI is a page in the NUI host drawn at its own size and placed where the script shows it
//! (see `americasm_nui::dui`). Pages come from resources (`nui://res/path` or the NUI host's own
//! `https://americasm-nui.local/res/path`); other sites are refused.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use americasm_scripting::DuiOp;
use americasm_scripting::host::DuiMouse;
use mlua::{Lua, Table};

use crate::{LockRecover, LuaScriptRuntime, MAX_PENDING_OPS};

/// The NUI host's origin (`americasm_nui::VIRTUAL_HOST_ORIGIN`).
const NUI_ORIGIN: &str = "https://americasm-nui.local";
/// DUIs one resource may have at once.
pub(crate) const MAX_DUIS_PER_RESOURCE: usize = 16;
/// Runtime DUI texture aliases (`(txd, txn)`) one resource may hold at once.
pub(crate) const MAX_DUI_TEXTURES_PER_RESOURCE: usize = 64;
/// Maximum byte length of a `txd` or `txn` name in `CreateRuntimeTextureFromDuiHandle`.
pub(crate) const MAX_DUI_TEXTURE_KEY_LEN: usize = 128;
/// Largest DUI side, in CSS pixels.
const MAX_SIDE: u32 = 2048;
/// Longest DUI message, in bytes.
const MAX_MESSAGE: usize = 64 * 1024;

static NEXT_DUI: AtomicU32 = AtomicU32::new(1);

/// The NUI host URL of a DUI page, or `None` for a page that is not a resource's.
///
/// Mirrors `americasm_nui::security::validate_nui_url` so no URL accepted here is later rejected
/// by `NuiManager::send_dui_cmd` (which would otherwise leak one of the 256 global DUI slots).
pub(crate) fn dui_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.contains('\0') || raw.contains('@') || raw.chars().any(|c| (c as u32) < 0x20) {
        return None;
    }
    let path = raw
        .strip_prefix("nui://")
        .or_else(|| raw.strip_prefix(&format!("{NUI_ORIGIN}/")))?;
    if path.is_empty()
        || path.len() > 512
        || path.contains('\\')
        || !path
            .bytes()
            .all(|c| c.is_ascii_graphic() && !matches!(c, b'"' | b'<' | b'>' | b'`'))
    {
        return None;
    }
    let path_only = path.split(['?', '#']).next().unwrap_or("");
    let lower = path_only.to_ascii_lowercase();
    if lower.contains("%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
        || lower.contains("%00")
    {
        return None;
    }
    let (resource, rel) = path_only.split_once('/')?;
    if resource.is_empty()
        || resource.len() > 64
        || !resource
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    if rel.is_empty() || rel.contains(':') {
        return None;
    }
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
    }
    Some(format!("{NUI_ORIGIN}/{path}"))
}

/// The DUI id in a `GetDuiHandle` string (`dui:<id>`).
pub(crate) fn handle_id(handle: &str) -> Option<u32> {
    handle.strip_prefix("dui:")?.parse().ok()
}

/// What the DUI natives of one resource remember: their DUIs and the runtime textures bound to them.
#[derive(Default)]
pub(crate) struct DuiState {
    duis: Vec<u32>,
    /// `(txd, txn)` -> DUI id, from `CreateRuntimeTextureFromDuiHandle`.
    textures: HashMap<(String, String), u32>,
    /// The last unmatched `DrawSpritePoly` triangle of each DUI texture.
    poly_tris: HashMap<(String, String), PolyTri>,
}

/// One `DrawSpritePoly` triangle: three world points and their texture coordinates.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PolyTri {
    pos: [[f32; 3]; 3],
    uv: [[f32; 2]; 3],
}

/// How far a texture coordinate may be from a page corner and still count as that corner.
const UV_TOLERANCE: f32 = 0.02;

/// The world quad two triangles cover when their texture coordinates together reach the four
/// page corners: ordered (0,0), (1,0), (1,1), (0,1), so a mirrored mesh still shows the page
/// the right way round.
pub(crate) fn poly_quad(a: &PolyTri, b: &PolyTri) -> Option<[[f32; 3]; 4]> {
    let corner = |target: [f32; 2]| {
        a.pos
            .iter()
            .zip(&a.uv)
            .chain(b.pos.iter().zip(&b.uv))
            .find(|(_, uv)| {
                (uv[0] - target[0]).abs() <= UV_TOLERANCE
                    && (uv[1] - target[1]).abs() <= UV_TOLERANCE
            })
            .map(|(p, _)| *p)
    };
    Some([
        corner([0.0, 0.0])?,
        corner([1.0, 0.0])?,
        corner([1.0, 1.0])?,
        corner([0.0, 1.0])?,
    ])
}

/// A DUI argument: the id from `CreateDui`, or its `dui:<id>` handle.
fn dui_arg(v: &mlua::Value) -> Option<u32> {
    match v {
        mlua::Value::Integer(i) => u32::try_from(*i).ok(),
        mlua::Value::Number(n) if n.is_finite() && n.fract() == 0.0 && *n >= 0.0 => {
            u32::try_from(*n as i64).ok()
        }
        mlua::Value::String(s) => {
            let s = s.to_str().ok()?;
            let s = s.trim();
            handle_id(s).or_else(|| s.parse().ok())
        }
        _ => None,
    }
}

/// A mouse button name (`left`, `middle`, `right`; nil = left) as 0, 1, 2.
fn mouse_button(name: Option<&str>) -> Option<u8> {
    match name.map(|n| n.trim().to_ascii_lowercase()).as_deref() {
        None | Some("left") => Some(0),
        Some("middle") => Some(1),
        Some("right") => Some(2),
        _ => None,
    }
}

/// A page pixel value from Lua, or `None` when it is not a finite number.
fn pixels(v: f64) -> Option<i32> {
    v.is_finite().then(|| v.clamp(-1_000_000.0, 1_000_000.0).round() as i32)
}

impl LuaScriptRuntime {
    /// Installs the DUI natives (client only) for `res`.
    pub(crate) fn install_dui(
        &self,
        globals: &Table,
        lua: &Lua,
        res: &Arc<str>,
    ) -> Result<(), mlua::Error> {
        let state = Arc::new(Mutex::new(DuiState::default()));
        let push = {
            let bridge = self.bridge.clone();
            let res = Arc::clone(res);
            move |op: DuiOp| {
                let mut br = bridge.lock_recover();
                if br.dui_ops.len() < MAX_PENDING_OPS * 4 {
                    br.dui_ops.push((Arc::clone(&res), op));
                }
            }
        };
        let owned = {
            let state = Arc::clone(&state);
            move |id: u32| state.lock_recover().duis.contains(&id)
        };
        {
            let state = Arc::clone(&state);
            let push = push.clone();
            globals.set(
                "CreateDui",
                lua.create_function(move |_, (url, w, h): (String, Option<f64>, Option<f64>)| {
                    let Some(url) = dui_url(&url) else {
                        return Err(mlua::Error::RuntimeError(
                            "CreateDui: only resource pages (nui://resource/page.html) can be shown"
                                .into(),
                        ));
                    };
                    let side = |v: Option<f64>, d: u32| {
                        v.filter(|v| v.is_finite() && *v >= 1.0)
                            .map_or(d, |v| (v as u32).min(MAX_SIDE))
                    };
                    let mut st = state.lock_recover();
                    if st.duis.len() >= MAX_DUIS_PER_RESOURCE {
                        return Err(mlua::Error::RuntimeError(format!(
                            "CreateDui: a resource has at most {MAX_DUIS_PER_RESOURCE} DUIs"
                        )));
                    }
                    let id = NEXT_DUI.fetch_add(1, Ordering::Relaxed);
                    st.duis.push(id);
                    drop(st);
                    push(DuiOp::Create {
                        id,
                        url,
                        w: side(w, 1280),
                        h: side(h, 720),
                    });
                    Ok(id)
                })?,
            )?;
        }
        {
            let state = Arc::clone(&state);
            let push = push.clone();
            globals.set(
                "DestroyDui",
                lua.create_function(move |_, id: u32| {
                    let mut st = state.lock_recover();
                    let had = st.duis.contains(&id);
                    st.duis.retain(|d| *d != id);
                    st.textures.retain(|_, d| *d != id);
                    let DuiState {
                        textures,
                        poly_tris,
                        ..
                    } = &mut *st;
                    poly_tris.retain(|k, _| textures.contains_key(k));
                    drop(st);
                    if had {
                        push(DuiOp::Destroy { id });
                    }
                    Ok(())
                })?,
            )?;
        }
        {
            let owned = owned.clone();
            let push = push.clone();
            globals.set(
                "SetDuiUrl",
                lua.create_function(move |_, (id, url): (u32, String)| {
                    if let Some(url) = dui_url(&url).filter(|_| owned(id)) {
                        push(DuiOp::SetUrl { id, url });
                    }
                    Ok(())
                })?,
            )?;
        }
        {
            let owned = owned.clone();
            let push = push.clone();
            globals.set(
                "SendDuiMessage",
                lua.create_function(move |_, (id, json): (u32, String)| {
                    if owned(id) && json.len() <= MAX_MESSAGE {
                        push(DuiOp::Message { id, json });
                    }
                    Ok(())
                })?,
            )?;
        }
        {
            let owned = owned.clone();
            globals.set(
                "IsDuiAvailable",
                lua.create_function(move |_, id: u32| Ok(owned(id)))?,
            )?;
        }
        {
            let owned = owned.clone();
            globals.set(
                "GetDuiHandle",
                lua.create_function(move |_, id: u32| Ok(owned(id).then(|| format!("dui:{id}"))))?,
            )?;
        }
        globals.set(
            "CreateRuntimeTxd",
            lua.create_function(|_, name: String| Ok(name))?,
        )?;
        {
            let state = Arc::clone(&state);
            globals.set(
                "CreateRuntimeTextureFromDuiHandle",
                lua.create_function(move |_, (txd, txn, handle): (String, String, String)| {
                    if txd.is_empty()
                        || txn.is_empty()
                        || txd.len() > MAX_DUI_TEXTURE_KEY_LEN
                        || txn.len() > MAX_DUI_TEXTURE_KEY_LEN
                    {
                        return Err(mlua::Error::RuntimeError(format!(
                            "CreateRuntimeTextureFromDuiHandle: txd/txn must be 1..={MAX_DUI_TEXTURE_KEY_LEN} bytes"
                        )));
                    }
                    let mut st = state.lock_recover();
                    if let Some(id) = handle_id(&handle).filter(|id| st.duis.contains(id)) {
                        let key = (txd, txn.clone());
                        if !st.textures.contains_key(&key)
                            && st.textures.len() >= MAX_DUI_TEXTURES_PER_RESOURCE
                        {
                            return Err(mlua::Error::RuntimeError(format!(
                                "CreateRuntimeTextureFromDuiHandle: a resource has at most {MAX_DUI_TEXTURES_PER_RESOURCE} DUI textures"
                            )));
                        }
                        st.poly_tris.remove(&key);
                        st.textures.insert(key, id);
                    }
                    Ok(txn)
                })?,
            )?;
        }
        {
            let state = Arc::clone(&state);
            let push = push.clone();
            // DrawSprite(txd, txn, x, y, width, height, heading, r, g, b, a). Only DUI
            // textures are drawn here (other sprites are not available yet).
            globals.set(
                "DrawSprite",
                lua.create_function(
                    move |_,
                          (txd, txn, x, y, w, h, heading): (
                        String,
                        String,
                        f32,
                        f32,
                        f32,
                        f32,
                        Option<f32>,
                    )| {
                        let id = state.lock_recover().textures.get(&(txd, txn)).copied();
                        if let Some(id) = id
                            && [x, y, w, h].iter().all(|v| v.is_finite())
                        {
                            push(DuiOp::Sprite {
                                id,
                                rect: [x, y, w, h],
                                heading: heading.filter(|v| v.is_finite()).unwrap_or(0.0),
                            });
                        }
                        Ok(())
                    },
                )?,
            )?;
        }
        {
            let owned = owned.clone();
            let push = push.clone();
            globals.set(
                "SetDuiWorldQuad",
                lua.create_function(move |_, (id, nums): (u32, mlua::Variadic<f32>)| {
                    if !owned(id) || nums.len() != 12 || nums.iter().any(|v| !v.is_finite()) {
                        return Ok(false);
                    }
                    let c = |i: usize| [nums[i * 3], nums[i * 3 + 1], nums[i * 3 + 2]];
                    push(DuiOp::World {
                        id,
                        corners: [c(0), c(1), c(2), c(3)],
                    });
                    Ok(true)
                })?,
            )?;
        }
        self.install_dui_input(globals, lua, &state, push.clone(), owned.clone())?;
        {
            let push = push.clone();
            globals.set(
                "ClearDuiWorldQuad",
                lua.create_function(move |_, id: u32| {
                    if owned(id) {
                        push(DuiOp::ClearWorld { id });
                    }
                    Ok(())
                })?,
            )?;
        }
        Ok(())
    }

    /// Installs `SendDuiMouseMove` / `Down` / `Up` / `Wheel` and `DrawSpritePoly`.
    fn install_dui_input<P, O>(
        &self,
        globals: &Table,
        lua: &Lua,
        state: &Arc<Mutex<DuiState>>,
        push: P,
        owned: O,
    ) -> Result<(), mlua::Error>
    where
        P: Fn(DuiOp) + Clone + Send + Sync + 'static,
        O: Fn(u32) -> bool + Clone + Send + Sync + 'static,
    {
        // The DUI of a call's first argument, if this resource owns it.
        let target = move |v: &mlua::Value| dui_arg(v).filter(|id| owned(*id));
        {
            let (target, push) = (target.clone(), push.clone());
            globals.set(
                "SendDuiMouseMove",
                lua.create_function(move |_, (dui, x, y): (mlua::Value, f64, f64)| {
                    if let (Some(id), Some(x), Some(y)) = (target(&dui), pixels(x), pixels(y)) {
                        push(DuiOp::Mouse {
                            id,
                            input: DuiMouse::Move { x, y },
                        });
                    }
                    Ok(())
                })?,
            )?;
        }
        for (name, down) in [("SendDuiMouseDown", true), ("SendDuiMouseUp", false)] {
            let (target, push) = (target.clone(), push.clone());
            globals.set(
                name,
                lua.create_function(move |_, (dui, button): (mlua::Value, Option<String>)| {
                    if let (Some(id), Some(button)) =
                        (target(&dui), mouse_button(button.as_deref()))
                    {
                        let input = if down {
                            DuiMouse::Down { button }
                        } else {
                            DuiMouse::Up { button }
                        };
                        push(DuiOp::Mouse { id, input });
                    }
                    Ok(())
                })?,
            )?;
        }
        {
            let (target, push) = (target.clone(), push.clone());
            globals.set(
                "SendDuiMouseWheel",
                lua.create_function(
                    move |_, (dui, dy, dx): (mlua::Value, f64, Option<f64>)| {
                        if let (Some(id), Some(dy), Some(dx)) =
                            (target(&dui), pixels(dy), pixels(dx.unwrap_or(0.0)))
                        {
                            push(DuiOp::Mouse {
                                id,
                                input: DuiMouse::Wheel { dx, dy },
                            });
                        }
                        Ok(())
                    },
                )?,
            )?;
        }
        {
            let state = Arc::clone(state);
            // DrawSpritePoly(x1, y1, z1, x2, y2, z2, x3, y3, z3, r, g, b, a, txd, txn,
            // u1, v1, w1, u2, v2, w2, u3, v3, w3). Two triangles of one DUI texture that
            // together reach the four page corners show the page on that quad this tick.
            globals.set(
                "DrawSpritePoly",
                lua.create_function(move |_, args: mlua::Variadic<mlua::Value>| {
                    if args.len() < 24 {
                        return Ok(());
                    }
                    let num = |i: usize| match &args[i] {
                        mlua::Value::Integer(v) => Some(*v as f32),
                        mlua::Value::Number(v) => Some(*v as f32),
                        _ => None,
                    }
                    .filter(|v| v.is_finite());
                    let text = |i: usize| match &args[i] {
                        mlua::Value::String(s) => s.to_str().ok().map(|s| s.to_owned()),
                        _ => None,
                    };
                    let (Some(txd), Some(txn)) = (text(13), text(14)) else {
                        return Ok(());
                    };
                    let mut tri = PolyTri {
                        pos: [[0.0; 3]; 3],
                        uv: [[0.0; 2]; 3],
                    };
                    for k in 0..3 {
                        for j in 0..3 {
                            let Some(v) = num(k * 3 + j) else {
                                return Ok(());
                            };
                            tri.pos[k][j] = v;
                        }
                        for j in 0..2 {
                            let Some(v) = num(15 + k * 3 + j) else {
                                return Ok(());
                            };
                            tri.uv[k][j] = v;
                        }
                    }
                    let key = (txd, txn);
                    let mut st = state.lock_recover();
                    let Some(id) = st.textures.get(&key).copied() else {
                        return Ok(());
                    };
                    let quad = st.poly_tris.get(&key).and_then(|prev| poly_quad(prev, &tri));
                    if let Some(corners) = quad {
                        st.poly_tris.remove(&key);
                        drop(st);
                        push(DuiOp::Poly { id, corners });
                    } else {
                        st.poly_tris.insert(key, tri);
                    }
                    Ok(())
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
    fn only_resource_pages_are_dui_urls() {
        assert_eq!(
            dui_url("nui://my-tv/html/index.html").as_deref(),
            Some("https://americasm-nui.local/my-tv/html/index.html")
        );
        assert_eq!(
            dui_url("https://americasm-nui.local/my-tv/a.html").as_deref(),
            Some("https://americasm-nui.local/my-tv/a.html")
        );
        assert_eq!(dui_url("https://example.com/"), None);
        assert_eq!(dui_url("nui://a/../b.html"), None);
        assert_eq!(dui_url("nui://a/\"x.html"), None);
        assert_eq!(dui_url("nui://"), None);
        // P2-4: strict parity with `americasm_nui::security::validate_nui_url`
        assert_eq!(dui_url("nui://onlyresource"), None);
        assert_eq!(dui_url("nui://my-tv/%2e%2e/secret.html"), None);
        assert_eq!(dui_url("nui://my-tv/%2Fsecret.html"), None);
        assert_eq!(dui_url("nui://my-tv/%5csecret.html"), None);
        assert_eq!(dui_url("nui://my-tv/%00.html"), None);
        assert_eq!(dui_url("nui://user@evil.com/index.html"), None);
        assert_eq!(dui_url("nui://my-tv//double.html"), None);
        assert_eq!(dui_url("nui://my-tv/./index.html"), None);
    }

    fn runtime_with(res: &str) -> (LuaScriptRuntime, Lua) {
        let rt = LuaScriptRuntime::new(
            americasm_scripting::ScriptSide::Client,
            crate::sandbox::LuaSandboxConfig::default(),
        );
        let lua = Lua::new();
        let res: Arc<str> = Arc::from(res);
        rt.install_dui(&lua.globals(), &lua, &res).expect("install");
        (rt, lua)
    }

    fn ops(rt: &LuaScriptRuntime) -> Vec<DuiOp> {
        std::mem::take(&mut rt.bridge.lock_recover().dui_ops)
            .into_iter()
            .map(|(_, op)| op)
            .collect()
    }

    #[test]
    fn mouse_input_goes_only_to_own_duis() {
        let (rt, lua) = runtime_with("tv");
        let id: u32 = lua
            .load(
                r#"
                local dui = CreateDui("nui://tv/index.html", 640, 360)
                SendDuiMouseMove(dui, 10, 20.6)
                SendDuiMouseDown(GetDuiHandle(dui), "right")
                SendDuiMouseUp(dui)
                SendDuiMouseDown(dui, "sideways")
                SendDuiMouseWheel(dui, -120)
                SendDuiMouseWheel(dui, 5, 7)
                SendDuiMouseMove(dui + 1000, 1, 1)
                SendDuiMouseMove("dui:999999", 1, 1)
                SendDuiMouseMove(dui, 0/0, 1)
                return dui
                "#,
            )
            .eval()
            .expect("lua");
        let got = ops(&rt);
        let mouse: Vec<DuiOp> = got
            .into_iter()
            .filter(|op| matches!(op, DuiOp::Mouse { .. }))
            .collect();
        let m = |input| DuiOp::Mouse { id, input };
        assert_eq!(
            mouse,
            vec![
                m(DuiMouse::Move { x: 10, y: 21 }),
                m(DuiMouse::Down { button: 2 }),
                m(DuiMouse::Up { button: 0 }),
                m(DuiMouse::Wheel { dx: 0, dy: -120 }),
                m(DuiMouse::Wheel { dx: 7, dy: 5 }),
            ]
        );
    }

    const POLY_SETUP: &str = r#"
        dui = CreateDui("nui://tv/index.html", 640, 360)
        CreateRuntimeTextureFromDuiHandle("tvtxd", "screen", GetDuiHandle(dui))
        -- Corners of a 2 x 1 panel; U runs right to left (mirrored mesh).
        TL = {2, 0, 1}  TR = {0, 0, 1}  BR = {0, 0, 0}  BL = {2, 0, 0}
        function tri(a, ua, va, b, ub, vb, c, uc, vc, txn)
            DrawSpritePoly(a[1], a[2], a[3], b[1], b[2], b[3], c[1], c[2], c[3],
                255, 255, 255, 255, "tvtxd", txn or "screen",
                ua, va, 1.0, ub, vb, 1.0, uc, vc, 1.0)
        end
    "#;

    #[test]
    fn two_poly_triangles_make_a_quad_ordered_by_uv() {
        let (rt, lua) = runtime_with("tv");
        lua.load(POLY_SETUP).exec().expect("setup");
        lua.load(
            r#"
            tri(TL, 0, 0, TR, 1, 0, BR, 1, 1)
            tri(TL, 0, 0, BR, 1, 1, BL, 0, 1)
            "#,
        )
        .exec()
        .expect("draw");
        let polys: Vec<DuiOp> = ops(&rt)
            .into_iter()
            .filter(|op| matches!(op, DuiOp::Poly { .. }))
            .collect();
        assert_eq!(polys.len(), 1);
        let DuiOp::Poly { corners, .. } = polys[0] else {
            unreachable!()
        };
        assert_eq!(
            corners,
            [[2.0, 0.0, 1.0], [0.0, 0.0, 1.0], [0.0, 0.0, 0.0], [2.0, 0.0, 0.0]]
        );
    }

    #[test]
    fn one_poly_triangle_or_a_non_dui_texture_draws_nothing() {
        let (rt, lua) = runtime_with("tv");
        lua.load(POLY_SETUP).exec().expect("setup");
        lua.load(
            r#"
            tri(TL, 0, 0, TR, 1, 0, BR, 1, 1)
            tri(TL, 0, 0, TR, 1, 0, BR, 1, 1)
            tri(TL, 0, 0, TR, 1, 0, BR, 1, 1, "unknown")
            tri(TL, 0, 0, BR, 1, 1, BL, 0, 1, "unknown")
            DrawSpritePoly(1, 2, 3)
            "#,
        )
        .exec()
        .expect("draw");
        assert!(
            !ops(&rt).iter().any(|op| matches!(op, DuiOp::Poly { .. })),
            "no quad without a matching pair on a DUI texture"
        );
        // The pending triangle still pairs with its partner.
        lua.load("tri(TL, 0, 0, BR, 1, 1, BL, 0, 1)")
            .exec()
            .expect("draw");
        assert!(ops(&rt).iter().any(|op| matches!(op, DuiOp::Poly { .. })));
    }

    #[test]
    fn handles_carry_the_id() {
        assert_eq!(handle_id("dui:42"), Some(42));
        assert_eq!(handle_id("42"), None);
    }

    #[test]
    fn runtime_texture_map_enforces_entry_and_key_length_caps() {
        let rt = LuaScriptRuntime::new(
            americasm_scripting::ScriptSide::Client,
            crate::sandbox::LuaSandboxConfig::default(),
        );
        let lua = Lua::new();
        let res: Arc<str> = Arc::from("tv_res");
        rt.install_dui(&lua.globals(), &lua, &res).expect("install");

        // Oversized key rejected (cannot OOM Rust heap outside Lua VM limit).
        let oversize = lua
            .load(
                r#"
                local dui = CreateDui("nui://tv_res/index.html", 640, 360)
                local h = GetDuiHandle(dui)
                local big = string.rep("x", 129)
                local ok = pcall(CreateRuntimeTextureFromDuiHandle, big, "t", h)
                assert(not ok, "txd > 128 bytes must fail")
                local ok2 = pcall(CreateRuntimeTextureFromDuiHandle, "txd", big, h)
                assert(not ok2, "txn > 128 bytes must fail")
                for i = 1, 64 do
                    CreateRuntimeTextureFromDuiHandle("txd", "t" .. i, h)
                end
                -- Rebinding an existing (txd, txn) key succeeds within cap.
                CreateRuntimeTextureFromDuiHandle("txd", "t1", h)
                -- 65th distinct key fails.
                local ok3 = pcall(CreateRuntimeTextureFromDuiHandle, "txd", "t65", h)
                assert(not ok3, "65th texture must fail")
                -- Destroying the DUI frees its texture slots.
                DestroyDui(dui)
                local dui2 = CreateDui("nui://tv_res/index.html", 640, 360)
                local h2 = GetDuiHandle(dui2)
                CreateRuntimeTextureFromDuiHandle("txd", "fresh", h2)
                return true
                "#,
            )
            .eval::<bool>();
        assert!(oversize.expect("lua"));
    }
}
