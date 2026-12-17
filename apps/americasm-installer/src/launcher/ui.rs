//! Launcher theme, animation helpers, icons and reusable widgets.

use std::collections::HashMap;

use super::Page;
pub use super::gfx::hex;
use super::gfx::{Align, C, Gfx, R, T, VAlign, Weight};

// AmericasM Logo Palette (derived from assets/americasm-logo.svg & assets/americasm-icon.svg).
pub const BG_INSET: C = hex(0x0E1319);
pub const BG_INSET_SOFT: C = hex(0x11161E);
pub const BG_RAIL: C = hex(0x151A22);
pub const BG_TOPBAR: C = hex(0x171A21);
pub const BG_SIDEBAR: C = hex(0x161C24);
pub const BG_CANVAS: C = hex(0x1B222C);
pub const BG_SURFACE: C = hex(0x222B38);
pub const BG_SURFACE_HI: C = hex(0x2A3545);
pub const BORDER: C = hex(0x2E3A4B);
pub const BORDER_SUBTLE: C = hex(0x232C3A);
pub const TOP_HIGHLIGHT: C = C {
    r: 1.0,
    g: 1.0,
    b: 1.0,
    a: 0.07,
};
pub const WHITE: C = hex(0xFFFFFF);
pub const TEXT: C = hex(0xF0F4F8);
pub const SILVER: C = hex(0xDCE2E8);
pub const TEXT_2: C = hex(0x9AB0C4);
pub const TEXT_3: C = hex(0x6B7E91);
pub const GREEN: C = hex(0x5B8E1C);
pub const GREEN_HI: C = hex(0x73B324);
pub const GREEN_DEEP: C = hex(0x436C12);
pub const GREEN_CTA_PRESS: C = hex(0x3E6612);
/// Primary button fill, the same green as the in-game Play/Join buttons.
pub const GREEN_CTA_FLAT: C = hex(0x528F1C);
pub const GREEN_CTA_FLAT_HOVER: C = hex(0x5EA120);
pub const OK: C = hex(0x38B261);
pub const WARN: C = hex(0xE0A326);
pub const DANGER: C = hex(0xD94444);
pub const BLUE: C = hex(0x4CA3E8);
pub const STAR: C = hex(0xE0A326);

/// Every clickable or focusable thing in the launcher.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum Id {
    Nav(Page),
    StatusPill,
    Play,
    Resume,
    HomeServer(usize),
    NewsTab(usize),
    Filter(u8),
    /// A language pill (`hub::language::LANGUAGE_FILTERS`).
    LangFilter(u8),
    ToggleHideEmpty,
    ToggleHideFull,
    Sort(u8),
    Search,
    Refresh,
    Row(usize),
    RowStar(usize),
    RowJoin(usize),
    ResourcesToggle,
    Back,
    CopyAddr,
    CopyJoinLink,
    Join,
    PreDownload,
    Favorite,
    Website,
    Discord,
    WhitelistToggleForm,
    WhitelistRefresh,
    WhitelistDisplayName,
    WhitelistTextField(usize),
    WhitelistOptionField(usize),
    WhitelistSubmit,
    WhitelistWithdraw,
    DirectInput,
    Connect,
    SeriesToggle,
    ExperimentalToggle,
    Recent(usize),
    ChangeFolder,
    ChangeGameFiles,
    DismissOnboarding,
    ShowSetupGuide,
    Recheck,
    Repair,
    BackupIdentity,
    RestoreIdentity,
    OpenLogs,
    ExportCrash,
    BugReportsToggle,
    BugConsentYes,
    BugConsentNo,
    AlertJoin(u64),
    AlertDismiss(u64),
    AlertConfirm(u64),
    AlertCancel(u64),
    ToastClose,
}

impl Id {
    pub fn is_input(&self) -> bool {
        matches!(
            self,
            Self::Search
                | Self::DirectInput
                | Self::WhitelistDisplayName
                | Self::WhitelistTextField(_)
        )
    }
}

/// Smoothly approaching values keyed by name. A value that has not reached its target keeps the
/// frame loop running; settled values cost nothing.
#[derive(Default)]
pub struct Anim {
    vals: HashMap<(Id, u8), f32>,
    pub dt: f32,
    pub busy: bool,
}

