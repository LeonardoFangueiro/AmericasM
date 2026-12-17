//! Deterministic 256-Bot WAN-Impaired Scale Soak & V3.1/V3.2 Exit Gate Verification.
//!
//! Exercises the full AmericasM V3.1/V3.2 server stack at 256 concurrent WAN-impaired peers:
//! - 256 real UDP `ClientTransport` bots distributed across 8 urban clusters (32 bots/cluster,
//!   700 m spacing) under deterministic WAN impairment (`50..=150 ms` RTT, `±15 ms` jitter,
//!   `2%` loss, `2%` reorder, `1280 B` MTU).
//! - Dynamic 256–512p entity caps (`max_players = 300` -> `vehicles = 1200`, `peds = 600`,
//!   `props = 2400`), unified flat sorted-array `SpatialHashGrid`, `V3_SCOPED_STATE_BAGS`,
//!   persistent parked `FanoutWorkerPool`, `ReplayWindow(1024)`, and OpenMetrics `/metrics`.
//!
//! Verifies all 256p exit gates:
//! 1. `256/256` connected peers (`0` false kicks / disconnects).
//! 2. Release `p99` server tick time `<= 20.0 ms`.
//! 3. `0` Anti-Cheat snapbacks (`ForceTeleport`).
//! 4. `0` `ReplayWindow(1024)` drops across server and all 256 clients under `2%` reorder.
//! 5. OpenMetrics `/metrics` reports live `americasm_tick_duration_ms`, `americasm_players_online 256`,
//!    `americasm_scoped_entities`, `americasm_egress_bytes_total{kind="sync"}`,
//!    `americasm_replay_drops_total 0`, and `americasm_ac_events_total 0`.

use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{
    ClientTransport, ConnectionStatus, Lmp3Capabilities, NetImpairmentConfig, PlayerIdentity,
    PlayerState,
};
use americasm_server::{
    BlipMode, DynamicEntityCaps, EVENT_LMP3_HELLO, OneSyncPopulationMode, RateLimitPolicy, Server,
    ServerConfig, encode_lmp3_caps_payload,
};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_v3_soak256_{}_{}_{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = fs::create_dir_all(&dir);
    dir
}

struct BotHandle {
    client: ClientTransport,
    cluster_origin: [f32; 3],
    angle: f32,
    radius: f32,
    seq: u32,
    hello_sent: bool,
    snapbacks: u64,
}

