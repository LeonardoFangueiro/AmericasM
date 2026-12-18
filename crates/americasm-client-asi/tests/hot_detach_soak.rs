//! Deterministic 50-cycle atomic hot-detach & server-switch soak test.
//!
//! Proves that `HookRegistry`, `HostReadOnlyFiDevice`/`VirtualStreamRouter`,
//! `ResmonCollector`/`ResmonState`, and `SigCache` survive 50 consecutive connect, active-session,
//! hot-detach, and server-switch cycles with:
//! - 0 leaked hook slots or carried-over tripped circuit breakers,
//! - 0 leaked `fiDevice` file or directory find handles,
//! - 0 stale `resmon` resource rows across server switches,
//! - 0 stale `.tmp` files and a warm-boot `SigCache` verification that reads only the cached
//!   prologues on every cycle (and takes under 15 ms on its fastest cycle), and
//! - 0 panics across the entire 50-cycle soak.

use std::cell::Cell;
use std::fs;
use std::path::PathBuf;

use americasm::engine_stream::{
    FI_INVALID_HANDLE, FiDeviceReadOnly, FiSeekOrigin, HostReadOnlyFiDevice, STREAM_CACHE_DIR,
    v3_virtual_path,
};
use americasm::overlay_ui::OverlayCanvas;
use americasm::resmon_hud::{
    ResmonCollector, ResmonSort, ResmonState, ResmonWindow, draw_resmon_window,
};
use americasm::sig_cache::{CacheValidationOutcome, PROLOGUE_VERIFY_BYTES, SigCache, SigCacheKey};
use americasm_aob::{PeImageIdentity, SignatureTier};
use americasm_hook::{HookCriticality, HookRegistry};

fn temp_soak_root(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "am_hot_detach_soak_{label}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(dir.join("data-mp")).unwrap();
    dir
}

fn synthetic_image(size: usize) -> Vec<u8> {
    let mut img = vec![0x90u8; size];
    for (i, b) in img.iter_mut().enumerate() {
        *b = ((i.wrapping_mul(73) ^ (i >> 3)) & 0xFF) as u8;
    }
    img
}

