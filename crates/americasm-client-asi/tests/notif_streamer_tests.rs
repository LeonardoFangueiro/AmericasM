//! Integration & edge-case tests for F03 (Notification Center) and F07 (Streamer Mode).
//!
//! Covers:
//! - F03 Notification Center:
//!   - History & missed notice recovery (gameplay + Character Creator)
//!   - Read/unread states, mark read/unread, mark all read, dismiss
//!   - Categories, flat icons, accent tokens, formatted timestamps
//!   - Per-resource notification controls (Enabled, SilentInboxOnly, ImportantOnly, Muted) & persistence
//!   - Deduplication & grouping within window vs outside window
//!   - Configurable expiration & dirty-flag re-rasterization
//!   - Important notification priority reservation (toast stack + ring eviction)
//!   - Controller navigation (D-Pad, left stick with deadzone/repeat, A/B/X/Y/LB/RB/View)
//!   - Bounded memory (fixed ring cap, resource control cap, text truncation)
//!   - Clear server-specific notifications on disconnect while preserving client-local notices
//!   - Exclusion of private chat and voice notifications
//!   - Resource scripting API (Lua `ScriptValue` + JS JSON) & `notifications.lua` contract check
//!   - Real `OverlayCanvas` rendering across 720p, 1080p, 4K, and ultrawide (21:9, 32:9)

use std::time::{Duration, Instant};

use americasm::notification_center::{
    DEFAULT_DEDUP_WINDOW_MS, IMPORTANT_RESERVED_TOAST_SLOTS, InboxFilter, MAX_ACTIVE_TOASTS,
    MAX_NOTIFICATION_HISTORY, MAX_RESOURCE_CONTROLS, NotificationCategory, NotificationCenter,
    NotificationConfig, NotificationPriority, NotificationRequest, NotificationScope, PushOutcome,
    ResourceNotificationMode, ScriptNotificationCommand, is_excluded_channel,
    parse_js_notification_json, parse_lua_notification_value, parse_script_command,
};
use americasm::overlay_ui::notifications::{
    InboxTab, NotificationHitAction, PAD_A, PAD_B, PAD_DPAD_DOWN, PAD_DPAD_UP, PAD_LB, PAD_RB,
    PAD_VIEW, PAD_X, PAD_Y,
};
use americasm::overlay_ui::{HitAction, InWorldHudSnapshot, OverlayCanvas, StandaloneOverlayUi};
use americasm::pad_input::PadState;
use americasm_scripting::ScriptValue;

/// A UI whose fingerprint and pixels depend on its state alone: with reduced motion on, no
/// hover, panel, drawer or caret animation is ever running, so two renders of the same state
/// are the same however long the machine took between them. Animation has its own tests.
fn still_ui() -> StandaloneOverlayUi {
    let mut ui = StandaloneOverlayUi::new("");
    ui.accessibility.reduced_motion = true;
    ui
}

/// "Now" for a notification that must still be on screen whenever the test looks at it: a
/// toast pushed at this time on the overlay's monotonic clock (which starts at 0 and counts
/// real milliseconds) expires after about a month, not after a few seconds.
const TOAST_STAYS_UP_MS: u64 = 1 << 40;

fn req(resource: &str, title: &str, body: &str) -> NotificationRequest {
    NotificationRequest {
        resource: resource.to_owned(),
        title: title.to_owned(),
        body: body.to_owned(),
        category: NotificationCategory::Resource,
        channel_hint: None,
        priority: NotificationPriority::Normal,
        scope: NotificationScope::ServerSession,
        sensitive: false,
        group_key: None,
        duration_ms: None,
        missed_while_busy: false,
    }
}

#[test]
fn f03_history_recovers_missed_notices_from_creator_and_gameplay() {
    let mut center = NotificationCenter::new(NotificationConfig::default());

    let mut creator_notice = req(
        "americasm-economy",
        "Paycheck Deposited",
        "Received $1,250 into your bank account.",
    );
    creator_notice.category = NotificationCategory::Economy;
    creator_notice.missed_while_busy = true;

    let out = center.push(creator_notice, 1_000, 1_700_000_000);
    assert_eq!(
        out,
        PushOutcome::Inserted {
            id: 1,
            show_toast: false
        },
        "Creator notice must not pop toast over Creator UI, but must persist in inbox"
    );
    assert_eq!(center.len(), 1);
    assert_eq!(center.unread_count(), 1);
    assert_eq!(center.missed_count(), 1);

    // Must not appear in live toast stack while suppressed in Creator.
    {
        let mut toasts = Vec::new();
        center.active_toasts_into(1_500, false, &mut toasts);
        assert!(toasts.is_empty());
    }

    // Must be recoverable via InboxFilter::Missed and InboxFilter::All.
    let mut missed_indices = Vec::new();
    center.filtered_entries_into(&InboxFilter::Missed, false, &mut missed_indices);
    assert_eq!(missed_indices.len(), 1);
    let entry = &center.entries()[missed_indices[0]];
    assert_eq!(entry.title, "Paycheck Deposited");
    assert!(entry.missed_while_busy);
    assert!(!entry.read);

    // Gameplay notice expires from live toast stack, yet remains recoverable in history.
    let gameplay = req("americasm-jobs", "Dispatch", "New delivery route available.");
    let out2 = center.push(gameplay, 2_000, 1_700_000_005);
    assert_eq!(
        out2,
        PushOutcome::Inserted {
            id: 2,
            show_toast: true
        }
    );
    let mut toasts = Vec::new();
    center.active_toasts_into(3_000, false, &mut toasts);
    assert_eq!(toasts.len(), 1);
    // After expiration, toast disappears but history retains it unread.
    center.active_toasts_into(20_000, false, &mut toasts);
    assert!(toasts.is_empty());
    drop(toasts);
    assert_eq!(center.len(), 2);
    assert_eq!(center.unread_count(), 2);
}

#[test]
fn f03_read_unread_mark_all_and_dismiss_state_transitions() {
    let mut center = NotificationCenter::new(NotificationConfig::default());
    center.push(req("res-a", "One", "First notice"), 1_000, 3_660);
    center.push(req("res-b", "Two", "Second notice"), 2_000, 3_720);
    center.push(req("res-c", "Three", "Third notice"), 3_000, 3_780);

    assert_eq!(center.unread_count(), 3);
    assert!(center.mark_read(2));
    assert_eq!(center.unread_count(), 2);
    assert!(!center.mark_read(2), "marking already-read returns false");
    assert!(center.mark_unread(2));
    assert_eq!(center.unread_count(), 3);

    assert_eq!(center.mark_all_read(), 3);
    assert_eq!(center.unread_count(), 0);
    assert_eq!(center.mark_all_read(), 0);

    assert!(center.dismiss(1));
    assert!(!center.dismiss(1));
    assert_eq!(center.len(), 2);
    assert!(center.get(1).is_none());
}

#[test]
fn f03_categories_icons_accents_and_utc_timestamps() {
    let categories = [
        ("system", NotificationCategory::System, "SYS"),
        ("success", NotificationCategory::Success, "OK"),
        ("warning", NotificationCategory::Warning, "WARN"),
        ("error", NotificationCategory::Error, "ERR"),
        ("economy", NotificationCategory::Economy, "$"),
        ("job", NotificationCategory::Job, "JOB"),
        ("server", NotificationCategory::Server, "SRV"),
        ("resource", NotificationCategory::Resource, "MOD"),
    ];
    for (raw, expected, badge) in categories {
        let parsed = NotificationCategory::parse(raw).expect("valid category");
        assert_eq!(parsed, expected);
        assert_eq!(parsed.icon_badge(), badge);
        assert!(!parsed.label().is_empty());
        assert_eq!(parsed.accent_rgba()[3], 0xFF, "solid opaque flat accent");
    }

    let mut center = NotificationCenter::new(NotificationConfig::default());
    // 14:05:09 UTC -> 14*3600 + 5*60 + 9 = 50709
    center.push(req("core", "Sync", "World synced."), 1_000, 50_709);
    let mut buf = String::new();
    center.entries()[0].format_utc_hhmm(&mut buf);
    assert_eq!(buf, "14:05");
}

#[test]
fn f03_excludes_private_chat_and_voice_channels() {
    for banned in [
        "private_chat",
        "PrivateChat",
        "dm",
        "whisper",
        "pm",
        "chat:private",
        "voice",
        "voice_ptt",
        "proximity_voice",
        "radio_voice",
    ] {
        assert!(
            is_excluded_channel(banned),
            "channel '{banned}' must be excluded"
        );
        assert!(
            NotificationCategory::parse(banned).is_none(),
            "excluded channel '{banned}' must not parse as notification category"
        );
    }

    let mut center = NotificationCenter::new(NotificationConfig::default());
    let mut dm = req("americasm-chat", "Whisper", "Hey secret");
    dm.channel_hint = Some("private_chat".to_owned());
    assert_eq!(
        center.push(dm, 1_000, 100),
        PushOutcome::ExcludedChannel
    );

    let mut voice = req("americasm-voice-ui", "Voice", "PTT active");
    voice.channel_hint = Some("proximity_voice".to_owned());
    assert_eq!(
        center.push(voice, 1_100, 101),
        PushOutcome::ExcludedChannel
    );
    assert!(center.is_empty());
}

