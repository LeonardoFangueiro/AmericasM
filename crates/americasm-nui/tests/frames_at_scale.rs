//! Resource pages with no frame limit: lazy loading, focus leases, callback strict mode, load
//! reports, cleanup and the page-origin request path.

use americasm_nui::{
    DuiInput, FrameStatus, NuiCallbackRequest, NuiCallbackRoute, NuiFrameOptions, NuiFrameStage,
    NuiHostCmd, NuiLayer, NuiManager, STRICT_NUI_FRAME_CSP, STRICT_NUI_ORIGIN_FRAME_CSP,
    VirtualAssetResponse, frame_origin, frame_origin_label,
    frame_origin_url, parse_frame_status_message, resolve_virtual_request,
};
use americasm_nui::webview2::encode_host_cmd_json;

fn page(res: &str) -> String {
    format!("https://americasm-nui.local/{res}/index.html")
}

fn mount(nui: &mut NuiManager, res: &str) {
    nui.mount_frame(res, &page(res), NuiLayer::Hud).unwrap();
}

fn status(res: &str, event: &str, ms: u64) -> FrameStatus {
    FrameStatus {
        resource: res.to_owned(),
        event: event.to_owned(),
        ms,
        rev: 0,
    }
}

fn req(sender: &str, target: &str, id: u64) -> NuiCallbackRequest {
    NuiCallbackRequest {
        resource: sender.to_owned(),
        callback: "doThing".to_owned(),
        req_id: id,
        payload_json: "{}".to_owned(),
        target: target.to_owned(),
    }
}

