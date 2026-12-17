//! Painting for the sidebar, the five pages, alerts and toasts.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use americasm_browser::{ApplicationStatus, FormFieldType};
use americasm_installer::hub::HubServerEntry;
use americasm_installer::hub::language::{
    LANGUAGE_FILTERS, language_chip, language_country, language_detail,
};
use americasm_installer::hub::alerts::{
    AlertBannerViewModel, AvailabilityAlertKind, JoinConfirmationViewModel,
};
use americasm_installer::hub::media::{
    monogram_for_server, sanitize_server_description, validate_discord_invite_url,
    validate_website_url,
};
use americasm_installer::hub::preflight::{PreflightKind, PreflightTone};
use americasm_installer::hub::sanitize_direct_connect_addr;
use americasm_installer::hub::server_detail::{PlayerListStatus, ResourceListStatus, ago_text};
use americasm_installer::hub::trust::{ServerTrustBadges, is_internal_trust_or_size_tag};

use super::gfx::{C, Gfx, R, T, Weight};
use super::ui::{
    self, BG_CANVAS, BG_INSET, BG_INSET_SOFT, BG_RAIL, BG_SIDEBAR, BG_SURFACE, BG_SURFACE_HI,
    BG_TOPBAR, BORDER, BORDER_SUBTLE, Btn, BtnKind, DANGER, GREEN, GREEN_DEEP, GREEN_HI, Icon, Id,
    OK, SILVER, STAR, TEXT, TEXT_2, TEXT_3, TOP_HIGHLIGHT, WARN, WHITE, ease_out, icon, left, ts,
};
use super::{
    Cursor, FILTERS, HEADER_H, Hit, Page, PrefetchUiState, RAIL_W_COMPACT, RAIL_W_FULL, SORTS,
    ServerInfoState, State, ToastKind, WhitelistAnswer, WhitelistPhase,
    server_supports_in_launcher_apply,
};

const PAD: f32 = 32.0;
const MAX_W: f32 = 1440.0;
/// Home spreads wider so big monitors don't get empty side gutters.
const HOME_MAX_W: f32 = 1680.0;
const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn input_style(mono: bool) -> T {
    if mono {
        T::new(15.5, Weight::Regular).mono()
    } else {
        T::new(14.5, Weight::Regular)
    }
}

/// Distance from a field's left edge to its text.
pub fn input_text_left(mono: bool) -> f32 {
    if mono { 16.0 } else { 44.0 }
}

// ------------------------------------------------------------------ small helpers

fn hit(st: &mut State, id: Id, r: R) {
    hit_cursor(st, id, r, Cursor::Hand);
}

fn hit_cursor(st: &mut State, id: Id, r: R, cursor: Cursor) {
    let r = match st.clip {
        Some(c) => {
            let x0 = r.x.max(c.x);
            let y0 = r.y.max(c.y);
            let x1 = r.right().min(c.right());
            let y1 = r.bottom().min(c.bottom());
            if x1 <= x0 || y1 <= y0 {
                return;
            }
            R::new(x0, y0, x1 - x0, y1 - y0)
        }
        None => r,
    };
    st.hits.push(Hit { id, r, cursor });
}

fn hover(st: &mut State, id: &Id) -> f32 {
    let on = st.hover.as_ref() == Some(id);
    st.anim.to(id, 0, if on { 1.0 } else { 0.0 }, 16.0)
}

fn press(st: &mut State, id: &Id) -> f32 {
    let on = st.pressed.as_ref() == Some(id) && st.hover.as_ref() == Some(id);
    st.anim.to(id, 1, if on { 1.0 } else { 0.0 }, 30.0)
}

fn focused(st: &State, id: &Id) -> bool {
    st.focus_visible && st.focus.as_ref() == Some(id)
}

#[allow(clippy::too_many_arguments)]
fn button(st: &mut State, g: &mut Gfx, id: Id, r: R, label: &str, ic: Option<Icon>, kind: BtnKind) {
    hit(st, id.clone(), r);
    let b = Btn {
        label,
        icon: ic,
        kind,
        hover: hover(st, &id),
        press: press(st, &id),
        focus: focused(st, &id),
        enabled: true,
    };
    ui::paint_button(g, r, &b);
}

/// Places a button ending at `right` and returns its left edge.
#[allow(clippy::too_many_arguments)]
fn button_rtl(
    st: &mut State,
    g: &mut Gfx,
    id: Id,
    right: f32,
    y: f32,
    h: f32,
    label: &str,
    ic: Option<Icon>,
    kind: BtnKind,
) -> f32 {
    let w = ui::button_width(g, label, ic.is_some()).max(h);
    button(st, g, id, R::new(right - w, y, w, h), label, ic, kind);
    right - w
}

fn card(g: &mut Gfx, r: R) {
    ui::paint_card(g, r, 14.0);
}

fn wrapped(g: &mut Gfx, text: &str, x: f32, y: f32, w: f32, t: T, c: C) -> f32 {
    let t = t.wrap(1.55);
    let (_, h) = g.measure(text, t, w);
    g.text(text, R::new(x, y, w, h + 4.0), t, c);
    h
}

fn content_column(st: &State, max: f32) -> (f32, f32) {
    content_column_in(st.view.x, st.view.w, max)
}

fn content_column_in(area_x: f32, area_w: f32, max: f32) -> (f32, f32) {
    let pad = if area_w < 640.0 { 20.0 } else { PAD };
    let avail = (area_w - pad * 2.0).max(200.0);
    let w = avail.min(max);
    (area_x + pad + (avail - w) / 2.0, w)
}

fn rail_width(window_w: f32) -> f32 {
    if window_w >= 840.0 {
        RAIL_W_FULL
    } else {
        RAIL_W_COMPACT
    }
}

fn server_tags(e: &HubServerEntry, limit: usize) -> Vec<String> {
    e.tags
        .iter()
        .filter(|t| {
            !matches!(
                t.to_ascii_lowercase().as_str(),
                "lan" | "whitelisted" | "whitelist" | "whitelist-apps" | "apply"
            ) && !is_internal_trust_or_size_tag(t)
        })
        .take(limit)
        .map(|t| title_case(t))
        .collect()
}

fn ping_text(e: &HubServerEntry) -> (String, C) {
    match (e.ping_ms, e.online) {
        (Some(ms), _) => (format!("{ms} ms"), ui::ping_color(ms)),
        (None, Some(false)) => ("Offline".to_owned(), TEXT_3),
        _ => ("–".to_owned(), TEXT_3),
    }
}

fn players_text(e: &HubServerEntry) -> String {
    e.players
        .map_or_else(|| "–".to_owned(), |(p, m)| format!("{p} / {m}"))
}

fn is_whitelisted(e: &HubServerEntry) -> bool {
    e.tags
        .iter()
        .any(|t| t.eq_ignore_ascii_case("whitelisted") || t.eq_ignore_ascii_case("whitelist"))
}

fn title_case(s: &str) -> String {
    let mut out = String::new();
    for (i, w) in s
        .split(['-', '_', ' '])
        .filter(|w| !w.is_empty())
        .enumerate()
    {
        if i > 0 {
            out.push(' ');
        }
        let mut cs = w.chars();
        if let Some(f) = cs.next() {
            out.extend(f.to_uppercase());
            out.push_str(cs.as_str());
        }
    }
    out
}

fn server_subtitle(st: &State, e: &HubServerEntry) -> String {
    if let Some(d) = st
        .showcase_for(&e.endpoint)
        .description
        .as_deref()
        .and_then(sanitize_server_description)
    {
        return d.lines().next().unwrap_or_default().to_owned();
    }
    let tags: Vec<String> = e
        .tags
        .iter()
        .filter(|t| {
            !matches!(
                t.to_ascii_lowercase().as_str(),
                "lan" | "whitelisted" | "whitelist" | "whitelist-apps" | "apply"
            ) && !is_internal_trust_or_size_tag(t)
        })
        .take(4)
        .map(|t| title_case(t))
        .collect();
    if !tags.is_empty() {
        return tags.join(" · ");
    }
    if e.lan {
        "Found on your local network".to_owned()
    } else {
        e.endpoint.clone()
    }
}

fn server_icon(st: &mut State, g: &mut Gfx, e: &HubServerEntry, r: R, radius: f32) {
    let sc = st.showcase_for(&e.endpoint);
    if let Some(url) = sc.icon_url.as_deref()
        && let Some(img) = st.media_image(url)
    {
        g.push_round_clip(r, radius);
        g.image_cover(img, r, 0.5, 0.5, 1.0, 1.0);
        g.pop_layer();
        g.round_stroke(r, radius, C::rgb(255, 255, 255).a(0.08), 1.0);
        return;
    }
    let m = monogram_for_server(&e.name, &e.endpoint);
    let (bg, fg) = (C::from_colorref(m.bg_color), C::from_colorref(m.fg_color));
    g.round(r, radius, bg);
    g.round_stroke(r, radius, fg.a(0.22), 1.0);
    if e.lan && e.name.trim().is_empty() {
        let s = r.w * 0.5;
        icon(g, Icon::Lan, r.cx() - s / 2.0, r.cy() - s / 2.0, s, fg);
    } else {
        g.text(
            &m.initials,
            r,
            T::new(r.h * 0.36, Weight::Semi).center(),
            fg,
        );
    }
}

// ------------------------------------------------------------------ frame

pub fn paint(st: &mut State, g: &mut Gfx) {
    let (w, h) = st.size;
    let rw = rail_width(w);
    let main_x = rw;
    let main_w = (w - rw).max(200.0);
    let is_home = st.page == Page::Home;

    // Home runs its cinematic hero under the transparent top bar; other pages
    // start cleanly below the solid top bar.
    let mut top = if is_home { 0.0 } else { HEADER_H };
    if !is_home {
        top += alert_banner(st, g, R::new(main_x, HEADER_H, main_w, h - HEADER_H));
    }
    st.view = R::new(main_x, top, main_w, h - top);

    // Page transition: a calm fade and short rise.
    st.page_t = ui::approach(st.page_t, 1.0, st.anim.dt, 11.0);
    if st.page_t < 0.999 {
        st.anim.busy = true;
    }
    let t = ease_out(st.page_t);

    let (cur, target) = st.scroll.get(&st.page).copied().unwrap_or((0.0, 0.0));
    let max = (st.content_h - st.view.h).max(0.0);
    let target = target.clamp(0.0, max);
    let cur = ui::approach(cur, target, st.anim.dt, 18.0);
    if (cur - target).abs() > 0.3 {
        st.anim.busy = true;
    }
    st.scroll.insert(st.page, (cur, target));
    let scroll = cur.round();

    st.clip = Some(st.view);
    g.push_clip(st.view);
    g.alpha = t;
    let rise = (1.0 - t) * 12.0;
    let y0 = st.view.y - scroll + rise;
    let height = match st.page {
        Page::Home => home(st, g, y0),
        Page::Servers => servers(st, g, y0),
        Page::Detail => detail(st, g, y0),
        Page::Direct => direct(st, g, y0),
        Page::Settings => settings(st, g, y0),
    };
    g.alpha = 1.0;
    st.content_h = height;
    scrollbar(st, g, scroll);
    g.pop_clip();
    st.clip = None;

    let solid = if is_home {
        (scroll / 140.0).clamp(0.0, 1.0)
    } else {
        1.0
    };
    topbar(st, g, main_x, main_w, solid);
    rail(st, g, h, rw);
    if st.bug_consent == americasm_installer::bug_report::Consent::Ask && st.installed() {
        bug_consent_popup(st, g, w, h);
    }
    toasts(st, g);
}

/// One-time question: send anonymous bug reports? Covers the whole window until answered.
fn bug_consent_popup(st: &mut State, g: &mut Gfx, w: f32, h: f32) {
    // Only the popup's buttons can be clicked while it is open.
    st.hits.clear();
    g.fill(R::new(0.0, 0.0, w, h), BG_INSET.a(0.78));

    let cw = (w - 64.0).clamp(320.0, 640.0);
    let pad = 30.0;
    let iw = cw - pad * 2.0;
    let title = "Help us fix bugs faster?";
    let intro = "When the game crashes, or a script, a native or an in-game page stops working, \
the launcher can send an anonymous report to the AmericasM developers.";
    let sent = "The error and the log lines around it, the script stack trace, \
AmericasM and Windows version, memory size, and what broke and when.";
    let never = "Your name, IP address, player ID, Windows user or PC name, \
server address, passwords or tokens.";
    let foot = "You can turn this on or off at any time in Settings \u{2192} Help.";
    let body_t = ts::BODY.wrap(1.5);
    let small_t = ts::SMALL.wrap(1.45);
    let title_t = ts::H2;
    let col_w = iw - 28.0;
    let h_intro = g.measure(intro, body_t, iw).1;
    let h_sent = g.measure(sent, body_t, col_w).1;
    let h_never = g.measure(never, body_t, col_w).1;
    let h_foot = g.measure(foot, small_t, iw).1;
    let card_h = pad + 30.0 + 16.0 + h_intro + 18.0
        + 22.0 + h_sent + 12.0
        + 22.0 + h_never + 16.0
        + h_foot + 24.0 + 44.0 + pad;
    let card_r = R::new(
        ((w - cw) / 2.0).round(),
        ((h - card_h) / 2.0).max(16.0).round(),
        cw,
        card_h,
    );
    ui::paint_card(g, card_r, 16.0);
    g.round(R::new(card_r.x, card_r.y + 18.0, 4.0, card_h - 36.0), 2.0, ui::BLUE);

    let x = card_r.x + pad;
    let mut y = card_r.y + pad;
    icon(g, Icon::Shield, x, y + 3.0, 24.0, ui::BLUE);
    g.text(title, R::new(x + 36.0, y, iw - 36.0, 30.0), left(title_t), TEXT);
    y += 30.0 + 16.0;
    g.text(intro, R::new(x, y, iw, h_intro + 4.0), body_t, TEXT_2);
    y += h_intro + 18.0;

    g.text("SENT", R::new(x, y, iw, 18.0), left(ts::EYEBROW), OK);
    y += 22.0;
    icon(g, Icon::Check, x, y + 2.0, 18.0, OK);
    g.text(sent, R::new(x + 28.0, y, col_w, h_sent + 4.0), body_t, TEXT);
    y += h_sent + 12.0;

    g.text("NEVER SENT", R::new(x, y, iw, 18.0), left(ts::EYEBROW), WARN);
    y += 22.0;
    icon(g, Icon::Lock, x, y + 2.0, 18.0, WARN);
    g.text(never, R::new(x + 28.0, y, col_w, h_never + 4.0), body_t, TEXT);
    y += h_never + 16.0;

    g.text(foot, R::new(x, y, iw, h_foot + 4.0), small_t, TEXT_3);
    y += h_foot + 24.0;

    let right = card_r.right() - pad;
    let bl = button_rtl(
        st,
        g,
        Id::BugConsentYes,
        right,
        y,
        44.0,
        "Send anonymous reports",
        Some(Icon::Check),
        BtnKind::Primary,
    );
    button_rtl(
        st,
        g,
        Id::BugConsentNo,
        bl - 10.0,
        y,
        44.0,
        "No thanks",
        None,
        BtnKind::Secondary,
    );
}

fn scrollbar(st: &mut State, g: &mut Gfx, scroll: f32) {
    let view = st.view;
    if st.content_h <= view.h + 1.0 {
        return;
    }
    let frac = view.h / st.content_h;
    let th = (view.h * frac).max(40.0);
    let ty = view.y + (view.h - th) * (scroll / (st.content_h - view.h)).clamp(0.0, 1.0);
    let near = st.anim.to(
        &Id::Back,
        7,
        if st.mouse_near_right() { 1.0 } else { 0.0 },
        10.0,
    );
    g.round(
        R::new(view.right() - 9.0, ty + 3.0, 5.0, th - 6.0),
        2.5,
        TEXT_3.a(0.28 + 0.38 * near),
    );
}

impl State {
    fn mouse_near_right(&self) -> bool {
        self.mouse.0 > self.view.right() - 60.0 && self.mouse.0 >= 0.0
    }
}

// ------------------------------------------------------------------ Launcher shell (left rail + topbar)

fn rail(st: &mut State, g: &mut Gfx, h: f32, rw: f32) {
    let compact = rw < 120.0;
    let rr = R::new(0.0, 0.0, rw, h);
    g.fill(rr, BG_RAIL);
    g.fill(R::new(rw - 1.0, 0.0, 1.0, h), BORDER);

    // Brand block at top of rail.
    let brand_h = 68.0;
    if compact {
        ui::logo_mark(g, (rw - 32.0) / 2.0, (brand_h - 32.0) / 2.0, 32.0, 1.0);
    } else {
        ui::logo_mark(g, 18.0, (brand_h - 30.0) / 2.0, 30.0, 1.0);
        let brand_t = T::new(18.5, Weight::Semi).track(-0.3);
        let (bw, _) = g.measure("AmericasM", brand_t, 140.0);
        g.text(
            "AmericasM",
            R::new(56.0, 0.0, bw + 4.0, brand_h),
            left(brand_t),
            WHITE,
        );
        let ver: String = VERSION.split('.').take(2).collect::<Vec<_>>().join(".");
        let chip_x = 56.0 + bw + 8.0;
        if chip_x + 34.0 < rw - 10.0 {
            let vc = R::new(chip_x, brand_h / 2.0 - 10.0, 36.0, 20.0);
            g.round(vc, 6.0, GREEN_DEEP.a(0.55));
            g.round_stroke(vc, 6.0, GREEN.a(0.65), 1.0);
            g.text(&ver, vc, T::new(11.0, Weight::Semi).center(), SILVER);
        }
    }
    g.fill(R::new(14.0, brand_h, rw - 28.0, 1.0), BORDER_SUBTLE);

    // Navigation stack.
    let mut y = brand_h + 18.0;
    if !compact {
        g.text(
            "NAVIGATION",
            R::new(20.0, y, rw - 36.0, 16.0),
            left(T::new(10.5, Weight::Semi).track(1.3)),
            TEXT_3,
        );
        y += 24.0;
    }

    let items: [(Page, &str, Icon); 4] = [
        (Page::Home, "Home", Icon::Home),
        (Page::Servers, "Servers", Icon::Globe),
        (Page::Direct, "Direct Connect", Icon::Link),
        (Page::Settings, "Settings", Icon::Sliders),
    ];
    let active_page = if st.page == Page::Detail {
        Page::Servers
    } else {
        st.page
    };
    let item_h = 44.0;
    let item_gap = 6.0;
    let pad_x = 12.0;
    let mut rects = Vec::with_capacity(items.len());
    for i in 0..items.len() {
        rects.push(R::new(
            pad_x,
            y + i as f32 * (item_h + item_gap),
            rw - pad_x * 2.0,
            item_h,
        ));
    }

    // Smooth animated sliding active indicator pill + #5B8E1C left accent bar.
    let ai = items.iter().position(|it| it.0 == active_page).unwrap_or(0);
    let target_y = rects[ai].y;
    let ay = st.anim.to(&Id::Nav(Page::Home), 9, target_y, 18.0);
    let active_r = R::new(pad_x, ay, rw - pad_x * 2.0, item_h);
    g.round(active_r, 10.0, BG_SURFACE);
    g.round(active_r, 10.0, GREEN.a(0.14));
    g.round_stroke(active_r, 10.0, BORDER, 1.0);
    g.fill(
        R::new(active_r.x + 10.0, active_r.y + 1.0, (active_r.w - 20.0).max(0.0), 1.0),
        TOP_HIGHLIGHT,
    );
    // Flat #73B324 active indicator bar.
    let bar_r = R::new(active_r.x + 2.0, active_r.y + 9.0, 3.5, active_r.h - 18.0);
    g.round(bar_r, 1.75, GREEN_HI);

    let (srv_count, _) = st.online_counts();
    for (i, (page, label, ic)) in items.iter().enumerate() {
        let r = rects[i];
        let id = Id::Nav(*page);
        hit(st, id.clone(), r);
        let hv = hover(st, &id);
        let active = *page == active_page;
        if !active && hv > 0.01 {
            g.round(r, 10.0, BG_SURFACE_HI.a(0.55 * hv));
        }
        if focused(st, &id) {
            g.round_stroke(r, 10.0, ui::BLUE, 2.0);
        }
        let icon_c = if active {
            GREEN_HI
        } else {
            TEXT_2.mix(WHITE, hv)
        };
        let label_c = if active {
            WHITE
        } else {
            TEXT_2.mix(TEXT, hv)
        };
        if compact {
            icon(g, *ic, r.cx() - 9.5, r.cy() - 9.5, 19.0, icon_c);
        } else {
            icon(g, *ic, r.x + 14.0, r.cy() - 9.0, 18.0, icon_c);
            let badge_reserve = if *page == Page::Servers && srv_count > 0 {
                42.0
            } else {
                12.0
            };
            g.text(
                label,
                R::new(r.x + 42.0, r.y, r.w - 42.0 - badge_reserve, r.h),
                left(T::new(14.5, if active { Weight::Semi } else { Weight::Medium })),
                label_c,
            );
            if *page == Page::Servers && srv_count > 0 {
                let cnt = srv_count.to_string();
                let (cw, _) = g.measure(&cnt, T::new(11.5, Weight::Semi), 40.0);
                let bw = (cw + 12.0).max(24.0);
                let br = R::new(r.right() - bw - 10.0, r.cy() - 10.0, bw, 20.0);
                g.round(
                    br,
                    10.0,
                    if active {
                        GREEN_DEEP.a(0.65)
                    } else {
                        BG_INSET_SOFT
                    },
                );
                g.text(
                    &cnt,
                    br,
                    T::new(11.5, Weight::Semi).center(),
                    if active { SILVER } else { TEXT_2 },
                );
            }
        }
    }

    // Bottom Readiness / Install card.
    let (head, _sub, tone) = st.preflight.sidebar_summary(VERSION);
    let head = if st.installed() {
        head
    } else {
        "Not installed".to_owned()
    };
    let onboarding_pending =
        st.show_onboarding_card() && st.onboarding_steps() != (true, true, true);
    let dot = if !st.installed() || onboarding_pending {
        WARN
    } else {
        match tone {
            PreflightTone::Ready => OK,
            PreflightTone::Warn => WARN,
            PreflightTone::Info => ui::BLUE,
        }
    };
    if compact {
        let r = R::new((rw - 42.0) / 2.0, h - 58.0, 42.0, 42.0);
        let id = Id::StatusPill;
        hit(st, id.clone(), r);
        let hv = hover(st, &id);
        g.round(r, 12.0, BG_CANVAS.mix(BG_SURFACE_HI, hv));
        g.round_stroke(r, 12.0, dot.a(0.45), 1.0);
        if st.preflight.is_checking {
            spinner(st, g, r.cx(), r.cy(), 6.5, dot);
        } else {
            g.circle(r.cx(), r.cy(), 7.0, dot.a(0.22));
            g.circle(r.cx(), r.cy(), 3.8, dot);
        }
        if focused(st, &id) {
            g.round_stroke(r, 12.0, ui::BLUE, 2.0);
        }
    } else {
        let card_h = 66.0;
        let card_r = R::new(12.0, h - card_h - 34.0, rw - 24.0, card_h);
        let id = Id::StatusPill;
        hit(st, id.clone(), card_r);
        let hv = hover(st, &id);
        g.round(card_r, 12.0, BG_CANVAS.mix(BG_SURFACE, hv));
        g.round_stroke(card_r, 12.0, BORDER.mix(dot.a(0.65), 0.35 + hv * 0.4), 1.0);
        if st.preflight.is_checking {
            spinner(st, g, card_r.x + 20.0, card_r.y + 23.0, 6.0, dot);
        } else {
            g.circle(card_r.x + 20.0, card_r.y + 23.0, 6.5, dot.a(0.22));
            g.circle(card_r.x + 20.0, card_r.y + 23.0, 3.5, dot);
        }
        g.text(
            &head,
            R::new(card_r.x + 34.0, card_r.y + 12.0, card_r.w - 44.0, 22.0),
            left(ts::SMALL_M),
            TEXT,
        );
        let sub_line = if !st.installed() {
            "Open Setup to install".to_owned()
        } else if onboarding_pending {
            format!("Setup needed · v{VERSION}")
        } else if st.preflight.is_checking {
            format!("Checking… · v{VERSION}")
        } else if st.preflight.all_ready() {
            format!("Ready to play · v{VERSION}")
        } else {
            format!("Needs attention · v{VERSION}")
        };
        g.text(
            &sub_line,
            R::new(card_r.x + 14.0, card_r.y + 37.0, card_r.w - 28.0, 18.0),
            left(T::new(11.5, Weight::Regular)),
            TEXT_3,
        );
        if focused(st, &id) {
            g.round_stroke(card_r, 12.0, ui::BLUE, 2.0);
        }
        g.text(
            "Singleplayer saves untouched",
            R::new(14.0, h - 24.0, rw - 28.0, 16.0),
            T::new(11.0, Weight::Regular).center(),
            TEXT_3,
        );
    }
}

