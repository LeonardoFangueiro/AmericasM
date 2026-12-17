use std::collections::HashMap;
use std::path::Path;

use americasm::discovery::{
    MIN_TITLE_IMAGE_SIZE, MappedPeInfo, ResolvedHostCore, ResolvedPauseUi, parse_mapped_pe_info,
};
use americasm::isolation::{
    DEFAULT_TITLE_ID_DIR, IDENTITY_KEY_FILENAME, MARKER_FILENAME, is_mp_enabled_with_env,
    resolve_config_path_with_env, resolve_data_dir_with_env, resolve_identity_key_path_with_env,
};
use americasm::pause_ui::{
    BLOCKED_PAUSE_APPS, FwuiNodeSnapshot, PauseUiVtables, TOP_BAR_LB_HASH, TOP_BAR_RB_HASH,
    UI_APP_MAP, UI_APP_PAUSE_MENU, UI_APP_SETTINGS_MENU, criminal_profile_purge_active,
    criminal_profile_purge_enabled, deactivate, is_blocked_pause_app,
    is_protected_map_or_header_label, is_sp_pause_tab_label, map_filter_rail_enabled,
    pause_sp_tabs_enabled, pause_ui_hooks_enabled, plan_pause_scene_hides, story_hud_purge_active,
    story_hud_purge_enabled, sync_switches,
};
use americasm::runtime::{
    STORY_DENY_HASHES, STORY_RESTARTED_SCRIPT, refuse_script_thread, sweep_story_blips_at,
    untag_ptr,
};
use americasm::{cta_mp_attach, cta_mp_connect, cta_mp_disconnect, cta_mp_status_json};
use americasm_proto::{ClientTransport, SpDisableSwitches};

fn build_synthetic_pe64_header(
    size_of_image: u32,
    opt_magic: u16,
    text_va: u32,
    text_vs: u32,
) -> Vec<u8> {
    let mut hdr = vec![0u8; 0x1000];
    hdr[0..2].copy_from_slice(b"MZ");
    let lfanew: usize = 0x80;
    hdr[0x3c..0x40].copy_from_slice(&(lfanew as u32).to_le_bytes());
    hdr[lfanew..lfanew + 4].copy_from_slice(b"PE\0\0");
    // NumberOfSections = 1
    hdr[lfanew + 6..lfanew + 8].copy_from_slice(&1u16.to_le_bytes());
    // SizeOfOptionalHeader = 0xF0
    let opt_size: usize = 0xF0;
    hdr[lfanew + 20..lfanew + 22].copy_from_slice(&(opt_size as u16).to_le_bytes());
    let opt_off = lfanew + 24;
    hdr[opt_off..opt_off + 2].copy_from_slice(&opt_magic.to_le_bytes());
    hdr[opt_off + 56..opt_off + 60].copy_from_slice(&size_of_image.to_le_bytes());

    let sec_off = opt_off + opt_size;
    hdr[sec_off..sec_off + 8].copy_from_slice(b".text\0\0\0");
    hdr[sec_off + 8..sec_off + 12].copy_from_slice(&text_vs.to_le_bytes());
    hdr[sec_off + 12..sec_off + 16].copy_from_slice(&text_va.to_le_bytes());
    hdr
}