#[test]
fn fifty_cycle_atomic_hot_detach_and_server_switch_soak() {
    const CYCLES: usize = 50;
    let root = temp_soak_root("50cycles");
    let data_mp = root.join("data-mp");

    // Shared synthetic PE image + persistent `SigCache` written once on cycle 0 and warm-verified
    // on every subsequent server switch.
    let pe_image = synthetic_image(0x20_000);
    let slice_reader = |rva: usize, len: usize| {
        pe_image
            .get(rva..rva.checked_add(len)?)
            .map(<[u8]>::to_vec)
    };
    let sig_key = SigCacheKey::from_pe_and_toml(
        PeImageIdentity {
            time_date_stamp: 0x675B_0001,
            size_of_image: 0x07A0_0000,
        },
        b"[profile]\nname = \"soak-v3\"\n",
    );
    let symbols: Vec<(String, SignatureTier, usize, usize)> = (0..32usize)
        .map(|i| {
            let tier = match i % 4 {
                0 => SignatureTier::Critical,
                1 => SignatureTier::Sync,
                2 => SignatureTier::Cosmetic,
                _ => SignatureTier::Optional,
            };
            let match_rva = 0x1000 + i * 0x80;
            // Half point into `.data` (simulating `rip_rel32` globals) while `match_rva` stays in `.text`.
            let resolved_rva = if i % 2 == 0 {
                match_rva
            } else {
                0x18_000 + i * 0x40
            };
            (format!("soak_sym_{i:02}"), tier, match_rva, resolved_rva)
        })
        .collect();

    // Noise only ever adds time, so the fastest of the 50 warm starts is the one that says how
    // long verification really takes; a single slow cycle on a busy machine proves nothing.
    let mut fastest_verify_us = u64::MAX;
    let registry = HookRegistry::new();
    let mut resmon_state = ResmonState::default();
    let mut resmon_collector = ResmonCollector::new();
    let mut canvas = OverlayCanvas::new(1920, 1080);

    for cycle in 0..CYCLES {
        let server_tag = format!("srv_{:02}", cycle % 5);
        let resource_name = format!("pack_{server_tag}_{cycle}");

        // 1. Startup / warm-boot `SigCache` verification.
        if cycle == 0 {
            let cache = SigCache::build_from_image(sig_key, &symbols, slice_reader);
            assert_eq!(cache.entries.len(), symbols.len());
            cache.save_atomic(&data_mp).expect("save sig cache");
        }
        let reads = Cell::new(0usize);
        let counting_reader = |rva: usize, len: usize| {
            assert!(
                len <= PROLOGUE_VERIFY_BYTES,
                "cycle {cycle}: read of {len} bytes"
            );
            reads.set(reads.get() + 1);
            slice_reader(rva, len)
        };
        match SigCache::load_and_verify(&data_mp, &sig_key, counting_reader) {
            CacheValidationOutcome::Hit {
                verified_count,
                elapsed_us,
                ..
            } => {
                assert_eq!(verified_count, symbols.len());
                assert_eq!(
                    reads.get(),
                    symbols.len(),
                    "cycle {cycle}: a warm start reads one prologue per cached symbol"
                );
                fastest_verify_us = fastest_verify_us.min(elapsed_us);
            }
            CacheValidationOutcome::Miss(reason) => {
                panic!("cycle {cycle}: unexpected sig cache miss: {reason:?}");
            }
        }

        // 2. Hook registration, active invocation, periodic NonCritical circuit-breaker trip.
        assert!(registry.is_empty(), "cycle {cycle}: leaked hooks before attach");
        let tick_slot = registry.register("script_tick", HookCriticality::Critical);
        let pause_slot = registry.register("pause_logo", HookCriticality::NonCritical);
        assert_eq!(registry.len(), 2);

        let v = tick_slot.execute(0u32, || 42u32);
        assert_eq!(v, 42);
        if cycle % 10 == 0 {
            // Trip the NonCritical cosmetic circuit breaker (3 caught panics) cleanly.
            for _ in 0..3 {
                let fallback = pause_slot.execute(7u32, || -> u32 {
                    panic!("simulated cosmetic panic on cycle {cycle}");
                });
                assert_eq!(fallback, 7);
            }
            assert!(pause_slot.is_bypassed());
            assert_eq!(registry.tripped_count(), 1);
        } else {
            assert_eq!(pause_slot.execute(0u32, || 9u32), 9);
            assert!(!pause_slot.is_bypassed());
        }

        // 3. Drive-independent `HostReadOnlyFiDevice` + `VirtualStreamRouter` mount & reads.
        let staged_dir = data_mp.join(STREAM_CACHE_DIR).join(&resource_name);
        fs::create_dir_all(&staged_dir).unwrap();
        let payload = format!("RAGE9-ASSET-CYCLE-{cycle:03}-SERVER-{server_tag}");
        fs::write(staged_dir.join("prop_test.zdr"), payload.as_bytes()).unwrap();

        let mut fi_dev = HostReadOnlyFiDevice::new(&data_mp).expect("fiDevice init");
        let _prefix = fi_dev.router_mut().register_resource_prefix(&resource_name);
        let vpath = v3_virtual_path(&resource_name, "prop_test.zdr").expect("vpath");
        let handle = fi_dev.open(&vpath);
        assert_ne!(handle, FI_INVALID_HANDLE);
        let mut buf = vec![0u8; payload.len()];
        assert_eq!(fi_dev.read(handle, &mut buf), Some(payload.len()));
        assert_eq!(buf.as_slice(), payload.as_bytes());
        assert_eq!(fi_dev.seek64(handle, 0, FiSeekOrigin::Start), Some(0));
        let (find_h, first) = fi_dev
            .find_first(&format!("v3_stream:/{resource_name}"))
            .expect("find_first");
        assert_eq!(first.name, "prop_test.zdr");

        // Confinement must reject escape attempts on every cycle.
        assert_eq!(fi_dev.open("v3_stream:/../sig-cache.bin"), FI_INVALID_HANDLE);

        // 4. `F8 resmon 1` telemetry collection + native HUD render.
        resmon_state
            .apply_command("resmon 1")
            .expect("enable resmon");
        let sort_cmd = if cycle % 2 == 0 {
            "resmon sort cpu"
        } else {
            "resmon sort mem"
        };
        resmon_state.apply_command(sort_cmd).expect("set sort");
        resmon_collector.record_tick(&resource_name, 80 + (cycle as u32 % 450), 256 + cycle as u64);
        let snap = resmon_collector.snapshot(resmon_state.sort);
        assert_eq!(snap.rows.len(), 1);
        assert_eq!(snap.rows[0].name, resource_name);
        let rect = draw_resmon_window(
            &mut canvas,
            &resmon_state,
            &ResmonWindow::default(),
            &snap,
            16_667.0,
        );
        assert!(rect.is_some(), "cycle {cycle}: resmon HUD must render");

        // 5. Atomic Hot-Detach & Teardown before switching to the next server!
        assert!(fi_dev.close(handle));
        assert!(fi_dev.find_close(find_h));
        assert_eq!(fi_dev.open_file_count(), 0, "cycle {cycle}: leaked fiDevice file handle");
        assert_eq!(fi_dev.open_find_count(), 0, "cycle {cycle}: leaked fiDevice find handle");

        let removed_hooks = registry.clear();
        assert_eq!(removed_hooks, 2);
        assert!(registry.is_empty(), "cycle {cycle}: leaked hook slot after teardown");
        assert_eq!(registry.tripped_count(), 0, "cycle {cycle}: leaked tripped breaker");

        let reset = resmon_state
            .apply_command("resmon reset")
            .expect("resmon reset");
        assert!(reset.reset_collector);
        resmon_collector.clear();
        resmon_state.apply_command("resmon 0").expect("disable resmon");
        assert!(resmon_collector.is_empty());
        assert_eq!(resmon_collector.snapshot(ResmonSort::Cpu).rows.len(), 0);
        assert!(!resmon_state.visible);

        // Clean up staged resource dir for this cycle so temp disk stays tidy.
        let _ = fs::remove_dir_all(&staged_dir);
    }

    // Post-soak check: zero dangling `.tmp` files left in `<data-mp>`.
    for entry in fs::read_dir(&data_mp).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        assert!(
            !name.ends_with(".tmp"),
            "leaked temporary file after 50-cycle soak: {name}"
        );
    }
    assert!(registry.is_empty());
    assert!(resmon_collector.is_empty());
    assert!(
        fastest_verify_us < 15_000,
        "the fastest of {CYCLES} warm sig cache verifications took {fastest_verify_us} us"
    );

    let _ = fs::remove_dir_all(&root);
}
