//! In-Game Startup Server Browser shell, Server List + Animated Slide-Over Inspector Drawer,
//! Direct Connect view with live UDP ping preview, Settings view, Cinematic Loading Screen,
//! Disconnect recovery modal, and crisp AA vector iconography.

use super::browser_home::favorite_mark;
use super::hero_art::{HeroSurfaceKind, blit_cached_hero};
use super::*;

const FONT: OverlayFont = OverlayFont::Outfit;

/// Vector icons rasterized cleanly at native physical DPI via AA lines, circles, and polygons.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum NavIcon {
    Home,
    Servers,
    Star,
    History,
    DirectConnect,
    Settings,
    Search,
    Refresh,
    Close,
    Play,
    Check,
    Copy,
    Shield,
}

/// Draws a 24-unit vector icon scaled into a `size x size` logical box at `(x, y)`.
pub(super) fn draw_icon(
    canvas: &mut OverlayCanvas,
    icon: NavIcon,
    x: i32,
    y: i32,
    size: i32,
    col: [u8; 4],
) {
    let s = (size as f32) / 24.0;
    let ox = x as f32;
    let oy = y as f32;
    let p = |ux: f32, uy: f32| (ox + ux * s, oy + uy * s);
    let lw = (1.85 * s).max(1.25);

    match icon {
        NavIcon::Home => {
            let (ax, ay) = p(3.5, 11.2);
            let (bx, by) = p(12.0, 4.0);
            let (cx, cy) = p(20.5, 11.2);
            canvas.draw_aa_line(ax, ay, bx, by, lw, col);
            canvas.draw_aa_line(bx, by, cx, cy, lw, col);
            let (l0x, l0y) = p(6.0, 9.5);
            let (l1x, l1y) = p(6.0, 19.5);
            let (r0x, r0y) = p(18.0, 9.5);
            let (r1x, r1y) = p(18.0, 19.5);
            canvas.draw_aa_line(l0x, l0y, l1x, l1y, lw, col);
            canvas.draw_aa_line(r0x, r0y, r1x, r1y, lw, col);
            canvas.draw_aa_line(l1x, l1y, r1x, r1y, lw, col);
        }
        NavIcon::Servers => {
            let (cx, cy) = p(12.0, 12.0);
            canvas.stroke_circle(cx, cy, 8.2 * s, lw, col);
            let (hl0, hy) = p(4.0, 12.0);
            let (hl1, _) = p(20.0, 12.0);
            canvas.draw_aa_line(hl0, hy, hl1, hy, lw * 0.85, col);
            let (vx, vy0) = p(12.0, 4.0);
            let (_, vy1) = p(12.0, 20.0);
            canvas.draw_aa_line(vx, vy0, vx, vy1, lw * 0.85, col);
        }
        NavIcon::Star => {
            let star = [
                (12.0, 3.5),
                (14.5, 9.0),
                (20.5, 9.4),
                (15.8, 13.4),
                (17.4, 19.4),
                (12.0, 16.0),
                (6.6, 19.4),
                (8.2, 13.4),
                (3.5, 9.4),
                (9.5, 9.0),
            ];
            for i in 0..star.len() {
                let (x0, y0) = p(star[i].0, star[i].1);
                let (x1, y1) = p(star[(i + 1) % star.len()].0, star[(i + 1) % star.len()].1);
                canvas.draw_aa_line(x0, y0, x1, y1, lw * 0.85, col);
            }
        }
        NavIcon::History => {
            let (cx, cy) = p(12.0, 12.0);
            canvas.stroke_circle(cx, cy, 8.2 * s, lw, col);
            let (hx, hy) = p(12.0, 7.2);
            let (mx, my) = p(15.8, 14.0);
            canvas.draw_aa_line(cx, cy, hx, hy, lw, col);
            canvas.draw_aa_line(cx, cy, mx, my, lw, col);
        }
        NavIcon::DirectConnect => {
            let (a0, a1) = p(10.0, 14.0);
            let (b0, b1) = p(14.0, 10.0);
            canvas.draw_aa_line(a0, a1, b0, b1, lw, col);
            let (c0, c1) = p(7.0, 17.0);
            let (d0, d1) = p(10.8, 13.2);
            canvas.draw_aa_line(c0, c1, d0, d1, lw, col);
            let (e0, e1) = p(13.2, 10.8);
            let (f0, f1) = p(17.0, 7.0);
            canvas.draw_aa_line(e0, e1, f0, f1, lw, col);
            canvas.stroke_circle(ox + 7.6 * s, oy + 16.4 * s, 3.6 * s, lw, col);
            canvas.stroke_circle(ox + 16.4 * s, oy + 7.6 * s, 3.6 * s, lw, col);
        }
        NavIcon::Settings => {
            for &(row_y, knob_x) in &[(7.0, 9.0), (12.0, 15.5), (17.0, 10.5)] {
                let (x0, y0) = p(4.0, row_y);
                let (x1, _) = p(20.0, row_y);
                canvas.draw_aa_line(x0, y0, x1, y0, lw * 0.9, col);
                canvas.fill_circle(ox + knob_x * s, oy + row_y * s, 2.3 * s, col);
            }
        }
        NavIcon::Search => {
            let (cx, cy) = p(10.5, 10.5);
            canvas.stroke_circle(cx, cy, 5.8 * s, lw, col);
            let (hx0, hy0) = p(14.8, 14.8);
            let (hx1, hy1) = p(19.8, 19.8);
            canvas.draw_aa_line(hx0, hy0, hx1, hy1, lw * 1.1, col);
        }
        NavIcon::Refresh => {
            let (cx, cy) = p(12.0, 12.0);
            canvas.stroke_circle(cx, cy, 7.0 * s, lw, col);
            let (a0, a1) = p(16.0, 5.2);
            let (a2, a3) = p(19.5, 6.2);
            let (a4, a5) = p(17.2, 9.6);
            canvas.draw_aa_line(a0, a1, a2, a3, lw, col);
            canvas.draw_aa_line(a2, a3, a4, a5, lw, col);
        }
        NavIcon::Close => {
            let (a0, a1) = p(6.5, 6.5);
            let (b0, b1) = p(17.5, 17.5);
            let (c0, c1) = p(17.5, 6.5);
            let (d0, d1) = p(6.5, 17.5);
            canvas.draw_aa_line(a0, a1, b0, b1, lw, col);
            canvas.draw_aa_line(c0, c1, d0, d1, lw, col);
        }
        NavIcon::Play => {
            let tri = [p(7.5, 4.8), p(19.2, 12.0), p(7.5, 19.2)];
            canvas.fill_polygon(&tri, col);
        }
        NavIcon::Check => {
            let (a0, a1) = p(5.0, 12.5);
            let (b0, b1) = p(10.0, 17.5);
            let (c0, c1) = p(19.0, 7.2);
            canvas.draw_aa_line(a0, a1, b0, b1, lw * 1.15, col);
            canvas.draw_aa_line(b0, b1, c0, c1, lw * 1.15, col);
        }
        NavIcon::Copy => {
            let back = [p(5.0, 5.0), p(14.5, 5.0), p(14.5, 14.5), p(5.0, 14.5)];
            for i in 0..4 {
                let (x0, y0) = back[i];
                let (x1, y1) = back[(i + 1) % 4];
                canvas.draw_aa_line(x0, y0, x1, y1, lw * 0.85, col);
            }
            let front = [p(9.5, 9.5), p(19.0, 9.5), p(19.0, 19.0), p(9.5, 19.0)];
            for i in 0..4 {
                let (x0, y0) = front[i];
                let (x1, y1) = front[(i + 1) % 4];
                canvas.draw_aa_line(x0, y0, x1, y1, lw * 0.85, col);
            }
        }
        NavIcon::Shield => {
            let pts = [
                p(12.0, 3.6),
                p(19.0, 6.6),
                p(18.2, 14.0),
                p(12.0, 20.4),
                p(5.8, 14.0),
                p(5.0, 6.6),
            ];
            for i in 0..pts.len() {
                let (x0, y0) = pts[i];
                let (x1, y1) = pts[(i + 1) % pts.len()];
                canvas.draw_aa_line(x0, y0, x1, y1, lw * 0.95, col);
            }
        }
    }
}

/// Draws a standard rounded card frame with crisp `1px` border and subtle top inner specular edge.
pub(super) fn draw_card_frame(canvas: &mut OverlayCanvas, rect: HitRect, hover: f32) {
    let top = mix_rgba([0x24, 0x2E, 0x3C, 0xFF], [0x2B, 0x36, 0x46, 0xFF], hover);
    let bot = mix_rgba(COL_BG_CARD, COL_BG_HOVER, hover * 0.65);
    let border = mix_rgba(COL_BORDER, [0x46, 0x5B, 0x76, 0xFF], hover);
    canvas.round_rect_sheen(
        rect.x,
        rect.y,
        rect.w,
        rect.h,
        3,
        top,
        bot,
        Some(border),
        Some(COL_TOP_HIGHLIGHT),
    );
}

/// Draws a compact rounded pill badge (`11px` SemiBold) and returns its width.
pub(super) fn draw_pill_badge(
    canvas: &mut OverlayCanvas,
    x: i32,
    y: i32,
    label: &str,
    bg: [u8; 4],
    border: [u8; 4],
    fg: [u8; 4],
) -> i32 {
    let (tw, th) = canvas.text_size(label, FONT, 11, 600);
    let pw = tw + 14;
    let ph = 22;
    canvas.round_rect(x, y, pw, ph, 3, Some(bg), Some(border));
    canvas.draw_text_styled(x + 7, y + (ph - th) / 2, label, FONT, 11, 600, fg);
    pw
}

/// Draws a visual player capacity fill bar (`#11161E` track + `#5B8E1C` / `#E0A326` / `#D94444` fill).
pub(super) fn draw_capacity_bar(
    canvas: &mut OverlayCanvas,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    players: u16,
    max_players: u16,
) {
    let r = (h / 2).max(2);
    canvas.round_rect(x, y, w, h, r, Some(COL_BG_INSET), None);
    if max_players == 0 || players == 0 {
        return;
    }
    let frac = (f32::from(players) / f32::from(max_players)).clamp(0.0, 1.0);
    let fill_w = ((w as f32) * frac).round() as i32;
    if fill_w <= 0 {
        return;
    }
    let fill_col = if frac >= 0.96 {
        COL_DANGER
    } else if frac >= 0.80 {
        COL_STATUS_WARN
    } else {
        COL_ACCENT_BRAND
    };
    canvas.round_rect(x, y, fill_w.clamp(h, w), h, r, Some(fill_col), None);
}

/// Draws a color-coded AA ping dot + tabular ms reading.
pub(super) fn draw_ping_indicator(
    canvas: &mut OverlayCanvas,
    x: i32,
    y: i32,
    ping_ms: Option<u32>,
) {
    let (label, col) = format_ping_badge(ping_ms);
    let (_, th) = canvas.text_size(&label, FONT, 13, 600);
    canvas.fill_circle((x + 5) as f32, (y + th / 2 + 1) as f32, 3.6, col);
    canvas.draw_text_styled(x + 14, y, &label, FONT, 13, 600, col);
}

/// Draws a rounded `#11161E` text input field with optional leading icon and a crisp `2px`
/// blinking vertical cursor bar (steady under `reduced_motion`; zero raw `|` or `_` characters).
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_text_input_field(
    canvas: &mut OverlayCanvas,
    rect: HitRect,
    value: &str,
    placeholder: &str,
    focused: bool,
    hover: f32,
    caret_epoch: Instant,
    reduced_motion: bool,
    font: OverlayFont,
    leading_icon: Option<NavIcon>,
) {
    let bg = mix_rgba(COL_BG_INSET, [0x15, 0x1C, 0x26, 0xFF], hover);
    let border = if focused {
        COL_ACCENT_BLUE
    } else {
        mix_rgba(COL_BORDER, [0x45, 0x57, 0x70, 0xFF], hover)
    };
    canvas.round_rect(rect.x, rect.y, rect.w, rect.h, 3, Some(bg), Some(border));

    let text_x = if let Some(ic) = leading_icon {
        draw_icon(
            canvas,
            ic,
            rect.x + 12,
            rect.y + (rect.h - 16) / 2,
            16,
            if focused {
                COL_ACCENT_BLUE
            } else {
                COL_TEXT_MUTED
            },
        );
        rect.x + 36
    } else {
        rect.x + 14
    };

    let show_placeholder = value.is_empty() && !focused;
    let display = if show_placeholder { placeholder } else { value };
    let text_col = if show_placeholder {
        COL_TEXT_MUTED
    } else {
        COL_TEXT_PRIMARY
    };
    let max_text_w = (rect.x + rect.w - text_x - 14).max(20);
    let (tw, th) = canvas.text_size(display, font, 14, 500);
    let ty = rect.y + (rect.h - th) / 2;
    canvas.draw_text_clipped(text_x, ty, max_text_w, display, font, 14, 500, text_col);

    let caret_on = reduced_motion || ((caret_epoch.elapsed().as_millis() / 500) & 1) == 0;
    if focused && caret_on {
        let caret_x = text_x + tw.min(max_text_w - 3) + 2;
        let caret_h = (rect.h - 16).clamp(14, 20);
        let caret_y = rect.y + (rect.h - caret_h) / 2;
        canvas.fill_rect(caret_x, caret_y, 2, caret_h, COL_ACCENT_BLUE);
    }
}