#[test]
fn sp_isolation_gate_blocks_by_default_and_honors_env_and_marker() {
    assert!(!is_mp_enabled_with_env(None, None, None));
    assert!(is_mp_enabled_with_env(Some("1"), None, None));
    assert!(is_mp_enabled_with_env(None, Some("1"), None));
    assert!(is_mp_enabled_with_env(Some("true"), None, None));
    assert!(!is_mp_enabled_with_env(Some("0"), None, None));

    let temp_dir = std::env::temp_dir()
        .join(format!("americasm-client-asi-test-marker-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp_dir);
    std::fs::create_dir_all(&temp_dir).unwrap();

    // Without marker file -> disabled.
    assert!(!is_mp_enabled_with_env(None, None, Some(&temp_dir)));

    // With `cta-mp.enabled` marker file -> enabled (unless env explicitly disables via `0`).
    std::fs::write(temp_dir.join(MARKER_FILENAME), "enabled\n").unwrap();
    assert!(is_mp_enabled_with_env(None, None, Some(&temp_dir)));
    assert!(!is_mp_enabled_with_env(Some("0"), None, Some(&temp_dir)));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn parse_mapped_pe_info_validates_64bit_large_images_and_rejects_small_dlls() {
    let valid = build_synthetic_pe64_header(128 * 1024 * 1024, 0x020B, 0x1000, 0x0500_0000);
    assert_eq!(
        parse_mapped_pe_info(&valid),
        Some(MappedPeInfo {
            size_of_image: 128 * 1024 * 1024,
            text_rva: 0x1000,
            text_virtual_size: 0x0500_0000,
        })
    );

    // Reject < 64 MiB regular system/mod DLLs.
    let small = build_synthetic_pe64_header(
        (MIN_TITLE_IMAGE_SIZE as u32) - 0x1000,
        0x020B,
        0x1000,
        0x10_0000,
    );
    assert_eq!(parse_mapped_pe_info(&small), None);

    // Reject 32-bit PE32 optional header.
    let pe32 = build_synthetic_pe64_header(128 * 1024 * 1024, 0x010B, 0x1000, 0x10_0000);
    assert_eq!(parse_mapped_pe_info(&pe32), None);

    // Reject non-MZ buffer.
    let mut bad = valid;
    bad[0] = b'X';
    assert_eq!(parse_mapped_pe_info(&bad), None);
}

#[test]
fn c_abi_status_json_and_dormant_singleplayer_safety() {
    // Query length first, then read full NUL-terminated JSON via C-ABI export.
    let needed = unsafe { cta_mp_status_json(std::ptr::null_mut(), 0) };
    assert!(needed > 20);

    let mut buf = vec![0u8; needed + 1];
    let written = unsafe { cta_mp_status_json(buf.as_mut_ptr(), buf.len()) };
    assert_eq!(written, needed);
    assert_eq!(buf[needed], 0);

    let json = std::str::from_utf8(&buf[..needed]).expect("valid UTF-8 JSON");
    assert!(json.contains("\"enabled\":false"));
    assert!(json.contains("\"attached\":false"));
    assert!(json.contains("\"status\":\"Disconnected\""));

    // Dormant SP mode rejects attach/connect cleanly without panicking.
    assert!(!cta_mp_attach(0, 0));
    let addr = b"127.0.0.1:30120";
    let nick = b"Player";
    assert!(!unsafe { cta_mp_connect(addr.as_ptr(), addr.len(), nick.as_ptr(), nick.len(), 0) });
    assert!(cta_mp_disconnect());
}

#[test]
fn resolved_host_core_all_13_from_symbol_map() {
    let mut map = HashMap::new();
    for (idx, name) in [
        "script_tick_call_site",
        "create_thread",
        "ped_factory_create",
        "ped_creation_params_ctor",
        "world_create_player",
        "vehicle_factory_create",
        "vehicle_creation_params_ctor",
        "ped_teleport",
        "blip_pool",
        "local_player",
        "ped_pool",
        "vehicle_pool",
        "script_threads",
    ]
    .iter()
    .enumerate()
    {
        map.insert((*name).to_owned(), 0x10_0000 + idx * 0x100);
    }
    let resolved = ResolvedHostCore::from_symbol_map(&map).expect("all 13 RVAs resolved");
    assert_eq!(resolved.script_tick_call_site, 0x10_0000);
    assert_eq!(resolved.scr_create_thread, 0x10_0100);
    assert_eq!(resolved.sm_threads, 0x10_0c00);
}

/// Startup crash N5: while the world loaded, the main story script restarted 0xf024c932 over and
/// over (each copy ended on its first run) until its script call stack overflowed. That script
/// must be refused from boot whenever the main story script is let in, not only once the world is
/// ready (when the story mission switch turns on).
#[test]
fn story_restarted_script_is_refused_from_boot_while_the_story_script_runs() {
    assert_eq!(STORY_RESTARTED_SCRIPT, 0xf024_c932);
    // Before the world is ready: story switch off, story script on.
    assert!(refuse_script_thread(0xf024_c932, false, true, &[]));
    // Only that script: the rest of the deny list still waits for the switch.
    assert!(!refuse_script_thread(0x71bd_9cf7, false, true, &[]));
    assert!(!refuse_script_thread(0x5b5e_effe, false, true, &[]));
    assert!(!refuse_script_thread(0xb5dd_d565, false, true, &[]));
    // Story script off and switch off: nothing is refused (as before).
    assert!(!refuse_script_thread(0xf024_c932, false, false, &[]));
    // Switch on: the whole list and the test list, as before.
    for h in STORY_DENY_HASHES {
        assert!(refuse_script_thread(*h, true, false, &[]));
    }
    assert!(refuse_script_thread(0x1234_5678, true, false, &[0x1234_5678]));
    assert!(!refuse_script_thread(0x1234_5678, false, true, &[0x1234_5678]));
    assert!(!refuse_script_thread(0xb5dd_d565, true, true, &[]));
}

#[test]
fn mock_blip_pool_sweeper_uses_u32_alloc_mask_untag_and_preserves_local_player() {
    assert_eq!(STORY_DENY_HASHES.len(), 10);
    assert!(
        !STORY_DENY_HASHES.contains(&0xb5dd_d565),
        "0xb5ddd565 must stay allowed so Prologue/fresh saves never deadlock the native loading screen"
    );
    assert_eq!(untag_ptr(0x0000_1234_5678_9ab5), 0x0000_1234_5678_9ab0);

    #[repr(C, align(16))]
    struct Aligned<const N: usize>([u8; N]);

    // Mock PED_POOL (8 slots, stride 0x100) with LOCAL_PLAYER at slot 3.
    let ped_stride = 0x100usize;
    let ped_storage = vec![0u8; 8 * ped_stride];
    let local_ped_addr = ped_storage.as_ptr() as usize + 3 * ped_stride;
    let mut ped_pool_hdr = Aligned([0u8; 0x38]);
    ped_pool_hdr.0[0x00..0x08].copy_from_slice(&(ped_storage.as_ptr() as u64).to_le_bytes());
    ped_pool_hdr.0[0x08..0x0c].copy_from_slice(&(ped_stride as u32).to_le_bytes());
    ped_pool_hdr.0[0x0c..0x10].copy_from_slice(&8u32.to_le_bytes());
    ped_pool_hdr.0[0x10..0x14].copy_from_slice(&5u32.to_le_bytes());
    let ped_pool_global: u64 = ped_pool_hdr.0.as_ptr() as u64;

    // Mock g_BlipPool (cap=8, stride=0x150, u32 flags, alloc_mask=0x8000_0000).
    let cap = 8usize;
    let stride = 0x150usize;
    let alloc_mask: u32 = 0x8000_0000;
    let mut blip_storage = vec![0u8; cap * stride];
    // Mark slots (host engine fwPool polarity: alloc_mask bit SET => occupied, CLEAR => free):
    //  0: FREE (alloc_mask bit CLEAR -> (!flags & mask) != 0)
    //  1: OCCUPIED SP mission blip -> MUST BE HIDDEN
    //  2: OCCUPIED PENDING_DELETE (+0x14a = 1) -> MUST BE SKIPPED
    //  3: OCCUPIED Compass N/S/E/W (+0x88 = 0xd981_9535) -> MUST BE PRESERVED
    //  4: OCCUPIED Local Player via CRegdEntityBlipTarget (+0xb0 -> +0x20 == local_ped | 0x3 tag) -> MUST BE PRESERVED
    //  5: OCCUPIED Local Player via CEntityBlipTarget (+0x4a == 2, +0x0c == (0x40000 | 3)) -> MUST BE PRESERVED
    //  6: OCCUPIED SP mission blip (index >= cap/4 = 2, proving full u32 indexing!) -> MUST BE HIDDEN
    //  7: FREE -> MUST NOT BE TOUCHED
    let mut flags = vec![0u32; cap];
    for &occ in &[1usize, 2, 3, 4, 5, 6] {
        flags[occ] = alloc_mask | 0x0000_0001; // alloc_mask bit SET => occupied
    }

    // Initialize every slot with display_mask = 0xFF and flags_114 = 0x0001 so any unintended write is caught!
    for i in 0..cap {
        let base = i * stride;
        blip_storage[base + 0xa9] = 0xFF;
        blip_storage[base + 0x114..base + 0x116].copy_from_slice(&0x0001u16.to_le_bytes());
    }

    // Slot 2: PENDING_DELETE
    blip_storage[2 * stride + 0x14a] = 1;
    // Slot 3: Compass
    blip_storage[3 * stride + 0x88..3 * stride + 0x8c]
        .copy_from_slice(&0xd981_9535u32.to_le_bytes());

    // Slot 4 target: CRegdEntityBlipTarget with tagged local_ped ptr at +0x20.
    let mut target_regd = Aligned([0u8; 0x60]);
    target_regd.0[0x20..0x28].copy_from_slice(&((local_ped_addr as u64) | 0x5).to_le_bytes());
    blip_storage[4 * stride + 0xb0..4 * stride + 0xb8]
        .copy_from_slice(&((target_regd.0.as_ptr() as u64) | 0x2).to_le_bytes());

    // Slot 5 target: CEntityBlipTarget with +0x4a == 2 and slot 3 in low 17 bits of +0x0c.
    let mut target_ent = Aligned([0u8; 0x60]);
    target_ent.0[0x4a] = 2;
    target_ent.0[0x0c..0x10].copy_from_slice(&(0x0004_0003u32).to_le_bytes());
    blip_storage[5 * stride + 0xb0..5 * stride + 0xb8]
        .copy_from_slice(&((target_ent.0.as_ptr() as u64) | 0x1).to_le_bytes());

    let mut blip_pool_hdr = Aligned([0u8; 0x38]);
    blip_pool_hdr.0[0x00..0x08].copy_from_slice(&(blip_storage.as_ptr() as u64).to_le_bytes());
    blip_pool_hdr.0[0x08..0x0c].copy_from_slice(&(stride as u32).to_le_bytes());
    blip_pool_hdr.0[0x0c..0x10].copy_from_slice(&(cap as u32).to_le_bytes());
    blip_pool_hdr.0[0x28..0x30].copy_from_slice(&(flags.as_ptr() as u64).to_le_bytes());
    blip_pool_hdr.0[0x30..0x34].copy_from_slice(&alloc_mask.to_le_bytes());
    let blip_pool_global: u64 = blip_pool_hdr.0.as_ptr() as u64;

    let swept = sweep_story_blips_at(
        (&blip_pool_global as *const u64) as usize,
        (&ped_pool_global as *const u64) as usize,
        local_ped_addr | 0x3, // tagged local_ped
    );
    assert_eq!(swept, 2, "only slots 1 and 6 should be hidden");

    // Verify slots 1 and 6 are hidden (+0xa9 == 0, +0x114 has 0x20 set).
    for &hidden_idx in &[1usize, 6] {
        assert_eq!(blip_storage[hidden_idx * stride + 0xa9], 0);
        let f114 = u16::from_le_bytes([
            blip_storage[hidden_idx * stride + 0x114],
            blip_storage[hidden_idx * stride + 0x115],
        ]);
        assert_eq!(f114, 0x0021);
    }

    // Verify free slots (0, 7), PENDING_DELETE (2), Compass (3), and both Local Player targets (4, 5) are untouched!
    for &kept_idx in &[0usize, 2, 3, 4, 5, 7] {
        assert_eq!(
            blip_storage[kept_idx * stride + 0xa9],
            0xFF,
            "slot {kept_idx} display_mask must NOT be modified"
        );
        let f114 = u16::from_le_bytes([
            blip_storage[kept_idx * stride + 0x114],
            blip_storage[kept_idx * stride + 0x115],
        ]);
        assert_eq!(
            f114, 0x0001,
            "slot {kept_idx} flags_114 must NOT be modified"
        );
    }

    // Second sweep is idempotent (0 newly hidden).
    let swept2 = sweep_story_blips_at(
        (&blip_pool_global as *const u64) as usize,
        (&ped_pool_global as *const u64) as usize,
        local_ped_addr,
    );
    assert_eq!(swept2, 0);
}

#[test]
fn persistent_identity_key_resolves_beside_ini_and_reuses_same_cta_id_across_restarts() {
    let temp_root = std::env::temp_dir()
        .join(format!("americasm-client-asi-test-identity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp_root);
    let data_mp = temp_root.join("data-mp");
    let title_dir = data_mp.join(DEFAULT_TITLE_ID_DIR);
    std::fs::create_dir_all(&title_dir).unwrap();

    // LARP_DATA_DIR with title subdir matches `data-mp/<title_dir>` layout.
    let resolved_dir = resolve_data_dir_with_env(None, data_mp.to_str(), None);
    assert_eq!(resolved_dir, title_dir);

    let ini_path = resolve_config_path_with_env(None, None, None, data_mp.to_str(), None);
    assert_eq!(ini_path, title_dir.join("multiplayer.ini"));

    let key_path = resolve_identity_key_path_with_env(None, None, &ini_path);
    assert_eq!(key_path, title_dir.join(IDENTITY_KEY_FILENAME));

    // Explicit `CTA_MP_IDENTITY_KEY` / `LARP_MP_IDENTITY_KEY` overrides take precedence.
    let override_key = temp_root.join("custom.key");
    assert_eq!(
        resolve_identity_key_path_with_env(override_key.to_str(), None, &ini_path),
        override_key
    );
    assert_eq!(
        resolve_identity_key_path_with_env(None, override_key.to_str(), &ini_path),
        override_key
    );

    // Fallback to `<dll_dir>/data-mp/<title_dir>` when env vars are absent.
    let dll_data_dir = resolve_data_dir_with_env(None, None, Some(&temp_root));
    assert_eq!(dll_data_dir, title_dir);

    // Persisted Ed25519 identity survives restarts with the exact same `cta:` ID.
    let mut t1 = ClientTransport::new();
    t1.load_or_create_identity(&key_path)
        .expect("create identity.key");
    let id1 = t1.identity_id().expect("id1 present").clone();
    assert!(
        key_path.is_file(),
        "identity.key must be written beside multiplayer.ini"
    );

    let mut t2 = ClientTransport::new();
    t2.load_or_create_identity(&key_path)
        .expect("reload identity.key");
    let id2 = t2.identity_id().expect("id2 present").clone();
    assert_eq!(
        id1, id2,
        "reloaded Ed25519 cta: ID must match across restarts"
    );

    let _ = std::fs::remove_dir_all(&temp_root);
}

#[test]
fn resolved_pause_ui_all_17_from_symbol_map() {
    let mut map = HashMap::new();
    for (idx, name) in [
        "ui_dispatch_transition",
        "pause_menu_update_flags_site",
        "tab_input_hash_site",
        "filter_focus_on_message",
        "ui_object_set_visible",
        "ui_object_set_enabled",
        "ui_object_cast_container",
        "tab_get_button_at",
        "ui_scene_manager",
        "ui_hud_manager",
        "map_manager",
        "vtable_ui_text",
        "vtable_map_ui_object",
        "vtable_pause_map_ui_object",
        "vtable_current_tab",
        "vtable_filter_focus",
        "vtable_ui_list",
    ]
    .iter()
    .enumerate()
    {
        map.insert((*name).to_owned(), 0x20_0000 + idx * 0x100);
    }
    let ui = ResolvedPauseUi::from_symbol_map(&map).expect("all 17 Pause UI RVAs resolved");
    assert_eq!(ui.dispatch_app_transition, 0x20_0000);
    assert_eq!(ui.vtable_fwui_list, 0x20_1000);
}

#[test]
fn r20_pause_ui_switches_opt_in_and_blocked_apps() {
    // Default MP switches opt into both Pause SP tab hiding and Map Filter rail hiding.
    let def = SpDisableSwitches::default();
    assert!(pause_sp_tabs_enabled(&def));
    assert!(map_filter_rail_enabled(&def));
    assert!(pause_ui_hooks_enabled(&def));
    assert!(criminal_profile_purge_enabled(&def));
    assert!(story_hud_purge_enabled(&def));

    sync_switches(true, &def);
    assert!(criminal_profile_purge_active());
    assert!(story_hud_purge_active());
    deactivate();
    assert!(!criminal_profile_purge_active());
    assert!(!story_hud_purge_active());

    // When story/char-switch/blip suppression are all opted out, ZERO Pause UI hooks install!
    let mut off = def;
    off.disable_story_missions = false;
    off.disable_character_switch = false;
    off.disable_mission_markers_blips = false;
    off.disable_sp_criminal_profile = false;
    off.disable_sp_story_hud = false;
    assert!(!pause_sp_tabs_enabled(&off));
    assert!(!map_filter_rail_enabled(&off));
    assert!(!pause_ui_hooks_enabled(&off));
    assert!(!criminal_profile_purge_enabled(&off));
    assert!(!story_hud_purge_enabled(&off));

    // Scoped opt-in: blips-only enables rail hiding without SP tab hooks.
    let mut rail_only = off;
    rail_only.disable_mission_markers_blips = true;
    assert!(!pause_sp_tabs_enabled(&rail_only));
    assert!(map_filter_rail_enabled(&rail_only));
    assert!(pause_ui_hooks_enabled(&rail_only));

    // All 7 SP-only Pause Menu apps are blocked; Map / Pause / Settings remain allowed.
    assert_eq!(BLOCKED_PAUSE_APPS.len(), 7);
    for &h in BLOCKED_PAUSE_APPS {
        assert!(is_blocked_pause_app(h));
    }
    assert!(!is_blocked_pause_app(UI_APP_PAUSE_MENU));
    assert!(!is_blocked_pause_app(UI_APP_MAP));
    assert!(!is_blocked_pause_app(UI_APP_SETTINGS_MENU));

    assert!(is_protected_map_or_header_label("MAP"));
    assert!(is_protected_map_or_header_label("SETTINGS"));
    assert!(is_sp_pause_tab_label("STORY"));
    assert!(is_sp_pause_tab_label("BRIEF"));
    assert!(!is_sp_pause_tab_label("MAP"));
}

#[test]
fn r20_top_bar_lca_hides_sp_tabs_bumpers_and_left_filter_rail_while_preserving_map() {
    let vt = PauseUiVtables {
        fwui_text: 0x0619_d8f0,
        map_ui_obj: 0x0619_e340,
        pause_map_ui_obj: 0x0619_e740,
        current_tab: 0x061b_a3e0,
        filter_focus: 0x061b_afe0,
        fwui_list: 0x061b_9f10,
    };

    let root = 0x1000;
    let header_lca = 0x2000;
    let lb_branch = 0x2100;
    let lb_glyph = 0x2110;
    let rb_branch = 0x2200;
    let rb_glyph = 0x2210;
    let tab_strip = 0x2300;
    let tab_chars = 0x2310;
    let tab_map = 0x2320;
    let tab_map_label = 0x2321;
    let tab_brief = 0x2330;
    let tab_progress = 0x2340;
    let map_canvas = 0x3000;
    let left_rail = 0x4000;
    let left_rail_item = 0x4100;
    let bottom_prompts = 0x5000;
    let recenter_txt = 0x5100;

    let nodes = vec![
        FwuiNodeSnapshot {
            ptr: root,
            parent: 0,
            vt_rva: 0x100,
            name_hash: 1,
            text: None,
            behaviors: vec![],
            horiz_tab_buttons: vec![],
        },
        FwuiNodeSnapshot {
            ptr: header_lca,
            parent: root,
            vt_rva: 0x100,
            name_hash: 2,
            text: None,
            behaviors: vec![],
            horiz_tab_buttons: vec![],
        },
        FwuiNodeSnapshot {
            ptr: lb_branch,
            parent: header_lca,
            vt_rva: 0x100,
            name_hash: 3,
            text: None,
            behaviors: vec![],
            horiz_tab_buttons: vec![],
        },
        FwuiNodeSnapshot {
            ptr: lb_glyph,
            parent: lb_branch,
            vt_rva: vt.fwui_text,
            name_hash: TOP_BAR_LB_HASH,
            text: Some("~INPUT_FRONTEND_LB~".to_owned()),
            behaviors: vec![],
            horiz_tab_buttons: vec![],
        },
        FwuiNodeSnapshot {
            ptr: rb_branch,
            parent: header_lca,
            vt_rva: 0x100,
            name_hash: 4,
            text: None,
            behaviors: vec![],
            horiz_tab_buttons: vec![],
        },
        FwuiNodeSnapshot {
            ptr: rb_glyph,
            parent: rb_branch,
            vt_rva: vt.fwui_text,
            name_hash: TOP_BAR_RB_HASH,
            text: Some("~INPUT_FRONTEND_RB~".to_owned()),
            behaviors: vec![],
            horiz_tab_buttons: vec![],
        },
        FwuiNodeSnapshot {
            ptr: tab_strip,
            parent: header_lca,
            vt_rva: 0x100,
            name_hash: 5,
            text: None,
            behaviors: vec![(vt.fwui_list, None)],
            horiz_tab_buttons: vec![],
        },
        FwuiNodeSnapshot {
            ptr: tab_chars,
            parent: tab_strip,
            vt_rva: 0x100,
            name_hash: 0xaaaa_0001,
            text: None,
            behaviors: vec![],
            horiz_tab_buttons: vec![],
        },
        FwuiNodeSnapshot {
            ptr: tab_map,
            parent: tab_strip,
            vt_rva: 0x100,
            name_hash: UI_APP_MAP,
            text: None,
            behaviors: vec![],
            horiz_tab_buttons: vec![],
        },
        FwuiNodeSnapshot {
            ptr: tab_map_label,
            parent: tab_map,
            vt_rva: vt.fwui_text,
            name_hash: 0xaaaa_0002,
            text: None, // localized GXT2 hash (like live game!)
            behaviors: vec![],
            horiz_tab_buttons: vec![],
        },
        FwuiNodeSnapshot {
            ptr: tab_brief,
            parent: tab_strip,
            vt_rva: 0x100,
            name_hash: 0xaaaa_0003,
            text: None,
            behaviors: vec![],
            horiz_tab_buttons: vec![],
        },
        FwuiNodeSnapshot {
            ptr: tab_progress,
            parent: tab_strip,
            vt_rva: 0x100,
            name_hash: 0xaaaa_0004,
            text: None,
            behaviors: vec![],
            horiz_tab_buttons: vec![],
        },
        FwuiNodeSnapshot {
            ptr: map_canvas,
            parent: root,
            vt_rva: vt.pause_map_ui_obj,
            name_hash: 6,
            text: None,
            behaviors: vec![],
            horiz_tab_buttons: vec![],
        },
        FwuiNodeSnapshot {
            ptr: left_rail,
            parent: root,
            vt_rva: 0x100,
            name_hash: 7,
            text: None,
            behaviors: vec![],
            horiz_tab_buttons: vec![],
        },
        FwuiNodeSnapshot {
            ptr: left_rail_item,
            parent: left_rail,
            vt_rva: 0x100,
            name_hash: 8,
            text: None,
            behaviors: vec![(vt.filter_focus, None)],
            horiz_tab_buttons: vec![],
        },
        FwuiNodeSnapshot {
            ptr: bottom_prompts,
            parent: root,
            vt_rva: 0x100,
            name_hash: 9,
            text: None,
            behaviors: vec![],
            horiz_tab_buttons: vec![],
        },
        FwuiNodeSnapshot {
            ptr: recenter_txt,
            parent: bottom_prompts,
            vt_rva: vt.fwui_text,
            name_hash: 10,
            text: Some("RECENTER".to_owned()),
            behaviors: vec![],
            horiz_tab_buttons: vec![],
        },
    ];

    let plan = plan_pause_scene_hides(root, &nodes, vt, true, true);
    // Exact live metrics: 5 hidden tabs (LB, RB, STORY, BRIEF, PROGRESS) + 1 hidden rail!
    assert_eq!(plan.tab_targets.len(), 5);
    for expected in [lb_branch, rb_branch, tab_chars, tab_brief, tab_progress] {
        assert!(
            plan.tab_targets.contains(&expected),
            "expected tab target {expected:#x} in {:?}",
            plan.tab_targets
        );
    }
    assert_eq!(plan.rail_targets, vec![left_rail]);

    // Protected nodes (`root`, `header_lca`, `tab_strip`, `tab_map`, `map_canvas`, `bottom_prompts`)
    // MUST NEVER be hidden!
    for keep in [
        root,
        header_lca,
        tab_strip,
        tab_map,
        tab_map_label,
        map_canvas,
        bottom_prompts,
        recenter_txt,
    ] {
        assert!(!plan.tab_targets.contains(&keep));
        assert!(!plan.rail_targets.contains(&keep));
    }

    // Opt-out checks.
    let disabled = plan_pause_scene_hides(root, &nodes, vt, false, false);
    assert!(disabled.tab_targets.is_empty());
    assert!(disabled.rail_targets.is_empty());

    let tabs_only = plan_pause_scene_hides(root, &nodes, vt, true, false);
    assert_eq!(tabs_only.tab_targets.len(), 5);
    assert!(tabs_only.rail_targets.is_empty());
}

#[test]
fn ffi_exports_and_unlocked_connect_are_panic_safe_and_contention_free() {
    // 1. Exported C-ABI entrypoints handle null/invalid args safely without panicking or UB.
    assert!(!americasm::cta_mp_attach(0, 0));
    assert!(!unsafe { americasm::cta_mp_connect(std::ptr::null(), 0, std::ptr::null(), 0, 0) });
    assert!(unsafe { americasm::cta_mp_status_json(std::ptr::null_mut(), 0) } > 0);

    // 2. FFI panic guard catches panics cleanly without unwinding across C ABI.
    let before = americasm_hook::caught_panics_count();
    let fallback = americasm_hook::ffi_guard("asi_test_export", false, || {
        panic!("synthetic ASI FFI panic");
    });
    assert!(!fallback);
    assert!(americasm_hook::caught_panics_count() > before);

    // 3. `connect_transport_unlocked` executes DNS + UDP bind completely outside `runtime_lock()`
    //    (proving `runtime_lock()` can be held concurrently on another thread while connecting!).
    let dir = std::env::temp_dir().join(format!(
        "cta_asi_unlocked_conn_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let key_path = dir.join("identity.key");

    // Hold `runtime_lock()` while calling `connect_transport_unlocked` — would deadlock if it touched the lock!
    let _held_lock = americasm::runtime::runtime_lock()
        .lock()
        .expect("acquire runtime_lock");
    let transport = americasm::runtime::connect_transport_unlocked(
        &key_path,
        "127.0.0.1:39991",
        "UnlockedTester",
        0x0947_ceab_51dc_e8e2,
    )
    .expect("connect_transport_unlocked must succeed even while runtime_lock is held");
    let first_id = transport
        .identity_id()
        .expect("persistent identity created")
        .as_str()
        .to_owned();
    assert!(key_path.is_file());

    // Reconnecting reuses the exact same persistent Ed25519 identity.
    let transport2 = americasm::runtime::connect_transport_unlocked(
        &key_path,
        "127.0.0.1:39991",
        "UnlockedTester",
        0x0947_ceab_51dc_e8e2,
    )
    .expect("second unlocked connect");
    assert_eq!(
        transport2.identity_id().unwrap().as_str(),
        first_id.as_str()
    );
    drop(_held_lock);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn standalone_world_sync_math_guards_veh_crash_log_and_host_abi() {
    use americasm::crash::{
        CRASH_LOG_FILENAME, format_crash_report, is_fatal_exception_code, write_crash_log_to,
    };
    use americasm::host_abi::{CTA_HOST_ABI_VERSION, HostAbi, validate_host_abi};
    use americasm::world_sync::{
        build_sector_mat34v_from_quat, clock_needs_sync, is_remote_ped_stationary,
        is_valid_ped_entity, is_valid_vehicle_entity, normalize_streamed_var12,
        ped_sync_stride_for_dist_sq, resolve_on_foot_ground_z, should_update_ped_portal,
    };

    // 1. Ground-Z preservation, fast r9b=0 portal gating, idle-skip, and distance cadence.
    assert_eq!(resolve_on_foot_ground_z(66.8, 67.9), (66.8, false));
    assert_eq!(resolve_on_foot_ground_z(66.8, 72.0), (72.0, true));
    assert_eq!(
        should_update_ped_portal([0.0, 0.0, 10.0], [0.0, 0.0, 10.0], [0.3, 0.0, 10.0], false),
        (false, false)
    );
    assert_eq!(
        should_update_ped_portal([0.0, 0.0, 10.0], [0.0, 0.0, 10.0], [2.0, 0.0, 10.0], false),
        (true, false)
    );
    assert_eq!(
        should_update_ped_portal([0.0, 0.0, 10.0], [0.0, 0.0, 10.0], [5.0, 0.0, 10.0], false),
        (true, true)
    );
    assert!(is_remote_ped_stationary(
        [10.0, 20.0, 30.0],
        1.0,
        [10.002, 20.002, 30.0],
        1.001
    ));
    assert!(!is_remote_ped_stationary(
        [10.0, 20.0, 30.0],
        1.0,
        [10.2, 20.0, 30.0],
        1.0
    ));
    assert_eq!(ped_sync_stride_for_dist_sq(20.0 * 20.0), 1);
    assert_eq!(ped_sync_stride_for_dist_sq(50.0 * 50.0), 2);
    assert_eq!(ped_sync_stride_for_dist_sq(120.0 * 120.0), 4);
    let norm_var = normalize_streamed_var12([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 3, 12]);
    assert_eq!(norm_var[0x0a], 1);

    // 2. Entity handle/vtable guard validates live ped & vehicle memory safely (`ENTITY_TYPE_OFF = 0x30`,
    //    `ENTITY_TYPE_PED = 3`, `ENTITY_TYPE_VEHICLE = 2`).
    let fake_vtable = 0x1400_1234usize;
    let mut fake_ped = [0u8; 0x100];
    fake_ped[0..8].copy_from_slice(&fake_vtable.to_le_bytes());
    fake_ped[0x30] = 3; // ENTITY_TYPE_PED
    fake_ped[0x9c..0xa0].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    let ped_addr = fake_ped.as_ptr() as usize;
    assert!(is_valid_ped_entity(ped_addr, 0x1234_5678, fake_vtable));
    assert!(!is_valid_ped_entity(ped_addr, 0x9999_9999, fake_vtable));
    assert!(!is_valid_vehicle_entity(ped_addr, 0x1234_5678, fake_vtable));

    let mut fake_veh = fake_ped;
    fake_veh[0x30] = 2; // ENTITY_TYPE_VEHICLE
    assert!(is_valid_vehicle_entity(
        fake_veh.as_ptr() as usize,
        0x1234_5678,
        fake_vtable
    ));

    // 3. 6-DOF vehicle SectorMat34V preserves `.w` lanes and encodes sectors accurately.
    let mat = build_sector_mat34v_from_quat(
        [-5361.0, 3481.0, 66.8],
        [0.0, 0.0, 0.0, 1.0],
        [1.25, 2.5, 3.75],
    );
    assert_eq!(mat.col0[3], 1.25);
    assert_eq!(mat.col1[3], 2.5);
    assert_eq!(mat.col2[3], 3.75);
    let recon_x = mat.col3_local[0] + f32::from(mat.sector_xy[0]) * 32.0;
    let recon_y = mat.col3_local[1] + f32::from(mat.sector_xy[1]) * 32.0;
    assert!((recon_x - (-5361.0)).abs() < 1e-3);
    assert!((recon_y - 3481.0).abs() < 1e-3);
    assert!((mat.col3_local[2] - 66.8).abs() < 1e-3);

    // 4. Server clock sync threshold (60 s with midnight wrap-around).
    assert!(!clock_needs_sync((12, 0, 0), (12, 0, 30)));
    assert!(clock_needs_sync((12, 0, 0), (12, 1, 5)));
    assert!(!clock_needs_sync((23, 59, 40), (0, 0, 10)));

    // 5. Windows VEH crash-log filter, formatter, and isolated `data-mp/asi-crash.log` writer.
    assert!(is_fatal_exception_code(0xC000_0005)); // ACCESS_VIOLATION
    assert!(is_fatal_exception_code(0xC000_00FD)); // STACK_OVERFLOW
    assert!(!is_fatal_exception_code(0xE06D_7363)); // benign MSVC C++ exception
    assert!(!is_fatal_exception_code(0x406D_1388)); // debugger SetThreadName
    let report = format_crash_report(
        0xC000_0005,
        0x1400_1234,
        0x0000_7ffe_0000,
        Some(0x0000_0000_0000_0010),
        0x1400_0000,
        0x0b00_0000,
    );
    assert!(report.contains("0xc0000005"));
    assert!(report.contains("title+0x00001234"));
    let crash_dir = std::env::temp_dir().join(format!(
        "cta_asi_crash_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let crash_path = crash_dir.join(CRASH_LOG_FILENAME);
    write_crash_log_to(&crash_path, &report).expect("write asi-crash.log");
    let written = std::fs::read_to_string(&crash_path).expect("read asi-crash.log");
    assert!(written.contains("title+0x00001234"));
    let _ = std::fs::remove_dir_all(&crash_dir);

    // 6. Versioned C-ABI `HostAbi` validation & PEB/VAD fallback (module_base == 0).
    assert!(unsafe { validate_host_abi(std::ptr::null()) }.is_err());
    let bad_ver = HostAbi {
        abi_version: 99,
        struct_size: std::mem::size_of::<HostAbi>() as u32,
        module_base: 0,
        module_size: 0,
        register_tick_cb: None,
        near_alloc: None,
        data_mp_dir_utf8: std::ptr::null(),
        data_mp_dir_len: 0,
    };
    assert!(unsafe { validate_host_abi(&bad_ver) }.is_err());

    let mp_dir_str = r"C:\Temp\data-mp";
    extern "C" fn dummy_reg(_cb: extern "C" fn(usize), _user: usize) -> bool {
        true
    }
    let valid_abi = HostAbi {
        abi_version: CTA_HOST_ABI_VERSION,
        struct_size: std::mem::size_of::<HostAbi>() as u32,
        module_base: 0,
        module_size: 0,
        register_tick_cb: Some(dummy_reg),
        near_alloc: None,
        data_mp_dir_utf8: mp_dir_str.as_ptr(),
        data_mp_dir_len: mp_dir_str.len(),
    };
    let parsed = unsafe { validate_host_abi(&valid_abi) }.expect("valid HostAbi");
    assert_eq!(parsed.module_base, None);
    assert_eq!(
        parsed.data_mp_dir.as_deref(),
        Some(std::path::Path::new(mp_dir_str))
    );
    let _abi_guard = SHARED_HOST_ABI_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    assert!(unsafe { americasm::cta_mp_init_host_abi(&valid_abi) });
}

static SHARED_HOST_ABI_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn p0_18_p1_14_p2_05_p2_06_untag_model_info_writecopy_stack_veh_and_page_cache() {
    use americasm::crash::{format_crash_report, format_crash_report_buf};
    use americasm::discovery::{
        bump_page_cache_epoch, is_readable_protect, is_readable_range, page_cache_hits,
    };
    use americasm::host_abi::{CTA_HOST_ABI_VERSION, HostAbi};
    use americasm::runtime::{ped_pool_occupied_count, read_local_player_state};

    // 1. P1-14: PAGE_WRITECOPY (0x08) and PAGE_EXECUTE_WRITECOPY (0x80) evaluate as readable;
    //    PAGE_GUARD (0x100) and PAGE_NOACCESS (0x01) are rejected.
    assert!(is_readable_protect(0x08)); // PAGE_WRITECOPY
    assert!(is_readable_protect(0x80)); // PAGE_EXECUTE_WRITECOPY
    assert!(!is_readable_protect(0x01)); // PAGE_NOACCESS
    assert!(!is_readable_protect(0x100 | 0x04)); // PAGE_GUARD | PAGE_READWRITE

    // 2. P0-18: `read_local_player_state` strips low 4-bit host engine pointer tags on `model_info`.
    #[repr(C, align(16))]
    struct FakeModelInfo([u8; 0x80]);
    #[repr(C, align(16))]
    struct FakePed([u8; 0xA0]);

    let mut mi = FakeModelInfo([0u8; 0x80]);
    let expected_hash: u64 = 0x0000_0000_0000_1002;
    mi.0[0x60..0x68].copy_from_slice(&expected_hash.to_le_bytes());

    let mut ped = FakePed([0u8; 0xA0]);
    let tagged_mi = ((&mi as *const FakeModelInfo) as u64) | 0x05; // low-4-bit tag!
    ped.0[0x20..0x28].copy_from_slice(&tagged_mi.to_le_bytes());
    ped.0[0x44..0x48].copy_from_slice(&0.0f32.to_le_bytes());
    ped.0[0x54..0x58].copy_from_slice(&1.0f32.to_le_bytes());
    ped.0[0x70..0x74].copy_from_slice(&12.5f32.to_le_bytes());
    ped.0[0x74..0x78].copy_from_slice(&(-4.0f32).to_le_bytes());
    ped.0[0x78..0x7C].copy_from_slice(&20.0f32.to_le_bytes());
    ped.0[0x7C..0x7E].copy_from_slice(&2i16.to_le_bytes());
    ped.0[0x7E..0x80].copy_from_slice(&(-1i16).to_le_bytes());

    let state = read_local_player_state((&ped as *const FakePed) as usize)
        .expect("read_local_player_state must succeed on readable fake ped");
    assert_eq!(state.ped_model, expected_hash);
    assert!((state.pos[0] - (12.5 + 64.0)).abs() < 1e-4);
    assert!((state.pos[1] - (-4.0 - 32.0)).abs() < 1e-4);

    // 3. P0-18: `ped_pool_occupied_count` scans `fwPool` u32 flags at `[pool+0x28]` with `alloc_mask`.
    #[repr(C, align(16))]
    struct FakePoolFlags([u32; 6]);
    #[repr(C, align(16))]
    struct FakePoolHdr([u8; 0x38]);

    let flags = FakePoolFlags([0x80, 0x00, 0x80, 0x80, 0x00, 0x80]); // 4 occupied slots
    let mut pool_hdr = FakePoolHdr([0u8; 0x38]);
    pool_hdr.0[0x0c..0x10].copy_from_slice(&6u32.to_le_bytes()); // cap = 6
    pool_hdr.0[0x10..0x14].copy_from_slice(&999u32.to_le_bytes()); // junk at +0x10 (must NOT be used!)
    pool_hdr.0[0x28..0x30].copy_from_slice(&(flags.0.as_ptr() as u64).to_le_bytes());
    pool_hdr.0[0x30..0x34].copy_from_slice(&0x80u32.to_le_bytes());
    let pool_global: u64 = (pool_hdr.0.as_ptr() as u64) | 0x03; // tagged 16-byte aligned pool pointer!
    assert_eq!(
        ped_pool_occupied_count((&pool_global as *const u64) as usize),
        4
    );

    // 4. P2-05: Zero-allocation stack-buffer VEH formatter matches `format_crash_report` exactly.
    let mut stack_buf = [0u8; 256];
    let n = format_crash_report_buf(
        &mut stack_buf,
        0xC000_0005,
        0x1_4000_1234,
        0x0000_007f_0000_8000,
        Some(0xDEAD_BEEF),
        0x1_4000_0000,
        0x0100_0000,
    );
    let stack_str = std::str::from_utf8(&stack_buf[..n]).expect("valid ASCII");
    let string_ver = format_crash_report(
        0xC000_0005,
        0x1_4000_1234,
        0x0000_007f_0000_8000,
        Some(0xDEAD_BEEF),
        0x1_4000_0000,
        0x0100_0000,
    );
    assert_eq!(stack_str, string_ver);
    assert!(stack_str.contains("title+0x00001234"));
    assert!(stack_str.contains("0x00000000deadbeef"));

    // 5. P2-06: PageCache hits eliminate repeated VirtualQuery syscalls on the same 4 KiB page.
    bump_page_cache_epoch();
    let sample_addr = (&ped as *const FakePed) as usize;
    assert!(is_readable_range(sample_addr, 16));
    let hits_before = page_cache_hits();
    for _ in 0..32 {
        assert!(is_readable_range(sample_addr, 16));
    }
    assert!(
        page_cache_hits() >= hits_before + 32,
        "repeated reads on same 4 KiB page must hit PageCache"
    );

    // 6. P2-06 / hook-07: `HostAbi::near_alloc` is forwarded to `americasm-hook` ONLY when MP is
    //    enabled; this test binary runs SP-dormant, so it must NOT be wired (the MP-enabled path
    //    is covered by `runtime::tests::init_host_abi_registers_tick_and_near_alloc_only_when_mp_enabled`).
    static ASI_NEAR_ALLOC_CALLS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);
    unsafe extern "C" fn test_near_alloc(_near: usize, _size: usize) -> *mut u8 {
        ASI_NEAR_ALLOC_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::ptr::null_mut()
    }
    let abi_with_alloc = HostAbi {
        abi_version: CTA_HOST_ABI_VERSION,
        struct_size: std::mem::size_of::<HostAbi>() as u32,
        module_base: 0,
        module_size: 0,
        register_tick_cb: None,
        near_alloc: Some(test_near_alloc),
        data_mp_dir_utf8: std::ptr::null(),
        data_mp_dir_len: 0,
    };
    let _abi_guard = SHARED_HOST_ABI_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    assert!(unsafe { americasm::cta_mp_init_host_abi(&abi_with_alloc) });
    let _ = americasm_hook::TrampolineMem::allocate_and_seal(sample_addr, &[0xC3]);
    assert_eq!(
        ASI_NEAR_ALLOC_CALLS.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "HostAbi::near_alloc must NOT be wired into americasm-hook while SP-dormant"
    );
    americasm_hook::register_near_allocator(None);
}

#[test]
fn sec28_host_abi_rejects_truncated_struct_size_connect_aborts_on_identity_err_and_world_caps() {
    // 1. Truncated 8-byte buffer (struct_size < size_of::<HostAbi>()) MUST be rejected via
    //    header-only read without touching bytes beyond offset 8!
    #[repr(C)]
    struct TinyHeader {
        abi_version: u32,
        struct_size: u32,
    }
    let tiny = TinyHeader {
        abi_version: americasm::host_abi::CTA_HOST_ABI_VERSION,
        struct_size: 8,
    };
    let err =
        unsafe { americasm::host_abi::validate_host_abi((&tiny as *const TinyHeader).cast()) }
            .unwrap_err();
    assert_eq!(err, "HostAbi struct_size too small");

    // Unreadable / low pointer rejected before dereference!
    let err_low = unsafe {
        americasm::host_abi::validate_host_abi(0x1000 as *const americasm::host_abi::HostAbi)
    }
    .unwrap_err();
    assert_eq!(err_low, "HostAbi header is not readable");

    // 2. connect_transport_unlocked MUST abort (return Err) if identity.key cannot be loaded/created!
    let dir_as_key =
        std::env::temp_dir().join(format!("cta_asi_sec28_keydir_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir_as_key);
    let connect_res =
        americasm::runtime::connect_transport_unlocked(&dir_as_key, "127.0.0.1:30120", "Tester", 0);
    assert!(
        connect_res.is_err(),
        "connect_transport_unlocked MUST abort when identity.key path fails to load"
    );
    let _ = std::fs::remove_dir_all(&dir_as_key);

    // 3. Hard entity & pending model caps + world coordinate validation!
    assert_eq!(americasm::world_sync::MAX_REMOTE_PEDS, 64);
    assert_eq!(americasm::world_sync::MAX_REMOTE_VEHICLES, 64);
    assert_eq!(americasm::world_sync::MAX_PENDING_MODEL_REQUESTS, 16);
    assert!(americasm::world_sync::is_valid_world_pos([
        100.0, -250.0, 42.0
    ]));
    assert!(!americasm::world_sync::is_valid_world_pos([
        f32::NAN,
        0.0,
        0.0
    ]));
    assert!(!americasm::world_sync::is_valid_world_pos([
        f32::INFINITY,
        0.0,
        0.0
    ]));
    assert!(!americasm::world_sync::is_valid_world_pos([
        25_000.0, 0.0, 0.0
    ]));
}

#[test]
fn milestone_b_toml_aob_resolution_and_extended_sync_graceful_fallback() {
    use americasm::discovery::{ResolvedExtendedSync, resolve_symbol_map_from_toml};

    // Synthetic `.text` starting at RVA 0x1000 containing Direct, RipRel32, and CallRel32 patterns.
    let text_rva: usize = 0x1000;
    let mut text = vec![0x90u8; 0x400];

    // 1. Direct match at offset 0x20 -> RVA 0x1020 ("ped_comp_config_flags").
    text[0x20..0x28].copy_from_slice(&[0x48, 0x89, 0x5C, 0x24, 0x08, 0x57, 0x48, 0x83]);

    // 2. RipRel32 match at offset 0x80 (`mov al, [rip + 0x2000]` -> next_rip 0x1087 + 0x2000 = 0x3087).
    text[0x80..0x83].copy_from_slice(&[0x48, 0x8B, 0x05]);
    text[0x83..0x87].copy_from_slice(&0x2000i32.to_le_bytes());
    text[0x87..0x8A].copy_from_slice(&[0x84, 0xC0, 0x74]);

    // 3. CallRel32 match at offset 0x120 (`E8 rel32` at +3 -> next_rip 0x1128 + 0x400 = 0x1528).
    text[0x120..0x123].copy_from_slice(&[0x48, 0x89, 0xF1]);
    text[0x123] = 0xE8;
    text[0x124..0x128].copy_from_slice(&0x0400i32.to_le_bytes());
    text[0x128..0x12B].copy_from_slice(&[0x48, 0x85, 0xC0]);

    let toml = r#"
[profile]
name = "synthetic-test"

[[signatures]]
name = "ped_comp_config_flags"
pattern = "48 89 5C 24 08 57 48 83"
resolve = "direct"
offset = 0

[[signatures]]
name = "map_fow_hide"
pattern = "48 8B 05 ?? ?? ?? ?? 84 C0 74"
resolve = "rip_rel32"
disp_offset = 3
instr_end_offset = 7

[[signatures]]
name = "ped_flush_all_events"
pattern = "48 89 F1 E8 ?? ?? ?? ?? 48 85 C0"
resolve = "call_rel32"
call_offset = 3
"#;

    let map = resolve_symbol_map_from_toml(toml, &text, text_rva);
    assert_eq!(map.get("ped_comp_config_flags"), Some(&0x1020));
    assert_eq!(map.get("map_fow_hide"), Some(&0x3087));
    assert_eq!(map.get("ped_flush_all_events"), Some(&0x1528));

    let ext = ResolvedExtendedSync::from_symbol_map(&map);
    assert_eq!(ext.ped_comp_config_flags, Some(0x1020));
    assert_eq!(ext.map_fow_hide, Some(0x3087));
    assert_eq!(ext.flush_all_events, Some(0x1528));
    // Unlisted optional symbols degrade cleanly to None.
    assert_eq!(ext.map_fow_hide_render, None);
    assert_eq!(ext.vtable_task_tree_ped, None);
}

#[test]
fn symbols_decoded_past_the_image_end_are_dropped() {
    use americasm::discovery::retain_symbols_in_image;

    let mut map: HashMap<String, usize> = [
        ("inside".to_owned(), 0x1020usize),
        ("last_byte".to_owned(), 0x3fff),
        ("at_end".to_owned(), 0x4000),
        ("wild".to_owned(), 0x7fff_0000),
    ]
    .into_iter()
    .collect();
    let dropped = retain_symbols_in_image(&mut map, 0x4000);
    assert_eq!(dropped, ["at_end", "wild"]);
    assert_eq!(map.len(), 2);
    assert_eq!(map.get("inside"), Some(&0x1020));
    assert_eq!(map.get("last_byte"), Some(&0x3fff));
}

#[test]
fn milestone_b_smooth_damp_convergence_hit_reaction_yield_and_weather_clear_map() {
    use americasm::world_sync::{
        LOCO_DAMP_DEADBAND_M, LOCO_DAMP_MAX_SPEED_MPS, LOCO_HARD_SNAP_DIST_M,
        WEATHER_CLEAR_FALLBACK_HASH, compute_critically_damped_tracking,
        normalize_engine_weather_hash, should_yield_for_hit_reaction, slerp_heading,
    };

    // 1. Critically-damped SmoothDamp closes a 6.0 m gap smoothly without overshoot or snapping.
    let target = [16.0f32, 20.0, 66.5];
    let mut cur = [10.0f32, 20.0, 66.5];
    let mut vel = [0.0f32; 2];
    let dt = 0.016f32;
    let mut max_step_seen = 0.0f32;
    for _ in 0..120 {
        let (next, _) = compute_critically_damped_tracking(cur, target, [0.0; 3], &mut vel, dt);
        if let Some(p) = next {
            let step = ((p[0] - cur[0]).hypot(p[1] - cur[1])) / dt;
            max_step_seen = max_step_seen.max(step);
            assert!(
                p[0] <= target[0] + 1e-4,
                "SmoothDamp must never overshoot target ({} > {})",
                p[0],
                target[0]
            );
            cur = p;
        } else {
            break;
        }
    }
    let residual = (target[0] - cur[0]).hypot(target[1] - cur[1]);
    assert!(
        residual <= LOCO_DAMP_DEADBAND_M + 1e-3,
        "SmoothDamp must converge inside deadband ({residual:.4} m)"
    );
    assert!(
        max_step_seen <= LOCO_DAMP_MAX_SPEED_MPS + 0.05,
        "SmoothDamp speed {max_step_seen:.2} m/s exceeded cap {LOCO_DAMP_MAX_SPEED_MPS} m/s"
    );
    assert!((LOCO_HARD_SNAP_DIST_M - 15.0).abs() < 1e-5);

    // 2. Smooth heading slerp wraps cleanly across +/- PI.
    let h_next = slerp_heading(3.05, -3.05, 0.05);
    assert!(
        h_next > 3.05,
        "heading slerp must take shortest arc across +PI/-PI"
    );

    // 3. Priority 0/1 hit-reaction yield gates (< 3.0 m non-warp yields; >= 3.0 m or snap overrides).
    assert!(should_yield_for_hit_reaction(true, 1.5 * 1.5, false));
    assert!(!should_yield_for_hit_reaction(true, 3.5 * 3.5, false));
    assert!(!should_yield_for_hit_reaction(true, 0.5 * 0.5, true));
    assert!(!should_yield_for_hit_reaction(false, 0.5 * 0.5, false));

    // 4. Weather CLEAR & legacy EXTRASUNNY normalize to verified 0x000b_4d9c.
    assert_eq!(
        normalize_engine_weather_hash(0x36a8_3d84),
        WEATHER_CLEAR_FALLBACK_HASH
    );
    assert_eq!(
        normalize_engine_weather_hash(0x97aa_0a79),
        WEATHER_CLEAR_FALLBACK_HASH
    );
    assert_eq!(normalize_engine_weather_hash(0x54a6_9840), 0x54a6_9840);
}

#[test]
fn milestone_b_zero_hardcoded_rva_invariant_portless_connect_masterlist_and_voice_fallback() {
    use americasm::discovery::default_masterlist_url_with_env;
    use americasm::runtime::{
        connect_transport_unlocked, init_voice_engine, voice_enabled_from_env,
    };
    use americasm_proto::{DEFAULT_PUBLIC_MASTERLIST_URL, PlayerId, normalize_server_endpoint};
    use americasm_voice::{AudioBackendMode, ListenerPose, OPUS_FRAME_SAMPLES};
    use std::collections::HashMap;
    use std::time::Instant;

    // 1. Zero-hardcoded-RVA invariant across `crates/americasm-client-asi/src/**`.
    let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for entry in std::fs::read_dir(&src_dir).expect("read src dir") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let body = std::fs::read_to_string(&path).expect("read rs source");
        for forbidden in ["const RVA_", "const FN_"] {
            assert!(
                !body.contains(forbidden),
                "{} must contain ZERO hardcoded title RVAs (found '{forbidden}')",
                path.display()
            );
        }
    }

    // 2. Default public masterlist URL & env override.
    assert_eq!(
        default_masterlist_url_with_env(None),
        DEFAULT_PUBLIC_MASTERLIST_URL
    );
    assert_eq!(
        default_masterlist_url_with_env(None),
        "https://americasm.tech"
    );
    assert_eq!(
        default_masterlist_url_with_env(Some("  http://127.0.0.1:30130/  ")),
        "http://127.0.0.1:30130"
    );

    // 3. Portless connect in `connect_transport_unlocked` normalizes bare IPv4 to `:30120`.
    let tmp = std::env::temp_dir().join(format!("cta_asi_portless_connect_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let key_path = tmp.join("identity.key");
    let mut tr = connect_transport_unlocked(&key_path, "127.0.0.1", "Portless", 0)
        .expect("bare 127.0.0.1 must resolve via DEFAULT_PORT");
    assert_eq!(normalize_server_endpoint("127.0.0.1"), "127.0.0.1:30120");
    tr.disconnect("cleanup");
    let _ = std::fs::remove_dir_all(&tmp);

    // 4. SP dormancy: status JSON exposes masterlist_url & voice_live=false while dormant.
    let needed = unsafe { cta_mp_status_json(std::ptr::null_mut(), 0) };
    let mut buf = vec![0u8; needed + 1];
    let _ = unsafe { cta_mp_status_json(buf.as_mut_ptr(), buf.len()) };
    let json = std::str::from_utf8(&buf[..needed]).unwrap();
    assert!(json.contains("\"masterlist_url\":\"https://americasm.tech\""));
    assert!(json.contains("\"voice_live\":false"));

    // 5. 48 kHz Opus voice config gate & graceful headless fallback (no audio device needed).
    assert!(voice_enabled_from_env(None));
    assert!(!voice_enabled_from_env(Some("0")));
    assert!(!voice_enabled_from_env(Some("false")));
    assert!(init_voice_engine(false, AudioBackendMode::Headless).is_none());

    let mut voice = init_voice_engine(true, AudioBackendMode::Headless)
        .expect("headless voice engine initializes cleanly");
    assert!(voice.status().headless);
    voice.set_push_to_talk(true);
    let tone: Vec<i16> = (0..OPUS_FRAME_SAMPLES)
        .map(|i| (((i as f32) * 0.15).sin() * 8000.0) as i16)
        .collect();
    assert_eq!(voice.push_capture_pcm(&tone), OPUS_FRAME_SAMPLES);
    let tx_frame = voice
        .poll_tx_frame(PlayerId(1))
        .expect("48 kHz Opus TX frame encoded under PTT");
    assert!(!tx_frame.data.is_empty());

    // Ingest remote Opus frame & mix 3D stereo playback without error.
    let mut rx_frame = tx_frame;
    rx_frame.speaker_id = PlayerId(2);
    let now = Instant::now();
    voice.ingest_rx_frames([rx_frame], now);
    let mut speakers = HashMap::new();
    speakers.insert(PlayerId(2), [2.0, 0.0, 0.0]);
    let listener = ListenerPose {
        pos: [0.0, 0.0, 0.0],
        forward: [0.0, 1.0, 0.0],
        right: [1.0, 0.0, 0.0],
    };
    let _ = voice.step_rx_mix(listener, &speakers, now);
    assert_eq!(voice.status().tx_frames, 1);
    assert_eq!(voice.status().rx_frames, 1);
}

#[test]
fn milestone_b_phase2_design2_opacity_hit_testing_clipboard_and_sp_host_dormancy() {
    use americasm::host_abi::is_host_ui_active_with_env;
    use americasm::overlay_d3d12::{
        is_overlay_active, should_activate_overlay, try_install_overlay_hooks,
    };
    use americasm::overlay_input::{
        InputTracker, VK_A, VK_CONTROL, VK_ESCAPE, VK_N, VK_RETURN, VK_T, VK_V, VK_Z, WM_KEYDOWN,
        WM_KEYUP, WM_LBUTTONDOWN, WM_MOUSEMOVE, is_wndproc_hooked, process_window_message,
        sanitize_clipboard_text,
    };
    use americasm::overlay_ui::{
        BrowserTab, HitAction, InWorldHudSnapshot, OverlayCanvas, OverlayCommand, OverlayScreen,
        StandaloneOverlayUi,
    };
    use americasm_proto::{ServerListing, ServerProfile, VoiceRange};
    use std::time::{Duration, Instant};

    let pack_xy =
        |x: i32, y: i32| -> isize { ((x as u16 as usize) | ((y as u16 as usize) << 16)) as isize };

    // 1. SP dormancy & Host-Coexistence Guard (0 hooks when disabled or host UI active).
    assert!(!should_activate_overlay(false, false, false));
    assert!(!should_activate_overlay(true, true, false));
    assert!(!should_activate_overlay(true, false, true));
    assert!(should_activate_overlay(true, false, false));
    assert!(is_host_ui_active_with_env(Some("1"), false));
    assert!(is_host_ui_active_with_env(Some("true"), false));
    assert!(is_host_ui_active_with_env(None, true));
    assert!(!is_host_ui_active_with_env(None, false));
    assert!(!try_install_overlay_hooks(false));
    assert!(!is_overlay_active());
    assert!(!is_wndproc_hooked());

    // 2. Startup Browser starts with ZERO hardcoded placeholder IPs and 100% opaque alpha=255!
    let mut ui = StandaloneOverlayUi::new("https://americasm.tech");
    assert!(
        ui.servers.is_empty(),
        "initial server list must be empty (0 hardcoded IPs)"
    );
    assert_eq!(ui.screen, OverlayScreen::StartupBrowser);
    let mut canvas = OverlayCanvas::new(1280, 720);
    let hud = InWorldHudSnapshot::default();
    ui.render(&mut canvas, &hud);
    assert!(
        canvas.pixels.chunks_exact(4).all(|px| px[3] == 255),
        "StartupBrowser canvas MUST be 100% opaque (alpha == 255 on every pixel)"
    );

    // 3. Hit-test tab switching (ALL -> WHITELISTED -> ALL).
    let mut tracker = InputTracker::default();
    let t0 = Instant::now();
    let wl_rect = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| (a == HitAction::SelectTab(BrowserTab::Whitelisted)).then_some(r))
        .expect("WHITELISTED tab rect");
    let res = process_window_message(
        &mut ui,
        &mut tracker,
        WM_LBUTTONDOWN,
        0,
        pack_xy(wl_rect.x + 5, wl_rect.y + 5),
        t0,
        || None,
    );
    assert!(res.consumed);
    assert_eq!(ui.tab, BrowserTab::Whitelisted);

    let all_rect = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| (a == HitAction::SelectTab(BrowserTab::All)).then_some(r))
        .expect("ALL tab rect");
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_LBUTTONDOWN,
        0,
        pack_xy(all_rect.x + 5, all_rect.y + 5),
        t0,
        || None,
    );
    assert_eq!(ui.tab, BrowserTab::All);

    // 4. Direct Connect focus + Ctrl+V clipboard paste + portless normalize + Connect button!
    assert_eq!(
        sanitize_clipboard_text("  americasm://play.americasm.tech/\r\n", 128),
        "americasm://play.americasm.tech/"
    );
    let dc_rect = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| (a == HitAction::FocusDirectConnect).then_some(r))
        .expect("Direct Connect rect");
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_LBUTTONDOWN,
        0,
        pack_xy(dc_rect.x + 10, dc_rect.y + 10),
        t0,
        || None,
    );
    assert!(ui.direct_connect_focused);

    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_CONTROL as usize,
        0,
        t0,
        || None,
    );
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_V as usize,
        0,
        t0,
        || Some("  americasm://play.americasm.tech/\r\n".to_owned()),
    );
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYUP,
        VK_CONTROL as usize,
        0,
        t0,
        || None,
    );
    assert_eq!(ui.direct_connect, "americasm://play.americasm.tech/");

    let conn_rect = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| (a == HitAction::ClickConnectButton).then_some(r))
        .expect("Connect button rect");
    let conn_res = process_window_message(
        &mut ui,
        &mut tracker,
        WM_LBUTTONDOWN,
        0,
        pack_xy(conn_rect.x + 10, conn_rect.y + 10),
        t0,
        || None,
    );
    assert!(conn_res.consumed);
    assert_eq!(
        conn_res.command,
        Some(OverlayCommand::Connect {
            endpoint: "play.americasm.tech:30120".to_owned(),
            server_name: "play.americasm.tech:30120".to_owned(),
        })
    );
    assert_eq!(ui.screen, OverlayScreen::Loading);

    // 5. Loading Screen MUST be 100% opaque (alpha == 255) and clickable Cancel returns to Browser!
    ui.render(&mut canvas, &hud);
    assert!(
        canvas.pixels.chunks_exact(4).all(|px| px[3] == 255),
        "Loading screen canvas MUST be 100% opaque (alpha == 255 on every pixel)"
    );
    let cancel_rect = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| (a == HitAction::ClickCancelLoading).then_some(r))
        .expect("Cancel button rect");
    let cancel_res = process_window_message(
        &mut ui,
        &mut tracker,
        WM_LBUTTONDOWN,
        0,
        pack_xy(cancel_rect.x + 10, cancel_rect.y + 10),
        t0,
        || None,
    );
    assert_eq!(cancel_res.command, Some(OverlayCommand::CancelConnect));
    assert_eq!(ui.screen, OverlayScreen::StartupBrowser);

    // 6. Double-click server row connects using internal endpoint without leaking raw IP into Direct Connect!
    ui.direct_connect.clear();
    ui.servers.push(ServerListing {
        server_id: "srv-harbor".to_owned(),
        name: "Harbor City RP".to_owned(),
        endpoint: "136.148.214.244:30120".to_owned(),
        profile: ServerProfile::High,
        players: 18,
        max_players: 64,
        tags: vec!["rp".to_owned()],
        last_seen_unix: 100,
        ..ServerListing::default()
    });
    ui.render(&mut canvas, &hud);
    let row0_rect = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| (a == HitAction::SelectServerRow(0)).then_some(r))
        .expect("row 0 rect");
    let click1 = process_window_message(
        &mut ui,
        &mut tracker,
        WM_LBUTTONDOWN,
        0,
        pack_xy(row0_rect.x + 20, row0_rect.y + 10),
        t0,
        || None,
    );
    assert_eq!(click1.command, None);
    assert!(
        ui.direct_connect.is_empty(),
        "clicking a public server row must NOT expose raw IP in Direct Connect box"
    );
    let click2 = process_window_message(
        &mut ui,
        &mut tracker,
        WM_LBUTTONDOWN,
        0,
        pack_xy(row0_rect.x + 20, row0_rect.y + 10),
        t0 + Duration::from_millis(120),
        || None,
    );
    assert_eq!(
        click2.command,
        Some(OverlayCommand::Connect {
            endpoint: "136.148.214.244:30120".to_owned(),
            server_name: "Harbor City RP".to_owned(),
        })
    );

    // 7. In-World HUD: transparent backdrop, Cash/Bank + Voice badge, T chat + Ctrl+V + Ctrl+A, Z scoreboard, N PTT.
    ui.enter_world();
    let in_world_hud = InWorldHudSnapshot {
        server_name: "Harbor City RP".to_owned(),
        player_count: 19,
        max_players: 64,
        rtt_ms: 28,
        local_nickname: "Player".to_owned(),
        cash: Some(2500),
        bank: Some(15000),
        voice_enabled: true,
        voice_ptt: true,
        voice_range: VoiceRange::Normal,
        peers: vec![(2, "Alice".to_owned())],
        ..InWorldHudSnapshot::default()
    };
    ui.render(&mut canvas, &in_world_hud);
    // Center pixel must stay transparent (alpha == 0). During gameplay the Cash/Bank corner is
    // empty (money shows only in the pause menu) and the Voice badge sits bottom-right.
    let center_off = ((360 * 1280) + 640) * 4;
    assert_eq!(canvas.pixels[center_off + 3], 0);
    let hud_off = ((25 * 1280) + (1280 - 40)) * 4;
    assert_eq!(canvas.pixels[hud_off + 3], 0);
    let voice_off = (((canvas.height as usize - 34) * 1280) + (1280 - 40)) * 4;
    assert_eq!(canvas.pixels[voice_off + 3], 255);

    // N keydown/keyup toggles PTT; Z keydown/keyup toggles Scoreboard; T opens Chat.
    let ptt_on = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_N as usize,
        0,
        t0,
        || None,
    );
    assert_eq!(ptt_on.command, Some(OverlayCommand::SetPtt(true)));
    let ptt_off = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYUP,
        VK_N as usize,
        0,
        t0,
        || None,
    );
    assert_eq!(ptt_off.command, Some(OverlayCommand::SetPtt(false)));
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_Z as usize,
        0,
        t0,
        || None,
    );
    assert!(ui.scoreboard_open);
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYUP,
        VK_Z as usize,
        0,
        t0,
        || None,
    );
    assert!(!ui.scoreboard_open);
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_T as usize,
        0,
        t0,
        || None,
    );
    assert!(ui.chat_open);
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_CONTROL as usize,
        0,
        t0,
        || None,
    );
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_V as usize,
        0,
        t0,
        || Some("hello world".to_owned()),
    );
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_A as usize,
        0,
        t0,
        || None,
    );
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYUP,
        VK_CONTROL as usize,
        0,
        t0,
        || None,
    );
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_MOUSEMOVE,
        0,
        pack_xy(50, 50),
        t0,
        || None,
    );
    let sent = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_RETURN as usize,
        0,
        t0,
        || None,
    );
    assert_eq!(
        sent.command,
        Some(OverlayCommand::SendChat("hello world".to_owned()))
    );
    assert!(!ui.chat_open);
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_ESCAPE as usize,
        0,
        t0,
        || None,
    );
}

