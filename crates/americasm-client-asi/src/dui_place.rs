//! DUI pages on the client: keeps the DUIs client scripts made (`CreateDui` and friends, see
//! `americasm_script_lua::dui_lua`) and places each one in the NUI host every script tick: as a
//! 2D sprite where `DrawSprite` drew it this tick, on the quad `DrawSpritePoly` drew this tick,
//! or on its world quad, both projected with the live camera, else hidden. A placement is only sent when it changed.

use std::collections::BTreeMap;

use americasm_nui::{DuiInput, NuiHostCmd};
use americasm_nui::dui::{Quad, quad_matrix3d, sprite_quad};
use americasm_scripting::DuiOp;
use americasm_scripting::host::DuiMouse;

use crate::overlay_ui::CameraProjectionSnapshot;

/// DUIs at once, all resources together (the NUI manager mounts up to 256).
const MAX_DUIS: usize = 256;

#[derive(Debug)]
struct Dui {
    resource: String,
    url: String,
    w: u32,
    h: u32,
    world: Option<[[f32; 3]; 4]>,
    /// Shown as a sprite this tick: `[x, y, w, h]` (centre and size, 0..1) and heading.
    sprite: Option<([f32; 4], f32)>,
    /// Shown this tick on a `DrawSpritePoly` quad (corners by texture coordinate).
    poly: Option<[[f32; 3]; 4]>,
    /// The last placement sent (`None` = hidden).
    sent: Option<String>,
}

/// Extracts the `<resource>` segment from `https://americasm-nui.local/<resource>/<rel>`.
fn url_target_resource(url: &str) -> Option<&str> {
    let rest = url
        .trim()
        .strip_prefix(americasm_nui::security::VIRTUAL_HOST_PREFIX)?;
    let path_only = rest.split(['?', '#']).next().unwrap_or("");
    let (res, _) = path_only.split_once('/')?;
    (!res.is_empty()).then_some(res)
}

/// The DUIs of this client and where they were last placed.
#[derive(Debug, Default)]
pub struct DuiPlacer {
    duis: BTreeMap<u32, Dui>,
}

impl DuiPlacer {
    /// Applies one script DUI change; returns the host commands it needs now.
    pub fn apply(&mut self, resource: &str, op: DuiOp) -> Vec<NuiHostCmd> {
        let mine = |duis: &BTreeMap<u32, Dui>, id: u32| {
            duis.get(&id).is_some_and(|d| d.resource == resource)
        };
        match op {
            DuiOp::Create { id, url, w, h } => {
                if self.duis.len() >= MAX_DUIS || self.duis.contains_key(&id) {
                    return Vec::new();
                }
                self.duis.insert(
                    id,
                    Dui {
                        resource: resource.to_owned(),
                        url: url.clone(),
                        w,
                        h,
                        world: None,
                        sprite: None,
                        poly: None,
                        sent: None,
                    },
                );
                vec![NuiHostCmd::MountDui { id, url, w, h }]
            }
            DuiOp::Destroy { id } if mine(&self.duis, id) => {
                self.duis.remove(&id);
                vec![NuiHostCmd::UnmountDui { id }]
            }
            DuiOp::SetUrl { id, url } if mine(&self.duis, id) => {
                if let Some(d) = self.duis.get_mut(&id) {
                    d.url.clone_from(&url);
                }
                vec![NuiHostCmd::SetDuiUrl { id, url }]
            }
            DuiOp::Message { id, json } if mine(&self.duis, id) => {
                vec![NuiHostCmd::PostDuiMessage { id, json }]
            }
            DuiOp::Sprite { id, rect, heading } if mine(&self.duis, id) => {
                if let Some(d) = self.duis.get_mut(&id) {
                    d.sprite = Some((rect, heading));
                }
                Vec::new()
            }
            DuiOp::World { id, corners } if mine(&self.duis, id) => {
                if let Some(d) = self.duis.get_mut(&id) {
                    d.world = Some(corners);
                }
                Vec::new()
            }
            DuiOp::ClearWorld { id } if mine(&self.duis, id) => {
                if let Some(d) = self.duis.get_mut(&id) {
                    d.world = None;
                }
                Vec::new()
            }
            DuiOp::Poly { id, corners } if mine(&self.duis, id) => {
                if let Some(d) = self.duis.get_mut(&id) {
                    d.poly = Some(corners);
                }
                Vec::new()
            }
            DuiOp::Mouse { id, input } if mine(&self.duis, id) => {
                vec![NuiHostCmd::DuiInput {
                    id,
                    input: dui_input(input),
                }]
            }
            _ => Vec::new(),
        }
    }