/// Word-wraps `text` into lines no wider than `max_w` at `px_size`. A word longer than a whole
/// line is broken between characters, so no line is ever wider than `max_w`.
fn wrap_words(
    canvas: &OverlayCanvas,
    font: OverlayFont,
    text: &str,
    max_w: i32,
    px_size: u16,
    weight: u16,
) -> Vec<String> {
    // Measure at the size the canvas really draws (scaled on 1440p and 4K), so a line that
    // "fits" here is never clipped by rounding when it is drawn.
    let max_w = canvas.to_phys(max_w);
    let px_size = canvas.physical_font_size(px_size);
    let width = |s: &str| OverlayCanvas::measure_text(s, font, px_size, weight).0;
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let candidate = if current.is_empty() {
            word.to_owned()
        } else {
            format!("{current} {word}")
        };
        if width(&candidate) <= max_w {
            current = candidate;
            continue;
        }
        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
        }
        if width(word) <= max_w {
            current = word.to_owned();
            continue;
        }
        for ch in word.chars() {
            let mut next = current.clone();
            next.push(ch);
            if !current.is_empty() && width(&next) > max_w {
                lines.push(std::mem::replace(&mut current, ch.to_string()));
            } else {
                current = next;
            }
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// The headline part of a server name. Owners often pack taglines into the name
/// ("Harbor City RP | Serious RP | Custom Economy"); cards and list rows show the part before
/// the first " | " or " - " and the server drawer shows the whole name, so nothing is lost.
pub(super) fn server_title(name: &str) -> &str {
    let cut = [" | ", " - ", " — ", " – "]
        .iter()
        .filter_map(|sep| name.find(sep))
        .min()
        .unwrap_or(name.len());
    let title = name[..cut].trim();
    if title.is_empty() { name.trim() } else { title }
}

/// A link as people say it: no `https://`, no `www.` and no trailing slash
/// (`https://www.example.com/` reads `example.com`).
pub(super) fn display_link(url: &str) -> String {
    let t = url.trim();
    let t = t
        .strip_prefix("https://")
        .or_else(|| t.strip_prefix("http://"))
        .unwrap_or(t);
    let t = t.strip_prefix("www.").unwrap_or(t);
    t.trim_end_matches('/').to_owned()
}

/// Smallest font size text is shrunk to: below this it gets hard to read at 720p, so boxes
/// grow instead. Text that starts smaller than this is never shrunk.
pub(super) const MIN_TEXT_PX: u16 = 12;

/// The size `px_size` text may shrink to.
fn min_text_px(px_size: u16) -> u16 {
    px_size.min(MIN_TEXT_PX)
}

/// Height of the box `text` needs at `max_w`: `pref_h` when it fits there (shrinking no lower
/// than 12 px), otherwise as many 12 px lines as it takes. Callers grow their row or card by
/// the difference instead of letting text get smaller or cut.
pub(super) fn text_box_height(
    canvas: &OverlayCanvas,
    font: OverlayFont,
    text: &str,
    max_w: i32,
    pref_h: i32,
    px_size: u16,
    weight: u16,
) -> i32 {
    if text_fits_box(canvas, font, text, max_w, pref_h, px_size, weight) {
        return pref_h;
    }
    let px = min_text_px(px_size);
    (wrap_words(canvas, font, text, max_w, px, weight).len() as i32 * wrapped_line_step(px))
        .max(pref_h)
}

/// Line height for wrapped text at `px`.
pub(super) fn wrapped_line_step(px: u16) -> i32 {
    i32::from(px) + 6
}

/// Draws `text` word-wrapped inside a `max_w` x `max_h` box and returns the height used.
/// It keeps `px_size` while the lines fit in the box; otherwise it is drawn smaller, so more
/// lines fit in the same height, down to 12 px. Nothing is ever shortened or cut: text too
/// long even at 12 px runs below the box (size the box with [`text_box_height`]).
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_text_box(
    canvas: &mut OverlayCanvas,
    x: i32,
    y: i32,
    max_w: i32,
    max_h: i32,
    text: &str,
    font: OverlayFont,
    px_size: u16,
    weight: u16,
    color: [u8; 4],
) -> i32 {
    if max_w <= 0 || text.trim().is_empty() {
        return 0;
    }
    let floor = min_text_px(px_size);
    let mut px = px_size;
    let lines = loop {
        let rows = (max_h / wrapped_line_step(px)).max(1) as usize;
        let lines = wrap_words(canvas, font, text, max_w, px, weight);
        if lines.len() <= rows {
            break lines;
        }
        if px <= floor {
            #[cfg(test)]
            note_text_cut(text);
            break lines;
        }
        px -= 1;
    };
    let step = wrapped_line_step(px);
    for (i, line) in lines.iter().enumerate() {
        canvas.draw_text_clipped(x, y + i as i32 * step, max_w, line, font, px, weight, color);
    }
    lines.len() as i32 * step
}

/// Whether `text` fits word-wrapped in a `max_w` x `max_h` box at some size from `px_size`
/// down to 8 px.
pub(super) fn text_fits_box(
    canvas: &OverlayCanvas,
    font: OverlayFont,
    text: &str,
    max_w: i32,
    max_h: i32,
    px_size: u16,
    weight: u16,
) -> bool {
    text_fits_box_from(canvas, font, text, max_w, max_h, px_size, min_text_px(px_size), weight)
}

/// Like [`text_fits_box`], shrinking no further than `min_px`.
#[allow(clippy::too_many_arguments)]
fn text_fits_box_from(
    canvas: &OverlayCanvas,
    font: OverlayFont,
    text: &str,
    max_w: i32,
    max_h: i32,
    px_size: u16,
    min_px: u16,
    weight: u16,
) -> bool {
    (min_px.min(px_size)..=px_size).rev().any(|px| {
        let rows = (max_h / wrapped_line_step(px)).max(1) as usize;
        wrap_words(canvas, font, text, max_w, px, weight).len() <= rows
    })
}

/// Draws a server's description in a `max_w` x `max_h` slot under its name, whole and at its
/// normal 12 px. A description too long for the slot is left out (the server drawer shows all
/// of it) so cards and rows stay uncluttered; a server with no description shows its address.
/// Nothing is cut or shortened. Returns the height used.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_description_or_address(
    canvas: &mut OverlayCanvas,
    x: i32,
    y: i32,
    max_w: i32,
    max_h: i32,
    description: Option<&str>,
    address: Option<&str>,
    color: [u8; 4],
) -> i32 {
    let max_h = max_h.max(wrapped_line_step(12));
    if let Some(desc) = description.map(str::trim).filter(|d| !d.is_empty())
        && text_fits_box_from(canvas, FONT, desc, max_w, max_h, 12, 12, 400)
    {
        return draw_text_box(canvas, x, y, max_w, max_h, desc, FONT, 12, 400, color);
    }
    let Some(address) = address.filter(|_| description.is_none_or(|d| d.trim().is_empty())) else {
        return 0;
    };
    let address_h = text_box_height(canvas, FONT, address, max_w, wrapped_line_step(12), 12, 400);
    draw_text_box(canvas, x, y, max_w, address_h, address, FONT, 12, 400, color)
}

/// Word-wraps `text` into the height of `max_lines` lines at `px_size` (see [`draw_text_box`]).
#[allow(clippy::too_many_arguments)]
fn draw_wrapped_lines(
    canvas: &mut OverlayCanvas,
    x: i32,
    y: i32,
    max_w: i32,
    text: &str,
    px_size: u16,
    weight: u16,
    color: [u8; 4],
    max_lines: usize,
) -> i32 {
    let max_h = max_lines.max(1) as i32 * wrapped_line_step(px_size);
    draw_text_box(canvas, x, y, max_w, max_h, text, FONT, px_size, weight, color)
}

impl StandaloneOverlayUi {
    /// In-Game Startup Browser shell with left nav rail, top status bar, and 4 views.
    pub(super) fn render_startup_browser_shell(&mut self, canvas: &mut OverlayCanvas) {
        // Incremental opaque dirty-diff: full upload on frame 1 / resize, localized boxes on micro-updates.
        canvas.begin_opaque_diff(COL_BG_APP);

        let w = canvas.width as i32;
        let h = canvas.height as i32;
        let rail_w = if w >= 1200 { 224 } else { 186 };
        let top_h = 56;
        let total_servers = self.servers.len();
        let total_players: usize = self.servers.iter().map(|s| usize::from(s.players)).sum();

        // 1. Left Navigation Rail.
        self.render_left_nav_rail(canvas, rail_w, h, total_servers);

        // 2. Top Status Bar (spanning right of left rail).
        let main_x = rail_w;
        let main_w = (w - rail_w).max(320);
        self.render_shell_topbar(canvas, main_x, main_w, top_h, total_servers, total_players);

        // 3. Optional Quick Direct Connect drawer strip directly beneath top bar.
        let dc_bar_h = if self.direct_connect_open {
            self.render_quick_direct_connect_bar(canvas, main_x, top_h, main_w);
            58
        } else {
            0
        };

        // 4. Active Content View.
        let content_y = top_h + dc_bar_h;
        let content_h = (h - content_y).max(200);
        match self.browser_view {
            BrowserView::Home => {
                self.render_browser_home_content(
                    canvas,
                    main_x,
                    content_y,
                    main_w,
                    content_h,
                );
            }
            BrowserView::ServerList => {
                self.render_servers_view(
                    canvas,
                    main_x,
                    content_y,
                    main_w,
                    content_h,
                    total_players,
                );
            }
            BrowserView::DirectConnect => {
                self.render_direct_connect_view(canvas, main_x, content_y, main_w, content_h);
            }
            BrowserView::Settings => {
                self.render_settings_view(canvas, main_x, content_y, main_w, content_h);
            }
        }

        // 5. Unexpected Disconnect / TOFU Key-Changed Recovery Modal.
        self.render_disconnect_modal_shell(canvas, w, h);
    }

    fn render_left_nav_rail(
        &mut self,
        canvas: &mut OverlayCanvas,
        rail_w: i32,
        h: i32,
        total_servers: usize,
    ) {
        canvas.fill_rect(0, 0, rail_w, h, COL_BG_RAIL);
        canvas.fill_rect(rail_w - 1, 0, 1, h, COL_BORDER);

        // Brand lockup at top of rail (clicking returns to Home).
        let brand_rect = HitRect::new(14, 12, rail_w - 28, 52);
        let brand_hov = self.hover_mix(HitAction::SelectHome);
        if brand_hov > 0.01 {
            canvas.round_rect(
                brand_rect.x,
                brand_rect.y,
                brand_rect.w,
                brand_rect.h,
                3,
                Some(mix_rgba(COL_BG_RAIL, COL_BG_SURFACE, brand_hov)),
                None,
            );
        }
        canvas.draw_a1_logo_mark(22, 21, 34);
        canvas.draw_text_styled(64, 19, "AmericasM", FONT, 18, 700, COL_TEXT_CRISP);
        canvas.draw_text_styled(65, 42, "MULTIPLAYER", FONT, 10, 600, COL_TEXT_MUTED);
        self.hit_rects.push((brand_rect, HitAction::SelectHome));

        // Divider under brand slot.
        canvas.fill_rect(16, 74, rail_w - 32, 1, [0x24, 0x2F, 0x3E, 0xFF]);

        let fav_count = self
            .browser_store
            .favorites()
            .len()
            .max(self.favorites.len());
        let recent_count = self.browser_store.recent_history(32).len();

        let nav_items: [(&str, NavIcon, Option<usize>, HitAction); 6] = [
            ("Home", NavIcon::Home, None, HitAction::SelectHome),
            (
                "Servers",
                NavIcon::Servers,
                Some(total_servers),
                HitAction::SelectTab(BrowserTab::All),
            ),
            (
                "Favorites",
                NavIcon::Star,
                Some(fav_count),
                HitAction::SelectTab(BrowserTab::Favorites),
            ),
            (
                "History",
                NavIcon::History,
                Some(recent_count),
                HitAction::SelectTab(BrowserTab::Recent),
            ),
            (
                "Direct Connect",
                NavIcon::DirectConnect,
                None,
                HitAction::SelectDirectConnectView,
            ),
            (
                "Settings",
                NavIcon::Settings,
                None,
                HitAction::SelectBrowserSettings,
            ),
        ];

        let nav_top = 92;
        let item_h = 42;
        let item_step = 48;
        let active_idx = self.active_nav_index();
        let nav_t = self.ease(self.anim.nav_since, ANIM_NAV_MS);
        let prev_y = (nav_top + i32::from(self.anim.nav_prev) * item_step) as f32;
        let target_y = (nav_top + i32::from(active_idx) * item_step) as f32;
        let pill_y = (prev_y + (target_y - prev_y) * nav_t).round() as i32;

        // Animated sliding active rail pill + crisp 3px logo-green left indicator bar.
        canvas.round_rect_sheen(
            12,
            pill_y,
            rail_w - 24,
            item_h,
            3,
            COL_BG_SURFACE,
            COL_BG_CARD,
            Some(COL_BORDER),
            Some(COL_TOP_HIGHLIGHT),
        );
        canvas.round_rect(12, pill_y + 8, 3, item_h - 16, 2, Some(COL_ACCENT_BRAND), None);

        for (i, (label, icon, badge, action)) in nav_items.into_iter().enumerate() {
            let iy = nav_top + i as i32 * item_step;
            let rect = HitRect::new(12, iy, rail_w - 24, item_h);
            let active = active_idx == i as u8;
            let hov = self.hover_mix(action);
            if !active && hov > 0.01 {
                canvas.round_rect(
                    rect.x,
                    rect.y,
                    rect.w,
                    rect.h,
                    3,
                    Some(mix_rgba(COL_BG_RAIL, COL_BG_HOVER, hov * 0.65)),
                    None,
                );
            }
            let icon_col = if active {
                COL_BRAND_BRIGHT
            } else {
                mix_rgba(COL_TEXT_SECONDARY, COL_TEXT_PRIMARY, hov)
            };
            let text_col = if active {
                COL_TEXT_CRISP
            } else {
                mix_rgba(COL_TEXT_SECONDARY, COL_TEXT_PRIMARY, hov)
            };
            draw_icon(canvas, icon, rect.x + 14, rect.y + (item_h - 17) / 2, 17, icon_col);
            let (_, th) = canvas.text_size(label, FONT, 14, 600);
            let badge_space = if badge.is_some() { 42 } else { 12 };
            canvas.draw_text_clipped(
                rect.x + 40,
                rect.y + (item_h - th) / 2,
                rect.w - 40 - badge_space,
                label,
                FONT,
                14,
                if active { 600 } else { 500 },
                text_col,
            );
            if let Some(count) = badge {
                let s = count.to_string();
                let (cw, ch) = canvas.text_size(&s, FONT, 11, 600);
                let pw = (cw + 12).max(24);
                let px = rect.x + rect.w - pw - 10;
                let py = rect.y + (item_h - 20) / 2;
                canvas.round_rect(
                    px,
                    py,
                    pw,
                    20,
                    10,
                    Some(if active { COL_PILL_ACTIVE_BG } else { COL_BG_INSET }),
                    Some(if active { COL_ACCENT_BRAND } else { COL_BORDER }),
                );
                canvas.draw_text_styled(
                    px + (pw - cw) / 2,
                    py + (20 - ch) / 2,
                    &s,
                    FONT,
                    11,
                    600,
                    if active { COL_BRAND_BRIGHT } else { COL_TEXT_SECONDARY },
                );
            }
            self.hit_rects.push((rect, action));
        }

        // Rail bottom client status card (clears bottom-left version watermark cleanly).
        let foot_h = 84;
        let foot_y = h - foot_h - 32;
        if foot_y > nav_top + 6 * item_step + 16 {
            let fr = HitRect::new(12, foot_y, rail_w - 24, foot_h);
            canvas.round_rect(fr.x, fr.y, fr.w, fr.h, 3, Some(COL_BG_INSET), Some(COL_BORDER));
            canvas.draw_text_clipped(
                fr.x + 14,
                fr.y + 12,
                fr.w - 28,
                concat!("AmericasM ", env!("CARGO_PKG_VERSION")),
                FONT,
                12,
                600,
                COL_TEXT_PRIMARY,
            );
            canvas.draw_text_clipped(
                fr.x + 14,
                fr.y + 32,
                fr.w - 28,
                "Connections are encrypted",
                FONT,
                12,
                400,
                COL_TEXT_MUTED,
            );
            let diag_r = HitRect::new(fr.x + 8, fr.y + 54, fr.w - 16, 24);
            let dh = self.hover_mix(HitAction::ClickExportDiagnostics);
            if dh > 0.01 {
                canvas.round_rect(
                    diag_r.x,
                    diag_r.y,
                    diag_r.w,
                    diag_r.h,
                    3,
                    Some(mix_rgba(COL_BG_INSET, COL_BG_HOVER, dh)),
                    None,
                );
            }
            canvas.draw_text_clipped(
                diag_r.x + 6,
                diag_r.y + 5,
                diag_r.w - 12,
                "Diagnostics (F8)",
                FONT,
                11,
                600,
                mix_rgba(COL_TEXT_SECONDARY, COL_TEXT_CRISP, dh),
            );
            self.hit_rects
                .push((diag_r, HitAction::ClickExportDiagnostics));
        }
    }

