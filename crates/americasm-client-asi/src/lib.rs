//! Standalone host-agnostic Rust `.asi` / `.dll` multiplayer client (`americasm.dll`).
//!
//! Drop `americasm.asi` into any compatible host runtime's `mods\` directory.
//! Stays 100% dormant in singleplayer unless `AMERICASM_MP=1`, `CTA_MP=1`, `LARP_MP=1`,
//! or an `americasm-mp.enabled` / `cta-mp.enabled` marker file is present beside the DLL.

pub mod ability_probe;
pub mod boot_engage;
pub mod boot_guard;
pub mod boot_spawn;
pub mod client_resources;
pub mod command_palette;
pub mod crash;
pub mod crash_bundle;
pub mod dev_console;
pub mod diag_log;
pub mod discord_ipc;
pub mod discovery;
pub mod dui_place;
pub mod nui_console;
pub mod emote_clip;
pub mod engine_stream;
pub mod host_abi;
pub mod host_pipelines;
pub mod hud_layout;
pub mod hud_parts;
pub mod hud_script_probe;
pub mod input_gate;
pub mod instance_env_client;
pub mod isolation;
pub mod join_gate;
pub mod keybinds;
pub(crate) mod loadscreen;
pub mod killer_cam;
pub mod local_action;
pub mod loco_archetype;
pub mod locomotion;
pub mod map_mouse;
pub mod marker_ground;
pub mod marker_los;
pub mod metaped_wardrobe;
pub mod minimap;
pub mod mouse_sens;
pub mod native_hashes;
pub mod native_invoker;
pub mod native_table;
pub mod native_guard;
mod native_params;
pub mod native_notify;
pub mod native_prompts;
pub mod net_feel;
pub mod netdump;
pub mod notification_center;
pub mod outfit_collection;
pub mod overlay_d3d12;
pub mod overlay_input;
pub mod overlay_ui;
pub mod pad_input;
pub mod pause_mouse;
pub mod pause_trim;
pub mod pause_ui;
pub mod ped_action_bits;
pub mod pending_commands;
pub mod perf_stats;
pub mod photo_mode;
pub mod player_blocks;
pub mod open_interiors;
pub mod police_quiet;
pub mod presentation_playback;
pub mod process_audio;
pub mod custom_radio;
pub mod game_radio;
pub mod game_volume;
pub mod script_audio;
pub mod process_mem;
mod projectile_sync;
pub mod remote_actions;
pub mod resmon_hud;
pub mod restart_hold;
pub mod runtime;
pub mod screen_effects;
pub mod vehicle_gearbox;
pub mod cfx_natives;
pub mod cfx_vehicle;
pub mod script_blips;
mod script_cameras;
pub mod script_controls;
pub mod script_draw;
pub mod script_keybinds;
pub mod script_log;
pub mod script_thread_host;
pub mod session_switch;
pub mod settings_mirror;
pub mod settings_mouse;
pub mod settings_tabs;
pub mod shared_npcs;
pub mod sig_cache;
pub mod sp_isolation;
pub mod spawn_budget;
pub mod splitscreen_pads;
pub mod sprint_assist;
pub mod staff_modes;
pub mod stability_hooks;
pub mod stall_watch;
pub mod story_abilities;
pub mod story_guard;
pub mod story_moves;
pub mod story_purge;
pub mod stream_consent;
pub mod streamer_mode;
pub mod system_language;
pub mod ui_panels;
pub mod vehicle_condition;
mod vehicle_fire;
pub mod player_vitals;
pub mod vehicle_lights;
pub mod vehicle_look;
pub mod ped_armor;
pub mod vehicle_radio;
pub mod voice_listen;
pub mod ui_theme;
pub mod vehicle_inputs;
pub mod vehicle_horn;
pub mod wardrobe_full;
pub mod model_sweep;
pub mod wardrobe_sweep;
pub mod weapon_drops;
pub mod prop_sync;
pub mod world_props;
pub mod world_sync;