#[test]
fn f8_dropdown_console_toggle_commands_history_scroll_and_clipboard() {
    use americasm::overlay_input::{
        InputTracker, VK_CONTROL, VK_DOWN, VK_ESCAPE, VK_F8, VK_RETURN, VK_UP, VK_V, WM_CHAR,
        WM_KEYDOWN, WM_KEYUP, WM_MOUSEWHEEL, process_window_message,
    };
    use americasm::overlay_ui::{
        COL_CONSOLE_BG, InWorldHudSnapshot, OverlayCanvas, OverlayCommand, OverlayScreen,
        StandaloneOverlayUi,
    };
    use americasm_proto::VoiceRange;
    use std::time::Instant;

    let mut ui = StandaloneOverlayUi::new("https://americasm.tech");
    ui.enter_world();
    let mut tracker = InputTracker::default();
    let t0 = Instant::now();
    let mut canvas = OverlayCanvas::new(1280, 720);
    let hud = InWorldHudSnapshot {
        connection_status: "Connected".to_owned(),
        server_name: "Harbor City RP".to_owned(),
        local_player_id: 7,
        identity_id: "cta:0123456789abcdef".to_owned(),
        encrypted: true,
        player_count: 12,
        max_players: 64,
        rtt_ms: 24,
        local_nickname: "Player".to_owned(),
        cash: None,
        bank: None,
        voice_enabled: true,
        voice_ptt: false,
        voice_range: VoiceRange::Normal,
        peers: Vec::new(),
        ..InWorldHudSnapshot::default()
    };

    // 1. InWorld does NOT capture input until F8 opens the console.
    assert!(!ui.console_open);
    assert!(!ui.captures_input());
    let open = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_F8 as usize,
        0,
        t0,
        || None,
    );
    assert!(open.consumed);
    assert!(ui.console_open);
    assert!(ui.captures_input());

    // Render the top-half see-through console over InWorld and verify the panel color.
    ui.render(&mut canvas, &hud);
    let log_pixel = ((40 * 1280) + 600) * 4;
    assert_eq!(&canvas.pixels[log_pixel..log_pixel + 4], &COL_CONSOLE_BG);

    // 2. Built-in `help`, `status`, `say`, `clear` commands + Up/Down history recall.
    let type_and_enter = |ui: &mut StandaloneOverlayUi,
                          tracker: &mut InputTracker,
                          cmd: &str|
     -> Option<OverlayCommand> {
        for ch in cmd.chars() {
            let _ = process_window_message(ui, tracker, WM_CHAR, ch as usize, 0, t0, || None);
        }
        process_window_message(ui, tracker, WM_KEYDOWN, VK_RETURN as usize, 0, t0, || None).command
    };

    assert_eq!(type_and_enter(&mut ui, &mut tracker, "help"), None);
    assert!(ui.console_logs.iter().any(|l| l.contains("CONNECT <HOST>")));

    assert_eq!(type_and_enter(&mut ui, &mut tracker, "status"), None);
    assert!(
        ui.console_logs
            .iter()
            .any(|l| l.contains("Harbor City RP") && l.contains("24 MS") && l.contains("PID: 7"))
    );

    assert_eq!(
        type_and_enter(&mut ui, &mut tracker, "say hello console"),
        Some(OverlayCommand::SendChat("hello console".to_owned()))
    );

    // Up/Down history recalls previous commands cleanly.
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_UP as usize,
        0,
        t0,
        || None,
    );
    assert_eq!(ui.console_input, "say hello console");
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_UP as usize,
        0,
        t0,
        || None,
    );
    assert_eq!(ui.console_input, "status");
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_DOWN as usize,
        0,
        t0,
        || None,
    );
    assert_eq!(ui.console_input, "say hello console");
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_DOWN as usize,
        0,
        t0,
        || None,
    );
    assert!(ui.console_input.is_empty());

    // Mouse-wheel scroll up/down adjusts console_scroll cleanly.
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_MOUSEWHEEL,
        (120i16 as u16 as usize) << 16,
        0,
        t0,
        || None,
    );
    assert!(ui.console_scroll > 0);
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_MOUSEWHEEL,
        ((-120i16) as u16 as usize) << 16,
        0,
        t0,
        || None,
    );
    assert_eq!(ui.console_scroll, 0);

    // `clear` empties console logs cleanly.
    assert_eq!(type_and_enter(&mut ui, &mut tracker, "clear"), None);
    assert!(ui.console_logs.is_empty());

    // 3. Ctrl+V paste + portless `connect play.americasm.tech` normalizes to `:30120`!
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_CONTROL as usize,
        0,
        t0,
        || None,
    );
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_V as usize,
        0,
        t0,
        || Some("connect play.americasm.tech\r\n".to_owned()),
    );
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYUP,
        VK_CONTROL as usize,
        0,
        t0,
        || None,
    );
    let conn_cmd = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_RETURN as usize,
        0,
        t0,
        || None,
    );
    assert_eq!(
        conn_cmd.command,
        Some(OverlayCommand::Connect {
            endpoint: "play.americasm.tech:30120".to_owned(),
            server_name: "play.americasm.tech:30120".to_owned(),
        })
    );
    assert!(!ui.console_open);
    assert_eq!(ui.screen, OverlayScreen::Loading);

    // 4. Re-open with F8 -> `disconnect` returns cleanly to StartupBrowser; `quit` emits Quit; Esc closes.
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_F8 as usize,
        0,
        t0,
        || None,
    );
    assert_eq!(
        type_and_enter(&mut ui, &mut tracker, "disconnect"),
        Some(OverlayCommand::Disconnect)
    );
    assert_eq!(ui.screen, OverlayScreen::StartupBrowser);
    assert_eq!(
        type_and_enter(&mut ui, &mut tracker, "quit"),
        Some(OverlayCommand::Quit)
    );
    let _ = process_window_message(
        &mut ui,
        &mut tracker,
        WM_KEYDOWN,
        VK_ESCAPE as usize,
        0,
        t0,
        || None,
    );
    assert!(!ui.console_open);
}

#[test]
fn v1_1_1_dpi_hitbox_scaling_and_antialiased_ttf_fonts_preserve_mixed_case() {
    use americasm::overlay_input::{
        InputTracker, WM_LBUTTONDOWN, process_window_message_scaled, scale_client_to_canvas,
    };
    use americasm::overlay_ui::{
        COL_BG_APP, COL_TEXT_PRIMARY, HitAction, InWorldHudSnapshot, OverlayCanvas, OverlayCommand,
        OverlayFont, StandaloneOverlayUi, active_font_face_name, is_embedded_outfit_loaded,
    };
    use std::time::Instant;

    // 1. Pure `scale_client_to_canvas` math: 1:1, 150% DPI downscale/upscale, zero guards.
    assert_eq!(
        scale_client_to_canvas(400, 300, 1280, 720, 1280, 720),
        (400.0, 300.0)
    );
    let (sx, sy) = scale_client_to_canvas(640, 360, 1280, 720, 1920, 1080);
    assert!((sx - 960.0).abs() < 1e-3 && (sy - 540.0).abs() < 1e-3);
    let (dx, dy) = scale_client_to_canvas(960, 540, 1920, 1080, 1280, 720);
    assert!((dx - 640.0).abs() < 1e-3 && (dy - 360.0).abs() < 1e-3);
    assert_eq!(
        scale_client_to_canvas(50, 75, 0, 720, 1280, 720),
        (50.0, 75.0)
    );
    assert_eq!(
        scale_client_to_canvas(50, 75, 1280, 720, 0, 720),
        (50.0, 75.0)
    );

    // 2. End-to-end scaled click: canvas is 1920x1080, OS client rect is 1280x720 (150% DPI).
    //    Clicking Refresh button in client-space hits the exact canvas-space Refresh HitRect!
    let mut ui = StandaloneOverlayUi::new("https://americasm.tech");
    let mut canvas = OverlayCanvas::new(1920, 1080);
    ui.render(&mut canvas, &InWorldHudSnapshot::default());
    let refresh_rect = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| (a == HitAction::ClickRefresh).then_some(r))
        .expect("Refresh button HitRect");
    let center_canvas_x = refresh_rect.x + refresh_rect.w / 2;
    let center_canvas_y = refresh_rect.y + refresh_rect.h / 2;
    let client_x = ((center_canvas_x as f32) * 1280.0 / 1920.0).round() as i32;
    let client_y = ((center_canvas_y as f32) * 720.0 / 1080.0).round() as i32;
    let lparam = ((client_x as u16 as usize) | ((client_y as u16 as usize) << 16)) as isize;

    let mut tracker = InputTracker::default();
    let res = process_window_message_scaled(
        &mut ui,
        &mut tracker,
        WM_LBUTTONDOWN,
        0,
        lparam,
        Some((1280, 720)),
        (1920, 1080),
        Instant::now(),
        || None,
    );
    assert!(res.consumed);
    assert_eq!(res.command, Some(OverlayCommand::RefreshDirectory));

    // 3. Embedded UI font faces + Segoe UI + Consolas anti-aliased mixed-case rendering on Windows.
    #[cfg(windows)]
    {
        assert!(
            is_embedded_outfit_loaded(),
            "embedded UI font faces must register via AddFontMemResourceEx"
        );
        let outfit_face =
            active_font_face_name(OverlayFont::Outfit, 16, 600).expect("UI font GDI face");
        assert!(
            outfit_face.to_ascii_lowercase().contains("outfit"),
            "expected Outfit GDI face, got {outfit_face:?}"
        );
        let segoe_face =
            active_font_face_name(OverlayFont::SegoeUi, 15, 500).expect("Segoe UI GDI face");
        assert!(
            segoe_face.to_ascii_lowercase().contains("segoe"),
            "expected Segoe UI GDI face, got {segoe_face:?}"
        );
        let consolas_face =
            active_font_face_name(OverlayFont::Consolas, 14, 400).expect("Consolas GDI face");
        assert!(
            consolas_face.to_ascii_lowercase().contains("consolas"),
            "expected Consolas GDI face, got {consolas_face:?}"
        );

        let mut c_mixed = OverlayCanvas::new(320, 64);
        c_mixed.clear(COL_BG_APP);
        c_mixed.draw_text_styled(
            10,
            10,
            "AmericasM",
            OverlayFont::Outfit,
            24,
            600,
            COL_TEXT_PRIMARY,
        );

        let mut c_upper = OverlayCanvas::new(320, 64);
        c_upper.clear(COL_BG_APP);
        c_upper.draw_text_styled(
            10,
            10,
            "AMERICASM",
            OverlayFont::Outfit,
            24,
            600,
            COL_TEXT_PRIMARY,
        );

        assert_ne!(
            c_mixed.pixels, c_upper.pixels,
            "TTF renderer must preserve mixed-case glyphs (NOT uppercase all text)"
        );
        assert!(
            c_mixed.pixels.chunks_exact(4).all(|px| px[3] == 255),
            "anti-aliased text on opaque canvas must preserve alpha == 255"
        );
        // Anti-aliased TTF text must contain intermediate blended luminance values strictly between
        // background COL_BG_APP[0] (0x17) and foreground COL_TEXT_PRIMARY[0] (0xE6).
        let intermediate_pixels = c_mixed
            .pixels
            .chunks_exact(4)
            .filter(|px| px[0] > COL_BG_APP[0] + 5 && px[0] < COL_TEXT_PRIMARY[0] - 5)
            .count();
        assert!(
            intermediate_pixels > 20,
            "expected smooth anti-aliased edge pixels, found only {intermediate_pixels}"
        );
    }
}