    fn render_shell_topbar(
        &mut self,
        canvas: &mut OverlayCanvas,
        x0: i32,
        w: i32,
        top_h: i32,
        total_servers: usize,
        total_players: usize,
    ) {
        canvas.fill_rect(x0, 0, w, top_h, COL_BG_SIDEBAR);
        canvas.fill_rect(x0, top_h - 1, w, 1, COL_BORDER);

        // Left: active page title + live directory status or banner.
        let page_title = match self.browser_view {
            BrowserView::Home => "Home",
            BrowserView::ServerList => match self.tab {
                BrowserTab::Favorites => "Favorites",
                BrowserTab::Recent => "Recent History",
                BrowserTab::Whitelisted => "Whitelisted Servers",
                BrowserTab::All | BrowserTab::Public => "Server Browser",
            },
            BrowserView::DirectConnect => "Direct Connect",
            BrowserView::Settings => "Settings",
        };
        let (title_w, title_h) = canvas.text_size(page_title, FONT, 17, 700);
        canvas.draw_text_styled(
            x0 + 24,
            (top_h - title_h) / 2,
            page_title,
            FONT,
            17,
            700,
            COL_TEXT_CRISP,
        );

        // Right-aligned utility controls: Exit | Refresh | + Direct Connect.
        let mut rx = x0 + w - 20;

        // Exit button (rounded, red hover).
        let quit_w = 34;
        rx -= quit_w;
        let quit_r = HitRect::new(rx, 11, quit_w, 34);
        let qh = self.hover_mix(HitAction::ClickQuit);
        canvas.round_rect(
            quit_r.x,
            quit_r.y,
            quit_r.w,
            quit_r.h,
            3,
            Some(mix_rgba(COL_BG_SURFACE, COL_DANGER, qh)),
            Some(mix_rgba(COL_BORDER, COL_DANGER, qh)),
        );
        draw_icon(canvas, NavIcon::Close, quit_r.x + 9, quit_r.y + 9, 16, COL_TEXT_CRISP);
        self.hit_rects.push((quit_r, HitAction::ClickQuit));
        rx -= 10;

        // Refresh pill.
        let ref_w = 96;
        rx -= ref_w;
        let ref_r = HitRect::new(rx, 11, ref_w, 34);
        let rh = self.hover_mix(HitAction::ClickRefresh);
        canvas.round_rect(
            ref_r.x,
            ref_r.y,
            ref_r.w,
            ref_r.h,
            3,
            Some(mix_rgba(COL_BG_SURFACE, COL_BG_HOVER, rh)),
            Some(mix_rgba(COL_BORDER, [0x47, 0x5B, 0x76, 0xFF], rh)),
        );
        draw_icon(
            canvas,
            NavIcon::Refresh,
            ref_r.x + 11,
            ref_r.y + 9,
            16,
            mix_rgba(COL_LOGO_SILVER, COL_TEXT_CRISP, rh),
        );
        let (_, rth) = canvas.text_size("Refresh", FONT, 13, 600);
        canvas.draw_text_styled(
            ref_r.x + 33,
            ref_r.y + (ref_r.h - rth) / 2,
            "Refresh",
            FONT,
            13,
            600,
            COL_TEXT_PRIMARY,
        );
        self.hit_rects.push((ref_r, HitAction::ClickRefresh));
        rx -= 10;

        // + Direct Connect quick toggle pill.
        let dc_label = "+ Direct Connect";
        let (dc_tw, dc_th) = canvas.text_size(dc_label, FONT, 13, 600);
        let dc_w = dc_tw + 24;
        rx -= dc_w;
        let dc_r = HitRect::new(rx, 11, dc_w, 34);
        let dh = self.hover_mix(HitAction::ToggleDirectConnect);
        let dc_bg = if self.direct_connect_open {
            COL_PILL_ACTIVE_BG
        } else {
            mix_rgba(COL_BG_SURFACE, COL_BG_HOVER, dh)
        };
        let dc_border = if self.direct_connect_open {
            COL_ACCENT_BRAND
        } else {
            mix_rgba(COL_BORDER, [0x47, 0x5B, 0x76, 0xFF], dh)
        };
        canvas.round_rect(dc_r.x, dc_r.y, dc_r.w, dc_r.h, 3, Some(dc_bg), Some(dc_border));
        canvas.draw_text_styled(
            dc_r.x + (dc_r.w - dc_tw) / 2,
            dc_r.y + (dc_r.h - dc_th) / 2,
            dc_label,
            FONT,
            13,
            600,
            if self.direct_connect_open {
                COL_BRAND_BRIGHT
            } else {
                COL_TEXT_PRIMARY
            },
        );
        self.hit_rects.push((dc_r, HitAction::ToggleDirectConnect));
        rx -= 14;

        // Live online status badge beside page title if space permits.
        let status_x = x0 + 24 + title_w + 16;
        let status_max_w = rx - status_x - 8;
        if status_max_w >= 160 {
            let (text, dot_col, txt_col) = if let Some(ref banner) = self.status_banner {
                (banner.clone(), COL_STATUS_WARN, COL_STATUS_WARN)
            } else {
                (
                    format!("{total_players} online · {total_servers} servers"),
                    COL_STATUS_ONLINE,
                    COL_TEXT_SECONDARY,
                )
            };
            let (sw, sh) = canvas.text_size(&text, FONT, 12, 500);
            let pill_w = (sw + 38).min(status_max_w);
            canvas.round_rect(
                status_x,
                14,
                pill_w,
                28,
                14,
                Some(COL_BG_INSET),
                Some(COL_BORDER),
            );
            canvas.fill_circle((status_x + 13) as f32, 28.0, 3.3, dot_col);
            canvas.draw_text_clipped(
                status_x + 23,
                14 + (28 - sh) / 2,
                (pill_w - 32).max(16),
                &text,
                FONT,
                12,
                500,
                txt_col,
            );
        }
    }

    fn render_quick_direct_connect_bar(
        &mut self,
        canvas: &mut OverlayCanvas,
        x0: i32,
        y: i32,
        w: i32,
    ) {
        let bar_h = 58;
        canvas.fill_rect(x0, y, w, bar_h, COL_BG_DRAWER);
        canvas.fill_rect(x0, y + bar_h - 1, w, 1, COL_BORDER);

        let pad = 24;
        let label = "Direct Connect";
        let (lw, lh) = canvas.text_size(label, FONT, 14, 600);
        canvas.draw_text_styled(
            x0 + pad,
            y + (bar_h - lh) / 2,
            label,
            FONT,
            14,
            600,
            COL_TEXT_CRISP,
        );

        let close_w = 74;
        let conn_w = 114;
        let input_x = x0 + pad + lw + 16;
        let input_w = (w - pad * 2 - lw - close_w - conn_w - 36).max(160);
        let input_r = HitRect::new(input_x, y + 10, input_w, 38);
        let shown_dc = self.display_direct_connect(&self.direct_connect);
        draw_text_input_field(
            canvas,
            input_r,
            &shown_dc,
            "play.example.org:30120 or 127.0.0.1:30120",
            self.direct_connect_focused,
            self.hover_mix(HitAction::FocusDirectConnect),
            self.caret_epoch,
            self.accessibility.reduced_motion,
            FONT,
            Some(NavIcon::DirectConnect),
        );
        self.hit_rects
            .push((input_r, HitAction::FocusDirectConnect));

        let conn_r = HitRect::new(input_r.x + input_r.w + 10, y + 10, conn_w, 38);
        self.action_button(canvas, conn_r, "Connect", true, HitAction::ClickConnectButton);

        let close_r = HitRect::new(conn_r.x + conn_r.w + 8, y + 10, close_w, 38);
        self.action_button(
            canvas,
            close_r,
            "Close",
            false,
            HitAction::ToggleDirectConnect,
        );
    }