use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

/// Idempotent guard preventing duplicate deferred auto-start scheduling across `DllMain`
/// and explicit host exports (`cta_mp_init_host_abi` / `cta_mp_attach` / `cta_mp_start_discovery`).
static AUTO_START_SCHEDULED: AtomicBool = AtomicBool::new(false);

/// Pure, unit-testable helper governing Loader-Lock-safe deferred auto-start scheduling.
///
/// Returns `false` immediately when `mp_enabled` is `false` (100% SP dormant) or when `guard`
/// has already been claimed by an earlier auto-start or explicit host export.
pub fn try_schedule_autostart_once<F>(mp_enabled: bool, guard: &AtomicBool, submit: F) -> bool
where
    F: FnOnce() -> bool,
{
    if !mp_enabled {
        return false;
    }
    if guard.swap(true, Ordering::AcqRel) {
        return false;
    }
    if !submit() {
        guard.store(false, Ordering::Release);
        return false;
    }
    true
}

/// Optional versioned C-ABI handoff export for emulator forks.
///
/// Accepts a [`host_abi::HostAbi`] descriptor supplying optional `(module_base, module_size,
/// register_tick_cb, near_alloc, data_mp_dir)`. If `module_base == 0`, automatic PEB/VAD
/// discovery remains active as seamless fallback.
///
/// # Safety
/// `abi` must point to a valid [`host_abi::HostAbi`] struct (with valid `data_mp_dir_utf8` if non-null).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cta_mp_init_host_abi(abi: *const host_abi::HostAbi) -> bool {
    americasm_hook::ffi_guard("cta_mp_init_host_abi", false, || {
        AUTO_START_SCHEDULED.store(true, Ordering::Release);
        // SAFETY: `validate_host_abi` checks null, version, struct_size, and bounded UTF-8.
        let Ok(validated) = (unsafe { host_abi::validate_host_abi(abi) }) else {
            return false;
        };
        runtime::init_host_abi(validated)
    })
}

/// Optional V2 C-ABI handoff export for host emulator forks (DX12 frame-gen mode, UI lock,
/// validated SP-isolated `data_mp_root`, near-allocator, and tick callback).
///
/// # Safety
/// `abi` must point to a valid [`host_abi::HostAbiV2`] struct with valid UTF-8 slices for any
/// non-null pointer/length pairs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cta_mp_init_host_abi_v2(abi: *const host_abi::HostAbiV2) -> bool {
    americasm_hook::ffi_guard("cta_mp_init_host_abi_v2", false, || {
        AUTO_START_SCHEDULED.store(true, Ordering::Release);
        // SAFETY: `validate_host_abi_v2` validates null, version, size, reserved flags,
        // pointer/length invariants, module range overflow, and SP write isolation.
        let Ok(validated) = (unsafe { host_abi::validate_host_abi_v2(abi) }) else {
            return false;
        };
        runtime::init_host_abi_v2(validated)
    })
}

/// Layer 1 host-emulator fast-path export: attaches directly to a known mapped title PE image
/// at `[base, base + size)`. Returns `false` if SP isolation gate is closed or AOB fails.
#[unsafe(no_mangle)]
pub extern "C" fn cta_mp_attach(base: usize, size: usize) -> bool {
    americasm_hook::ffi_guard("cta_mp_attach", false, || {
        AUTO_START_SCHEDULED.store(true, Ordering::Release);
        runtime::try_attach_host(base, size)
    })
}