#[test]
fn f03_per_resource_controls_mute_silent_important_only_and_persistence() {
    let mut center = NotificationCenter::new(NotificationConfig::default());

    // 1. Muted resource drops all notices completely.
    assert!(center.set_resource_mode("noisy-mod", ResourceNotificationMode::Muted));
    assert_eq!(
        center.push(req("noisy-mod", "Spam", "Buy now"), 1_000, 100),
        PushOutcome::MutedByResource
    );
    let mut noisy_imp = req("noisy-mod", "Urgent Spam", "Still muted");
    noisy_imp.priority = NotificationPriority::Important;
    assert_eq!(
        center.push(noisy_imp, 1_100, 101),
        PushOutcome::MutedByResource
    );
    assert!(center.is_empty());

    // 2. SilentInboxOnly records in inbox without popping HUD toast.
    assert!(center.set_resource_mode("quiet-mod", ResourceNotificationMode::SilentInboxOnly));
    assert_eq!(
        center.push(req("quiet-mod", "Saved", "Auto-saved"), 2_000, 102),
        PushOutcome::Inserted {
            id: 1,
            show_toast: false
        }
    );
    {
        let mut toasts = Vec::new();
        center.active_toasts_into(2_100, false, &mut toasts);
        assert!(toasts.is_empty());
    }
    assert_eq!(center.len(), 1);

    // 3. ImportantOnly suppresses normal toasts (still in inbox), shows Important toasts.
    assert!(center.set_resource_mode("dispatch-mod", ResourceNotificationMode::ImportantOnly));
    assert_eq!(
        center.push(req("dispatch-mod", "Info", "Routine"), 3_000, 103),
        PushOutcome::Inserted {
            id: 2,
            show_toast: false
        }
    );
    let mut imp = req("dispatch-mod", "Alert", "Emergency dispatch");
    imp.priority = NotificationPriority::Important;
    assert_eq!(
        center.push(imp, 3_500, 104),
        PushOutcome::Inserted {
            id: 3,
            show_toast: true
        }
    );
    {
        let mut toasts = Vec::new();
        center.active_toasts_into(3_600, false, &mut toasts);
        assert_eq!(toasts.len(), 1);
        assert_eq!(toasts[0].id, 3);
    }

    // 4. Per-resource expiration override & JSON persistence round-trip.
    assert!(center.set_resource_duration_override("dispatch-mod", Some(12_000)));
    let json = center.to_persisted_json();
    let mut restored = NotificationCenter::new(NotificationConfig::default());
    restored.load_persisted_json(&json);
    assert_eq!(
        restored.resource_control("noisy-mod").mode,
        ResourceNotificationMode::Muted
    );
    assert_eq!(
        restored.resource_control("quiet-mod").mode,
        ResourceNotificationMode::SilentInboxOnly
    );
    let dc = restored.resource_control("dispatch-mod");
    assert_eq!(dc.mode, ResourceNotificationMode::ImportantOnly);
    assert_eq!(dc.toast_duration_override_ms, Some(12_000));
}

#[test]
fn f03_deduplication_and_grouping_within_and_outside_window() {
    let mut center = NotificationCenter::new(NotificationConfig::default());

    // Exact text deduplication within window collapses count and re-marks unread.
    let r1 = center.push(req("shop", "Purchased", "Bought 1x Bandage"), 1_000, 100);
    assert_eq!(
        r1,
        PushOutcome::Inserted {
            id: 1,
            show_toast: true
        }
    );
    assert!(center.mark_read(1));
    assert_eq!(center.unread_count(), 0);

    let r2 = center.push(req("shop", "Purchased", "Bought 1x Bandage"), 4_000, 103);
    assert_eq!(
        r2,
        PushOutcome::Grouped {
            id: 1,
            count: 2,
            show_toast: true
        }
    );
    assert_eq!(center.len(), 1);
    assert_eq!(center.unread_count(), 1, "grouped refresh re-marks unread");
    assert_eq!(center.get(1).unwrap().count, 2);

    // Outside dedup window (> DEFAULT_DEDUP_WINDOW_MS) creates a distinct entry.
    let later = 4_000 + DEFAULT_DEDUP_WINDOW_MS + 1;
    let r3 = center.push(req("shop", "Purchased", "Bought 1x Bandage"), later, 120);
    assert_eq!(
        r3,
        PushOutcome::Inserted {
            id: 2,
            show_toast: true
        }
    );
    assert_eq!(center.len(), 2);

    // Explicit group_key collapses changing bodies and upgrades priority.
    let mut g1 = req("bank", "Bank", "Deposited $100");
    g1.group_key = Some("bank:deposit".to_owned());
    center.push(g1, 30_000, 200);

    let mut g2 = req("bank", "Bank", "Deposited $250");
    g2.group_key = Some("bank:deposit".to_owned());
    g2.priority = NotificationPriority::Important;
    let out = center.push(g2, 32_000, 202);
    assert_eq!(
        out,
        PushOutcome::Grouped {
            id: 3,
            count: 2,
            show_toast: true
        }
    );
    let entry = center.get(3).unwrap();
    assert_eq!(entry.body, "Deposited $250");
    assert_eq!(entry.priority, NotificationPriority::Important);
    assert_eq!(entry.count, 2);
}

#[test]
fn f03_important_priority_reservation_in_toasts_and_history_ring() {
    let cfg = NotificationConfig {
        history_cap: 20,
        ..NotificationConfig::default()
    };
    let mut center = NotificationCenter::new(cfg);

    // Push 2 Important alerts first.
    for i in 0..IMPORTANT_RESERVED_TOAST_SLOTS {
        let mut imp = req("admin", &format!("Alert {i}"), &format!("Critical notice {i}"));
        imp.priority = NotificationPriority::Important;
        center.push(imp, 1_000 + i as u64 * 10, 100);
    }

    // Flood with 25 normal notices immediately afterward.
    for i in 0..25 {
        center.push(
            req("jobs", &format!("Routine {i}"), &format!("Standard msg {i}")),
            1_100 + i as u64 * 10,
            101,
        );
    }

    // 1. Bounded memory: ring never exceeds configured cap.
    assert_eq!(center.len(), 20);

    // 2. Active toasts reserve slots for both Important notices despite the flood!
    let mut active = Vec::new();
    center.active_toasts_into(2_000, false, &mut active);
    assert_eq!(active.len(), MAX_ACTIVE_TOASTS);
    let imp_in_toasts = active.iter().filter(|e| e.priority.is_important()).count();
    assert_eq!(
        imp_in_toasts, IMPORTANT_RESERVED_TOAST_SLOTS,
        "Important notices must keep their reserved toast slots under normal spam"
    );

    // 3. History ring eviction also preserved both unread Important notices!
    let imp_in_history = center
        .entries()
        .iter()
        .filter(|e| e.priority.is_important())
        .count();
    assert_eq!(
        imp_in_history, IMPORTANT_RESERVED_TOAST_SLOTS,
        "Normal flood must evict normal entries before unread Important entries"
    );
}

#[test]
fn f03_bounded_memory_caps_history_and_resource_controls() {
    let mut center = NotificationCenter::new(NotificationConfig::default());
    for i in 0..(MAX_NOTIFICATION_HISTORY * 3) {
        center.push(
            req("stress", &format!("Title {i}"), &"X".repeat(500)),
            1_000 + i as u64 * 100,
            1_000 + i as u64,
        );
    }
    assert_eq!(center.len(), MAX_NOTIFICATION_HISTORY);
    for e in center.entries() {
        assert!(e.body.chars().count() <= 240);
    }

    // Resource controls map is strictly bounded.
    for i in 0..(MAX_RESOURCE_CONTROLS + 50) {
        let _ = center.set_resource_mode(&format!("mod-{i}"), ResourceNotificationMode::Muted);
    }
    assert!(center.known_resources().len() <= MAX_RESOURCE_CONTROLS + 1);
}

#[test]
fn f03_clear_server_notifications_on_disconnect_preserves_client_local() {
    let mut center = NotificationCenter::new(NotificationConfig::default());

    let mut local = req("core", "Settings Saved", "Keybinds updated.");
    local.scope = NotificationScope::ClientLocal;
    center.push(local, 1_000, 100);

    center.push(req("americasm-economy", "Bank", "Server salary $500"), 1_500, 101);
    center.push(req("americasm-jobs", "Jobs", "Route assigned"), 1_600, 102);

    assert_eq!(center.len(), 3);
    let removed = center.clear_server_notifications();
    assert_eq!(removed, 2);
    assert_eq!(center.len(), 1);
    assert_eq!(center.entries()[0].scope, NotificationScope::ClientLocal);
    assert_eq!(center.entries()[0].title, "Settings Saved");

    // Also verify end-to-end on StandaloneOverlayUi::return_to_browser!
    let mut ui = StandaloneOverlayUi::new("");
    ui.enter_world();
    let mut local2 = req("core", "Client Notice", "Local diagnostic ready");
    local2.scope = NotificationScope::ClientLocal;
    ui.push_notification_at(local2, 2_000, 200);
    ui.push_notification_at(req("server-mod", "Server Event", "Race starting"), 2_100, 201);
    assert_eq!(ui.notification_center.len(), 2);
    ui.return_to_browser(Some("Disconnected".to_owned()));
    assert_eq!(ui.notification_center.len(), 1);
    assert_eq!(ui.notification_center.entries()[0].title, "Client Notice");
    assert!(!ui.notification_inbox_ui.open);
}

#[test]
fn f03_configurable_expiration_honors_request_override_and_clamping() {
    let cfg = NotificationConfig {
        default_toast_ms: 3_000,
        ..NotificationConfig::default()
    };
    let mut center = NotificationCenter::new(cfg);

    let mut short = req("res", "Short", "Fast notice");
    short.duration_ms = Some(100); // clamped up to MIN_EXPIRATION_MS (1500)
    center.push(short, 1_000, 100);

    {
        let mut toasts = Vec::new();
        center.active_toasts_into(2_400, false, &mut toasts);
        assert_eq!(toasts.len(), 1, "clamped to MIN_EXPIRATION_MS");
        center.active_toasts_into(2_600, false, &mut toasts);
        assert!(toasts.is_empty(), "expired after MIN_EXPIRATION_MS");
    }

    let mut long = req("res", "Long", "Custom 9s notice");
    long.duration_ms = Some(9_000);
    center.push(long, 3_000, 105);
    let mut toasts = Vec::new();
    center.active_toasts_into(11_500, false, &mut toasts);
    assert_eq!(toasts.len(), 1);
    center.active_toasts_into(12_100, false, &mut toasts);
    assert!(toasts.is_empty());
}