impl Anim {
    /// Moves the value for `(id, slot)` toward `target` at `rate` (1/s) and returns it.
    pub fn to(&mut self, id: &Id, slot: u8, target: f32, rate: f32) -> f32 {
        let v = self.vals.entry((id.clone(), slot)).or_insert(target);
        let next = approach(*v, target, self.dt, rate);
        *v = next;
        if (next - target).abs() > 0.002 {
            self.busy = true;
        }
        next
    }

    /// Like [`Anim::to`] but starts from `start` the first time the key is seen.
    pub fn start_to(&mut self, id: &Id, slot: u8, start: f32, target: f32, rate: f32) -> f32 {
        self.vals.entry((id.clone(), slot)).or_insert(start);
        self.to(id, slot, target, rate)
    }

    pub fn forget_rows(&mut self) {
        self.vals.retain(|(id, _), _| {
            !matches!(
                id,
                Id::Row(_) | Id::RowStar(_) | Id::RowJoin(_) | Id::Recent(_) | Id::HomeServer(_)
            )
        });
    }
}

/// Frame-rate independent exponential approach.
pub fn approach(v: f32, target: f32, dt: f32, rate: f32) -> f32 {
    let k = 1.0 - (-rate * dt.max(0.0)).exp();
    let n = v + (target - v) * k;
    if (n - target).abs() < 0.001 {
        target
    } else {
        n
    }
}