    /// Servers view with search, vector toggle pills, sort controls, tag filters, visual capacity
    /// bars, and animated right slide-over Server Inspector Drawer.
    fn render_servers_view(
        &mut self,
        canvas: &mut OverlayCanvas,
        x0: i32,
        y0: i32,
        area_w: i32,
        area_h: i32,
        total_players: usize,
    ) {
        let pad_x = if area_w >= 1100 { 28 } else { 18 };
        let pad_y = 20;
        let avail_w = (area_w - pad_x * 2).max(460);
        let base_x = x0 + pad_x;
        let mut cy = y0 + pad_y;

        // ---- Toolbar Row 1: Search Input | Vector Toggle Pills | Sort Segmented Control ----
        let row1_h = 38;
        let mut rx = base_x + avail_w;

        // Sort segmented control (Players | Ping | Name) with active direction chevron.
        let sort_items = [BrowserSort::Players, BrowserSort::Ping, BrowserSort::Name];
        let seg_pad = 4;
        let mut sort_widths = [0i32; 3];
        let mut total_sort_w = seg_pad * 2;
        for (i, s) in sort_items.iter().enumerate() {
            let (tw, _) = canvas.text_size(s.label(), FONT, 12, 600);
            let chevron_extra = if self.browser_sort == *s { 12 } else { 0 };
            sort_widths[i] = tw + 22 + chevron_extra;
            total_sort_w += sort_widths[i] + 2;
        }
        rx -= total_sort_w;
        let sort_track = HitRect::new(rx, cy, total_sort_w, row1_h);
        canvas.round_rect(
            sort_track.x,
            sort_track.y,
            sort_track.w,
            sort_track.h,
            3,
            Some(COL_BG_INSET),
            Some(COL_BORDER),
        );
        let mut sx = sort_track.x + seg_pad;
        for (i, sort) in sort_items.into_iter().enumerate() {
            let sw = sort_widths[i];
            let r = HitRect::new(sx, cy + 4, sw, row1_h - 8);
            let active = self.browser_sort == sort;
            let action = HitAction::SetBrowserSort(sort);
            let hov = self.hover_mix(action);
            if active {
                canvas.round_rect(
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    3,
                    Some(COL_PILL_ACTIVE_BG),
                    Some(COL_ACCENT_BRAND),
                );
            } else if hov > 0.01 {
                canvas.round_rect(
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    3,
                    Some(mix_rgba(COL_BG_INSET, COL_BG_HOVER, hov * 0.7)),
                    None,
                );
            }
            let (tw, th) = canvas.text_size(sort.label(), FONT, 12, 600);
            let label_x = if active {
                r.x + (r.w - (tw + 11)) / 2
            } else {
                r.x + (r.w - tw) / 2
            };
            canvas.draw_text_styled(
                label_x,
                r.y + (r.h - th) / 2,
                sort.label(),
                FONT,
                12,
                600,
                if active {
                    COL_TEXT_CRISP
                } else {
                    mix_rgba(COL_TEXT_SECONDARY, COL_TEXT_PRIMARY, hov)
                },
            );
            if active {
                let cx_chev = (label_x + tw + 7) as f32;
                let cy_chev = (r.y + r.h / 2) as f32;
                if sort == BrowserSort::Players {
                    // Down chevron (highest players first).
                    canvas.draw_aa_line(cx_chev - 3.2, cy_chev - 1.5, cx_chev, cy_chev + 2.0, 1.4, COL_BRAND_BRIGHT);
                    canvas.draw_aa_line(cx_chev, cy_chev + 2.0, cx_chev + 3.2, cy_chev - 1.5, 1.4, COL_BRAND_BRIGHT);
                } else {
                    // Up chevron (lowest ping / A-Z first).
                    canvas.draw_aa_line(cx_chev - 3.2, cy_chev + 1.8, cx_chev, cy_chev - 1.7, 1.4, COL_BRAND_BRIGHT);
                    canvas.draw_aa_line(cx_chev, cy_chev - 1.7, cx_chev + 3.2, cy_chev + 1.8, 1.4, COL_BRAND_BRIGHT);
                }
            }
            self.hit_rects.push((r, action));
            sx += sw + 2;
        }
        rx -= 10;

        // Vector toggle pills: Hide Full, Hide Empty (zero ASCII `[x]`).
        for (active, label, action) in [
            (self.hide_full, "Hide Full", HitAction::ToggleHideFull),
            (self.hide_empty, "Hide Empty", HitAction::ToggleHideEmpty),
        ] {
            let (tw, th) = canvas.text_size(label, FONT, 13, 600);
            let pw = tw + 40;
            rx -= pw;
            let r = HitRect::new(rx, cy, pw, row1_h);
            let hov = self.hover_mix(action);
            let bg = if active {
                COL_PILL_ACTIVE_BG
            } else {
                mix_rgba(COL_BG_SURFACE, COL_BG_HOVER, hov)
            };
            let border = if active {
                COL_ACCENT_BRAND
            } else {
                mix_rgba(COL_BORDER, [0x47, 0x5B, 0x76, 0xFF], hov)
            };
            canvas.round_rect(r.x, r.y, r.w, r.h, 3, Some(bg), Some(border));
            // Crisp rounded vector checkbox inside pill.
            let cb_x = r.x + 11;
            let cb_y = r.y + (r.h - 16) / 2;
            canvas.round_rect(
                cb_x,
                cb_y,
                16,
                16,
                3,
                Some(if active { COL_ACCENT_BRAND } else { COL_BG_INSET }),
                Some(if active { COL_BRAND_BRIGHT } else { COL_BORDER }),
            );
            if active {
                draw_icon(canvas, NavIcon::Check, cb_x + 2, cb_y + 2, 12, COL_TEXT_CRISP);
            }
            canvas.draw_text_styled(
                cb_x + 22,
                r.y + (r.h - th) / 2,
                label,
                FONT,
                13,
                600,
                if active { COL_TEXT_CRISP } else { COL_TEXT_PRIMARY },
            );
            self.hit_rects.push((r, action));
            rx -= 8;
        }

        // Instant Search Box occupying remaining left width.
        let search_w = (rx - base_x - 4).max(180);
        let search_r = HitRect::new(base_x, cy, search_w, row1_h);
        draw_text_input_field(
            canvas,
            search_r,
            &self.search_query,
            "Search servers by name, description, tags, or IP...",
            self.search_focused,
            self.hover_mix(HitAction::FocusSearch),
            self.caret_epoch,
            self.accessibility.reduced_motion,
            FONT,
            Some(NavIcon::Search),
        );
        self.hit_rects.push((search_r, HitAction::FocusSearch));
        cy += row1_h + 12;

        // ---- Toolbar Row 2: Tag & Scope Filter Pills + Live Count ----
        let mut px = base_x;
        let pill_h = 30;

        // Tag filters: All, Roleplay, Freeroam, Drift, LAN.
        for tag in BrowserTagFilter::ALL {
            let active = self.browser_tag_filter == tag
                && !matches!(
                    self.tab,
                    BrowserTab::Whitelisted | BrowserTab::Favorites | BrowserTab::Recent
                );
            let action = HitAction::SetBrowserTag(tag);
            let label = tag.label();
            let (tw, th) = canvas.text_size(label, FONT, 12, 600);
            let pw = tw + 22;
            let r = HitRect::new(px, cy, pw, pill_h);
            let hov = self.hover_mix(action);
            let bg = if active {
                COL_PILL_ACTIVE_BG
            } else {
                mix_rgba(COL_BG_SURFACE, COL_BG_HOVER, hov)
            };
            let border = if active {
                COL_ACCENT_BRAND
            } else {
                COL_BORDER
            };
            canvas.round_rect(r.x, r.y, r.w, r.h, 3, Some(bg), Some(border));
            canvas.draw_text_styled(
                r.x + (r.w - tw) / 2,
                r.y + (r.h - th) / 2,
                label,
                FONT,
                12,
                600,
                if active {
                    COL_BRAND_BRIGHT
                } else {
                    mix_rgba(COL_TEXT_SECONDARY, COL_TEXT_PRIMARY, hov)
                },
            );
            self.hit_rects.push((r, action));
            px += pw + 8;
        }

        // Scope filter pills: Whitelisted, Favorites, History.
        for (tab, label) in [
            (BrowserTab::Whitelisted, "Whitelisted"),
            (BrowserTab::Favorites, "Favorites"),
        ] {
            let active = self.tab == tab;
            let action = HitAction::SelectTab(tab);
            let (tw, th) = canvas.text_size(label, FONT, 12, 600);
            let pw = tw + 22;
            if px + pw > base_x + avail_w - 150 {
                break;
            }
            let r = HitRect::new(px, cy, pw, pill_h);
            let hov = self.hover_mix(action);
            let bg = if active {
                [0x1A, 0x2B, 0x3D, 0xFF]
            } else {
                mix_rgba(COL_BG_SURFACE, COL_BG_HOVER, hov)
            };
            let border = if active { COL_ACCENT_BLUE } else { COL_BORDER };
            canvas.round_rect(r.x, r.y, r.w, r.h, 3, Some(bg), Some(border));
            canvas.draw_text_styled(
                r.x + (r.w - tw) / 2,
                r.y + (r.h - th) / 2,
                label,
                FONT,
                12,
                600,
                if active {
                    COL_ACCENT_BLUE
                } else {
                    mix_rgba(COL_TEXT_SECONDARY, COL_TEXT_PRIMARY, hov)
                },
            );
            self.hit_rects.push((r, action));
            px += pw + 8;
        }

        let visible = self.visible_servers();
        let count_str = format!("{} servers · {} online", visible.len(), total_players);
        let (ctw, cth) = canvas.text_size(&count_str, FONT, 12, 500);
        if base_x + avail_w - ctw > px + 10 {
            canvas.draw_text_styled(
                base_x + avail_w - ctw,
                cy + (pill_h - cth) / 2,
                &count_str,
                FONT,
                12,
                500,
                COL_TEXT_MUTED,
            );
        }
        cy += pill_h + 14;

        // ---- Split Content: Server Table + Animated Right Slide-Over Inspector Drawer ----
        let selected_srv = self
            .selected_row
            .and_then(|idx| visible.get(idx).map(|s| (idx, s.clone())));
        let drawer_should_show = self.server_drawer_open && selected_srv.is_some();
        let raw_t = self.ease(self.anim.drawer_since, ANIM_DRAWER_MS);
        let drawer_t = if drawer_should_show {
            if self.anim.drawer_since.is_some() { raw_t } else { 1.0 }
        } else if self.anim.drawer_since.is_some() && !self.anim.drawer_open {
            1.0 - raw_t
        } else {
            0.0
        };

        let drawer_full_w = (avail_w * 33 / 100).clamp(340, 412);
        let drawer_vis_w = ((drawer_full_w as f32) * drawer_t).round() as i32;
        let drawer_gap = if drawer_vis_w > 12 { 16 } else { 0 };
        let table_w = (avail_w - drawer_vis_w - drawer_gap).max(380);
        let table_h = (y0 + area_h - cy - 30).max(160);

        // Rounded Server Table Card.
        canvas.round_rect(
            base_x,
            cy,
            table_w,
            table_h,
            3,
            Some(COL_BG_DRAWER),
            Some(COL_BORDER),
        );

        let hdr_h = 36;
        canvas.fill_rect(base_x + 1, cy + hdr_h, table_w - 2, 1, COL_BORDER);
        let (_, hdr_th) = canvas.text_size("SERVER", FONT, 11, 700);
        let hdr_ty = cy + (hdr_h - hdr_th) / 2;

        let col_fav_x = base_x + table_w - 48;
        let col_ping_x = base_x + table_w - 134;
        let col_players_x = base_x + table_w - 236;
        let col_tags_right = col_players_x - 16;
        let show_tags = table_w >= 660;

        canvas.draw_text_styled(base_x + 18, hdr_ty, "SERVER", FONT, 11, 700, COL_TEXT_MUTED);
        if show_tags {
            let (tw, _) = canvas.text_size("TAGS", FONT, 11, 700);
            canvas.draw_text_styled(
                (col_tags_right - tw).max(base_x + 240),
                hdr_ty,
                "TAGS",
                FONT,
                11,
                700,
                COL_TEXT_MUTED,
            );
        }
        canvas.draw_text_styled(col_players_x, hdr_ty, "PLAYERS", FONT, 11, 700, COL_TEXT_MUTED);
        canvas.draw_text_styled(col_ping_x, hdr_ty, "PING", FONT, 11, 700, COL_TEXT_MUTED);
        canvas.draw_text_styled(col_fav_x + 8, hdr_ty, "FAV", FONT, 11, 700, COL_TEXT_MUTED);

        let row_h = if table_h >= 420 { 62 } else { 52 };
        let max_rows = ((table_h - hdr_h - 8) / row_h).max(1) as usize;

        if visible.is_empty() {
            let msg = self.status_banner.as_deref().unwrap_or(
                "No servers match your filters. Clear the search, change the toggles or click Refresh.",
            );
            canvas.draw_text_clipped(
                base_x + 24,
                cy + hdr_h + 28,
                (table_w - 48).max(80),
                msg,
                FONT,
                14,
                500,
                COL_TEXT_SECONDARY,
            );
        } else {
            let (_, name_th) = canvas.text_size("Ag", FONT, 15, 600);
            // A row whose name needs more lines than fit at 12 px grows taller instead.
            let table_bottom = cy + table_h - 4;
            let mut next_ry = cy + hdr_h + 4;
            for (slot, srv) in visible
                .iter()
                .enumerate()
                .skip(self.scroll_offset)
                .take(max_rows)
            {
                let ry = next_ry;
                let wide_w = col_players_x - (base_x + 6 + 62) - 12;
                let name_need = text_box_height(
                    canvas,
                    FONT,
                    server_title(&self.display_server_name(&srv.name, &srv.endpoint)),
                    wide_w,
                    row_h - 12,
                    15,
                    600,
                );
                let this_h = row_h.max(name_need + 12);
                if slot > self.scroll_offset && ry + this_h - 4 > table_bottom {
                    break;
                }
                next_ry += this_h;
                let row_r = HitRect::new(base_x + 6, ry, table_w - 12, this_h - 4);
                let is_sel = self.selected_row == Some(slot);
                let hov = self.hover_mix(HitAction::SelectServerRow(slot));
                let base_bg = if is_sel {
                    COL_BG_SURFACE
                } else if slot % 2 == 0 {
                    COL_BG_APP
                } else {
                    COL_BG_ROW_ALT
                };
                let bg = mix_rgba(base_bg, COL_BG_HOVER, hov);
                let border = if is_sel {
                    Some(COL_BORDER)
                } else {
                    None
                };
                canvas.round_rect(row_r.x, row_r.y, row_r.w, row_r.h, 3, Some(bg), border);
                if is_sel {
                    canvas.round_rect(
                        row_r.x + 1,
                        row_r.y + 8,
                        3,
                        row_r.h - 16,
                        2,
                        Some(COL_ACCENT_BRAND),
                        None,
                    );
                }

                // Rounded server monogram icon.
                draw_server_monogram(
                    canvas,
                    row_r.x + 12,
                    row_r.y + (row_r.h - 38) / 2,
                    38,
                    &srv.name,
                );

                // Optional right-aligned tag chips.
                let mut tag_right = col_tags_right;
                let name_x = row_r.x + 62;
                let min_name_end = row_r.x + 250;
                // A name too long for its column takes the tag chips' space in this row (the
                // drawer still lists the tags).
                let name_one_line_w = OverlayCanvas::measure_text(
                    server_title(&self.display_server_name(&srv.name, &srv.endpoint)),
                    FONT,
                    canvas.physical_font_size(15),
                    600,
                )
                .0;
                let wide_name = name_one_line_w > canvas.to_phys(min_name_end - name_x - 12);
                if show_tags && !wide_name {
                    let mut tags: Vec<&str> = srv
                        .tags
                        .iter()
                        .map(String::as_str)
                        .filter(|t| !t.trim().is_empty())
                        .take(3)
                        .collect();
                    let access_tag = if srv.tags.iter().any(|t| t.eq_ignore_ascii_case("lan")) {
                        "lan"
                    } else if srv.is_whitelisted() {
                        "whitelisted"
                    } else {
                        "public"
                    };
                    if !tags.iter().any(|t| t.eq_ignore_ascii_case(access_tag)) {
                        tags.push(access_tag);
                    }
                    for tag in tags.iter().rev() {
                        let (tw, _) = canvas.text_size(tag, FONT, 11, 600);
                        let pw = tw + 14;
                        if tag_right - pw < min_name_end {
                            break;
                        }
                        let (tbg, tbd, tfg) = if tag.eq_ignore_ascii_case("whitelisted") {
                            ([0x17, 0x26, 0x38, 0xFF], COL_ACCENT_BLUE, COL_ACCENT_BLUE)
                        } else if tag.eq_ignore_ascii_case("lan") {
                            (COL_PILL_ACTIVE_BG, COL_STATUS_ONLINE, COL_STATUS_ONLINE)
                        } else {
                            (COL_TAG_BG, COL_BORDER, COL_TAG_TEXT)
                        };
                        draw_pill_badge(
                            canvas,
                            tag_right - pw,
                            row_r.y + (row_r.h - 22) / 2,
                            tag,
                            tbg,
                            tbd,
                            tfg,
                        );
                        tag_right -= pw + 6;
                    }
                }

                // Server name + description/endpoint subtitle.
                let raw_name = if srv.name.trim().is_empty() {
                    "Unnamed Server"
                } else {
                    &srv.name
                };
                let full_name = self.display_server_name(raw_name, &srv.endpoint);
                let shown_name = server_title(&full_name);
                let name_max_w = ((if show_tags && !wide_name { tag_right } else { col_players_x })
                    - name_x
                    - 12)
                    .max(90);
                let text_top = row_r.y + (row_r.h - 36) / 2;
                // A long name wraps (and shrinks if it must) over the subtitle's line too; the
                // description preview is then left for the drawer.
                let one_line = wrap_words(canvas, FONT, shown_name, name_max_w, 15, 600).len() == 1;
                if one_line {
                    draw_text_box(
                        canvas,
                        name_x,
                        text_top,
                        name_max_w,
                        name_th,
                        shown_name,
                        FONT,
                        15,
                        600,
                        COL_TEXT_CRISP,
                    );
                    draw_description_or_address(
                        canvas,
                        name_x,
                        text_top + name_th + 2,
                        name_max_w,
                        wrapped_line_step(12),
                        srv.description.as_deref(),
                        Some(&self.display_server_endpoint(&srv.endpoint)),
                        COL_TEXT_SECONDARY,
                    );
                } else {
                    let box_top = row_r.y + 4;
                    draw_text_box(
                        canvas,
                        name_x,
                        box_top,
                        name_max_w,
                        row_r.h - 8,
                        shown_name,
                        FONT,
                        15,
                        600,
                        COL_TEXT_CRISP,
                    );
                }

                // Players count + visual capacity fill bar.
                let pop_str = format!("{} / {}", srv.players, srv.max_players);
                canvas.draw_text_styled(
                    col_players_x,
                    row_r.y + 13,
                    &pop_str,
                    FONT,
                    13,
                    600,
                    COL_TEXT_PRIMARY,
                );
                draw_capacity_bar(
                    canvas,
                    col_players_x,
                    row_r.y + 35,
                    78,
                    5,
                    srv.players,
                    srv.max_players,
                );

                // Color-coded ping dot + ms.
                let norm_key = normalize_server_endpoint(&srv.endpoint).to_ascii_lowercase();
                draw_ping_indicator(
                    canvas,
                    col_ping_x,
                    row_r.y + (row_r.h - 16) / 2,
                    self.server_pings.get(&norm_key).copied(),
                );

                // Favorite star button.
                let is_fav = self.favorites.contains(&norm_key)
                    || self.favorites.contains(&srv.endpoint.to_ascii_lowercase());
                let fav_r = HitRect::new(col_fav_x, row_r.y + (row_r.h - 34) / 2, 34, 34);
                let fav_hov = self.hover_mix(HitAction::ToggleFavoriteRow(slot));
                if fav_hov > 0.01 {
                    canvas.round_rect(
                        fav_r.x,
                        fav_r.y,
                        fav_r.w,
                        fav_r.h,
                        3,
                        Some(mix_rgba(bg, COL_BG_HOVER, fav_hov)),
                        None,
                    );
                }
                favorite_mark(canvas, fav_r, is_fav);

                self.hit_rects
                    .push((row_r, HitAction::SelectServerRow(slot)));
                self.hit_rects
                    .push((fav_r, HitAction::ToggleFavoriteRow(slot)));
            }
        }

        // Animated Slide-Over Server Inspector Drawer on right edge.
        if drawer_vis_w > 24
            && let Some((row_idx, srv)) = selected_srv
        {
            let dx = base_x + avail_w - drawer_vis_w;
            let drawer_rect = HitRect::new(dx, cy, drawer_full_w, table_h);
            self.render_server_drawer(canvas, drawer_rect, row_idx, &srv);
        }
    }