#[test]
fn f03_lua_and_js_resource_scripting_api_parsing_and_exclusion() {
    // 1. Lua ScriptValue map payload
    let mut map = std::collections::BTreeMap::new();
    map.insert("title".to_owned(), ScriptValue::Str("Garage".to_owned()));
    map.insert(
        "description".to_owned(),
        ScriptValue::Str("Vehicle stored at Legion Square.".to_owned()),
    );
    map.insert("category".to_owned(), ScriptValue::Str("job".to_owned()));
    map.insert(
        "priority".to_owned(),
        ScriptValue::Str("important".to_owned()),
    );
    map.insert("durationMs".to_owned(), ScriptValue::Int(7_500));
    map.insert("groupKey".to_owned(), ScriptValue::Str("garage:store".to_owned()));
    map.insert("sensitive".to_owned(), ScriptValue::Bool(true));

    let lua_req = parse_lua_notification_value("americasm-garage", &ScriptValue::Map(map), false)
        .expect("valid Lua notification table");
    assert_eq!(lua_req.resource, "americasm-garage");
    assert_eq!(lua_req.title, "Garage");
    assert_eq!(lua_req.category, NotificationCategory::Job);
    assert_eq!(lua_req.priority, NotificationPriority::Important);
    assert_eq!(lua_req.duration_ms, Some(7_500));
    assert_eq!(lua_req.group_key.as_deref(), Some("garage:store"));
    assert!(lua_req.sensitive);

    // 2. JS JSON payload
    let js_json = r#"{"title":"Economy","body":"Wire transfer complete","category":"economy","priority":"normal","duration":6000,"groupKey":"wire"}"#;
    let js_req = parse_js_notification_json("americasm-economy", js_json, true)
        .expect("valid JS JSON notification");
    assert_eq!(js_req.category, NotificationCategory::Economy);
    assert_eq!(js_req.duration_ms, Some(6_000));
    assert!(js_req.missed_while_busy);

    // 3. Excluded private chat / voice rejected in JS & Lua APIs
    let js_dm = r#"{"title":"DM","body":"Secret","channel":"private_chat"}"#;
    assert!(parse_js_notification_json("chat-mod", js_dm, false).is_err());

    let js_voice = r#"{"title":"Voice","body":"Speaking","category":"voice"}"#;
    assert!(parse_js_notification_json("voice-mod", js_voice, false).is_err());

    // 4. Script commands: setResourceMode + markAllRead
    let mut mode_map = std::collections::BTreeMap::new();
    mode_map.insert("resource".to_owned(), ScriptValue::Str("noisy".to_owned()));
    mode_map.insert("mode".to_owned(), ScriptValue::Str("muted".to_owned()));
    let cmd = parse_script_command("core-ui", "setResourceMode", &ScriptValue::Map(mode_map), false)
        .expect("valid setResourceMode command");
    assert_eq!(
        cmd,
        ScriptNotificationCommand::SetResourceMode {
            resource: "noisy".to_owned(),
            mode: ResourceNotificationMode::Muted
        }
    );

    // 5. Verify bundled Lua script exists, exposes required exports, and delegates F1/PGDN
    //    keybinds exclusively to core `keybinds.rs` (zero duplicate RegisterKeyMapping collisions).
    let lua_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../resources/americasm-core-ui/client/notifications.lua");
    let lua_src = std::fs::read_to_string(&lua_path).expect("notifications.lua must exist");
    assert!(
        !lua_src.contains("RegisterKeyMapping("),
        "notifications.lua must not duplicate core F1/PGDN RegisterKeyMapping"
    );
    assert!(lua_src.contains("exports(\"Notify\""));
    assert!(lua_src.contains("private_chat"));
    assert!(lua_src.contains("voice"));
}

#[test]
fn f03_controller_navigation_operates_inbox_without_mouse() {
    let mut ui = StandaloneOverlayUi::new("");
    ui.enter_world();
    ui.push_notification_at(req("mod-a", "First", "Body A"), 1_000, 100);
    let mut imp = req("mod-b", "Second", "Body B");
    imp.priority = NotificationPriority::Important;
    ui.push_notification_at(imp, 1_100, 101);
    // Open via gamepad shortcut LB + D-Pad Up from closed gameplay state.
    assert!(!ui.notification_inbox_ui.open);
    let open_pad = PadState {
        buttons: PAD_LB | PAD_DPAD_UP,
        axes: [0.0; 6],
    };
    assert!(ui.on_notification_inbox_pad(open_pad, 1_800));
    assert!(ui.notification_inbox_ui.open);
    ui.on_notification_inbox_pad(PadState::default(), 1_850);

    // Entries are newest-first: idx 0 is "Second" (id=2), idx 1 is "First" (id=1).
    assert_eq!(ui.notification_inbox_ui.selected_idx, 0);

    // Left stick within deadzone (0.3) is ignored.
    let small_stick = PadState {
        buttons: 0,
        axes: [0.0, 0.0, 0.0, -0.3, 0.0, 0.0],
    };
    assert!(!ui.on_notification_inbox_pad(small_stick, 1_900));
    assert_eq!(ui.notification_inbox_ui.selected_idx, 0);

    // D-Pad Down moves selection to index 1.
    let mut pad = PadState {
        buttons: PAD_DPAD_DOWN,
        axes: [0.0; 6],
    };
    assert!(ui.on_notification_inbox_pad(pad, 2_000));
    assert_eq!(ui.notification_inbox_ui.selected_idx, 1);

    // Release buttons, then press A to mark selected entry (id=1) read.
    ui.on_notification_inbox_pad(PadState::default(), 2_050);
    pad.buttons = PAD_A;
    assert!(ui.on_notification_inbox_pad(pad, 2_100));
    assert!(ui.notification_center.get(1).unwrap().read);
    assert_eq!(ui.notification_center.unread_count(), 1);

    // Release, then press X to cycle resource mute mode for selected entry ("mod-a").
    ui.on_notification_inbox_pad(PadState::default(), 2_150);
    pad.buttons = PAD_X;
    assert!(ui.on_notification_inbox_pad(pad, 2_200));
    assert_eq!(
        ui.notification_center.resource_control("mod-a").mode,
        ResourceNotificationMode::SilentInboxOnly
    );

    // Release, press RB to switch tab All -> Unread, LB back to All.
    ui.on_notification_inbox_pad(PadState::default(), 2_250);
    pad.buttons = PAD_RB;
    assert!(ui.on_notification_inbox_pad(pad, 2_300));
    assert_eq!(ui.notification_inbox_ui.tab, InboxTab::Unread);
    ui.on_notification_inbox_pad(PadState::default(), 2_350);
    pad.buttons = PAD_LB;
    assert!(ui.on_notification_inbox_pad(pad, 2_400));
    assert_eq!(ui.notification_inbox_ui.tab, InboxTab::All);

    // Release, press Y to mark all read.
    ui.on_notification_inbox_pad(PadState::default(), 2_450);
    pad.buttons = PAD_Y;
    assert!(ui.on_notification_inbox_pad(pad, 2_500));
    assert_eq!(ui.notification_center.unread_count(), 0);

    // Left stick Up moves selection back to index 0; View dismisses selected entry (id=2).
    ui.on_notification_inbox_pad(PadState::default(), 2_550);
    let stick_up = PadState {
        buttons: 0,
        axes: [0.0, 0.0, 0.0, 0.85, 0.0, 0.0],
    };
    assert!(ui.on_notification_inbox_pad(stick_up, 2_600));
    assert_eq!(ui.notification_inbox_ui.selected_idx, 0);

    ui.on_notification_inbox_pad(PadState::default(), 2_650);
    pad.buttons = PAD_VIEW;
    assert!(ui.on_notification_inbox_pad(pad, 2_700));
    assert_eq!(ui.notification_center.len(), 1);

    ui.on_notification_inbox_pad(PadState::default(), 2_750);
    pad.buttons = PAD_B;
    assert!(ui.on_notification_inbox_pad(pad, 2_800));
    assert!(!ui.notification_inbox_ui.open);
}

#[test]
fn f03_overlay_renders_inbox_and_toasts_across_resolutions_with_hit_rects() {
    let hud = InWorldHudSnapshot::default();
    for (w, h) in [
        (1280, 720),
        (1920, 1080),
        (3440, 1440),
        (3840, 2160),
        (5120, 1440),
    ] {
        let mut ui = still_ui();
        ui.enter_world();
        let mut imp = req(
            "americasm-admin",
            "Server Restart",
            "Maintenance in 10 minutes.",
        );
        imp.category = NotificationCategory::Warning;
        imp.priority = NotificationPriority::Important;
        ui.push_notification_at(imp, TOAST_STAYS_UP_MS, 1_700_000_000);
        ui.push_notification_at(
            req("americasm-economy", "Bank", "Deposited $500."),
            TOAST_STAYS_UP_MS + 10,
            1_700_000_001,
        );

        let mut canvas = OverlayCanvas::new(1, 1);
        canvas.resize_physical(w, h);
        ui.render(&mut canvas, &hud);
        let closed_pixels = canvas.pixels.clone();
        assert!(
            !ui.hit_rects.is_empty(),
            "HUD inbox badge must register clickable HitRect at {w}x{h}"
        );

        // Open inbox and verify rendered pixels visibly change and hit rects populate.
        ui.set_notification_inbox_open(true);
        ui.render(&mut canvas, &hud);
        assert_ne!(
            canvas.pixels, closed_pixels,
            "Open notification inbox must render distinctly at {w}x{h}"
        );
        // Click Mark All Read via hit rect if present, and verify dirty-flag caching works.
        assert!(ui.render_if_dirty(&mut canvas, &hud, false));
        assert!(
            !ui.render_if_dirty(&mut canvas, &hud, false),
            "Idle notification inbox must skip redundant re-renders at {w}x{h}"
        );
        // Verify Escape closes inbox cleanly.
        ui.on_escape();
        assert!(!ui.notification_inbox_ui.open);
        assert!(
            ui.render_if_dirty(&mut canvas, &hud, false),
            "Closing inbox must dirty fingerprint"
        );
        let _ = (Instant::now(), Duration::from_secs(1));
    }
}