/// Connects the embedded LMP2 encrypted UDP client to `addr` with `nick` and `ped_model`.
///
/// # Safety
/// `addr_utf8` must be valid for `addr_len` bytes and `nick_utf8` for `nick_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cta_mp_connect(
    addr_utf8: *const u8,
    addr_len: usize,
    nick_utf8: *const u8,
    nick_len: usize,
    ped_model: u64,
) -> bool {
    americasm_hook::ffi_guard("cta_mp_connect", false, || {
        if addr_utf8.is_null() || addr_len == 0 || addr_len > 256 || nick_len > 256 {
            return false;
        }
        // SAFETY: validated non-null and bounded by caller contract.
        let addr_bytes = unsafe { std::slice::from_raw_parts(addr_utf8, addr_len) };
        let Ok(addr) = std::str::from_utf8(addr_bytes) else {
            return false;
        };
        let nick = if nick_utf8.is_null() || nick_len == 0 {
            "Player"
        } else {
            // SAFETY: validated non-null and bounded by caller contract.
            let nick_bytes = unsafe { std::slice::from_raw_parts(nick_utf8, nick_len) };
            match std::str::from_utf8(nick_bytes) {
                Ok(s) => s,
                Err(_) => return false,
            }
        };
        runtime::connect(addr, nick, ped_model)
    })
}

/// Disconnects any active multiplayer session cleanly.
#[unsafe(no_mangle)]
pub extern "C" fn cta_mp_disconnect() -> bool {
    americasm_hook::ffi_guard("cta_mp_disconnect", false, || {
        runtime::disconnect("user disconnect")
    })
}

/// Enables or disables 48 kHz Opus voice capture/playback in `americasm.asi`.
#[unsafe(no_mangle)]
pub extern "C" fn cta_mp_set_voice_enabled(enabled: bool) -> bool {
    americasm_hook::ffi_guard("cta_mp_set_voice_enabled", false, || {
        runtime::set_voice_enabled(enabled)
    })
}

/// Sets Push-to-Talk state for 48 kHz Opus proximity voice transmission.
#[unsafe(no_mangle)]
pub extern "C" fn cta_mp_set_ptt(active: bool) -> bool {
    americasm_hook::ffi_guard("cta_mp_set_ptt", false, || {
        runtime::set_push_to_talk(active)
    })
}

/// Marks whether the host emulator fork already renders its own built-in MP UI so the standalone
/// D3D12 overlay stays cleanly idle (zero double-draw).
#[unsafe(no_mangle)]
pub extern "C" fn cta_mp_set_host_ui_active(active: bool) {
    americasm_hook::ffi_guard("cta_mp_set_host_ui_active", (), || {
        host_abi::set_host_ui_active(active);
        diag_log::log("host_ui", &format!("host_ui_active={active}"));
        if active {
            overlay_d3d12::uninstall_overlay_hooks();
        }
    })
}

/// Writes a UTF-8 JSON status snapshot into `out_buf` (up to `out_cap` bytes, NUL-terminated
/// when `out_cap > 0`). Returns the full JSON byte length (excluding NUL); pass `null, 0`
/// to query required buffer size.
///
/// # Safety
/// If `out_buf` is non-null, it must be writable for `out_cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cta_mp_status_json(out_buf: *mut u8, out_cap: usize) -> usize {
    americasm_hook::ffi_guard("cta_mp_status_json", 0, || {
        let json = match runtime::runtime_lock().lock() {
            Ok(rt) => rt.status_json(),
            Err(_) => r#"{"enabled":false,"attached":false,"error":"lock_poisoned"}"#.to_owned(),
        };
        let bytes = json.as_bytes();
        if !out_buf.is_null() && out_cap > 0 {
            let copy_len = bytes.len().min(out_cap.saturating_sub(1));
            // SAFETY: caller guarantees `out_buf` is writable for `out_cap` bytes.
            unsafe {
                ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, copy_len);
                *out_buf.add(copy_len) = 0;
            }
        }
        bytes.len()
    })
}

/// Optional export to start background PEB/VAD title discovery safely outside `DllMain`.
#[unsafe(no_mangle)]
pub extern "C" fn cta_mp_start_discovery() -> bool {
    americasm_hook::ffi_guard("cta_mp_start_discovery", false, || {
        AUTO_START_SCHEDULED.store(true, Ordering::Release);
        runtime::start_discovery_thread()
    })
}