    /// Removes every DUI (all resources unloaded).
    pub fn drop_all(&mut self) -> Vec<NuiHostCmd> {
        std::mem::take(&mut self.duis)
            .into_keys()
            .map(|id| NuiHostCmd::UnmountDui { id })
            .collect()
    }

    /// Removes every DUI of `resource` (it stopped).
    pub fn drop_resource(&mut self, resource: &str) -> Vec<NuiHostCmd> {
        let gone: Vec<u32> = self
            .duis
            .iter()
            .filter(|(_, d)| d.resource == resource)
            .map(|(id, _)| *id)
            .collect();
        gone.into_iter()
            .map(|id| {
                self.duis.remove(&id);
                NuiHostCmd::UnmountDui { id }
            })
            .collect()
    }

    /// Iterates `(id, owner_resource, url_target_resource)` for every currently active DUI.
    pub fn active_duis(&self) -> Vec<(u32, String, Option<String>)> {
        self.duis
            .iter()
            .map(|(id, d)| {
                (
                    *id,
                    d.resource.clone(),
                    url_target_resource(&d.url).map(str::to_owned),
                )
            })
            .collect()
    }

    /// Places every DUI for this tick (sprites drawn this tick, then quads drawn this tick, then
    /// world quads) and forgets this tick's sprites and quads. Returns `(cmd, visibility_changed)` pairs where `visibility_changed`
    /// is `true` only when a DUI flipped `hidden <-> shown` (so callers can log transitions
    /// without spamming every camera-move matrix update).
    pub fn place_with_transitions(
        &mut self,
        project: impl Fn([f32; 3]) -> Option<[f32; 2]>,
    ) -> Vec<(NuiHostCmd, bool)> {
        let mut out = Vec::new();
        for (id, d) in &mut self.duis {
            let poly = d.poly.take();
            let quad: Option<Quad> = match (d.sprite.take(), poly.or(d.world)) {
                (Some(([x, y, w, h], heading)), _) => {
                    Some(sprite_quad(x - w / 2.0, y - h / 2.0, w, h, heading))
                }
                (None, Some(corners)) => {
                    let p: Vec<[f32; 2]> = corners.iter().filter_map(|c| project(*c)).collect();
                    (p.len() == 4).then(|| [p[0], p[1], p[2], p[3]])
                }
                (None, None) => None,
            };
            let matrix = quad
                .and_then(|q| quad_matrix3d(d.w as f32, d.h as f32, &q))
                .and_then(|m| americasm_nui::css_matrix3d(&m));
            if matrix != d.sent {
                let visibility_changed = d.sent.is_some() != matrix.is_some();
                d.sent.clone_from(&matrix);
                out.push((NuiHostCmd::PlaceDui { id: *id, matrix }, visibility_changed));
            }
        }
        out
    }

    /// Places every DUI for this tick (sprites, then quads drawn this tick, then world quads)
    /// and forgets this tick's sprites and quads. `project` maps a world point to 0..1 screen units.
    pub fn place(&mut self, project: impl Fn([f32; 3]) -> Option<[f32; 2]>) -> Vec<NuiHostCmd> {
        self.place_with_transitions(project)
            .into_iter()
            .map(|(cmd, _)| cmd)
            .collect()
    }
}

/// The NUI host input for a script's DUI mouse input.
fn dui_input(m: DuiMouse) -> DuiInput {
    match m {
        DuiMouse::Move { x, y } => DuiInput::Move { x, y },
        DuiMouse::Down { button } => DuiInput::Down { button },
        DuiMouse::Up { button } => DuiInput::Up { button },
        DuiMouse::Wheel { dx, dy } => DuiInput::Wheel { dx, dy },
    }
}