    fn render_server_drawer(
        &mut self,
        canvas: &mut OverlayCanvas,
        rect: HitRect,
        row_idx: usize,
        srv: &ServerListing,
    ) {
        canvas.round_rect_sheen(
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            3,
            [0x19, 0x20, 0x2B, 0xFF],
            COL_BG_DRAWER,
            Some(COL_BORDER),
            Some(COL_TOP_HIGHLIGHT),
        );

        let pad = 20;
        let inner_w = (rect.w - pad * 2).max(160);
        let accent_tint = server_monogram_accent(&srv.name);

        // Top tinted hero banner inside drawer (top corners cleanly rounded to match frame).
        let banner_h = 112;
        let radius_phys = canvas.to_phys(3).max(1) as u32;
        blit_cached_hero(
            canvas,
            rect.x,
            rect.y,
            rect.w,
            banner_h,
            |sw, sh| HeroSurfaceKind::DrawerBanner {
                w: sw,
                h: sh,
                radius: radius_phys,
                tint_rgba: accent_tint,
                bottom_bg: COL_BG_DRAWER,
                outer_bg: COL_BG_APP,
            },
        );
        // Subtle 2px brand-green top edge over drawer.
        canvas.fill_rect(rect.x + 16, rect.y + 1, 72, 2, COL_ACCENT_BRAND);

        // Close button top-right of drawer.
        let close_r = HitRect::new(rect.x + rect.w - 44, rect.y + 12, 32, 32);
        let ch = self.hover_mix(HitAction::CloseServerDrawer);
        canvas.round_rect(
            close_r.x,
            close_r.y,
            close_r.w,
            close_r.h,
            3,
            Some(mix_rgba([0x15, 0x1A, 0x22, 0xD8], COL_BG_HOVER, ch)),
            Some(COL_BORDER),
        );
        draw_icon(canvas, NavIcon::Close, close_r.x + 8, close_r.y + 8, 16, COL_TEXT_CRISP);
        self.hit_rects.push((close_r, HitAction::CloseServerDrawer));

        // Server monogram overlapping the banner seam.
        let shown_name = self.display_server_name(&srv.name, &srv.endpoint).into_owned();
        let shown_ep = self.display_server_endpoint(&srv.endpoint).into_owned();
        draw_server_monogram(canvas, rect.x + pad, rect.y + banner_h - 32, 52, &shown_name);

        let mut dy = rect.y + banner_h + 30;
        // The drawer is where a long server name is shown whole: it wraps onto a second line.
        let name_room =
            text_box_height(canvas, FONT, &shown_name, inner_w, 2 * wrapped_line_step(20), 20, 700);
        let name_h = draw_text_box(
            canvas,
            rect.x + pad,
            dy,
            inner_w,
            name_room,
            &shown_name,
            FONT,
            20,
            700,
            COL_TEXT_CRISP,
        );
        dy += name_h.max(26) + 1;
        let ep_h = draw_text_box(
            canvas,
            rect.x + pad,
            dy,
            inner_w,
            wrapped_line_step(12),
            &shown_ep,
            FONT,
            12,
            400,
            COL_TEXT_SECONDARY,
        );
        dy += ep_h.max(18) + 6;

        // 3-Tile Live Metrics Strip: Players | Ping | Access.
        let tile_gap = 8;
        let tile_w = (inner_w - tile_gap * 2) / 3;
        let tile_h = 60;
        let norm_key = normalize_server_endpoint(&srv.endpoint).to_ascii_lowercase();
        let ping_opt = self.server_pings.get(&norm_key).copied();
        let access_lbl = if srv.tags.iter().any(|t| t.eq_ignore_ascii_case("lan")) {
            "LAN"
        } else if srv.is_whitelisted() {
            "Whitelist"
        } else {
            "Public"
        };

        // Tile 1: Players + capacity bar.
        let t1 = HitRect::new(rect.x + pad, dy, tile_w, tile_h);
        canvas.round_rect(t1.x, t1.y, t1.w, t1.h, 3, Some(COL_BG_INSET), Some(COL_BORDER));
        canvas.draw_text_styled(t1.x + 10, t1.y + 8, "PLAYERS", FONT, 10, 700, COL_TEXT_MUTED);
        let pop_s = format!("{}/{}", srv.players, srv.max_players);
        canvas.draw_text_clipped(
            t1.x + 10,
            t1.y + 24,
            t1.w - 16,
            &pop_s,
            FONT,
            14,
            700,
            COL_TEXT_CRISP,
        );
        draw_capacity_bar(
            canvas,
            t1.x + 10,
            t1.y + 46,
            t1.w - 20,
            4,
            srv.players,
            srv.max_players,
        );

        // Tile 2: Ping.
        let t2 = HitRect::new(t1.x + tile_w + tile_gap, dy, tile_w, tile_h);
        canvas.round_rect(t2.x, t2.y, t2.w, t2.h, 3, Some(COL_BG_INSET), Some(COL_BORDER));
        canvas.draw_text_styled(t2.x + 10, t2.y + 8, "PING", FONT, 10, 700, COL_TEXT_MUTED);
        draw_ping_indicator(canvas, t2.x + 10, t2.y + 28, ping_opt);

        // Tile 3: Access.
        let t3 = HitRect::new(
            t2.x + tile_w + tile_gap,
            dy,
            inner_w - tile_w * 2 - tile_gap * 2,
            tile_h,
        );
        canvas.round_rect(t3.x, t3.y, t3.w, t3.h, 3, Some(COL_BG_INSET), Some(COL_BORDER));
        canvas.draw_text_styled(t3.x + 10, t3.y + 8, "ACCESS", FONT, 10, 700, COL_TEXT_MUTED);
        canvas.draw_text_clipped(
            t3.x + 10,
            t3.y + 27,
            t3.w - 16,
            access_lbl,
            FONT,
            13,
            600,
            if srv.is_whitelisted() {
                COL_ACCENT_BLUE
            } else {
                COL_STATUS_ONLINE
            },
        );
        dy += tile_h + 18;

        // About / Description section.
        let footer_top = rect.y + rect.h - 114;
        if dy + 40 < footer_top {
            canvas.draw_text_styled(
                rect.x + pad,
                dy,
                "ABOUT SERVER",
                FONT,
                11,
                700,
                COL_TEXT_MUTED,
            );
            dy += 20;
            let desc = srv
                .description
                .as_deref()
                .filter(|d| !d.trim().is_empty())
                .unwrap_or(
                    "This server has no description yet.",
                );
            // The drawer is where the whole description is shown: it gets the room down to the
            // buttons (tags are left out when it needs it) and shrinks only if that's not enough.
            let used_h = draw_text_box(
                canvas,
                rect.x + pad,
                dy,
                inner_w,
                footer_top - dy - 12,
                desc,
                FONT,
                13,
                400,
                COL_LOGO_SILVER,
            );
            dy += used_h + 14;
        }

        // Tags grid.
        if !srv.tags.is_empty() && dy + 42 < footer_top {
            canvas.draw_text_styled(rect.x + pad, dy, "TAGS", FONT, 11, 700, COL_TEXT_MUTED);
            dy += 20;
            let mut tx = rect.x + pad;
            let mut row_count = 0;
            for tag in srv.tags.iter().filter(|t| !t.trim().is_empty()).take(8) {
                let (tw, _) = canvas.text_size(tag, FONT, 11, 600);
                let pw = tw + 14;
                if tx + pw > rect.x + pad + inner_w {
                    tx = rect.x + pad;
                    dy += 28;
                    row_count += 1;
                    if row_count >= 2 || dy + 24 >= footer_top {
                        break;
                    }
                }
                draw_pill_badge(
                    canvas,
                    tx,
                    dy,
                    tag,
                    COL_TAG_BG,
                    COL_BORDER,
                    COL_TAG_TEXT,
                );
                tx += pw + 6;
            }
            dy += 34;
        }

        // Community Links (Website / Discord) if advertised by ServerListing.
        let has_links = srv.website.as_deref().is_some_and(|s| !s.trim().is_empty())
            || srv.discord.as_deref().is_some_and(|s| !s.trim().is_empty());
        if has_links && dy + 48 < footer_top {
            canvas.draw_text_styled(
                rect.x + pad,
                dy,
                "COMMUNITY",
                FONT,
                11,
                700,
                COL_TEXT_MUTED,
            );
            dy += 20;
            for (kind, val) in [("Website", srv.website.as_deref()), ("Discord", srv.discord.as_deref())] {
                if let Some(url) = val.filter(|s| !s.trim().is_empty())
                    && dy + 32 < footer_top
                {
                    let shown = display_link(url);
                    let val_w = inner_w - 86;
                    let val_h =
                        text_box_height(canvas, FONT, &shown, val_w, wrapped_line_step(12), 12, 400);
                    let row_h = val_h + 12;
                    canvas.round_rect(
                        rect.x + pad,
                        dy,
                        inner_w,
                        row_h,
                        3,
                        Some(COL_BG_INSET),
                        Some(COL_BORDER),
                    );
                    canvas.draw_text_styled(
                        rect.x + pad + 10,
                        dy + 7,
                        kind,
                        FONT,
                        12,
                        600,
                        COL_TEXT_MUTED,
                    );
                    draw_text_box(
                        canvas,
                        rect.x + pad + 76,
                        dy + 7,
                        val_w,
                        val_h,
                        &shown,
                        FONT,
                        12,
                        400,
                        COL_TEXT_SECONDARY,
                    );
                    dy += row_h + 6;
                }
            }
        }

        // Pinned Drawer Footer: Copy IP + Favorite | Large JOIN SERVER CTA.
        canvas.fill_rect(rect.x + 1, footer_top, rect.w - 2, 1, COL_BORDER);
        let sec_y = footer_top + 12;
        let half_w = (inner_w - 8) / 2;
        let copied = self
            .copied_notice_until
            .is_some_and(|until| Instant::now() < until);
        let copy_r = HitRect::new(rect.x + pad, sec_y, half_w, 34);
        let chov = self.hover_mix(HitAction::CopySelectedEndpoint);
        canvas.round_rect(
            copy_r.x,
            copy_r.y,
            copy_r.w,
            copy_r.h,
            3,
            Some(if copied {
                COL_PILL_ACTIVE_BG
            } else {
                mix_rgba(COL_BG_SURFACE, COL_BG_HOVER, chov)
            }),
            Some(if copied { COL_STATUS_ONLINE } else { COL_BORDER }),
        );
        let copy_lbl = if copied { "Copied!" } else { "Copy IP" };
        let (copy_tw, copy_th) = canvas.text_size(copy_lbl, FONT, 13, 600);
        let copy_cx = copy_r.x + (copy_r.w - (15 + 7 + copy_tw)) / 2;
        draw_icon(
            canvas,
            if copied { NavIcon::Check } else { NavIcon::Copy },
            copy_cx,
            copy_r.y + (copy_r.h - 15) / 2,
            15,
            if copied { COL_STATUS_ONLINE } else { COL_LOGO_SILVER },
        );
        canvas.draw_text_styled(
            copy_cx + 22,
            copy_r.y + (copy_r.h - copy_th) / 2,
            copy_lbl,
            FONT,
            13,
            600,
            if copied {
                COL_STATUS_ONLINE
            } else {
                COL_TEXT_PRIMARY
            },
        );
        self.hit_rects
            .push((copy_r, HitAction::CopySelectedEndpoint));

        let is_fav = self.favorites.contains(&norm_key)
            || self.favorites.contains(&srv.endpoint.to_ascii_lowercase());
        let fav_r = HitRect::new(rect.x + pad + half_w + 8, sec_y, inner_w - half_w - 8, 34);
        let fhov = self.hover_mix(HitAction::ToggleFavoriteRow(row_idx));
        canvas.round_rect(
            fav_r.x,
            fav_r.y,
            fav_r.w,
            fav_r.h,
            3,
            Some(mix_rgba(COL_BG_SURFACE, COL_BG_HOVER, fhov)),
            Some(if is_fav { COL_HEALTH_MID } else { COL_BORDER }),
        );
        let fav_lbl = if is_fav { "Favorited" } else { "Favorite" };
        let (fav_tw, fav_th) = canvas.text_size(fav_lbl, FONT, 13, 600);
        let fav_cx = fav_r.x + (fav_r.w - (20 + 6 + fav_tw)) / 2;
        favorite_mark(canvas, HitRect::new(fav_cx, fav_r.y, 20, fav_r.h), is_fav);
        canvas.draw_text_styled(
            fav_cx + 26,
            fav_r.y + (fav_r.h - fav_th) / 2,
            fav_lbl,
            FONT,
            13,
            600,
            if is_fav { COL_HEALTH_MID } else { COL_TEXT_PRIMARY },
        );
        self.hit_rects
            .push((fav_r, HitAction::ToggleFavoriteRow(row_idx)));

        let join_r = HitRect::new(rect.x + pad, sec_y + 44, inner_w, 44);
        self.action_button(
            canvas,
            join_r,
            "JOIN SERVER",
            true,
            HitAction::ConnectServerRow(row_idx),
        );
    }