#[test]
fn v1_1_1_diagnostic_log_dual_paths_redaction_timestamp_and_256k_cap() {
    use americasm::diag_log::{
        CLIENT_VERSION, DIAGNOSTIC_LOG_FILENAME, MAX_LOG_BYTES, append_line_bounded,
        derive_install_dir, format_log_line, format_utc_timestamp, reset_file_with_line,
        resolve_log_paths, sanitize_log_text,
    };

    assert_eq!(CLIENT_VERSION, env!("CARGO_PKG_VERSION"));
    assert_eq!(DIAGNOSTIC_LOG_FILENAME, "americasm.log");
    assert_eq!(MAX_LOG_BYTES, 256 * 1024);

    // 1. Dual sink resolution: %LOCALAPPDATA%\AmericasM\americasm.log + <install_dir>\logs\americasm.log
    let lad = Path::new("C:\\Users\\Test\\AppData\\Local");
    let mods_dir = Path::new("C:\\HostGame\\mods");
    assert_eq!(derive_install_dir(mods_dir), Path::new("C:\\HostGame"));
    let paths = resolve_log_paths(Some(lad), Some(mods_dir));
    assert_eq!(paths.len(), 2);
    assert_eq!(
        paths[0],
        lad.join("AmericasM").join(DIAGNOSTIC_LOG_FILENAME)
    );
    assert_eq!(
        paths[1],
        Path::new("C:\\HostGame")
            .join("logs")
            .join(DIAGNOSTIC_LOG_FILENAME)
    );

    // 2. UTC ISO-8601 timestamp formatting & version/protocol header stamp.
    assert_eq!(format_utc_timestamp(0), "1970-01-01T00:00:00.000Z");
    assert_eq!(
        format_utc_timestamp(1_700_000_000_123),
        "2023-11-14T22:13:20.123Z"
    );
    let line = format_log_line(
        "masterlist",
        "url=https://americasm.tech status=ok servers=3",
    );
    assert!(line.contains(&format!("[v{CLIENT_VERSION} proto=2]")));
    assert!(line.contains("[masterlist]"));
    assert!(line.contains("servers=3"));

    // 3. CRLF stripping & secret/token/key redaction (ZERO private keys/tokens leaked).
    let raw =
        "connect host\r\nBearer supersecret123 token=abc999 private_key=deadbeef password hunter2";
    let clean = sanitize_log_text(raw);
    assert!(!clean.contains('\r') && !clean.contains('\n'));
    assert!(!clean.contains("supersecret123"));
    assert!(!clean.contains("abc999"));
    assert!(!clean.contains("deadbeef"));
    assert!(!clean.contains("hunter2"));
    assert!(clean.contains("[REDACTED]"));

    // 4. Bounded 256 KiB file cap verified on disk in isolated temp dir.
    let tmp = std::env::temp_dir().join(format!(
        "americasm_diag_log_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let log_file = tmp.join("logs").join(DIAGNOSTIC_LOG_FILENAME);
    assert!(reset_file_with_line(&log_file, &line));
    let big_line = format_log_line("console_cmd", &"a".repeat(480));
    let mut appended = 0usize;
    while append_line_bounded(&log_file, &big_line) {
        appended += 1;
        if appended > 2000 {
            panic!("bounded log failed to stop at 256 KiB cap");
        }
    }
    let final_len = std::fs::metadata(&log_file).unwrap().len();
    assert!(final_len <= MAX_LOG_BYTES);
    assert!(final_len > MAX_LOG_BYTES - 1024);

    // 5. The session log keeps going past the cap: a tail file holds the latest lines and rolls
    //    over into `americasm.tail.prev.log`; the head file keeps the session start.
    use americasm::diag_log::{append_line_rolling, tail_log_path};
    let tail = tail_log_path(&log_file);
    assert_eq!(tail.file_name().unwrap(), "americasm.tail.log");
    for i in 0..(appended * 3) {
        let l = format_log_line("console_cmd", &format!("{i:06} {}", "b".repeat(480)));
        assert!(
            append_line_rolling(&log_file, &l),
            "rolling append stopped at line {i}"
        );
    }
    assert_eq!(std::fs::metadata(&log_file).unwrap().len(), final_len);
    let tail_prev = log_file.with_file_name("americasm.tail.prev.log");
    assert!(std::fs::metadata(&tail).unwrap().len() <= MAX_LOG_BYTES);
    assert!(std::fs::metadata(&tail_prev).unwrap().len() <= MAX_LOG_BYTES);
    let latest = std::fs::read_to_string(&tail).unwrap();
    assert!(latest.contains(&format!("{:06} ", appended * 3 - 1)));

    // 6. A new session moves the last tail beside the previous log and starts clean.
    assert!(reset_file_with_line(&log_file, &line));
    assert!(!tail.exists() && !tail_prev.exists());
    let moved =
        std::fs::read_to_string(log_file.with_file_name("americasm.prev.tail.log")).unwrap();
    assert!(moved.contains(&format!("{:06} ", appended * 3 - 1)));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn v1_1_4_economy_json_character_creator_and_story_purge_signatures() {
    use americasm::overlay_ui::{
        DEFAULT_RP_PED_MODEL, OverlayCommand, RP_PED_PRESETS, StandaloneOverlayUi,
    };
    use americasm::runtime::parse_economy_balance_json;

    // 1. `"economy:balance"` JSON string parsing matches `americasm-economy` wire format.
    assert_eq!(
        parse_economy_balance_json(r#"{"cash":500,"bank":5000,"dirty":0}"#),
        (Some(500), Some(5000))
    );
    assert_eq!(
        parse_economy_balance_json(r#"{"cash":"1250","bank":"-50"}"#),
        (Some(1250), Some(-50))
    );

    // 2. Standalone Character Creator modal opens, captures input, types name, and submits RP ped.
    let mut ui = StandaloneOverlayUi::new("https://americasm.tech");
    ui.enter_world();
    assert!(!ui.captures_input());
    ui.open_character_creator("Karp");
    assert!(ui.captures_input());
    assert_eq!(ui.creator_name, "Karp");
    for ch in " Test".chars() {
        ui.on_text_char(ch);
    }
    let cmd = ui.on_enter().expect("submit character creator");
    assert_eq!(
        cmd,
        OverlayCommand::CreateCharacter {
            name: "Karp Test".to_owned(),
            ped_model: DEFAULT_RP_PED_MODEL,
            appearance: americasm::overlay_ui::CreatorAppearanceDraft {
                ped_model: DEFAULT_RP_PED_MODEL,
                ..americasm::overlay_ui::CreatorAppearanceDraft::default()
            },
        }
    );
    assert!(!RP_PED_PRESETS.is_empty());

    // Verify WM_INPUT Raw Input is consumed while creator is open and studio camera faces the ped.
    let mut tracker = americasm::overlay_input::InputTracker::default();
    let raw_res = americasm::overlay_input::process_window_message(
        &mut ui,
        &mut tracker,
        americasm::overlay_input::WM_INPUT,
        0,
        0,
        std::time::Instant::now(),
        || None,
    );
    assert!(
        raw_res.consumed,
        "WM_INPUT must be consumed while Character Creator is open"
    );
    let cam = americasm::runtime::build_creator_camera_frame([-5361.0, 3481.0, 66.8], 0.0, false);
    assert_eq!(
        cam[3][3], 0.0,
        "camFrame w must be 0.0 for exact world coordinates"
    );
    assert!(
        cam[3][1] > 3482.5,
        "studio camera must stand in front of ped facing +Y"
    );
    assert!(
        cam[1][1] < -0.9,
        "studio camera forward vector must face back toward ped"
    );
    // At the default spawn the Creator turns south so the camera is not behind the palm tree.
    let near_spawn = americasm::runtime::creator_view_heading([-5349.3, 3493.5, 66.8], 0.0);
    assert!((near_spawn - std::f32::consts::PI).abs() < 1e-6);
    let south_cam =
        americasm::runtime::build_creator_camera_frame([-5349.3, 3493.5, 66.8], near_spawn, false);
    assert!(
        south_cam[3][1] < 3491.5,
        "camera must stand south of the ped at the default spawn"
    );
    assert_eq!(
        americasm::runtime::creator_view_heading([-5361.0, 3451.0, 66.5], 1.5),
        1.5
    );

    ui.close_character_creator();
    assert!(!ui.captures_input());

    // 3. Repository `americasm-signatures.toml` declares all Story Purge, FOW, & Vehicle ECS AOBs.
    let sig_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("americasm-signatures.toml");
    let toml = std::fs::read_to_string(&sig_path).expect("read americasm-signatures.toml");
    for required in [
        "map_fow_hide",
        "map_fow_hide_render",
        "fwui_set_prop_from_binding",
        "vtable_currency_converter_1",
        "vtable_currency_converter_2",
        "crim_profile_on_action_site",
        "crim_profile_add_delta_site",
        "hud_vm_get_protag_site",
        "hud_vm_crim_profile_none_ret",
        "hud_vm_map_trust_site",
        "player_switch_start_site",
        "player_switch_disabled",
        "ui_feed_process_queue_site",
        "anim_scene_script_start_site",
        "ped_comp_config_flags",
        "ped_comp_stride",
        "ped_comp_map",
        "ped_comp_pools",
    ] {
        assert!(
            toml.contains(&format!("name = \"{required}\"")),
            "americasm-signatures.toml missing required signature '{required}'"
        );
    }
}

#[test]
fn v2_0_client_resources_local_snapshot_real_blips_static_imports_rpc_and_zero_leak() {
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use americasm::client_resources::{ClientResourceManager, LocalPlayerNativeState};
    use americasm_proto::{BagTarget, BagValue, PlayerId, StateBagStore};
    use americasm_resources::ResourceBundle;
    use americasm_scripting::{
        EVENT_RPC_REQUEST, EVENT_RPC_RESPONSE, ScriptValue, decode_script_args, encode_script_args,
    };

    let tmp = std::env::temp_dir().join(format!(
        "americasm_asi_v2_test_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let demo_dir = tmp.join("v2-asi-demo");
    std::fs::create_dir_all(demo_dir.join("client")).expect("mkdir");
    std::fs::write(
        demo_dir.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "v2-asi-demo"
version = "2.0.0"
author = "Test"
dependencies = ["americasm-lib >=2.0.0"]

[imports]
shared = ["@americasm-lib/init.lua"]

[scripts]
client = ["client/main.lua"]
"#,
    )
    .expect("write manifest");
    std::fs::write(
        demo_dir.join("client/main.lua"),
        r#"
local blipId = AddBlipForCoord(100.0, 200.0, 30.0, "Harbor Espresso")
ShowNotification("V2 Client Ready")
ShowHelpText("Press E to order")

local zoneHits = 0
lib.zones.sphere({
    coords = { x = 100.0, y = 200.0, z = 30.0 },
    radius = 5.0,
    onEnter = function()
        zoneHits = zoneHits + 1
        GlobalState.v2_zone_entered = zoneHits
    end,
    onExit = function()
        GlobalState.v2_zone_exited = true
    end,
})

CreateThread(function()
    local x, y, z = GetPlayerCoords()
    GlobalState.v2_local_x = math.floor(x or -1)
    GlobalState.v2_local_heading = math.floor((GetPlayerHeading() or -1) * 10)
    GlobalState.v2_local_health = math.floor(GetPlayerHealth() or -1)
    GlobalState.v2_local_in_veh = IsPlayerInVehicle() == true
    GlobalState.v2_blip_id = blipId

    local ok, payload = AwaitServerCallback("shop:price", 5000, "espresso")
    GlobalState.v2_rpc_ok = ok
    if type(payload) == "table" then
        GlobalState.v2_rpc_price = payload.price
    end
end)
"#,
    )
    .expect("write client/main.lua");

    let repo_lib_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("resources")
        .join("americasm-lib");
    let lib_bundle = ResourceBundle::load_from_dir(&repo_lib_dir).expect("load americasm-lib");
    let demo_bundle = ResourceBundle::load_from_dir(&demo_dir).expect("load v2-asi-demo");

    let mut mgr = ClientResourceManager::new();
    mgr.load_verified_bundle(lib_bundle)
        .expect("load americasm-lib into client manager");
    mgr.load_verified_bundle(demo_bundle)
        .expect("load v2-asi-demo with static @americasm-lib/init.lua import");

    assert_eq!(mgr.loaded_count(), 2);
    assert_eq!(
        mgr.active_blips().len(),
        1,
        "AddBlipForCoord must register a real ScriptBlip in InMemoryHostApi (no Lua shim)"
    );
    assert_eq!(mgr.active_blips()[0].label, "Harbor Espresso");
    assert!(mgr.owned_handle_count("v2-asi-demo") >= 1);

    let mut players = BTreeMap::new();
    players.insert(PlayerId(1), [100.0, 200.0, 30.0]);
    let mut bags = StateBagStore::new();
    let local_inside = LocalPlayerNativeState {
        player_id: None,
        pos: [100.0, 200.0, 30.0],
        heading_deg: 90.0,
        health: 87.0,
        in_vehicle: true,
        current_shop: None,
        ..LocalPlayerNativeState::default()
    };

    let t0 = Instant::now();
    let flush1 = mgr.poll_and_tick(t0, players.clone(), &bags, &[], Some(&local_inside));
    for (target, key, val, replicated) in &flush1.state_bag_writes {
        bags.apply_authoritative(*target, key.clone(), val.clone(), *replicated);
    }
    assert!(
        flush1
            .notifications
            .iter()
            .any(|n| n.body.contains("V2 Client Ready")),
        "ShowNotification must drain through real host HUD notice queue"
    );
    assert_eq!(flush1.help_text.as_deref(), Some("Press E to order"));

    // Extract outbound __am:rpc:req emitted by AwaitServerCallback coroutine.
    let rpc_req = flush1
        .server_events
        .iter()
        .find(|(name, _)| name == EVENT_RPC_REQUEST)
        .expect("AwaitServerCallback must emit __am:rpc:req");
    let req_args = decode_script_args(&rpc_req.1).expect("decode __am:rpc:req");
    let req_id = match req_args.first() {
        Some(ScriptValue::Int(i)) => *i as u32,
        other => panic!("expected req_id int, got {other:?}"),
    };
    assert_eq!(
        req_args.get(1),
        Some(&ScriptValue::Str("shop:price".to_owned()))
    );
    assert_eq!(
        req_args.get(2),
        Some(&ScriptValue::Array(vec![ScriptValue::Str(
            "espresso".to_owned()
        )]))
    );
    assert_eq!(mgr.pending_rpc_count(), 1);

    // Feed real __am:rpc:res from PlayerId::SERVER and verify coroutine resumes cleanly.
    let mut price_map = BTreeMap::new();
    price_map.insert("price".to_owned(), ScriptValue::Int(14));
    let res_payload = encode_script_args(&[
        ScriptValue::Int(i64::from(req_id)),
        ScriptValue::Bool(true),
        ScriptValue::Map(price_map),
    ])
    .expect("encode __am:rpc:res");
    let flush2 = mgr.dispatch_server_net_event(PlayerId::SERVER, EVENT_RPC_RESPONSE, &res_payload);
    for (target, key, val, replicated) in &flush2.state_bag_writes {
        bags.apply_authoritative(*target, key.clone(), val.clone(), *replicated);
    }
    assert_eq!(mgr.pending_rpc_count(), 0);

    // Advance one more tick while moving outside zone so onExit fires too.
    let local_outside = LocalPlayerNativeState {
        player_id: None,
        pos: [500.0, 500.0, 30.0],
        heading_deg: 90.0,
        health: 87.0,
        in_vehicle: true,
        current_shop: None,
        ..LocalPlayerNativeState::default()
    };
    let flush3 = mgr.poll_and_tick(
        t0 + Duration::from_millis(120),
        players,
        &bags,
        &[],
        Some(&local_outside),
    );
    for (target, key, val, replicated) in &flush3.state_bag_writes {
        bags.apply_authoritative(*target, key.clone(), val.clone(), *replicated);
    }

    assert_eq!(
        mgr.get_state_bag(BagTarget::Global, "v2_local_x"),
        Some(BagValue::Int(100))
    );
    assert_eq!(
        mgr.get_state_bag(BagTarget::Global, "v2_local_heading"),
        Some(BagValue::Int(15))
    );
    assert_eq!(
        mgr.get_state_bag(BagTarget::Global, "v2_local_health"),
        Some(BagValue::Int(87))
    );
    assert_eq!(
        mgr.get_state_bag(BagTarget::Global, "v2_local_in_veh"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        mgr.get_state_bag(BagTarget::Global, "v2_zone_entered"),
        Some(BagValue::Int(1))
    );
    assert_eq!(
        mgr.get_state_bag(BagTarget::Global, "v2_zone_exited"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        mgr.get_state_bag(BagTarget::Global, "v2_rpc_ok"),
        Some(BagValue::Bool(true))
    );
    assert_eq!(
        mgr.get_state_bag(BagTarget::Global, "v2_rpc_price"),
        Some(BagValue::Int(14))
    );

    // Deterministic teardown: unload_all must dispose all blips, handles, and pending RPCs.
    mgr.unload_all();
    assert_eq!(mgr.loaded_count(), 0);
    assert!(mgr.active_blips().is_empty());
    assert_eq!(mgr.owned_handle_count("v2-asi-demo"), 0);
    assert_eq!(mgr.pending_rpc_count(), 0);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn v2_1_unblockable_f8_shift_esc_wm_size_and_capped_nui_callback_drain() {
    use americasm::client_resources::{ClientResourceManager, LocalPlayerNativeState};
    use americasm::overlay_input::{
        InputTracker, NuiInputGate, VK_ESCAPE, VK_F8, VK_SHIFT, VK_T, WM_KEYDOWN, WM_KEYUP,
        WM_LBUTTONDOWN, WM_MOVE, WM_SIZE, process_window_message_with_nui,
    };
    use americasm::overlay_ui::{OverlayCommand, StandaloneOverlayUi};
    use americasm_nui::{NuiCallbackRequest, NuiLayer};
    use americasm_proto::{BagTarget, BagValue, PlayerId, StateBagStore};
    use americasm_resources::ResourceBundle;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::time::{Duration, Instant};

    // 1. Unblockable F8 & Shift+Esc escape hatches + WM_SIZE/WM_MOVE forwarding BEFORE WebView2 focus gating.
    let mut ui = StandaloneOverlayUi::new("http://127.0.0.1:0".to_owned());
    ui.enter_world();
    let mut tracker = InputTracker::default();
    let now = Instant::now();
    let nui_focused = NuiInputGate {
        has_focus: true,
        has_cursor: true,
        keep_input: false,
        game_paused: false,
    };

    // Focused NUI consumes ordinary game hotkeys (T) and mouse clicks.
    let res_t = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        nui_focused,
        WM_KEYDOWN,
        VK_T as usize,
        0,
        Some((1280, 720)),
        (1280, 720),
        now,
        || None,
    );
    assert!(res_t.consumed);
    assert!(
        !ui.chat_open,
        "T must not open D3D12 chat while NUI holds focus"
    );

    let res_click = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        nui_focused,
        WM_LBUTTONDOWN,
        0,
        (200 << 16) | 300,
        Some((1280, 720)),
        (1280, 720),
        now,
        || None,
    );
    assert!(res_click.consumed);

    // Unblockable F8 console ALWAYS toggles even when WebView2 NUI holds focus!
    let res_f8 = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        nui_focused,
        WM_KEYDOWN,
        VK_F8 as usize,
        0,
        Some((1280, 720)),
        (1280, 720),
        now,
        || None,
    );
    assert!(res_f8.consumed);
    assert!(
        ui.console_open,
        "F8 must toggle console even when NUI has focus"
    );
    // Close console again.
    let _ = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        nui_focused,
        WM_KEYDOWN,
        VK_F8 as usize,
        0,
        Some((1280, 720)),
        (1280, 720),
        now,
        || None,
    );
    assert!(!ui.console_open);

    // Unblockable Shift+Esc ALWAYS emits EmergencyReleaseNuiFocus BEFORE WebView2 focus gating!
    let _ = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        nui_focused,
        WM_KEYDOWN,
        VK_SHIFT as usize,
        0,
        Some((1280, 720)),
        (1280, 720),
        now,
        || None,
    );
    let res_escape = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        nui_focused,
        WM_KEYDOWN,
        VK_ESCAPE as usize,
        0,
        Some((1280, 720)),
        (1280, 720),
        now,
        || None,
    );
    assert!(res_escape.consumed);
    assert_eq!(
        res_escape.command,
        Some(OverlayCommand::EmergencyReleaseNuiFocus)
    );
    let _ = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        nui_focused,
        WM_KEYUP,
        VK_SHIFT as usize,
        0,
        Some((1280, 720)),
        (1280, 720),
        now,
        || None,
    );

    // WM_SIZE & WM_MOVE forward dimensions without consuming the OS message.
    let size_lparam = ((1080isize) << 16) | 1920isize;
    let res_size = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        nui_focused,
        WM_SIZE,
        0,
        size_lparam,
        Some((1920, 1080)),
        (1920, 1080),
        now,
        || None,
    );
    assert!(!res_size.consumed);
    assert_eq!(
        res_size.command,
        Some(OverlayCommand::NuiWindowResized {
            width: 1920,
            height: 1080,
        })
    );
    let res_move = process_window_message_with_nui(
        &mut ui,
        &mut tracker,
        nui_focused,
        WM_MOVE,
        0,
        0,
        Some((1920, 1080)),
        (1920, 1080),
        now,
        || None,
    );
    assert!(!res_move.consumed);
    assert_eq!(
        res_move.command,
        Some(OverlayCommand::NuiWindowResized {
            width: 1920,
            height: 1080,
        })
    );

    // 2. ClientResourceManager NUI frame mounting, americasm-lib UI primitives, 8/tick callback drain cap,
    //    and Focus Lease auto-release on unload.
    let tmp = std::env::temp_dir().join(format!(
        "americasm_asi_v2_1_nui_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let nui_mod = tmp.join("v21-nui-app");
    std::fs::create_dir_all(nui_mod.join("client")).unwrap();
    std::fs::create_dir_all(nui_mod.join("ui")).unwrap();
    std::fs::write(
        nui_mod.join("resource.toml"),
        r#"
[resource]
api_version = 2
name = "v21-nui-app"
version = "2.0.0"
dependencies = ["americasm-lib >=2.0.0"]

[capabilities]
nui = true

[imports]
shared = ["@americasm-lib/init.lua"]

[scripts]
client = ["client/main.lua"]

[nui]
page = "ui/index.html"
layer = "hud"
cursor_allowed = true
files = ["ui/index.html"]
"#,
    )
    .unwrap();
    std::fs::write(
        nui_mod.join("ui/index.html"),
        "<!doctype html><html><body>HUD</body></html>",
    )
    .unwrap();
    std::fs::write(
        nui_mod.join("client/main.lua"),
        r#"
local hitCount = 0
RegisterNUICallback("app:ping", function(data, cb)
    hitCount = hitCount + 1
    GlobalState.v21_cb_hits = hitCount
    SetNuiFocus(true, true)
    cb({ ok = true, seq = data.seq })
end)

lib.registerContext({
    id = "shop_ctx",
    title = "Corner Shop",
    options = {
        { title = "Coffee", description = "$5" },
    },
})
lib.showContext("shop_ctx")
lib.progressBar({ label = "Brewing", duration = 1500, canCancel = true })
lib.skillCheck({ "easy" }, { "E" })
lib.notify({ title = "Shop", description = "Welcome", type = "success" })
lib.showTextUI("Open Counter", { key = "E" })
GlobalState.v21_dialog_id = lib.inputDialog("Order", { { type = "number", label = "Qty", default = 1 } })
"#,
    )
    .unwrap();

    let repo_lib_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("resources")
        .join("americasm-lib");
    let lib_bundle = ResourceBundle::load_from_dir(&repo_lib_dir).expect("load americasm-lib");
    let app_bundle = ResourceBundle::load_from_dir(&nui_mod).expect("load v21-nui-app");

    let mut mgr = ClientResourceManager::new();
    mgr.load_verified_bundle(lib_bundle).unwrap();
    mgr.load_verified_bundle(app_bundle).unwrap();

    // Both frames mounted in deterministic z-order: v21-nui-app (Hud=100) < americasm-lib (Modal=300).
    let frames = mgr.nui().mounted_frames();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].resource, "v21-nui-app");
    assert_eq!(frames[0].layer, NuiLayer::Hud);
    assert_eq!(frames[0].z_index, 100);
    assert_eq!(frames[1].resource, "americasm-lib");
    assert_eq!(frames[1].layer, NuiLayer::Modal);
    assert_eq!(frames[1].z_index, 300);

    // Outbound messages emitted by americasm-lib UI primitives + focus acquired.
    let out_msgs = mgr.nui_mut().drain_outbound_messages();
    assert!(
        out_msgs.iter().any(|m| m.contains("\"showContext\"")),
        "lib.showContext must emit showContext NUI payload"
    );
    assert!(
        out_msgs.iter().any(|m| m.contains("\"progressStart\"")),
        "lib.progressBar must emit progressStart NUI payload"
    );
    assert!(
        out_msgs.iter().any(|m| m.contains("\"skillCheckStart\"")),
        "lib.skillCheck must emit skillCheckStart NUI payload"
    );
    assert!(
        out_msgs.iter().any(|m| m.contains("\"openInputDialog\"")),
        "lib.inputDialog must emit openInputDialog NUI payload"
    );
    let Some(BagValue::Int(dialog_id)) = mgr.get_state_bag(BagTarget::Global, "v21_dialog_id")
    else {
        panic!("missing Order dialog id");
    };
    assert!(mgr.nui().focus().has_focus);
    assert_eq!(mgr.nui().focus_owner(), Some("americasm-lib"));

    // Enqueue 12 inbound NUI callbacks -> tick 1 MUST cap at 8, tick 2 drains remaining 4!
    for seq in 1..=12u64 {
        mgr.nui_mut()
            .enqueue_inbound_callback(NuiCallbackRequest {
                resource: "v21-nui-app".to_owned(),
                callback: "app:ping".to_owned(),
                req_id: seq,
                payload_json: format!(r#"{{"seq":{seq}}}"#),
                target: String::new(),
            })
            .unwrap();
    }

    let mut players = BTreeMap::new();
    players.insert(PlayerId(1), [0.0, 0.0, 70.0]);
    let bags = StateBagStore::new();
    let lp = LocalPlayerNativeState::default();
    let t0 = Instant::now();
    let f1 = mgr.poll_and_tick(t0, players.clone(), &bags, &[], Some(&lp));
    assert_eq!(f1.nui_callbacks_processed, 8);
    assert_eq!(
        mgr.get_state_bag(BagTarget::Global, "v21_cb_hits"),
        Some(BagValue::Int(8))
    );
    assert_eq!(mgr.nui().focus_owner(), Some("v21-nui-app"));

    let f2 = mgr.poll_and_tick(
        t0 + Duration::from_millis(60),
        players.clone(),
        &bags,
        &[],
        Some(&lp),
    );
    assert_eq!(f2.nui_callbacks_processed, 4);
    assert_eq!(
        mgr.get_state_bag(BagTarget::Global, "v21_cb_hits"),
        Some(BagValue::Int(12))
    );

    assert_eq!(mgr.nui().focus_owner(), Some("v21-nui-app"));
    mgr.unload_resource("v21-nui-app");
    assert_eq!(mgr.nui().mounted_frame_count(), 1);
    assert_eq!(mgr.owned_handle_count("v21-nui-app"), 0);
    assert_eq!(mgr.nui().focus_owner(), Some("americasm-lib"));
    assert!(mgr.nui().focus().has_focus);
    assert!(mgr.nui().focus().has_cursor);
    assert!(!mgr.nui().focus().keep_input);

    mgr.nui_mut()
        .enqueue_inbound_callback(NuiCallbackRequest {
            resource: "americasm-lib".to_owned(),
            callback: "lib:inputCancel".to_owned(),
            req_id: 13,
            payload_json: format!(r#"{{"id":{dialog_id},"caller":"v21-nui-app"}}"#),
            target: String::new(),
        })
        .unwrap();
    let cancelled = mgr.poll_and_tick(
        t0 + Duration::from_millis(120),
        players,
        &bags,
        &[],
        Some(&lp),
    );
    assert_eq!(cancelled.nui_callbacks_processed, 1);
    assert_eq!(mgr.nui().focus_owner(), None);
    assert!(!mgr.nui().focus().has_focus);
    assert!(!mgr.nui().focus().has_cursor);

    // Resize updates surface dimensions cleanly.
    mgr.resize_nui(1920, 1080);
    assert_eq!(mgr.nui().surface().width, 1920);
    assert_eq!(mgr.nui().surface().height, 1080);

    mgr.unload_all();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn v2_2_resolved_combat_vehicle_sync_group2_and_group3_aobs_present_and_graceful() {
    use americasm::discovery::ResolvedCombatVehicleSync;
    use americasm_aob::Pattern;

    // 1. Empty map degrades gracefully (`Option<usize>` -> all None, 0 resolved).
    let empty = ResolvedCombatVehicleSync::from_symbol_map(&HashMap::new());
    assert_eq!(empty.resolved_count(), 0);
    assert!(empty.ped_comp_weapon_get.is_none());
    assert!(empty.ped_warp_into_vehicle_seat.is_none());

    // 2. Live `americasm-signatures.toml` contains all 31 PE-verified Group 2 & Group 3 AOBs
    //    with valid masked byte patterns and zero duplicate signature names.
    let toml_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("americasm-signatures.toml");
    let toml_text = std::fs::read_to_string(&toml_path).expect("read americasm-signatures.toml");

    let mut names = std::collections::HashSet::new();
    let mut mock_map = HashMap::new();
    let mut cur_name: Option<String> = None;
    for line in toml_text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("name = \"")
            && let Some(n) = rest.strip_suffix('"')
        {
            assert!(
                names.insert(n.to_owned()),
                "duplicate signature name '{n}' in americasm-signatures.toml"
            );
            cur_name = Some(n.to_owned());
        } else if let Some(rest) = trimmed.strip_prefix("pattern = \"")
            && let Some(pat) = rest.strip_suffix('"')
        {
            Pattern::parse_tls_safe(pat).unwrap_or_else(|e| {
                panic!(
                    "invalid AOB pattern for '{}': {e}",
                    cur_name.as_deref().unwrap_or("?")
                )
            });
            if let Some(ref n) = cur_name {
                mock_map.insert(n.clone(), 0x10_0000 + mock_map.len() * 0x10);
            }
        }
    }

    let expected_v2_2 = [
        // Group 2: Combat, weapons, health
        "ped_comp_weapon_get",
        "ped_get_equipped_weapon_in_slot",
        "weapon_info_get",
        "item_info_get",
        "weapon_set_equipped_info",
        "weapon_ensure_unarmed",
        "unarmed_weapon_info",
        "entity_get_health",
        "entity_get_dead_threshold",
        "ped_set_health",
        "entity_set_invincible",
        "entity_clear_armor",
        "entity_add_armor",
        "entity_is_dead_or_fatal",
        // The engine's per-round fire call (2026-12-10 weapon RE).
        "weapon_fire_event_site",
        // Group 3: Multi-passenger seats, doors, damage, RGB
        "global_comp_registry",
        "veh_comp_seats_get",
        "ped_warp_into_vehicle_seat",
        "veh_set_heading",
        "veh_comp_stride",
        "veh_comp_map",
        "veh_comp_pools",
        "veh_comp_doors_get",
        "veh_door_find_by_id",
        "veh_set_door_open",
        "veh_set_door_shut",
        "veh_door_set_open_ratio",
        "veh_light_key_set",
        "veh_set_window_state",
        "veh_comp_lights_get",
        "veh_comp_siren_get",
        "veh_set_light_flags_by_handle",
        "veh_set_siren_active",
        "veh_comp_damage_get",
        "veh_get_part_damage",
        "veh_part_get_health",
        "veh_get_custom_shader_effect",
        "veh_cse_apply_color",
        "veh_set_custom_rgb_color",
    ];
    for sym in expected_v2_2 {
        assert!(
            names.contains(sym),
            "missing PE-verified V2.2 AOB '{sym}' in americasm-signatures.toml"
        );
    }

    let resolved = ResolvedCombatVehicleSync::from_symbol_map(&mock_map);
    assert_eq!(resolved.resolved_count(), expected_v2_2.len());
    assert!(resolved.ped_comp_weapon_get.is_some());
    assert!(resolved.ped_set_health.is_some());
    assert!(resolved.veh_comp_seats_get.is_some());
    assert!(resolved.ped_warp_into_vehicle_seat.is_some());
    assert!(resolved.veh_set_custom_rgb_color.is_some());
    assert!(resolved.weapon_fire_event_site.is_some());
    // Driver input sync (optional, outside the count).
    assert!(resolved.veh_control_read.is_some());
    assert!(resolved.veh_control_write.is_some());
    // 4.0 dent sync (optional, outside the count).
    assert!(resolved.deform_entity_root.is_some());
    assert!(resolved.deform_ensure.is_some());
    assert!(resolved.deform_set_points.is_some());
    // v10.3 weapon and health calls (optional, outside the count).
    assert!(resolved.ped_equip_weapon_request.is_some());
    assert!(resolved.ped_weapon_manager_get.is_some());
    assert!(resolved.ped_health_pools_get.is_some());
    assert!(resolved.health_pools_add.is_some());
    assert!(resolved.ped_health_refill.is_some());
    // v10.4 remote fire, armor and talking-face calls (optional, outside the count).
    assert!(resolved.weapon_fire.is_some());
    assert!(resolved.weapon_manager_get_weapon.is_some());
    assert!(resolved.weapon_set_clip_ammo.is_some());
    assert!(resolved.ped_comp_armor_get.is_some());
    assert!(resolved.ped_comp_facial_requests_get.is_some());
    assert!(resolved.ped_facial_mood_request_owned.is_some());
    assert!(resolved.ped_facial_mood_release_owner.is_some());
    assert!(resolved.ped_facial_set_enabled.is_some());
    // v10.6 avatar weapon components and the health max fix (optional, outside the count).
    assert!(resolved.ped_ensure_weapon_manager.is_some());
    assert!(resolved.ped_ensure_inventory_component.is_some());
    assert!(resolved.ped_inventory_setup.is_some());
    assert!(resolved.health_pool_set_multiplier.is_some());
}

#[test]
fn v2_2_rage9_entity_0x30_guard_and_combat_vehicle_helpers() {
    use americasm::world_sync::{
        ENTITY_HANDLE_OFF, ENTITY_TYPE_OFF, ENTITY_TYPE_PED, ENTITY_TYPE_VEHICLE, INVALID_MODEL_ID,
        PED_COMP_PHYSICS_SLOT, PED_COMP_VEHICLE_SLOT, PED_IN_VEHICLE_BIT, PED_PHYSICS_VEL_OFF,
        PED_VEHICLE_FLAGS_OFF, WEAPON_UNARMED_HASH, build_vehicle_seat_occupants,
        clamp_safe_ped_health, compute_local_player_flags, detect_ped_seat_in_array,
        find_shot_target_hit, is_valid_ped_entity, is_valid_vehicle_entity, normalize_weapon_hash,
        parse_rgb_color,
    };
    use americasm_proto::{BagValue, NetEntityId, PlayerId, PlayerState, player_flags};

    // 1. Verify exact RAGE9 constants.
    assert_eq!(ENTITY_TYPE_OFF, 0x30);
    assert_eq!(ENTITY_TYPE_VEHICLE, 2);
    assert_eq!(ENTITY_TYPE_PED, 3);
    assert_eq!(INVALID_MODEL_ID, 0x003f_ffff);
    assert_eq!(PED_COMP_PHYSICS_SLOT, 0x32);
    assert_eq!(PED_PHYSICS_VEL_OFF, 0x620);
    assert_eq!(PED_COMP_VEHICLE_SLOT, 0x47);
    assert_eq!(PED_VEHICLE_FLAGS_OFF, 0x10);
    assert_eq!(PED_IN_VEHICLE_BIT, 0x20);

    // 2. Old 0x0a offset MUST fail guard; RAGE9 0x30 offset with PED=3 / VEH=2 MUST pass.
    let vt = 0x1400_5678usize;
    let handle = 0x0006_0042u32;
    let mut old_layout_ped = [0u8; 0x100];
    old_layout_ped[0..8].copy_from_slice(&vt.to_le_bytes());
    old_layout_ped[0x0a] = 4; // legacy wrong offset
    old_layout_ped[ENTITY_HANDLE_OFF..ENTITY_HANDLE_OFF + 4].copy_from_slice(&handle.to_le_bytes());
    assert!(
        !is_valid_ped_entity(old_layout_ped.as_ptr() as usize, handle, vt),
        "legacy 0x0a entity type offset must be rejected"
    );

    let mut rage9_ped = [0u8; 0x100];
    rage9_ped[0..8].copy_from_slice(&vt.to_le_bytes());
    rage9_ped[0x30] = 3;
    rage9_ped[ENTITY_HANDLE_OFF..ENTITY_HANDLE_OFF + 4].copy_from_slice(&handle.to_le_bytes());
    assert!(is_valid_ped_entity(rage9_ped.as_ptr() as usize, handle, vt));
    assert!(!is_valid_vehicle_entity(
        rage9_ped.as_ptr() as usize,
        handle,
        vt
    ));

    let mut rage9_veh = rage9_ped;
    rage9_veh[0x30] = 2;
    assert!(is_valid_vehicle_entity(
        rage9_veh.as_ptr() as usize,
        handle,
        vt
    ));
    assert!(!is_valid_ped_entity(
        rage9_veh.as_ptr() as usize,
        handle,
        vt
    ));

    // 3. Weapon normalization & safe health clamp (never drops below dead_threshold + 1.0).
    assert_eq!(normalize_weapon_hash(WEAPON_UNARMED_HASH), 0);
    // FiveM's WEAPON_PISTOL is no item in this game: it becomes the game's pistol item.
    assert_eq!(normalize_weapon_hash(0x1b06_d571), 0x29eb_8ae0);
    assert_eq!(normalize_weapon_hash(0x29eb_8ae0), 0x29eb_8ae0);
    assert_eq!(
        normalize_weapon_hash(0x0567_1924),
        0,
        "an unarmed item is empty hands"
    );
    // Downed: alive and out of the engine's dying band (no groaning while held down).
    assert_eq!(clamp_safe_ped_health(0.0, 100.0, true), 150.0);
    assert_eq!(clamp_safe_ped_health(0.0, 100.0, false), 101.0);
    assert_eq!(clamp_safe_ped_health(50.0, 100.0, false), 150.0);
    assert_eq!(clamp_safe_ped_health(100.0, 100.0, false), 200.0);

    // 4. Local combat flags (AIMING / DEAD / SPRINTING / CROUCHING / IN_VEHICLE).
    let f_sprint =
        compute_local_player_flags(false, [6.0, 0.0, 0.0], 0x1b06_d571, true, false, false);
    assert_ne!(f_sprint & player_flags::SPRINTING, 0);
    assert_ne!(f_sprint & player_flags::AIMING, 0);
    assert_eq!(f_sprint & player_flags::DEAD, 0);
    let f_crouch = compute_local_player_flags(false, [1.0, 0.0, 0.0], 0, true, true, false);
    assert_ne!(f_crouch & player_flags::CROUCHING, 0);
    assert_eq!(
        f_crouch & player_flags::AIMING,
        0,
        "unarmed cannot set AIMING"
    );
    let f_dead = compute_local_player_flags(false, [6.0, 0.0, 0.0], 0x1b06_d571, true, true, true);
    assert_eq!(f_dead, player_flags::DEAD);

    // 5. Multi-seat detection (`0..=15`) & seat_occupants population & RGB parsing.
    let target_ped = 0x0000_7ff0_1000_2000usize;
    let seats = [0x0000_7ff0_1000_1000usize, 0, target_ped | 0x3, 0];
    assert_eq!(detect_ped_seat_in_array(&seats, target_ped), Some(2));
    assert_eq!(
        detect_ped_seat_in_array(&seats, 0x0000_7ff0_1000_9990),
        None
    );

    let vid = NetEntityId(42);
    let remotes = vec![
        (
            PlayerId(2),
            PlayerState {
                player_id: PlayerId(2),
                pos: [10.0, 20.0, 5.0],
                flags: player_flags::IN_VEHICLE,
                veh_net_id: vid,
                seat_idx: 1,
                ..PlayerState::default()
            },
        ),
        (
            PlayerId(3),
            PlayerState {
                player_id: PlayerId(3),
                pos: [10.0, 20.0, 5.0],
                flags: player_flags::IN_VEHICLE,
                veh_net_id: vid,
                seat_idx: 3,
                ..PlayerState::default()
            },
        ),
    ];
    assert_eq!(
        build_vehicle_seat_occupants(vid, PlayerId(1), 0, &remotes),
        vec![(0, PlayerId(1)), (1, PlayerId(2)), (3, PlayerId(3))]
    );
    assert_eq!(
        parse_rgb_color(&BagValue::Int(0x112233)),
        Some((0x11, 0x22, 0x33))
    );
    assert_eq!(
        parse_rgb_color(&BagValue::Str("#5B8E1C".to_owned())),
        Some((0x5B, 0x8E, 0x1C))
    );

    // 6. Client shot raycast hit-test (headshot + body hit + dead player skipped).
    let targets = vec![
        (
            PlayerId(7),
            PlayerState {
                player_id: PlayerId(7),
                pos: [0.0, 10.0, 0.0],
                flags: player_flags::DEAD,
                ..PlayerState::default()
            },
        ),
        (
            PlayerId(8),
            PlayerState {
                player_id: PlayerId(8),
                pos: [0.0, 15.0, 0.0],
                ..PlayerState::default()
            },
        ),
    ];
    let hit_head = find_shot_target_hit([0.0, 0.0, 0.65], [0.0, 1.0, 0.0], 100.0, &targets)
        .expect("headshot must hit live player 8 and skip dead player 7");
    assert_eq!(hit_head.0, PlayerId(8));
    assert!(hit_head.2, "z=+0.65 ray must classify as headshot");
    let hit_body = find_shot_target_hit([0.0, 0.0, 0.0], [0.0, 1.0, 0.0], 100.0, &targets)
        .expect("body shot must hit");
    assert_eq!(hit_body.0, PlayerId(8));
    assert!(
        !hit_body.2,
        "z=0.0 pelvis ray must not classify as headshot"
    );
    assert!(find_shot_target_hit([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], 100.0, &targets).is_none());
}

#[test]
fn v2_3_resolved_world_3d_sync_group1_and_group4_aobs_present_and_graceful() {
    use americasm::discovery::ResolvedWorld3dSync;

    let toml_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("americasm-signatures.toml");
    let toml_text = std::fs::read_to_string(&toml_path).expect("read americasm-signatures.toml");

    // All 39 PE-verified Group 1 (9 camera) + Group 4 (30 clothing/blips/emotes) AOBs must be present.
    let required_v2_3 = [
        // Group 1 (9)
        "primary_game_viewport",
        "render_thread_viewports",
        "render_thread_buf_idx",
        "rendered_cam_frame",
        "active_rendered_camera",
        "cam_commit_site",
        "cam_commit_rendered_frame",
        "viewport_get_grc",
        "viewport_regenerate_matrices",
        // Group 4.1 MetaPed Clothing (12)
        "metaped_build_var12_item",
        "metaped_build_var12_outfit",
        "ped_stream_and_apply_var12",
        "metaped_get_variants",
        "metaped_find_item",
        "metaped_find_outfit",
        "metaped_get_item_category",
        "metaped_remove_category",
        "ped_strip_headgear",
        "metaped_catalog_b",
        "ped_comp_variation_get",
        "ped_meta_set_anim_expr_float",
        // Group 4.2 Native Blips (9)
        "rage_alloc",
        "blip_target_entity_ctor",
        "blip_mgr_alloc_and_create",
        "blip_mgr_remove_by_handle",
        "blip_manager",
        "default_ped_blip_style_hash",
        "vtable_blip_target_coord",
        "blip_style_table_ptr",
        "blip_style_lookup",
        // Group 4.3 Emotes / Anim & Task Dispatch (9)
        "anim_manager",
        "anim_dict_lookup",
        "ped_script_task_give",
        "task_operator_new",
        "event_operator_new",
        "event_give_ped_task_ctor",
        "ped_intel_add_event",
        "task_tree_clear_priority",
        "ped_comp_intelligence_get",
    ];
    let mut synthetic_map = std::collections::HashMap::new();
    for (idx, name) in required_v2_3.iter().enumerate() {
        let needle = format!("name = \"{name}\"");
        let count = toml_text.matches(&needle).count();
        assert_eq!(
            count, 1,
            "americasm-signatures.toml must contain exactly one V2.3 AOB entry for '{name}'"
        );
        synthetic_map.insert((*name).to_owned(), 0x10000 + idx * 0x20);
    }

    let resolved = ResolvedWorld3dSync::from_symbol_map(&synthetic_map);
    assert_eq!(resolved.resolved_count(), 39);
    assert!(resolved.primary_game_viewport.is_some());
    assert!(resolved.blip_mgr_alloc_and_create.is_some());
    assert!(resolved.ped_stream_and_apply_var12.is_some());
    assert!(resolved.anim_manager.is_some());

    // Graceful degradation when TOML/text has zero matches (every field `None`).
    let empty = ResolvedWorld3dSync::resolve_from_toml(&toml_text, &[0x90u8; 256], 0x1000);
    assert_eq!(empty.resolved_count(), 0);
}

#[test]
fn v2_3_world_to_screen_projection_clip_ndc_and_overlay_render() {
    use americasm::overlay_d3d12::{mul_mat4_col_major, world_to_screen};
    use americasm::overlay_ui::{
        COL_BG_APP, COL_DANGER, COL_HEALTH_MID, COL_STATUS_ONLINE, CameraProjectionSnapshot,
        InWorldHudSnapshot, NametagRender, OverlayCanvas, WorldMarkerRender, WorldTextRender,
        health_bar_color, render_world_3d_overlay,
    };

    // Standard right-handed perspective looking along -Z (`P[2][3] = -1.0`), camera at origin.
    let view = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ];
    let proj = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, -1.0, -1.0],
        [0.0, 0.0, -0.1, 0.0],
    ];
    let vp = mul_mat4_col_major(&proj, &view);

    // Center point straight ahead at z = -10.0 -> exact center of 1920x1080 viewport.
    let (sx, sy, _ndc_z) = world_to_screen([0.0, 0.0, -10.0], &vp, 1920.0, 1080.0)
        .expect("in-front point must project");
    assert!((sx - 960.0).abs() < 1e-3);
    assert!((sy - 540.0).abs() < 1e-3);

    // Top-right quadrant (+x, +y at z = -10.0 -> ndc_x = +0.5, ndc_y = +0.5 -> sx = 1440, sy = 270).
    let (sx2, sy2, _) = world_to_screen([5.0, 5.0, -10.0], &vp, 1920.0, 1080.0)
        .expect("off-center point must project");
    assert!((sx2 - 1440.0).abs() < 1e-3);
    assert!((sy2 - 270.0).abs() < 1e-3);

    // Near-plane clip (`w <= 0.01`) & behind camera (`z > 0`) MUST return None.
    assert!(world_to_screen([0.0, 0.0, -0.005], &vp, 1920.0, 1080.0).is_none());
    assert!(world_to_screen([0.0, 0.0, 5.0], &vp, 1920.0, 1080.0).is_none());
    assert!(world_to_screen([f32::NAN, 0.0, -5.0], &vp, 1920.0, 1080.0).is_none());
    assert!(world_to_screen([0.0, 0.0, -5.0], &vp, 0.0, 1080.0).is_none());

    // Flat health bar color buckets (`#38B261` / `#E0A326` / `#D94444`).
    assert_eq!(health_bar_color(0.95), COL_STATUS_ONLINE);
    assert_eq!(health_bar_color(0.45), COL_HEALTH_MID);
    assert_eq!(health_bar_color(0.15), COL_DANGER);

    // Render 3D ground marker + floating 3D prompt + overhead nametags (1 within 25 m, 1 culled at 40 m).
    let mut canvas = OverlayCanvas::new(640, 360);
    let hud = InWorldHudSnapshot {
        camera: Some(CameraProjectionSnapshot {
            view_proj: vp,
            cam_pos: [0.0, 0.0, 0.0],
            cam_fwd: [0.0, 0.0, -1.0],
        }),
        world_markers: vec![WorldMarkerRender {
            handle: 1,
            kind: 0,
            pos: [0.0, -1.0, -8.0],
            scale: [1.5, 1.5, 1.0],
            color: [0x4C, 0xA3, 0xE8, 0xFF],
            draw_dist: 40.0,
            ground: None,
            visible: 1.0,
        }],
        world_texts: vec![WorldTextRender {
            handle: 1,
            pos: [-2.0, 0.0, -10.0],
            text: "[E] Open Garage".to_owned(),
            max_dist: 20.0,
        }],
        nametags: vec![
            NametagRender {
                player_id: 7,
                name: "Elena".to_owned(),
                world_pos: [2.0, 1.0, -10.0],
                downed: false,
                speaking: true,
            },
            NametagRender {
                player_id: 9,
                name: "TooFar".to_owned(),
                world_pos: [0.0, 0.0, -40.0],
                downed: true,
                speaking: false,
            },
        ],
        ..InWorldHudSnapshot::default()
    };
    render_world_3d_overlay(&mut canvas, &hud);
    let has_badge_bg = canvas.pixels.chunks_exact(4).any(|px| px == COL_BG_APP);
    let has_green_bar = canvas
        .pixels
        .chunks_exact(4)
        .any(|px| px == COL_STATUS_ONLINE);
    let has_danger_from_culled = canvas.pixels.chunks_exact(4).any(|px| px == COL_DANGER);
    assert!(
        has_badge_bg,
        "3D world text / nametag must paint flat #171A21 badges"
    );
    assert!(has_green_bar, "the speaking indicator must paint #38B261");
    assert!(
        !has_danger_from_culled,
        "player at 40 m (> 25 m NAMETAG_MAX_DIST) must be distance-culled"
    );
}

#[test]
fn v2_3_mp_blip_allowlist_protects_mp_blips_during_story_sweep() {
    use americasm::runtime::{
        mp_blip_allowlist_clear, mp_blip_allowlist_contains, mp_blip_allowlist_insert,
        mp_blip_allowlist_remove, sweep_story_blips_with_allowlist,
    };
    use std::collections::HashSet;

    // Synthetic fwPool<CBlip> with 2 occupied slots:
    // Slot 0: SP story blip (handle = 0x1001, NOT in allowlist) -> MUST be hidden.
    // Slot 1: MP script blip (handle = 0x2002, IN MP_BLIP_ALLOWLIST) -> MUST remain visible!
    const BLIP_STRIDE: usize = 0x150;
    let mut storage = vec![0u8; 2 * BLIP_STRIDE];
    let flags: [u32; 2] = [0xFFFF_FFFF, 0xFFFF_FFFF];

    // Slot 0 (story blip)
    storage[0x88..0x8c].copy_from_slice(&0x1122_3344u32.to_le_bytes());
    storage[0xa9] = 0x03;
    storage[0x114..0x116].copy_from_slice(&0x0001u16.to_le_bytes());
    storage[0x140..0x144].copy_from_slice(&0x1001u32.to_le_bytes());

    // Slot 1 (allowlisted MP script blip)
    let s1 = BLIP_STRIDE;
    storage[s1 + 0x88..s1 + 0x8c].copy_from_slice(&0x5566_7788u32.to_le_bytes());
    storage[s1 + 0xa9] = 0x03;
    storage[s1 + 0x114..s1 + 0x116].copy_from_slice(&0x0001u16.to_le_bytes());
    storage[s1 + 0x140..s1 + 0x144].copy_from_slice(&0x2002u32.to_le_bytes());

    let mut pool = [0u8; 0x40];
    pool[0x00..0x08].copy_from_slice(&(storage.as_mut_ptr() as u64).to_le_bytes());
    pool[0x08..0x0c].copy_from_slice(&(BLIP_STRIDE as u32).to_le_bytes());
    pool[0x0c..0x10].copy_from_slice(&2u32.to_le_bytes());
    pool[0x28..0x30].copy_from_slice(&(flags.as_ptr() as u64).to_le_bytes());
    pool[0x30..0x34].copy_from_slice(&1u32.to_le_bytes());

    let pool_global = pool.as_mut_ptr() as u64;
    let pool_global_addr = (&pool_global as *const u64) as usize;

    let mut allowlist = HashSet::new();
    allowlist.insert(0x2002u32);

    let swept = sweep_story_blips_with_allowlist(pool_global_addr, 0, 0, &allowlist);
    assert_eq!(
        swept, 1,
        "only the non-allowlisted story blip should be hidden"
    );
    assert_eq!(storage[0xa9], 0, "story blip display mask must be cleared");
    assert_ne!(
        u16::from_le_bytes([storage[0x114], storage[0x115]]) & 0x20,
        0,
        "story blip HIDDEN flag must be set"
    );
    assert_eq!(
        storage[s1 + 0xa9],
        0x03,
        "MP allowlisted blip display mask must remain 0x03 (Minimap+PauseMap)"
    );
    assert_eq!(
        u16::from_le_bytes([storage[s1 + 0x114], storage[s1 + 0x115]]) & 0x20,
        0,
        "MP allowlisted blip must NEVER get HIDDEN flag"
    );

    // Also exercise global allowlist helpers cleanly.
    mp_blip_allowlist_clear();
    mp_blip_allowlist_insert(0x9999);
    assert!(mp_blip_allowlist_contains(0x9999));
    mp_blip_allowlist_remove(0x9999);
    assert!(!mp_blip_allowlist_contains(0x9999));
}

#[test]
fn v2_3_appearance_json_metaped_guard_prop_meta_and_control_edge_suppression() {
    use americasm::runtime::compute_control_edges_from_mask;
    use americasm::world_sync::{
        StandaloneWorldSync, WORLD_PROP_META_BAG_KEY, is_metaped_variation_comp_valid,
        parse_appearance_state_bag_json, parse_world_prop_meta_json,
    };
    use americasm_proto::{BagTarget, BagValue, CharacterAppearance, NetEntityId, StateBagStore};

    // 1. `character:appearance` JSON roundtrip from `CharacterAppearance::to_state_bag_json()`.
    let app = CharacterAppearance {
        first_name: "Maya".to_owned(),
        last_name: "Vega".to_owned(),
        ped_model: 0x4e15_8a88_df16_bff4,
        hair_style: 12,
        hair_color: 4,
        beard_style: 0,
        top_drawable: 25,
        top_texture: 2,
        pants_drawable: 9,
        pants_texture: 1,
        shoes_drawable: 6,
        shoes_texture: 3,
        accessories_drawable: 5,
        accessories_texture: 1,
        hat: 0,
        glasses: 0,
        undershirt: 0,
        outfit: 0xF1A3_2C07,
        settings: Vec::new(),
    };
    let parsed = parse_appearance_state_bag_json(&app.to_state_bag_json())
        .expect("appearance JSON must parse cleanly");
    assert_eq!(parsed.ped_model, app.ped_model);
    assert_eq!(parsed.outfit, 0xF1A3_2C07);
    assert_eq!(parsed.hair_style, 12);
    assert_eq!(parsed.hair_color, 4);
    assert_eq!(parsed.top_drawable, 25);
    assert_eq!(parsed.top_texture, 2);
    assert_eq!(parsed.pants_drawable, 9);
    assert_eq!(parsed.shoes_drawable, 6);
    assert_eq!(parsed.accessories_drawable, 5);
    assert!(parsed.settings.is_empty());
    let mut with_settings = app.clone();
    with_settings.settings = vec![americasm_proto::AppearanceSetting { key: 4, value: -120 }];
    let parsed = parse_appearance_state_bag_json(&with_settings.to_state_bag_json())
        .expect("appearance JSON with Creator settings must parse");
    assert_eq!(parsed.settings, with_settings.settings);
    assert_eq!(parsed.outfit, 0xF1A3_2C07);
    assert!(parse_appearance_state_bag_json("not json").is_none());

    // 2. MetaPed bounds check rejects malformed / non-MetaPed variation structs cleanly.
    let mut fake_comp = vec![0u8; 0x2e0];
    // Out-of-bounds category count (999 > 64) -> rejected!
    fake_comp[0x2c4..0x2c8].copy_from_slice(&999u32.to_le_bytes());
    assert!(!is_metaped_variation_comp_valid(fake_comp.as_ptr() as usize));
    // Valid count = 0 -> accepted!
    fake_comp[0x2c4..0x2c8].copy_from_slice(&0u32.to_le_bytes());
    assert!(is_metaped_variation_comp_valid(fake_comp.as_ptr() as usize));

    // 3. Replicated WorldProp tracking from `BagTarget::Entity(id)` `"prop:meta"`.
    let prop_json = r#"{"model":"0x0000000012345678","pos":[10.5,-20.25,5.0],"heading":1.57,"frozen":true,"bucket":2,"res":"police","meta":"cone"}"#;
    let prop = parse_world_prop_meta_json(NetEntityId(55), prop_json).expect("prop meta parses");
    assert_eq!(prop.model_hash, 0x1234_5678);
    assert!((prop.pos[0] - 10.5).abs() < 1e-3);
    assert_eq!(prop.routing_bucket, 2);
    assert_eq!(prop.owner_resource, "police");

    let mut bags = StateBagStore::new();
    let _ = bags.apply_authoritative(
        BagTarget::Entity(NetEntityId(55)),
        WORLD_PROP_META_BAG_KEY,
        BagValue::Str(prop_json.to_owned()),
        true,
    );
    let mut ws = StandaloneWorldSync::new();
    ws.sync_replicated_props(&bags);
    assert_eq!(ws.replicated_props().len(), 1);
    assert_eq!(ws.replicated_props()[&NetEntityId(55)].meta_json, "cone");
    let _ = bags.apply_authoritative(
        BagTarget::Entity(NetEntityId(55)),
        WORLD_PROP_META_BAG_KEY,
        BagValue::Null,
        true,
    );
    ws.sync_replicated_props(&bags);
    assert!(ws.replicated_props().is_empty());

    // 4. `IsControlJustPressed` edge detector + focus suppression (`chat / F8 / focused NUI`).
    let mut prev = 0u16;
    let e1 = compute_control_edges_from_mask(&mut prev, 0b0000_0001, false);
    assert!(e1.contains("E"));
    // Holding E next tick does NOT re-trigger edge.
    let e2 = compute_control_edges_from_mask(&mut prev, 0b0000_0001, false);
    assert!(e2.is_empty());
    // Release, then press E while suppressed (chat/F8/NUI active) -> MUST return empty!
    let _ = compute_control_edges_from_mask(&mut prev, 0, false);
    let e3 = compute_control_edges_from_mask(&mut prev, 0b0000_0001, true);
    assert!(
        e3.is_empty(),
        "suppressed UI/NUI focus must block IsControlJustPressed"
    );
}

#[test]
fn v2_savefree_boot_state_machine_timeouts_loading_fallback_and_dual_layer_fade() {
    use americasm::boot_spawn::{
        BootEngineOps, BootPhase, CAM_FADE_BLACK_ARGB, CAM_FADE_IN_DURATION_MS,
        DEFAULT_SAVEFREE_SPAWN_POS, STREAM_COLLISION_CHECK_RADIUS, STREAM_COLLISION_REQ_RADIUS,
        STREAM_COLLISION_TYPE_SCENE, STREAM_ENABLE_SETTLE, STREAM_WORLD_TIMEOUT,
        SaveFreeBootMachine,
    };
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct MockBootOps {
        default_spawn_written: Option<[f32; 3]>,
        session_started: bool,
        local_player: usize,
        focus_set: Vec<([f32; 3], [f32; 3])>,
        collision_reqs: Vec<([f32; 3], f32, u32, bool)>,
        load_all_calls: u32,
        collision_loaded: Option<bool>,
        created_players: Vec<([f32; 3], u64)>,
        ground_z: Option<f32>,
        teleports: Vec<(usize, [f32; 3])>,
        unfrozen_peds: Vec<usize>,
        focus_cleared: u32,
        loading_ctx: u32,
        shutdown_native_calls: u32,
        shutdown_force_calls: Vec<u32>,
        fade_layer0_ms: Vec<u32>,
        fade_layer2: Vec<(u32, u32)>,
        pause_cleared_calls: u32,
        streaming_enabled_calls: u32,
    }

    impl BootEngineOps for MockBootOps {
        fn write_default_spawn_pos(&mut self, pos: [f32; 3]) -> bool {
            self.default_spawn_written = Some(pos);
            true
        }
        fn is_session_started(&self) -> bool {
            self.session_started
        }
        fn read_local_player(&self) -> usize {
            self.local_player
        }
        fn set_focus_pos_and_vel(&mut self, pos: [f32; 3], vel: [f32; 3]) -> bool {
            self.focus_set.push((pos, vel));
            true
        }
        fn request_collision_at_coord(
            &mut self,
            pos: [f32; 3],
            radius: f32,
            req_type: u32,
            immediate: bool,
        ) -> bool {
            self.collision_reqs.push((pos, radius, req_type, immediate));
            true
        }
        fn load_all_requested_objects(&mut self) -> bool {
            self.load_all_calls += 1;
            true
        }
        fn has_collision_loaded_around(&self, _pos: [f32; 3], radius: f32) -> Option<bool> {
            assert!((radius - STREAM_COLLISION_CHECK_RADIUS).abs() < 1e-4);
            self.collision_loaded
        }
        fn create_local_player(&mut self, pos: [f32; 3], model_hash: u64) -> usize {
            self.created_players.push((pos, model_hash));
            self.local_player = 0x2000_1000;
            self.local_player
        }
        fn find_ground_z(&self, _x: f32, _y: f32) -> Option<f32> {
            self.ground_z
        }
        fn teleport_ped(&mut self, ped: usize, pos: [f32; 3]) -> bool {
            self.teleports.push((ped, pos));
            true
        }
        fn unfreeze_physics(&mut self, ped: usize) -> bool {
            self.unfrozen_peds.push(ped);
            true
        }
        fn clear_focus(&mut self) -> bool {
            self.focus_cleared += 1;
            true
        }
        fn loading_screen_context(&self) -> u32 {
            self.loading_ctx
        }
        fn loading_screen_shutdown_native(&mut self) -> bool {
            self.shutdown_native_calls += 1;
            true
        }
        fn loading_screen_shutdown_force(&mut self, mode: u32) -> bool {
            self.shutdown_force_calls.push(mode);
            self.loading_ctx = 0;
            true
        }
        fn cam_fade_in_layer0(&mut self, duration_ms: u32) -> bool {
            self.fade_layer0_ms.push(duration_ms);
            true
        }
        fn cam_fade_in_layer2(&mut self, duration_ms: u32, argb_color: u32) -> bool {
            self.fade_layer2.push((duration_ms, argb_color));
            true
        }
        fn clear_stuck_pause_flags(&mut self) -> u32 {
            self.pause_cleared_calls += 1;
            2
        }
        fn enable_world_streaming(&mut self) -> bool {
            self.streaming_enabled_calls += 1;
            true
        }
    }

    // Scenario A: Full save-free boot from empty data-mp (LOCAL_PLAYER == null, stuck loading screen -> forced Shutdown(1)).
    let t0 = Instant::now();
    let mut bm = SaveFreeBootMachine::new(DEFAULT_SAVEFREE_SPAWN_POS, 0x1234_5678, t0);
    let mut ops = MockBootOps {
        collision_loaded: Some(false),
        loading_ctx: 2,
        ..MockBootOps::default()
    };

    // WaitSession writes g_DefaultSpawnPos and waits while session_started == false & local_player == 0.
    assert_eq!(bm.step(&mut ops, t0), BootPhase::WaitSession);
    assert_eq!(ops.default_spawn_written, Some(DEFAULT_SAVEFREE_SPAWN_POS));

    // Session starts -> transitions to StreamWorld.
    ops.session_started = true;
    assert_eq!(
        bm.step(&mut ops, t0 + Duration::from_millis(50)),
        BootPhase::StreamWorld
    );

    // StreamWorld drives FocusEntityMgr::SetPosAndVel + RequestCollisionAtCoord + bounded LoadAllRequestedObjects.
    assert_eq!(
        bm.step(&mut ops, t0 + Duration::from_millis(100)),
        BootPhase::StreamWorld
    );
    assert_eq!(ops.focus_set.len(), 1);
    assert_eq!(
        ops.collision_reqs,
        vec![(
            DEFAULT_SAVEFREE_SPAWN_POS,
            STREAM_COLLISION_REQ_RADIUS,
            STREAM_COLLISION_TYPE_SCENE,
            true
        )]
    );
    assert_eq!(ops.load_all_calls, 1);
    // Streaming waits STREAM_ENABLE_SETTLE after the session start (GPU hang on AMD otherwise).
    assert_eq!(ops.streaming_enabled_calls, 0);
    let t_stream = t0 + Duration::from_millis(100) + STREAM_ENABLE_SETTLE;
    assert_eq!(
        bm.step(&mut ops, t_stream - Duration::from_millis(1)),
        BootPhase::StreamWorld
    );
    assert_eq!(ops.streaming_enabled_calls, 0);
    assert_eq!(bm.step(&mut ops, t_stream), BootPhase::StreamWorld);
    assert_eq!(ops.streaming_enabled_calls, 1);

    // Collision gets the full timeout once streaming is on ...
    assert_eq!(
        bm.step(
            &mut ops,
            t_stream + STREAM_WORLD_TIMEOUT - Duration::from_millis(1)
        ),
        BootPhase::StreamWorld
    );
    // ... then the bounded timeout advances cleanly to EnsureLocalPlayer even if collision query stays false!
    assert_eq!(
        bm.step(&mut ops, t_stream + STREAM_WORLD_TIMEOUT),
        BootPhase::EnsureLocalPlayer
    );

    // EnsureLocalPlayer creates LOCAL_PLAYER, calls UnfreezePhysics + ClearFocus.
    assert_eq!(
        bm.step(
            &mut ops,
            t_stream + Duration::from_millis(50) + STREAM_WORLD_TIMEOUT
        ),
        BootPhase::DismissLoadingScreen
    );
    assert_eq!(ops.created_players.len(), 1);
    assert_eq!(ops.unfrozen_peds, vec![0x2000_1000]);
    assert_eq!(ops.focus_cleared, 1);

    // DismissLoadingScreen: tick 0 calls native ShutdownLoadingScreen; tick 1 waits; tick 2 escalates to Shutdown(1)!
    let t_dismiss = t_stream + Duration::from_millis(100) + STREAM_WORLD_TIMEOUT;
    assert_eq!(
        bm.step(&mut ops, t_dismiss),
        BootPhase::DismissLoadingScreen
    );
    assert_eq!(ops.shutdown_native_calls, 1);
    assert!(ops.shutdown_force_calls.is_empty());

    assert_eq!(
        bm.step(&mut ops, t_dismiss + Duration::from_millis(16)),
        BootPhase::DismissLoadingScreen
    );
    assert!(ops.shutdown_force_calls.is_empty());

    assert_eq!(
        bm.step(&mut ops, t_dismiss + Duration::from_millis(32)),
        BootPhase::FadeIn
    );
    assert_eq!(ops.shutdown_force_calls, vec![1]);

    // FadeIn fades BOTH layer 0 and layer 2 (0xFF000000) and clears stuck pause flags -> Ready!
    assert_eq!(
        bm.step(&mut ops, t_dismiss + Duration::from_millis(48)),
        BootPhase::Ready
    );
    assert!(bm.is_ready());
    assert_eq!(ops.fade_layer0_ms, vec![CAM_FADE_IN_DURATION_MS]);
    assert_eq!(
        ops.fade_layer2,
        vec![(CAM_FADE_IN_DURATION_MS, CAM_FADE_BLACK_ARGB)]
    );
    assert_eq!(ops.pause_cleared_calls, 1);

    // Scenario B: Existing LOCAL_PLAYER resolves ground Z via FindGroundZForCoord + Teleport!
    let mut bm2 = SaveFreeBootMachine::new([10.0, 20.0, 50.0], 0, t0);
    let mut ops2 = MockBootOps {
        local_player: 0x2000_2000,
        collision_loaded: Some(true),
        ground_z: Some(33.5),
        loading_ctx: 0,
        ..MockBootOps::default()
    };
    assert_eq!(bm2.step(&mut ops2, t0), BootPhase::StreamWorld);
    assert_eq!(bm2.step(&mut ops2, t0), BootPhase::EnsureLocalPlayer);
    assert_eq!(bm2.step(&mut ops2, t0), BootPhase::DismissLoadingScreen);
    assert!(ops2.created_players.is_empty());
    assert_eq!(ops2.teleports, vec![(0x2000_2000, [10.0, 20.0, 34.55])]);
    assert_eq!(ops2.unfrozen_peds, vec![0x2000_2000]);
    assert_eq!(bm2.step(&mut ops2, t0), BootPhase::FadeIn);
    assert_eq!(bm2.step(&mut ops2, t0), BootPhase::Ready);

    // Scenario C: the session never reports started: no streaming in StreamWorld, and the phase
    // still ends after the timeout plus the settle.
    let mut bm3 = SaveFreeBootMachine::new([10.0, 20.0, 50.0], 0, t0);
    let mut ops3 = MockBootOps {
        local_player: 0x2000_3000,
        collision_loaded: Some(false),
        ..MockBootOps::default()
    };
    assert_eq!(bm3.step(&mut ops3, t0), BootPhase::StreamWorld);
    let t_end = t0 + STREAM_WORLD_TIMEOUT + STREAM_ENABLE_SETTLE;
    assert_eq!(
        bm3.step(&mut ops3, t_end - Duration::from_millis(1)),
        BootPhase::StreamWorld
    );
    assert_eq!(bm3.step(&mut ops3, t_end), BootPhase::EnsureLocalPlayer);
    assert_eq!(ops3.streaming_enabled_calls, 0);
}

#[test]
fn v2_just_no_script_vm_context_and_thread_offset_guards() {
    use americasm::boot_spawn::{
        SCR_PROGRAM_HASH_OFF, SCR_THREAD_PROG_HASH_OFF, SCR_THREAD_PROGRAM_OFF,
        SCR_THREAD_STATE_KILLED, SCR_THREAD_STATE_OFF, SCR_VM_CTX_OWNER_THREAD_OFF,
        SCR_VM_CTX_STATE_OFF, SCR_VM_STATE_SUPPRESSED, suppress_vm_context_if_blocked,
    };

    // Build synthetic `scrProgram`, `scrThread`, and `scrVMContext` matching verified RAGE9 layouts.
    let mut fake_prog = [0u8; 0x40];
    fake_prog[SCR_PROGRAM_HASH_OFF..SCR_PROGRAM_HASH_OFF + 4]
        .copy_from_slice(&0x5B5E_EFFE_u32.to_le_bytes()); // Story000 fallback hash

    let mut fake_thread = [0u8; 0x3A0];
    fake_thread[SCR_THREAD_PROGRAM_OFF..SCR_THREAD_PROGRAM_OFF + 8]
        .copy_from_slice(&(fake_prog.as_ptr() as usize).to_le_bytes());
    fake_thread[SCR_THREAD_PROG_HASH_OFF..SCR_THREAD_PROG_HASH_OFF + 4]
        .copy_from_slice(&0xCAFE_BABE_u32.to_le_bytes());
    fake_thread[SCR_THREAD_STATE_OFF] = 1; // running

    let mut fake_vm_ctx = [0u8; 0x40];
    fake_vm_ctx[SCR_VM_CTX_OWNER_THREAD_OFF..SCR_VM_CTX_OWNER_THREAD_OFF + 8]
        .copy_from_slice(&(fake_thread.as_ptr() as usize).to_le_bytes());
    fake_vm_ctx[SCR_VM_CTX_STATE_OFF] = 1; // runnable

    let vm_ctx_addr = fake_vm_ctx.as_ptr() as usize;

    // 1. SP dormant (`enabled == false`) MUST NOT mutate `scrVMContext` or `scrThread`!
    assert_eq!(suppress_vm_context_if_blocked(vm_ctx_addr, false), None);
    assert_eq!(fake_vm_ctx[SCR_VM_CTX_STATE_OFF], 1);
    assert_eq!(fake_thread[SCR_THREAD_STATE_OFF], 1);

    // 2. Null / unmapped addresses rejected cleanly without faulting.
    assert_eq!(suppress_vm_context_if_blocked(0, true), None);
    assert_eq!(suppress_vm_context_if_blocked(0x1000, true), None);

    // 3. MP active: reads cached `prog_hash` (`+0x2b8`), writes `m_VmState = 3` (`+0x10`),
    //    and `m_State = 5` (`+0x344`).
    assert_eq!(
        suppress_vm_context_if_blocked(vm_ctx_addr, true),
        Some(0xCAFE_BABE)
    );
    assert_eq!(fake_vm_ctx[SCR_VM_CTX_STATE_OFF], SCR_VM_STATE_SUPPRESSED);
    assert_eq!(fake_thread[SCR_THREAD_STATE_OFF], SCR_THREAD_STATE_KILLED);

    // 4. Fallback to `*(m_pProgram + 0x10)` when cached `scrThread + 0x2b8 == 0`.
    fake_thread[SCR_THREAD_PROG_HASH_OFF..SCR_THREAD_PROG_HASH_OFF + 4].copy_from_slice(&[0; 4]);
    fake_vm_ctx[SCR_VM_CTX_STATE_OFF] = 1;
    fake_thread[SCR_THREAD_STATE_OFF] = 1;
    assert_eq!(
        suppress_vm_context_if_blocked(vm_ctx_addr, true),
        Some(0x5B5E_EFFE)
    );
    assert_eq!(fake_vm_ctx[SCR_VM_CTX_STATE_OFF], 3);
    assert_eq!(fake_thread[SCR_THREAD_STATE_OFF], 5);
}

#[test]
fn v2_vehicle_interp_buffer_slerp_deadreckon_deadzone_and_netblender_vel() {
    use americasm::locomotion::{NET_BLENDER_Z_DIVERGENCE_THRESHOLD_M, blend_ped_network_velocity};
    use americasm::world_sync::{
        VEH_DEAD_RECKON_MAX_MS, VEH_INTERP_DELAY_MS, VEH_ORIENT_DEADZONE_RAD, VehicleInterpBuffer,
        apply_orient_deadzone, quat_angle_between_rad, quat_slerp_shortest,
    };
    use std::time::{Duration, Instant};

    let yaw_quat = |rad: f32| -> [f32; 4] { [0.0, 0.0, (rad * 0.5).sin(), (rad * 0.5).cos()] };

    // 1. Shortest-arc quaternion SLERP handles antipodal `-q` cleanly (midpoint of 0 and 90 deg = 45 deg).
    let q0 = yaw_quat(0.0);
    let q90 = yaw_quat(std::f32::consts::FRAC_PI_2);
    let q90_neg = [-q90[0], -q90[1], -q90[2], -q90[3]];
    let q_mid = quat_slerp_shortest(q0, q90_neg, 0.5);
    assert!(
        quat_angle_between_rad(q_mid, yaw_quat(std::f32::consts::FRAC_PI_4)) < 1e-3,
        "shortest-arc SLERP must take 45 deg path even for antipodal -q"
    );

    // 2. FiveM `netBlender.cpp` `0.08 rad` (~4.58 deg) orientation deadzone.
    let q_small = yaw_quat(0.05); // < 0.08 rad -> retained!
    let q_big = yaw_quat(0.15); // > 0.08 rad -> accepted!
    assert_eq!(
        apply_orient_deadzone(q0, q_small, VEH_ORIENT_DEADZONE_RAD),
        q0
    );
    assert!(
        quat_angle_between_rad(
            apply_orient_deadzone(q0, q_big, VEH_ORIENT_DEADZONE_RAD),
            q_big
        ) < 1e-4
    );

    // 3. `VehicleInterpBuffer`: 100 ms ring buffer linear pos + SLERP + steer + bounded <= 250 ms dead-reckoning.
    let t0 = Instant::now();
    let mut buf = VehicleInterpBuffer::new(q0);
    buf.push(t0, [0.0, 0.0, 10.0], q0, [10.0, 0.0, 0.0], [0.0; 3], 0.0);
    buf.push(
        t0 + Duration::from_millis(100),
        [10.0, 0.0, 10.0],
        yaw_quat(0.4),
        [10.0, 0.0, 0.0],
        [0.0; 3],
        0.5,
    );
    // At `now = t0 + 150 ms`, `render_at = t0 + 50 ms` -> exact midpoint `t = 0.5`!
    let mid = buf
        .sample(t0 + Duration::from_millis(50 + VEH_INTERP_DELAY_MS))
        .expect("interpolated sample");
    assert!(!mid.dead_reckoned);
    assert!((mid.pos[0] - 5.0).abs() < 1e-3);
    assert!((mid.steer_angle - 0.25).abs() < 1e-3);
    assert!(quat_angle_between_rad(mid.rot_quat, yaw_quat(0.2)) < 1e-2);

    // Dead-reckoning MUST clamp at `VEH_DEAD_RECKON_MAX_MS` (`250 ms`), never flying off to infinity!
    let dr = buf
        .sample(t0 + Duration::from_secs(10))
        .expect("dead-reckoned sample");
    assert!(dr.dead_reckoned);
    let expected_x = 10.0 + 10.0 * (VEH_DEAD_RECKON_MAX_MS as f32 / 1000.0);
    assert!((dr.pos[0] - expected_x).abs() < 1e-2);

    // 4. FiveM `NetBlenderPedNetworkVelocity`: exact XY formula + Z preservation <= 1.5 m.
    let (vel_preserve, write_z_low) = blend_ped_network_velocity(
        [0.0, 0.0, 10.0],
        [0.0, 0.0, -3.75],   // live engine gravity / stair Z velocity
        [0.36, -0.18, 10.8], // |dz| = 0.8 <= 1.5 m
        [2.0, 1.0, 0.0],
        0.18,
        14.0,
    );
    assert!(!write_z_low);
    assert!((vel_preserve[0] - 4.0).abs() < 1e-3); // 2.0 + 0.36 / 0.18
    assert!((vel_preserve[1] - 0.0).abs() < 1e-3); // 1.0 + (-0.18) / 0.18
    assert!(
        (vel_preserve[2] - (-3.75)).abs() < 1e-5,
        "live engine curVel.z MUST be preserved when |dz| <= 1.5 m"
    );

    // Vertical divergence > 1.5 m -> blends Z cleanly and flags `write_z = true`.
    let (vel_div, write_z_high) = blend_ped_network_velocity(
        [0.0, 0.0, 10.0],
        [0.0, 0.0, -3.75],
        [0.0, 0.0, 10.0 + NET_BLENDER_Z_DIVERGENCE_THRESHOLD_M + 0.5],
        [0.0, 0.0, 1.0],
        0.2,
        8.0,
    );
    assert!(write_z_high);
    assert!((vel_div[2] - 9.0).abs() < 1e-3); // 1.0 + clamp(2.0 / 0.2, -8, 8) = 9.0
}

#[test]
fn stale_ped_ptr_array_compaction_drops_dead_and_null_entries_only() {
    use americasm::stability_hooks::{
        PED_PTR_ARRAY_COUNT_OFF, PED_PTR_ARRAY_DATA_OFF, compact_ped_ptr_array,
    };

    #[repr(C, align(16))]
    struct Block([u8; 0x40]);
    #[repr(C, align(16))]
    struct Storage([Block; 4]);
    const STRIDE: usize = 0x40;

    // A fake "title image": live objects point their vtable inside it, and the vtable's slot 1
    // (the method the engine calls) points back into the image as well.
    #[repr(C, align(16))]
    struct Image([u8; 0x100]);
    let mut image = Image([0u8; 0x100]);
    let image_base = image.0.as_mut_ptr() as usize;
    let vt = image_base + 0x40;
    image.0[0x48..0x50].copy_from_slice(&(image_base + 0x10).to_le_bytes());
    // A "vtable" that points into the image's data: its slot 1 is not an image address.
    let data_vt = image_base + 0x80;
    image.0[0x88..0x90].copy_from_slice(&0xffff_ffff_ffff_ffffu64.to_le_bytes());
    let set_vt = |b: &mut Block, v: usize| b.0[0..8].copy_from_slice(&v.to_le_bytes());

    let mut storage = Storage([
        Block([0; 0x40]),
        Block([0; 0x40]),
        Block([0; 0x40]),
        Block([0; 0x40]),
    ]);
    for b in storage.0.iter_mut() {
        set_vt(b, vt);
    }
    let base = storage.0.as_mut_ptr() as usize;
    let mut flags: [u32; 4] = [0x01, 0x00, 0x01, 0x01]; // slots 0, 2, 3 allocated; 1 freed
    // The pool pointer is read untagged (low 4 bits cleared), so the fake pool is 16-aligned.
    #[repr(C, align(16))]
    struct Pool([u8; 0x40]);
    let mut fake_pool = Pool([0u8; 0x40]);
    fake_pool.0[0x00..0x08].copy_from_slice(&base.to_le_bytes());
    fake_pool.0[0x08..0x0c].copy_from_slice(&(STRIDE as u32).to_le_bytes());
    fake_pool.0[0x0c..0x10].copy_from_slice(&4u32.to_le_bytes());
    fake_pool.0[0x28..0x30].copy_from_slice(&(flags.as_mut_ptr() as usize).to_le_bytes());
    fake_pool.0[0x30..0x34].copy_from_slice(&1u32.to_le_bytes());
    let pool_ptr: usize = fake_pool.0.as_mut_ptr() as usize;
    let pool_global_addr: usize = (&pool_ptr as *const usize) as usize;

    // Objects outside the pool: one live, one destroyed (vtable zeroed), one overwritten.
    let mut live_heap = Block([0; 0x40]);
    set_vt(&mut live_heap, vt);
    let mut zeroed_heap = Block([0; 0x40]);
    let mut garbage_heap = Block([0; 0x40]);
    set_vt(&mut garbage_heap, 0x000d_0000_4e49_5350);
    let mut data_vt_heap = Block([0; 0x40]);
    set_vt(&mut data_vt_heap, data_vt);
    // Slot 3 is allocated but its object was overwritten: the vtable check still drops it.
    set_vt(&mut storage.0[3], 0);
    let live_ptr = live_heap.0.as_mut_ptr() as usize;

    let mut objs: [usize; 9] = [
        base,                                 // slot 0: live
        base + STRIDE,                        // slot 1: freed slot
        0,                                    // null
        live_ptr,                             // heap object, live vtable
        zeroed_heap.0.as_mut_ptr() as usize,  // heap object, vtable zeroed
        garbage_heap.0.as_mut_ptr() as usize, // heap object, garbage vtable
        data_vt_heap.0.as_mut_ptr() as usize, // heap object, "vtable" into image data
        base + 2 * STRIDE,                    // slot 2: live
        base + 3 * STRIDE,                    // slot 3: allocated, vtable zeroed
    ];
    let mut container = [0u8; 0x90];
    container[PED_PTR_ARRAY_DATA_OFF..PED_PTR_ARRAY_DATA_OFF + 8]
        .copy_from_slice(&(objs.as_mut_ptr() as usize).to_le_bytes());
    container[PED_PTR_ARRAY_COUNT_OFF..PED_PTR_ARRAY_COUNT_OFF + 2]
        .copy_from_slice(&9u16.to_le_bytes());
    let span = Some((image_base, image.0.len()));

    let removed = compact_ped_ptr_array(container.as_mut_ptr() as usize, pool_global_addr, span);
    assert_eq!(removed, 6);
    let count = u16::from_le_bytes([
        container[PED_PTR_ARRAY_COUNT_OFF],
        container[PED_PTR_ARRAY_COUNT_OFF + 1],
    ]);
    assert_eq!(count, 3);
    assert_eq!(&objs[..3], &[base, live_ptr, base + 2 * STRIDE]);

    // A second pass over a clean array removes nothing.
    assert_eq!(
        compact_ped_ptr_array(container.as_mut_ptr() as usize, pool_global_addr, span),
        0
    );
    // Without a pool or an image span only null/unreadable entries could go; none are left.
    assert_eq!(
        compact_ped_ptr_array(container.as_mut_ptr() as usize, 0, None),
        0
    );
    assert_eq!(compact_ped_ptr_array(0, pool_global_addr, span), 0);
}

#[test]
fn v2_stability_hooks_slot_compaction_timescale_page_cache_and_zero_freeroam_seed() {
    use americasm::discovery::{
        PAGE_CACHE_CAPACITY, PAGE_CACHE_LARGE_TTL, PAGE_CACHE_SMALL_TTL, ResolvedSaveFreeBoot,
        ResolvedStabilityHooks, bump_page_cache_epoch, is_readable_range, page_cache_hits,
    };
    use americasm::stability_hooks::{
        FWTIMER_SCALE_SLOT_COUNT, PRUNE_CALLEE_POOL_LOAD_OFF, compact_entity_slot_list,
        enforce_mp_timescale_one, extract_callee_pool_global,
    };
    use std::collections::HashMap;
    use std::time::Duration;

    // 1. Stability hook stale-slot compaction (`compact_entity_slot_list`): removes dead & OOB slots.
    let mut storage = [0u8; 64];
    let mut flags: [u32; 4] = [0x01, 0x00, 0x01, 0x00]; // slots 0 and 2 alive (`(!flags) & 1 == 0`)
    let mut fake_pool = [0u8; 0x40];
    fake_pool[0x00..0x08].copy_from_slice(&(storage.as_mut_ptr() as usize).to_le_bytes());
    fake_pool[0x0c..0x10].copy_from_slice(&4u32.to_le_bytes()); // capacity = 4
    fake_pool[0x28..0x30].copy_from_slice(&(flags.as_mut_ptr() as usize).to_le_bytes());
    fake_pool[0x30..0x34].copy_from_slice(&1u32.to_le_bytes()); // alloc_mask = 1
    let pool_ptr: usize = fake_pool.as_mut_ptr() as usize;
    let pool_global_addr: usize = (&pool_ptr as *const usize) as usize;

    let mut slot_data: [u16; 5] = [0, 1, 2, 3, 99]; // 1, 3 are dead; 99 is OOB
    let mut at_array = [0u8; 0x10];
    at_array[0x00..0x08].copy_from_slice(&(slot_data.as_mut_ptr() as usize).to_le_bytes());
    at_array[0x08..0x0a].copy_from_slice(&5u16.to_le_bytes());

    let removed = compact_entity_slot_list(at_array.as_mut_ptr() as usize, pool_global_addr);
    assert_eq!(removed, 3);
    let new_count = u16::from_le_bytes([at_array[0x08], at_array[0x09]]);
    assert_eq!(new_count, 2);
    assert_eq!(&slot_data[..2], &[0, 2]);

    // 2. Dynamic `ENT2_POOL` extraction from `48 8B 1D disp32` at `site + 0x24` (zero hardcoded RVAs).
    let mut fake_code = [0x90u8; PRUNE_CALLEE_POOL_LOAD_OFF + 16];
    let disp: i32 = 0x100;
    fake_code[PRUNE_CALLEE_POOL_LOAD_OFF] = 0x48;
    fake_code[PRUNE_CALLEE_POOL_LOAD_OFF + 1] = 0x8B;
    fake_code[PRUNE_CALLEE_POOL_LOAD_OFF + 2] = 0x1D;
    fake_code[PRUNE_CALLEE_POOL_LOAD_OFF + 3..PRUNE_CALLEE_POOL_LOAD_OFF + 7]
        .copy_from_slice(&disp.to_le_bytes());
    let site_addr = fake_code.as_ptr() as usize;
    let decoded = extract_callee_pool_global(site_addr).expect("must decode rip_rel32");
    assert_eq!(decoded, site_addr + PRUNE_CALLEE_POOL_LOAD_OFF + 7 + 0x100);

    // 3. `fwTimer` 1.0 timescale lock (active = locks all 7 + effective; inactive = SP dormant).
    let mut scales = [0.25f32; FWTIMER_SCALE_SLOT_COUNT];
    let mut eff = 0.25f32;
    assert!(!enforce_mp_timescale_one(
        scales.as_mut_ptr() as usize,
        (&mut eff as *mut f32) as usize,
        false
    ));
    assert!((eff - 0.25).abs() < 1e-6);
    assert!(enforce_mp_timescale_one(
        scales.as_mut_ptr() as usize,
        (&mut eff as *mut f32) as usize,
        true
    ));
    assert!(scales.iter().all(|&s| (s - 1.0).abs() < 1e-6));
    assert!((eff - 1.0).abs() < 1e-6);

    // 4. 512-entry `PageCache` capacity, TTLs, and hit elimination across pages.
    assert_eq!(PAGE_CACHE_CAPACITY, 512);
    assert_eq!(PAGE_CACHE_SMALL_TTL, Duration::from_secs(5));
    assert_eq!(PAGE_CACHE_LARGE_TTL, Duration::from_secs(600));
    bump_page_cache_epoch();
    let buf = vec![0u8; 64 * 1024];
    assert!(is_readable_range(buf.as_ptr() as usize, 64));
    let before = page_cache_hits();
    for i in 0..64 {
        assert!(is_readable_range(buf.as_ptr() as usize + i * 64, 64));
    }
    assert!(page_cache_hits() >= before + 64);

    // 5. Discovery structs default cleanly and resolve 43/43 + 5/5 from symbol maps.
    assert_eq!(ResolvedSaveFreeBoot::default().resolved_count(), 0);
    assert_eq!(ResolvedStabilityHooks::default().resolved_count(), 0);
    let mut stab_map = HashMap::new();
    for (idx, name) in [
        "prune_ped_slots_site",
        "prune_ent2_slots_site",
        "fwtimer_update_lock_site",
        "g_fwtimer_scales",
        "g_effective_timescale",
    ]
    .iter()
    .enumerate()
    {
        stab_map.insert((*name).to_owned(), 0x1000 + idx * 0x10);
    }
    assert_eq!(
        ResolvedStabilityHooks::from_symbol_map(&stab_map).resolved_count(),
        5
    );

    // 6. Zero embedded save blobs / zero `freeroam_seed` invariant across `americasm-client-asi`.
    let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(
        !crate_root.join("src/freeroam_seed.rs").exists(),
        "freeroam_seed.rs MUST be deleted"
    );
    assert!(
        !crate_root.join("assets/freeroam_save.bin").exists(),
        "freeroam_save.bin MUST be deleted"
    );
    for entry in std::fs::read_dir(crate_root.join("src")).expect("read src") {
        let p = entry.expect("entry").path();
        if p.extension().and_then(|e| e.to_str()) == Some("rs") {
            let text = std::fs::read_to_string(&p).expect("read rs");
            assert!(
                !text.contains("freeroam_seed") && !text.contains("freeroam_save"),
                "{} must contain ZERO references to freeroam_seed / freeroam_save",
                p.display()
            );
        }
    }
}

#[test]
fn v2_4_client_hot_reload_vfs_blocklist_server_ped_mirror_and_f8_resmon() {
    use americasm::client_resources::{
        ClientResourceManager, EVENT_RESOURCE_STOPPED, parse_resource_event_name,
    };
    use americasm::overlay_ui::{
        InWorldHudSnapshot, OverlayCanvas, ResmonEntryRender, StandaloneOverlayUi,
    };
    use americasm::world_sync::{SERVER_PED_META_BAG_KEY, StandaloneWorldSync};
    use americasm_proto::{BagTarget, BagValue, NetEntityId, PlayerId, StateBagStore};
    use americasm_resources::{FileKind, IndexedFile, ResourceBundle};
    use std::path::PathBuf;

    let tmp = std::env::temp_dir().join(format!(
        "americasm_asi_v24_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let res_a = tmp.join("res-a");
    let res_b = tmp.join("res-b");
    std::fs::create_dir_all(res_a.join("client")).unwrap();
    std::fs::create_dir_all(res_a.join("stream")).unwrap();
    std::fs::create_dir_all(res_b.join("client")).unwrap();

    // 1. Safe `stream/` VFS mounting + PSO/executable blocklist + single-resource stop isolation!
    std::fs::write(
        res_a.join("resource.toml"),
        "[resource]\napi_version = 2\nname = \"res-a\"\nversion = \"1.0.0\"\n[capabilities]\nstream = true\n[scripts]\nclient = [\"client/main.lua\"]\n[stream]\nassets = [\"stream/car.yft\"]\n",
    )
    .unwrap();
    std::fs::write(
        res_a.join("client/main.lua"),
        "AddBlipForCoord(10.0, 20.0, 5.0, 'A')\nRegisterWorldMarker({ kind = 'cylinder', x = 10.0, y = 20.0, z = 5.0 })\nRegisterWorldText(10.0, 20.0, 6.0, '[E] A')\n",
    )
    .unwrap();
    std::fs::write(res_a.join("stream/car.yft"), b"SAFE_VEHICLE_YFT_BYTES").unwrap();
    let evil_pso = res_a.join("stream/evil.pso");
    std::fs::write(&evil_pso, b"EVIL_SHADER_BYTES").unwrap();
    let evil_hash = blake3::hash(b"EVIL_SHADER_BYTES").to_hex().to_string();

    std::fs::write(
        res_b.join("resource.toml"),
        "[resource]\napi_version = 2\nname = \"res-b\"\nversion = \"1.0.0\"\n[scripts]\nclient = [\"client/main.lua\"]\n",
    )
    .unwrap();
    std::fs::write(
        res_b.join("client/main.lua"),
        "AddBlipForCoord(50.0, 60.0, 5.0, 'B')\n",
    )
    .unwrap();

    let mut bundle_a = ResourceBundle::load_from_dir(&res_a).unwrap();
    // Inject a forbidden `.pso` asset into bundle_a to prove VFS blocklist rejects it at mount time!
    bundle_a.files.insert(
        "stream/evil.pso".to_owned(),
        IndexedFile {
            rel_path: "stream/evil.pso".to_owned(),
            blake3_hex: evil_hash,
            size_bytes: 17,
            kind: FileKind::StreamAsset,
            disk_path: PathBuf::from(&evil_pso),
        },
    );
    let bundle_b = ResourceBundle::load_from_dir(&res_b).unwrap();

    let mut mgr = ClientResourceManager::new();
    mgr.load_verified_bundle(bundle_a).expect("load res-a");
    mgr.load_verified_bundle(bundle_b).expect("load res-b");

    assert_eq!(mgr.loaded_count(), 2);
    assert_eq!(mgr.active_blips().len(), 2);
    assert_eq!(mgr.active_world_markers().len(), 1);
    assert_eq!(mgr.active_world_texts().len(), 1);
    assert_eq!(
        mgr.vfs_mounted_count(),
        1,
        "only safe car.yft may mount; evil.pso must be rejected"
    );
    assert!(mgr.vfs().contains("stream/car.yft"));
    assert!(!mgr.vfs().contains("stream/evil.pso"));

    // Receiving `cta:resource_stopped` for `res-a` disposes ONLY `res-a` (blips/markers/texts/VFS) while `res-b` stays 100% live!
    let stop_payload = br#"{"resource":"res-a","revision":2}"#;
    assert_eq!(
        parse_resource_event_name(stop_payload).as_deref(),
        Some("res-a")
    );
    let _ = mgr.dispatch_server_net_event(PlayerId::SERVER, EVENT_RESOURCE_STOPPED, stop_payload);
    assert_eq!(mgr.loaded_count(), 1);
    assert_eq!(mgr.owned_handle_count("res-a"), 0);
    assert_eq!(mgr.active_blips().len(), 1, "res-b blip must stay intact");
    assert_eq!(mgr.active_blips()[0].label, "B");
    assert_eq!(mgr.active_world_markers().len(), 0);
    assert_eq!(mgr.active_world_texts().len(), 0);
    assert_eq!(
        mgr.vfs_mounted_count(),
        0,
        "res-a VFS mount must unmount cleanly"
    );

    // Client resmon snapshot reports live loaded resource `res-b`.
    let snap = mgr.resource_metrics_snapshot();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].0, "res-b");
    assert_eq!(snap[0].2, 1);

    // 2. Client `WorldSyncState` mirrors replicated `ServerPed` (`"ped:meta"`), deduplicates by NetEntityId,
    //    tracks `world:pop_mode`, and cleans up completely on disconnect (`clear_tracking`).
    let mut bags = StateBagStore::new();
    let ped_id = NetEntityId(42);
    bags.apply_authoritative(
        BagTarget::Entity(ped_id),
        SERVER_PED_META_BAG_KEY,
        BagValue::Str(
            r#"{"model":"0x000000001234abcd","pos":[10.5,20.5,5.0],"heading":1.5,"frozen":true,"invincible":true,"bucket":0,"scenario":"STAND","res":"v24-peds","meta":"clerk"}"#.to_owned(),
        ),
        true,
    );
    bags.apply_authoritative(
        BagTarget::Global,
        "world:pop_mode",
        BagValue::Str("full".to_owned()),
        true,
    );
    let mut ws = StandaloneWorldSync::default();
    ws.sync_replicated_peds(&bags);
    ws.sync_replicated_peds(&bags); // idempotent anti-cloning
    assert_eq!(ws.replicated_ped_count(), 1);
    assert_eq!(ws.onesync_pop_mode(), "full");
    let ped = ws.replicated_peds().get(&ped_id).unwrap();
    assert_eq!(ped.model_hash, 0x1234_abcd);
    assert!(ped.frozen && ped.invincible);
    assert_eq!(ped.scenario, "STAND");
    ws.clear_tracking();
    assert_eq!(ws.replicated_ped_count(), 0);

    // 3. F8 console `resmon` command opens the resource monitor window.
    let mut ui = StandaloneOverlayUi::new("https://americasm.tech");
    ui.enter_world();
    let mut canvas = OverlayCanvas::new(1280, 720);
    let hud = InWorldHudSnapshot {
        connection_status: "Connected".to_owned(),
        server_name: "V2.4 Test".to_owned(),
        resmon_entries: vec![ResmonEntryRender {
            name: "res-b".to_owned(),
            avg_us: 42,
            peak_us: 95,
            memory_kb: 128,
            stream_bytes: 0,
            handles: 3,
            warnings: 0,
        }],
        ..InWorldHudSnapshot::default()
    };
    ui.render(&mut canvas, &hud);
    assert!(!ui.resmon_hud_open);
    // `resmon` needs developer mode (server `sv_devMode` or the launch flag).
    assert_eq!(ui.execute_console_command("resmon"), None);
    assert!(!ui.resmon_hud_open);
    assert!(
        ui.console_logs
            .iter()
            .any(|l| l == "Access denied: resmon needs developer mode")
    );
    ui.dev.set_local_dev_flag(true);
    assert_eq!(ui.execute_console_command("resmon"), None);
    assert!(ui.resmon_hud_open);
    ui.render(&mut canvas, &hud);
    // The window's blue title bar, below where the console ends.
    let idx = ((375 * 1280) + 400) * 4;
    assert_eq!(
        canvas.pixels[idx..idx + 4],
        americasm::resmon_hud::COL_RESMON_TITLE
    );
    assert_eq!(ui.resmon_collector.len(), 1);
    assert_eq!(ui.execute_console_command("resmon off"), None);
    assert!(!ui.resmon_hud_open);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn v2_polish_step3_sanitize_connect_address_and_focus_input_guards() {
    use americasm::overlay_input::{
        InputTracker, VK_CONTROL, VK_T, WM_CHAR, WM_KEYDOWN, WM_KILLFOCUS, process_window_message,
    };
    use americasm::overlay_ui::{OverlayCommand, StandaloneOverlayUi, sanitize_connect_address};
    use std::time::Instant;

    // Double-paste & prefix sanitization cases.
    assert_eq!(
        sanitize_connect_address("  136.148.214.244  ").unwrap(),
        "136.148.214.244"
    );
    assert_eq!(
        sanitize_connect_address("connect 136.148.214.244").unwrap(),
        "136.148.214.244"
    );
    assert_eq!(
        sanitize_connect_address("americasm://play.americasm.tech:30120/").unwrap(),
        "play.americasm.tech:30120"
    );
    assert_eq!(
        sanitize_connect_address("https://play.americasm.tech/").unwrap(),
        "play.americasm.tech"
    );
    assert_eq!(
        sanitize_connect_address("http://127.0.0.1:30120").unwrap(),
        "127.0.0.1:30120"
    );
    assert_eq!(
        sanitize_connect_address("136.148.214.244connect 136.148.214.244").unwrap(),
        "136.148.214.244"
    );
    assert_eq!(
        sanitize_connect_address("136.148.214.244136.148.214.244").unwrap(),
        "136.148.214.244"
    );
    assert_eq!(
        sanitize_connect_address("136.148.214.244:30120136.148.214.244:30120").unwrap(),
        "136.148.214.244:30120"
    );
    assert_eq!(
        sanitize_connect_address("play.americasm.techplay.americasm.tech").unwrap(),
        "play.americasm.tech"
    );
    assert_eq!(
        sanitize_connect_address("americasm://136.148.214.244americasm://136.148.214.244").unwrap(),
        "136.148.214.244"
    );

    // Crisp errors on empty or malformed input.
    assert!(sanitize_connect_address("   ").is_err());
    assert!(sanitize_connect_address("136.148.214.999").is_err());
    assert!(sanitize_connect_address("play.americasm.tech:0").is_err());
    assert!(sanitize_connect_address("play.americasm.tech:99999").is_err());
    assert!(sanitize_connect_address("not a valid host").is_err());

    // Both F8 console and overlay Direct Connect use `sanitize_connect_address`.
    let mut ui = StandaloneOverlayUi::new("https://americasm.tech");
    ui.direct_connect = "136.148.214.244connect 136.148.214.244".to_owned();
    let cmd = ui.submit_connect().expect("sanitized connect command");
    assert_eq!(
        cmd,
        OverlayCommand::Connect {
            endpoint: "136.148.214.244:30120".to_owned(),
            server_name: "136.148.214.244:30120".to_owned(),
        }
    );

    let mut ui2 = StandaloneOverlayUi::new("https://americasm.tech");
    let cmd2 = ui2
        .execute_console_command("connect 136.148.214.244136.148.214.244")
        .expect("F8 sanitized connect command");
    assert_eq!(
        cmd2,
        OverlayCommand::Connect {
            endpoint: "136.148.214.244:30120".to_owned(),
            server_name: "136.148.214.244:30120".to_owned(),
        }
    );

    // Pressing `T` opens chat without injecting a stray `'t'`, and `WM_KILLFOCUS` clears stuck modifiers.
    let mut ui3 = StandaloneOverlayUi::new("https://americasm.tech");
    ui3.enter_world();
    let mut tracker = InputTracker::default();
    let now = Instant::now();
    let r_t = process_window_message(
        &mut ui3,
        &mut tracker,
        WM_KEYDOWN,
        VK_T as usize,
        0,
        now,
        || None,
    );
    assert!(r_t.consumed && ui3.chat_open);
    let r_char_t = process_window_message(
        &mut ui3,
        &mut tracker,
        WM_CHAR,
        't' as usize,
        0,
        now,
        || None,
    );
    assert!(r_char_t.consumed);
    assert!(
        ui3.chat_input.is_empty(),
        "opening chat with T must not type a stray 't'"
    );
    let _ = process_window_message(
        &mut ui3,
        &mut tracker,
        WM_CHAR,
        'h' as usize,
        0,
        now,
        || None,
    );
    assert_eq!(ui3.chat_input, "h");

    // Hold Ctrl then lose window focus -> Ctrl must NOT stay stuck!
    let _ = process_window_message(
        &mut ui3,
        &mut tracker,
        WM_KEYDOWN,
        VK_CONTROL as usize,
        0,
        now,
        || None,
    );
    assert!(tracker.ctrl_held);
    let _ = process_window_message(&mut ui3, &mut tracker, WM_KILLFOCUS, 0, 0, now, || None);
    assert!(!tracker.ctrl_held);
}

#[test]
fn v2_polish_steps_2_4_5_6_loading_reconnect_netgraph_browser_and_redacted_diag() {
    use americasm::diag_log::{
        DiagnosticsExportInput, export_redacted_diagnostics, redact_diagnostics_text,
    };
    use americasm::overlay_ui::{
        BrowserTab, HitAction, InWorldHudSnapshot, LoadingStage, OverlayCanvas, OverlayCommand,
        OverlayScreen, StandaloneOverlayUi,
    };
    use americasm_proto::{ServerListing, ServerProfile};
    use std::time::Instant;

    let tmp = std::env::temp_dir().join(format!("americasm_v2_polish_2456_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    // 1. Step 2: 5-stage loading progress + Syncing Resources (X/Y) + Reconnect / Back to Browser card.
    let mut ui = StandaloneOverlayUi::new("https://americasm.tech");
    let known_path = tmp.join("known_servers.json");
    ui.configure_known_servers_path(&known_path);
    ui.begin_loading("136.148.214.244:30120", "Leonida RP");
    assert_eq!(ui.screen, OverlayScreen::Loading);
    assert_eq!(ui.loading_stage, LoadingStage::Resolving);
    assert!(ui.loading_started_at.is_some());
    ui.set_loading_stage(LoadingStage::Connecting);
    ui.set_loading_stage(LoadingStage::Authenticating);
    ui.set_loading_resource_progress(3, 10);
    assert_eq!(ui.loading_stage, LoadingStage::SyncingResources);
    assert_eq!(
        ui.loading_stage.label_with_progress(3, 10),
        "4/6  Loading resources (3 of 10)"
    );
    let mut canvas = OverlayCanvas::new(1280, 720);
    ui.render(&mut canvas, &InWorldHudSnapshot::default());
    assert!(
        ui.hit_rects
            .iter()
            .any(|(_, a)| *a == HitAction::ClickCancelLoading)
    );

    // Unexpected disconnect shows Reconnect + Back to Browser card.
    ui.show_disconnect_card(
        "136.148.214.244:30120".to_owned(),
        "Leonida RP".to_owned(),
        "Server restarting".to_owned(),
    );
    assert_eq!(ui.screen, OverlayScreen::StartupBrowser);
    ui.render(&mut canvas, &InWorldHudSnapshot::default());
    let recon_rect = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| (a == HitAction::ClickReconnectLast).then_some(r))
        .expect("Reconnect button must exist on unexpected disconnect card");
    assert!(
        ui.hit_rects
            .iter()
            .any(|(_, a)| *a == HitAction::ClickDismissDisconnectCard)
    );
    let cmd = ui.on_left_click(recon_rect.x + 5, recon_rect.y + 5, Instant::now());
    assert_eq!(
        cmd,
        Some(OverlayCommand::Connect {
            endpoint: "136.148.214.244:30120".to_owned(),
            server_name: "Leonida RP".to_owned(),
        })
    );

    // 2. Step 4: Live `F8 netgraph [on|off]` telemetry strip.
    ui.enter_world();
    let hud = InWorldHudSnapshot {
        connection_status: "Connected".to_owned(),
        server_name: "Leonida RP".to_owned(),
        rtt_ms: 28,
        packet_loss_pct: 0.4,
        server_tick_hz: 25,
        active_remote_peds: 12,
        active_remote_vehicles: 5,
        active_remote_props: 3,
        fps: 118,
        ..InWorldHudSnapshot::default()
    };
    assert!(!ui.netgraph_open);
    assert_eq!(ui.execute_console_command("netgraph on"), None);
    assert!(ui.netgraph_open);
    ui.render(&mut canvas, &hud);
    // The strip above the health bar must paint opaque Flat Industrial pixels.
    let ng_idx = (((720 - 100) * 1280) + (1280 - 40)) * 4;
    assert_eq!(canvas.pixels[ng_idx + 3], 0xFF);
    assert_eq!(ui.execute_console_command("netgraph off"), None);
    assert!(!ui.netgraph_open);

    // 3. Step 5: Browser Favorites toggle, Recents tab, Ping badge, LAN tag & `known_servers.json` persistence.
    ui.return_to_browser(None);
    ui.servers = vec![ServerListing {
        server_id: "lan:192.168.1.50:30120".to_owned(),
        name: "[LAN] Studio Dev".to_owned(),
        endpoint: "192.168.1.50:30120".to_owned(),
        profile: ServerProfile::High,
        players: 4,
        max_players: 64,
        tags: vec!["lan".to_owned()],
        last_seen_unix: 0,
        ..ServerListing::default()
    }];
    ui.server_pings.insert("192.168.1.50:30120".to_owned(), 7);
    ui.render(&mut canvas, &hud);
    let fav_rect = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| (a == HitAction::ToggleFavoriteRow(0)).then_some(r))
        .expect("favorite toggle hit rect must be rendered on server row");
    let _ = ui.on_left_click(fav_rect.x + 2, fav_rect.y + 2, Instant::now());
    assert!(ui.favorites.contains("192.168.1.50:30120"));

    // Reload into a fresh UI instance from `<data-mp>\known_servers.json` -> favorites & recents survive!
    let mut ui_reloaded = StandaloneOverlayUi::new("https://americasm.tech");
    ui_reloaded.configure_known_servers_path(&known_path);
    assert!(ui_reloaded.favorites.contains("192.168.1.50:30120"));
    ui_reloaded.tab = BrowserTab::Recent;
    let recents = ui_reloaded.visible_servers();
    assert!(
        recents
            .iter()
            .any(|s| s.endpoint.eq_ignore_ascii_case("136.148.214.244:30120")),
        "Recent tab must display persisted recent connections"
    );

    // 4. Step 6: F8 `diag` + clickable Export Diagnostics footer button + redacted export.
    ui.console_open = true;
    ui.render(&mut canvas, &hud);
    let diag_btn = ui
        .hit_rects
        .iter()
        .find_map(|&(r, a)| (a == HitAction::ClickExportDiagnostics).then_some(r))
        .expect("Export Diagnostics footer button must be rendered in F8 console");
    assert_eq!(
        ui.on_left_click(diag_btn.x + 4, diag_btn.y + 4, Instant::now()),
        Some(OverlayCommand::ExportDiagnostics)
    );
    assert_eq!(
        ui.execute_console_command("diag"),
        Some(OverlayCommand::ExportDiagnostics)
    );

    let raw_sensitive = "\
endpoint=136.148.214.244:30120 loopback=127.0.0.1:30120
Authorization: Bearer super_secret_token_999
rcon_password=hunter2_rcon_pw
private_key=deadbeefcafebabe
-----BEGIN PRIVATE KEY-----
MIIBVQIBADANBgkqhkiG9w0BAQEFAASCAT8wggE7
-----END PRIVATE KEY-----";
    let redacted = redact_diagnostics_text(raw_sensitive);
    assert!(!redacted.contains("136.148.214.244"));
    assert!(redacted.contains("[REDACTED_IP]:30120"));
    assert!(redacted.contains("127.0.0.1:30120"));
    assert!(!redacted.contains("super_secret_token_999"));
    assert!(!redacted.contains("hunter2_rcon_pw"));
    assert!(!redacted.contains("deadbeefcafebabe"));
    assert!(!redacted.contains("MIIBVQIBADANBgkqhkiG9w0BAQEFAASCAT8wggE7"));

    let exported = export_redacted_diagnostics(
        &tmp,
        &DiagnosticsExportInput {
            aob_summary: "attached=true world_sync=true".to_owned(),
            nui_summary: "mode=WebView2DirectComposition".to_owned(),
            network_summary: "endpoint=136.148.214.244:30120 rtt_ms=28".to_owned(),
            resmon_lines: vec!["americasm-core-ui avg=12us".to_owned()],
            extra_log_lines: vec!["token=secret_abc_123".to_owned()],
        },
    )
    .expect("export redacted diagnostics");
    let body = std::fs::read_to_string(&exported).unwrap();
    assert!(body.contains("AmericasM Redacted Diagnostics Report"));
    assert!(body.contains("[REDACTED_IP]:30120"));
    assert!(!body.contains("136.148.214.244"));
    assert!(!body.contains("secret_abc_123"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn explicit_americasm_mp_value_wins_over_larp_mp() {
    // Explicit opt-out cannot be overridden by LARP_MP.
    assert!(!is_mp_enabled_with_env(Some("0"), Some("1"), None));
    assert!(!is_mp_enabled_with_env(Some("false"), Some("yes"), None));
    // Launcher combination keeps working.
    assert!(is_mp_enabled_with_env(Some("1"), Some("0"), None));
    // Unchanged: nothing set means dormant; LARP_MP alone still decides; a falsy LARP_MP
    // still beats a marker.
    assert!(!is_mp_enabled_with_env(None, None, None));
    assert!(is_mp_enabled_with_env(None, Some("1"), None));
    let dir = std::env::temp_dir().join(format!("americasm-asi-precedence-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(MARKER_FILENAME), "enabled\n").unwrap();
    assert!(!is_mp_enabled_with_env(None, Some("0"), Some(&dir)));
    assert!(!is_mp_enabled_with_env(Some("0"), Some("1"), Some(&dir)));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Resident pages are answered by one cheap working-set query instead of `VirtualQuery` (which
/// walks to the end of the game's multi-hundred-MB pools on every miss), with the same answers:
/// read-write, read-only and no-access pages are told apart, and a range that runs into a
/// no-access page is rejected.
#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn page_checks_answer_resident_pages_from_the_working_set() {
    use americasm::discovery::{
        bump_page_cache_epoch, is_readable_range, is_writable_range, thread_page_query_counters,
    };
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE,
        VirtualAlloc, VirtualFree, VirtualProtect,
    };
    const PAGE: usize = 4096;
    // SAFETY: fresh private allocation owned by this test; every page is touched before the
    // protections change, and it is released at the end.
    let base = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            8 * PAGE,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        )
    } as usize;
    assert_ne!(base, 0);
    for page in 0..8 {
        unsafe { ((base + page * PAGE) as *mut u8).write_volatile(1) };
    }
    let mut old = 0u32;
    assert_ne!(
        unsafe {
            VirtualProtect(
                (base + 4 * PAGE) as *const _,
                2 * PAGE,
                PAGE_READONLY,
                &mut old,
            )
        },
        0
    );
    assert_ne!(
        unsafe {
            VirtualProtect(
                (base + 6 * PAGE) as *const _,
                2 * PAGE,
                PAGE_NOACCESS,
                &mut old,
            )
        },
        0
    );

    bump_page_cache_epoch();
    let before = thread_page_query_counters();
    assert!(is_readable_range(base, 4 * PAGE));
    assert!(is_writable_range(base + 8, 4 * PAGE - 8));
    assert!(is_readable_range(base + 4 * PAGE, 2 * PAGE));
    assert!(!is_writable_range(base + 4 * PAGE, 16));
    let resident = thread_page_query_counters().since(before);
    assert!(resident.working_set >= 1, "{resident:?}");
    assert_eq!(resident.virtual_query, 0, "{resident:?}");

    assert!(!is_readable_range(base + 6 * PAGE, 16));
    assert!(!is_readable_range(base + 3 * PAGE, 4 * PAGE));
    assert!(!is_writable_range(base + 7 * PAGE, 16));

    // SAFETY: releases the allocation made above.
    assert_ne!(unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) }, 0);
}

/// Boot validates the game's whole code section (about 180 MB) in one range check. A range that
/// large must still pass when every page is resident, not run out of steps 16 pages at a time.
#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn large_resident_ranges_still_validate_in_one_check() {
    use americasm::discovery::{bump_page_cache_epoch, is_readable_range, is_writable_range};
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    const PAGE: usize = 4096;
    const LEN: usize = 96 << 20;
    // SAFETY: fresh private allocation owned by this test, released at the end.
    let base = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            LEN,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        )
    } as usize;
    assert_ne!(base, 0);
    for page in (0..LEN).step_by(PAGE) {
        // SAFETY: inside the committed read-write allocation above.
        unsafe { ((base + page) as *mut u8).write_volatile(1) };
    }
    bump_page_cache_epoch();
    assert!(is_readable_range(base, LEN));
    assert!(is_writable_range(base, LEN));
    // Small checks inside it still work after the large ones.
    assert!(is_readable_range(base + LEN / 2, 0x400));
    // A large check still passes when small checks first filled the cache with short runs.
    bump_page_cache_epoch();
    for window in 0..1536 {
        assert!(is_readable_range(base + window * 16 * PAGE, 16));
    }
    assert!(is_readable_range(base, LEN));
    // SAFETY: releases the allocation made above.
    assert_ne!(unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) }, 0);
}