pub fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum BtnKind {
    Primary,
    Secondary,
    Ghost,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Icon {
    Home,
    Globe,
    Link,
    Sliders,
    Play,
    Search,
    Refresh,
    Star,
    StarFilled,
    Back,
    Folder,
    Shield,
    FileText,
    Download,
    Check,
    Alert,
    Close,
    Bell,
    Lan,
    Users,
    Clock,
    SortDown,
    SortUp,
    Lock,
}

/// Draws a 24-unit line icon scaled into a `size` box at (x, y).
pub fn icon(g: &mut Gfx, ic: Icon, x: f32, y: f32, size: f32, c: C) {
    let s = size / 24.0;
    let p = |px: f32, py: f32| (x + px * s, y + py * s);
    let w = (1.9 * s).max(1.25);
    match ic {
        Icon::Home => {
            g.polyline(
                &[p(3.5, 11.0), p(12.0, 4.0), p(20.5, 11.0)],
                c,
                w,
                false,
            );
            g.polyline(
                &[
                    p(5.5, 9.8),
                    p(5.5, 19.5),
                    p(18.5, 19.5),
                    p(18.5, 9.8),
                ],
                c,
                w,
                false,
            );
            g.polyline(
                &[p(9.8, 19.5), p(9.8, 14.0), p(14.2, 14.0), p(14.2, 19.5)],
                c,
                w,
                false,
            );
        }
        Icon::Sliders => {
            for (ly, kx) in [(6.5f32, 9.0f32), (12.0, 15.5), (17.5, 10.5)] {
                g.line(x + 3.5 * s, y + ly * s, x + (kx - 2.6) * s, y + ly * s, c, w);
                g.line(x + (kx + 2.6) * s, y + ly * s, x + 20.5 * s, y + ly * s, c, w);
                g.circle_stroke(x + kx * s, y + ly * s, 2.3 * s, c, w);
            }
        }
        Icon::Clock => {
            g.circle_stroke(x + 12.0 * s, y + 12.0 * s, 8.5 * s, c, w);
            g.polyline(&[p(12.0, 7.5), p(12.0, 12.0), p(15.5, 14.0)], c, w, false);
        }
        Icon::SortDown => {
            g.line(x + 12.0 * s, y + 5.0 * s, x + 12.0 * s, y + 18.5 * s, c, w);
            g.polyline(&[p(7.5, 14.0), p(12.0, 18.5), p(16.5, 14.0)], c, w, false);
        }
        Icon::SortUp => {
            g.line(x + 12.0 * s, y + 19.0 * s, x + 12.0 * s, y + 5.5 * s, c, w);
            g.polyline(&[p(7.5, 10.0), p(12.0, 5.5), p(16.5, 10.0)], c, w, false);
        }
        Icon::Lock => {
            g.polyline(
                &[p(5.0, 11.0), p(19.0, 11.0), p(19.0, 20.5), p(5.0, 20.5)],
                c,
                w,
                true,
            );
            g.polyline(
                &[
                    p(8.5, 11.0),
                    p(8.5, 8.0),
                    p(9.5, 5.6),
                    p(12.0, 4.5),
                    p(14.5, 5.6),
                    p(15.5, 8.0),
                    p(15.5, 11.0),
                ],
                c,
                w,
                false,
            );
        }
        Icon::Globe => {
            g.circle_stroke(x + 12.0 * s, y + 12.0 * s, 8.5 * s, c, w);
            g.line(x + 3.5 * s, y + 12.0 * s, x + 20.5 * s, y + 12.0 * s, c, w);
            let mut arc = Vec::new();
            for i in 0..=16 {
                let a = std::f32::consts::PI * (i as f32 / 16.0) - std::f32::consts::FRAC_PI_2;
                arc.push(p(12.0 + 3.8 * a.cos(), 12.0 + 8.5 * a.sin()));
            }
            g.polyline(&arc, c, w, false);
            let mirrored: Vec<_> = arc
                .iter()
                .map(|(ax, ay)| (2.0 * (x + 12.0 * s) - ax, *ay))
                .collect();
            g.polyline(&mirrored, c, w, false);
        }
        Icon::Link => {
            g.round_stroke(
                R::new(x + 2.5 * s, y + 8.0 * s, 10.5 * s, 8.0 * s),
                4.0 * s,
                c,
                w,
            );
            g.round_stroke(
                R::new(x + 11.0 * s, y + 8.0 * s, 10.5 * s, 8.0 * s),
                4.0 * s,
                c,
                w,
            );
        }
        Icon::Play => {
            g.polygon(&[p(7.0, 4.5), p(19.5, 12.0), p(7.0, 19.5)], c);
        }
        Icon::Search => {
            g.circle_stroke(x + 10.5 * s, y + 10.5 * s, 6.5 * s, c, w);
            g.line(x + 15.5 * s, y + 15.5 * s, x + 20.5 * s, y + 20.5 * s, c, w);
        }
        Icon::Refresh => {
            let mut arc = Vec::new();
            for i in 0..=20 {
                let a = -0.4 + (i as f32 / 20.0) * 5.0;
                arc.push(p(12.0 + 7.5 * a.cos(), 12.0 + 7.5 * a.sin()));
            }
            g.polyline(&arc, c, w, false);
            let end = arc[arc.len() - 1];
            let a: f32 = -0.4 + 5.0;
            let (tx, ty) = (-a.sin(), a.cos());
            g.polyline(
                &[
                    (
                        end.0 - tx * 4.0 * s - ty * 3.0 * s,
                        end.1 - ty * 4.0 * s + tx * 3.0 * s,
                    ),
                    end,
                    (
                        end.0 - tx * 4.0 * s + ty * 3.5 * s,
                        end.1 - ty * 4.0 * s - tx * 3.5 * s,
                    ),
                ],
                c,
                w,
                false,
            );
        }
        Icon::Star | Icon::StarFilled => {
            let mut pts = Vec::new();
            for i in 0..10 {
                let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
                let r = if i % 2 == 0 { 9.5 } else { 4.1 };
                pts.push(p(12.0 + r * a.cos(), 12.6 + r * a.sin()));
            }
            if ic == Icon::StarFilled {
                g.polygon(&pts, c);
            } else {
                g.polyline(&pts, c, w * 0.9, true);
            }
        }
        Icon::Back => {
            g.polyline(&[p(11.0, 5.5), p(4.5, 12.0), p(11.0, 18.5)], c, w, false);
            g.line(x + 5.0 * s, y + 12.0 * s, x + 19.5 * s, y + 12.0 * s, c, w);
        }
        Icon::Folder => g.polyline(
            &[
                p(3.5, 6.0),
                p(9.5, 6.0),
                p(11.5, 8.5),
                p(20.5, 8.5),
                p(20.5, 19.0),
                p(3.5, 19.0),
            ],
            c,
            w,
            true,
        ),
        Icon::Shield => {
            g.polyline(
                &[
                    p(12.0, 3.0),
                    p(19.5, 6.0),
                    p(19.0, 13.0),
                    p(12.0, 21.0),
                    p(5.0, 13.0),
                    p(4.5, 6.0),
                ],
                c,
                w,
                true,
            );
            g.polyline(&[p(8.8, 12.0), p(11.2, 14.4), p(15.6, 9.6)], c, w, false);
        }
        Icon::FileText => {
            g.polyline(
                &[
                    p(6.0, 3.5),
                    p(14.0, 3.5),
                    p(19.0, 8.5),
                    p(19.0, 20.5),
                    p(6.0, 20.5),
                ],
                c,
                w,
                true,
            );
            g.line(x + 9.0 * s, y + 12.5 * s, x + 16.0 * s, y + 12.5 * s, c, w);
            g.line(x + 9.0 * s, y + 16.5 * s, x + 16.0 * s, y + 16.5 * s, c, w);
        }
        Icon::Download => {
            g.line(x + 12.0 * s, y + 4.0 * s, x + 12.0 * s, y + 15.0 * s, c, w);
            g.polyline(&[p(7.5, 10.5), p(12.0, 15.0), p(16.5, 10.5)], c, w, false);
            g.polyline(
                &[p(4.5, 16.5), p(4.5, 20.0), p(19.5, 20.0), p(19.5, 16.5)],
                c,
                w,
                false,
            );
        }
        Icon::Check => g.polyline(
            &[p(5.0, 12.5), p(10.0, 17.5), p(19.0, 7.0)],
            c,
            w * 1.1,
            false,
        ),
        Icon::Alert => {
            g.polyline(&[p(12.0, 3.5), p(21.0, 19.5), p(3.0, 19.5)], c, w, true);
            g.line(x + 12.0 * s, y + 9.5 * s, x + 12.0 * s, y + 13.5 * s, c, w);
            g.circle(x + 12.0 * s, y + 16.7 * s, 1.1 * s, c);
        }
        Icon::Close => {
            g.line(x + 6.0 * s, y + 6.0 * s, x + 18.0 * s, y + 18.0 * s, c, w);
            g.line(x + 18.0 * s, y + 6.0 * s, x + 6.0 * s, y + 18.0 * s, c, w);
        }
        Icon::Bell => {
            g.polyline(
                &[
                    p(6.0, 17.0),
                    p(6.0, 10.5),
                    p(8.0, 6.0),
                    p(12.0, 4.5),
                    p(16.0, 6.0),
                    p(18.0, 10.5),
                    p(18.0, 17.0),
                ],
                c,
                w,
                false,
            );
            g.line(x + 4.0 * s, y + 17.0 * s, x + 20.0 * s, y + 17.0 * s, c, w);
            g.line(x + 10.5 * s, y + 20.5 * s, x + 13.5 * s, y + 20.5 * s, c, w);
        }
        Icon::Lan => {
            g.round_stroke(
                R::new(x + 3.5 * s, y + 4.0 * s, 17.0 * s, 11.5 * s),
                2.0 * s,
                c,
                w,
            );
            g.line(x + 12.0 * s, y + 15.5 * s, x + 12.0 * s, y + 20.0 * s, c, w);
            g.line(x + 7.5 * s, y + 20.0 * s, x + 16.5 * s, y + 20.0 * s, c, w);
        }
        Icon::Users => {
            g.circle_stroke(x + 9.0 * s, y + 8.5 * s, 3.6 * s, c, w);
            let mut arc = Vec::new();
            for i in 0..=12 {
                let a = std::f32::consts::PI + i as f32 / 12.0 * std::f32::consts::PI;
                arc.push(p(9.0 + 6.0 * a.cos(), 20.0 + 5.5 * a.sin()));
            }
            g.polyline(&arc, c, w, false);
            g.polyline(
                &[
                    p(15.5, 5.3),
                    p(17.2, 6.0),
                    p(18.3, 8.5),
                    p(17.2, 11.0),
                    p(15.5, 11.7),
                ],
                c,
                w,
                false,
            );
            g.polyline(&[p(17.5, 14.8), p(20.5, 16.8), p(21.2, 20.0)], c, w, false);
        }
    }
}

/// Text styles used across pages.
pub mod ts {
    use super::{T, Weight};
    pub const BODY: T = T::new(14.5, Weight::Regular);
    pub const BODY_M: T = T::new(14.5, Weight::Medium);
    pub const SMALL: T = T::new(13.0, Weight::Regular);
    pub const SMALL_M: T = T::new(13.0, Weight::Medium);
    pub const LABEL: T = T::new(15.0, Weight::Semi);
    pub const H3: T = T::new(17.0, Weight::Semi);
    pub const H2: T = T::new(22.0, Weight::Semi);
    pub const H1: T = T::new(30.0, Weight::Semi).track(-0.4);
    pub const EYEBROW: T = T::new(12.0, Weight::Semi).track(1.4);
    pub const BTN: T = T::new(14.5, Weight::Semi).center();
}

/// A pill-shaped status/tag chip. Returns its width.
pub fn chip(g: &mut Gfx, text: &str, x: f32, y: f32, fg: C, bg: C) -> f32 {
    let t = T::new(12.0, Weight::Semi);
    let (tw, _) = g.measure(text, t, 400.0);
    let w = tw + 18.0;
    g.round(R::new(x, y, w, 22.0), 11.0, bg);
    g.text(text, R::new(x, y, w, 22.0), t.center(), fg);
    w
}

/// Measures the width a button with `label` (and optional icon) needs.
pub fn button_width(g: &mut Gfx, label: &str, has_icon: bool) -> f32 {
    let (tw, _) = g.measure(label, ts::BTN, 600.0);
    tw + if has_icon { 56.0 } else { 36.0 }
}

pub struct Btn<'a> {
    pub label: &'a str,
    pub icon: Option<Icon>,
    pub kind: BtnKind,
    pub hover: f32,
    pub press: f32,
    pub focus: bool,
    pub enabled: bool,
}