    /// Dedicated Direct Connect page with live UDP ping preview card and recent servers.
    fn render_direct_connect_view(
        &mut self,
        canvas: &mut OverlayCanvas,
        x0: i32,
        y0: i32,
        area_w: i32,
        area_h: i32,
    ) {
        let col_w = (area_w - 64).clamp(480, 880);
        let cx = x0 + (area_w - col_w) / 2;
        let mut cy = y0 + 28;

        // 1. Primary Direct Connect Card.
        let main_card = HitRect::new(cx, cy, col_w, 198);
        draw_card_frame(canvas, main_card, 0.0);
        canvas.fill_rect(main_card.x + 24, main_card.y + 1, 72, 3, COL_ACCENT_BRAND);

        let ix = cx + 26;
        let iw = col_w - 52;
        canvas.draw_text_styled(
            ix,
            cy + 20,
            "DIRECT CONNECTION",
            FONT,
            11,
            700,
            COL_BRAND_BRIGHT,
        );
        canvas.draw_text_styled(
            ix,
            cy + 40,
            "Connect by Server Address",
            FONT,
            24,
            700,
            COL_TEXT_CRISP,
        );
        draw_wrapped_lines(
            canvas,
            ix,
            cy + 72,
            iw,
            "Type the server's address, like play.example.org:30120. The port is optional.",
            14,
            400,
            COL_TEXT_SECONDARY,
            2,
        );

        let input_y = cy + 112;
        let conn_w = 136;
        let ping_w = 96;
        let input_w = (iw - conn_w - ping_w - 20).max(200);
        let input_r = HitRect::new(ix, input_y, input_w, 46);
        let shown_dc = self.display_direct_connect(&self.direct_connect);
        draw_text_input_field(
            canvas,
            input_r,
            &shown_dc,
            "play.example.org:30120",
            self.direct_connect_focused,
            self.hover_mix(HitAction::FocusDirectConnect),
            self.caret_epoch,
            self.accessibility.reduced_motion,
            FONT,
            Some(NavIcon::DirectConnect),
        );
        self.hit_rects
            .push((input_r, HitAction::FocusDirectConnect));

        let ping_r = HitRect::new(input_r.x + input_r.w + 10, input_y, ping_w, 46);
        self.action_button(canvas, ping_r, "Ping", false, HitAction::PingDirectConnect);

        let conn_r = HitRect::new(ping_r.x + ping_r.w + 10, input_y, conn_w, 46);
        self.action_button(canvas, conn_r, "Connect", true, HitAction::ClickConnectButton);
        cy += main_card.h + 18;

        // 2. Live UDP Ping Preview Card.
        let trimmed = self.direct_connect.trim();
        let norm_ep = if trimmed.is_empty() {
            String::new()
        } else {
            normalize_server_endpoint(trimmed)
        };
        let norm_key = canonical_endpoint_key(&norm_ep);
        let matched = (!norm_ep.is_empty()).then(|| {
            self.servers
                .iter()
                .find(|s| canonical_endpoint_key(&s.endpoint) == norm_key)
                .cloned()
        }).flatten();
        let live_ping = self
            .direct_ping_ms
            .or_else(|| self.server_pings.get(&norm_key).copied());

        let preview_title = if let Some(ref srv) = matched {
            server_title(&self.display_server_name(&srv.name, &srv.endpoint)).to_owned()
        } else if !norm_ep.is_empty() {
            self.display_server_endpoint(&norm_ep).into_owned()
        } else {
            "Waiting for server address...".to_owned()
        };
        // A long server name wraps onto a second line and the card grows by that line.
        let title_w = iw - 190;
        let one_line = wrapped_line_step(18);
        let title_room = if wrap_words(canvas, FONT, &preview_title, title_w, 18, 600).len() > 1 {
            text_box_height(canvas, FONT, &preview_title, title_w, 2 * one_line, 18, 600)
        } else {
            one_line
        };
        let title_extra = title_room - one_line;
        let preview_h = 114 + title_extra;
        let preview_r = HitRect::new(cx, cy, col_w, preview_h);
        canvas.round_rect(
            preview_r.x,
            preview_r.y,
            preview_r.w,
            preview_r.h,
            3,
            Some(COL_BG_DRAWER),
            Some(COL_BORDER),
        );

        canvas.draw_text_styled(
            ix,
            cy + 16,
            "LIVE CONNECTION PREVIEW",
            FONT,
            11,
            700,
            COL_ACCENT_BLUE,
        );
        draw_ping_indicator(canvas, cx + col_w - 110, cy + 15, live_ping);

        draw_text_box(
            canvas,
            ix,
            cy + 40,
            title_w,
            title_room,
            &preview_title,
            FONT,
            18,
            600,
            if norm_ep.is_empty() {
                COL_TEXT_MUTED
            } else {
                COL_TEXT_CRISP
            },
        );
        let status_sub = if let Some(ref srv) = matched {
            format!(
                "{} / {} players online",
                srv.players,
                srv.max_players,
            )
        } else if let Some(ref msg) = self.direct_ping_status {
            msg.clone()
        } else if !norm_ep.is_empty() {
            format!("Resolved endpoint: {norm_ep}  ·  Click Ping to measure live UDP RTT")
        } else {
            "Default port 30120 is applied automatically when omitted.".to_owned()
        };
        canvas.draw_text_clipped(
            ix,
            cy + 70 + title_extra,
            if matched.is_some() { iw - 170 } else { iw },
            &status_sub,
            FONT,
            13,
            500,
            if live_ping.is_some() {
                COL_STATUS_ONLINE
            } else {
                COL_TEXT_SECONDARY
            },
        );
        if let Some(ref srv) = matched {
            let cap_w = 148;
            let cap_x = cx + col_w - 26 - cap_w;
            let pop_lbl = format!("{} / {} slots", srv.players, srv.max_players);
            let (ptw, _) = canvas.text_size(&pop_lbl, FONT, 12, 600);
            canvas.draw_text_styled(
                cap_x + cap_w - ptw,
                cy + 50,
                &pop_lbl,
                FONT,
                12,
                600,
                COL_LOGO_SILVER,
            );
            draw_capacity_bar(canvas, cap_x, cy + 72, cap_w, 6, srv.players, srv.max_players);
        }
        cy += preview_h + 18;

        // 3. Recent Connections Card (sized cleanly to content; zero giant empty tail).
        let recents = self.browser_store.recent_history(6);
        let row_h = 56;
        // A recent server whose name needs more than one line at 12 px gets a taller row.
        let recent_name_w = iw + 12 - 230;
        let recent_heights: Vec<i32> = recents
            .iter()
            .map(|saved| {
                let label = if saved.name.trim().is_empty() {
                    saved.endpoint.as_str()
                } else {
                    saved.name.as_str()
                };
                let shown = self.display_server_name(label, &saved.endpoint);
                row_h.max(text_box_height(canvas, FONT, server_title(&shown), recent_name_w, row_h - 12, 14, 600) + 12)
            })
            .collect();
        let rem_h = (y0 + area_h - cy - 28).max(132);
        let content_h = if recents.is_empty() {
            106
        } else {
            52 + recent_heights.iter().sum::<i32>() + 10
        };
        let rec_h = content_h.min(rem_h);
        let rec_r = HitRect::new(cx, cy, col_w, rec_h);
        draw_card_frame(canvas, rec_r, 0.0);
        canvas.draw_text_styled(
            ix,
            cy + 18,
            "RECENT CONNECTIONS",
            FONT,
            11,
            700,
            COL_TEXT_SECONDARY,
        );
        if recents.is_empty() {
            canvas.draw_text_styled(
                ix,
                cy + 54,
                "Servers you connect to will appear here for one-click rejoin.",
                FONT,
                14,
                400,
                COL_TEXT_MUTED,
            );
        } else {
            let mut next_ry = cy + 44;
            for (i, saved) in recents.iter().enumerate() {
                let this_h = recent_heights[i];
                let ry = next_ry;
                if i > 0 && ry + this_h - 6 > cy + rec_h - 8 {
                    break;
                }
                next_ry += this_h;
                let rr = HitRect::new(ix - 6, ry, iw + 12, this_h - 6);
                let action = HitAction::SelectRecentConnect(i);
                let hov = self.hover_mix(action);
                canvas.round_rect(
                    rr.x,
                    rr.y,
                    rr.w,
                    rr.h,
                    3,
                    Some(mix_rgba(COL_BG_INSET, COL_BG_HOVER, hov)),
                    Some(COL_BORDER),
                );
                let label_name = if saved.name.trim().is_empty() {
                    saved.endpoint.as_str()
                } else {
                    saved.name.as_str()
                };
                let shown_full = self.display_server_name(label_name, &saved.endpoint);
                let shown_n = server_title(&shown_full);
                let shown_e = self.display_server_endpoint(&saved.endpoint);
                draw_server_monogram(canvas, rr.x + 10, rr.y + 8, 34, shown_n);
                let name_w = rr.w - 230;
                let name_one_line =
                    wrap_words(canvas, FONT, shown_n, name_w, 14, 600).len() == 1;
                draw_text_box(
                    canvas,
                    rr.x + 54,
                    if name_one_line { rr.y + 7 } else { rr.y + 3 },
                    name_w,
                    if name_one_line { wrapped_line_step(14) } else { rr.h - 6 },
                    shown_n,
                    FONT,
                    14,
                    600,
                    COL_TEXT_CRISP,
                );
                // The address shows under a one-line name; a long name uses the whole row.
                if name_one_line {
                    draw_text_box(
                        canvas,
                        rr.x + 54,
                        rr.y + 27,
                        name_w,
                        rr.h - 30,
                        &shown_e,
                        FONT,
                        11,
                        400,
                        COL_TEXT_SECONDARY,
                    );
                }
                let key = canonical_endpoint_key(&saved.endpoint);
                draw_ping_indicator(
                    canvas,
                    rr.x + rr.w - 170,
                    rr.y + (rr.h - 16) / 2,
                    self.server_pings.get(&key).copied(),
                );
                let join_btn = HitRect::new(rr.x + rr.w - 86, rr.y + 9, 76, 32);
                self.action_button(canvas, join_btn, "Join", true, action);
            }
        }
    }

    /// Clean Settings screen for client display/accessibility, privacy, and diagnostics.
    fn render_settings_view(
        &mut self,
        canvas: &mut OverlayCanvas,
        x0: i32,
        y0: i32,
        area_w: i32,
        _area_h: i32,
    ) {
        let col_w = (area_w - 64).clamp(520, 960);
        let cx = x0 + (area_w - col_w) / 2;
        let cy = y0 + 28;
        let gap = 20;
        let left_w = (col_w - gap) / 2;
        let right_w = col_w - gap - left_w;

        // Card 1: Display & Accessibility.
        let c1 = HitRect::new(cx, cy, left_w, 290);
        draw_card_frame(canvas, c1, 0.0);
        let lx = c1.x + 22;
        let lw = c1.w - 44;
        canvas.draw_text_styled(lx, c1.y + 20, "DISPLAY & MOTION", FONT, 11, 700, COL_BRAND_BRIGHT);
        canvas.draw_text_styled(lx, c1.y + 40, "Interface Preferences", FONT, 19, 700, COL_TEXT_CRISP);

        let a11y = self.accessibility.normalized();
        let rows: [(&str, &str, bool, HitAction); 3] = [
            (
                "Reduced Motion",
                "Disable hover, drawer, and nav slide transitions.",
                a11y.reduced_motion,
                HitAction::ToggleA11yReducedMotion,
            ),
            (
                "High Contrast",
                "Brighten structural borders and secondary labels.",
                a11y.high_contrast,
                HitAction::ToggleA11yHighContrast,
            ),
            (
                "Streamer Privacy Mode",
                "Redact server addresses and player identifiers.",
                self.streamer_mode.is_enabled(),
                HitAction::ToggleStreamerQuick,
            ),
        ];
        for (i, (title, sub, on, action)) in rows.into_iter().enumerate() {
            let ry = c1.y + 82 + i as i32 * 64;
            let rr = HitRect::new(lx - 4, ry, lw + 8, 54);
            let hov = self.hover_mix(action);
            canvas.round_rect(
                rr.x,
                rr.y,
                rr.w,
                rr.h,
                3,
                Some(mix_rgba(COL_BG_INSET, COL_BG_HOVER, hov * 0.6)),
                Some(COL_BORDER),
            );
            canvas.draw_text_clipped(
                rr.x + 14,
                rr.y + 9,
                rr.w - 76,
                title,
                FONT,
                14,
                600,
                COL_TEXT_PRIMARY,
            );
            canvas.draw_text_clipped(
                rr.x + 14,
                rr.y + 29,
                rr.w - 76,
                sub,
                FONT,
                12,
                400,
                COL_TEXT_SECONDARY,
            );
            // Clean rounded toggle switch.
            let sw_x = rr.x + rr.w - 54;
            let sw_y = rr.y + (rr.h - 24) / 2;
            canvas.round_rect(
                sw_x,
                sw_y,
                42,
                24,
                12,
                Some(if on { COL_ACCENT_BRAND } else { COL_BG_SURFACE }),
                Some(if on { COL_BRAND_BRIGHT } else { COL_BORDER }),
            );
            let knob_x = if on { sw_x + 30 } else { sw_x + 12 };
            canvas.fill_circle(knob_x as f32, (sw_y + 12) as f32, 8.0, COL_TEXT_CRISP);
            self.hit_rects.push((rr, action));
        }

        // Card 2: Client & Diagnostics.
        let c2 = HitRect::new(cx + left_w + gap, cy, right_w, 290);
        draw_card_frame(canvas, c2, 0.0);
        let rx = c2.x + 22;
        let rw = c2.w - 44;
        canvas.draw_text_styled(rx, c2.y + 20, "CLIENT & NETWORK", FONT, 11, 700, COL_ACCENT_BLUE);
        canvas.draw_text_styled(rx, c2.y + 40, "Diagnostics & Scale", FONT, 19, 700, COL_TEXT_CRISP);

        let scale_lbl = format!("Text Scale: {}%", (a11y.text_scale * 100.0).round() as i32);
        self.action_button(
            canvas,
            HitRect::new(rx, c2.y + 84, rw, 40),
            &scale_lbl,
            false,
            HitAction::CycleA11yTextScale,
        );

        canvas.round_rect(rx, c2.y + 138, rw, 74, 3, Some(COL_BG_INSET), Some(COL_BORDER));
        canvas.draw_text_styled(rx + 12, c2.y + 148, "DIRECTORY", FONT, 10, 700, COL_TEXT_MUTED);
        canvas.draw_text_clipped(
            rx + 12,
            c2.y + 166,
            rw - 24,
            &self.masterlist_url,
            FONT,
            12,
            400,
            COL_LOGO_SILVER,
        );
        canvas.draw_text_clipped(
            rx + 12,
            c2.y + 188,
            rw - 24,
            concat!("AmericasM ", env!("CARGO_PKG_VERSION")),
            FONT,
            11,
            500,
            COL_TEXT_MUTED,
        );

        self.action_button(
            canvas,
            HitRect::new(rx, c2.y + 228, rw, 40),
            "Export Diagnostics Report (F8)",
            false,
            HitAction::ClickExportDiagnostics,
        );
    }