#[test]
fn remote_car_already_following_a_fast_sample_is_not_teleported() {
    use americasm::world_sync::{VehPoseWrite, plan_vehicle_pose_write};
    let last = [100.0, 50.0, 66.8];
    let write = |target, live| plan_vehicle_pose_write(last, target, 0.02, Some(live));
    // 36 m/s at 30 Hz. The live car has advanced to the new sample by itself.
    let next = [101.2, 50.0, 66.8];
    assert_eq!(write(next, next), VehPoseWrite::Move);
    let far = [103.0, 50.0, 66.8];
    assert_eq!(write(far, [101.5, 50.0, 66.8]), VehPoseWrite::Move);
    // Reverse, turn and climb. The midpoint is over a metre from both ends.
    let incline = [98.0, 52.0, 67.8];
    assert_eq!(write(incline, [99.0, 51.0, 67.3]), VehPoseWrite::Move);
    for live in [
        [98.7, 50.0, 66.8],  // moved the wrong way
        [101.5, 51.1, 66.8], // shoved across the road
        [101.5, 50.0, 64.8], // fell through the road
        [104.1, 50.0, 66.8], // well beyond the sample
    ] {
        assert_eq!(write(far, live), VehPoseWrite::Resync);
    }
    let warp = [104.1, 50.0, 66.8];
    assert_eq!(write(warp, warp), VehPoseWrite::Warp);
}