fn topbar(st: &mut State, g: &mut Gfx, main_x: f32, main_w: f32, solid: f32) {
    let hh = HEADER_H;
    let is_home = st.page == Page::Home;
    if solid > 0.01 {
        g.fill(R::new(main_x, 0.0, main_w, hh), BG_TOPBAR.a(0.95 * solid));
        g.fill(R::new(main_x, hh - 1.0, main_w, 1.0), BORDER.a(solid));
    }

    let pad = if main_w < 640.0 { 20.0 } else { PAD };
    let (servers, players) = st.online_counts();
    let net_label = format!("{servers} live · {players} players");
    let net_t = T::new(12.5, Weight::Medium);
    let (nw, _) = g.measure(&net_label, net_t, 260.0);
    let pill_w = nw + 34.0;

    if !is_home {
        let title = match st.page {
            Page::Home => "Home",
            Page::Servers => "Server Browser",
            Page::Detail => "Server Details",
            Page::Direct => "Direct Connect",
            Page::Settings => "Settings",
        };
        let title_t = T::new(15.5, Weight::Semi);
        let (tw, _) = g.measure(title, title_t, 240.0);
        g.text(
            title,
            R::new(main_x + pad, 0.0, tw + 8.0, hh),
            left(title_t),
            TEXT,
        );
        let pill_x = main_x + pad + tw + 18.0;
        if pill_x + pill_w < main_x + main_w - 170.0 {
            let pr = R::new(pill_x, (hh - 28.0) / 2.0, pill_w, 28.0);
            g.round(pr, 14.0, BG_INSET_SOFT);
            g.round_stroke(pr, 14.0, BORDER, 1.0);
            g.circle(pr.x + 13.0, pr.cy(), 3.5, OK);
            g.text(
                &net_label,
                R::new(pr.x + 23.0, pr.y, pr.w - 30.0, pr.h),
                left(net_t),
                TEXT_2,
            );
        }
        // Compact quick-launch CTA on the right of non-Home pages.
        let cta_label = if st.installed() { "Play now" } else { "Install" };
        let cw = ui::button_width(g, cta_label, true).clamp(112.0, 152.0);
        button(
            st,
            g,
            Id::Play,
            R::new(main_x + main_w - pad - cw, (hh - 36.0) / 2.0, cw, 36.0),
            cta_label,
            Some(Icon::Play),
            BtnKind::Primary,
        );
    } else if main_w >= 460.0 {
        // Subtle floating live status pill over the top-right of Home's hero.
        let pr = R::new(main_x + main_w - pad - pill_w, (hh - 30.0) / 2.0, pill_w, 30.0);
        g.round(pr, 15.0, BG_TOPBAR.a(0.76));
        g.round_stroke(pr, 15.0, BORDER.a(0.85), 1.0);
        g.circle(pr.x + 13.0, pr.cy(), 5.5, OK.a(0.22));
        g.circle(pr.x + 13.0, pr.cy(), 3.2, OK);
        g.text(
            &net_label,
            R::new(pr.x + 24.0, pr.y, pr.w - 32.0, pr.h),
            left(net_t),
            SILVER,
        );
    }
}

fn spinner(st: &mut State, g: &mut Gfx, cx: f32, cy: f32, r: f32, c: C) {
    st.anim.busy = true;
    let t = st.started.elapsed().as_secs_f32();
    let start = t * 5.5;
    let pts: Vec<(f32, f32)> = (0..=18)
        .map(|i| {
            let a = start + i as f32 / 18.0 * 4.2;
            (cx + r * a.cos(), cy + r * a.sin())
        })
        .collect();
    g.polyline(&pts, c, 2.0, false);
}

// ------------------------------------------------------------------ alerts