    /// Sleek rounded Disconnect / TOFU Key-Changed recovery modal over a darkened backdrop scrim.
    pub(super) fn render_disconnect_modal_shell(
        &mut self,
        canvas: &mut OverlayCanvas,
        w: i32,
        h: i32,
    ) {
        let Some(card) = self.disconnect_card.clone() else {
            return;
        };
        // Translucent dark scrim over entire Startup Browser.
        canvas.blend_rect_phys(
            0,
            0,
            canvas.phys_width as i32,
            canvas.phys_height as i32,
            [0x0B, 0x0F, 0x15, 0xC4],
        );

        let lower = card.reason.to_ascii_lowercase();
        let is_key_mismatch = lower.contains("key mismatch")
            || lower.contains("key changed")
            || lower.contains("mitm");
        let cw = 560.min(w - 40).max(340);
        // A server name that wraps onto a second line makes the dialog one line taller.
        let card_name =
            server_title(&self.display_server_name(&card.server_name, &card.endpoint)).to_owned();
        let one_line = wrapped_line_step(16);
        let name_room = if wrap_words(canvas, FONT, &card_name, cw - 48, 16, 600).len() > 1 {
            text_box_height(canvas, FONT, &card_name, cw - 48, 2 * one_line, 16, 600)
        } else {
            one_line
        };
        let name_extra = name_room - one_line;
        // A long reason gets more lines (at 12 px or more) and the dialog grows with it.
        let reason_text = if is_key_mismatch {
            "This server's Ed25519 security key changed since your last visit. Click Trust New Key if the server was cleanly reinstalled.".to_owned()
        } else {
            self.display_redacted_text(&card.reason).into_owned()
        };
        let reason_px = if is_key_mismatch { 13 } else { 14 };
        let reason_pref = 3 * wrapped_line_step(reason_px);
        let reason_room =
            text_box_height(canvas, FONT, &reason_text, cw - 48, reason_pref, reason_px, 400);
        let ch = if is_key_mismatch { 250 } else { 226 } + name_extra + reason_room - reason_pref;
        let cx = (w - cw) / 2;
        let cy = (h - ch) / 2;
        let accent = if is_key_mismatch {
            COL_STATUS_WARN
        } else {
            COL_DANGER
        };

        canvas.round_rect_sheen(
            cx,
            cy,
            cw,
            ch,
            3,
            COL_BG_SURFACE,
            COL_BG_SIDEBAR,
            Some(COL_BORDER),
            Some(COL_TOP_HIGHLIGHT),
        );
        canvas.fill_rect(cx + 20, cy + 1, cw - 40, 3, accent);

        canvas.draw_text_styled(
            cx + 24,
            cy + 20,
            if is_key_mismatch {
                "SECURITY NOTICE"
            } else {
                "CONNECTION LOST"
            },
            FONT,
            11,
            700,
            accent,
        );
        canvas.draw_text_styled(
            cx + 24,
            cy + 38,
            if is_key_mismatch {
                "Server Identity Key Changed"
            } else {
                "Disconnected from Server"
            },
            FONT,
            20,
            700,
            COL_TEXT_CRISP,
        );

        draw_text_box(
            canvas,
            cx + 24,
            cy + 74,
            cw - 48,
            name_room,
            &card_name,
            FONT,
            16,
            600,
            COL_LOGO_SILVER,
        );
        draw_text_box(
            canvas,
            cx + 24,
            cy + 104 + name_extra,
            cw - 48,
            reason_room,
            &reason_text,
            FONT,
            reason_px,
            400,
            COL_TEXT_SECONDARY,
        );

        // Replace hit_rects so modal captures all clicks cleanly until dismissed.
        self.hit_rects.clear();
        let btn_y = cy + ch - 58;
        let primary_label = if is_key_mismatch {
            "Trust New Key"
        } else {
            "Reconnect"
        };
        self.action_button(
            canvas,
            HitRect::new(cx + 24, btn_y, 196, 38),
            primary_label,
            true,
            HitAction::ClickReconnectLast,
        );
        self.action_button(
            canvas,
            HitRect::new(cx + cw - 204, btn_y, 180, 38),
            "Back to Browser",
            false,
            HitAction::ClickDismissDisconnectCard,
        );
    }