#[test]
fn remote_car_body_stuck_away_from_its_pose_is_teleported_back() {
    use americasm::world_sync::{VehPoseWrite, plan_vehicle_pose_write};
    let last = [100.0, 50.0, 66.8];
    let plan = |target, engine| plan_vehicle_pose_write(last, target, 0.0, engine);
    let next = [100.4, 50.0, 66.8];
    // The engine left the body where we put it: a normal move, or nothing when nothing changed.
    assert_eq!(plan(next, Some(last)), VehPoseWrite::Move);
    // The ground pushing the car up a little is not a stuck body.
    assert_eq!(plan(next, Some([100.0, 50.0, 67.2])), VehPoseWrite::Move);
    assert_eq!(plan(last, Some(last)), VehPoseWrite::Skip);
    assert_eq!(plan(next, None), VehPoseWrite::Move);
    // The body got stuck on something only this client has: teleport it, even when parked.
    let stuck = Some([97.0, 48.0, 67.5]);
    assert_eq!(plan(next, stuck), VehPoseWrite::Resync);
    assert_eq!(plan(last, stuck), VehPoseWrite::Resync);
    // A jump of more than 4 m in one frame stays a warp, and a broken read never resyncs.
    let far = [106.0, 50.0, 66.8];
    assert_eq!(plan(far, Some(last)), VehPoseWrite::Warp);
    assert_eq!(plan(far, stuck), VehPoseWrite::Warp);
    assert_eq!(plan(next, Some([f32::NAN, 50.0, 66.8])), VehPoseWrite::Move);
    // A parked car stored in the air settles 1.1 m onto its wheels and is left there (it used to
    // be lifted back every 0.6 s); one still falling 4 m below, or pushed out of the ground 3.5 m
    // above, is brought back. A moving car keeps the 1 m rule.
    let settled = Some([100.0, 50.0, 65.7]);
    assert_eq!(plan(last, settled), VehPoseWrite::Skip);
    assert_eq!(plan(last, Some([100.3, 50.2, 65.7])), VehPoseWrite::Skip);
    assert_eq!(plan(last, Some([100.0, 50.0, 62.8])), VehPoseWrite::Resync);
    assert_eq!(plan(last, Some([100.0, 50.0, 70.3])), VehPoseWrite::Resync);
    assert_eq!(plan(next, settled), VehPoseWrite::Resync);
}