#[test]
fn f03_mouse_clicks_on_rendered_hit_rects_drive_every_inbox_control() {
    let mut ui = StandaloneOverlayUi::new("");
    ui.enter_world();
    ui.push_notification_at(req("mod-shop", "Store", "Bought water."), 1_000, 100);
    ui.push_notification_at(req("mod-job", "Job", "Shift started."), 1_100, 101);

    let mut canvas = OverlayCanvas::new(1280, 720);
    let hud = InWorldHudSnapshot::default();
    let now = Instant::now();

    // 1. Click HUD inbox pill to open drawer.
    ui.render(&mut canvas, &hud);
    let toggle_rect = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| {
            (a == HitAction::Notification(NotificationHitAction::ToggleInbox)).then_some(r)
        })
        .expect("HUD inbox badge pill must emit ToggleInbox HitRect");
    ui.on_left_click(toggle_rect.x + 4, toggle_rect.y + 4, now);
    assert!(ui.notification_inbox_ui.open);

    // 2. Render open inbox, click Mute on newest entry (id=2 -> "mod-job").
    ui.render(&mut canvas, &hud);
    let mute_rect = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| {
            (a == HitAction::Notification(NotificationHitAction::CycleEntryResourceMode(2)))
                .then_some(r)
        })
        .expect("Entry row must emit CycleEntryResourceMode HitRect");
    ui.on_left_click(mute_rect.x + 4, mute_rect.y + 4, now);
    assert_eq!(
        ui.notification_center.resource_control("mod-job").mode,
        ResourceNotificationMode::SilentInboxOnly
    );

    // 3. Click Mark All Read button.
    let read_all_rect = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| {
            (a == HitAction::Notification(NotificationHitAction::MarkAllRead)).then_some(r)
        })
        .expect("Header must emit MarkAllRead HitRect");
    ui.on_left_click(read_all_rect.x + 4, read_all_rect.y + 4, now);
    assert_eq!(ui.notification_center.unread_count(), 0);

    // 4. Switch to Resources tab via rendered tab HitRect and verify resource control toggle works.
    let res_tab_rect = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| {
            (a == HitAction::Notification(NotificationHitAction::SelectTab(InboxTab::Resources)))
                .then_some(r)
        })
        .expect("Tab bar must emit Resources tab HitRect");
    ui.on_left_click(res_tab_rect.x + 4, res_tab_rect.y + 4, now);
    assert_eq!(ui.notification_inbox_ui.tab, InboxTab::Resources);

    ui.render(&mut canvas, &hud);
    let res_btn_rect = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| {
            (a == HitAction::Notification(NotificationHitAction::CycleResourceModeByIndex(0)))
                .then_some(r)
        })
        .expect("Resources tab must emit CycleResourceModeByIndex HitRect");
    ui.on_left_click(res_btn_rect.x + 4, res_btn_rect.y + 4, now);
    assert_eq!(
        ui.notification_center.resource_control("mod-job").mode,
        ResourceNotificationMode::ImportantOnly
    );

    // 5. Click Close button to close drawer.
    let close_rect = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| {
            (a == HitAction::Notification(NotificationHitAction::CloseInbox)).then_some(r)
        })
        .expect("Header must emit CloseInbox HitRect");
    ui.on_left_click(close_rect.x + 4, close_rect.y + 4, now);
    assert!(!ui.notification_inbox_ui.open);
}

// ============================================================================
// F07 STREAMER MODE TESTS
// ============================================================================

#[test]
fn f07_toggle_keybind_validation_and_persistence_round_trip() {
    use americasm::streamer_mode::{
        DEFAULT_STREAMER_MODE_KEY, PrivateChatPrivacyPolicy, StreamerModeConfig,
        StreamerModeController,
    };

    let mut ctrl = StreamerModeController::new(StreamerModeConfig::default());
    assert!(!ctrl.is_enabled());
    assert_eq!(ctrl.config().toggle_key, DEFAULT_STREAMER_MODE_KEY);

    // Valid custom bind succeeds; reserved/invalid binds are rejected.
    assert!(ctrl.set_toggle_key("F10").is_ok());
    assert_eq!(ctrl.config().toggle_key, "F10");
    assert!(ctrl.set_toggle_key("ESC").is_err(), "Esc is reserved");
    assert!(ctrl.set_toggle_key("NOT_A_KEY").is_err());

    ctrl.set_enabled(true);
    ctrl.set_private_chat_policy(PrivateChatPrivacyPolicy::Minimize);
    ctrl.set_anonymize_player_names(false);

    let json = ctrl.to_persisted_json();
    let mut restored = StreamerModeController::new(StreamerModeConfig::default());
    restored.load_persisted_json(&json);
    assert!(restored.is_enabled());
    assert_eq!(restored.config().toggle_key, "F10");
    assert_eq!(
        restored.config().private_chat_policy,
        PrivateChatPrivacyPolicy::Minimize
    );
    assert!(!restored.config().anonymize_player_names);
}

#[test]
fn f07_redacts_server_addresses_ips_invite_tokens_and_personal_ids_with_instant_restore() {
    use americasm::streamer_mode::{
        REDACTED_ADDRESS_LABEL, REDACTED_IDENTITY_LABEL, REDACTED_INVITE_LABEL,
        StreamerModeConfig, StreamerModeController,
    };

    let mut ctrl = StreamerModeController::new(StreamerModeConfig::default());
    let ep = "203.0.113.42:30120";
    let id = "cta:ed25519:a1b2c3d4e5f60718293a4b5c";
    let invite_line =
        "Join via americasm://join/SECRET99 or 198.51.100.7:30120 (discord.gg/privXYZ) by alice@example.com";

    // Disabled: exact passthrough.
    assert_eq!(ctrl.redact_server_endpoint(ep), ep);
    assert_eq!(ctrl.redact_personal_id(id), id);
    assert_eq!(ctrl.redact_freeform_text(invite_line), invite_line);

    // Enabled: every sensitive token is redacted.
    ctrl.set_enabled(true);
    assert_eq!(ctrl.redact_server_endpoint(ep), REDACTED_ADDRESS_LABEL);
    assert_eq!(ctrl.redact_personal_id(id), REDACTED_IDENTITY_LABEL);

    let redacted = ctrl.redact_freeform_text(invite_line);
    assert!(!redacted.contains("SECRET99"), "invite token leaked: {redacted}");
    assert!(!redacted.contains("198.51.100.7"), "IPv4 leaked: {redacted}");
    assert!(!redacted.contains("privXYZ"), "Discord invite leaked: {redacted}");
    assert!(!redacted.contains("alice@example.com"), "Email leaked: {redacted}");
    assert!(redacted.contains(REDACTED_INVITE_LABEL));
    assert!(redacted.contains(REDACTED_ADDRESS_LABEL));
    assert!(redacted.contains(REDACTED_IDENTITY_LABEL));

    // Windows user profile path redaction.
    let path_line = r"Saved config to C:\Users\JamieOwens\AppData\Local\AmericasM\keybinds.json";
    let redacted_path = ctrl.redact_freeform_text(path_line);
    assert!(!redacted_path.contains("JamieOwens"), "OS username leaked: {redacted_path}");

    // Instant restoration when disabled: 100% original strings returned immediately.
    ctrl.set_enabled(false);
    assert_eq!(ctrl.redact_server_endpoint(ep), ep);
    assert_eq!(ctrl.redact_personal_id(id), id);
    assert_eq!(ctrl.redact_freeform_text(invite_line), invite_line);
}

#[test]
fn f07_deterministic_anonymized_player_names_consistent_per_session_and_rotatable() {
    use americasm::streamer_mode::{StreamerModeConfig, StreamerModeController};

    let mut ctrl = StreamerModeController::new_with_salt(StreamerModeConfig::default(), [0x42; 32]);
    ctrl.set_enabled(true);

    let anon_a1 = ctrl.display_player_name("AliceRealName").into_owned();
    let anon_a2 = ctrl.display_player_name("AliceRealName").into_owned();
    let anon_b = ctrl.display_player_name("BobRealName").into_owned();

    assert_eq!(anon_a1, anon_a2, "same player must get identical deterministic alias");
    assert_ne!(anon_a1, anon_b, "distinct players must get distinct aliases");
    assert!(!anon_a1.contains("Alice"));
    assert!(anon_a1.starts_with("Player-"));

    // Rotating salt generates unlinkable new alias for a new stream session.
    ctrl.rotate_session_salt([0x99; 32]);
    let anon_a_new = ctrl.display_player_name("AliceRealName").into_owned();
    assert_ne!(anon_a1, anon_a_new);

    // Optional toggle: turning off anonymize_player_names restores real names while keeping IP hiding on.
    ctrl.set_anonymize_player_names(false);
    assert_eq!(ctrl.display_player_name("AliceRealName"), "AliceRealName");
    assert_ne!(ctrl.redact_server_endpoint("10.0.0.5:30120"), "10.0.0.5:30120");
}