/// `project` for [`DuiPlacer::place`] from a camera snapshot: a world point to 0..1 screen units.
pub fn project_with(cam: &CameraProjectionSnapshot, p: [f32; 3]) -> Option<[f32; 2]> {
    crate::overlay_d3d12::world_to_screen(p, &cam.view_proj, 1.0, 1.0).map(|(x, y, _)| [x, y])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn created(p: &mut DuiPlacer) {
        let cmds = p.apply(
            "tv",
            DuiOp::Create {
                id: 7,
                url: "https://americasm-nui.local/tv/index.html".into(),
                w: 1280,
                h: 720,
            },
        );
        assert!(matches!(cmds[..], [NuiHostCmd::MountDui { id: 7, .. }]));
    }

    #[test]
    fn a_sprite_shows_for_one_tick_then_hides() {
        let mut p = DuiPlacer::default();
        created(&mut p);
        p.apply(
            "tv",
            DuiOp::Sprite {
                id: 7,
                rect: [0.5, 0.5, 0.5, 0.5],
                heading: 0.0,
            },
        );
        let shown = p.place(|_| None);
        assert!(matches!(
            &shown[..],
            [NuiHostCmd::PlaceDui {
                id: 7,
                matrix: Some(_)
            }]
        ));
        // Same placement next tick is not sent again; no sprite call hides it.
        let hidden = p.place(|_| None);
        assert!(matches!(
            &hidden[..],
            [NuiHostCmd::PlaceDui {
                id: 7,
                matrix: None
            }]
        ));
        assert!(p.place(|_| None).is_empty());
    }

    #[test]
    fn a_world_quad_is_placed_only_while_all_corners_are_on_screen() {
        let mut p = DuiPlacer::default();
        created(&mut p);
        let corners = [
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 0.0, -1.0],
            [0.0, 0.0, -1.0],
        ];
        p.apply("tv", DuiOp::World { id: 7, corners });
        let flat = |c: [f32; 3]| Some([0.2 + c[0] * 0.4, 0.2 - c[2] * 0.3]);
        assert!(matches!(
            &p.place(flat)[..],
            [NuiHostCmd::PlaceDui {
                matrix: Some(_),
                ..
            }]
        ));
        let behind = |c: [f32; 3]| (c[0] < 0.5).then_some([0.1, 0.1]);
        assert!(matches!(
            &p.place(behind)[..],
            [NuiHostCmd::PlaceDui { matrix: None, .. }]
        ));
    }

    #[test]
    fn other_resources_cannot_touch_a_dui_and_a_stop_removes_it() {
        let mut p = DuiPlacer::default();
        created(&mut p);
        assert!(p.apply("other", DuiOp::Destroy { id: 7 }).is_empty());
        let cmds = p.drop_resource("tv");
        assert!(matches!(&cmds[..], [NuiHostCmd::UnmountDui { id: 7 }]));
    }

    #[test]
    fn p1_1_camera_matrix_updates_do_not_flag_visibility_transition() {
        let mut p = DuiPlacer::default();
        created(&mut p);
        let corners = [
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 0.0, -1.0],
            [0.0, 0.0, -1.0],
        ];
        p.apply("tv", DuiOp::World { id: 7, corners });
        // First projection: hidden -> shown (transition = true).
        let first = p.place_with_transitions(|c| Some([0.2 + c[0] * 0.4, 0.2 - c[2] * 0.3]));
        assert_eq!(first.len(), 1);
        assert!(first[0].1, "hidden->shown must flag visibility transition");
        // Camera moves slightly: still shown (transition = false, so zero log spam!).
        let moved = p.place_with_transitions(|c| Some([0.25 + c[0] * 0.4, 0.22 - c[2] * 0.3]));
        assert_eq!(moved.len(), 1);
        assert!(
            !moved[0].1,
            "shown->shown camera matrix update must NOT flag visibility transition"
        );
        // Camera turns away: shown -> hidden (transition = true).
        let hidden = p.place_with_transitions(|_| None);
        assert_eq!(hidden.len(), 1);
        assert!(hidden[0].1, "shown->hidden must flag visibility transition");
    }

    #[test]
    fn mouse_input_reaches_only_the_owners_dui() {
        let mut p = DuiPlacer::default();
        created(&mut p);
        let mouse = |input| DuiOp::Mouse { id: 7, input };
        assert!(
            p.apply("other", mouse(DuiMouse::Move { x: 1, y: 2 }))
                .is_empty()
        );
        assert!(
            p.apply(
                "tv",
                DuiOp::Mouse {
                    id: 8,
                    input: DuiMouse::Up { button: 0 }
                }
            )
            .is_empty()
        );
        let cases = [
            (DuiMouse::Move { x: 1, y: 2 }, DuiInput::Move { x: 1, y: 2 }),
            (DuiMouse::Down { button: 2 }, DuiInput::Down { button: 2 }),
            (DuiMouse::Up { button: 1 }, DuiInput::Up { button: 1 }),
            (
                DuiMouse::Wheel { dx: 3, dy: -120 },
                DuiInput::Wheel { dx: 3, dy: -120 },
            ),
        ];
        for (m, want) in cases {
            let cmds = p.apply("tv", mouse(m));
            assert!(
                matches!(&cmds[..], [NuiHostCmd::DuiInput { id: 7, input }] if *input == want),
                "{m:?} -> {cmds:?}"
            );
        }
    }

    fn placed_matrix(cmds: &[NuiHostCmd]) -> Option<String> {
        match cmds {
            [NuiHostCmd::PlaceDui { matrix, .. }] => matrix.clone(),
            _ => panic!("expected one placement, got {cmds:?}"),
        }
    }

    #[test]
    fn sprite_beats_poly_beats_world_and_poly_lasts_one_tick() {
        let flat = |c: [f32; 3]| Some([0.1 + c[0] * 0.2, 0.1 - c[2] * 0.2]);
        let world = [
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 0.0, -1.0],
            [0.0, 0.0, -1.0],
        ];
        let poly = [
            [2.0, 0.0, 0.0],
            [3.0, 0.0, 0.0],
            [3.0, 0.0, -2.0],
            [2.0, 0.0, -2.0],
        ];
        let sprite = DuiOp::Sprite {
            id: 7,
            rect: [0.5, 0.5, 0.2, 0.2],
            heading: 0.0,
        };

        // Reference matrices for each placement on its own.
        let mut alone = DuiPlacer::default();
        created(&mut alone);
        alone.apply("tv", sprite.clone());
        let sprite_m = placed_matrix(&alone.place(flat));
        alone.apply("tv", DuiOp::Poly { id: 7, corners: poly });
        let poly_m = placed_matrix(&alone.place(flat));
        alone.apply("tv", DuiOp::World { id: 7, corners: world });
        let world_m = placed_matrix(&alone.place(flat));
        assert!(sprite_m.is_some() && poly_m.is_some() && world_m.is_some());
        assert!(sprite_m != poly_m && poly_m != world_m);

        let mut p = DuiPlacer::default();
        created(&mut p);
        p.apply("tv", DuiOp::World { id: 7, corners: world });
        p.apply("tv", DuiOp::Poly { id: 7, corners: poly });
        p.apply("tv", sprite);
        assert_eq!(placed_matrix(&p.place(flat)), sprite_m, "sprite first");
        p.apply("tv", DuiOp::Poly { id: 7, corners: poly });
        assert_eq!(placed_matrix(&p.place(flat)), poly_m, "then poly");
        // No poly drawn this tick: back to the world quad.
        assert_eq!(placed_matrix(&p.place(flat)), world_m, "then world");
        // Another resource cannot place a poly on this DUI.
        p.apply("other", DuiOp::Poly { id: 7, corners: poly });
        assert!(p.place(flat).is_empty());
    }

    #[test]
    fn p1_6_active_duis_reports_both_owner_and_target_url_resource() {
        let mut p = DuiPlacer::default();
        p.apply(
            "caller_res",
            DuiOp::Create {
                id: 11,
                url: "https://americasm-nui.local/secret_bank/panel.html".into(),
                w: 640,
                h: 360,
            },
        );
        let active = p.active_duis();
        assert_eq!(
            active,
            vec![(11, "caller_res".to_owned(), Some("secret_bank".to_owned()))]
        );
    }
}