pub fn paint_button(g: &mut Gfx, r: R, b: &Btn<'_>) {
    let dim = if b.enabled { 1.0 } else { 0.45 };
    let rr = r.inset(b.press * 1.1, b.press * 0.9);
    let radius = 8.0;
    let fg = match b.kind {
        BtnKind::Primary => {
            if b.press > 0.35 && b.enabled {
                g.round(rr, radius, GREEN_CTA_PRESS.a(dim));
            } else {
                // One flat green (no top-to-bottom fade), lighter on hover.
                g.round(rr, radius, GREEN_CTA_FLAT.mix(GREEN_CTA_FLAT_HOVER, b.hover).a(dim));
            }
            WHITE
        }
        BtnKind::Secondary => {
            let flat = BG_SURFACE.mix(hex(0x324054), b.hover).a(dim);
            if b.press > 0.35 && b.enabled {
                g.round(rr, radius, BG_INSET_SOFT.a(dim));
            } else {
                g.round(rr, radius, flat);
            }
            g.round_stroke(rr, radius, BORDER.mix(hex(0x465872), b.hover).a(dim), 1.0);
            g.fill(
                R::new(rr.x + radius, rr.y + 1.0, (rr.w - radius * 2.0).max(0.0), 1.0),
                TOP_HIGHLIGHT.a(dim),
            );
            TEXT
        }
        BtnKind::Ghost => {
            if b.hover > 0.01 {
                g.round(rr, radius, BG_SURFACE_HI.a(b.hover * 0.85 * dim));
                g.round_stroke(rr, radius, BORDER.a(b.hover * 0.65 * dim), 1.0);
            }
            TEXT_2.mix(WHITE, b.hover)
        }
    };
    if b.focus {
        g.round_stroke(rr.inset(-3.0, -3.0), radius + 2.5, BLUE.a(0.9), 2.0);
    }
    let fgc = fg.a(dim);
    if let Some(ic) = b.icon {
        let (tw, _) = g.measure(b.label, ts::BTN, 600.0);
        let total = if b.label.is_empty() {
            17.0
        } else {
            17.0 + 8.0 + tw
        };
        let x0 = rr.cx() - total / 2.0;
        icon(g, ic, x0, rr.cy() - 8.5, 17.0, fgc);
        if !b.label.is_empty() {
            let mut t = ts::BTN;
            t.align = Align::Left;
            g.text(b.label, R::new(x0 + 25.0, rr.y, tw + 4.0, rr.h), t, fgc);
        }
    } else {
        g.text(b.label, rr, ts::BTN, fgc);
    }
}