#[test]
fn f07_private_chat_hide_minimize_and_sensitive_notification_suppression() {
    use americasm::streamer_mode::{
        PrivateChatPrivacyPolicy, StreamerModeConfig, StreamerModeController, is_private_chat_line,
    };

    assert!(is_private_chat_line("[PM] Alice: meet at dock"));
    assert!(is_private_chat_line("[DM] Bob -> You: code 4812"));
    assert!(is_private_chat_line("[Whisper] Carol: secret"));
    assert!(is_private_chat_line("/w Alice hey"));
    assert!(!is_private_chat_line("Alice: Good morning everyone!"));

    let mut ui = StandaloneOverlayUi::new("");
    ui.enter_world();
    ui.push_chat_line("PublicUser: Hello city!");
    ui.push_chat_line("[PM] SecretFriend: My IP is 203.0.113.9:30120");

    // Push both normal and sensitive notifications (one explicit flag, one auto-detected IP).
    ui.push_notification_at(req("jobs", "Dispatch", "Route ready."), 1_000, 100);
    let mut explicit_sens = req("admin", "Invite Token", "Token ready");
    explicit_sens.sensitive = true;
    ui.push_notification_at(explicit_sens, 1_100, 101);
    ui.push_notification_at(
        req("net", "Server", "Connected to 198.51.100.88:30120"),
        1_200,
        102,
    );

    // Enable Streamer Mode: sensitive notifications suppressed, non-sensitive kept.
    ui.set_streamer_mode_enabled(true);
    let mut visible = Vec::new();
    ui.notification_center.active_toast_indices_into(
        1_500,
        ui.streamer_mode.should_suppress_sensitive_notifications(),
        &mut visible,
    );
    // Explicit sensitive entry (id=2) suppressed by flag; auto-detected IP entry suppressed by controller predicate.
    let shown: Vec<u64> = visible
        .iter()
        .map(|&idx| &ui.notification_center.entries()[idx])
        .filter(|e| {
            !ui.streamer_mode
                .should_suppress_notification(e.sensitive, &e.title, &e.body)
        })
        .map(|e| e.id)
        .collect();
    assert_eq!(shown, vec![1], "only non-sensitive notification should display");

    // Verify Hide vs Minimize chat rendering produces visibly distinct frames and restores when disabled.
    let hud = InWorldHudSnapshot::default();
    let mut canvas = OverlayCanvas::new(1280, 720);
    ui.streamer_mode
        .set_private_chat_policy(PrivateChatPrivacyPolicy::Hide);
    ui.render(&mut canvas, &hud);
    let hidden_pixels = canvas.pixels.clone();

    ui.streamer_mode
        .set_private_chat_policy(PrivateChatPrivacyPolicy::Minimize);
    ui.render(&mut canvas, &hud);
    let minimized_pixels = canvas.pixels.clone();
    assert_ne!(
        hidden_pixels, minimized_pixels,
        "Minimized private chat must show a non-leaking indicator distinct from fully hidden"
    );

    // Disable Streamer Mode: full chat history and all 3 notifications immediately restored!
    ui.set_streamer_mode_enabled(false);
    assert_eq!(ui.chat_history.len(), 2, "chat history was never destructively deleted");
    assert_eq!(ui.notification_center.len(), 3, "notifications were never destructively deleted");
    let ctrl = StreamerModeController::new(StreamerModeConfig::default());
    assert!(!ctrl.should_suppress_notification(true, "Any", "198.51.100.88:30120"));
}

#[test]
fn f07_resource_api_for_sensitive_ui_and_explicit_third_party_disclaimer() {
    use americasm::streamer_mode::{
        SensitiveUiKind, StreamerModeConfig, StreamerModeController, StreamerScriptCommand,
        THIRD_PARTY_DISCLAIMER_TEXT, parse_streamer_script_command,
    };

    let mut ctrl = StreamerModeController::new(StreamerModeConfig::default());
    ctrl.set_enabled(true);

    // Resource declares a sensitive UI element via Lua/JS scripting API.
    let mut reg_map = std::collections::BTreeMap::new();
    reg_map.insert("elementId".to_owned(), ScriptValue::Str("mdt-ssn-field".to_owned()));
    reg_map.insert("kind".to_owned(), ScriptValue::Str("personal_id".to_owned()));
    reg_map.insert("fallbackLabel".to_owned(), ScriptValue::Str("[Hidden SSN]".to_owned()));
    let cmd = parse_streamer_script_command("custom-mdt", "registerSensitiveUi", &ScriptValue::Map(reg_map))
        .expect("valid registerSensitiveUi command");
    assert!(matches!(
        cmd,
        StreamerScriptCommand::RegisterSensitiveUi {
            kind: SensitiveUiKind::PersonalIdentifier,
            ..
        }
    ));
    ctrl.apply_script_command(cmd);
    assert!(ctrl.is_sensitive_ui_registered("custom-mdt", "mdt-ssn-field"));
    assert_eq!(
        ctrl.sensitive_ui_fallback("custom-mdt", "mdt-ssn-field"),
        Some("[Hidden SSN]")
    );

    // Unverified third-party NUI resource triggers explicit disclaimer banner naming it.
    ctrl.report_unsupported_third_party_ui("legacy-phone-nui");
    assert!(ctrl.has_unsupported_third_party_ui());
    let banner = ctrl
        .third_party_disclaimer_text()
        .expect("disclaimer must be present when unsupported third-party UI is active");
    assert!(banner.contains("legacy-phone-nui"));
    assert!(banner.contains("third-party") || banner.contains(THIRD_PARTY_DISCLAIMER_TEXT));

    // Stopping the resource cleans up both sensitive registrations and unsupported warnings.
    ctrl.unregister_resource("custom-mdt");
    assert!(!ctrl.is_sensitive_ui_registered("custom-mdt", "mdt-ssn-field"));
    ctrl.unregister_resource("legacy-phone-nui");
    assert!(!ctrl.has_unsupported_third_party_ui());
}

#[test]
fn f07_tests_every_core_screen_launcher_and_proton_fallback_renderer_with_instant_restore() {
    use americasm::overlay_ui::{
        CameraProjectionSnapshot, NametagRender, OverlayScreen,
    };
    use americasm::streamer_mode::REDACTED_ADDRESS_LABEL;
    use americasm_nui::{
        FallbackChatMessage, FallbackRenderCommand, FallbackServerEntry, FallbackToast, HudBanner,
        NotificationSeverity,
    };
    use americasm_proto::{ServerListing, ServerProfile};

    // 1. Launcher listing redaction (non-destructive).
    let raw_listing = ServerListing {
        server_id: "srv-1".to_owned(),
        name: "AmericasM RP (203.0.113.55:30120)".to_owned(),
        endpoint: "203.0.113.55:30120".to_owned(),
        profile: ServerProfile::High,
        players: 42,
        max_players: 64,
        tags: vec!["rp".to_owned(), "invite:SECRET42".to_owned()],
        last_seen_unix: 1_700_000_000,
        ..ServerListing::default()
    };
    // The frames below are compared pixel for pixel, so nothing may animate between two of them
    // (the console caret toggles every 500 ms, which made this test fail at random).
    let mut ui = still_ui();
    ui.servers = vec![raw_listing.clone()];
    ui.direct_connect = "203.0.113.55:30120".to_owned();
    ui.direct_connect_open = true;
    ui.streamer_mode.report_unsupported_third_party_ui("third-party-hud");

    let mut canvas = OverlayCanvas::new(1280, 720);
    let hud = InWorldHudSnapshot {
        server_name: "AmericasM RP 203.0.113.55:30120".to_owned(),
        identity_id: "cta:ed25519:deadbeefcafebabe12345678".to_owned(),
        local_nickname: "RealStreamerNick".to_owned(),
        peers: vec![(1, "AliceSecret".to_owned()), (2, "BobSecret".to_owned())],
        camera: Some(CameraProjectionSnapshot {
            cam_pos: [0.0, 0.0, 1.0],
            cam_fwd: [0.0, 1.0, 0.0],
            view_proj: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
        }),
        nametags: vec![NametagRender {
            player_id: 1,
            name: "AliceSecret".to_owned(),
            world_pos: [0.0, 0.0, 0.0],
            speaking: false,
            downed: false,
        }],
        proton_fallback_commands: vec![
            FallbackRenderCommand::DrawBanner(HudBanner {
                id: "srv-banner".to_owned(),
                title: "Server 203.0.113.55:30120".to_owned(),
                subtitle: "cta:ed25519:deadbeef123456".to_owned(),
                accent_rgba: 0x4CA3_E8FF,
            }),
            FallbackRenderCommand::DrawToast(FallbackToast {
                id: 1,
                title: "Invite".to_owned(),
                body: "Join americasm://join/TOPSECRET".to_owned(),
                severity: NotificationSeverity::Info,
                expires_at_ms: 9_000,
            }),
            FallbackRenderCommand::DrawChatLog {
                open: true,
                entries: vec![
                    FallbackChatMessage {
                        seq: 1,
                        channel: "private_chat".to_owned(),
                        sender: "AliceSecret".to_owned(),
                        text: "Private whisper".to_owned(),
                        timestamp_ms: 1_000,
                    },
                    FallbackChatMessage {
                        seq: 2,
                        channel: "global".to_owned(),
                        sender: "BobSecret".to_owned(),
                        text: "Meet at 203.0.113.55:30120".to_owned(),
                        timestamp_ms: 1_100,
                    },
                ],
            },
            FallbackRenderCommand::DrawServerBrowser {
                entries: vec![FallbackServerEntry {
                    name: "Test RP".to_owned(),
                    endpoint: "203.0.113.55:30120".to_owned(),
                    players: 12,
                    max_players: 64,
                    ping_ms: Some(28),
                }],
                selected_index: 0,
            },
        ],
        ..InWorldHudSnapshot::default()
    };

    // Verify StartupBrowser (Home + ServerList + Direct Connect) redacts & restores pixel-identically!
    ui.screen = OverlayScreen::StartupBrowser;
    ui.render(&mut canvas, &hud);
    let browser_before = canvas.pixels.clone();
    ui.set_streamer_mode_enabled(true);
    let redacted_listing = ui.streamer_mode.redact_launcher_listing(&raw_listing);
    assert_eq!(redacted_listing.endpoint, REDACTED_ADDRESS_LABEL);
    assert!(!redacted_listing.name.contains("203.0.113.55"));
    assert!(ui.render_if_dirty(&mut canvas, &hud, false));
    assert_ne!(canvas.pixels, browser_before, "StartupBrowser must visibly redact in Streamer Mode");
    ui.set_streamer_mode_enabled(false);
    assert!(ui.render_if_dirty(&mut canvas, &hud, false));
    assert_eq!(canvas.pixels, browser_before, "Disabling Streamer Mode must restore StartupBrowser immediately");

    // Verify Loading screen redacts & restores!
    ui.begin_loading("203.0.113.55:30120", "203.0.113.55:30120");
    // The loading screen paints how many seconds it has been up. Stop that clock at 0 s, or a
    // second boundary falling between the two renders below changes the pixels.
    ui.loading_started_at = None;
    ui.loading_stage_since = None;
    ui.render(&mut canvas, &hud);
    let loading_before = canvas.pixels.clone();
    ui.set_streamer_mode_enabled(true);
    assert!(ui.render_if_dirty(&mut canvas, &hud, false));
    assert_ne!(canvas.pixels, loading_before, "Loading screen must redact endpoint & show badge");
    ui.set_streamer_mode_enabled(false);
    assert!(ui.render_if_dirty(&mut canvas, &hud, false));
    assert_eq!(canvas.pixels, loading_before, "Loading screen must restore immediately");

    // Verify InWorld (Scoreboard + Nametags + Console + Proton Fallback) redacts & restores!
    ui.enter_world();
    ui.scoreboard_open = true;
    ui.console_open = true;
    ui.push_console_log("Connected to 203.0.113.55:30120 as cta:ed25519:deadbeef123456");
    ui.render(&mut canvas, &hud);
    let inworld_before = canvas.pixels.clone();
    assert!(ui.cached_status_summary.contains("deadbeef"));

    // Toggle via configured keybind (PGDN = 0x22).
    assert!(ui.on_streamer_mode_key(0x22));
    assert!(ui.streamer_mode.is_enabled());
    assert!(ui.render_if_dirty(&mut canvas, &hud, false));
    assert_ne!(canvas.pixels, inworld_before, "InWorld + Scoreboard + Fallback must redact");
    assert!(!ui.cached_status_summary.contains("deadbeef"), "cached status summary must redact personal ID");
    assert!(!ui.cached_status_summary.contains("203.0.113.55"), "cached status summary must redact IP");

    // Verify Proton Fallback command redaction directly.
    for cmd in &hud.proton_fallback_commands {
        if let Some(red) = ui.streamer_mode.redact_fallback_command(cmd) {
            match red {
                FallbackRenderCommand::DrawBanner(b) => {
                    assert!(!b.title.contains("203.0.113.55"));
                    assert!(!b.subtitle.contains("deadbeef"));
                }
                FallbackRenderCommand::DrawToast(t) => {
                    panic!("sensitive invite toast should be suppressed, got {t:?}");
                }
                FallbackRenderCommand::DrawChatLog { entries, .. } => {
                    assert_eq!(entries.len(), 1, "private_chat entry must be hidden");
                    assert!(!entries[0].sender.contains("Bob"));
                    assert!(!entries[0].text.contains("203.0.113.55"));
                }
                FallbackRenderCommand::DrawServerBrowser { entries, .. } => {
                    assert_eq!(entries[0].endpoint, REDACTED_ADDRESS_LABEL);
                }
                FallbackRenderCommand::UpdateCursor { .. } => {}
            }
        }
    }

    // Toggle off via keybind -> instant 100% restoration!
    assert!(ui.on_streamer_mode_key(0x22));
    assert!(!ui.streamer_mode.is_enabled());
    assert!(ui.render_if_dirty(&mut canvas, &hud, false));
    assert_eq!(canvas.pixels, inworld_before, "Disabling Streamer Mode must restore InWorld pixel-identically");
    assert!(ui.cached_status_summary.contains("deadbeef"));
}