/// The loading screen's failure panel: Retry and Join anyway turn into commands for the runtime,
/// the panel goes away, and later resource counts never move the screen back from a later step.
#[test]
fn loading_screen_failure_panel_offers_retry_and_join_anyway() {
    use americasm::overlay_ui::{
        HitAction, InWorldHudSnapshot, LoadingStage, OverlayCanvas, OverlayCommand,
        StandaloneOverlayUi,
    };
    use std::time::Instant;

    let mut ui = StandaloneOverlayUi::new("https://masterlist.example/servers");
    ui.begin_loading("203.0.113.10:30120", "Harbor City RP");
    ui.set_loading_resource_progress(3, 5);
    ui.set_loading_failures(vec![
        (
            "garage".to_owned(),
            "HTTP 404 for stream/garage.ytd".to_owned(),
        ),
        ("phone".to_owned(), "did not start".to_owned()),
    ]);
    let hud = InWorldHudSnapshot::default();
    let mut canvas = OverlayCanvas::new(1280, 720);
    ui.render(&mut canvas, &hud);
    let center = |ui: &StandaloneOverlayUi, want: HitAction| {
        ui.hit_rects
            .iter()
            .find(|(_, a)| *a == want)
            .map(|(r, _)| (r.x + r.w / 2, r.y + r.h / 2))
            .expect("button drawn")
    };
    let (x, y) = center(&ui, HitAction::ClickRetryResources);
    assert_eq!(
        ui.on_left_click(x, y, Instant::now()),
        Some(OverlayCommand::RetryResources)
    );
    assert!(ui.loading_failures.is_empty());

    ui.set_loading_failures(vec![("phone".to_owned(), "did not start".to_owned())]);
    ui.render(&mut canvas, &hud);
    let (x, y) = center(&ui, HitAction::ClickJoinAnyway);
    assert_eq!(
        ui.on_left_click(x, y, Instant::now()),
        Some(OverlayCommand::JoinWithoutResources)
    );

    // Without failures there is no Retry, only Cancel.
    ui.render(&mut canvas, &hud);
    assert!(
        !ui.hit_rects
            .iter()
            .any(|(_, a)| *a == HitAction::ClickRetryResources)
    );

    ui.set_loading_stage(LoadingStage::LoadingWorld);
    ui.set_loading_resource_progress(5, 5);
    assert_eq!(ui.loading_stage, LoadingStage::LoadingWorld);
    assert_eq!(LoadingStage::LoadingWorld.label(), "5/6  Loading the world");
    // The last step names no place: AmericasM runs any server and gamemode.
    for stage in LoadingStage::ALL {
        assert!(!stage.label().contains("Leonida"), "{:?}", stage);
        assert!(!stage.short_label().contains("Leonida"), "{:?}", stage);
    }
    assert_eq!(LoadingStage::EnteringWorld.label(), "6/6  Entering the world");
}

