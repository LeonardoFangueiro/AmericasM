//! Performance, interaction, and offline 1080p PNG screenshot tests for the in-game
//! Startup Browser, Server List + Slide-Over Inspector Drawer, Direct Connect, and Loading Screen.

use std::path::PathBuf;
use std::time::Instant;

use americasm_proto::{ServerListing, ServerProfile};

use super::hero_art::{hero_source, write_rgba_png};
use super::*;

fn sample_showcase_servers() -> Vec<ServerListing> {
    vec![
        ServerListing {
            server_id: "srv-harbor-rp".to_owned(),
            name: "Harbor City RP".to_owned(),
            endpoint: "harbor.americasm.example:30120".to_owned(),
            profile: ServerProfile::High,
            players: 142,
            max_players: 200,
            tags: vec![
                "roleplay".to_owned(),
                "whitelisted".to_owned(),
                "voice".to_owned(),
                "economy".to_owned(),
            ],
            last_seen_unix: 1_765_600_000,
            icon_url: None,
            banner_url: None,
            description: Some(
                "Grounded serious roleplay across the bay with player-run businesses, active emergency departments, custom housing, and 3D proximity voice."
                    .to_owned(),
            ),
            website: Some("https://harborcity.example".to_owned()),
            discord: Some("discord.gg/harborcity".to_owned()),
        },
        ServerListing {
            server_id: "srv-coastline-drift".to_owned(),
            name: "Coastline Drift & Freeroam".to_owned(),
            endpoint: "drift.americasm.example:30120".to_owned(),
            profile: ServerProfile::Standard,
            players: 58,
            max_players: 64,
            tags: vec![
                "freeroam".to_owned(),
                "drift".to_owned(),
                "car-meets".to_owned(),
            ],
            last_seen_unix: 1_765_600_000,
            icon_url: None,
            banner_url: None,
            description: Some(
                "Open-world tandem drifting, custom tuning presets, timed touge leaderboards, and nightly beachfront meets."
                    .to_owned(),
            ),
            website: Some("https://coastlinedrift.example".to_owned()),
            discord: Some("discord.gg/coastdrift".to_owned()),
        },
        ServerListing {
            server_id: "srv-bayview-ems".to_owned(),
            name: "Bayview Metro Roleplay".to_owned(),
            endpoint: "bayview.americasm.example:30120".to_owned(),
            profile: ServerProfile::High,
            players: 96,
            max_players: 128,
            tags: vec!["roleplay".to_owned(), "serious-rp".to_owned(), "voice".to_owned()],
            last_seen_unix: 1_765_600_000,
            icon_url: None,
            banner_url: None,
            description: Some(
                "Balanced civilian and municipal roleplay with handcrafted districts and seasonal story arcs."
                    .to_owned(),
            ),
            website: None,
            discord: Some("discord.gg/bayviewrp".to_owned()),
        },
        ServerListing {
            server_id: "srv-causeway-race".to_owned(),
            name: "Causeway Circuit Racing".to_owned(),
            endpoint: "race.americasm.example:30120".to_owned(),
            profile: ServerProfile::Standard,
            players: 29,
            max_players: 48,
            tags: vec!["racing".to_owned(), "drift".to_owned(), "freeroam".to_owned()],
            last_seen_unix: 1_765_600_000,
            icon_url: None,
            banner_url: None,
            description: Some(
                "Clean competitive street circuits, ghost time trials, and ranked weekend championships."
                    .to_owned(),
            ),
            website: None,
            discord: None,
        },
        ServerListing {
            server_id: "srv-midnight-eu".to_owned(),
            name: "Midnight Cruisers EU".to_owned(),
            endpoint: "eu.cruisers.example:30120".to_owned(),
            profile: ServerProfile::Standard,
            players: 61,
            max_players: 64,
            tags: vec!["freeroam".to_owned(), "cruising".to_owned()],
            last_seen_unix: 1_765_600_000,
            icon_url: None,
            banner_url: None,
            description: Some("European highway cruising, convoys, and chill free-drive lobbies.".to_owned()),
            website: None,
            discord: None,
        },
        ServerListing {
            server_id: "srv-lan-dev".to_owned(),
            name: "[LAN] Local Dev Sandbox".to_owned(),
            endpoint: "192.168.1.24:30120".to_owned(),
            profile: ServerProfile::Standard,
            players: 3,
            max_players: 16,
            tags: vec!["lan".to_owned(), "sandbox".to_owned()],
            last_seen_unix: 1_765_600_000,
            icon_url: None,
            banner_url: None,
            description: Some("Local network development instance.".to_owned()),
            website: None,
            discord: None,
        },
    ]
}