#[test]
fn f03_f07_captures_input_and_overlay_input_dispatch_drive_inbox_and_streamer_panel() {
    use americasm::overlay_input::{
        InputTracker, NuiInputGate, WM_KEYDOWN, WM_LBUTTONDOWN, WM_MOUSEWHEEL,
        process_window_message_with_nui,
    };

    const VK_ESCAPE: usize = 0x1B;
    let pack_lparam = |x: i32, y: i32| -> isize {
        (((y as u16) as usize) << 16 | ((x as u16) as usize)) as isize
    };

    let mut ui = StandaloneOverlayUi::new("");
    ui.enter_world();
    assert!(!ui.captures_input(), "idle in-world HUD must not capture game input");

    for i in 0..10 {
        ui.push_notification_at(req("mod", &format!("Title {i}"), "Body"), 1_000 + i * 10, 100);
    }

    // Opening Notification Inbox flips captures_input() to true so clicks, wheel, and Esc work!
    ui.set_notification_inbox_open(true);
    assert!(ui.captures_input(), "open Notification Inbox must capture input");

    let mut canvas = OverlayCanvas::new(1280, 720);
    let hud = InWorldHudSnapshot::default();
    ui.render(&mut canvas, &hud);

    let mut tracker = InputTracker::default();
    let nui = NuiInputGate::default();
    let now = Instant::now();

    // 1. Mouse wheel scrolls the inbox through real overlay_input dispatch.
    let wheel_down = (((-120i16) as u16) as usize) << 16;
    let r_wheel = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        nui,
        WM_MOUSEWHEEL,
        wheel_down,
        0,
        None,
        (1280, 720),
        now,
        || None,
    );
    assert!(r_wheel.consumed);
    assert_eq!(ui.notification_inbox_ui.scroll_offset, 1);

    // 2. Left click on Mark All Read HitRect through real overlay_input dispatch.
    let read_all_rect = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| {
            (a == HitAction::Notification(NotificationHitAction::MarkAllRead)).then_some(r)
        })
        .expect("MarkAllRead hit rect");
    let r_click = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        nui,
        WM_LBUTTONDOWN,
        0,
        pack_lparam(read_all_rect.x + 5, read_all_rect.y + 5),
        None,
        (1280, 720),
        now,
        || None,
    );
    assert!(r_click.consumed);
    assert_eq!(ui.notification_center.unread_count(), 0);

    // 3. Escape closes the inbox and releases captures_input().
    let r_esc = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        nui,
        WM_KEYDOWN,
        VK_ESCAPE,
        0,
        None,
        (1280, 720),
        now,
        || None,
    );
    assert!(r_esc.consumed);
    assert!(!ui.notification_inbox_ui.open);
    assert!(!ui.captures_input());

    // 4. Streamer Mode settings panel also captures input and closes on Esc.
    ui.set_streamer_mode_enabled(true);
    ui.streamer_ui.panel_open = true;
    assert!(ui.captures_input(), "open Streamer Mode panel must capture input");
    let r_esc2 = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        nui,
        WM_KEYDOWN,
        VK_ESCAPE,
        0,
        None,
        (1280, 720),
        now,
        || None,
    );
    assert!(r_esc2.consumed);
    assert!(!ui.streamer_ui.panel_open);
    assert!(!ui.captures_input());
}

#[test]
fn f03_f07_notifications_lua_runs_in_real_lua_54_sandbox_without_redos_or_duplicates() {
    use americasm_resources::{FileKind, IndexedFile, ResourceBundle, parse_resource_toml};
    use americasm_script_lua::LuaScriptRuntime;
    use americasm_script_lua::sandbox::LuaSandboxConfig;
    use americasm_scripting::{InMemoryHostApi, OutboundEvent, ScriptRuntime, ScriptSide};

    let core_ui_dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/americasm-core-ui");
    let lua_path = core_ui_dir.join("client/notifications.lua");
    let lua_bytes = std::fs::read(&lua_path).expect("read notifications.lua");

    let manifest = parse_resource_toml(
        r#"
[resource]
api_version = 2
name = "americasm-core-ui"
version = "2.0.0"

[capabilities]
nui = true

[scripts]
client = ["client/notifications.lua"]
"#,
    )
    .expect("parse manifest");

    let mut files = std::collections::BTreeMap::new();
    files.insert(
        "client/notifications.lua".to_owned(),
        IndexedFile {
            rel_path: "client/notifications.lua".to_owned(),
            kind: FileKind::ClientScript,
            size_bytes: lua_bytes.len() as u64,
            blake3_hex: blake3::hash(&lua_bytes).to_hex().to_string(),
            disk_path: lua_path,
        },
    );

    let bundle = ResourceBundle {
        manifest,
        root_dir: core_ui_dir,
        files,
        resolved_imports: std::collections::BTreeMap::new(),
        compiled: None,
    };

    let mut runtime = LuaScriptRuntime::new(ScriptSide::Client, LuaSandboxConfig::default());
    let host = InMemoryHostApi::new();
    runtime
        .load_resource(&bundle, &host)
        .expect("notifications.lua must load cleanly in real Lua 5.4 sandbox");

    // 1. Valid notification call succeeds with zero ReDoS error and zero duplicate ShowNotification!
    let mut opts = std::collections::BTreeMap::new();
    opts.insert("title".to_owned(), ScriptValue::Str("  Dispatch  ".to_owned()));
    opts.insert("body".to_owned(), ScriptValue::Str("  Unit 4 responding  ".to_owned()));
    opts.insert("category".to_owned(), ScriptValue::Str("  JOB ".to_owned()));
    opts.insert("priority".to_owned(), ScriptValue::Str(" important ".to_owned()));
    let res = runtime
        .call_export("americasm-core-ui", "Notify", vec![ScriptValue::Map(opts)], &host)
        .expect("Notify export must succeed in real Lua 5.4 sandbox without ReDoS error");
    assert_eq!(res, ScriptValue::Bool(true));

    let events = host.drain_outbound_events();
    let push_events = events
        .iter()
        .filter(|e| {
            matches!(
                e,
                OutboundEvent::Local { name, .. } if name == "americasm:notifications:internal"
            )
        })
        .count();
    assert_eq!(push_events, 1, "must emit exactly one structured notification event");
    let legacy_toasts = host.drain_hud_notices();
    assert!(
        legacy_toasts.is_empty(),
        "must NOT duplicate via ShowNotification when structured TriggerEvent routing exists"
    );

    // 2. Excluded private_chat / voice channel is rejected cleanly inside Lua 5.4 sandbox.
    let mut dm_opts = std::collections::BTreeMap::new();
    dm_opts.insert("title".to_owned(), ScriptValue::Str("DM".to_owned()));
    dm_opts.insert("body".to_owned(), ScriptValue::Str("secret".to_owned()));
    dm_opts.insert("channel".to_owned(), ScriptValue::Str(" private_chat ".to_owned()));
    let dm_res = runtime
        .call_export(
            "americasm-core-ui",
            "Notify",
            vec![ScriptValue::Map(dm_opts)],
            &host,
        )
        .expect("excluded channel Notify must return false cleanly");
    assert_eq!(dm_res, ScriptValue::Bool(false));

    // 3. F07 Streamer Mode exports work cleanly in the real Lua 5.4 sandbox.
    let reg = runtime
        .call_export(
            "americasm-core-ui",
            "RegisterSensitiveUi",
            vec![
                ScriptValue::Str("  mdt-plate  ".to_owned()),
                ScriptValue::Str(" personal_id ".to_owned()),
                ScriptValue::Str("[Hidden Plate]".to_owned()),
            ],
            &host,
        )
        .expect("RegisterSensitiveUi export must execute cleanly");
    assert_eq!(reg, ScriptValue::Bool(true));

    let toggled = runtime
        .call_export("americasm-core-ui", "ToggleStreamerMode", vec![], &host)
        .expect("ToggleStreamerMode export");
    assert_eq!(toggled, ScriptValue::Bool(true));
    let active = runtime
        .call_export("americasm-core-ui", "IsStreamerModeActive", vec![], &host)
        .expect("IsStreamerModeActive export");
    assert_eq!(active, ScriptValue::Bool(true));

    // Verify every emitted `americasm:streamer:internal` event from Lua parses & applies cleanly
    // in Rust (`RegisterSensitiveUi` + `ToggleStreamerMode` -> `stateChanged`).
    let streamer_events = host.drain_outbound_events();
    let mut ctrl = americasm::streamer_mode::StreamerModeController::default();
    let mut applied = 0usize;
    for ev in streamer_events {
        if let OutboundEvent::Local {
            resource,
            name,
            args,
        } = ev
            && name == "americasm:streamer:internal"
            && let [ScriptValue::Str(action), payload] = args.as_slice()
        {
            let cmd = americasm::streamer_mode::parse_streamer_script_command(
                &resource, action, payload,
            )
            .expect("every Lua streamer:internal event must parse without UnknownAction");
            assert!(ctrl.apply_script_command(cmd));
            applied += 1;
        }
    }
    assert_eq!(applied, 2, "must parse both registerSensitiveUi and stateChanged events");
    assert!(ctrl.is_enabled(), "Lua ToggleStreamerMode must enable Rust StreamerModeController");
    assert!(ctrl.is_sensitive_ui_registered("americasm-core-ui", "mdt-plate"));
}