/// Windows Threadpool callback scheduled by `DllMain(DLL_PROCESS_ATTACH)` via
/// `TrySubmitThreadpoolCallback` so unmodified third-party forks that only call `LoadLibraryW`
/// automatically bootstrap PEB/VAD title discovery + D3D12 overlay safely outside Loader Lock.
#[cfg(all(windows, target_arch = "x86_64", not(test)))]
unsafe extern "system" fn deferred_autostart_work_cb(
    _instance: windows_sys::Win32::System::Threading::PTP_CALLBACK_INSTANCE,
    _context: *mut core::ffi::c_void,
) {
    americasm_hook::ffi_guard("asi::deferred_autostart", (), || {
        // Before the game reads its storage: give multiplayer singleplayer's picture settings.
        settings_mirror::mirror_for_this_run(runtime::loaded_dll_dir().as_deref());
        // Yield briefly outside Loader Lock so cooperating hosts that immediately invoke
        // `cta_mp_init_host_abi` or `cta_mp_attach` take precedence cleanly.
        std::thread::sleep(std::time::Duration::from_millis(250));
        if runtime::is_detaching() {
            return;
        }
        let _ = runtime::start_discovery_thread();
    });
}

/// Deferred start of the singleplayer test probe (`AMERICASM_SP_PROBE`), outside the loader lock.
#[cfg(all(windows, target_arch = "x86_64", not(test)))]
unsafe extern "system" fn deferred_sp_probe_cb(
    _instance: windows_sys::Win32::System::Threading::PTP_CALLBACK_INSTANCE,
    _context: *mut core::ffi::c_void,
) {
    americasm_hook::ffi_guard("asi::deferred_sp_probe", (), || {
        let _ = ability_probe::sp_start();
    });
}

/// Claims the one AmericasM slot of this process. Returns `false` when another copy of the mod
/// already holds it, so that copy stays dormant. Uses a named mutex scoped to the process id
/// (kernel32 only, safe under the loader lock); the handle is kept until the process exits.
#[cfg(all(windows, target_arch = "x86_64", not(test)))]
fn claim_process_singleton() -> bool {
    unsafe extern "system" {
        fn CreateMutexW(
            attributes: *const core::ffi::c_void,
            initial_owner: i32,
            name: *const u16,
        ) -> *mut core::ffi::c_void;
        fn GetLastError() -> u32;
        fn GetCurrentProcessId() -> u32;
    }
    const ERROR_ALREADY_EXISTS: u32 = 183;
    // SAFETY: plain kernel32 calls; `name` is NUL-terminated and outlives the call.
    unsafe {
        let name: Vec<u16> = format!(r"Local\AmericasM-Mod-{}", GetCurrentProcessId())
            .encode_utf16()
            .chain(core::iter::once(0))
            .collect();
        let handle = CreateMutexW(ptr::null(), 0, name.as_ptr());
        // If the mutex cannot be created at all, start anyway: one copy is the normal case.
        handle.is_null() || GetLastError() != ERROR_ALREADY_EXISTS
    }
}