/// Elevated AmericasM card: grounded shadow, solid fill, crisp 1px border, and subtle top highlight.
pub fn paint_card(g: &mut Gfx, r: R, radius: f32) {
    g.shadow(r, radius, 0.48, 10.0);
    g.round(r, radius, BG_SURFACE);
    g.round_stroke(r, radius, BORDER, 1.0);
    g.fill(
        R::new(r.x + radius, r.y + 1.0, (r.w - radius * 2.0).max(0.0), 1.0),
        TOP_HIGHLIGHT,
    );
}

/// Visual player capacity fill bar (flat green, amber >= 85%, red when full).
pub fn paint_capacity_bar(g: &mut Gfx, r: R, players: u16, max_players: u16) {
    let rad = r.h / 2.0;
    g.round(r, rad, BG_INSET);
    let frac = if max_players == 0 {
        0.0
    } else {
        (f32::from(players) / f32::from(max_players)).clamp(0.0, 1.0)
    };
    if players > 0 && max_players > 0 {
        let fw = (r.w * frac).max(r.h.max(4.0)).min(r.w);
        let fr = R::new(r.x, r.y, fw, r.h);
        if players >= max_players {
            g.round(fr, rad, DANGER);
        } else if frac >= 0.85 {
            g.round(fr, rad, WARN);
        } else {
            g.round(fr, rad, GREEN);
        }
    }
}