fn populated_showcase_ui() -> StandaloneOverlayUi {
    let mut ui = StandaloneOverlayUi::new("https://directory.americasm.example/v1/servers");
    ui.servers = sample_showcase_servers();
    ui.server_pings
        .insert("harbor.americasm.example:30120".to_owned(), 24);
    ui.server_pings
        .insert("drift.americasm.example:30120".to_owned(), 38);
    ui.server_pings
        .insert("bayview.americasm.example:30120".to_owned(), 49);
    ui.server_pings
        .insert("race.americasm.example:30120".to_owned(), 76);
    ui.server_pings
        .insert("eu.cruisers.example:30120".to_owned(), 148);
    ui.server_pings
        .insert("192.168.1.24:30120".to_owned(), 4);
    ui.record_recent_server(
        "drift.americasm.example:30120",
        "Coastline Drift & Freeroam",
        ServerProfile::Standard,
    );
    ui.record_recent_server(
        "harbor.americasm.example:30120",
        "Harbor City RP",
        ServerProfile::High,
    );
    let _ = ui.browser_store.toggle_favorite(
        "harbor.americasm.example:30120",
        "Harbor City RP",
        ServerProfile::High,
    );
    let _ = ui.browser_store.toggle_favorite(
        "drift.americasm.example:30120",
        "Coastline Drift & Freeroam",
        ServerProfile::Standard,
    );
    ui.favorites = ui.browser_store.favorite_endpoints();
    ui
}

fn replay_upload(gpu_tex: &mut [u8], canvas: &mut OverlayCanvas) -> u64 {
    let rects = canvas.pending_upload_rects();
    let area = rects.area();
    let stride = canvas.phys_width as usize * 4;
    for r in rects.as_slice() {
        for row in r.y0 as usize..r.y1 as usize {
            let a = row * stride + r.x0 as usize * 4;
            let b = row * stride + r.x1 as usize * 4;
            gpu_tex[a..b].copy_from_slice(&canvas.pixels[a..b]);
        }
    }
    canvas.ack_upload();
    area
}

#[test]
fn hero_art_decodes_high_color_jpeg_on_windows() {
    let src = hero_source();
    #[cfg(windows)]
    {
        assert_eq!(src.width, 1859);
        assert_eq!(src.height, 846);
        let mut unique_rgb = std::collections::HashSet::new();
        for px in src.rgba.chunks_exact(4).step_by(31) {
            unique_rgb.insert((px[0], px[1], px[2]));
            if unique_rgb.len() > 1000 {
                break;
            }
        }
        assert!(
            unique_rgb.len() > 1000,
            "decoded hero.jpg must be true high-color RGB (not 256-color pal8)"
        );
    }
    assert_eq!(src.rgba.len(), (src.width as usize) * (src.height as usize) * 4);
}