#[test]
fn f07_streamer_drawer_controls_and_inbox_header_never_leak_suppressed_unread_count() {
    use americasm::overlay_ui::streamer::StreamerHitAction;

    let hud = InWorldHudSnapshot::default();
    let mut canvas = OverlayCanvas::new(1280, 720);

    // Compare open inbox drawer with 1 public notice vs 1 public + 1 sensitive notice under Streamer Mode.
    let mut ui_clean = still_ui();
    ui_clean.enter_world();
    ui_clean.push_notification_at(
        req("jobs", "Dispatch", "Route ready."),
        TOAST_STAYS_UP_MS,
        100,
    );
    ui_clean.set_streamer_mode_enabled(true);
    ui_clean.set_notification_inbox_open(true);
    ui_clean.render(&mut canvas, &hud);
    let clean_pixels = canvas.pixels.clone();

    let mut ui_with_sens = still_ui();
    ui_with_sens.enter_world();
    ui_with_sens.push_notification_at(
        req("jobs", "Dispatch", "Route ready."),
        TOAST_STAYS_UP_MS,
        100,
    );
    let mut secret = req("admin", "Invite", "Secret token");
    secret.sensitive = true;
    ui_with_sens.push_notification_at(secret, TOAST_STAYS_UP_MS + 100, 101);
    ui_with_sens.set_streamer_mode_enabled(true);
    ui_with_sens.set_notification_inbox_open(true);
    ui_with_sens.render(&mut canvas, &hud);
    assert_eq!(
        canvas.pixels, clean_pixels,
        "Drawer header unread count and body must not leak suppressed sensitive notices"
    );

    // Click the rendered STREAMER MODE pill -> opens settings panel, then click Acknowledge & toggles.
    ui_clean.streamer_mode.report_unsupported_third_party_ui("old-hud");
    ui_clean.render(&mut canvas, &hud);
    let now = Instant::now();

    let pill_rect = ui_clean
        .hit_rects
        .iter()
        .find_map(|&(r, a)| {
            (a == HitAction::Streamer(StreamerHitAction::TogglePanel)).then_some(r)
        })
        .expect("Streamer pill must emit TogglePanel HitRect");
    ui_clean.on_left_click(pill_rect.x + 5, pill_rect.y + 5, now);
    assert!(ui_clean.streamer_ui.panel_open);

    let ack_rect = ui_clean
        .hit_rects
        .iter()
        .find_map(|&(r, a)| {
            (a == HitAction::Streamer(StreamerHitAction::AcknowledgeDisclaimer)).then_some(r)
        })
        .expect("Unsupported third-party banner must emit AcknowledgeDisclaimer HitRect");
    ui_clean.on_left_click(ack_rect.x + 5, ack_rect.y + 5, now);
    assert_eq!(
        ui_clean.streamer_ui.acknowledged_third_party_revision,
        Some(ui_clean.streamer_mode.third_party_revision())
    );

    ui_clean.render(&mut canvas, &hud);
    let anon_rect = ui_clean
        .hit_rects
        .iter()
        .find_map(|&(r, a)| {
            (a == HitAction::Streamer(StreamerHitAction::ToggleAnonymizeNames)).then_some(r)
        })
        .expect("Settings panel must emit ToggleAnonymizeNames HitRect");
    ui_clean.on_left_click(anon_rect.x + 5, anon_rect.y + 5, now);
    assert!(!ui_clean.streamer_mode.config().anonymize_player_names);

    // Idle dirty-flag caching skips re-rasterization even with Streamer Mode active!
    assert!(ui_clean.render_if_dirty(&mut canvas, &hud, false));
    assert!(!ui_clean.render_if_dirty(&mut canvas, &hud, false));
}

#[test]
fn f03_f07_keyboard_and_pad_under_streamer_mode_target_visible_row_never_hidden_sensitive() {
    const VK_RETURN: u32 = 0x0D;
    const VK_DELETE: u32 = 0x2E;

    let mut ui = StandaloneOverlayUi::new("");
    ui.enter_world();

    // Push public notice (id=1), then an explicit sensitive notice (id=2) and an IP-bearing
    // notice (id=3) so both hidden sensitive notices sit ahead of id=1 in raw storage.
    ui.push_notification_at(req("jobs", "Dispatch", "Route ready."), 1_000, 100);
    let mut explicit_sens = req("admin", "Invite", "Secret token");
    explicit_sens.sensitive = true;
    ui.push_notification_at(explicit_sens, 1_100, 101);
    ui.push_notification_at(
        req("net", "Server", "Connected to 203.0.113.99:30120"),
        1_200,
        102,
    );

    ui.set_streamer_mode_enabled(true);
    ui.set_notification_inbox_open(true);
    assert_eq!(ui.notification_inbox_ui.selected_idx, 0);

    // 1. Keyboard Enter must mark the VISIBLE row (id=1) read — never hidden sensitive id=3 or id=2!
    assert!(ui.on_notification_inbox_key(VK_RETURN));
    assert!(ui.notification_center.get(1).unwrap().read, "visible public entry must be marked read");
    assert!(!ui.notification_center.get(2).unwrap().read, "hidden sensitive entry must stay untouched");
    assert!(!ui.notification_center.get(3).unwrap().read, "hidden IP entry must stay untouched");

    // 2. Gamepad X must cycle resource mode for the visible row's resource ("jobs"), not "net"!
    let pad_x = PadState {
        buttons: PAD_X,
        axes: [0.0; 6],
    };
    assert!(ui.on_notification_inbox_pad(pad_x, 2_000));
    assert_eq!(
        ui.notification_center.resource_control("jobs").mode,
        ResourceNotificationMode::SilentInboxOnly
    );
    assert_eq!(
        ui.notification_center.resource_control("net").mode,
        ResourceNotificationMode::Enabled
    );

    // 3. Wheel scroll down must NOT overshoot past the single visible row.
    assert!(ui.on_notification_inbox_wheel(-120));
    assert_eq!(ui.notification_inbox_ui.scroll_offset, 0);

    // 4. Keyboard Delete must dismiss the visible row (id=1), leaving hidden id=2 & id=3 intact
    //    for instant restoration when Streamer Mode is turned off!
    assert!(ui.on_notification_inbox_key(VK_DELETE));
    assert!(ui.notification_center.get(1).is_none());
    assert!(ui.notification_center.get(2).is_some());
    assert!(ui.notification_center.get(3).is_some());
}

#[test]
fn f03_live_overlay_input_opens_navigates_clears_excludes_pm_and_never_conflicts_with_f8() {
    use americasm::overlay_input::{
        InputTracker, NuiInputGate, VK_DOWN, VK_F1, VK_F8, WM_KEYDOWN,
        process_window_message_with_nui,
    };
    use std::time::Instant;

    let mut ui = StandaloneOverlayUi::new("");
    ui.enter_world();
    let mut tracker = InputTracker::default();
    let gate = NuiInputGate::default();
    let now = Instant::now();

    // Private messages & whispers are excluded even via legacy ShowNotification/push_toast!
    ui.push_toast("[PM] Alice: secret meetup".to_owned());
    ui.push_toast("[Whisper] Bob: hidden coords".to_owned());
    ui.push_toast("Garage: Vehicle stored.".to_owned());
    ui.push_toast("Bank: Salary paid.".to_owned());
    assert_eq!(
        ui.notification_center.len(),
        2,
        "private chat / whisper lines must never enter notification inbox"
    );

    // Pressing F1 opens the advertised inbox via overlay_input.rs!
    let res_open = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        gate,
        WM_KEYDOWN,
        VK_F1 as usize,
        0,
        None,
        (1280, 720),
        now,
        || None,
    );
    assert!(res_open.consumed);
    assert!(ui.notification_inbox_ui.open);
    assert!(ui.captures_input());

    // Navigate down with Down arrow.
    let res_down = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        gate,
        WM_KEYDOWN,
        VK_DOWN as usize,
        0,
        None,
        (1280, 720),
        now,
        || None,
    );
    assert!(res_down.consumed);
    assert_eq!(ui.notification_inbox_ui.selected_idx, 1);

    // F8 ALWAYS toggles console without conflict even while inbox is open!
    let res_f8 = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        gate,
        WM_KEYDOWN,
        VK_F8 as usize,
        0,
        None,
        (1280, 720),
        now,
        || None,
    );
    assert!(res_f8.consumed);
    assert!(ui.console_open, "F8 must never conflict with notification inbox");
    // Close console with F8 again.
    let _ = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        gate,
        WM_KEYDOWN,
        VK_F8 as usize,
        0,
        None,
        (1280, 720),
        now,
        || None,
    );
    assert!(!ui.console_open);

    // Press 'C' (0x43) to clear the inbox!
    let res_clear = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        gate,
        WM_KEYDOWN,
        0x43,
        0,
        None,
        (1280, 720),
        now,
        || None,
    );
    assert!(res_clear.consumed);
    assert!(
        ui.notification_center.is_empty(),
        "C key must clear the inbox"
    );

    // Pressing F1 again closes the inbox.
    let res_close = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        gate,
        WM_KEYDOWN,
        VK_F1 as usize,
        0,
        None,
        (1280, 720),
        now,
        || None,
    );
    assert!(res_close.consumed);
    assert!(!ui.notification_inbox_ui.open);
}