fn alert_banner(st: &mut State, g: &mut Gfx, content: R) -> f32 {
    let (text, accent, buttons): (String, C, Vec<(Id, &'static str, BtnKind)>) =
        if let Some(p) = st.pending_alert_join.clone() {
            let vm = JoinConfirmationViewModel::from_pending(&p);
            (
                format!("{} {}", vm.heading, vm.prompt),
                ui::BLUE,
                vec![
                    (
                        Id::AlertCancel(p.alert_id),
                        vm.cancel_label,
                        BtnKind::Secondary,
                    ),
                    (
                        Id::AlertConfirm(p.alert_id),
                        vm.confirm_label,
                        BtnKind::Primary,
                    ),
                ],
            )
        } else if let Some(a) = st.alert_tracker.active_alerts().into_iter().next() {
            let vm = AlertBannerViewModel::from_alert(&a);
            let accent = match a.kind {
                AvailabilityAlertKind::ServerCameOnline => OK,
                AvailabilityAlertKind::SlotAvailable { .. } => ui::BLUE,
            };
            (
                vm.title.clone(),
                accent,
                vec![
                    (
                        Id::AlertDismiss(a.alert_id),
                        vm.secondary_action_label,
                        BtnKind::Secondary,
                    ),
                    (
                        Id::AlertJoin(a.alert_id),
                        vm.primary_action_label,
                        BtnKind::Primary,
                    ),
                ],
            )
        } else {
            return 0.0;
        };
    let h = 64.0;
    let r = R::new(
        content.x + 24.0,
        content.y + 14.0,
        content.w - 48.0,
        h - 14.0,
    );
    g.round(r, 12.0, BG_SURFACE_HI);
    g.round(R::new(r.x, r.y, 4.0, r.h), 2.0, accent);
    icon(g, Icon::Bell, r.x + 18.0, r.cy() - 10.0, 20.0, accent);
    let mut right = r.right() - 10.0;
    for (id, label, kind) in buttons.into_iter().rev() {
        right = button_rtl(st, g, id, right, r.y + 8.0, r.h - 16.0, label, None, kind) - 8.0;
    }
    g.text(
        &text,
        R::new(r.x + 50.0, r.y, right - r.x - 60.0, r.h),
        left(ts::BODY_M),
        TEXT,
    );
    h + 4.0
}

// ------------------------------------------------------------------ home

fn home(st: &mut State, g: &mut Gfx, y0: f32) -> f32 {
    let view = st.view;
    let hero_h = (view.w * 0.37)
        .clamp(360.0, 470.0)
        .min((view.h * 0.58).max(350.0));
    hero(st, g, R::new(view.x, y0, view.w, hero_h));
    let (x, cw) = content_column(st, HOME_MAX_W);
    let mut y = y0 + hero_h + 20.0;
    y += alert_banner(st, g, R::new(x - 24.0, y - 14.0, cw + 48.0, 0.0));
    y += onboarding_card(st, g, R::new(x, y, cw, 0.0));
    y += featured_servers(st, g, x, y, cw);
    y += if cw >= 880.0 {
        news_split(st, g, R::new(x, y + 6.0, cw, 0.0))
    } else {
        news(st, g, R::new(x, y + 6.0, cw, 0.0), true)
    } + 8.0;
    y + 40.0 - y0
}

fn onboarding_card(st: &mut State, g: &mut Gfx, r: R) -> f32 {
    if !st.show_onboarding_card() {
        return 0.0;
    }
    let (s1, s2, s3) = st.onboarding_steps();
    let done_count = usize::from(s1) + usize::from(s2) + usize::from(s3);
    let next_step = if !s1 {
        Some(0)
    } else if !s2 {
        Some(1)
    } else if !s3 {
        Some(2)
    } else {
        None
    };

    let pad_x = 22.0;
    let pad_y = 18.0;
    let inner_w = (r.w - pad_x * 2.0).max(200.0);
    let three_col = r.w >= 760.0;
    let header_h = 58.0;
    let gap = 12.0;
    let step_h = if three_col { 142.0 } else { 126.0 };
    let grid_h = if three_col {
        step_h
    } else {
        step_h * 3.0 + gap * 2.0
    };
    let card_h = pad_y + header_h + 12.0 + grid_h + pad_y;
    let card = R::new(r.x, r.y, r.w, card_h);

    ui::paint_card(g, card, 14.0);

    let hx = card.x + pad_x;
    let hy = card.y + pad_y;
    let all_done = done_count == 3;
    let _dismiss_left = if all_done {
        button_rtl(
            st,
            g,
            Id::DismissOnboarding,
            card.right() - pad_x,
            hy - 2.0,
            34.0,
            "Continue",
            Some(Icon::Check),
            BtnKind::Primary,
        )
    } else {
        button_rtl(
            st,
            g,
            Id::DismissOnboarding,
            card.right() - pad_x,
            hy - 2.0,
            32.0,
            "Dismiss",
            Some(Icon::Close),
            BtnKind::Ghost,
        )
    };
    let title = "Get ready to play";
    let title_t = T::new(18.0, Weight::Semi);
    let (tw, _) = g.measure(title, title_t, 400.0);
    g.text(title, R::new(hx, hy, tw + 8.0, 24.0), left(title_t), TEXT);

    let progress = if all_done {
        "All set · 3 of 3".to_owned()
    } else {
        format!("{done_count} of 3 done")
    };
    let (pfg, pbg) = if all_done {
        (OK, OK.a(0.16))
    } else {
        (GREEN_HI, GREEN_DEEP.a(0.35))
    };
    ui::chip(g, &progress, hx + tw + 12.0, hy + 1.0, pfg, pbg);

    let subtitle = if all_done {
        "All set. Click Continue to play."
    } else {
        "Do these three steps once. Your singleplayer saves are never touched."
    };
    g.text(
        subtitle,
        R::new(hx, hy + 34.0, inner_w, 22.0),
        left(ts::SMALL),
        TEXT_2,
    );

    let step1_sub = if s1 {
        let dir = st
            .target_dir()
            .map(|d| d.display().to_string())
            .unwrap_or_default();
        match &st.preflight.host_name {
            Some(name) if !dir.is_empty() => format!("{name} · {dir}"),
            Some(name) => format!("{name} detected"),
            None => dir,
        }
    } else {
        "Pick your larp, VODKA, or fork folder.".to_owned()
    };
    let step2_sub = if s2 {
        st.game_dir()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|| "Game files linked".to_owned())
    } else {
        "Pick the folder with game_scarlett_master.exe.".to_owned()
    };
    let step3_sub = if s3 {
        st.preflight
            .installed_version
            .as_deref()
            .map_or_else(|| "AmericasM ready".to_owned(), |v| format!("v{v} ready"))
    } else {
        "Check the multiplayer files and start playing.".to_owned()
    };

    let steps: [(bool, &str, &str, bool, Id, &str, Icon); 3] = [
        (
            s1,
            "Choose launcher",
            &step1_sub,
            s1,
            Id::ChangeFolder,
            if s1 { "Change" } else { "Choose folder" },
            Icon::Folder,
        ),
        (
            s2,
            "Choose game files",
            &step2_sub,
            s2,
            Id::ChangeGameFiles,
            if s2 { "Change" } else { "Choose folder" },
            Icon::Folder,
        ),
        (
            s3,
            "Install AmericasM",
            &step3_sub,
            false,
            Id::Repair,
            if s3 { "Verify & repair" } else { "Install now" },
            Icon::Shield,
        ),
    ];

    let grid_y = hy + header_h + 12.0;
    let col_w = if three_col {
        (inner_w - gap * 2.0) / 3.0
    } else {
        inner_w
    };

    for (idx, (done, heading, sub, mono_sub, id, btn_label, ic)) in steps.into_iter().enumerate() {
        let sr = if three_col {
            R::new(hx + (col_w + gap) * idx as f32, grid_y, col_w, step_h)
        } else {
            R::new(hx, grid_y + (step_h + gap) * idx as f32, col_w, step_h)
        };
        let is_next = next_step == Some(idx);
        g.round(sr, 12.0, BG_INSET);
        let stroke = if done {
            OK.a(0.32)
        } else if is_next {
            GREEN.a(0.42)
        } else {
            C::rgb(255, 255, 255).a(0.06)
        };
        g.round_stroke(sr, 12.0, stroke, 1.0);

        let sx = sr.x + 16.0;
        let sy = sr.y + 14.0;
        let badge_r = 12.0;
        let badge_cx = sx + badge_r;
        let badge_cy = sy + badge_r;
        if done {
            g.circle(badge_cx, badge_cy, badge_r, OK.a(0.18));
            icon(g, Icon::Check, sx + 5.0, sy + 5.0, 14.0, OK);
        } else {
            let (bg, fg) = if is_next {
                (GREEN_DEEP.a(0.45), GREEN_HI)
            } else {
                (C::rgb(255, 255, 255).a(0.08), TEXT_2)
            };
            g.circle(badge_cx, badge_cy, badge_r, bg);
            let num = (idx + 1).to_string();
            g.text(
                &num,
                R::new(sx, sy + 2.0, badge_r * 2.0, 20.0),
                T::new(12.5, Weight::Semi).center(),
                fg,
            );
        }

        g.text(
            heading,
            R::new(sx + 34.0, sy + 1.0, sr.w - 50.0, 22.0),
            left(ts::BODY_M),
            TEXT,
        );

        let sub_r = R::new(
            sx,
            sy + 32.0,
            sr.w - 32.0,
            if three_col { 42.0 } else { 32.0 },
        );
        let sub_t = if mono_sub {
            left(T::new(12.5, Weight::Regular).mono())
        } else {
            T::new(13.0, Weight::Regular).wrap(1.45)
        };
        g.text(sub, sub_r, sub_t, if done { TEXT_2 } else { TEXT_3 });

        let bh = 34.0;
        let bw = ui::button_width(g, btn_label, true)
            .clamp(112.0, sr.w - 32.0);
        let kind = if is_next {
            BtnKind::Primary
        } else {
            BtnKind::Secondary
        };
        button(
            st,
            g,
            id,
            R::new(sx, sr.bottom() - bh - 14.0, bw, bh),
            btn_label,
            Some(ic),
            kind,
        );
    }

    card_h + 18.0
}

fn hero(st: &mut State, g: &mut Gfx, r: R) {
    let intro = st.anim.start_to(&Id::Play, 9, 0.0, 1.0, 1.6);
    let e = ease_out(intro);
    g.push_clip(r);
    g.fill(r, BG_RAIL);
    if let Some(img) = st.hero {
        let zoom = 1.05 - 0.05 * e;
        g.image_cover(img, r, 0.58, 0.56, zoom, 1.0);
    }
    // Flat scrim: dark left editorial zone with a darker top and bottom band into #1B222C.
    g.fill(r, BG_RAIL.a(0.28));
    let top_h = 130.0f32.min(r.h * 0.36);
    g.fill(R::new(r.x, r.y, r.w, top_h), BG_RAIL.a(0.34));
    let left_w = r.w * 0.72;
    g.fill(R::new(r.x, r.y, left_w, r.h), BG_RAIL.a(0.46));
    let bot_h = r.h * 0.44;
    g.fill(
        R::new(r.x, r.bottom() - bot_h, r.w, bot_h + 1.0),
        BG_CANVAS.a(0.55),
    );
    g.dither(r, 1.0);
    // Subtle logo-green bottom edge accent bar across the hero seam.
    g.fill(
        R::new(r.x, r.bottom() - 2.0, r.w, 2.0),
        GREEN.a(0.85),
    );
    g.pop_clip();

    let (col_x, col_w) = content_column(st, HOME_MAX_W);
    let installed = st.installed();
    let last_srv = st.last_played().cloned();
    let show_resume_card = col_w >= 820.0 && last_srv.is_some();
    let resume_w = 344.0;
    let left_max_w = if show_resume_card {
        (col_w - resume_w - 28.0).max(360.0)
    } else {
        col_w
    };

    // Left editorial hero lockup.
    let old = g.alpha;
    g.alpha *= e;
    let lift = (1.0 - e) * 10.0;
    let base_y = r.y + HEADER_H + ((r.h - HEADER_H - 224.0).max(16.0)) * 0.45 + lift;

    // Status pills above wordmark.
    let ver_tag = if installed {
        format!("AMERICASM v{VERSION}")
    } else {
        "FIRST-TIME SETUP".to_owned()
    };
    let cw1 = ui::chip(g, &ver_tag, col_x, base_y, SILVER, GREEN_DEEP.a(0.58));
    let (ready_label, ready_c) = if !installed {
        ("Not installed", WARN)
    } else if st.show_onboarding_card() && st.onboarding_steps() != (true, true, true) {
        ("Setup required", WARN)
    } else if st.preflight.is_checking {
        ("Checking…", ui::BLUE)
    } else if st.preflight.all_ready() {
        ("Ready to play", OK)
    } else {
        ("Needs attention", WARN)
    };
    ui::chip(
        g,
        ready_label,
        col_x + cw1 + 8.0,
        base_y,
        ready_c,
        ready_c.a(0.16),
    );

    // Folded-ribbon A + greeting headline.
    let mark_sz = if col_w < 680.0 { 42.0 } else { 52.0 };
    let title_y = base_y + 34.0;
    ui::logo_mark(g, col_x, title_y + 2.0, mark_sz, 1.0);
    let word_sz = if col_w < 680.0 { 36.0 } else { 44.0 };
    let word_t = T::new(word_sz, Weight::Semi).track(-0.9);
    let title_r = R::new(
        col_x + mark_sz + 14.0,
        title_y - 4.0,
        (left_max_w - mark_sz - 14.0).max(120.0),
        mark_sz + 6.0,
    );
    let greeting = greeting();
    g.text(
        greeting,
        title_r.offset(0.0, 2.0),
        left(word_t),
        C::rgb(0, 0, 0).a(0.45),
    );
    g.text(greeting, title_r, left(word_t), WHITE);

    let desc_y = title_y + mark_sz + 24.0;
    g.text(
        "Community servers, proximity voice, and multiplayer data kept apart from your story saves.",
        R::new(col_x, desc_y, left_max_w.min(540.0), 40.0),
        T::new(14.5, Weight::Regular).wrap(1.45),
        TEXT_2,
    );

    // Action buttons row.
    let btn_y = desc_y + 52.0;
    let bh = 46.0;
    let play_label = if installed {
        "Play now"
    } else {
        "Install AmericasM"
    };
    let pw = ui::button_width(g, play_label, true).max(152.0);
    button(
        st,
        g,
        Id::Play,
        R::new(col_x, btn_y, pw, bh),
        play_label,
        Some(Icon::Play),
        BtnKind::Primary,
    );
    let mut ax = col_x + pw + 10.0;
    if !show_resume_card && installed && let Some(ref last) = last_srv {
        let lbl = format!("Continue: {}", last.display_name());
        let lw = ui::button_width(g, &lbl, false).clamp(140.0, (left_max_w - pw - 14.0).max(140.0));
        if ax + lw <= col_x + left_max_w {
            button(
                st,
                g,
                Id::Resume,
                R::new(ax, btn_y, lw, bh),
                &lbl,
                None,
                BtnKind::Secondary,
            );
            ax += lw + 10.0;
        }
    } else {
        let bw = ui::button_width(g, "Browse servers", true).max(156.0);
        if ax + bw <= col_x + left_max_w {
            button(
                st,
                g,
                Id::Nav(Page::Servers),
                R::new(ax, btn_y, bw, bh),
                "Browse servers",
                Some(Icon::Globe),
                BtnKind::Secondary,
            );
            ax += bw + 10.0;
        }
    }
    let dw = ui::button_width(g, "Direct Connect", true);
    if ax + dw <= col_x + left_max_w {
        button(
            st,
            g,
            Id::Nav(Page::Direct),
            R::new(ax, btn_y, dw, bh),
            "Direct Connect",
            Some(Icon::Link),
            BtnKind::Secondary,
        );
    }

    // Right Quick-Resume "Continue Playing" card.
    if show_resume_card && let Some(last) = last_srv {
        let card_h = 204.0;
        let cr = R::new(
            col_x + col_w - resume_w,
            r.bottom() - card_h - 32.0 + lift,
            resume_w,
            card_h,
        );
        g.shadow(cr, 14.0, 0.65, 14.0);
        g.round(cr, 14.0, BG_TOPBAR.a(0.90));
        g.round_stroke(cr, 14.0, BORDER, 1.0);
        // Subtle 2px logo-green top bar inside the Continue Playing card.
        g.round(R::new(cr.x + 14.0, cr.y + 1.0, cr.w - 28.0, 2.0), 1.0, GREEN);

        let pad = 18.0;
        icon(g, Icon::Clock, cr.x + pad, cr.y + 16.0, 14.0, GREEN_HI);
        g.text(
            "CONTINUE PLAYING",
            R::new(cr.x + pad + 20.0, cr.y + 14.0, 160.0, 18.0),
            left(T::new(11.0, Weight::Semi).track(1.2)),
            GREEN_HI,
        );
        let (pt, pc) = ping_text(&last);
        let (pw_txt, _) = g.measure(&pt, ts::SMALL_M, 100.0);
        ui::paint_ping_dot(
            g,
            cr.right() - pad - pw_txt - 10.0,
            cr.y + 23.0,
            last.ping_ms,
            last.online,
        );
        g.text(
            &pt,
            R::new(cr.right() - pad - pw_txt - 2.0, cr.y + 14.0, pw_txt + 4.0, 18.0),
            ts::SMALL_M.right(),
            pc,
        );

        let ic = R::new(cr.x + pad, cr.y + 44.0, 44.0, 44.0);
        server_icon(st, g, &last, ic, 11.0);
        let tx = ic.right() + 12.0;
        let tw = cr.right() - pad - tx;
        g.text(
            last.display_name(),
            R::new(tx, ic.y + 1.0, tw, 22.0),
            left(T::new(15.5, Weight::Semi)),
            WHITE,
        );
        let sub = if last.gamemode.is_empty() {
            last.endpoint.clone()
        } else {
            format!("{} · {}", title_case(&last.gamemode), last.endpoint)
        };
        g.text(
            &sub,
            R::new(tx, ic.y + 24.0, tw, 18.0),
            left(T::new(12.0, Weight::Regular)),
            TEXT_2,
        );

        // Players + visual capacity bar.
        let py = ic.bottom() + 14.0;
        g.text(
            "Players online",
            R::new(cr.x + pad, py, 130.0, 18.0),
            left(T::new(12.0, Weight::Regular)),
            TEXT_3,
        );
        g.text(
            &players_text(&last),
            R::new(cr.right() - pad - 90.0, py, 90.0, 18.0),
            ts::SMALL_M.right(),
            TEXT,
        );
        if let Some((p, m)) = last.players {
            ui::paint_capacity_bar(g, R::new(cr.x + pad, py + 22.0, cr.w - pad * 2.0, 5.0), p, m);
        } else {
            g.round(R::new(cr.x + pad, py + 22.0, cr.w - pad * 2.0, 5.0), 2.5, BG_INSET);
        }

        button(
            st,
            g,
            Id::Resume,
            R::new(cr.x + pad, cr.bottom() - 56.0, cr.w - pad * 2.0, 40.0),
            "Continue Playing",
            Some(Icon::Play),
            BtnKind::Primary,
        );
    }
    g.alpha = old;
}

fn featured_servers(st: &mut State, g: &mut Gfx, x: f32, y: f32, w: f32) -> f32 {
    let popular = st.popular_servers(3);
    if popular.is_empty() {
        return 0.0;
    }

    g.text(
        "POPULAR SERVERS",
        R::new(x, y + 4.0, 220.0, 20.0),
        left(ts::EYEBROW),
        TEXT_2,
    );
    let view_w = ui::button_width(g, "View all servers", false);
    button(
        st,
        g,
        Id::Nav(Page::Servers),
        R::new(x + w - view_w, y - 4.0, view_w, 32.0),
        "View all servers",
        None,
        BtnKind::Ghost,
    );

    let grid_y = y + 36.0;
    let gap = 16.0;
    let cols = if w >= 880.0 {
        popular.len().min(3)
    } else if w >= 560.0 {
        popular.len().min(2)
    } else {
        1
    };
    let card_w = (w - gap * (cols as f32 - 1.0)) / cols as f32;
    let card_h = 192.0;
    let shown = popular.iter().take(if cols == 1 { 2 } else { cols });
    let mut rows_drawn = 0usize;

    for (i, e) in shown.enumerate() {
        let col = i % cols;
        let row = i / cols;
        rows_drawn = rows_drawn.max(row + 1);
        let id = Id::HomeServer(i);
        let base_r = R::new(
            x + col as f32 * (card_w + gap),
            grid_y + row as f32 * (card_h + gap),
            card_w,
            card_h,
        );
        hit(st, id.clone(), base_r);
        let hv = hover(st, &id);
        let cr = base_r.offset(0.0, -3.0 * hv);

        g.shadow(cr, 14.0, 0.48 + 0.16 * hv, 10.0 + 4.0 * hv);
        g.round(cr, 14.0, BG_SURFACE.mix(BG_SURFACE_HI, hv * 0.45));

        // Mini banner header clipped to top of card.
        let banner_h = 72.0;
        let br = R::new(cr.x, cr.y, cr.w, banner_h);
        let sc = st.showcase_for(&e.endpoint);
        let m = monogram_for_server(&e.name, &e.endpoint);
        let tint = C::from_colorref(m.fg_color);
        if g.push_round_clip(cr, 14.0) {
            let banner = sc.banner_url.as_deref().and_then(|u| st.media_image(u));
            if let Some(img) = banner.or(st.hero) {
                g.image_cover(img, br, 0.5, 0.45, 1.0 + 0.04 * hv, 1.0);
                if banner.is_none() {
                    g.fill(br, BG_RAIL.a(0.55));
                    g.fill(br, tint.a(0.16));
                }
            } else {
                g.fill(br, BG_SIDEBAR);
            }
            g.fill(br, BG_SURFACE.a(0.28));
            g.pop_layer();
        }
        g.round_stroke(cr, 14.0, BORDER.mix(GREEN_HI.a(0.7), hv), 1.0);
        g.fill(
            R::new(cr.x + 14.0, cr.y + 1.0, (cr.w - 28.0).max(0.0), 1.0),
            TOP_HIGHLIGHT,
        );

        // Top-right status pill on mini banner.
        let badge = if is_whitelisted(e) {
            Some(("Whitelist", ui::BLUE))
        } else if e.lan {
            Some(("LAN", SILVER))
        } else {
            None
        };
        if let Some((lbl, col)) = badge {
            let (bw, _) = g.measure(lbl, T::new(11.0, Weight::Semi), 120.0);
            let pw = bw + 16.0;
            let pr = R::new(cr.right() - pw - 12.0, cr.y + 10.0, pw, 22.0);
            g.round(pr, 11.0, BG_TOPBAR.a(0.82));
            g.round_stroke(pr, 11.0, col.a(0.45), 1.0);
            g.text(lbl, pr, T::new(11.0, Weight::Semi).center(), col);
        }

        // Overlapping icon + name.
        let ic = R::new(cr.x + 16.0, br.bottom() - 24.0, 42.0, 42.0);
        g.round(ic.inset(-2.5, -2.5), 12.0, BG_SURFACE);
        server_icon(st, g, e, ic, 10.0);

        let name_y = br.bottom() + 26.0;
        g.text(
            e.display_name(),
            R::new(cr.x + 16.0, name_y, cr.w - 32.0, 22.0),
            left(ts::LABEL),
            WHITE,
        );
        let sub = server_subtitle(st, e);
        g.text(
            &sub,
            R::new(cr.x + 16.0, name_y + 23.0, cr.w - 32.0, 18.0),
            left(T::new(12.5, Weight::Regular)),
            TEXT_2,
        );

        // Bottom players + capacity bar + ping dot.
        let foot_y = cr.bottom() - 34.0;
        let (pt, pc) = ping_text(e);
        let (pw_txt, _) = g.measure(&pt, ts::SMALL_M, 80.0);
        ui::paint_ping_dot(
            g,
            cr.right() - 16.0 - pw_txt - 9.0,
            foot_y + 9.0,
            e.ping_ms,
            e.online,
        );
        g.text(
            &pt,
            R::new(cr.right() - 16.0 - pw_txt - 2.0, foot_y, pw_txt + 4.0, 18.0),
            ts::SMALL_M.right(),
            pc,
        );
        g.text(
            &format!("{} players", players_text(e)),
            R::new(cr.x + 16.0, foot_y, cr.w - 40.0 - pw_txt - 16.0, 18.0),
            left(ts::SMALL_M),
            TEXT,
        );
        if let Some((p, m)) = e.players {
            ui::paint_capacity_bar(
                g,
                R::new(cr.x + 16.0, cr.bottom() - 12.0, cr.w - 32.0, 4.5),
                p,
                m,
            );
        }
        if focused(st, &id) {
            g.round_stroke(cr, 14.0, ui::BLUE, 2.0);
        }
    }

    36.0 + rows_drawn as f32 * (card_h + gap) + 12.0
}

fn news(st: &mut State, g: &mut Gfx, r: R, tabs: bool) -> f32 {
    let pad = 28.0;
    let items: Vec<_> = st.news.items.iter().take(4).cloned().collect();
    let x = r.x + pad;
    let w = r.w - pad * 2.0;
    // Measure first so the card can be drawn under the text.
    let tab = st.news_tab.min(items.len().saturating_sub(1));
    let item = items.get(tab).cloned();
    let title_t = ts::H2.wrap(1.25);
    let title_w = |g: &mut Gfx, it: &americasm_installer::hub::news::NewsItem| {
        w - g.measure(&it.date, ts::SMALL, 200.0).0 - 16.0
    };
    let mut body_h = 0.0;
    if let Some(it) = &item {
        let tw = title_w(g, it);
        body_h += g.measure(&it.title, title_t, tw).1.max(34.0) + 12.0;
        if !it.summary.is_empty() {
            body_h += g.measure(&it.summary, ts::BODY.wrap(1.55), w).1 + 14.0;
        }
        for s in &it.sections {
            body_h += 30.0;
            for b in &s.bullets {
                body_h += g.measure(b, ts::BODY.wrap(1.55), w - 20.0).1 + 8.0;
            }
            body_h += 6.0;
        }
    } else {
        body_h = 40.0;
    }
    let card_h = 70.0 + body_h + pad;
    card(g, R::new(r.x, r.y, r.w, card_h));

    let mut y = r.y + 22.0;
    if !tabs {
        if let Some(it) = &item {
            let mut cx = x;
            if !it.version.is_empty() {
                cx += ui::chip(g, &it.version, cx, y + 3.0, SILVER, GREEN_DEEP.a(0.55)) + 8.0;
            }
            if !it.tag.is_empty() && it.tag != it.version {
                ui::chip(g, &title_case(&it.tag), cx, y + 3.0, STAR, STAR.a(0.16));
            }
        }
    } else {
        g.text("Patch notes", R::new(x, y, 200.0, 28.0), left(ts::H3), TEXT);
    }
    // Version tabs.
    let mut tx = r.right() - pad;
    let tab_h = 32.0;
    let labels: Vec<String> = items
        .iter()
        .map(|i| {
            if !i.version.is_empty() {
                i.version.clone()
            } else {
                i.tag.clone()
            }
        })
        .collect();
    let mut rects = Vec::new();
    for (i, label) in labels.iter().enumerate().rev().filter(|_| tabs) {
        let (tw, _) = g.measure(label, ts::SMALL_M, 200.0);
        let bw = tw + 26.0;
        tx -= bw;
        rects.push((i, R::new(tx, y - 2.0, bw, tab_h)));
        tx -= 4.0;
    }
    if !rects.is_empty() {
        let first = rects.last().map(|r| r.1.x).unwrap_or(tx);
        g.round(
            R::new(
                first - 4.0,
                y - 6.0,
                r.right() - pad - first + 8.0,
                tab_h + 8.0,
            ),
            11.0,
            BG_INSET,
        );
        let sel = rects
            .iter()
            .find(|(i, _)| *i == tab)
            .map(|(_, r)| *r)
            .unwrap_or(rects[0].1);
        let ax = st.anim.to(&Id::NewsTab(0), 9, sel.x, 16.0);
        let aw = st.anim.to(&Id::NewsTab(0), 8, sel.w, 16.0);
        g.round(R::new(ax, sel.y, aw, sel.h), 8.0, BG_SURFACE_HI);
        for (i, rr) in rects {
            let id = Id::NewsTab(i);
            hit(st, id.clone(), rr);
            let hv = hover(st, &id);
            let c = if i == tab {
                TEXT
            } else {
                TEXT_3.mix(TEXT_2, hv)
            };
            g.text(&labels[i], rr, ts::SMALL_M.center(), c);
            if focused(st, &id) {
                g.round_stroke(rr, 8.0, ui::BLUE, 2.0);
            }
        }
    }
    y += 48.0;
    g.fill(
        R::new(r.x, y - 8.0, r.w, 1.0),
        C::rgb(255, 255, 255).a(0.05),
    );
    y += 6.0;

    let Some(it) = item else {
        g.text(
            "No news right now.",
            R::new(x, y, w, 30.0),
            left(ts::BODY),
            TEXT_2,
        );
        return card_h;
    };
    let fade = st.anim.start_to(&Id::NewsTab(tab + 100), 3, 0.0, 1.0, 10.0);
    let old = g.alpha;
    g.alpha *= fade;
    let (dw, _) = g.measure(&it.date, ts::SMALL, 200.0);
    let tw = title_w(g, &it);
    let th = g.measure(&it.title, title_t, tw).1.max(34.0);
    g.text(&it.title, R::new(x, y, tw, th + 4.0), title_t, TEXT);
    g.text(
        &it.date,
        R::new(x + w - dw, y, dw, 34.0),
        left(ts::SMALL),
        TEXT_3,
    );
    y += th + 12.0;
    if !it.summary.is_empty() {
        y += wrapped(g, &it.summary, x, y, w, ts::BODY, TEXT_2) + 14.0;
    }
    for s in &it.sections {
        g.text(
            &s.heading.to_uppercase(),
            R::new(x, y + 6.0, w, 18.0),
            left(ts::EYEBROW),
            TEXT_3,
        );
        y += 30.0;
        for b in &s.bullets {
            g.circle(x + 4.0, y + 11.5, 3.0, GREEN_HI);
            y += wrapped(g, b, x + 20.0, y, w - 20.0, ts::BODY, TEXT) + 8.0;
        }
        y += 6.0;
    }
    g.alpha = old;
    card_h
}

/// Wide Home: a list of recent updates on the left, the selected one in full
/// on the right.
fn news_split(st: &mut State, g: &mut Gfx, r: R) -> f32 {
    let items: Vec<_> = st.news.items.iter().take(4).cloned().collect();
    g.text(
        "PATCH NOTES & NEWS",
        R::new(r.x, r.y, 300.0, 24.0),
        left(ts::EYEBROW),
        TEXT_2,
    );
    let top = r.y + 40.0;
    if items.is_empty() {
        return 40.0 + news(st, g, R::new(r.x, top, r.w, 0.0), false);
    }
    let list_w = (r.w * 0.3).clamp(340.0, 440.0);
    let sel = st.news_tab.min(items.len() - 1);
    let mut y = top;
    for (i, it) in items.iter().enumerate() {
        // Each card grows to show its whole title and summary.
        let pw = list_w - 40.0;
        let title_t = ts::LABEL.wrap(1.3);
        let title_h = g.measure(&it.title, title_t, pw).1.max(22.0);
        let summary_h = if it.summary.is_empty() {
            0.0
        } else {
            g.measure(&it.summary, ts::SMALL.wrap(1.55), pw).1 + 6.0
        };
        let card_h = 46.0 + title_h + summary_h + 18.0;
        let cr = R::new(r.x, y, list_w, card_h);
        let id = Id::NewsTab(i);
        hit(st, id.clone(), cr);
        let hv = hover(st, &id);
        let active = i == sel;
        let a = st.anim.to(&id, 4, if active { 1.0 } else { 0.0 }, 12.0);
        g.round(
            cr,
            14.0,
            BG_SURFACE.mix(BG_SURFACE_HI, (a + hv * 0.5).min(1.0)),
        );
        g.round_stroke(
            cr,
            14.0,
            BORDER.mix(GREEN_HI.a(0.65), a),
            1.0,
        );
        if a > 0.01 {
            g.round(
                R::new(cr.x + 1.0, cr.y + 16.0, 3.0, cr.h - 32.0),
                1.5,
                GREEN_HI.a(a),
            );
        }
        if focused(st, &id) {
            g.round_stroke(cr, 14.0, ui::BLUE, 2.0);
        }
        let px = cr.x + 20.0;
        let label = if it.version.is_empty() {
            title_case(&it.tag)
        } else {
            it.version.clone()
        };
        ui::chip(g, &label, px, cr.y + 16.0, SILVER, GREEN_DEEP.a(0.55));
        g.text(
            &it.date,
            R::new(px, cr.y + 16.0, pw, 22.0),
            ts::SMALL.right(),
            TEXT_3,
        );
        g.text(
            &it.title,
            R::new(px, cr.y + 46.0, pw, title_h + 4.0),
            title_t,
            TEXT,
        );
        if !it.summary.is_empty() {
            wrapped(g, &it.summary, px, cr.y + 52.0 + title_h, pw, ts::SMALL, TEXT_2);
        }
        y += card_h + 12.0;
    }
    let list_h = y - 12.0 - top;
    let dh = news(
        st,
        g,
        R::new(r.x + list_w + 20.0, top, r.w - list_w - 20.0, 0.0),
        false,
    );
    40.0 + list_h.max(dh)
}

fn servers(st: &mut State, g: &mut Gfx, y0: f32) -> f32 {
    let (x, w) = content_column_in(st.view.x, st.view.w.max(320.0), MAX_W);
    let mut y = y0 + 28.0;

    let rows = st.filtered();
    st.lang_tip = None;
    st.lang_chips.clear();
    let (online_servers, online_players) = st.online_counts();
    let sub = if st.refreshing && !st.refreshed_once && st.entries.is_empty() {
        "Looking for servers…".to_owned()
    } else if rows.len() != st.entries.len() {
        format!(
            "{} of {} servers · {} players online",
            rows.len(),
            st.entries.len(),
            online_players
        )
    } else {
        format!("{online_servers} online · {online_players} players")
    };

    // Header: title + live summary on left, Refresh + instant Search on right.
    let compact_hdr = w < 680.0;
    g.text("Servers", R::new(x, y, 200.0, 38.0), left(ts::H1), WHITE);
    let (tw, _) = g.measure("Servers", ts::H1, 400.0);
    let sw = if compact_hdr {
        (w - 52.0).max(180.0)
    } else {
        (w * 0.34).clamp(210.0, 320.0)
    };
    let sub_max_w = if compact_hdr {
        (w - tw - 16.0).max(120.0)
    } else {
        (w - tw - sw - 84.0).max(100.0)
    };
    g.text(
        &sub,
        R::new(x + tw + 14.0, y + 6.0, sub_max_w, 32.0),
        left(ts::SMALL_M),
        TEXT_3,
    );

    let (refresh_r, search_r) = if compact_hdr {
        y += 48.0;
        (
            R::new(x + w - 42.0, y, 42.0, 42.0),
            R::new(x, y, w - 52.0, 42.0),
        )
    } else {
        let sr = R::new(x + w - sw, y - 1.0, sw, 42.0);
        (R::new(sr.x - 52.0, y - 1.0, 42.0, 42.0), sr)
    };

    hit(st, Id::Refresh, refresh_r);
    let hv = hover(st, &Id::Refresh);
    g.round(refresh_r, 10.0, BG_SURFACE.mix(BG_SURFACE_HI, hv));
    g.round_stroke(refresh_r, 10.0, BORDER.mix(GREEN_HI.a(0.6), hv), 1.0);
    if st.refreshing {
        spinner(st, g, refresh_r.cx(), refresh_r.cy(), 8.0, GREEN_HI);
    } else {
        icon(
            g,
            Icon::Refresh,
            refresh_r.cx() - 9.5,
            refresh_r.cy() - 9.5,
            19.0,
            TEXT_2.mix(WHITE, hv),
        );
    }
    if focused(st, &Id::Refresh) {
        g.round_stroke(refresh_r.inset(-3.0, -3.0), 13.0, ui::BLUE, 2.0);
    }
    search_box(st, g, search_r);
    y += if compact_hdr { 56.0 } else { 58.0 };

    // Toolbar row 1: category filter pills (All, Roleplay, Freeroam, Drift, Favorites, LAN).
    let tight_pills = w < 820.0;
    let pill_pad = if tight_pills { 20.0 } else { 26.0 };
    let fh = 34.0;
    let mut fx = x + 4.0;
    let mut filter_rects = Vec::with_capacity(FILTERS.len());
    for (i, (label, kind)) in FILTERS.iter().enumerate() {
        let count = st.filter_count(*kind);
        let text = if tight_pills && count == 0 && i > 0 {
            (*label).to_owned()
        } else {
            format!("{label}  {count}")
        };
        let (pw, _) = g.measure(&text, ts::SMALL_M, 240.0);
        let bw = pw + pill_pad;
        let rr = R::new(fx, y, bw, fh);
        filter_rects.push((i, rr, text));
        fx += bw + 3.0;
    }
    let track_w = (fx - x + 1.0).min(w);
    let track_r = R::new(x, y - 4.0, track_w, fh + 8.0);
    g.round(track_r, 11.0, BG_INSET);
    g.round_stroke(track_r, 11.0, BORDER, 1.0);
    if g.push_round_clip(track_r, 11.0) {
        let sel_idx = st.filter.min(filter_rects.len().saturating_sub(1));
        let sel = filter_rects[sel_idx].1;
        let ax = st.anim.to(&Id::Filter(0), 9, sel.x, 18.0);
        let aw = st.anim.to(&Id::Filter(0), 8, sel.w, 18.0);
        let active_pill = R::new(ax, sel.y, aw, sel.h);
        g.round(active_pill, 8.0, GREEN);
        g.round_stroke(active_pill, 8.0, GREEN_HI.a(0.45), 1.0);
        for (i, rr, text) in &filter_rects {
            let id = Id::Filter(*i as u8);
            hit(st, id.clone(), *rr);
            let hv = hover(st, &id);
            let active = *i == sel_idx;
            let c = if active {
                WHITE
            } else {
                TEXT_3.mix(TEXT, hv)
            };
            g.text(text, *rr, ts::SMALL_M.center(), c);
            if focused(st, &id) {
                g.round_stroke(*rr, 8.0, ui::BLUE, 2.0);
            }
        }
        g.pop_layer();
    }

    // Toolbar row 2 (or inline right on wide viewports): Hide Empty / Hide Full + Sort pills.
    let hide_empty_w = g.measure("Hide Empty", ts::SMALL_M, 140.0).0 + 44.0;
    let hide_full_w = g.measure("Hide Full", ts::SMALL_M, 140.0).0 + 44.0;
    let toggles_w = hide_empty_w + 8.0 + hide_full_w;
    let mut sort_widths = Vec::with_capacity(SORTS.len());
    let mut sort_total_w = 8.0f32;
    for (label, _) in SORTS {
        let (sw_lbl, _) = g.measure(label, ts::SMALL_M, 120.0);
        let bw = sw_lbl + 36.0;
        sort_widths.push(bw);
        sort_total_w += bw + 2.0;
    }
    let controls_w = toggles_w + 14.0 + sort_total_w;
    let inline_controls = track_w + 16.0 + controls_w <= w;
    let cy = if inline_controls {
        y
    } else {
        y += fh + 14.0;
        y
    };
    let toggle_x = if inline_controls {
        x + w - controls_w
    } else {
        x
    };
    let he_r = R::new(toggle_x, cy, hide_empty_w, fh);
    hit(st, Id::ToggleHideEmpty, he_r);
    ui::paint_toggle_pill(
        g,
        he_r,
        "Hide Empty",
        st.hide_empty,
        hover(st, &Id::ToggleHideEmpty),
        focused(st, &Id::ToggleHideEmpty),
    );
    let hf_r = R::new(he_r.right() + 8.0, cy, hide_full_w, fh);
    hit(st, Id::ToggleHideFull, hf_r);
    ui::paint_toggle_pill(
        g,
        hf_r,
        "Hide Full",
        st.hide_full,
        hover(st, &Id::ToggleHideFull),
        focused(st, &Id::ToggleHideFull),
    );

    // Sort pill group on the right edge (wraps neatly if super narrow).
    let sort_wrap = !inline_controls && toggles_w + 12.0 + sort_total_w > w;
    let (mut sx, sy) = if sort_wrap {
        y += fh + 10.0;
        (x, y)
    } else {
        (x + w - sort_total_w, cy)
    };
    let sort_track = R::new(sx, sy - 2.0, sort_total_w, fh + 4.0);
    g.round(sort_track, 10.0, BG_INSET);
    g.round_stroke(sort_track, 10.0, BORDER, 1.0);
    sx += 4.0;
    for (i, ((label, kind), bw)) in SORTS.iter().zip(sort_widths.iter()).enumerate() {
        let id = Id::Sort(i as u8);
        let sr = R::new(sx, sy, *bw, fh);
        hit(st, id.clone(), sr);
        let hv = hover(st, &id);
        let active = st.sort == *kind;
        if active {
            g.round(sr, 7.5, BG_SURFACE_HI);
            g.round_stroke(sr, 7.5, GREEN_HI.a(0.45), 1.0);
        } else if hv > 0.01 {
            g.round(sr, 7.5, BG_SURFACE.a(hv * 0.7));
        }
        let c = if active { WHITE } else { TEXT_3.mix(TEXT, hv) };
        if active {
            let (lw, _) = g.measure(label, ts::SMALL_M, 100.0);
            let total = lw + 16.0;
            let start = sr.cx() - total / 2.0;
            g.text(label, R::new(start, sr.y, lw + 2.0, sr.h), left(ts::SMALL_M), c);
            let dir_ic = if st.sort_asc {
                Icon::SortUp
            } else {
                Icon::SortDown
            };
            icon(g, dir_ic, start + lw + 3.0, sr.cy() - 6.5, 13.0, GREEN_HI);
        } else {
            g.text(label, sr, ts::SMALL_M.center(), c);
        }
        if focused(st, &id) {
            g.round_stroke(sr, 7.5, ui::BLUE, 2.0);
        }
        sx += *bw + 2.0;
    }
    y += fh + 18.0;
    y = language_pills(st, g, x, y, w);

    if let Some(issue) = st.discovery_issue {
        let ir = R::new(x, y, w, 36.0);
        g.round(ir, 10.0, WARN.a(0.10));
        g.round_stroke(ir, 10.0, WARN.a(0.35), 1.0);
        icon(g, Icon::Alert, ir.x + 12.0, ir.cy() - 8.5, 17.0, WARN);
        g.text(
            issue,
            R::new(ir.x + 36.0, ir.y, ir.w - 48.0, ir.h),
            left(ts::SMALL),
            WARN,
        );
        y += 46.0;
    }

    if rows.is_empty() {
        if st.refreshing && !st.refreshed_once {
            for i in 0..5 {
                skeleton_row(st, g, R::new(x, y + i as f32 * 86.0, w, 78.0));
            }
            return y + 5.0 * 86.0 + 40.0 - y0;
        }
        return empty_servers(st, g, x, y, w) - y0;
    }

    // One bordered panel holds every row, like the website's server list.
    let row_h = server_row_height(w);
    let panel = server_list_panel(g, x, y, w, rows.len(), row_h);
    y += LIST_HEAD_H;
    let clipped = g.push_round_clip(panel, 12.0);
    for (i, e) in rows.iter().enumerate() {
        let rr = R::new(x, y, w, row_h);
        if rr.bottom() < st.view.y - 100.0 || rr.y > st.view.bottom() + 100.0 {
            y += row_h;
            continue;
        }
        server_row(st, g, i, e, rr);
        y += row_h;
    }
    if clipped {
        g.pop_layer();
    }
    g.round_stroke(panel, 12.0, BORDER, 1.0);
    if let Some((tip, chip)) = st.lang_tip.take() {
        let t = T::new(12.5, Weight::Medium);
        let tw = g.measure(&tip, t, 300.0).0 + 18.0;
        let tr = R::new(chip.x, chip.y - 30.0, tw, 26.0);
        g.shadow(tr, 7.0, 0.5, 8.0);
        g.round(tr, 7.0, BG_SURFACE_HI);
        g.round_stroke(tr, 7.0, BORDER, 1.0);
        g.text(&tip, tr, t.center(), TEXT);
    }
    y + 40.0 - y0
}

/// The language pills under the toolbar: every server, one pill per common language, other
/// languages, and servers that set none (international). Short labels on narrow windows.
fn language_pills(st: &mut State, g: &mut Gfx, x: f32, y: f32, w: f32) -> f32 {
    let fh = 30.0;
    let t = ts::SMALL_M;
    let pill_texts = |g: &mut Gfx, st: &State, short: bool| -> Vec<(String, f32)> {
        LANGUAGE_FILTERS
            .iter()
            .map(|(label, abbr, kind)| {
                let name = if short { *abbr } else { *label };
                let text = format!("{name}  {}", st.language_count(*kind));
                let pw = g.measure(&text, t, 240.0).0 + 22.0;
                (text, pw)
            })
            .collect()
    };
    let mut texts = pill_texts(g, st, false);
    if texts.iter().map(|(_, pw)| pw + 3.0).sum::<f32>() + 8.0 > w {
        texts = pill_texts(g, st, true);
    }
    let track_w = (texts.iter().map(|(_, pw)| pw + 3.0).sum::<f32>() + 5.0).min(w);
    let track = R::new(x, y - 3.0, track_w, fh + 6.0);
    g.round(track, 10.0, BG_INSET);
    g.round_stroke(track, 10.0, BORDER, 1.0);
    let sel = st.lang_filter.min(LANGUAGE_FILTERS.len() - 1);
    let mut px = x + 4.0;
    for (i, (text, pw)) in texts.iter().enumerate() {
        let rr = R::new(px, y, *pw, fh);
        px += pw + 3.0;
        if rr.right() > x + w {
            break;
        }
        let id = Id::LangFilter(i as u8);
        hit(st, id.clone(), rr);
        let hv = hover(st, &id);
        let active = i == sel;
        if active {
            g.round(rr, 7.5, BG_SURFACE_HI);
            g.round_stroke(rr, 7.5, GREEN_HI.a(0.45), 1.0);
        } else if hv > 0.01 {
            g.round(rr, 7.5, BG_SURFACE.a(hv * 0.7));
        }
        let c = if active { WHITE } else { TEXT_3.mix(TEXT, hv) };
        g.text(text, rr, t.center(), c);
        if focused(st, &id) {
            g.round_stroke(rr, 7.5, ui::BLUE, 2.0);
        }
    }
    y + fh + 18.0
}

fn search_box(st: &mut State, g: &mut Gfx, r: R) {
    hit_cursor(st, Id::Search, r, Cursor::Text);
    let hv = hover(st, &Id::Search);
    let is_focus = st.focus == Some(Id::Search);
    let fa = st
        .anim
        .to(&Id::Search, 2, if is_focus { 1.0 } else { 0.0 }, 14.0);
    let caret = st.caret_on;
    let mut tb = std::mem::take(&mut st.search);
    ui::paint_textbox(
        g,
        r,
        &mut tb,
        input_style(false),
        "Search servers",
        is_focus,
        hv,
        fa,
        caret,
        Some(Icon::Search),
    );
    st.search = tb;
}

fn skeleton_row(st: &mut State, g: &mut Gfx, r: R) {
    st.anim.busy = true;
    let t = (st.started.elapsed().as_secs_f32() * 0.9).fract();
    g.round(r, 14.0, BG_SURFACE.a(0.6));
    let shim_x = r.x - 300.0 + (r.w + 600.0) * t;
    if g.push_round_clip(r, 14.0) {
        g.fill(
            R::new(shim_x - 200.0, r.y, 400.0, r.h),
            C::rgb(255, 255, 255).a(0.04),
        );
        g.pop_layer();
    }
    g.round(
        R::new(r.x + 16.0, r.cy() - 23.0, 46.0, 46.0),
        12.0,
        BG_SURFACE_HI,
    );
    g.round(
        R::new(r.x + 78.0, r.y + 20.0, 220.0, 14.0),
        7.0,
        BG_SURFACE_HI,
    );
    g.round(
        R::new(r.x + 78.0, r.y + 44.0, 340.0, 11.0),
        5.5,
        BG_SURFACE_HI.a(0.7),
    );
}

fn empty_servers(st: &mut State, g: &mut Gfx, x: f32, y: f32, w: f32) -> f32 {
    let r = R::new(x, y, w, 240.0);
    g.round(r, 16.0, BG_SURFACE.a(0.5));
    g.round_stroke(r, 16.0, BORDER.a(0.6), 1.0);
    let (title, hint) = if !st.search.text.is_empty() {
        (
            "No servers match your search",
            "Try another name, tag, or clear the search box.",
        )
    } else if st.hide_empty || st.hide_full {
        (
            "No servers match your toggles",
            "Turn off Hide Empty or Hide Full to see more servers.",
        )
    } else {
        match FILTERS[st.filter.min(FILTERS.len() - 1)].1 {
            super::ServerFilterKind::Roleplay => (
                "No Roleplay servers found",
                "Try switching to All or refreshing the server list.",
            ),
            super::ServerFilterKind::Freeroam => (
                "No Freeroam servers found",
                "Try switching to All or refreshing the server list.",
            ),
            super::ServerFilterKind::Drift => (
                "No Drift servers found",
                "Try switching to All or refreshing the server list.",
            ),
            super::ServerFilterKind::Favorites => (
                "No favorites yet",
                "Press the star on any server to keep it here.",
            ),
            super::ServerFilterKind::Lan => (
                "No LAN servers found",
                "Start a server on your network, then refresh.",
            ),
            super::ServerFilterKind::All => (
                "No servers found",
                "Refresh in a moment, or join a server by its address.",
            ),
        }
    };
    icon(g, Icon::Globe, r.cx() - 18.0, r.y + 40.0, 36.0, TEXT_3);
    g.text(
        title,
        R::new(r.x, r.y + 92.0, r.w, 28.0),
        ts::H3.center(),
        TEXT,
    );
    g.text(
        hint,
        R::new(r.x, r.y + 122.0, r.w, 24.0),
        ts::BODY.center(),
        TEXT_2,
    );
    let bw = 170.0;
    button(
        st,
        g,
        Id::Nav(Page::Direct),
        R::new(r.cx() - bw / 2.0, r.y + 164.0, bw, 42.0),
        "Direct Connect",
        Some(Icon::Link),
        BtnKind::Secondary,
    );
    y + 280.0
}

/// Below this list width a row drops the rank, the tag chips and the Join button.
const ROW_COMPACT_W: f32 = 600.0;
/// From this list width a row shows its rank number in front of the icon.
const ROW_RANK_W: f32 = 880.0;
const ROW_PAD: f32 = 18.0;
const ROW_GAP: f32 = 16.0;
const LIST_HEAD_H: f32 = 38.0;
/// Steel blue used by the website for tag chips.
const STEEL: C = ui::hex(0x95C6F0);

fn server_row_height(list_w: f32) -> f32 {
    if list_w < ROW_COMPACT_W { 72.0 } else { 88.0 }
}

/// Column boxes for one server row, laid out like the website's server list:
/// rank, icon, name block, players, then Join and the favorite star.
#[derive(Clone, Copy, Debug, PartialEq)]
struct RowCols {
    rank: Option<R>,
    icon: R,
    text: R,
    players: R,
    join: Option<R>,
    star: R,
    tags: bool,
}

fn server_row_columns(rr: R, join_w: f32) -> RowCols {
    let compact = rr.w < ROW_COMPACT_W;
    let mut x = rr.x + ROW_PAD;
    let rank = (rr.w >= ROW_RANK_W).then(|| {
        let r = R::new(x, rr.y, 28.0, rr.h);
        x += 28.0 + ROW_GAP;
        r
    });
    let icon_s = if compact { 44.0 } else { 48.0 };
    let icon = R::new(x, rr.cy() - icon_s / 2.0, icon_s, icon_s);
    x = icon.right() + ROW_GAP;
    let star = R::new(rr.right() - ROW_PAD - 36.0, rr.cy() - 18.0, 36.0, 36.0);
    let join = (!compact).then(|| R::new(star.x - 6.0 - join_w, rr.cy() - 17.0, join_w, 34.0));
    let actions_x = join.map_or(star.x, |j| j.x);
    let players_w = if compact { 96.0 } else { 150.0 };
    let players = R::new(actions_x - ROW_GAP - players_w, rr.y, players_w, rr.h);
    let text = R::new(x, rr.y, (players.x - ROW_GAP - x).max(60.0), rr.h);
    RowCols {
        rank,
        icon,
        text,
        players,
        join,
        star,
        tags: !compact,
    }
}

/// The one-line description under a server name: the owner's description, else where it
/// was found (LAN) or its address.
fn server_row_description(st: &State, e: &HubServerEntry) -> (String, T, C) {
    let desc = st
        .showcase_for(&e.endpoint)
        .description
        .as_deref()
        .and_then(sanitize_server_description)
        .map(|d| d.lines().next().unwrap_or_default().to_owned());
    match desc {
        Some(d) => (d, left(T::new(13.5, Weight::Regular)), TEXT_2),
        None if e.lan => (
            "Found on your local network".to_owned(),
            left(T::new(13.5, Weight::Regular)),
            TEXT_3,
        ),
        None => (
            e.endpoint.clone(),
            left(T::new(12.5, Weight::Regular).mono()),
            TEXT_3,
        ),
    }
}

/// Draws the bordered list panel with its "Server / Players" header strip. Returns the top
/// of the first row.
fn server_list_panel(g: &mut Gfx, x: f32, y: f32, w: f32, rows: usize, row_h: f32) -> R {
    let panel = R::new(x, y, w, LIST_HEAD_H + rows as f32 * row_h);
    g.round(panel, 12.0, BG_SURFACE);
    if g.push_round_clip(panel, 12.0) {
        g.fill(R::new(x, y, w, LIST_HEAD_H), BG_INSET.a(0.45));
        g.pop_layer();
    }
    g.fill(R::new(x, y + LIST_HEAD_H - 1.0, w, 1.0), BORDER);
    let cols = server_row_columns(R::new(x, y + LIST_HEAD_H, w, row_h), 0.0);
    let head = T::new(12.5, Weight::Semi);
    g.text(
        "Server",
        R::new(cols.icon.x, y, 120.0, LIST_HEAD_H),
        left(head),
        TEXT_3,
    );
    g.text(
        "Players",
        R::new(cols.players.x, y, cols.players.w, LIST_HEAD_H),
        head.right(),
        TEXT_3,
    );
    panel
}

fn server_row(st: &mut State, g: &mut Gfx, i: usize, e: &HubServerEntry, rr: R) {
    let id = Id::Row(i);
    let appear = st
        .anim
        .start_to(&id, 3, -0.06 * i.min(12) as f32, 1.0, 8.0)
        .max(0.0);
    let old = g.alpha;
    hit(st, id.clone(), rr);
    let hv = hover(st, &id);
    let pr = press(st, &id);

    // Rows share one panel: a divider between rows, a fill on hover.
    if i > 0 {
        g.fill(R::new(rr.x, rr.y, rr.w, 1.0), BORDER);
    }
    if hv > 0.01 {
        g.fill(
            R::new(rr.x, rr.y + 1.0, rr.w, rr.h - 1.0),
            BG_SURFACE_HI.a(hv * 0.8),
        );
    }
    if pr > 0.01 {
        g.fill(rr, C::rgb(255, 255, 255).a(0.03 * pr));
    }
    if focused(st, &id) {
        g.round_stroke(rr.inset(3.0, 3.0), 8.0, ui::BLUE, 2.0);
    }
    g.alpha *= ease_out(appear);

    let join_w = ui::button_width(g, "Join", true);
    let cols = server_row_columns(rr, join_w);

    if let Some(rank) = cols.rank {
        g.text(
            &(i + 1).to_string(),
            rank,
            T::new(13.0, Weight::Semi).right(),
            TEXT_3,
        );
    }
    server_icon(st, g, e, cols.icon, 10.0);

    // Name block: name with verified/whitelist marks, description, tag chips.
    let tags = if cols.tags {
        server_tags(e, 5)
    } else {
        Vec::new()
    };
    let (desc, desc_t, desc_c) = server_row_description(st, e);
    let block_h = 22.0 + 20.0 + if tags.is_empty() { 0.0 } else { 27.0 };
    let tx = cols.text.x;
    let tw = cols.text.w;
    let mut ty = rr.cy() - block_h / 2.0;

    let name_t = T::new(16.0, Weight::Semi);
    let name = e.display_name().to_owned();
    let trust = ServerTrustBadges::from_entry(e);
    let whitelisted = is_whitelisted(e);
    // The server's language, for servers from the internet list (`sets locale`).
    let lang = e.listed.then(|| {
        let (flag, label, tip) = language_chip(e.locale.as_deref());
        let text = format!("{flag}  {label}");
        let cw = g.measure(&text, T::new(12.0, Weight::Semi), 300.0).0 + 18.0;
        (text, cw, tip)
    });
    let marks_w = if trust.verified_identity { 22.0 } else { 0.0 }
        + if whitelisted { 20.0 } else { 0.0 }
        + if e.lan { 46.0 } else { 0.0 }
        + lang.as_ref().map_or(0.0, |(_, cw, _)| cw + 6.0);
    let (nw, _) = g.measure(&name, name_t, tw);
    let nw = nw.min((tw - marks_w).max(tw * 0.6));
    g.text(&name, R::new(tx, ty, nw + 2.0, 22.0), left(name_t), WHITE);
    let mut bx = tx + nw + 8.0;
    if trust.verified_identity && bx + 16.0 <= tx + tw {
        icon(g, Icon::Shield, bx, ty + 3.0, 16.0, OK);
        bx += 22.0;
    }
    if whitelisted && bx + 14.0 <= tx + tw {
        icon(g, Icon::Lock, bx, ty + 4.0, 14.0, TEXT_2);
        bx += 20.0;
    }
    if e.lan && bx + 40.0 <= tx + tw {
        bx += ui::chip(g, "LAN", bx, ty, SILVER, SILVER.a(0.12)) + 6.0;
    }
    if let Some((text, cw, tip)) = lang
        && bx + cw <= tx + tw
    {
        ui::chip(g, &text, bx, ty, TEXT_2, BG_SURFACE_HI);
        let chip = R::new(bx, ty, cw, 22.0);
        st.lang_chips.push(chip);
        let visible = st.clip.is_none_or(|c| c.contains(st.mouse.0, st.mouse.1));
        if visible && chip.contains(st.mouse.0, st.mouse.1) {
            st.lang_tip = Some((tip, chip));
        }
    }
    ty += 22.0;
    g.text(&desc, R::new(tx, ty + 1.0, tw, 18.0), desc_t, desc_c);
    ty += 27.0;
    let mut cx = tx;
    let chip_t = T::new(11.5, Weight::Medium);
    for t in &tags {
        let cw = g.measure(t, chip_t, 160.0).0 + 16.0;
        if cx + cw > tx + tw {
            break;
        }
        steel_chip(g, t, R::new(cx, ty, cw, 20.0), chip_t);
        cx += cw + 6.0;
    }

    // Players: count over max, capacity bar, then ping.
    let pr_ = cols.players;
    let right = pr_.right();
    let top = rr.cy() - 26.0;
    if e.online == Some(false) {
        let t = T::new(12.5, Weight::Semi);
        let pw = g.measure("Offline", t, 100.0).0 + 20.0;
        let pill = R::new(right - pw, rr.cy() - 11.0, pw, 22.0);
        g.round_stroke(pill, 11.0, BORDER, 1.0);
        g.text("Offline", pill, t.center(), TEXT_3);
    } else {
        let count_t = T::new(16.0, Weight::Semi);
        let max_t = T::new(16.0, Weight::Medium);
        let (count, max) = match e.players {
            Some((p, m)) => (p.to_string(), format!(" / {m}")),
            None => ("–".to_owned(), String::new()),
        };
        let full = e.players.is_some_and(|(p, m)| m > 0 && p >= m);
        let mw = if max.is_empty() {
            0.0
        } else {
            g.measure(&max, max_t, pr_.w).0
        };
        let cw = g.measure(&count, count_t, pr_.w).0;
        g.text(
            &max,
            R::new(right - mw - 1.0, top, mw + 2.0, 20.0),
            left(max_t),
            TEXT_3,
        );
        g.text(
            &count,
            R::new(right - mw - cw - 1.0, top, cw + 2.0, 20.0),
            left(count_t),
            if full { DANGER } else { WHITE },
        );
        icon(
            g,
            Icon::Users,
            right - mw - cw - 22.0,
            top + 2.5,
            15.0,
            TEXT_3,
        );
        let bar_w = pr_.w.min(110.0);
        match e.players {
            Some((p, m)) => {
                ui::paint_capacity_bar(g, R::new(right - bar_w, top + 26.0, bar_w, 4.0), p, m)
            }
            None => g.round(R::new(right - bar_w, top + 26.0, bar_w, 4.0), 2.0, BG_INSET),
        }
        let (pt, pc) = ping_text(e);
        let ping_t = T::new(12.0, Weight::Medium);
        let (ptw, _) = g.measure(&pt, ping_t, pr_.w);
        g.text(
            &pt,
            R::new(right - ptw - 1.0, top + 36.0, ptw + 2.0, 16.0),
            left(ping_t),
            pc,
        );
        ui::paint_ping_dot(g, right - ptw - 9.0, top + 44.0, e.ping_ms, e.online);
    }

    // Join and the favorite star (registered after the row so they win its clicks).
    if let Some(jr) = cols.join {
        button(
            st,
            g,
            Id::RowJoin(i),
            jr,
            "Join",
            Some(Icon::Play),
            BtnKind::Primary,
        );
    }
    let star_r = cols.star;
    let sid = Id::RowStar(i);
    hit(st, sid.clone(), star_r);
    let shv = hover(st, &sid);
    let pop = st
        .anim
        .to(&sid, 4, if e.favorite { 1.0 } else { 0.0 }, 12.0);
    if shv > 0.01 {
        g.round(star_r, 8.0, STAR.a(0.10 * shv));
    }
    let size = 18.0 + 3.0 * (pop * (1.0 - pop) * 4.0);
    let sx = star_r.cx() - size / 2.0;
    let sy = star_r.cy() - size / 2.0;
    if e.favorite {
        icon(g, Icon::StarFilled, sx, sy, size, STAR);
    } else {
        icon(g, Icon::Star, sx, sy, size, TEXT_3.mix(STAR, shv));
    }
    if focused(st, &sid) {
        g.round_stroke(star_r, 8.0, ui::BLUE, 2.0);
    }
    g.alpha = old;
}
// ------------------------------------------------------------------ detail

/// Players on the server page are never narrower than this.
const PLAYER_CELL_MIN_W: f32 = 168.0;
/// The website shows the first 24 resources until "Show all" is pressed.
const RESOURCES_COLLAPSED: usize = 24;
const DETAIL_SIDE_W: f32 = 380.0;
const DETAIL_COL_GAP: f32 = 40.0;
const DETAIL_ICON: f32 = 116.0;
/// Space between sidebar cards.
const DETAIL_CARD_GAP: f32 = 16.0;
const AMBER_BG: C = ui::hex(0x2B2314);
const AMBER_BORDER: C = ui::hex(0x59441D);
const AMBER: C = ui::hex(0xE3B341);
/// Link green used by the website for Website/Discord values.
const LINK_GREEN: C = ui::hex(0xADE264);

/// Where the parts of the server page go, like the website's server page: a banner across
/// the top, the icon overlapping its bottom edge, the name block beside the icon, and a
/// sidebar of cards on the right (below the main column on narrow windows).
#[derive(Clone, Copy, Debug, PartialEq)]
struct DetailFrame {
    banner: R,
    icon: R,
    /// Name, description, facts and tags: (x, width), starting at `text_y`.
    text: (f32, f32),
    text_y: f32,
    /// Main column (actions, players): (x, width).
    main: (f32, f32),
    /// Sidebar: (x, width). Equal to `main` when stacked.
    side: (f32, f32),
    /// Top of the sidebar when it sits beside the main column.
    side_y: f32,
    stacked: bool,
}

fn detail_frame(view: R, x: f32, w: f32, y0: f32) -> DetailFrame {
    let banner_h = (view.h * 0.36).clamp(170.0, 300.0);
    let banner = R::new(view.x, y0, view.w, banner_h);
    let stacked = w < 860.0;
    let main_w = if stacked {
        w
    } else {
        w - DETAIL_SIDE_W - DETAIL_COL_GAP
    };
    let icon_s = if w < 640.0 { 88.0 } else { DETAIL_ICON };
    let icon = R::new(x, banner.bottom() - icon_s * 0.8, icon_s, icon_s);
    // The name sits beside the icon when there is room, else under it (website mobile layout).
    let (text, text_y) = if main_w >= 520.0 {
        let tx = icon.right() + 24.0;
        ((tx, x + main_w - tx), banner.bottom() - 30.0)
    } else {
        ((x, main_w), icon.bottom() + 12.0)
    };
    DetailFrame {
        banner,
        icon,
        text,
        text_y,
        main: (x, main_w),
        side: if stacked {
            (x, w)
        } else {
            (x + w - DETAIL_SIDE_W, DETAIL_SIDE_W)
        },
        side_y: banner.bottom() + 24.0,
        stacked,
    }
}

/// Places buttons of the given widths left to right from `x`, wrapping before `x + max_w`.
fn action_row(x: f32, y: f32, max_w: f32, widths: &[f32], h: f32, gap: f32) -> Vec<R> {
    let (offsets, _) = flow_layout(widths, max_w, gap, h + gap + gap);
    offsets
        .iter()
        .zip(widths)
        .map(|((dx, dy), w)| R::new(x + dx, y + dy, w.min(max_w), h))
        .collect()
}

/// Columns and cell width for a grid whose cells are at least `min_w` wide.
fn grid_cells(inner_w: f32, min_w: f32, gap: f32) -> (usize, f32) {
    let cols = (((inner_w + gap) / (min_w + gap)).floor() as usize).max(1);
    let cell_w = (inner_w - gap * (cols - 1) as f32) / cols as f32;
    (cols, cell_w)
}

/// Wraps chips of the given widths into rows no wider than `max_w`. Returns each chip's
/// offset and the total height (rows are `row_h` apart, the last one ends `gap` early).
fn flow_layout(widths: &[f32], max_w: f32, gap: f32, row_h: f32) -> (Vec<(f32, f32)>, f32) {
    let (mut x, mut y) = (0.0f32, 0.0f32);
    let mut out = Vec::with_capacity(widths.len());
    for &w in widths {
        if x > 0.0 && x + w > max_w {
            x = 0.0;
            y += row_h;
        }
        out.push((x, y));
        x += w + gap;
    }
    let h = if out.is_empty() { 0.0 } else { y + row_h - gap };
    (out, h)
}

/// What the Players section of the server page shows.
#[derive(Debug, PartialEq)]
struct PlayersSection {
    note: Option<String>,
    names: Vec<String>,
    count: Option<String>,
    anonymous: bool,
}

fn players_section(info: Option<&ServerInfoState>, e: &HubServerEntry) -> PlayersSection {
    let count = match (e.online, e.players) {
        (Some(false), _) | (_, None) => None,
        (_, Some((p, m))) => Some(format!("{p}/{m}")),
    };
    let mut out = PlayersSection {
        note: None,
        names: Vec::new(),
        count,
        anonymous: false,
    };
    let note = match info {
        None | Some(ServerInfoState::Loading) => "Loading players…",
        Some(ServerInfoState::NotListed) => "Player list not shared by this server.",
        Some(ServerInfoState::Failed) => "Couldn't load the player list. Try again later.",
        Some(ServerInfoState::Ready(d)) => match d.player_status {
            PlayerListStatus::Synced => {
                out.names = d.players.clone();
                out.anonymous = d.player_privacy;
                if d.player_privacy {
                    "This server hides player names."
                } else if d.players.is_empty() {
                    "Nobody is playing right now."
                } else {
                    return out;
                }
            }
            PlayerListStatus::Offline => "The server is offline.",
            PlayerListStatus::Stale => {
                "The player list is out of date. It updates when the server reports again."
            }
            PlayerListStatus::Unavailable => {
                "This server hasn't sent its player list to AmericasM yet."
            }
        },
    };
    out.note = Some(note.to_owned());
    out
}

/// What the Resources section of the server page shows.
#[derive(Debug, PartialEq)]
struct ResourcesSection {
    note: Option<String>,
    /// Resource name and whether it is started.
    items: Vec<(String, bool)>,
    count: Option<String>,
}

fn resources_section(info: Option<&ServerInfoState>, now_unix: u64) -> ResourcesSection {
    let empty = |note: &str| ResourcesSection {
        note: Some(note.to_owned()),
        items: Vec::new(),
        count: None,
    };
    let d = match info {
        None | Some(ServerInfoState::Loading) => return empty("Loading resources…"),
        Some(ServerInfoState::NotListed) => {
            return empty("Resource list not shared by this server.");
        }
        Some(ServerInfoState::Failed) => {
            return empty("Couldn't load the resource list. Try again later.");
        }
        Some(ServerInfoState::Ready(d)) => d,
    };
    if d.resource_status == ResourceListStatus::Unavailable {
        return empty(
            "Not received from this server yet. The list appears after the server's next update.",
        );
    }
    // Only the resources the server runs: a stopped one is not part of the server.
    let started = d.started_resources();
    let synced = ago_text(now_unix, d.synced_unix.unwrap_or(0));
    let note = if d.resource_status == ResourceListStatus::Stale {
        format!("Last synced {synced}. {started} running.")
    } else {
        format!("{started} running · synced {synced}")
    };
    ResourcesSection {
        note: Some(note),
        items: d
            .resources
            .iter()
            .filter(|r| r.started)
            .map(|r| (r.name.clone(), r.started))
            .collect(),
        count: Some(started.to_string()),
    }
}

/// A steel-blue tag chip, as on the website.
fn steel_chip(g: &mut Gfx, text: &str, r: R, t: T) {
    g.round(r, 4.0, STEEL.a(0.08));
    g.round_stroke(r, 4.0, STEEL.a(0.16), 1.0);
    g.text(text, r, t.center(), STEEL);
}

/// A section heading followed by a thin line, with an optional count at the right end.
fn section_rule(g: &mut Gfx, x: f32, y: f32, w: f32, title: &str, count: Option<&str>) {
    let t = T::new(14.0, Weight::Semi);
    let (tw, _) = g.measure(title, t, w);
    g.text(title, R::new(x, y, tw + 2.0, 22.0), left(t), TEXT);
    let mut line_end = x + w;
    if let Some(c) = count {
        let ct = T::new(13.0, Weight::Semi);
        let (cw, _) = g.measure(c, ct, w);
        g.text(
            c,
            R::new(x + w - cw - 1.0, y, cw + 2.0, 22.0),
            left(ct),
            TEXT_3,
        );
        line_end -= cw + 10.0;
    }
    let lx = x + tw + 10.0;
    if line_end > lx {
        g.fill(R::new(lx, y + 11.0, line_end - lx, 1.0), BORDER);
    }
}

/// A quiet sidebar card.
fn side_card(g: &mut Gfx, r: R) {
    g.round(r, 12.0, BG_SURFACE);
    g.round_stroke(r, 12.0, BORDER, 1.0);
}

/// One label/value row of the Details card.
struct DetailRow {
    label: &'static str,
    value: String,
    color: C,
    mono: bool,
    link: Option<Id>,
}

fn detail_row(label: &'static str, value: String) -> DetailRow {
    DetailRow {
        label,
        value,
        color: TEXT,
        mono: false,
        link: None,
    }
}

fn detail(st: &mut State, g: &mut Gfx, y0: f32) -> f32 {
    let (x, w) = content_column(st, MAX_W);
    let Some(endpoint) = st.detail.clone() else {
        return 0.0;
    };
    let e = st
        .entry(&endpoint)
        .cloned()
        .unwrap_or_else(|| HubServerEntry {
            endpoint: endpoint.clone(),
            ..Default::default()
        });
    let sc = st.showcase_for(&endpoint);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let info_state = st.server_info_for(&endpoint).cloned();
    let ready = match &info_state {
        Some(ServerInfoState::Ready(d)) => Some(d.as_ref().clone()),
        _ => None,
    };
    let f = detail_frame(st.view, x, w, y0);

    // Banner: the server's own image, else a flat dark band.
    let br = f.banner;
    let m = monogram_for_server(&e.name, &e.endpoint);
    let tint = C::from_colorref(m.fg_color);
    match sc.banner_url.as_deref().and_then(|u| st.media_image(u)) {
        Some(img) => g.image_cover(img, br, 0.5, 0.5, 1.0, 1.0),
        None => {
            g.fill(br, ui::hex(0x1E2E3A));
            g.fill(br, tint.a(0.10));
        }
    }
    g.fill(br, BG_CANVAS.a(0.35));

    // Back pill and breadcrumb over the banner.
    let back_t = T::new(14.0, Weight::Semi);
    let back_w = g.measure("All servers", back_t, 200.0).0 + 44.0;
    let back_r = R::new(x, br.y + 18.0, back_w, 36.0);
    hit(st, Id::Back, back_r);
    let bhv = hover(st, &Id::Back);
    g.round(back_r, 8.0, ui::hex(0x0C131B).a(0.72 + 0.18 * bhv));
    g.round_stroke(back_r, 8.0, WHITE.a(0.14 + 0.14 * bhv), 1.0);
    icon(
        g,
        Icon::Back,
        back_r.x + 11.0,
        back_r.cy() - 8.0,
        16.0,
        TEXT,
    );
    g.text(
        "All servers",
        R::new(back_r.x + 33.0, back_r.y, back_w - 36.0, back_r.h),
        left(back_t),
        TEXT,
    );
    if focused(st, &Id::Back) {
        g.round_stroke(back_r.inset(-3.0, -3.0), 10.0, ui::BLUE, 2.0);
    }
    if w >= 640.0 {
        let sx = back_r.right() + 12.0;
        g.text(
            "/",
            R::new(sx, back_r.y, 12.0, back_r.h),
            left(back_t),
            WHITE.a(0.4),
        );
        g.text(
            e.display_name(),
            R::new(sx + 18.0, back_r.y, (x + w - sx - 18.0).max(0.0), back_r.h),
            left(back_t),
            WHITE.a(0.85),
        );
    }

    // Icon overlapping the banner's bottom-left edge.
    let ic = f.icon;
    g.round(ic.inset(-4.0, -4.0), 22.0, BG_CANVAS);
    server_icon(st, g, &e, ic, 18.0);

    // Name, description, facts and tags.
    let (tx, tw) = f.text;
    let mut ty = f.text_y;
    let name_t = T::new(if w < 640.0 { 26.0 } else { 36.0 }, Weight::Semi)
        .track(-0.6)
        .wrap(1.12);
    let nh = g.measure(e.display_name(), name_t, tw).1;
    g.text(
        e.display_name(),
        R::new(tx, ty, tw, nh + 4.0),
        name_t,
        WHITE,
    );
    ty += nh + 10.0;
    if let Some(desc) = sc
        .description
        .as_deref()
        .and_then(sanitize_server_description)
    {
        let dt = ts::BODY.wrap(1.55);
        let dh = g.measure(&desc, dt, tw).1;
        g.text(&desc, R::new(tx, ty, tw, dh + 4.0), dt, TEXT_2);
        ty += dh + 12.0;
    }
    let trust = ServerTrustBadges::from_entry(&e);
    let whitelisted = is_whitelisted(&e);
    let mut facts: Vec<(String, C, Weight)> = Vec::new();
    match e.players {
        _ if e.online == Some(false) => facts.push(("Offline".to_owned(), DANGER, Weight::Semi)),
        Some((p, mx)) => {
            facts.push((format!("{p}/{mx}"), WHITE, Weight::Semi));
            facts.push((" players".to_owned(), TEXT_2, Weight::Regular));
        }
        None => facts.push(("– players".to_owned(), TEXT_2, Weight::Regular)),
    }
    let sep = ("  ·  ".to_owned(), TEXT_3, Weight::Regular);
    match ready.as_ref().and_then(|d| d.peak_24h) {
        Some(peak) => {
            facts.push(sep.clone());
            facts.push((format!("{peak} peak (24h)"), TEXT_2, Weight::Regular));
        }
        None if e.ping_ms.is_some() => {
            let (pt, pc) = ping_text(&e);
            facts.push(sep.clone());
            facts.push((pt, pc, Weight::Regular));
        }
        None => {}
    }
    facts.push(sep.clone());
    facts.push((
        language_country(e.locale.as_deref()),
        TEXT_2,
        Weight::Regular,
    ));
    if trust.verified_identity {
        facts.push(sep.clone());
        facts.push(("Verified".to_owned(), OK, Weight::Regular));
    }
    if whitelisted {
        facts.push(sep.clone());
        facts.push(("Whitelist".to_owned(), TEXT_2, Weight::Regular));
    }
    let mut fx = tx;
    for (text, c, weight) in &facts {
        let t = T::new(14.0, *weight);
        let (fw, _) = g.measure(text, t, tw);
        if fx + fw > tx + tw {
            break;
        }
        g.text(text, R::new(fx, ty, fw + 2.0, 20.0), left(t), *c);
        fx += fw;
    }
    ty += 30.0;
    let tags = server_tags(&e, 12);
    let chip_t = T::new(11.5, Weight::Medium);
    let tag_widths: Vec<f32> = tags
        .iter()
        .map(|t| g.measure(t, chip_t, 200.0).0 + 16.0)
        .collect();
    let (tag_pos, tag_h) = flow_layout(&tag_widths, tw, 6.0, 26.0);
    for (i, (cx, cy)) in tag_pos.iter().enumerate() {
        steel_chip(
            g,
            &tags[i],
            R::new(tx + cx, ty + cy, tag_widths[i], 20.0),
            chip_t,
        );
    }
    ty += tag_h;

    // Actions: Connect, copy link, copy address, favorite, then pre-download when offered.
    let (mx, mw) = f.main;
    let mut y = ty.max(ic.bottom()) + 24.0;
    let fav_label = if e.favorite { "Favorited" } else { "Favorite" };
    let fav_icon = if e.favorite {
        Icon::StarFilled
    } else {
        Icon::Star
    };
    let delta_preview = st.delta_preview_for(&e);
    let prefetch_state = st.prefetch_state_for(&e.endpoint);
    let pre = st
        .has_prefetch_specs(&e.endpoint)
        .then(|| match &prefetch_state {
            PrefetchUiState::Downloading { .. } => (
                format!("Downloading {}%", prefetch_state.percent()),
                Icon::Download,
            ),
            PrefetchUiState::Cached { .. } => ("Cached".to_owned(), Icon::Check),
            _ if delta_preview.as_ref().is_some_and(|p| p.is_instant()) => {
                ("Cached".to_owned(), Icon::Check)
            }
            _ => ("Pre-download".to_owned(), Icon::Download),
        });
    let mut actions: Vec<(Id, String, Option<Icon>, BtnKind)> = vec![
        (
            Id::Join,
            "Connect".to_owned(),
            Some(Icon::Play),
            BtnKind::Primary,
        ),
        (
            Id::CopyJoinLink,
            "Copy server link".to_owned(),
            None,
            BtnKind::Secondary,
        ),
        (
            Id::CopyAddr,
            "Copy address".to_owned(),
            None,
            BtnKind::Secondary,
        ),
        (
            Id::Favorite,
            fav_label.to_owned(),
            Some(fav_icon),
            BtnKind::Secondary,
        ),
    ];
    if let Some((label, ic)) = pre {
        actions.push((Id::PreDownload, label, Some(ic), BtnKind::Secondary));
    }
    let widths: Vec<f32> = actions
        .iter()
        .map(|(id, label, ic, _)| {
            let bw = ui::button_width(g, label, ic.is_some());
            if *id == Id::Join { bw.max(160.0) } else { bw }
        })
        .collect();
    let rects = action_row(mx, y, mw, &widths, 42.0, 10.0);
    for ((id, label, ic, kind), r) in actions.into_iter().zip(&rects) {
        button(st, g, id, *r, &label, ic, kind);
    }
    y = rects.iter().map(|r| r.bottom()).fold(y, f32::max) + 28.0;

    // Players.
    let players = players_section(info_state.as_ref(), &e);
    section_rule(g, mx, y, mw, "Players", players.count.as_deref());
    y += 34.0;
    if let Some(note) = players.note.as_deref() {
        let nt = ts::SMALL.wrap(1.45);
        let nh = g.measure(note, nt, mw).1;
        g.text(note, R::new(mx, y, mw, nh + 4.0), nt, TEXT_3);
        y += nh + 14.0;
    }
    let (pl_cols, pl_cell_w) = grid_cells(mw, PLAYER_CELL_MIN_W, 6.0);
    for (i, name) in players.names.iter().enumerate() {
        let (c, r) = (i % pl_cols, i / pl_cols);
        let cell = R::new(
            mx + c as f32 * (pl_cell_w + 6.0),
            y + r as f32 * 40.0,
            pl_cell_w,
            34.0,
        );
        if cell.y > st.view.bottom() + 40.0 || cell.bottom() < st.view.y - 40.0 {
            continue;
        }
        g.round(cell, 7.0, BG_SURFACE_HI);
        g.circle(cell.x + 15.0, cell.cy(), 6.0, GREEN_HI.a(0.15));
        g.circle(cell.x + 15.0, cell.cy(), 3.5, GREEN_HI);
        g.text(
            name,
            R::new(cell.x + 28.0, cell.y, cell.w - 36.0, cell.h),
            left(ts::SMALL_M),
            if players.anonymous { TEXT_2 } else { TEXT },
        );
    }
    y += players.names.len().div_ceil(pl_cols) as f32 * 40.0;
    let mut main_bottom = y;
    let supports_f02 = server_supports_in_launcher_apply(&e);
    if supports_f02 {
        main_bottom = paint_whitelist_form_card(st, g, &endpoint, mx, main_bottom + 18.0, mw)
            .unwrap_or(main_bottom);
    }

    // Sidebar cards.
    let (sx, sw) = f.side;
    let pad = 20.0;
    let inner = sw - pad * 2.0;
    let mut sy = if f.stacked {
        main_bottom + 28.0
    } else {
        f.side_y
    };

    // Whitelist notice, or the in-launcher application status for servers that take them.
    if supports_f02 {
        let r = R::new(sx, sy, sw, 30.0 + 98.0 + pad);
        side_card(g, r);
        g.text(
            "Whitelist",
            R::new(r.x + pad, r.y + 16.0, inner, 22.0),
            left(T::new(14.0, Weight::Semi)),
            TEXT,
        );
        paint_whitelist_status(st, g, &endpoint, r, pad, r.y + 44.0);
        sy = r.bottom() + DETAIL_CARD_GAP;
    } else if whitelisted {
        let text = "You need to be accepted by this server before you can play. Check its Discord or website.";
        let nt = ts::SMALL.wrap(1.45);
        let nh = g.measure(text, nt, inner - 26.0).1;
        let r = R::new(sx, sy, sw, 14.0 + 22.0 + nh + 16.0);
        g.round(r, 10.0, AMBER_BG);
        g.round_stroke(r, 10.0, AMBER_BORDER, 1.0);
        icon(g, Icon::Alert, r.x + 14.0, r.y + 15.0, 17.0, AMBER);
        g.text(
            "Whitelist",
            R::new(r.x + 40.0, r.y + 13.0, inner, 22.0),
            left(T::new(13.5, Weight::Semi)),
            AMBER,
        );
        g.text(
            text,
            R::new(r.x + 40.0, r.y + 36.0, inner - 26.0, nh + 4.0),
            nt,
            TEXT_2,
        );
        sy = r.bottom() + DETAIL_CARD_GAP;
    }

    // Details.
    let website = sc.website.as_deref().and_then(validate_website_url);
    let discord = sc.discord.as_deref().and_then(validate_discord_invite_url);
    let mut rows = vec![detail_row("Players", players_text(&e).replace(' ', ""))];
    if e.online == Some(false) {
        rows[0].value = "Offline".to_owned();
    }
    if let Some(peak) = ready.as_ref().and_then(|d| d.peak_24h) {
        rows.push(detail_row("Peak (24h)", peak.to_string()));
    }
    let (pt, pc) = ping_text(&e);
    rows.push(DetailRow {
        color: pc,
        ..detail_row("Ping", pt)
    });
    let profile = ready
        .as_ref()
        .and_then(|d| d.profile.clone())
        .or_else(|| (!e.profile.trim().is_empty()).then(|| e.profile.clone()));
    if let Some(p) = profile {
        rows.push(detail_row("Profile", p));
    }
    if e.listed {
        rows.push(detail_row("Language", language_detail(e.locale.as_deref())));
    }
    if let Some(d) = &ready {
        rows.push(detail_row("Last update", ago_text(now, d.last_seen_unix)));
    }
    rows.push(DetailRow {
        mono: true,
        ..detail_row("Address", endpoint.clone())
    });
    match &prefetch_state {
        PrefetchUiState::Downloading {
            bytes_done,
            bytes_total,
            files_done,
            files_total,
        } => {
            let done_mb = *bytes_done as f64 / (1024.0 * 1024.0);
            let total_mb = (*bytes_total as f64 / (1024.0 * 1024.0)).max(0.1);
            rows.push(detail_row(
                "Download",
                format!("{done_mb:.1} / {total_mb:.1} MB ({files_done}/{files_total})"),
            ));
        }
        PrefetchUiState::Cached { .. } => rows.push(DetailRow {
            color: OK,
            ..detail_row("Download", "Instant join (cached)".to_owned())
        }),
        _ => {
            if let Some(ref preview) = delta_preview {
                rows.push(DetailRow {
                    color: if preview.is_instant() { OK } else { TEXT },
                    ..detail_row("Download", preview.label())
                });
            }
        }
    }
    if trust.signed_resources {
        rows.push(DetailRow {
            color: ui::BLUE,
            ..detail_row("Resources", "Signed".to_owned())
        });
    }
    for (id, label, url) in [
        (Id::Website, "Website", website),
        (Id::Discord, "Discord", discord),
    ] {
        if let Some(u) = url {
            rows.push(DetailRow {
                color: LINK_GREEN,
                link: Some(id),
                ..detail_row(label, u.trim_start_matches("https://").to_owned())
            });
        }
    }
    let row_h = 39.0;
    let dr = R::new(
        sx,
        sy,
        sw,
        16.0 + 22.0 + 12.0 + rows.len() as f32 * row_h + 10.0,
    );
    side_card(g, dr);
    section_rule(g, dr.x + pad, dr.y + 16.0, inner, "Details", None);
    let mut ry = dr.y + 16.0 + 22.0 + 12.0;
    for (i, row) in rows.iter().enumerate() {
        let rr = R::new(dr.x + pad, ry, inner, row_h);
        if i > 0 {
            g.fill(R::new(rr.x, rr.y, rr.w, 1.0), BORDER.a(0.7));
        }
        let mut c = row.color;
        if let Some(id) = &row.link {
            hit(st, id.clone(), rr);
            let hv = hover(st, id);
            c = c.mix(WHITE, hv * 0.4);
            if focused(st, id) {
                g.round_stroke(rr, 6.0, ui::BLUE, 2.0);
            }
        }
        g.text(
            row.label,
            R::new(rr.x, rr.y, 110.0, rr.h),
            left(ts::SMALL),
            TEXT_3,
        );
        let vt = if row.mono {
            T::new(13.0, Weight::Regular).mono().right()
        } else {
            ts::SMALL_M.right()
        };
        g.text(
            &row.value,
            R::new(rr.x + 100.0, rr.y, rr.w - 100.0, rr.h),
            vt,
            c,
        );
        ry += row_h;
    }
    sy = dr.bottom() + DETAIL_CARD_GAP;

    // Resources.
    let res = resources_section(info_state.as_ref(), now);
    let res_t = T::new(12.0, Weight::Regular).mono();
    let res_shown = if st.resources_expanded {
        res.items.len()
    } else {
        res.items.len().min(RESOURCES_COLLAPSED)
    };
    let res_widths: Vec<f32> = res.items[..res_shown]
        .iter()
        .map(|(n, _)| (g.measure(n, res_t, inner).0 + 18.0).min(inner))
        .collect();
    let (res_pos, res_flow_h) = flow_layout(&res_widths, inner, 6.0, 30.0);
    let nt = ts::SMALL.wrap(1.45);
    let res_note_h = res
        .note
        .as_deref()
        .map_or(0.0, |n| g.measure(n, nt, inner).1 + 12.0);
    let res_toggle = res.items.len() > RESOURCES_COLLAPSED;
    let res_h =
        16.0 + 22.0 + 14.0 + res_note_h + res_flow_h + if res_toggle { 46.0 } else { 0.0 } + 16.0;
    let rr = R::new(sx, sy, sw, res_h);
    side_card(g, rr);
    section_rule(
        g,
        rr.x + pad,
        rr.y + 16.0,
        inner,
        "Resources",
        res.count.as_deref(),
    );
    let mut ry = rr.y + 16.0 + 22.0 + 14.0;
    if let Some(note) = res.note.as_deref() {
        g.text(note, R::new(rr.x + pad, ry, inner, res_note_h), nt, TEXT_2);
        ry += res_note_h;
    }
    for (i, (cx, cy)) in res_pos.iter().enumerate() {
        let (name, started) = &res.items[i];
        let cr = R::new(rr.x + pad + cx, ry + cy, res_widths[i], 24.0);
        g.round(cr, 5.0, BG_SURFACE_HI);
        g.round_stroke(cr, 5.0, BORDER, 1.0);
        let c = if *started { TEXT } else { TEXT_3 };
        g.text(name, cr, res_t.center(), c);
        if !started {
            g.fill(R::new(cr.x + 8.0, cr.cy(), cr.w - 16.0, 1.0), TEXT_3);
        }
    }
    if res_toggle {
        let label = if st.resources_expanded {
            "Show less".to_owned()
        } else {
            format!("Show all {}", res.items.len())
        };
        let bw = ui::button_width(g, &label, false);
        button(
            st,
            g,
            Id::ResourcesToggle,
            R::new(rr.x + pad - 6.0, ry + res_flow_h + 10.0, bw, 34.0),
            &label,
            None,
            BtnKind::Ghost,
        );
    }

    main_bottom.max(rr.bottom()) + 40.0 - y0
}

/// The in-launcher whitelist application status and its buttons, inside `ir`.
fn paint_whitelist_status(st: &mut State, g: &mut Gfx, endpoint: &str, ir: R, pad: f32, ry: f32) {
    let info_w = ir.w;
    let iw = info_w - pad * 2.0;
    let phase_summary = st
        .whitelist
        .as_ref()
        .filter(|w| w.endpoint.eq_ignore_ascii_case(endpoint))
        .map(|w| match &w.phase {
            WhitelistPhase::Loading => (
                "Checking application status...",
                TEXT_2,
                None::<(&'static str, C, C)>,
                None::<(Id, &'static str, BtnKind)>,
                None::<(Id, &'static str)>,
            ),
            WhitelistPhase::Unavailable => (
                "Apply on this server's website or Discord.",
                TEXT_2,
                Some(("External apply", ui::BLUE, BG_SURFACE_HI)),
                None,
                Some((Id::WhitelistRefresh, "Retry")),
            ),
            WhitelistPhase::Ready {
                status,
                form_open,
                submitting,
                ..
            } => {
                let active = status.as_ref().and_then(|s| s.active_application.as_ref());
                match active.map(|a| a.status) {
                    Some(ApplicationStatus::Accepted) => (
                        "Your player ID is whitelisted on this server.",
                        OK,
                        Some(("Approved", OK, OK.a(0.14))),
                        None,
                        Some((Id::WhitelistRefresh, "Refresh")),
                    ),
                    Some(ApplicationStatus::Pending) => (
                        "Application sent. Waiting for staff to review it.",
                        WARN,
                        Some(("Pending review", WARN, WARN.a(0.14))),
                        Some((
                            Id::WhitelistWithdraw,
                            if *submitting {
                                "Withdrawing..."
                            } else {
                                "Withdraw"
                            },
                            BtnKind::Secondary,
                        )),
                        Some((Id::WhitelistRefresh, "Check status")),
                    ),
                    Some(ApplicationStatus::Rejected) => {
                        let can_reapply = status.as_ref().is_none_or(|s| s.can_submit);
                        (
                            if can_reapply {
                                "Previous application was declined."
                            } else {
                                "Your last application was declined. You can apply again after the wait."
                            },
                            DANGER,
                            Some(("Declined", DANGER, DANGER.a(0.14))),
                            can_reapply.then_some((
                                Id::WhitelistToggleForm,
                                if *form_open {
                                    "Close form"
                                } else {
                                    "Apply again"
                                },
                                BtnKind::Secondary,
                            )),
                            Some((Id::WhitelistRefresh, "Refresh")),
                        )
                    }
                    _ => (
                        "Apply right here using your AmericasM player ID.",
                        TEXT_2,
                        Some(("Applications open", ui::BLUE, ui::BLUE.a(0.14))),
                        Some((
                            Id::WhitelistToggleForm,
                            if *form_open {
                                "Close form"
                            } else {
                                "Apply to server"
                            },
                            BtnKind::Primary,
                        )),
                        None,
                    ),
                }
            }
        })
        .unwrap_or((
            "Apply right here using your AmericasM player ID.",
            TEXT_2,
            Some(("Applications open", ui::BLUE, ui::BLUE.a(0.14))),
            Some((Id::WhitelistRefresh, "Load form", BtnKind::Secondary)),
            None,
        ));

    if let Some((chip_txt, fg, bg)) = phase_summary.2 {
        ui::chip(g, chip_txt, ir.x + pad, ry, fg, bg);
    }
    g.text(
        phase_summary.0,
        R::new(ir.x + pad, ry + 28.0, iw, 22.0),
        left(ts::SMALL),
        phase_summary.1,
    );
    let mut bx = ir.x + pad;
    let by = ry + 54.0;
    if let Some((bid, blbl, bkind)) = phase_summary.3 {
        let bw = (g.measure(blbl, ts::BODY_M, 260.0).0 + 32.0).clamp(96.0, iw);
        button(st, g, bid, R::new(bx, by, bw, 36.0), blbl, None, bkind);
        bx += bw + 8.0;
    }
    if let Some((gid, glbl)) = phase_summary.4 {
        let gw = (g.measure(glbl, ts::BODY_M, 200.0).0 + 24.0).max(68.0);
        if bx + gw <= ir.right() - pad + 4.0 {
            button(
                st,
                g,
                gid,
                R::new(bx, by, gw, 36.0),
                glbl,
                None,
                BtnKind::Ghost,
            );
        }
    }
}

fn paint_whitelist_form_card(
    st: &mut State,
    g: &mut Gfx,
    endpoint: &str,
    x: f32,
    y: f32,
    w: f32,
) -> Option<f32> {
    let p = st
        .whitelist
        .as_ref()
        .filter(|p| p.endpoint.eq_ignore_ascii_case(endpoint))?;
    let (form, submitting, error) = match &p.phase {
        WhitelistPhase::Ready {
            form,
            form_open: true,
            submitting,
            error,
            ..
        } => ((**form).clone(), *submitting, error.clone()),
        _ => return None,
    };

    let pad = 26.0;
    let inner_w = w - pad * 2.0;
    let intro_h = if form.intro_text.trim().is_empty() {
        0.0
    } else {
        g.measure(form.intro_text.trim(), ts::BODY.wrap(1.5), inner_w).1 + 14.0
    };
    let field_block_h: f32 = form
        .fields
        .iter()
        .map(|f| match f.field_type {
            FormFieldType::Checkbox => 46.0,
            FormFieldType::Select => 78.0,
            FormFieldType::ShortText | FormFieldType::LongText => 84.0,
        })
        .sum();
    let err_h = if error.is_some() { 32.0 } else { 0.0 };
    let total_h = pad + 32.0 + intro_h + 84.0 + field_block_h + err_h + 52.0 + pad;
    let cr = R::new(x, y, w, total_h);
    card(g, cr);

    let mut fy = cr.y + pad;
    g.text(
        "Whitelist application",
        R::new(cr.x + pad, fy - 4.0, inner_w, 26.0),
        left(ts::H3),
        TEXT,
    );
    fy += 32.0;
    if !form.intro_text.trim().is_empty() {
        let ih = g.measure(form.intro_text.trim(), ts::BODY.wrap(1.5), inner_w).1;
        g.text(
            form.intro_text.trim(),
            R::new(cr.x + pad, fy, inner_w, ih + 4.0),
            ts::BODY.wrap(1.5),
            TEXT_2,
        );
        fy += ih + 14.0;
    }

    // Display name TextBox
    g.text(
        "Display name *",
        R::new(cr.x + pad, fy, inner_w, 20.0),
        left(ts::SMALL_M),
        TEXT_2,
    );
    fy += 24.0;
    let dn_rect = R::new(cr.x + pad, fy, inner_w.min(420.0), 46.0);
    hit_cursor(st, Id::WhitelistDisplayName, dn_rect, Cursor::Text);
    let dn_hv = hover(st, &Id::WhitelistDisplayName);
    let dn_foc = st.focus == Some(Id::WhitelistDisplayName);
    let dn_fa = st
        .anim
        .to(&Id::WhitelistDisplayName, 2, if dn_foc { 1.0 } else { 0.0 }, 14.0);
    let caret = st.caret_on;
    if let Some(panel) = st.whitelist.as_mut() {
        let mut tb = std::mem::take(&mut panel.display_name);
        ui::paint_textbox(
            g,
            dn_rect,
            &mut tb,
            input_style(false),
            "Your in-game name",
            dn_foc,
            dn_hv,
            dn_fa,
            caret,
            None,
        );
        panel.display_name = tb;
    }
    fy += 60.0;

    // Configurable server form fields
    for (idx, field) in form.fields.iter().enumerate() {
        let label = if field.required {
            format!("{} *", field.label)
        } else {
            field.label.clone()
        };
        match field.field_type {
            FormFieldType::ShortText | FormFieldType::LongText => {
                g.text(
                    &label,
                    R::new(cr.x + pad, fy, inner_w, 20.0),
                    left(ts::SMALL_M),
                    TEXT_2,
                );
                fy += 24.0;
                let id = Id::WhitelistTextField(idx);
                let fr = R::new(cr.x + pad, fy, inner_w, 46.0);
                hit_cursor(st, id.clone(), fr, Cursor::Text);
                let hv = hover(st, &id);
                let is_foc = st.focus.as_ref() == Some(&id);
                let fa = st.anim.to(&id, 2, if is_foc { 1.0 } else { 0.0 }, 14.0);
                let ph = if field.placeholder.is_empty() {
                    "Type your answer..."
                } else {
                    field.placeholder.as_str()
                };
                if let Some(panel) = st.whitelist.as_mut()
                    && let Some(WhitelistAnswer::Text(slot)) = panel.answers.get_mut(idx)
                {
                    let mut tb = std::mem::take(slot);
                    ui::paint_textbox(g, fr, &mut tb, input_style(false), ph, is_foc, hv, fa, caret, None);
                    *slot = tb;
                }
                fy += 60.0;
            }
            FormFieldType::Select => {
                g.text(
                    &label,
                    R::new(cr.x + pad, fy, inner_w, 20.0),
                    left(ts::SMALL_M),
                    TEXT_2,
                );
                fy += 24.0;
                let id = Id::WhitelistOptionField(idx);
                let sel_idx = st
                    .whitelist
                    .as_ref()
                    .and_then(|p| match p.answers.get(idx) {
                        Some(WhitelistAnswer::Select(i)) => Some(*i),
                        _ => None,
                    })
                    .unwrap_or(0);
                let cur_opt = field
                    .options
                    .get(sel_idx)
                    .map(String::as_str)
                    .unwrap_or("Select an option");
                let sr = R::new(cr.x + pad, fy, inner_w.min(420.0), 42.0);
                hit(st, id.clone(), sr);
                let hv = hover(st, &id);
                g.round(sr, 10.0, BG_INSET.mix(BG_SURFACE_HI, hv * 0.5));
                g.round_stroke(sr, 10.0, BORDER.mix(ui::BLUE, hv * 0.5), 1.0);
                g.text(
                    cur_opt,
                    R::new(sr.x + 14.0, sr.y, sr.w - 110.0, sr.h),
                    left(ts::BODY),
                    TEXT,
                );
                g.text(
                    "Click to cycle",
                    R::new(sr.right() - 104.0, sr.y, 90.0, sr.h),
                    ts::SMALL.right(),
                    TEXT_3,
                );
                if focused(st, &id) {
                    g.round_stroke(sr, 10.0, ui::BLUE, 2.0);
                }
                fy += 54.0;
            }
            FormFieldType::Checkbox => {
                let id = Id::WhitelistOptionField(idx);
                let checked = st
                    .whitelist
                    .as_ref()
                    .and_then(|p| match p.answers.get(idx) {
                        Some(WhitelistAnswer::Checkbox(on)) => Some(*on),
                        _ => None,
                    })
                    .unwrap_or(false);
                let rr = R::new(cr.x + pad, fy, inner_w, 36.0);
                hit(st, id.clone(), rr);
                let hv = hover(st, &id);
                let box_r = R::new(rr.x, rr.cy() - 10.0, 20.0, 20.0);
                g.round(
                    box_r,
                    5.0,
                    if checked {
                        GREEN
                    } else {
                        BG_INSET.mix(BG_SURFACE_HI, hv * 0.6)
                    },
                );
                g.round_stroke(
                    box_r,
                    5.0,
                    if checked { GREEN_HI } else { BORDER },
                    1.0,
                );
                if checked {
                    icon(g, Icon::Check, box_r.x + 3.0, box_r.y + 3.0, 14.0, TEXT);
                }
                g.text(
                    &label,
                    R::new(box_r.right() + 12.0, rr.y, inner_w - 36.0, rr.h),
                    left(ts::BODY),
                    TEXT,
                );
                if focused(st, &id) {
                    g.round_stroke(rr, 8.0, ui::BLUE, 2.0);
                }
                fy += 46.0;
            }
        }
    }

    if let Some(ref err) = error {
        g.text(
            err,
            R::new(cr.x + pad, fy, inner_w, 24.0),
            left(ts::SMALL_M),
            DANGER,
        );
        fy += 32.0;
    }

    let sub_lbl = if submitting {
        "Submitting..."
    } else {
        "Submit application"
    };
    let sub_w = (g.measure(sub_lbl, ts::BODY_M, 260.0).0 + 36.0).max(164.0);
    button(
        st,
        g,
        Id::WhitelistSubmit,
        R::new(cr.x + pad, fy + 4.0, sub_w, 42.0),
        sub_lbl,
        None,
        BtnKind::Primary,
    );
    let can_w = (g.measure("Cancel", ts::BODY_M, 140.0).0 + 28.0).max(84.0);
    button(
        st,
        g,
        Id::WhitelistToggleForm,
        R::new(cr.x + pad + sub_w + 10.0, fy + 4.0, can_w, 42.0),
        "Cancel",
        None,
        BtnKind::Ghost,
    );
    Some(cr.bottom())
}

// ------------------------------------------------------------------ direct connect

fn direct(st: &mut State, g: &mut Gfx, y0: f32) -> f32 {
    let (x, w) = content_column(st, 740.0);
    let mut y = y0 + (st.view.h * 0.06).clamp(26.0, 64.0);
    g.text("Direct Connect", R::new(x, y, w, 40.0), left(ts::H1), WHITE);
    y += 42.0;
    g.text(
        "Join any server by its address, or paste an americasm:// invite link.",
        R::new(x, y, w, 24.0),
        left(ts::BODY),
        TEXT_2,
    );
    y += 38.0;

    let cr = R::new(x, y, w, 198.0);
    card(g, cr);
    // Subtle 2px logo-green accent seam along the top of the primary connect card.
    g.round(
        R::new(cr.x + 16.0, cr.y + 1.0, (cr.w - 32.0).max(0.0), 2.0),
        1.0,
        GREEN,
    );
    let pad = 24.0;
    let btn_w = 152.0;
    let field = R::new(
        cr.x + pad,
        cr.y + pad,
        cr.w - pad * 3.0 + 12.0 - btn_w,
        52.0,
    );
    hit_cursor(st, Id::DirectInput, field, Cursor::Text);
    let hv = hover(st, &Id::DirectInput);
    let is_focus = st.focus == Some(Id::DirectInput);
    let fa = st
        .anim
        .to(&Id::DirectInput, 2, if is_focus { 1.0 } else { 0.0 }, 14.0);
    let caret = st.caret_on;
    let mut tb = std::mem::take(&mut st.direct);
    ui::paint_textbox(
        g,
        field,
        &mut tb,
        input_style(true),
        "play.example.com:30120",
        is_focus,
        hv,
        fa,
        caret,
        None,
    );
    st.direct = tb;
    button(
        st,
        g,
        Id::Connect,
        R::new(field.right() + 12.0, field.y, btn_w, field.h),
        "Connect",
        Some(Icon::Play),
        BtnKind::Primary,
    );

    // Live validation + matching known-server lookup.
    let raw = st.direct.text.trim().to_owned();
    let vy = field.bottom() + 12.0;
    let mut matched_entry: Option<HubServerEntry> = None;
    let (msg, c, ic) = if raw.is_empty() {
        ("Example: play.example.com:30120".to_owned(), TEXT_3, None)
    } else {
        match sanitize_direct_connect_addr(&raw) {
            Ok(t) => {
                let addr = t.to_server_addr();
                matched_entry = st.entry(&addr).cloned();
                (
                    format!("Ready to connect to {addr}"),
                    OK,
                    Some(Icon::Check),
                )
            }
            Err(_) => (
                "That address doesn't look right. Use host:port.".to_owned(),
                DANGER,
                Some(Icon::Alert),
            ),
        }
    };
    let mut mx = field.x + 2.0;
    if let Some(ic) = ic {
        icon(g, ic, mx, vy + 3.0, 16.0, c);
        mx += 22.0;
    }
    g.text(&msg, R::new(mx, vy, cr.w - pad * 2.0 - 24.0, 22.0), left(ts::SMALL), c);

    // Performance mode toggle inside the connect card.
    let sep = cr.y + 128.0;
    g.fill(R::new(cr.x + pad, sep, cr.w - pad * 2.0, 1.0), BORDER_SUBTLE);
    let tr = R::new(cr.x + pad, sep + 10.0, cr.w - pad * 2.0, 48.0);
    g.text(
        "Performance mode",
        R::new(tr.x, tr.y + 4.0, tr.w - 80.0, 22.0),
        left(ts::BODY_M),
        TEXT,
    );
    g.text(
        "Uses less memory for smoother frame rates on modest PCs.",
        R::new(tr.x, tr.y + 25.0, tr.w - 80.0, 20.0),
        left(ts::SMALL),
        TEXT_3,
    );
    toggle(st, g, R::new(tr.right() - 44.0, tr.y, 44.0, tr.h));
    y += cr.h + 20.0;

    // Live server status preview when the typed address matches a discovered/known server.
    if let Some(ref e) = matched_entry {
        let pr = R::new(x, y, w, 92.0);
        card(g, pr);
        g.round(
            R::new(pr.x + 1.0, pr.y + 14.0, 3.0, pr.h - 28.0),
            1.5,
            GREEN_HI,
        );
        let ic_r = R::new(pr.x + 18.0, pr.cy() - 24.0, 48.0, 48.0);
        server_icon(st, g, e, ic_r, 11.0);

        let right_w = 148.0;
        let tx = ic_r.right() + 14.0;
        let tw = (pr.right() - right_w - 22.0 - tx).max(100.0);
        g.text(
            "LIVE SERVER PREVIEW",
            R::new(tx, pr.y + 13.0, tw, 15.0),
            left(T::new(10.5, Weight::Semi).track(1.1)),
            GREEN_HI,
        );
        g.text(
            e.display_name(),
            R::new(tx, pr.y + 30.0, tw, 24.0),
            left(ts::LABEL),
            WHITE,
        );
        let sub = server_subtitle(st, e);
        g.text(
            &sub,
            R::new(tx, pr.y + 56.0, tw, 18.0),
            left(T::new(12.5, Weight::Regular)),
            TEXT_2,
        );

        let rx = pr.right() - right_w - 18.0;
        let (pt, pc) = ping_text(e);
        let (pt_w, _) = g.measure(&pt, ts::SMALL_M, 90.0);
        ui::paint_ping_dot(g, rx + right_w - pt_w - 10.0, pr.y + 27.0, e.ping_ms, e.online);
        g.text(
            &pt,
            R::new(rx, pr.y + 18.0, right_w, 18.0),
            ts::SMALL_M.right(),
            pc,
        );
        g.text(
            &format!("{} players", players_text(e)),
            R::new(rx, pr.y + 42.0, right_w, 18.0),
            ts::SMALL_M.right(),
            WHITE,
        );
        if let Some((p, m)) = e.players {
            ui::paint_capacity_bar(g, R::new(rx + 28.0, pr.y + 66.0, right_w - 28.0, 4.5), p, m);
        }
        y += pr.h + 24.0;
    } else {
        y += 12.0;
    }

    g.text(
        "RECENT SERVERS",
        R::new(x, y, w, 20.0),
        left(ts::EYEBROW),
        TEXT_2,
    );
    y += 30.0;
    let recents = st.recents();
    if recents.is_empty() {
        g.text(
            "Servers you join show up here.",
            R::new(x, y, w, 24.0),
            left(ts::BODY),
            TEXT_3,
        );
        return y + 60.0 - y0;
    }
    for (i, e) in recents.iter().enumerate() {
        let rr = R::new(x, y, w, 72.0);
        let rid = Id::Recent(i);
        let hv = st.anim.to(
            &rid,
            0,
            if st.hover.as_ref() == Some(&rid) {
                1.0
            } else {
                0.0
            },
            16.0,
        );
        g.round(rr, 12.0, BG_SURFACE.mix(BG_SURFACE_HI, hv * 0.55));
        g.round_stroke(rr, 12.0, BORDER.mix(GREEN_HI.a(0.55), hv), 1.0);
        g.fill(
            R::new(rr.x + 12.0, rr.y + 1.0, (rr.w - 24.0).max(0.0), 1.0),
            TOP_HIGHLIGHT,
        );
        server_icon(
            st,
            g,
            e,
            R::new(rr.x + 15.0, rr.cy() - 21.0, 42.0, 42.0),
            10.0,
        );
        let tx = rr.x + 70.0;
        let tw = (rr.w - 70.0 - 296.0).max(120.0);
        g.text(
            e.display_name(),
            R::new(tx, rr.y + 14.0, tw, 22.0),
            left(ts::BODY_M),
            WHITE,
        );
        g.text(
            &e.endpoint,
            R::new(tx, rr.y + 38.0, tw, 18.0),
            left(T::new(12.5, Weight::Regular).mono()),
            TEXT_3,
        );

        let players_x = rr.right() - 284.0;
        g.text(
            &players_text(e),
            R::new(players_x, rr.y + 16.0, 74.0, 18.0),
            ts::SMALL_M.right(),
            TEXT,
        );
        if let Some((p, m)) = e.players {
            ui::paint_capacity_bar(g, R::new(players_x + 12.0, rr.y + 42.0, 62.0, 4.0), p, m);
        }

        let (pt, pc) = ping_text(e);
        let (pt_w, _) = g.measure(&pt, ts::SMALL_M, 74.0);
        let ping_right = rr.right() - 122.0;
        ui::paint_ping_dot(g, ping_right - pt_w - 10.0, rr.cy(), e.ping_ms, e.online);
        g.text(
            &pt,
            R::new(ping_right - 74.0, rr.y, 74.0, rr.h),
            ts::SMALL_M.right(),
            pc,
        );

        button(
            st,
            g,
            rid,
            R::new(rr.right() - 104.0, rr.cy() - 18.0, 90.0, 36.0),
            "Rejoin",
            None,
            BtnKind::Secondary,
        );
        y += 80.0;
    }
    y + 30.0 - y0
}

fn toggle(st: &mut State, g: &mut Gfx, r: R) {
    let on = st.series_s;
    toggle_for(st, g, r, Id::SeriesToggle, on);
}

fn toggle_for(st: &mut State, g: &mut Gfx, r: R, id: Id, value: bool) {
    hit(st, id.clone(), r);
    let hv = hover(st, &id);
    let on = st.anim.to(&id, 2, if value { 1.0 } else { 0.0 }, 14.0);
    ui::paint_toggle(g, r, on, hv, focused(st, &id));
}

// ------------------------------------------------------------------ settings

fn settings(st: &mut State, g: &mut Gfx, y0: f32) -> f32 {
    let (x, w) = content_column(st, 860.0);
    let mut y = y0 + 34.0;
    g.text("Settings", R::new(x, y, 300.0, 40.0), left(ts::H1), TEXT);
    let (tw, _) = g.measure("Settings", ts::H1, 400.0);
    let badge = st.preflight.summary_badge();
    let (fg, bg) = if st.preflight.is_checking {
        (ui::BLUE, ui::BLUE.a(0.14))
    } else if st.preflight.all_ready() {
        (OK, OK.a(0.14))
    } else {
        (WARN, WARN.a(0.14))
    };
    let cw = ui::chip(g, &badge, x + tw + 16.0, y + 10.0, fg, bg);
    g.text(
        &format!("Version {VERSION}"),
        R::new(x + tw + cw + 30.0, y + 4.0, 200.0, 34.0),
        left(ts::SMALL),
        TEXT_3,
    );
    y += 64.0;

    let check = |kind: PreflightKind| st.preflight.checks.iter().find(|c| c.kind == kind).cloned();
    let host = check(PreflightKind::HostRuntime);
    let install = check(PreflightKind::InstallFiles);
    let cache = check(PreflightKind::PipelineCache);
    let updates = check(PreflightKind::Updates);

    // Game.
    y = group(g, "Game", x, y, w);
    let folder = st
        .target_dir()
        .map_or_else(|| "Not set up yet".to_owned(), |d| d.display().to_string());
    let rr = R::new(x, y, w, 84.0);
    row_card(g, rr);
    g.text(
        "Launcher folder",
        R::new(rr.x + 22.0, rr.y + 16.0, 220.0, 22.0),
        left(ts::BODY_M),
        TEXT,
    );
    if let Some(h) = &host {
        let (lw, _) = g.measure("Launcher folder", ts::BODY_M, 300.0);
        let (c, b) = if h.tone == PreflightTone::Ready {
            (OK, OK.a(0.14))
        } else {
            (WARN, WARN.a(0.14))
        };
        let label = st
            .preflight
            .host_name
            .clone()
            .map_or_else(|| h.value.clone(), |n| format!("{n} detected"));
        ui::chip(g, &label, rr.x + 22.0 + lw + 12.0, rr.y + 16.0, c, b);
    }
    let bl = button_rtl(
        st,
        g,
        Id::ChangeFolder,
        rr.right() - 20.0,
        rr.cy() - 20.0,
        40.0,
        "Change",
        Some(Icon::Folder),
        BtnKind::Secondary,
    );
    g.text(
        &folder,
        R::new(rr.x + 22.0, rr.y + 44.0, bl - rr.x - 40.0, 22.0),
        left(T::new(13.5, Weight::Regular).mono()),
        TEXT_2,
    );
    y += rr.h + 10.0;

    let rr = R::new(x, y, w, 84.0);
    row_card(g, rr);
    g.text(
        "Game files folder",
        R::new(rr.x + 22.0, rr.y + 16.0, 220.0, 22.0),
        left(ts::BODY_M),
        TEXT,
    );
    let (lw, _) = g.measure("Game files folder", ts::BODY_M, 300.0);
    let (game_chip, game_fg, game_bg, game_sub, game_mono) = match st.game_dir() {
        Some(dir) => ("Found", OK, OK.a(0.14), dir.display().to_string(), true),
        None => (
            "Not set",
            WARN,
            WARN.a(0.14),
            "Select the folder holding game_scarlett_master.exe".to_owned(),
            false,
        ),
    };
    ui::chip(
        g,
        game_chip,
        rr.x + 22.0 + lw + 12.0,
        rr.y + 16.0,
        game_fg,
        game_bg,
    );
    let bl = button_rtl(
        st,
        g,
        Id::ChangeGameFiles,
        rr.right() - 20.0,
        rr.cy() - 20.0,
        40.0,
        "Change",
        Some(Icon::Folder),
        BtnKind::Secondary,
    );
    let game_sub_style = if game_mono {
        left(T::new(13.5, Weight::Regular).mono())
    } else {
        left(ts::SMALL)
    };
    g.text(
        &game_sub,
        R::new(rr.x + 22.0, rr.y + 44.0, bl - rr.x - 40.0, 22.0),
        game_sub_style,
        TEXT_2,
    );
    y += rr.h + 10.0;

    let rr = R::new(x, y, w, 84.0);
    row_card(g, rr);
    row_text(
        g,
        rr,
        "Performance mode",
        "Uses less memory for smoother frame rates on modest PCs.",
        100.0,
    );
    toggle(st, g, R::new(rr.right() - 66.0, rr.y, 44.0, rr.h));
    y += rr.h + 30.0;

    // Install.
    y = group(g, "Install & updates", x, y, w);
    let rr = R::new(x, y, w, 84.0);
    row_card(g, rr);
    let bl = button_rtl(
        st,
        g,
        Id::Repair,
        rr.right() - 20.0,
        rr.cy() - 20.0,
        40.0,
        "Verify & repair",
        Some(Icon::Shield),
        BtnKind::Primary,
    );
    let bl = button_rtl(
        st,
        g,
        Id::Recheck,
        bl - 10.0,
        rr.cy() - 20.0,
        40.0,
        "Re-check",
        None,
        BtnKind::Secondary,
    );
    let sub = install
        .as_ref()
        .map_or_else(|| "Checking…".to_owned(), |c| c.detail.clone());
    row_text(
        g,
        rr,
        "AmericasM client files",
        &sub,
        rr.right() - bl + 10.0,
    );
    y += rr.h + 10.0;
    for (title, c) in [("Automatic updates", updates), ("Streaming cache", cache)] {
        let rr = R::new(x, y, w, 76.0);
        row_card(g, rr);
        let (value, detail, tone) = c.map_or(
            ("Checking…".to_owned(), String::new(), PreflightTone::Info),
            |c| (c.value, c.detail, c.tone),
        );
        let (fc, bc) = match tone {
            PreflightTone::Ready => (OK, OK.a(0.14)),
            PreflightTone::Warn => (WARN, WARN.a(0.14)),
            PreflightTone::Info => (ui::BLUE, ui::BLUE.a(0.14)),
        };
        let (vw, _) = g.measure(&value, T::new(12.0, Weight::Semi), 400.0);
        ui::chip(
            g,
            &value,
            rr.right() - 22.0 - vw - 18.0,
            rr.cy() - 11.0,
            fc,
            bc,
        );
        row_text(g, rr, title, &detail, vw + 60.0);
        y += rr.h + 10.0;
    }
    let rr = R::new(x, y, w, 84.0);
    row_card(g, rr);
    row_text(
        g,
        rr,
        "Experimental builds",
        "Get new fixes and features before the next release. They may be less stable.",
        100.0,
    );
    let on = st.experimental;
    toggle_for(st, g, R::new(rr.right() - 66.0, rr.y, 44.0, rr.h), Id::ExperimentalToggle, on);
    y += rr.h + 10.0;
    y += 20.0;

    // Player.
    y = group(g, "Player ID", x, y, w);
    let rr = R::new(x, y, w, 84.0);
    row_card(g, rr);
    let bl = button_rtl(
        st,
        g,
        Id::RestoreIdentity,
        rr.right() - 20.0,
        rr.cy() - 20.0,
        40.0,
        "Restore",
        None,
        BtnKind::Secondary,
    );
    let bl = button_rtl(
        st,
        g,
        Id::BackupIdentity,
        bl - 10.0,
        rr.cy() - 20.0,
        40.0,
        "Back up",
        Some(Icon::Download),
        BtnKind::Secondary,
    );
    row_text(
        g,
        rr,
        "Player identity",
        "Back up your private player ID so your characters follow you to a new PC.",
        rr.right() - bl + 10.0,
    );
    y += rr.h + 30.0;

    // Help.
    y = group(g, "Help", x, y, w);
    let rr = R::new(x, y, w, 84.0);
    row_card(g, rr);
    row_text(
        g,
        rr,
        "Send anonymous bug reports",
        "Crashes and broken scripts, natives or in-game pages are sent without your name, IP or player ID.",
        100.0,
    );
    let on = st.bug_consent == americasm_installer::bug_report::Consent::Yes;
    toggle_for(st, g, R::new(rr.right() - 66.0, rr.y, 44.0, rr.h), Id::BugReportsToggle, on);
    y += rr.h + 10.0;
    let rr = R::new(x, y, w, 84.0);
    row_card(g, rr);
    let bl = button_rtl(
        st,
        g,
        Id::ExportCrash,
        rr.right() - 20.0,
        rr.cy() - 20.0,
        40.0,
        "Export report",
        Some(Icon::FileText),
        BtnKind::Secondary,
    );
    let bl = button_rtl(
        st,
        g,
        Id::OpenLogs,
        bl - 10.0,
        rr.cy() - 20.0,
        40.0,
        "Open logs",
        Some(Icon::Folder),
        BtnKind::Secondary,
    );
    row_text(
        g,
        rr,
        "Logs & crash reports",
        "Open the log folder, or save a report without personal details for support.",
        rr.right() - bl + 10.0,
    );
    y += rr.h + 10.0;
    let rr = R::new(x, y, w, 84.0);
    row_card(g, rr);
    let bl = button_rtl(
        st,
        g,
        Id::ShowSetupGuide,
        rr.right() - 20.0,
        rr.cy() - 20.0,
        40.0,
        "Setup guide",
        Some(Icon::Check),
        BtnKind::Secondary,
    );
    row_text(
        g,
        rr,
        "Setup guide",
        "Re-open the 3-step setup checklist on the Home screen.",
        rr.right() - bl + 10.0,
    );
    y += rr.h + 28.0;
    g.text(
        "Singleplayer saves are never touched by AmericasM. Multiplayer data lives in its own folder.",
        R::new(x, y, w, 22.0),
        left(ts::SMALL),
        TEXT_3,
    );
    y + 60.0 - y0
}

fn group(g: &mut Gfx, title: &str, x: f32, y: f32, w: f32) -> f32 {
    g.text(
        &title.to_uppercase(),
        R::new(x + 2.0, y, w, 20.0),
        left(ts::EYEBROW),
        TEXT_3,
    );
    y + 30.0
}

fn row_card(g: &mut Gfx, r: R) {
    g.round(r, 12.0, BG_SURFACE);
    g.round_stroke(r, 12.0, BORDER, 1.0);
    g.fill(
        R::new(r.x + 12.0, r.y + 1.0, (r.w - 24.0).max(0.0), 1.0),
        TOP_HIGHLIGHT,
    );
}

fn row_text(g: &mut Gfx, r: R, title: &str, sub: &str, right_reserved: f32) {
    let w = (r.w - 44.0 - right_reserved).max(120.0);
    let has_sub = !sub.is_empty();
    let ty = if has_sub {
        r.y + r.h / 2.0 - 22.0
    } else {
        r.cy() - 11.0
    };
    g.text(
        title,
        R::new(r.x + 22.0, ty, w, 22.0),
        left(ts::BODY_M),
        TEXT,
    );
    if has_sub {
        g.text(
            sub,
            R::new(r.x + 22.0, ty + 24.0, w, 20.0),
            left(ts::SMALL),
            TEXT_3,
        );
    }
}

// ------------------------------------------------------------------ toasts

fn toasts(st: &mut State, g: &mut Gfx) {
    if st.toasts.is_empty() {
        return;
    }
    let now = Instant::now();
    let (w, h) = st.size;
    let tw = 420.0f32.min(w - 48.0);
    let mut y = h - 24.0;
    let list: Vec<_> = st
        .toasts
        .iter()
        .map(|t| (t.text.clone(), t.kind, t.born, t.closing))
        .collect();
    for (text, kind, born, closing) in list.into_iter().rev() {
        let open = ease_out(now.duration_since(born).as_secs_f32() / 0.28);
        let close = closing.map_or(0.0, |c| {
            (now.duration_since(c).as_secs_f32() / 0.25).min(1.0)
        });
        let vis = open * (1.0 - close);
        if open < 1.0 || closing.is_some() {
            st.anim.busy = true;
        }
        let th = g.measure(&text, ts::BODY.wrap(1.45), tw - 92.0).1 + 32.0;
        let th = th.max(58.0);
        let r = R::new(w - tw - 24.0, y - th + (1.0 - vis) * 18.0, tw, th);
        let old = g.alpha;
        g.alpha = vis;
        g.shadow(r, 12.0, 0.9, 14.0);
        g.round(r, 12.0, BG_SURFACE_HI);
        g.round_stroke(r, 12.0, BORDER, 1.0);
        g.fill(
            R::new(r.x + 12.0, r.y + 1.0, (r.w - 24.0).max(0.0), 1.0),
            TOP_HIGHLIGHT,
        );
        let (c, ic) = match kind {
            ToastKind::Success => (OK, Icon::Check),
            ToastKind::Error => (DANGER, Icon::Alert),
            ToastKind::Info => (ui::BLUE, Icon::Bell),
        };
        g.round(R::new(r.x, r.y + 12.0, 3.0, r.h - 24.0), 1.5, c);
        icon(g, ic, r.x + 18.0, r.y + 18.0, 20.0, c);
        g.text(
            &text,
            R::new(r.x + 50.0, r.y + 16.0, r.w - 92.0, r.h - 24.0),
            ts::BODY.wrap(1.45),
            TEXT,
        );
        let cr = R::new(r.right() - 38.0, r.y + 12.0, 28.0, 28.0);
        if vis > 0.5 {
            hit(st, Id::ToastClose, cr);
        }
        let hv = hover(st, &Id::ToastClose);
        icon(
            g,
            Icon::Close,
            cr.x + 6.0,
            cr.y + 6.0,
            16.0,
            TEXT_3.mix(TEXT, hv),
        );
        g.alpha = old;
        y = r.y - 10.0;
    }
    let _ = Duration::ZERO;
}

/// Greetings shown as the home headline, the same as in game.
const GREETINGS: &[&str] = &[
    "Welcome.",
    "Hi.",
    "Hey there.",
    "Welcome back.",
    "Good to see you.",
    "Hello.",
];

/// Greeting for the time of day: morning 05-12, afternoon 12-18, evening otherwise.
const fn time_greeting(hour: u8) -> &'static str {
    match hour {
        5..=11 => "Good morning.",
        12..=17 => "Good afternoon.",
        _ => "Good evening.",
    }
}

fn local_hour() -> u8 {
    let mut st = windows_sys::Win32::Foundation::SYSTEMTIME {
        wYear: 0,
        wMonth: 0,
        wDayOfWeek: 0,
        wDay: 0,
        wHour: 0,
        wMinute: 0,
        wSecond: 0,
        wMilliseconds: 0,
    };
    // SAFETY: GetLocalTime only writes the SYSTEMTIME it is given.
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&raw mut st) };
    st.wHour as u8
}

/// Home headline: picked at random once per launcher start, then fixed until it closes.
fn greeting() -> &'static str {
    static PICK: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    PICK.get_or_init(|| {
        if cfg!(test) {
            return GREETINGS[0];
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        // Mix the clock so neighbouring starts don't land on neighbouring greetings.
        let mut x = nanos ^ u64::from(std::process::id()).rotate_left(32);
        x ^= x >> 33;
        x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
        x ^= x >> 33;
        let index = (x % (GREETINGS.len() as u64 + 1)) as usize;
        GREETINGS
            .get(index)
            .copied()
            .unwrap_or_else(|| time_greeting(local_hour()))
    })
}

#[cfg(test)]
mod server_row_layout_tests {
    use super::*;

    fn inside(outer: R, inner: R) -> bool {
        inner.x >= outer.x - 0.01
            && inner.right() <= outer.right() + 0.01
            && inner.y >= outer.y - 0.01
            && inner.bottom() <= outer.bottom() + 0.01
    }

    #[test]
    fn columns_run_left_to_right_without_overlap_at_every_width() {
        for w in [
            320.0_f32, 480.0, 599.0, 600.0, 760.0, 879.0, 880.0, 1100.0, 1440.0,
        ] {
            let rr = R::new(40.0, 100.0, w, server_row_height(w));
            let c = server_row_columns(rr, 80.0);
            let mut boxes: Vec<R> = Vec::new();
            boxes.extend(c.rank);
            boxes.extend([c.icon, c.text, c.players]);
            boxes.extend(c.join);
            boxes.push(c.star);
            for b in &boxes {
                assert!(inside(rr, *b), "{b:?} leaves the {w}px row");
            }
            for pair in boxes.windows(2) {
                assert!(
                    pair[0].right() <= pair[1].x + 0.01,
                    "{:?} overlaps {:?} at {w}px",
                    pair[0],
                    pair[1]
                );
            }
        }
    }

    #[test]
    fn narrow_rows_drop_rank_tags_and_join_like_the_website() {
        let wide = server_row_columns(R::new(0.0, 0.0, 1100.0, 88.0), 80.0);
        assert!(wide.rank.is_some() && wide.join.is_some() && wide.tags);
        assert!(
            wide.text.w >= 400.0,
            "wide rows give the name block the space"
        );

        let mid = server_row_columns(R::new(0.0, 0.0, 700.0, 88.0), 80.0);
        assert!(mid.rank.is_none() && mid.join.is_some() && mid.tags);

        let narrow = server_row_columns(R::new(0.0, 0.0, 420.0, 72.0), 80.0);
        assert!(narrow.rank.is_none() && narrow.join.is_none() && !narrow.tags);
        assert_eq!(server_row_height(420.0), 72.0);
        assert_eq!(server_row_height(700.0), 88.0);
    }
}

#[cfg(test)]
mod server_page_layout_tests {
    use super::*;
    use americasm_installer::hub::server_detail::{ServerDetail, ServerResource};

    fn overlaps(a: R, b: R) -> bool {
        a.x < b.right() - 0.01
            && b.x < a.right() - 0.01
            && a.y < b.bottom() - 0.01
            && b.y < a.bottom() - 0.01
    }

    #[test]
    fn frame_keeps_main_and_sidebar_apart_and_stacks_when_narrow() {
        for view_w in [600.0_f32, 760.0, 900.0, 1060.0, 1400.0, 1700.0] {
            let view = R::new(220.0, 56.0, view_w, 744.0);
            let (x, w) = content_column_in(view.x, view.w, MAX_W);
            let f = detail_frame(view, x, w, view.y);
            assert!(f.icon.y < f.banner.bottom() && f.icon.bottom() > f.banner.bottom());
            assert!(f.text.0 >= f.main.0 && f.text.0 + f.text.1 <= f.main.0 + f.main.1 + 0.01);
            assert!(f.main.0 + f.main.1 <= x + w + 0.01 && f.side.0 + f.side.1 <= x + w + 0.01);
            if f.stacked {
                assert_eq!(
                    f.side,
                    (x, w),
                    "{view_w}px stacks the sidebar under the main column"
                );
            } else {
                assert!(
                    f.main.0 + f.main.1 + DETAIL_COL_GAP <= f.side.0 + 0.01,
                    "main column runs into the sidebar at {view_w}px"
                );
            }
        }
    }

    #[test]
    fn action_buttons_wrap_inside_the_column_without_overlap() {
        let widths = [160.0, 150.0, 130.0, 120.0, 150.0];
        for max_w in [300.0_f32, 480.0, 576.0, 900.0] {
            let rects = action_row(10.0, 100.0, max_w, &widths, 42.0, 10.0);
            for (i, a) in rects.iter().enumerate() {
                assert!(
                    a.x >= 10.0 && a.right() <= 10.0 + max_w + 0.01,
                    "{a:?} at {max_w}"
                );
                for b in &rects[i + 1..] {
                    assert!(!overlaps(*a, *b), "{a:?} overlaps {b:?} at {max_w}");
                }
            }
        }
    }

    #[test]
    fn flow_and_grid_stay_inside_their_width() {
        let (pos, h) = flow_layout(&[80.0, 120.0, 60.0, 200.0], 220.0, 6.0, 30.0);
        assert_eq!(pos, vec![(0.0, 0.0), (86.0, 0.0), (0.0, 30.0), (0.0, 60.0)]);
        assert_eq!(h, 84.0);
        assert_eq!(flow_layout(&[], 220.0, 6.0, 30.0).1, 0.0);
        let (cols, cell) = grid_cells(700.0, PLAYER_CELL_MIN_W, 6.0);
        assert_eq!(cols, 4);
        assert!(cell >= PLAYER_CELL_MIN_W && cols as f32 * cell + 3.0 * 6.0 <= 700.01);
        assert_eq!(grid_cells(100.0, PLAYER_CELL_MIN_W, 6.0).0, 1);
    }

    fn ready(players: Vec<&str>, privacy: bool) -> ServerInfoState {
        ServerInfoState::Ready(Box::new(ServerDetail {
            online: true,
            last_seen_unix: 100,
            peak_24h: Some(9),
            profile: None,
            player_privacy: privacy,
            player_status: PlayerListStatus::Synced,
            players: players.into_iter().map(str::to_owned).collect(),
            resource_status: ResourceListStatus::Synced,
            resources: vec![
                ServerResource {
                    name: "chat".to_owned(),
                    started: true,
                },
                ServerResource {
                    name: "jobs".to_owned(),
                    started: false,
                },
            ],
            synced_unix: Some(100),
        }))
    }

    #[test]
    fn sections_show_real_lists_or_say_why_they_are_empty() {
        let e = HubServerEntry {
            players: Some((2, 64)),
            online: Some(true),
            ..Default::default()
        };
        let p = players_section(Some(&ready(vec!["Ava", "Ben"], false)), &e);
        assert_eq!(p.names, ["Ava", "Ben"]);
        assert_eq!(p.note, None);
        assert_eq!(p.count.as_deref(), Some("2/64"));
        let hidden = players_section(Some(&ready(vec!["Player"], true)), &e);
        assert!(hidden.anonymous);
        assert_eq!(
            hidden.note.as_deref(),
            Some("This server hides player names.")
        );
        let not_listed = players_section(Some(&ServerInfoState::NotListed), &e);
        assert!(not_listed.names.is_empty());
        assert_eq!(
            not_listed.note.as_deref(),
            Some("Player list not shared by this server.")
        );

        let r = resources_section(Some(&ready(vec![], false)), 130);
        // Only running resources are shown and counted.
        assert_eq!(r.items, [("chat".to_owned(), true)]);
        assert_eq!(r.note.as_deref(), Some("1 running · synced just now"));
        assert_eq!(r.count.as_deref(), Some("1"));
        let loading = resources_section(Some(&ServerInfoState::Loading), 0);
        assert!(loading.items.is_empty() && loading.count.is_none());
        assert_eq!(
            resources_section(Some(&ServerInfoState::NotListed), 0)
                .note
                .as_deref(),
            Some("Resource list not shared by this server.")
        );
    }
}