/// The Creator's game characters: browser list (group, search, server rules), a game character
/// starting in its own clothes and outfit, the outfit read back from the game, and typing into
/// the browser's search box.
#[test]
fn creator_game_characters_browser_outfit_and_rules() {
    use americasm::overlay_ui::{OverlayCommand, StandaloneOverlayUi};
    use americasm_proto::ped_catalog::{CREATOR_BODIES, PED_MODELS, PedGroup};

    let mut ui = StandaloneOverlayUi::new("https://americasm.tech");
    ui.enter_world();
    ui.open_character_creator("Karp");
    ui.apply_default_starter_outfit();
    assert_eq!(ui.creator_model_list().len(), PED_MODELS.len());

    ui.creator_browse_group = Some(PedGroup::Story);
    let story = ui.creator_model_list();
    assert!(!story.is_empty());
    assert!(story.iter().all(|m| m.group == PedGroup::Story));
    let first = story[0];
    ui.creator_browse_query = first.name.to_ascii_uppercase();
    assert!(ui.creator_model_list().iter().any(|m| m.key == first.key));
    ui.creator_browse_query.clear();

    // A game character starts in its own clothes and outfit.
    let Some(OverlayCommand::PreviewCharacterAppearance(draft)) = ui.set_creator_model(first.key)
    else {
        panic!("picking a character previews it");
    };
    assert_eq!(draft.ped_model, first.key);
    assert_eq!(
        (draft.top_drawable, draft.top_item_hash, draft.outfit),
        (0, 0, 0)
    );
    assert!(
        ui.set_creator_model(first.key).is_none(),
        "same character: nothing to do"
    );
    // The outfit the game dressed it in is kept and submitted.
    ui.note_creator_outfit(first.key, 0xF1A3_2C07);
    ui.note_creator_outfit(0x1234, 0xDEAD_BEEF);
    assert_eq!(ui.creator_appearance.outfit, 0xF1A3_2C07);
    match ui.on_enter() {
        Some(OverlayCommand::CreateCharacter {
            ped_model,
            appearance,
            ..
        }) => {
            assert_eq!(ped_model, first.key);
            assert_eq!(appearance.outfit, 0xF1A3_2C07);
        }
        other => panic!("submit: {other:?}"),
    }

    // Back to a player body: the starter outfit, no game-character outfit.
    let _ = ui.set_creator_model(CREATOR_BODIES[3]);
    assert_eq!(ui.creator_appearance.top_drawable, 2);
    assert_eq!(ui.creator_appearance.outfit, 0);
    ui.note_creator_outfit(CREATOR_BODIES[3], 0x1111_2222);
    assert_eq!(
        ui.creator_appearance.outfit, 0,
        "player bodies wear the Creator's clothes"
    );

    // A server with player bodies only.
    ui.set_creator_character_rules(false, vec![PedGroup::Police]);
    let bodies: Vec<u64> = ui.creator_model_list().iter().map(|m| m.key).collect();
    assert_eq!(bodies, CREATOR_BODIES.to_vec());

    // Typing goes to the search box while it has focus, Escape closes the browser.
    ui.creator_browse_open = true;
    ui.creator_browse_focused = true;
    ui.on_text_char('x');
    assert_eq!(ui.creator_browse_query, "x");
    assert_eq!(ui.creator_name, "Karp");
    ui.on_backspace();
    assert!(ui.creator_browse_query.is_empty());
    let _ = ui.on_escape();
    assert!(!ui.creator_browse_open);
}

#[test]
fn pause_map_own_arrow_is_the_blip_where_the_player_stands() {
    use americasm::pause_ui::own_arrow_at;
    let me = [-5352.7_f32, 3496.3, 66.7];
    // The arrow follows the player; the map stores it at the player's x/y.
    assert!(own_arrow_at([-5352.6, 3496.2], me));
    assert!(own_arrow_at([-5350.5, 3497.5], me));
    // A shop or another player's blip a few metres away is not the player's own arrow.
    assert!(!own_arrow_at([-5345.0, 3496.3], me));
    assert!(!own_arrow_at([f32::NAN, 3496.3], me));
}

#[test]
fn pause_map_self_label_draws_the_name_beside_the_cursor_and_nothing_without_one() {
    use americasm::overlay_ui::{OverlayCanvas, render_map_self_label};
    let mut canvas = OverlayCanvas::new(1920, 1080);
    render_map_self_label(&mut canvas, "Player", 900, 500);
    let b = canvas.content_bounds().expect("the label is drawn");
    assert!(b.x0 >= 900 + 20 && b.y0 < 500 && b.y1 > 500, "{b:?}");

    // Near the right edge the card flips to the left of the cursor and stays on screen.
    let mut canvas = OverlayCanvas::new(1920, 1080);
    render_map_self_label(&mut canvas, "Player", 1910, 1075);
    let b = canvas.content_bounds().expect("the label is drawn");
    assert!(b.x1 <= 1910 && b.y1 <= 1080, "{b:?}");

    let mut canvas = OverlayCanvas::new(1920, 1080);
    render_map_self_label(&mut canvas, "  ", 900, 500);
    render_map_self_label(&mut canvas, "Player", -1, -1);
    assert!(canvas.content_bounds().is_none());
}
