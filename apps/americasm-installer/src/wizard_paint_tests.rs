use super::*;

fn offscreen(name: &str, w: i32, h: i32, paint: impl FnOnce(*mut core::ffi::c_void)) -> Vec<u8> {
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS, GdiFlush,
    };
    // SAFETY: the display-compatible DC and its selected bitmap are local to this fixture.
    unsafe {
        let dc = CreateCompatibleDC(null_mut());
        assert!(!dc.is_null());
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut bits = null_mut();
        let dib = CreateDIBSection(
            dc,
            &raw const bmi,
            DIB_RGB_COLORS,
            &raw mut bits,
            null_mut(),
            0,
        );
        assert!(!dib.is_null() && !bits.is_null());
        let old = SelectObject(dc, dib);
        paint(dc);
        GdiFlush();
        let buf =
            std::slice::from_raw_parts(bits.cast::<u8>(), usize::try_from(w * h * 4).unwrap());
        if let Some(dir) = std::env::var_os("AMERICASM_UI_CAPTURE") {
            let frame = PathBuf::from(dir).join(format!("{name}-{w}x{h}.bgra"));
            std::fs::write(frame, buf).expect("save offscreen fixture");
        }
        let painted = buf.chunks_exact(4).any(|pixel| pixel[..3] != buf[..3]);
        let pixels = buf.to_vec();
        SelectObject(dc, old);
        DeleteObject(dib);
        DeleteDC(dc);
        assert!(painted, "empty offscreen frame");
        pixels
    }
}

#[test]
fn setup_pages_are_visible_offscreen() {
    for dpi in [96, 120, 144, 192] {
        check_setup(dpi);
    }
}

fn check_setup(dpi: u32) {
    let (w, h) = (scale(WIZARD_CLIENT_W, dpi), scale(WIZARD_CLIENT_H, dpi));
    let mut wizard = WizardState::new(None, vec![]);
    wizard.target_dir = PathBuf::from(r"C:\Games\Multiplayer");
    wizard.validation = FolderValidation::Valid {
        has_larp_exe: true,
        has_game_dir_txt: true,
        existing_version: None,
        summary: "Found your launcher (VODKA). Ready to install.".into(),
    };
    wizard.detected_candidates = vec![wizard.target_dir.clone()];
    wizard.status_headline = "Installing client files".into();
    wizard.log_lines = vec![
        "Verifying download".into(),
        "Installing client files".into(),
    ];
    wizard.outcome = Some(WizardOutcome::Installed {
        version: env!("CARGO_PKG_VERSION").into(),
        blake3_short: "sample".into(),
        already_up_to_date: false,
        shortcuts_created: 1,
    });
    let mut setup = WizardWindowState {
        hwnd: null_mut(),
        edit_hwnd: null_mut(),
        edit_bg_brush: null_mut(),
        icon_small: null_mut(),
        dpi,
        fonts: FontSet::create(dpi),
        wizard,
        pubkey_override: None,
        force_install: false,
        display_progress: 62.0,
        hits: vec![],
        hovered: None,
        pressed: None,
        focus: None,
        focus_visible: false,
        tracking_mouse: false,
        suppress_edit_change: false,
        launch_after_close: false,
        launch_just_updated: false,
        open_hub_after_close: false,
        candidate_tags: vec!["VODKA · Installed".to_owned()],
        details_copied: false,
        shortcut_summary: "Desktop".into(),
        validation_gen: 0,
        validation_pending: false,
        pending_validate_dir: None,
        validation_tx: None,
        detect_running: false,
        auto_prefill_eligible: false,
        user_edited_path: false,
    };
    for page in [
        WizardPage::Welcome,
        WizardPage::InstallFolder,
        WizardPage::Progress,
        WizardPage::Complete,
    ] {
        setup.wizard.page = page;
        offscreen(&format!("setup-{page:?}"), w, h, |dc| {
            setup.paint(dc, mk_rect(0, 0, w, h))
        });
        for hit in &setup.hits {
            let r = hit.rect;
            assert!(
                r.left >= 0 && r.top >= 0 && r.right <= w && r.bottom <= h,
                "control outside {page:?}"
            );
        }
    }

    setup.wizard.page = WizardPage::Welcome;
    setup.wizard.mode = WizardMode::ExistingInstall {
        installed_version: Some(env!("CARGO_PKG_VERSION").into()),
        signature_valid: Some(true),
    };
    setup.wizard.action = WizardAction::Update;
    offscreen("maintenance", w, h, |dc| {
        setup.paint(dc, mk_rect(0, 0, w, h))
    });
    let (w, h) = (scale(SPLASH_CLIENT_W, dpi), scale(SPLASH_CLIENT_H, dpi));
    let mut splash = SplashState {
        hwnd: null_mut(),
        icon: null_mut(),
        dpi,
        fonts: FontSet::create(dpi),
        target_dir: PathBuf::new(),
        pubkey_override: None,
        connect_target: None,
        check_updates: false,
        target_pct: 65,
        display_pct: 65.0,
        status: "Starting the game".into(),
        note: None,
        warning: None,
        watching: false,
        pending_watch: None,
        error_message: None,
        game_closed: false,
        details_copied: false,
        hits: vec![],
        hovered: None,
        pressed: None,
        focus: None,
        focus_visible: false,
        tracking_mouse: false,
    };
    offscreen("launch", w, h, |dc| unsafe {
        splash.paint(dc, w, h);
    });
    splash.error_message = Some("Launch failed".into());
    splash.game_closed = true;
    offscreen("launch-error", w, h, |dc| unsafe {
        splash.paint(dc, w, h);
    });
}

#[test]
fn secondary_labels_and_error_text_stay_legible() {
    fn luminance(c: COLORREF) -> f64 {
        let channel = |shift: u32| {
            let code = f64::from((c >> shift) & 255) / 255.0;
            if code <= 0.04045 {
                code / 12.92
            } else {
                ((code + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(0) + 0.7152 * channel(8) + 0.0722 * channel(16)
    }
    for fg in [
        COL_TEXT_MUTED,
        COL_STATUS_DANGER,
        COL_ACCENT_BLUE,
        COL_TEXT_SECONDARY,
        COL_STATUS_OK,
        COL_STATUS_WARN,
    ] {
        for bg in [
            COL_BG_TOPBAR,
            COL_BG_CANVAS,
            COL_BG_SURFACE,
            COL_BG_INSET,
            COL_BG_SURFACE_HOVER,
        ] {
            let ratio = (luminance(fg) + 0.05) / (luminance(bg) + 0.05);
            assert!(
                ratio >= 4.5,
                "COLORREF {fg:06x} on {bg:06x} is {ratio:.2}:1"
            );
        }
    }
}

#[test]
fn scaled_cover_preserves_average_color() {
    let source = include_bytes!("../../../assets/causeway.pal8");
    let (indices, palette) = source.split_at(880 * 400);
    let frame = offscreen("cover", 440, 200, |dc| unsafe {
        assert!(cover::draw(dc, mk_rect(0, 0, 440, 200)));
    });
    for channel in 0..3 {
        let expected = indices
            .iter()
            .map(|idx| u64::from(palette[usize::from(*idx) * 4 + channel]))
            .sum::<u64>()
            / indices.len() as u64;
        let actual = frame
            .chunks_exact(4)
            .map(|p| u64::from(p[channel]))
            .sum::<u64>()
            / (440 * 200);
        assert!(
            expected.abs_diff(actual) <= 3,
            "channel {channel}: {expected} became {actual}"
        );
    }
}