/// Color-coded status dot for latency (online/ping).
pub fn paint_ping_dot(g: &mut Gfx, cx: f32, cy: f32, ms: Option<u32>, online: Option<bool>) {
    let col = match (ms, online) {
        (Some(v), _) => ping_color(v),
        (None, Some(true)) => OK,
        _ => TEXT_3,
    };
    g.circle(cx, cy, 4.5, col.a(0.22));
    g.circle(cx, cy, 3.0, col);
}

/// Clean vector toggle pill (e.g. Hide Empty / Hide Full) with rounded check box.
pub fn paint_toggle_pill(
    g: &mut Gfx,
    r: R,
    label: &str,
    active: bool,
    hover: f32,
    focus: bool,
) {
    let bg = if active {
        GREEN_DEEP.a(0.32).mix(GREEN.a(0.38), hover)
    } else {
        BG_INSET_SOFT.mix(BG_SURFACE_HI, hover * 0.7)
    };
    let border = if active {
        GREEN_HI.a(0.75)
    } else {
        BORDER.mix(hex(0x465872), hover)
    };
    g.round(r, 8.0, bg);
    g.round_stroke(r, 8.0, border, 1.0);
    let box_r = R::new(r.x + 10.0, r.cy() - 7.0, 14.0, 14.0);
    if active {
        g.round(box_r, 4.0, GREEN);
        icon(g, Icon::Check, box_r.x + 1.5, box_r.y + 1.5, 11.0, WHITE);
    } else {
        g.round(box_r, 4.0, BG_INSET);
        g.round_stroke(box_r, 4.0, BORDER.mix(TEXT_2, hover * 0.5), 1.0);
    }
    g.text(
        label,
        R::new(box_r.right() + 7.0, r.y, (r.w - 34.0).max(0.0), r.h),
        left(ts::SMALL_M),
        if active { WHITE } else { TEXT_2.mix(TEXT, hover) },
    );
    if focus {
        g.round_stroke(r.inset(-2.5, -2.5), 10.0, BLUE.a(0.9), 2.0);
    }
}

/// A two-state switch; `on` is the animated position in 0..1.
pub fn paint_toggle(g: &mut Gfx, r: R, on: f32, hover: f32, focus: bool) {
    let track = R::new(r.x, r.cy() - 12.0, 44.0, 24.0);
    g.round(
        track,
        12.0,
        hex(0x3A475A)
            .mix(GREEN, on)
            .mix(C::rgb(255, 255, 255), hover * 0.06),
    );
    let kx = track.x + 12.0 + on * 20.0;
    g.circle(kx, track.cy() + 0.6, 9.4, C::rgb(0, 0, 0).a(0.25));
    g.circle(kx, track.cy(), 9.0, C::rgb(255, 255, 255).mix(TEXT, 0.2));
    if focus {
        g.round_stroke(track.inset(-3.0, -3.0), 15.0, BLUE.a(0.9), 2.0);
    }
}

/// Single-line editable text with caret and selection.
#[derive(Default)]
pub struct TextBox {
    pub text: String,
    /// Caret and selection anchor as char indices.
    pub caret: usize,
    pub anchor: usize,
    pub scroll: f32,
}

impl TextBox {
    pub fn new(text: &str) -> Self {
        let n = text.chars().count();
        Self {
            text: text.to_owned(),
            caret: n,
            anchor: n,
            ..Default::default()
        }
    }

    fn len(&self) -> usize {
        self.text.chars().count()
    }

    fn byte(&self, ci: usize) -> usize {
        self.text
            .char_indices()
            .nth(ci)
            .map_or(self.text.len(), |(b, _)| b)
    }