#[test]
fn any_number_of_pages_mount_load_and_clean_up() {
    for n in [1usize, 16, 17, 32, 50, 100] {
        let mut nui = NuiManager::new_headless();
        let names: Vec<String> = (0..n).map(|i| format!("res_{i:03}")).collect();
        for name in &names {
            mount(&mut nui, name);
        }
        assert_eq!(nui.mounted_frame_count(), n, "{n} pages");
        let s = nui.stats();
        assert_eq!((s.registered, s.created, s.lazy_unused), (n, n, 0));

        for (i, name) in names.iter().enumerate() {
            nui.apply_frame_status(&status(name, "loading", 0));
            nui.apply_frame_status(&status(name, "loaded", 10 + i as u64));
        }
        let s = nui.stats();
        assert_eq!(s.loaded, n);
        assert_eq!(s.max_load_ms, Some(10 + n as u64 - 1));

        // Every page has its own origin.
        let origins: std::collections::BTreeSet<String> =
            nui.frame_infos().into_iter().map(|f| f.origin).collect();
        assert_eq!(origins.len(), n);

        for name in &names {
            nui.send_nui_message_to(name, r#"{"type":"ping"}"#).unwrap();
        }
        assert_eq!(nui.stats().messages_sent, n as u64);

        for name in &names {
            nui.unregister_resource(name);
        }
        assert_eq!(nui.mounted_frame_count(), 0);
        let s = nui.stats();
        assert_eq!(
            (s.registered, s.created, s.loaded, s.messages_sent, s.focus_leases),
            (0, 0, 0, 0, 0)
        );
        assert!(nui.frame_infos().is_empty());
    }
}

#[test]
fn a_lazy_page_loads_on_first_message_focus_or_reload() {
    let lazy = NuiFrameOptions {
        lazy: true,
        ..NuiFrameOptions::default()
    };
    let mut nui = NuiManager::new_headless();
    for r in ["by_msg", "by_focus", "by_reload", "unused"] {
        nui.set_frame_options(r, lazy);
        mount(&mut nui, r);
        assert!(!nui.is_frame_activated(r));
        assert_eq!(nui.frame_stage(r), Some(NuiFrameStage::Registered));
    }
    assert_eq!(nui.stats().lazy_unused, 4);
    // A broadcast does not load lazy pages.
    nui.send_nui_message(r#"{"type":"theme","dark":true}"#).unwrap();
    assert_eq!(nui.stats().lazy_unused, 4);

    nui.send_nui_message_to("by_msg", r#"{"type":"open"}"#).unwrap();
    nui.set_nui_focus_for("by_focus", true, true);
    nui.reload_frame("by_reload").unwrap();
    for r in ["by_msg", "by_focus", "by_reload"] {
        assert!(nui.is_frame_activated(r), "{r}");
    }
    assert!(!nui.is_frame_activated("unused"));
    let s = nui.stats();
    assert_eq!((s.created, s.lazy_unused), (3, 1));
    // Load reports for a page not created yet are ignored.
    nui.apply_frame_status(&status("unused", "loaded", 5));
    assert_eq!(nui.frame_stage("unused"), Some(NuiFrameStage::Registered));
}

#[test]
fn focus_leases_stack_and_hand_input_back() {
    let mut nui = NuiManager::new_headless();
    for r in ["hud", "phone", "menu"] {
        mount(&mut nui, r);
    }
    nui.set_nui_focus_keep_input_for("phone", true);
    nui.set_nui_focus_for("phone", true, true);
    assert_eq!(nui.focus_owner(), Some("phone"));
    assert!(nui.focus().keep_input);

    nui.set_nui_focus_for("menu", true, true);
    assert_eq!(nui.focus_owner(), Some("menu"));
    assert!(!nui.focus().keep_input);
    assert_eq!(nui.focus_stack(), vec!["phone", "menu"]);

    // A page that does not hold a lease cannot release someone else's.
    nui.set_nui_focus_for("hud", false, false);
    assert_eq!(nui.focus_owner(), Some("menu"));

    nui.set_nui_focus_for("menu", false, false);
    assert_eq!(nui.focus_owner(), Some("phone"));
    assert!(nui.focus().keep_input, "phone keeps its own keep_input");

    // A stopped resource never keeps input.
    assert!(nui.unregister_resource("phone"));
    assert_eq!(nui.focus_owner(), None);
    assert!(!nui.focus().has_focus);
    assert!(nui.focus_stack().is_empty());
}

#[test]
fn callback_strict_mode_routes_like_the_manifest_says() {
    let mut nui = NuiManager::new_headless();
    for r in ["bank", "phone", "open_api"] {
        mount(&mut nui, r);
    }
    nui.set_frame_options(
        "open_api",
        NuiFrameOptions {
            callback_strict_mode: false,
            ..NuiFrameOptions::default()
        },
    );
    let running = |name: &str| {
        ["bank", "phone", "open_api"]
            .into_iter()
            .find(|r| r.eq_ignore_ascii_case(name))
            .map(str::to_owned)
    };
    let own = NuiCallbackRoute::Dispatch {
        resource: "bank".to_owned(),
    };
    assert_eq!(nui.route_callback(&req("bank", "", 1), running), own);
    assert_eq!(nui.route_callback(&req("bank", "BANK", 2), running), own);
    assert!(matches!(
        nui.route_callback(&req("phone", "bank", 3), running),
        NuiCallbackRoute::Refused { status: 403, .. }
    ));
    assert_eq!(
        nui.route_callback(&req("phone", "open_api", 4), running),
        NuiCallbackRoute::Dispatch {
            resource: "open_api".to_owned()
        }
    );
    assert!(matches!(
        nui.route_callback(&req("phone", "gone", 5), running),
        NuiCallbackRoute::Refused { status: 404, .. }
    ));
    let s = nui.stats();
    assert_eq!((s.callbacks_received, s.callbacks_refused), (5, 2));
}

#[test]
fn a_browser_crash_marks_created_pages_and_counts() {
    let mut nui = NuiManager::new_headless();
    nui.set_frame_options(
        "later",
        NuiFrameOptions {
            lazy: true,
            ..NuiFrameOptions::default()
        },
    );
    mount(&mut nui, "now");
    mount(&mut nui, "later");
    nui.apply_frame_status(&status("now", "loaded", 3));
    nui.apply_frame_status(&status("*", "crashed", 0));
    assert_eq!(nui.frame_stage("now"), Some(NuiFrameStage::Crashed));
    assert_eq!(nui.frame_stage("later"), Some(NuiFrameStage::Registered));
    assert_eq!(nui.stats().crashes, 1);
    nui.apply_frame_status(&status("now", "loaded", 4));
    assert_eq!(nui.frame_stage("now"), Some(NuiFrameStage::Loaded));
    // Unknown events change nothing.
    nui.apply_frame_status(&status("now", "exploded", 4));
    assert_eq!(nui.frame_stage("now"), Some(NuiFrameStage::Loaded));
}

#[test]
fn dui_input_is_only_accepted_for_a_live_dui() {
    let mut nui = NuiManager::new_headless();
    let input = |id| NuiHostCmd::DuiInput {
        id,
        input: DuiInput::Move { x: 4, y: 5 },
    };
    assert!(!nui.send_dui_cmd(input(7)));
    assert!(nui.send_dui_cmd(NuiHostCmd::MountDui {
        id: 7,
        url: page("screen"),
        w: 512,
        h: 256,
    }));
    assert!(nui.send_dui_cmd(input(7)));
    assert!(nui.send_dui_cmd(NuiHostCmd::UnmountDui { id: 7 }));
    assert!(!nui.send_dui_cmd(input(7)));
}

#[test]
fn new_host_commands_encode_for_the_shell() {
    let enc = |cmd| encode_host_cmd_json(&cmd).unwrap();
    assert_eq!(
        enc(NuiHostCmd::CallbackRefused {
            resource: "bank".to_owned(),
            req_id: 9,
            status: 403
        }),
        r#"{"type":"__host:reply","resource":"bank","reqId":9,"ok":false,"status":403,"dataJson":"null"}"#
    );
    assert_eq!(
        enc(NuiHostCmd::DuiInput {
            id: 3,
            input: DuiInput::Wheel { dx: 0, dy: -120 }
        }),
        r#"{"type":"__host:duiInput","id":3,"input":{"kind":"wheel","dx":0,"dy":-120}}"#
    );
    assert_eq!(
        enc(NuiHostCmd::DuiInput {
            id: 3,
            input: DuiInput::Down { button: 2 }
        }),
        r#"{"type":"__host:duiInput","id":3,"input":{"kind":"down","button":2}}"#
    );
    assert_eq!(enc(NuiHostCmd::RequestStats), r#"{"type":"__host:stats"}"#);
    assert_eq!(DuiInput::button_from_name(" Right "), Some(2));
    assert_eq!(DuiInput::button_from_name("x1"), None);
}

#[test]
fn frame_status_reports_are_validated() {
    let ok = parse_frame_status_message(
        "https://americasm-nui.local",
        r#"{"__nuiFrameStatus":true,"resource":"bank","event":"loaded","ms":12,"rev":1}"#,
    )
    .unwrap();
    assert_eq!((ok.resource.as_str(), ok.event.as_str(), ok.ms), ("bank", "loaded", 12));
    assert!(
        parse_frame_status_message(
            "https://evil.example",
            r#"{"__nuiFrameStatus":true,"resource":"bank","event":"loaded","ms":1,"rev":0}"#
        )
        .is_err()
    );
    assert!(
        parse_frame_status_message(
            "https://americasm-nui.local",
            r#"{"__nuiFrameStatus":true,"resource":"../x","event":"loaded","ms":1,"rev":0}"#
        )
        .is_err()
    );
}

#[test]
fn page_origin_requests_serve_the_resources_own_files_only() {
    let label = frame_origin_label("My_Bank");
    assert!(label.starts_with("my-bank-") && label.len() == "my-bank-".len() + 8);
    assert_ne!(frame_origin("bank"), frame_origin("bank2"));
    let url = frame_origin_url(&page("bank")).unwrap();
    assert_eq!(url, format!("{}/bank/index.html", frame_origin("bank")));

    let resolve = |uri: &str| {
        assert!(uri.starts_with("https://americasm-nui.local/"), "{uri}");
        Ok(VirtualAssetResponse {
            content_type: "text/html",
            csp_header: STRICT_NUI_FRAME_CSP,
            x_content_type_options: "nosniff",
            referrer_policy: "no-referrer",
            blake3_hex: String::new(),
            body: uri.as_bytes().to_vec(),
        })
    };
    let own = resolve_virtual_request(&resolve, &url).unwrap();
    assert_eq!(own.csp_header, STRICT_NUI_ORIGIN_FRAME_CSP);
    assert_eq!(own.body, page("bank").into_bytes());
    // The shared host keeps its policy.
    let shared = resolve_virtual_request(&resolve, &page("bank")).unwrap();
    assert_eq!(shared.csp_header, STRICT_NUI_FRAME_CSP);
    // One resource's origin cannot read another resource's files.
    let other = format!("{}/phone/index.html", frame_origin("bank"));
    assert!(resolve_virtual_request(&resolve, &other).is_none());
    assert!(resolve_virtual_request(&resolve, "https://example.com/bank/index.html").is_none());
}

/// `SetNuiZindex` moves a page in the stacking order without reloading it, and never above the
/// loading screen.
#[test]
fn set_frame_z_index_moves_a_page_in_place() {
    let mut nui = NuiManager::new_headless();
    mount(&mut nui, "a");
    mount(&mut nui, "b");
    let rev = nui.mounted_frames().iter().find(|f| f.resource == "a").unwrap().rev;
    assert!(nui.set_frame_z_index("a", 450));
    let frames = nui.mounted_frames();
    assert_eq!(frames.last().unwrap().resource, "a", "a is now in front");
    let a = frames.iter().find(|f| f.resource == "a").unwrap();
    assert_eq!((a.z_index, a.rev), (450, rev), "same page, new z-index");
    assert!(nui.set_frame_z_index("a", 5000));
    let a = nui.mounted_frames().into_iter().find(|f| f.resource == "a").unwrap();
    assert_eq!(a.z_index, americasm_nui::NUI_MAX_SCRIPT_Z_INDEX);
    assert!(!nui.set_frame_z_index("nope", 10));
}