    /// Cinematic high-color Loading Screen with cached hero backdrop and sleek 2-column bottom panel.
    pub(super) fn render_loading_screen_shell(&mut self, canvas: &mut OverlayCanvas) {
        let active_theme = self.loading_theme.clone().filter(|t| t.enabled);
        let active_theme = active_theme.as_ref();
        let bg_col = active_theme.map_or(COL_BG_APP, |t| t.bg_rgba);
        let accent_col = active_theme.map_or(COL_ACCENT_BRAND, |t| t.accent_rgba);
        let bg_opaque = [bg_col[0], bg_col[1], bg_col[2], 0xFF];

        // 100% opaque incremental diff frame.
        canvas.begin_opaque_diff(bg_opaque);

        let w = canvas.width as i32;
        let h = canvas.height as i32;

        // Cached full-bleed high-color hero backdrop with smooth dark vignette melting to bg_opaque
        // at y == 0 (preserves custom theme bg_rgba at pixel (0,0)!).
        blit_cached_hero(canvas, 0, 0, w, h, |sw, sh| HeroSurfaceKind::LoadingBackdrop {
            w: sw,
            h: sh,
            bg_rgba: bg_opaque,
            accent_rgba: accent_col,
        });

        let pad_x = if w >= 1280 { 44 } else { 24 };
        let panel_w = (w - pad_x * 2).clamp(520, 1520);
        let px = (w - panel_w) / 2;

        // ---- Floating Top Strip: Brand Lockup Left | Elapsed + Cancel Right ----
        let top_y = 26;
        canvas.draw_a1_logo_mark(px, top_y, 32);
        canvas.draw_text_styled(px + 42, top_y + 1, "AmericasM", FONT, 18, 700, COL_TEXT_CRISP);
        canvas.draw_text_styled(
            px + 42,
            top_y + 22,
            "MULTIPLAYER",
            FONT,
            10,
            600,
            COL_LOGO_SILVER,
        );

        let cancel_r = HitRect::new(px + panel_w - 132, top_y, 132, 34);
        self.action_button(
            canvas,
            cancel_r,
            "Cancel (Esc)",
            false,
            HitAction::ClickCancelLoading,
        );

        let elapsed_secs = self.loading_started_at.map_or(0, |t| t.elapsed().as_secs());
        let elapsed_str = format!("Elapsed {:02}:{:02}", elapsed_secs / 60, elapsed_secs % 60);
        let (ew, eh) = canvas.text_size(&elapsed_str, FONT, 12, 600);
        let el_w = ew + 28;
        let el_x = cancel_r.x - el_w - 10;
        canvas.round_rect(
            el_x,
            top_y,
            el_w,
            34,
            3,
            Some([0x15, 0x1A, 0x22, 0xE0]),
            Some(COL_BORDER),
        );
        canvas.fill_circle((el_x + 12) as f32, (top_y + 17) as f32, 3.2, accent_col);
        canvas.draw_text_styled(
            el_x + 21,
            top_y + (34 - eh) / 2,
            &elapsed_str,
            FONT,
            12,
            600,
            COL_LOGO_SILVER,
        );

        // ---- Smooth Progress Interpolation ----
        let target_pct = self.loading_progress_pct();
        if target_pct != self.anim.loading_pct_to {
            self.anim.loading_pct_from = self.anim.loading_pct_to;
            self.anim.loading_pct_to = target_pct;
            if self.anim.loading_pct_from > 0 {
                self.anim.loading_pct_since = Some(Instant::now());
            }
        }
        let prog_t = self.ease(self.anim.loading_pct_since, ANIM_PROGRESS_MS);
        let smooth_pct = f32::from(self.anim.loading_pct_from)
            + (f32::from(self.anim.loading_pct_to) - f32::from(self.anim.loading_pct_from)) * prog_t;
        let display_pct = smooth_pct.round().clamp(0.0, 100.0) as u8;

        // ---- Bottom Cinematic 2-Column Panel ----
        let failing = !self.loading_failures.is_empty();
        // The question about the server's own game files uses the failure panel's place.
        let restart = (!failing)
            .then(|| self.loading_stream_restart.clone())
            .flatten();
        let asking = (!failing && restart.is_none())
            .then(|| self.loading_stream_consent.clone())
            .flatten();
        let split_two_col = panel_w >= 840;
        let col_gap = 24;
        let left_w = if split_two_col {
            (panel_w - 56 - col_gap) * 58 / 100
        } else {
            panel_w - 56
        };
        // The panel grows by a row when the server title or subtitle wraps, and gives failed
        // resources room to wrap above the Retry buttons.
        let raw_title = active_theme
            .filter(|t| !t.title.is_empty())
            .map_or(self.loading_server_name.as_str(), |t| t.title.as_str());
        // The headline part of the name; the subtitle carries the server's tagline.
        let display_title = server_title(&self.display_server_name(raw_title, &self.loading_endpoint))
            .to_owned();
        let title_line = wrapped_line_step(28);
        let title_room = if wrap_words(canvas, FONT, &display_title, left_w, 28, 700).len() > 1 {
            text_box_height(canvas, FONT, &display_title, left_w, 2 * title_line, 28, 700)
        } else {
            title_line
        };
        let sub_line = wrapped_line_step(14);
        let sub_room = active_theme
            .filter(|t| !t.subtitle.is_empty())
            .map_or(sub_line, |t| {
                text_box_height(canvas, FONT, &t.subtitle, left_w, 2 * sub_line, 14, 400)
            });
        let grow = (title_room - title_line) + (sub_room - sub_line).max(0);
        let fail_room = if failing || asking.is_some() || restart.is_some() { 40 } else { 0 };
        // The right column needs room for every rule at 12 px, the tip and the links.
        let right_need = if split_two_col {
            let rw = panel_w - 56 - left_w - col_gap;
            active_theme.map_or(0, |t| {
                let rules: i32 = t
                    .rules
                    .iter()
                    .take(5)
                    .map(|r| wrap_words(canvas, FONT, &format!("10. {r}"), rw - 32, 12, 400).len() as i32 * 17 + 6)
                    .sum();
                44 + 38 + rules + 10 + 14 + 30 + 3 * 18 + 46
            })
        } else {
            0
        };
        let panel_h = (310 + fail_room + grow).max(right_need).min((h - 110).max(256));
        let py = h - panel_h - if h >= 820 { 38 } else { 22 };

        canvas.round_rect_sheen(
            px,
            py,
            panel_w,
            panel_h,
            3,
            [0x19, 0x20, 0x2B, 0xF2],
            [0x13, 0x18, 0x21, 0xF6],
            Some(COL_BORDER),
            Some(COL_TOP_HIGHLIGHT),
        );
        // Crisp 3px accent trim across panel top.
        canvas.fill_rect(
            px + 24,
            py + 1,
            96,
            3,
            if failing { COL_DANGER } else { accent_col },
        );

        let left_x = px + 28;
        let mut ly = py + 22;

        // Left Column: Server Name + Stage + Progress Bar + Detail Lines + 6-Step Tracker / Failure Panel.
        canvas.draw_text_styled(
            left_x,
            ly,
            if failing {
                "RESOURCE SYNC ISSUE"
            } else {
                "JOINING SERVER"
            },
            FONT,
            11,
            700,
            if failing {
                COL_DANGER
            } else {
                mix_rgba(accent_col, COL_TEXT_CRISP, 0.25)
            },
        );
        ly += 18;

        // A long server title or subtitle wraps onto a second line instead of being cut.
        let title_h = draw_text_box(
            canvas,
            left_x,
            ly,
            left_w,
            title_room,
            &display_title,
            FONT,
            28,
            700,
            COL_TEXT_CRISP,
        );
        ly += title_h.max(34) + 1;

        if let Some(sub) = active_theme
            .filter(|t| !t.subtitle.is_empty())
            .map(|t| t.subtitle.as_str())
        {
            let sub_h = draw_text_box(
                canvas,
                left_x,
                ly,
                left_w,
                sub_room,
                sub,
                FONT,
                14,
                400,
                COL_TEXT_SECONDARY,
            );
            ly += sub_h.max(20) + 6;
        } else {
            ly += 8;
        }

        // Stage label left, bold percentage right.
        let stage_label = self
            .loading_stage
            .label();
        let pct_str = format!("{display_pct}%");
        let (pw, _) = canvas.text_size(&pct_str, FONT, 16, 700);
        canvas.draw_text_clipped(
            left_x,
            ly,
            (left_w - pw - 16).max(80),
            stage_label,
            FONT,
            15,
            600,
            if failing { COL_ERROR_TEXT } else { COL_TEXT_PRIMARY },
        );
        canvas.draw_text_styled(
            left_x + left_w - pw,
            ly,
            &pct_str,
            FONT,
            16,
            700,
            if failing {
                COL_DANGER
            } else {
                mix_rgba(accent_col, COL_TEXT_CRISP, 0.22)
            },
        );
        ly += 28;

        // Smooth Rounded 10px Progress Bar with sheen fill.
        let bar_h = 10;
        canvas.round_rect(left_x, ly, left_w, bar_h, 3, Some(COL_BG_INSET), Some(COL_BORDER));
        let fill_w = ((left_w as f32) * (smooth_pct.clamp(0.0, 100.0) / 100.0)).round() as i32;
        if fill_w > 0 {
            let fill_top = if failing {
                COL_DANGER
            } else {
                mix_rgba(accent_col, COL_TEXT_CRISP, 0.18)
            };
            let fill_bot = if failing { [0xA8, 0x2B, 0x2B, 0xFF] } else { accent_col };
            canvas.round_rect_sheen(
                left_x,
                ly,
                fill_w.clamp(bar_h, left_w),
                bar_h,
                3,
                fill_top,
                fill_bot,
                None,
                Some([0xFF, 0xFF, 0xFF, 0x28]),
            );
        }
        ly += bar_h + 14;

        // Live detail lines.
        let (line1, line2) = self.loading_detail_lines();
        if let Some((text, col)) = line1 {
            let shown = self.display_redacted_text(&text);
            canvas.draw_text_clipped(left_x, ly, left_w, &shown, FONT, 14, 500, col);
            ly += 21;
        }
        if let Some((text, col)) = line2 {
            let shown = self.display_redacted_text(&text);
            canvas.draw_text_clipped(left_x, ly, left_w, &shown, FONT, 13, 500, col);
            ly += 19;
        }

        // Failure panel OR Horizontal 6-Step Milestone Bar.
        let steps_y = (py + panel_h
            - if failing || asking.is_some() || restart.is_some() {
                166
            } else {
                78
            })
        .max(ly + 8);
        if failing {
            let fh = (py + panel_h - steps_y - 18).max(90);
            canvas.round_rect(
                left_x,
                steps_y,
                left_w,
                fh,
                3,
                Some(COL_BG_INSET),
                Some(COL_DANGER),
            );
            let n = self.loading_failures.len();
            let err_title = if n == 1 {
                "1 resource failed to sync".to_owned()
            } else {
                format!("{n} resources failed to sync")
            };
            canvas.draw_text_clipped(
                left_x + 14,
                steps_y + 10,
                left_w - 28,
                &err_title,
                FONT,
                14,
                700,
                COL_ERROR_TEXT,
            );
            // Each failure wraps into its share of the space above the buttons.
            let shown = self.loading_failures.len().min(2);
            let rows_each = (((fh - 78) / 17).max(1) as usize / shown.max(1)).max(1);
            let mut fy = steps_y + 32;
            for (name, why) in self.loading_failures.iter().take(2) {
                fy += draw_wrapped_lines(
                    canvas,
                    left_x + 14,
                    fy,
                    left_w - 28,
                    &format!("{name}: {why}"),
                    11,
                    400,
                    COL_TEXT_PRIMARY,
                    rows_each,
                );
            }
            let act_y = steps_y + fh - 40;
            self.action_button(
                canvas,
                HitRect::new(left_x + 14, act_y, 110, 32),
                "Retry",
                true,
                HitAction::ClickRetryResources,
            );
            self.action_button(
                canvas,
                HitRect::new(left_x + 134, act_y, 134, 32),
                "Join anyway",
                false,
                HitAction::ClickJoinAnyway,
            );
            canvas.draw_text_clipped(
                left_x + 280,
                act_y + 8,
                (left_w - 294).max(40),
                RETRY_EXPLANATION,
                FONT,
                12,
                400,
                COL_TEXT_MUTED,
            );
        } else if let Some(other) = restart {
            let fh = (py + panel_h - steps_y - 18).max(90);
            canvas.round_rect(
                left_x,
                steps_y,
                left_w,
                fh,
                3,
                Some(COL_BG_INSET),
                Some(COL_BORDER),
            );
            canvas.draw_text_clipped(
                left_x + 14,
                steps_y + 10,
                left_w - 28,
                "Restart the game to join this server",
                FONT,
                14,
                700,
                COL_TEXT_PRIMARY,
            );
            let body = format!(
                "Cars, maps or models from {other} are still loaded, and the game can't unload \
                 them. Restart AmericasM, then join this server again."
            );
            let rows = ((fh - 78) / 17).max(1) as usize;
            draw_wrapped_lines(
                canvas,
                left_x + 14,
                steps_y + 32,
                left_w - 28,
                &body,
                12,
                400,
                COL_TEXT_MUTED,
                rows,
            );
            let act_y = steps_y + fh - 40;
            self.action_button(
                canvas,
                HitRect::new(left_x + 14, act_y, 150, 32),
                "Back to servers",
                false,
                HitAction::ClickCancelLoading,
            );
            self.action_button(
                canvas,
                HitRect::new(left_x + 174, act_y, 130, 32),
                "Quit game",
                false,
                HitAction::ClickQuit,
            );
        } else if let Some(prompt) = asking {
            let fh = (py + panel_h - steps_y - 18).max(90);
            canvas.round_rect(
                left_x,
                steps_y,
                left_w,
                fh,
                3,
                Some(COL_BG_INSET),
                Some(COL_BORDER),
            );
            canvas.draw_text_clipped(
                left_x + 14,
                steps_y + 10,
                left_w - 28,
                "Load this server's own game files?",
                FONT,
                14,
                700,
                COL_TEXT_PRIMARY,
            );
            let files = if prompt.files == 1 {
                "1 file".to_owned()
            } else {
                format!("{} files", prompt.files)
            };
            let body = format!(
                "This server adds its own cars, maps or models ({files}, {}). The game loads such files \
                 directly, so only allow it on servers you trust. Your answer is remembered for this server.",
                crate::join_gate::format_size(prompt.bytes)
            );
            let rows = ((fh - 78) / 17).max(1) as usize;
            draw_wrapped_lines(
                canvas,
                left_x + 14,
                steps_y + 32,
                left_w - 28,
                &body,
                12,
                400,
                COL_TEXT_MUTED,
                rows,
            );
            let act_y = steps_y + fh - 40;
            self.action_button(
                canvas,
                HitRect::new(left_x + 14, act_y, 110, 32),
                "Allow",
                false,
                HitAction::ClickAllowStreamContent,
            );
            self.action_button(
                canvas,
                HitRect::new(left_x + 134, act_y, 170, 32),
                "Play without them",
                false,
                HitAction::ClickSkipStreamContent,
            );
        } else {
            // Horizontal 6-step pipeline strip evenly distributed across full `left_w`.
            let cur_idx = self.loading_stage.step_index();
            let short_names = [
                "Resolve",
                "Connect",
                "Auth",
                "Resources",
                "World",
                "Spawn",
            ];
            let count = LoadingStage::ALL.len() as i32;
            let edge_pad = 26;
            let span_w = (left_w - edge_pad * 2).max(120);
            let node_x = |i: usize| -> i32 {
                left_x + edge_pad + (i as i32 * span_w) / (count - 1).max(1)
            };
            let node_y = steps_y + 18;
            for (i, st) in LoadingStage::ALL.iter().enumerate() {
                let idx = st.step_index();
                let nx = node_x(i);
                if i + 1 < LoadingStage::ALL.len() {
                    let next_nx = node_x(i + 1);
                    let line_col = if idx < cur_idx {
                        accent_col
                    } else {
                        COL_BORDER
                    };
                    canvas.fill_rect(nx + 12, node_y - 1, (next_nx - nx - 24).max(2), 2, line_col);
                }
                if idx < cur_idx {
                    canvas.fill_circle(nx as f32, node_y as f32, 9.0, accent_col);
                    draw_icon(canvas, NavIcon::Check, nx - 6, node_y - 6, 12, COL_TEXT_CRISP);
                } else if idx == cur_idx {
                    canvas.fill_circle(
                        nx as f32,
                        node_y as f32,
                        11.5,
                        [accent_col[0], accent_col[1], accent_col[2], 0x48],
                    );
                    canvas.fill_circle(nx as f32, node_y as f32, 7.5, COL_TEXT_CRISP);
                    canvas.fill_circle(nx as f32, node_y as f32, 4.0, accent_col);
                } else {
                    canvas.fill_circle(nx as f32, node_y as f32, 8.0, COL_BG_INSET);
                    canvas.stroke_circle(nx as f32, node_y as f32, 8.0, 1.5, COL_BORDER);
                }
                let lbl_col = if idx == cur_idx {
                    COL_TEXT_CRISP
                } else if idx < cur_idx {
                    COL_LOGO_SILVER
                } else {
                    COL_TEXT_MUTED
                };
                let weight = if idx == cur_idx { 700 } else { 500 };
                let (lw, _) = canvas.text_size(short_names[i], FONT, 12, weight);
                let lx_lbl = (nx - lw / 2).clamp(left_x, (left_x + left_w - lw).max(left_x));
                canvas.draw_text_styled(
                    lx_lbl,
                    node_y + 16,
                    short_names[i],
                    FONT,
                    12,
                    weight,
                    lbl_col,
                );
            }
        }

        // ---- Right Column: Rules / Quick Controls + Rotating Tip + Links ----
        if split_two_col {
            let rx = left_x + left_w + col_gap;
            let rw = panel_w - 56 - left_w - col_gap;
            let inner_y = py + 22;
            let inner_h = panel_h - 44;

            // The tip wraps onto up to three lines; the box grows to hold them.
            let tip_text = active_theme
                .and_then(|t| t.active_tip(elapsed_secs))
                .unwrap_or("Hold Z in game to see everyone on the server.");
            let tip_rows = wrap_words(canvas, FONT, tip_text, rw - 26, 12, 500).len().clamp(1, 3) as i32;
            let tip_h = 30 + tip_rows * 18;
            // Discord and website as a muted label plus the short link (no https://www.),
            // sharing one line when they fit, else one line each.
            let link_texts: Vec<(&str, String, [u8; 4])> = active_theme
                .map(|t| {
                    [
                        (!t.discord_url.trim().is_empty())
                            .then(|| ("Discord", display_link(&t.discord_url), COL_ACCENT_BLUE)),
                        (!t.website_url.trim().is_empty())
                            .then(|| ("Website", display_link(&t.website_url), COL_TEXT_SECONDARY)),
                    ]
                    .into_iter()
                    .flatten()
                    .collect()
                })
                .unwrap_or_default();
            let link_px = canvas.physical_font_size(12);
            let link_w = |label: &str, value: &str| {
                OverlayCanvas::measure_text(label, FONT, link_px, 600).0
                    + canvas.to_phys(8)
                    + OverlayCanvas::measure_text(value, FONT, link_px, 500).0
            };
            let links_one_line = canvas.to_phys(rw)
                >= link_texts.iter().map(|(l, v, _)| link_w(l, v)).sum::<i32>()
                    + canvas.to_phys(24) * (link_texts.len() as i32 - 1).max(0);
            let links_h = match (link_texts.len(), links_one_line) {
                (0, _) => 0,
                (1, _) | (_, true) => 28,
                _ => 48,
            };
            let box_h = (inner_h - tip_h - links_h - 14).max(110);

            canvas.round_rect(
                rx,
                inner_y,
                rw,
                box_h,
                3,
                Some([0x1B, 0x22, 0x2C, 0xDC]),
                Some(COL_BORDER),
            );

            if let Some(theme) = active_theme.filter(|t| !t.rules.is_empty()) {
                canvas.draw_text_styled(
                    rx + 16,
                    inner_y + 14,
                    "SERVER RULES",
                    FONT,
                    11,
                    700,
                    mix_rgba(accent_col, COL_TEXT_CRISP, 0.25),
                );
                // Every rule (up to five) is shown whole: each wraps onto as many rows as it
                // needs, and all of them shrink together when they don't fit in the box.
                let box_bottom = inner_y + box_h - 10;
                let top = inner_y + 38;
                let lines: Vec<String> = theme
                    .rules
                    .iter()
                    .take(5)
                    .enumerate()
                    .map(|(i, rule)| {
                        let already_numbered = rule
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_ascii_digit())
                            && rule.contains(". ");
                        if already_numbered {
                            rule.clone()
                        } else {
                            format!("{}. {rule}", i + 1)
                        }
                    })
                    .collect();
                let mut px = 13u16;
                let (rows, step) = loop {
                    let step = i32::from(px) + 5;
                    let rows: Vec<Vec<String>> = lines
                        .iter()
                        .map(|l| wrap_words(canvas, FONT, l, rw - 32, px, 400))
                        .collect();
                    let total: i32 = rows.iter().map(|r| r.len() as i32 * step + 6).sum();
                    if top + total - 6 <= box_bottom || px <= MIN_TEXT_PX {
                        #[cfg(test)]
                        if top + total - 6 > box_bottom {
                            note_text_cut(&lines.join(" "));
                        }
                        break (rows, step);
                    }
                    px -= 1;
                };
                let mut row_y = top;
                for rule_rows in &rows {
                    for row in rule_rows {
                        canvas.draw_text_clipped(
                            rx + 16,
                            row_y,
                            rw - 32,
                            row,
                            FONT,
                            px,
                            400,
                            COL_TEXT_PRIMARY,
                        );
                        row_y += step;
                    }
                    row_y += 6;
                }
            } else {
                canvas.draw_text_styled(
                    rx + 16,
                    inner_y + 14,
                    "QUICK CONTROLS",
                    FONT,
                    11,
                    700,
                    COL_ACCENT_BLUE,
                );
                let binds = [
                    ("T", "Open in-world chat & slash commands"),
                    ("N", "Hold for 3D proximity voice chat"),
                    ("Z", "Hold to view live player scoreboard"),
                    ("F8", "Toggle client console & diagnostics"),
                ];
                for (i, (key, desc)) in binds.iter().enumerate() {
                    let by = inner_y + 38 + i as i32 * 28;
                    if by + 22 > inner_y + box_h - 8 {
                        break;
                    }
                    canvas.round_rect(
                        rx + 16,
                        by,
                        30,
                        22,
                        3,
                        Some(COL_BG_INSET),
                        Some(COL_BORDER),
                    );
                    let (kw, kh) = canvas.text_size(key, FONT, 11, 700);
                    canvas.draw_text_styled(
                        rx + 16 + (30 - kw) / 2,
                        by + (22 - kh) / 2,
                        key,
                        FONT,
                        11,
                        700,
                        COL_LOGO_SILVER,
                    );
                    canvas.draw_text_clipped(
                        rx + 56,
                        by + 3,
                        rw - 72,
                        desc,
                        FONT,
                        13,
                        400,
                        COL_TEXT_SECONDARY,
                    );
                }
            }

            // Rotating Tip Bar (or clean default connection tip).
            let tip_y = inner_y + box_h + 10;
            canvas.round_rect(
                rx,
                tip_y,
                rw,
                tip_h,
                3,
                Some(COL_BG_INSET),
                Some(COL_BORDER),
            );
            canvas.round_rect(rx + 1, tip_y + 6, 3, tip_h - 12, 2, Some(accent_col), None);
            canvas.draw_text_styled(
                rx + 14,
                tip_y + 7,
                "TIP",
                FONT,
                10,
                700,
                mix_rgba(accent_col, COL_TEXT_CRISP, 0.25),
            );
            draw_wrapped_lines(
                canvas,
                rx + 14,
                tip_y + 23,
                rw - 26,
                tip_text,
                12,
                500,
                COL_TEXT_PRIMARY,
                3,
            );

            // Optional Discord / Website footer links.
            let mut lx_foot = rx;
            let mut row_y = tip_y + tip_h + 8;
            for (label, value, col) in &link_texts {
                let (lw, _) = canvas.text_size(label, FONT, 12, 600);
                canvas.draw_text_styled(lx_foot, row_y, label, FONT, 12, 600, COL_TEXT_MUTED);
                let vx = lx_foot + lw + 8;
                canvas.draw_text_clipped(
                    vx,
                    row_y,
                    (rx + rw - vx).max(40),
                    value,
                    FONT,
                    12,
                    500,
                    *col,
                );
                if links_one_line {
                    lx_foot = vx + canvas.text_size(value, FONT, 12, 500).0 + 24;
                } else {
                    row_y += 20;
                }
            }
        }
    }
}