#[test]
fn v3_256_bot_wan_impaired_soak_exit_gates() {
    const BOT_COUNT: usize = 256;
    const SOAK_TICKS: usize = 100; // 4.0 s @ 25 Hz

    let tmp = unique_temp_dir("256bot_wan");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        max_players: 300,
        tick_rate_hz: 25,
        client_timeout_ms: 25_000,
        max_egress_bytes_per_sec: 131_072,
        onesync_population_mode: OneSyncPopulationMode::Infinity,
        blip_mode: BlipMode::Scoped,
        resources_dir: tmp.join("resources"),
        pcap_dir: tmp.join("netdumps"),
        backup_dir: tmp.join("backups"),
        // Every bot joins from the one loopback address. The per-address budgets (joins: 12, then
        // 4 a second; pre-session packets: 320, then 180 a second) are for real players. Here they
        // still count but never limit: otherwise the handshakes race the batch deadlines on slow
        // runners, which is not what this soak measures.
        rate_limit: RateLimitPolicy {
            handshake_burst: 1_000_000.0,
            handshakes_per_sec: 1_000_000.0,
            packet_burst: 1_000_000.0,
            packets_per_sec: 1_000_000.0,
            ..RateLimitPolicy::default()
        },
        ..ServerConfig::default()
    };
    let mut server = Server::bind(cfg).expect("bind 256-bot soak server");
    assert_eq!(
        server.entity_caps(),
        DynamicEntityCaps {
            max_vehicles: 1200,
            max_peds: 600,
            max_props: 2400,
        },
        "dynamic entity caps must scale to max_players=300"
    );

    let addr_str = server.local_addr().to_string();

    // 8 urban clusters separated by 700 m (32 bots/cluster -> ~31 in-scope peers each, ~224 culled).
    let clusters: [[f32; 3]; 8] = [
        [0.0, 0.0, 20.0],
        [700.0, 0.0, 20.0],
        [1400.0, 0.0, 20.0],
        [2100.0, 0.0, 20.0],
        [0.0, 700.0, 20.0],
        [700.0, 700.0, 20.0],
        [1400.0, 700.0, 20.0],
        [2100.0, 700.0, 20.0],
    ];

    let mut bots: Vec<BotHandle> = Vec::with_capacity(BOT_COUNT);
    for i in 0..BOT_COUNT {
        let mut client = ClientTransport::new();
        client.set_identity(PlayerIdentity::generate().expect("generate bot id"));
        client.set_timeouts(Duration::from_secs(20), Duration::from_secs(25));
        client.set_impairment(Some(NetImpairmentConfig {
            loss_pct: 2.0,
            rtt_ms: 50 + ((i as u32) % 11) * 10,
            jitter_ms: 15,
            reorder_pct: 2.0,
            duplicate_pct: 0.0,
            mtu_bytes: 1280,
            seed: 0x5633_3235_3600_0001u64.wrapping_add(i as u64),
        }));
        let cluster = clusters[i % clusters.len()];
        let local_idx = i / clusters.len();
        let angle = (local_idx as f32) * (std::f32::consts::TAU / 32.0);
        let radius = 12.0 + ((local_idx % 8) as f32) * 5.0;
        bots.push(BotHandle {
            client,
            cluster_origin: cluster,
            angle,
            radius,
            seq: 0,
            hello_sent: false,
            snapbacks: 0,
        });
    }

    // 1. Connect all 256 WAN-impaired bots in staggered batches of 16 to avoid loopback OS buffer drops.
    let hello_payload = encode_lmp3_caps_payload(Lmp3Capabilities::ALL_KNOWN);
    for batch_start in (0..BOT_COUNT).step_by(16) {
        let batch_end = (batch_start + 16).min(BOT_COUNT);
        for (idx, bot) in bots[batch_start..batch_end].iter_mut().enumerate() {
            let bot_num = batch_start + idx;
            bot.client
                .connect(&addr_str, format!("Bot256_{bot_num:03}"), 0x1001)
                .expect("start bot connect");
        }
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            let now = Instant::now();
            server.step(now);
            let mut batch_ready = true;
            for bot in bots[..batch_end].iter_mut() {
                let _ = bot.client.poll();
                bot.snapbacks += bot.client.drain_force_teleports().len() as u64;
                if bot.client.status() == ConnectionStatus::Connected {
                    if !bot.hello_sent {
                        let _ = bot.client.send_net_event(EVENT_LMP3_HELLO, &hello_payload);
                        let pos = [
                            bot.cluster_origin[0] + bot.radius * bot.angle.cos(),
                            bot.cluster_origin[1] + bot.radius * bot.angle.sin(),
                            bot.cluster_origin[2],
                        ];
                        bot.seq = 1;
                        let _ = bot.client.send_local_state(&PlayerState {
                            pos,
                            seq: bot.seq,
                            ..PlayerState::default()
                        });
                        bot.hello_sent = true;
                    }
                } else {
                    batch_ready = false;
                }
            }
            if batch_ready {
                break;
            }
            thread::sleep(Duration::from_millis(8));
        }
    }

    assert_eq!(
        server.client_count(),
        BOT_COUNT,
        "all {BOT_COUNT} WAN-impaired bots must connect cleanly"
    );

    // 2. Steady-state 256-peer soak: 100 server ticks @ 25 Hz (4.0 s) with smooth 4.5 m/s motion.
    let mut tick_durations_us: Vec<u64> = Vec::with_capacity(SOAK_TICKS);
    let mut sim_t = Instant::now();
    let dt_s = 0.04f32;
    for _tick in 0..SOAK_TICKS {
        for bot in &mut bots {
            bot.angle += (4.5 * dt_s) / bot.radius.max(10.0);
            let vx = -4.5 * bot.angle.sin();
            let vy = 4.5 * bot.angle.cos();
            let pos = [
                bot.cluster_origin[0] + bot.radius * bot.angle.cos(),
                bot.cluster_origin[1] + bot.radius * bot.angle.sin(),
                bot.cluster_origin[2],
            ];
            bot.seq = bot.seq.wrapping_add(1);
            let _ = bot.client.send_local_state(&PlayerState {
                pos,
                vel: [vx, vy, 0.0],
                heading: bot.angle,
                seq: bot.seq,
                ..PlayerState::default()
            });
        }

        let step_start = Instant::now();
        server.step(step_start);
        tick_durations_us.push(step_start.elapsed().as_micros() as u64);

        for bot in &mut bots {
            let _ = bot.client.poll();
            bot.snapbacks += bot.client.drain_force_teleports().len() as u64;
        }

        sim_t += Duration::from_millis(40);
        if let Some(rem) = sim_t.checked_duration_since(Instant::now()) {
            thread::sleep(rem);
        }
    }

    tick_durations_us.sort_unstable();
    let p50_ms = tick_durations_us[tick_durations_us.len() / 2] as f64 / 1000.0;
    let p95_ms = tick_durations_us[(tick_durations_us.len() * 95) / 100] as f64 / 1000.0;
    let p99_ms = tick_durations_us[(tick_durations_us.len() * 99) / 100] as f64 / 1000.0;
    let max_ms = *tick_durations_us.last().unwrap_or(&0) as f64 / 1000.0;

    let total_snapbacks: u64 = bots.iter().map(|b| b.snapbacks).sum();
    let connected_bots = bots
        .iter()
        .filter(|b| b.client.status() == ConnectionStatus::Connected)
        .count();
    let client_replay_drops: u64 = bots
        .iter()
        .map(|b| b.client.replay_window_drops())
        .sum();
    let server_replay_drops = server.replay_window_drops();
    let (sync_egress_bytes, _voice_egress_bytes) = server.egress_bytes_totals();

    let metrics_text = server.prometheus_metrics_text();
    assert!(metrics_text.contains("americasm_tick_duration_ms_count "));
    assert!(metrics_text.contains("americasm_players_online 256"));
    assert!(metrics_text.contains("americasm_scoped_entities "));
    assert!(metrics_text.contains("americasm_egress_bytes_total{kind=\"sync\"} "));
    assert!(metrics_text.contains("americasm_replay_drops_total 0"));
    assert!(metrics_text.contains("americasm_ac_events_total 0"));

    eprintln!(
        "[v3_wan_soak_256] peers={connected_bots}/{BOT_COUNT} tick_p50={p50_ms:.2}ms tick_p95={p95_ms:.2}ms tick_p99={p99_ms:.2}ms tick_max={max_ms:.2}ms sync_egress={}KiB snapbacks={total_snapbacks} replay_drops_srv={server_replay_drops} replay_drops_cli={client_replay_drops}",
        sync_egress_bytes / 1024
    );

    assert_eq!(connected_bots, BOT_COUNT, "0 false kicks across 256 WAN bots");
    assert_eq!(total_snapbacks, 0, "0 anti-cheat snapbacks at 256p");
    assert_eq!(server_replay_drops, 0, "0 server ReplayWindow(1024) drops at 256p");
    assert_eq!(client_replay_drops, 0, "0 client ReplayWindow(1024) drops at 256p");
    assert!(sync_egress_bytes > 0, "sync egress bytes must be tracked");
    #[cfg(not(debug_assertions))]
    assert!(
        p99_ms <= 20.0,
        "V3.1/V3.2 exit gate: release 256p p99 server tick must be <= 20.0 ms (got {p99_ms:.2} ms)"
    );
    // Debug builds only catch gross regressions here. With all 256 bots connected, debug p99 on
    // GitHub-hosted runners measured 172-188 ms (Linux, Windows) and 278 ms (macOS arm64).
    #[cfg(debug_assertions)]
    assert!(
        p99_ms <= 400.0,
        "debug 256p p99 tick sanity bound exceeded (got {p99_ms:.2} ms)"
    );

    let _ = fs::remove_dir_all(&tmp);
}