#[test]
fn opaque_hover_uploads_small_dirty_fraction_at_4k() {
    let mut ui = populated_showcase_ui();
    ui.accessibility.reduced_motion = true;
    let mut canvas = OverlayCanvas::new(1920, 1080);
    canvas.resize_physical(3840, 2160);
    let hud = InWorldHudSnapshot::default();
    let mut gpu_tex = vec![0u8; 3840 * 2160 * 4];

    // Frame 1: initial full upload.
    assert!(ui.render_if_dirty(&mut canvas, &hud, true));
    let full_area = canvas.full_rect().area();
    let first_upload = replay_upload(&mut gpu_tex, &mut canvas);
    assert_eq!(first_upload, full_area);
    assert_eq!(gpu_tex, canvas.pixels);

    // Frame 2: hover Refresh button -> only localized dirty box uploaded, NOT 33 MB full screen!
    let ref_rect = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| (a == HitAction::ClickRefresh).then_some(r))
        .expect("Refresh button hit rect");
    ui.on_mouse_move(ref_rect.x + 8, ref_rect.y + 8);
    assert!(ui.render_if_dirty(&mut canvas, &hud, false));
    let hover_upload = replay_upload(&mut gpu_tex, &mut canvas);
    assert!(
        hover_upload * 20 < full_area,
        "hover upload at 4K must stay <5% of canvas (got {hover_upload} / {full_area})"
    );
    assert_eq!(
        gpu_tex, canvas.pixels,
        "partial opaque diff upload must keep 4K GPU texture bit-identical"
    );

    // Frame 3: idle -> 0 raster, 0 upload.
    assert!(!ui.render_if_dirty(&mut canvas, &hud, false));
    assert_eq!(canvas.pending_upload_rects().area(), 0);
}

#[test]
fn loading_progress_tick_uploads_only_changed_region_at_4k() {
    let mut ui = populated_showcase_ui();
    ui.accessibility.reduced_motion = true;
    ui.begin_loading("harbor.americasm.example:30120", "Harbor City RP");
    ui.set_loading_resource_progress(6, 18);

    let mut canvas = OverlayCanvas::new(1920, 1080);
    canvas.resize_physical(3840, 2160);
    let hud = InWorldHudSnapshot::default();
    let mut gpu_tex = vec![0u8; 3840 * 2160 * 4];

    assert!(ui.render_if_dirty(&mut canvas, &hud, true));
    let full_area = canvas.full_rect().area();
    let _ = replay_upload(&mut gpu_tex, &mut canvas);
    assert_eq!(gpu_tex, canvas.pixels);

    // Advance resource sync from 6/18 to 12/18: hero backdrop stays untouched, only bar/text uploads.
    ui.set_loading_resource_progress(12, 18);
    assert!(ui.render_if_dirty(&mut canvas, &hud, false));
    let tick_upload = replay_upload(&mut gpu_tex, &mut canvas);
    assert!(
        tick_upload * 4 < full_area,
        "loading progress tick at 4K must stay <25% of canvas (got {tick_upload} / {full_area})"
    );
    assert_eq!(gpu_tex, canvas.pixels);
}

#[test]
fn server_inspector_drawer_sort_and_tag_filters_work_cleanly() {
    let mut ui = populated_showcase_ui();
    // No slide-in: the Join button must be where it was when the drawer opened the first time,
    // however long the renders below take.
    ui.accessibility.reduced_motion = true;
    ui.browser_view = BrowserView::ServerList;
    let mut canvas = OverlayCanvas::new(1920, 1080);
    let hud = InWorldHudSnapshot::default();
    let t0 = Instant::now();

    ui.render(&mut canvas, &hud);
    assert!(!ui.server_drawer_open);

    // Click row 0 -> opens slide-over Server Inspector Drawer.
    let row0 = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| (a == HitAction::SelectServerRow(0)).then_some(r))
        .expect("server row 0");
    assert_eq!(ui.on_left_click(row0.x + 12, row0.y + 12, t0), None);
    assert!(ui.server_drawer_open);
    assert_eq!(ui.selected_row, Some(0));

    // Render with drawer open -> exposes CloseServerDrawer, CopySelectedEndpoint, and ConnectServerRow(0).
    ui.render(&mut canvas, &hud);
    assert!(
        ui.hit_rects
            .iter()
            .any(|&(_, a)| a == HitAction::CloseServerDrawer)
    );
    assert!(
        ui.hit_rects
            .iter()
            .any(|&(_, a)| a == HitAction::CopySelectedEndpoint)
    );
    let join_rect = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| (a == HitAction::ConnectServerRow(0)).then_some(r))
        .expect("drawer JOIN SERVER button");

    // Sort by Ping puts LAN server (4ms) first.
    ui.browser_sort = BrowserSort::Ping;
    let by_ping = ui.visible_servers();
    assert_eq!(by_ping[0].endpoint, "192.168.1.24:30120");

    // Tag filter Drift retains only drift/racing servers.
    ui.browser_sort = BrowserSort::Players;
    ui.browser_tag_filter = BrowserTagFilter::Drift;
    let drift_only = ui.visible_servers();
    assert_eq!(drift_only.len(), 2);
    ui.browser_tag_filter = BrowserTagFilter::All;

    // Escape closes drawer without closing StartupBrowser.
    assert_eq!(ui.on_escape(), None);
    assert!(!ui.server_drawer_open);

    // Clicking Join emits Connect command.
    ui.server_drawer_open = true;
    ui.render(&mut canvas, &hud);
    let cmd = ui.on_left_click(join_rect.x + 10, join_rect.y + 10, t0);
    assert!(matches!(cmd, Some(OverlayCommand::Connect { .. })));
}