#[test]
fn f03_real_core_ui_manifest_loads_palette_and_notifications_scripts() {
    let manifest_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../resources/americasm-core-ui/resource.toml");
    let manifest = americasm_resources::ResourceManifest::load(&manifest_path)
        .expect("real americasm-core-ui resource.toml must parse and validate");
    assert!(
        manifest
            .scripts
            .client
            .iter()
            .any(|s| s == "client/notifications.lua"),
        "real manifest must list client/notifications.lua: {:?}",
        manifest.scripts.client
    );
    assert!(
        manifest
            .scripts
            .client
            .iter()
            .any(|s| s == "client/palette.lua"),
        "real manifest must list client/palette.lua: {:?}",
        manifest.scripts.client
    );
}

#[test]
fn f07_unclassified_nui_hidden_by_default_single_toggle_owner_and_clean_restoration() {
    use americasm::overlay_input::{
        InputTracker, NuiInputGate, VK_PGDN, WM_KEYDOWN, process_window_message_with_nui,
    };
    use americasm_resources::manifest::NuiPrivacyClass;
    use std::time::Instant;

    let mut ui = StandaloneOverlayUi::new("");
    ui.enter_world();
    ui.streamer_mode
        .register_nui_resource_privacy("hud-speedo", NuiPrivacyClass::Safe);
    ui.streamer_mode
        .register_nui_resource_privacy("legacy-phone", NuiPrivacyClass::Unclassified);
    ui.streamer_mode
        .register_nui_resource_privacy("bank-panel", NuiPrivacyClass::Sensitive);

    // Off by default -> all NUI surfaces visible.
    assert!(!ui.streamer_mode.is_enabled());
    assert!(!ui.streamer_mode.should_hide_nui_resource("hud-speedo"));
    assert!(!ui.streamer_mode.should_hide_nui_resource("legacy-phone"));
    assert!(!ui.streamer_mode.should_hide_nui_resource("bank-panel"));
    assert!(!ui.streamer_mode.should_hide_nui_resource("unknown-res"));

    // F11 (0x7A) belongs to americasm-voice-ui -> must NOT toggle Streamer Mode!
    let mut tracker = InputTracker::default();
    let gate = NuiInputGate::default();
    let now = Instant::now();
    let res_f11 = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        gate,
        WM_KEYDOWN,
        0x7A,
        0,
        None,
        (1280, 720),
        now,
        || None,
    );
    assert!(!res_f11.consumed, "F11 must stay free for voice range cycle");
    assert!(!ui.streamer_mode.is_enabled());

    // PGDN (0x22) toggles Streamer Mode ON via single owner in overlay_input.rs!
    let res_on = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        gate,
        WM_KEYDOWN,
        VK_PGDN as usize,
        0,
        None,
        (1280, 720),
        now,
        || None,
    );
    assert!(res_on.consumed);
    assert!(ui.streamer_mode.is_enabled());

    // Safe NUI remains visible; Unclassified, unknown, and Sensitive NUI are hidden by default!
    assert!(!ui.streamer_mode.should_hide_nui_resource("hud-speedo"));
    assert!(ui.streamer_mode.should_hide_nui_resource("legacy-phone"));
    assert!(ui.streamer_mode.should_hide_nui_resource("bank-panel"));
    assert!(ui.streamer_mode.should_hide_nui_resource("unknown-res"));
    assert!(
        ui.streamer_mode
            .unsupported_third_party_iter()
            .any(|r| r == "legacy-phone"),
        "unclassified NUI must be surfaced as outside platform privacy control"
    );

    // Toggling PGDN OFF immediately restores every NUI surface cleanly!
    let res_off = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        gate,
        WM_KEYDOWN,
        VK_PGDN as usize,
        0,
        None,
        (1280, 720),
        now,
        || None,
    );
    assert!(res_off.consumed);
    assert!(!ui.streamer_mode.is_enabled());
    assert!(!ui.streamer_mode.should_hide_nui_resource("legacy-phone"));
    assert!(!ui.streamer_mode.should_hide_nui_resource("bank-panel"));
    assert!(!ui.streamer_mode.should_hide_nui_resource("unknown-res"));
}

#[test]
fn qa_p0_3_streamer_mode_hides_unclassified_and_sensitive_nui_frames_blocks_messages_and_restores() {
    use americasm::client_resources::ClientResourceManager;
    use americasm::overlay_d3d12;
    use americasm::streamer_mode::StreamerScriptCommand;
    use americasm_resources::ResourceBundle;

    let tmp = std::env::temp_dir().join(format!("americasm_qa_p0_3_nui_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);

    let make_nui_bundle = |name: &str, privacy_str: &str, lua: &str| -> ResourceBundle {
        let dir = tmp.join(name);
        std::fs::create_dir_all(dir.join("client")).unwrap();
        std::fs::create_dir_all(dir.join("ui")).unwrap();
        std::fs::write(
            dir.join("resource.toml"),
            format!(
                r#"[resource]
api_version = 2
name = "{name}"
version = "1.0.0"

[capabilities]
nui = true

[scripts]
client = ["client/main.lua"]

[nui]
page = "ui/index.html"
layer = "modal"
cursor_allowed = true
privacy = "{privacy_str}"
files = ["ui/index.html"]
"#
            ),
        )
        .unwrap();
        std::fs::write(dir.join("client/main.lua"), lua).unwrap();
        std::fs::write(
            dir.join("ui/index.html"),
            "<!doctype html><html><body>ok</body></html>",
        )
        .unwrap();
        ResourceBundle::load_from_dir(&dir).expect("load temp nui bundle")
    };

    // Ensure clean baseline: Streamer Mode OFF.
    overlay_d3d12::apply_streamer_command(StreamerScriptCommand::SetEnabled(false));
    let mut mgr = ClientResourceManager::new();
    let ping_lua = r#"
        AddEventHandler("qa:ping", function()
            -- Untrusted third-party resource trying to turn Streamer Mode OFF must be ignored!
            TriggerEvent("americasm:streamer:internal", "setEnabled", false)
            SendNUIMessage({ type = "secret", token = "live-secret" })
            SetNuiFocus(true, true)
        end)
    "#;
    mgr.load_verified_bundle(make_nui_bundle("qa-safe-hud", "safe", ping_lua))
        .expect("load safe nui");
    mgr.load_verified_bundle(make_nui_bundle("qa-unclassified-phone", "unclassified", ping_lua))
        .expect("load unclassified nui");
    mgr.load_verified_bundle(make_nui_bundle("qa-sensitive-bank", "sensitive", ping_lua))
        .expect("load sensitive nui");

    assert!(!mgr.is_nui_frame_hidden("qa-safe-hud"));
    assert!(!mgr.is_nui_frame_hidden("qa-unclassified-phone"));
    assert!(!mgr.is_nui_frame_hidden("qa-sensitive-bank"));

    // Enable Streamer Mode: Unclassified & Sensitive frames hide immediately; Safe stays visible!
    overlay_d3d12::apply_streamer_command(StreamerScriptCommand::SetEnabled(true));
    assert!(mgr.sync_streamer_nui_visibility());
    assert!(!mgr.is_nui_frame_hidden("qa-safe-hud"));
    assert!(mgr.is_nui_frame_hidden("qa-unclassified-phone"));
    assert!(mgr.is_nui_frame_hidden("qa-sensitive-bank"));

    // Drain any prior messages, then fire `qa:ping` across all 3 resources while Streamer Mode is ON.
    let _ = mgr.nui_mut().drain_outbound_resource_messages();
    let _ = mgr.dispatch_local_event("qa:ping", Vec::new());
    let delivered = mgr.nui_mut().drain_outbound_resource_messages();
    assert!(
        delivered.iter().any(|(r, _)| r == "qa-safe-hud"),
        "Safe NUI must still receive SendNUIMessage in Streamer Mode"
    );
    assert!(
        !delivered.iter().any(|(r, _)| r == "qa-unclassified-phone"),
        "Unclassified NUI must NOT receive SendNUIMessage while hidden in Streamer Mode"
    );
    assert!(
        !delivered.iter().any(|(r, _)| r == "qa-sensitive-bank"),
        "Sensitive NUI must NOT receive SendNUIMessage while hidden in Streamer Mode"
    );
    assert_ne!(mgr.nui().focus_owner(), Some("qa-unclassified-phone"));
    assert_ne!(mgr.nui().focus_owner(), Some("qa-sensitive-bank"));
    assert!(
        overlay_d3d12::is_streamer_mode_enabled(),
        "untrusted third-party resource must NOT be able to disable Streamer Mode via local bridge event"
    );

    // Turn Streamer Mode OFF -> all NUI frames restore cleanly!
    overlay_d3d12::apply_streamer_command(StreamerScriptCommand::SetEnabled(false));
    assert!(mgr.sync_streamer_nui_visibility());
    assert!(!mgr.is_nui_frame_hidden("qa-safe-hud"));
    assert!(!mgr.is_nui_frame_hidden("qa-unclassified-phone"));
    assert!(!mgr.is_nui_frame_hidden("qa-sensitive-bank"));

    let _ = std::fs::remove_dir_all(&tmp);
}