    pub fn utf16(&self, ci: usize) -> u32 {
        self.text
            .chars()
            .take(ci)
            .map(char::len_utf16)
            .sum::<usize>() as u32
    }

    pub fn char_at_utf16(&self, u: u32) -> usize {
        let mut acc = 0u32;
        for (i, ch) in self.text.chars().enumerate() {
            if acc >= u {
                return i;
            }
            acc += ch.len_utf16() as u32;
        }
        self.len()
    }

    pub fn has_selection(&self) -> bool {
        self.caret != self.anchor
    }

    pub fn selection(&self) -> (usize, usize) {
        (self.caret.min(self.anchor), self.caret.max(self.anchor))
    }

    pub fn selected_text(&self) -> String {
        let (a, b) = self.selection();
        self.text.chars().skip(a).take(b - a).collect()
    }

    pub fn set(&mut self, text: &str) {
        self.text = text.to_owned();
        self.caret = self.len();
        self.anchor = self.caret;
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.caret = self.len();
    }

    fn delete_selection(&mut self) -> bool {
        if !self.has_selection() {
            return false;
        }
        let (a, b) = self.selection();
        let (ba, bb) = (self.byte(a), self.byte(b));
        self.text.replace_range(ba..bb, "");
        self.caret = a;
        self.anchor = a;
        true
    }

    /// Inserts typed or pasted text (control characters and newlines are dropped).
    pub fn insert(&mut self, s: &str, max_chars: usize) -> bool {
        let clean: String = s.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            return false;
        }
        self.delete_selection();
        let room = max_chars.saturating_sub(self.len());
        let clean: String = clean.chars().take(room).collect();
        if clean.is_empty() {
            return true;
        }
        let b = self.byte(self.caret);
        self.text.insert_str(b, &clean);
        self.caret += clean.chars().count();
        self.anchor = self.caret;
        true
    }

    pub fn backspace(&mut self, word: bool) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.caret == 0 {
            return false;
        }
        self.anchor = if word {
            self.word_left()
        } else {
            self.caret - 1
        };
        self.delete_selection()
    }

    pub fn delete(&mut self, word: bool) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.caret >= self.len() {
            return false;
        }
        self.anchor = if word {
            self.word_right()
        } else {
            self.caret + 1
        };
        self.delete_selection()
    }

    fn word_left(&self) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        let mut i = self.caret;
        while i > 0 && !chars[i - 1].is_alphanumeric() {
            i -= 1;
        }
        while i > 0 && chars[i - 1].is_alphanumeric() {
            i -= 1;
        }
        i
    }

    fn word_right(&self) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        let mut i = self.caret;
        while i < chars.len() && chars[i].is_alphanumeric() {
            i += 1;
        }
        while i < chars.len() && !chars[i].is_alphanumeric() {
            i += 1;
        }
        i
    }

    /// Moves the caret. `dir` -1 / 1 for left/right, -2 / 2 for home/end.
    pub fn move_caret(&mut self, dir: i32, word: bool, extend: bool) {
        if !extend && self.has_selection() && dir.abs() == 1 {
            let (a, b) = self.selection();
            self.caret = if dir < 0 { a } else { b };
            self.anchor = self.caret;
            return;
        }
        self.caret = match dir {
            -2 => 0,
            2 => self.len(),
            -1 if word => self.word_left(),
            1 if word => self.word_right(),
            -1 => self.caret.saturating_sub(1),
            _ => (self.caret + 1).min(self.len()),
        };
        if !extend {
            self.anchor = self.caret;
        }
    }
}