#[test]
#[ignore = "writes 1080p PNG screenshots; run with --ignored"]
fn render_browser_shots() {
    let out_dir = std::env::var("OVERLAY_SHOTS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("americasm-overlay-shots"));
    std::fs::create_dir_all(&out_dir).expect("create OVERLAY_SHOTS directory");

    let hud = InWorldHudSnapshot::default();
    let mut canvas = OverlayCanvas::new(1920, 1080);

    // 1. startup_home.png (measure cold + warm cached hero frame)
    let mut ui = populated_showcase_ui();
    ui.accessibility.reduced_motion = true;
    let t_home_cold = Instant::now();
    ui.render(&mut canvas, &hud);
    let home_cold_ms = t_home_cold.elapsed().as_secs_f64() * 1000.0;
    let t_home_warm = Instant::now();
    ui.render(&mut canvas, &hud);
    let home_ms = t_home_warm.elapsed().as_secs_f64() * 1000.0;
    write_rgba_png(&out_dir.join("startup_home.png"), 1920, 1080, &canvas.pixels)
        .expect("write startup_home.png");

    // 2. startup_servers_drawer.png (Server List + right slide-over Inspector Drawer open)
    ui.browser_view = BrowserView::ServerList;
    ui.selected_row = Some(0);
    ui.server_drawer_open = true;
    let t_srv = Instant::now();
    ui.render(&mut canvas, &hud);
    let srv_ms = t_srv.elapsed().as_secs_f64() * 1000.0;
    write_rgba_png(
        &out_dir.join("startup_servers_drawer.png"),
        1920,
        1080,
        &canvas.pixels,
    )
    .expect("write startup_servers_drawer.png");

    // 3. startup_direct.png (Direct Connect view with live UDP ping preview & recent servers)
    ui.browser_view = BrowserView::DirectConnect;
    ui.server_drawer_open = false;
    ui.direct_connect = "harbor.americasm.example:30120".to_owned();
    ui.direct_connect_focused = true;
    ui.direct_ping_ms = Some(24);
    ui.direct_ping_status = Some("24 ms · Server reachable".to_owned());
    let t_dc = Instant::now();
    ui.render(&mut canvas, &hud);
    let dc_ms = t_dc.elapsed().as_secs_f64() * 1000.0;
    write_rgba_png(&out_dir.join("startup_direct.png"), 1920, 1080, &canvas.pixels)
        .expect("write startup_direct.png");

    // 4. loading_screen.png (Loading screen at ~65% progress with server rules & tips)
    ui.begin_loading("harbor.americasm.example:30120", "Harbor City RP");
    ui.set_loading_resource_progress(13, 18); // 26 + (13*54/18) = 65%
    ui.set_loading_theme(Some(LoadingScreenTheme {
        enabled: true,
        title: "Harbor City RP".to_owned(),
        subtitle: "200-Slot Serious Roleplay · 3D Proximity Voice · Custom Economy".to_owned(),
        accent_rgba: COL_ACCENT_BRAND,
        bg_rgba: COL_BG_APP,
        discord_url: "discord.gg/harborcity".to_owned(),
        website_url: "harborcity.example".to_owned(),
        tips: vec![
            "Press N to speak on 3D proximity voice, or hold Z to inspect the live player roster."
                .to_owned(),
        ],
        rules: vec![
            "Stay in character at all times and value your character's life.".to_owned(),
            "Zero random hostility — initiate meaningful roleplay before conflict.".to_owned(),
            "Respect fellow players and staff decisions in-world and on Discord.".to_owned(),
            "Use F8 console or /report for technical issues or rule questions.".to_owned(),
        ],
    }));
    let t_load_cold = Instant::now();
    ui.render(&mut canvas, &hud);
    let load_cold_ms = t_load_cold.elapsed().as_secs_f64() * 1000.0;
    let t_load_warm = Instant::now();
    ui.render(&mut canvas, &hud);
    let load_ms = t_load_warm.elapsed().as_secs_f64() * 1000.0;
    write_rgba_png(
        &out_dir.join("loading_screen.png"),
        1920,
        1080,
        &canvas.pixels,
    )
    .expect("write loading_screen.png");

    // 5. loading_stream_consent.png (the question about the server's own game files)
    let plain = canvas.pixels.clone();
    ui.set_loading_stream_consent(Some(crate::stream_consent::Prompt {
        files: 42,
        bytes: 180 * 1024 * 1024,
    }));
    ui.render(&mut canvas, &hud);
    assert!(plain != canvas.pixels, "the question must be drawn");
    write_rgba_png(
        &out_dir.join("loading_stream_consent.png"),
        1920,
        1080,
        &canvas.pixels,
    )
    .expect("write loading_stream_consent.png");
    ui.set_loading_stream_consent(None);

    // 6. loading_stream_restart.png (another server's own files are still loaded)
    ui.set_loading_stream_restart(Some("Harbor City Roleplay".to_owned()));
    ui.set_loading_stream_consent(Some(crate::stream_consent::Prompt { files: 3, bytes: 1024 }));
    ui.render(&mut canvas, &hud);
    assert!(plain != canvas.pixels, "the restart notice must be drawn");
    write_rgba_png(
        &out_dir.join("loading_stream_restart.png"),
        1920,
        1080,
        &canvas.pixels,
    )
    .expect("write loading_stream_restart.png");
    ui.set_loading_stream_restart(None);
    ui.set_loading_stream_consent(None);

    eprintln!(
        "OVERLAY_SHOTS rendered to {} (home_cold={home_cold_ms:.2}ms home_warm={home_ms:.2}ms servers={srv_ms:.2}ms direct={dc_ms:.2}ms load_cold={load_cold_ms:.2}ms load_warm={load_ms:.2}ms)",
        out_dir.display()
    );
}

/// A server name at the longest length a listing accepts (128 bytes).
const LONGEST_NAME: &str = "Harbor City Roleplay | Serious RP | Custom Economy | Proximity Voice | Weekly Events | Whitelisted | EU + NA | Join Our Discord!";

/// Servers with the longest names, descriptions, tags and addresses a listing realistically
/// carries, for the cut-off checks below.
fn long_text_servers() -> Vec<ServerListing> {
    let mut servers = sample_showcase_servers();
    servers[0].name = LONGEST_NAME.to_owned();
    assert_eq!(LONGEST_NAME.len(), 128);
    servers[0].endpoint = "play.harbor-city-roleplay-community.example:30120".to_owned();
    // The longest description a listing accepts (500 characters).
    let mut description = "Grounded serious roleplay across the whole bay with player-run businesses, active police, fire and EMS departments, custom housing, a full economy, 3D proximity voice and weekly community events run by a friendly staff team. ".repeat(3);
    description.truncate(500);
    servers[0].description = Some(description.trim_end().to_owned());
    servers[0].tags = vec![
        "roleplay".to_owned(),
        "whitelisted-application".to_owned(),
        "proximity-voice".to_owned(),
        "custom-economy".to_owned(),
        "serious-roleplay".to_owned(),
    ];
    servers[1].name = "Coastline Drift, Freeroam & Nightly Beachfront Car Meets EU | Tandem Drifting | Touge Leaderboards | Custom Tuning | 24/7 Open".to_owned();
    servers[2].name = "Bayview Metropolitan Roleplay Community (Whitelisted)".to_owned();
    servers
}

/// Renders every startup screen with long text at common resolutions, writes PNGs to
/// `OVERLAY_SHOTS` (or a temp folder) and fails on any label that is still cut, would need a
/// "...", or is shrunk below 12 px (below its own size for smaller labels). Text measurement depends on the fonts of the
/// machine running it, so run it on Windows for final numbers.
#[test]
#[ignore = "writes PNG screenshots at twelve resolutions; run with --ignored"]
fn long_text_is_never_cut_on_startup_screens() {
    let out_dir = std::env::var("OVERLAY_SHOTS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("americasm-overlay-longtext"));
    std::fs::create_dir_all(&out_dir).expect("create OVERLAY_SHOTS directory");
    let hud = InWorldHudSnapshot::default();
    let long_theme = LoadingScreenTheme {
        enabled: true,
        title: LONGEST_NAME.to_owned(),
        subtitle: "200-Slot Serious Roleplay · 3D Proximity Voice · Custom Economy · Weekly Events"
            .to_owned(),
        accent_rgba: COL_ACCENT_BRAND,
        bg_rgba: COL_BG_APP,
        discord_url: "discord.gg/harbor-city-roleplay-community".to_owned(),
        website_url: "https://www.harbor-city-roleplay-community.example".to_owned(),
        tips: vec![
            "Press N to speak on 3D proximity voice, hold Z to see the live player list, and press T to open chat and slash commands at any time."
                .to_owned(),
        ],
        rules: vec![
            "Stay in character at all times and value your character's life in every situation, including chases and shootouts.".to_owned(),
            "No random hostility: start meaningful roleplay with other players before any conflict happens.".to_owned(),
            "Respect fellow players and staff decisions in the world, in voice chat and on the Discord server.".to_owned(),
            "Use the F8 console or /report for technical issues, bug reports or questions about these rules.".to_owned(),
            "No exploiting, modding, cheating or abusing game bugs; report them to staff instead.".to_owned(),
        ],
    };
    // 16:9 from 720p to 4K (the overlay scales above 1080p), plus 4:3, 5:4, 16:10 and
    // ultrawide screens.
    let resolutions = [
        (1280, 720),
        (1366, 768),
        (1600, 900),
        (1920, 1080),
        (2560, 1440),
        (3840, 2160),
        (1280, 1024),
        (1440, 1080),
        (1680, 1050),
        (1920, 1200),
        (2560, 1080),
        (3440, 1440),
    ];
    let mut report = Vec::new();
    for (pw, ph) in resolutions {
        let mut canvas = OverlayCanvas::new(pw, ph);
        canvas.resize_physical(pw, ph);
        let mut shoot = |ui: &mut StandaloneOverlayUi, name: &str| {
            let _ = take_text_cuts();
            let _ = take_text_overlaps();
            ui.render(&mut canvas, &hud);
            let mut cuts = take_text_cuts();
            // The disconnect dialog sits on top of the dimmed page behind it, so only its own
            // text is checked for cuts there, not for overlap with that page.
            let overlaps = take_text_overlaps();
            if name != "disconnect" {
                cuts.extend(overlaps);
            }
            cuts.sort();
            cuts.dedup();
            let file = format!("{name}_{pw}x{ph}.png");
            write_rgba_png(&out_dir.join(&file), pw, ph, &canvas.pixels).expect("write png");
            for cut in cuts {
                report.push(format!("{file}: {cut}"));
            }
        };

        let mut ui = populated_showcase_ui();
        ui.servers = long_text_servers();
        ui.server_pings
            .insert("play.harbor-city-roleplay-community.example:30120".to_owned(), 24);
        ui.accessibility.reduced_motion = true;
        ui.record_recent_server(
            "play.harbor-city-roleplay-community.example:30120",
            LONGEST_NAME,
            ServerProfile::High,
        );
        shoot(&mut ui, "home");

        ui.browser_view = BrowserView::ServerList;
        ui.selected_row = Some(0);
        ui.server_drawer_open = false;
        shoot(&mut ui, "servers");
        ui.server_drawer_open = true;
        shoot(&mut ui, "servers_drawer");

        ui.browser_view = BrowserView::DirectConnect;
        ui.server_drawer_open = false;
        ui.direct_connect = "play.harbor-city-roleplay-community.example:30120".to_owned();
        ui.direct_ping_ms = Some(24);
        ui.direct_ping_status = Some("24 ms · Server reachable".to_owned());
        shoot(&mut ui, "direct");

        ui.browser_view = BrowserView::Settings;
        shoot(&mut ui, "settings");

        ui.begin_loading(
            "play.harbor-city-roleplay-community.example:30120",
            LONGEST_NAME,
        );
        ui.set_loading_resource_progress(13, 18);
        ui.set_loading_theme(Some(long_theme.clone()));
        shoot(&mut ui, "loading");

        ui.set_loading_failures(vec![
            (
                "harbor-vehicle-dealership-and-garages".to_owned(),
                "script error in client/main.lua line 412: attempt to index a nil value".to_owned(),
            ),
            (
                "harbor-housing".to_owned(),
                "download timed out after 30 seconds".to_owned(),
            ),
        ]);
        shoot(&mut ui, "loading_failed");

        let mut ui = populated_showcase_ui();
        ui.disconnect_card = Some(DisconnectCard {
            endpoint: "play.harbor-city-roleplay-community.example:30120".to_owned(),
            server_name: LONGEST_NAME.to_owned(),
            reason: "You were kicked by an admin: please read the server rules on our Discord before joining again. Repeated breaks of rule 2 lead to a ban. Appeal at harbor-city-roleplay-community.example/appeals."
                .to_owned(),
        });
        shoot(&mut ui, "disconnect");
    }
    assert!(
        report.is_empty(),
        "text cut off ({} labels):\n{}",
        report.len(),
        report.join("\n")
    );
}

#[test]
#[ignore = "writes 1080p and 4K home screen PNGs; run with --ignored"]
fn render_home_text_shots() {
    let out_dir = std::env::var("OVERLAY_SHOTS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("americasm-overlay-shots"));
    std::fs::create_dir_all(&out_dir).expect("create OVERLAY_SHOTS directory");
    let hud = InWorldHudSnapshot::default();
    for (w, h) in [(1920u32, 1080u32), (3840, 2160)] {
        let mut canvas = OverlayCanvas::new(1920, 1080);
        canvas.resize_physical(w, h);
        let mut ui = populated_showcase_ui();
        ui.accessibility.reduced_motion = true;
        ui.render(&mut canvas, &hud);
        let name = format!("home_{w}x{h}.png");
        write_rgba_png(&out_dir.join(&name), w, h, &canvas.pixels).expect("write home shot");
    }
}

#[test]
#[ignore = "writes 1080p PNG screenshots of the Creator; run with --ignored"]
fn render_creator_shots() {
    let out_dir = std::env::var("OVERLAY_SHOTS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("americasm-overlay-shots"));
    std::fs::create_dir_all(&out_dir).expect("create OVERLAY_SHOTS directory");
    let hud = InWorldHudSnapshot::default();
    let mut canvas = OverlayCanvas::new(1920, 1080);
    let mut ui = StandaloneOverlayUi::new("https://directory.americasm.example/v1/servers");
    ui.accessibility.reduced_motion = true;
    ui.enter_world();
    ui.open_character_creator("Alex Rivera");
    ui.render(&mut canvas, &hud);
    write_rgba_png(&out_dir.join("creator_main.png"), 1920, 1080, &canvas.pixels).unwrap();
    ui.creator_browse_open = true;
    ui.render(&mut canvas, &hud);
    write_rgba_png(&out_dir.join("creator_browse.png"), 1920, 1080, &canvas.pixels).unwrap();
    ui.creator_browse_open = false;
    for (tab, name) in [
        (1u8, "creator_hair.png"),
        (2, "creator_clothes.png"),
        (3, "creator_body.png"),
    ] {
        ui.creator_tab = tab;
        ui.render(&mut canvas, &hud);
        write_rgba_png(&out_dir.join(name), 1920, 1080, &canvas.pixels).unwrap();
    }

    // The piece browser on the Clothes tab: all tops, then jackets, then a search.
    ui.creator_tab = 2;
    ui.open_creator_pieces(CreatorField::TopStyle);
    ui.render(&mut canvas, &hud);
    ui.render(&mut canvas, &hud);
    write_rgba_png(&out_dir.join("creator_pieces_tops.png"), 1920, 1080, &canvas.pixels).unwrap();
    ui.creator_pieces_sub = Some("Jackets & Coats");
    let pick = ui.creator_piece_list()[3].pos;
    let _ = ui.wear_creator_piece(pick);
    ui.render(&mut canvas, &hud);
    let jackets = out_dir.join("creator_pieces_jackets.png");
    write_rgba_png(&jackets, 1920, 1080, &canvas.pixels).unwrap();
    ui.creator_pieces_sub = None;
    ui.creator_browse_query = "denim".to_owned();
    ui.render(&mut canvas, &hud);
    write_rgba_png(&out_dir.join("creator_pieces_search.png"), 1920, 1080, &canvas.pixels).unwrap();
    ui.creator_tab = 1;
    ui.creator_browse_query.clear();
    ui.open_creator_pieces(CreatorField::HairStyle);
    ui.render(&mut canvas, &hud);
    write_rgba_png(&out_dir.join("creator_pieces_hair.png"), 1920, 1080, &canvas.pixels).unwrap();
}

#[test]
fn clicking_a_creator_value_opens_its_pieces_and_a_row_wears_one() {
    let hud = InWorldHudSnapshot::default();
    let mut canvas = OverlayCanvas::new(1920, 1080);
    let mut ui = StandaloneOverlayUi::new("https://directory.americasm.example/v1/servers");
    ui.accessibility.reduced_motion = true;
    ui.enter_world();
    ui.open_character_creator("Alex Rivera");
    ui.creator_tab = 2;
    ui.render(&mut canvas, &hud);
    let center = |ui: &StandaloneOverlayUi, want: HitAction| {
        ui.hit_rects
            .iter()
            .rev()
            .find(|(_, a)| *a == want)
            .map(|(r, _)| (r.x + r.w / 2, r.y + r.h / 2))
            .unwrap_or_else(|| panic!("{want:?} is on screen"))
    };
    let (x, y) = center(&ui, HitAction::CreatorPieces(CreatorField::TopStyle));
    assert!(ui.on_left_click(x, y, Instant::now()).is_none());
    assert!(ui.creator_browse_open);
    assert_eq!(ui.creator_pieces, Some(CreatorField::TopStyle));

    ui.render(&mut canvas, &hud);
    let pick = ui
        .hit_rects
        .iter()
        .find_map(|(_, a)| match a {
            HitAction::CreatorPiecesPick(p) if *p > 2 => Some(*p),
            _ => None,
        })
        .expect("a piece row");
    let (x, y) = center(&ui, HitAction::CreatorPiecesPick(pick));
    let cmd = ui.on_left_click(x, y, Instant::now());
    assert!(matches!(cmd, Some(OverlayCommand::PreviewCharacterAppearance(_))));
    assert_eq!(ui.creator_appearance.top_drawable, pick);
    assert_ne!(ui.creator_appearance.top_item_hash, 0);

    let (x, y) = center(&ui, HitAction::CreatorPiecesRandom);
    let _ = ui.on_left_click(x, y, Instant::now());
    assert_ne!(ui.creator_appearance.top_drawable, 0, "random wears a piece");

    let (x, y) = center(&ui, HitAction::CreatorTab(1));
    let _ = ui.on_left_click(x, y, Instant::now());
    assert!(!ui.creator_browse_open && ui.creator_pieces.is_none(), "another tab closes it");
}