/// Windows DLL entry point for standalone `.asi` loading across any compatible host runtime.
///
/// Strictly Loader-Lock safe:
/// - Records `HINSTANCE` atomically.
/// - Checks the read-only SP isolation gate (`AMERICASM_MP=1`, `CTA_MP=1`, `LARP_MP=1`,
///   or `americasm-mp.enabled` / `cta-mp.enabled`).
/// - When MP is enabled, schedules a Windows Threadpool callback via `TrySubmitThreadpoolCallback`
///   (Microsoft-recommended Loader-Lock-safe deferral) so drop-in third-party forks auto-start
///   without calling custom exports; performs ZERO mutex locking and ZERO `thread::spawn` inside
///   `DllMain` and stays 100% dormant in Singleplayer.
///
/// # Safety
/// Invoked exclusively by the Windows OS loader with a valid `HINSTANCE`.
#[cfg(all(windows, target_arch = "x86_64", not(test)))]
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllMain(
    hinst: *mut core::ffi::c_void,
    reason: u32,
    reserved: *mut core::ffi::c_void,
) -> i32 {
    use windows_sys::Win32::System::LibraryLoader::DisableThreadLibraryCalls;
    use windows_sys::Win32::System::Threading::TrySubmitThreadpoolCallback;

    const DLL_PROCESS_ATTACH: u32 = 1;
    const DLL_PROCESS_DETACH: u32 = 0;

    match reason {
        DLL_PROCESS_ATTACH => {
            // SAFETY: standard `DllMain` optimization preventing thread-attach churn.
            unsafe {
                let _ = DisableThreadLibraryCalls(hinst);
            }
            runtime::record_dll_hinst(hinst);
            // Read-only SP isolation check (100% SP dormant: submits 0 callbacks when disabled).
            let dll_dir = unsafe { runtime::dll_dir_from_hmodule(hinst) };
            // A host may load two copies of the mod (`americasm.asi` and `americasm.dll`, or the
            // same file from two mods folders). Only the first copy in the process starts.
            let mp_enabled =
                isolation::is_mp_enabled(dll_dir.as_deref()) && claim_process_singleton();
            let _ = try_schedule_autostart_once(mp_enabled, &AUTO_START_SCHEDULED, || {
                // SAFETY: `TrySubmitThreadpoolCallback` is Loader-Lock safe on Windows Vista+;
                // all heavy initialization runs asynchronously outside `DllMain`.
                unsafe {
                    TrySubmitThreadpoolCallback(
                        Some(deferred_autostart_work_cb),
                        ptr::null_mut(),
                        ptr::null(),
                    ) != 0
                }
            });
            // Test only: with multiplayer off and `AMERICASM_SP_PROBE` set, start the watch-only
            // singleplayer probe. Everything else stays dormant.
            if !mp_enabled && std::env::var_os("AMERICASM_SP_PROBE").is_some_and(|p| !p.is_empty())
            {
                // SAFETY: as above, safe under the loader lock; the work runs later.
                unsafe {
                    let _ = TrySubmitThreadpoolCallback(
                        Some(deferred_sp_probe_cb),
                        ptr::null_mut(),
                        ptr::null(),
                    );
                }
            }
        }
        DLL_PROCESS_DETACH => {
            // Always signal lock-free teardown first; skip blocking waits when `reserved != null`
            // (process exit) and never acquire `runtime_lock()` under Loader Lock.
            runtime::mark_detaching();
            let _ = reserved;
        }
        _ => {}
    }
    1
}

#[cfg(test)]
mod autostart_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn deferred_autostart_is_sp_dormant_and_strictly_idempotent() {
        let guard = AtomicBool::new(false);
        let calls = AtomicUsize::new(0);

        // 1. SP dormant (`mp_enabled == false`): NEVER submits callback or claims guard.
        assert!(!try_schedule_autostart_once(false, &guard, || {
            calls.fetch_add(1, Ordering::Relaxed);
            true
        }));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(!guard.load(Ordering::Acquire));

        // 2. Failed submission rolls back guard cleanly so a later retry can succeed.
        assert!(!try_schedule_autostart_once(true, &guard, || {
            calls.fetch_add(1, Ordering::Relaxed);
            false
        }));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(!guard.load(Ordering::Acquire));

        // 3. MP enabled (`mp_enabled == true`): submits strictly ONCE; subsequent calls are no-ops.
        assert!(try_schedule_autostart_once(true, &guard, || {
            calls.fetch_add(1, Ordering::Relaxed);
            true
        }));
        assert!(!try_schedule_autostart_once(true, &guard, || {
            calls.fetch_add(1, Ordering::Relaxed);
            true
        }));
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert!(guard.load(Ordering::Acquire));
    }
}