/// Paints a text box. `r` is the full field; returns the inner text rect.
#[allow(clippy::too_many_arguments)]
pub fn paint_textbox(
    g: &mut Gfx,
    r: R,
    tb: &mut TextBox,
    t: T,
    placeholder: &str,
    focused: bool,
    hover: f32,
    focus_anim: f32,
    caret_on: bool,
    lead_icon: Option<Icon>,
) -> R {
    g.round(r, 10.0, BG_INSET);
    g.round_stroke(
        r,
        10.0,
        BORDER.mix(hex(0x46566E), hover).mix(GREEN_HI, focus_anim),
        1.0 + focus_anim * 0.5,
    );
    if focus_anim > 0.01 {
        g.round_stroke(r.inset(-3.0, -3.0), 13.0, GREEN.a(0.22 * focus_anim), 3.0);
    }
    let mut x = r.x + 14.0;
    if let Some(ic) = lead_icon {
        icon(g, ic, x, r.cy() - 9.0, 18.0, TEXT_3.mix(TEXT_2, focus_anim));
        x += 28.0;
    }
    let inner = R::new(x, r.y, r.right() - x - 12.0, r.h);
    let mut tt = t;
    tt.valign = VAlign::Center;
    tt.ellipsis = false;
    if tb.text.is_empty() {
        g.text(
            placeholder,
            inner,
            T {
                ellipsis: true,
                ..tt
            },
            TEXT_3,
        );
    }
    let caret_x = g.caret_x(&tb.text, tt, tb.utf16(tb.caret));
    // Keep the caret visible inside the field.
    if caret_x - tb.scroll > inner.w - 4.0 {
        tb.scroll = caret_x - inner.w + 4.0;
    } else if caret_x - tb.scroll < 0.0 {
        tb.scroll = caret_x.max(0.0);
    }
    let (full_w, _) = g.measure(&tb.text, tt, 100_000.0);
    if full_w - tb.scroll < inner.w - 4.0 {
        tb.scroll = (full_w - inner.w + 4.0).max(0.0);
    }
    g.push_clip(inner.inset(0.0, 2.0));
    if focused && tb.has_selection() {
        let (a, b) = tb.selection();
        let xa = g.caret_x(&tb.text, tt, tb.utf16(a));
        let xb = g.caret_x(&tb.text, tt, tb.utf16(b));
        g.round(
            R::new(
                inner.x + xa - tb.scroll,
                r.cy() - t.size * 0.75,
                xb - xa,
                t.size * 1.5,
            ),
            3.0,
            BLUE.a(0.35),
        );
    }
    if !tb.text.is_empty() {
        g.text(
            &tb.text,
            R::new(inner.x - tb.scroll, r.y, 100_000.0, r.h),
            tt,
            TEXT,
        );
    }
    if focused && caret_on {
        let cx = (inner.x + caret_x - tb.scroll).round();
        g.fill(R::new(cx, r.cy() - t.size * 0.68, 1.6, t.size * 1.36), TEXT);
    }
    g.pop_clip();
    inner
}

/// Short human text for a ping in ms with its color.
pub fn ping_color(ms: u32) -> C {
    if ms < 60 {
        OK
    } else if ms < 140 {
        WARN
    } else {
        DANGER
    }
}

/// Left-aligned, vertically centered single-line text style helper.
pub fn left(t: T) -> T {
    let mut t = t;
    t.align = Align::Left;
    t.valign = VAlign::Center;
    t
}

/// The AmericasM folded-ribbon "A" mark (assets/americasm-logo.svg), drawn as
/// vectors so it stays sharp at any size and DPI. `size` is the glyph width.
pub fn logo_mark(g: &mut Gfx, x: f32, y: f32, size: f32, opacity: f32) {
    const SHAPES: [(&[(f32, f32)], u32); 6] = [
        (&[(148.0, 44.0), (126.0, 96.0), (138.0, 122.0)], 0x436C12),
        (
            &[(148.0, 44.0), (182.0, 122.0), (138.0, 122.0), (126.0, 96.0)],
            0x5B8E1C,
        ),
        (
            &[
                (82.0, 212.0),
                (104.0, 158.0),
                (144.0, 136.0),
                (156.0, 168.0),
            ],
            0xDCE2E8,
        ),
        (&[(82.0, 212.0), (104.0, 158.0), (112.0, 174.0)], 0xB5C0CC),
        (
            &[
                (144.0, 136.0),
                (196.0, 154.0),
                (218.0, 212.0),
                (174.0, 212.0),
                (156.0, 168.0),
            ],
            0xFFFFFF,
        ),
        (
            &[(38.0, 212.0), (108.0, 44.0), (148.0, 44.0), (82.0, 212.0)],
            0xFFFFFF,
        ),
    ];
    let s = size / 180.0;
    let oy = y + (size - 168.0 * s) / 2.0;
    for (pts, col) in SHAPES {
        let p: Vec<(f32, f32)> = pts
            .iter()
            .map(|(px, py)| (x + (px - 38.0) * s, oy + (py - 44.0) * s))
            .collect();
        g.polygon(&p, hex(col).a(opacity));
    }
}
