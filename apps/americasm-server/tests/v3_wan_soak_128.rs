//! Deterministic 128-Bot WAN-Impaired Soak & V3.0 Exit Gate Verification.
//!
//! Exercises the full AmericasM V3.0 server + LMP3.1 transport stack simultaneously:
//! - 128 real UDP `ClientTransport` bots distributed across 4 urban clusters (700 m spacing)
//!   under deterministic WAN impairment (`50..=150 ms` RTT, `±15 ms` jitter, `2%` loss,
//!   `2%` reorder, `1280 B` MTU).
//! - `500+` replicated state bags across `Global` and `Player` targets.
//! - Unified flat sorted-array `SpatialHashGrid` (`320/360 m` hysteresis + `10 s` dwell),
//!   `V3_SCOPED_STATE_BAGS`, persistent parked `FanoutWorkerPool` (active at `>= 64` peers),
//!   and `ReplayWindow(1024)`.
//!
//! Verifies all V3.0 exit gates:
//! 1. `p99` server tick time `<= 12.0 ms` in release builds (bounded in debug builds too).
//! 2. Late-joining 129th V3 peer join burst `< 120 KiB` with `500+` active state bags.
//! 3. `0` Anti-Cheat snapbacks (`ForceTeleport`) and `0` false kicks across all 128+ bots.
//! 4. `0` `ReplayWindow` drops across server and all clients under `2%` reorder + `50–150 ms` RTT.

use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use americasm_proto::{
    BagTarget, BagValue, ClientTransport, ConnectionStatus, Lmp3Capabilities, NetImpairmentConfig,
    PlayerIdentity, PlayerState,
};
use americasm_server::{
    BlipMode, EVENT_LMP3_HELLO, OneSyncPopulationMode, RateLimitPolicy, Server, ServerConfig,
    encode_lmp3_caps_payload,
};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "americasm_v3_soak_{}_{}_{}",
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
    bags_sent: bool,
    snapbacks: u64,
}

#[test]
fn v3_128_bot_wan_impaired_soak_exit_gates() {
    const BOT_COUNT: usize = 128;
    const SOAK_TICKS: usize = 100; // 4.0 s @ 25 Hz
    const MAX_V3_JOIN_BURST_BYTES: u64 = 120 * 1024; // < 120 KiB exit gate

    let tmp = unique_temp_dir("128bot_wan");
    let cfg = ServerConfig {
        bind: "127.0.0.1:0".to_owned(),
        max_players: 160,
        tick_rate_hz: 25,
        client_timeout_ms: 20_000,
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
    let mut server = Server::bind(cfg).expect("bind soak server");
    let addr = server.local_addr();
    let addr_str = addr.to_string();

    // Seed global state bags (16 keys) before clients connect.
    for g in 0..16u32 {
        server.set_global_state_bag(
            format!("world:meta:{g}"),
            BagValue::Str(format!("v3_soak_global_payload_{g:02}_steady_metadata")),
        );
    }

    // 4 urban clusters separated by 700 m so each bot scopes ~31 nearby peers and culls ~96 far peers.
    let clusters: [[f32; 3]; 4] = [
        [0.0, 0.0, 20.0],
        [700.0, 0.0, 20.0],
        [0.0, 700.0, 20.0],
        [700.0, 700.0, 20.0],
    ];

    let mut bots: Vec<BotHandle> = Vec::with_capacity(BOT_COUNT);
    for i in 0..BOT_COUNT {
        let mut client = ClientTransport::new();
        client.set_identity(PlayerIdentity::generate().expect("generate bot id"));
        client.set_timeouts(Duration::from_secs(15), Duration::from_secs(20));
        // Deterministic WAN impairment: 50..=150 ms RTT, ±15 ms jitter, 2% loss, 2% reorder.
        client.set_impairment(Some(NetImpairmentConfig {
            loss_pct: 2.0,
            rtt_ms: 50 + ((i as u32) % 11) * 10,
            jitter_ms: 15,
            reorder_pct: 2.0,
            duplicate_pct: 0.0,
            mtu_bytes: 1280,
            seed: 0x5633_534F_414B_0001u64.wrapping_add(i as u64),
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
            bags_sent: false,
            snapbacks: 0,
        });
    }

    // 1. Connect all 128 WAN-impaired bots in staggered batches (16 at a time) so UDP sockets
    //    complete LMP2 handshakes cleanly without OS loopback receive-buffer drops.
    let hello_payload = encode_lmp3_caps_payload(Lmp3Capabilities::ALL_KNOWN);
    for batch_start in (0..BOT_COUNT).step_by(16) {
        let batch_end = (batch_start + 16).min(BOT_COUNT);
        for (idx, bot) in bots[batch_start..batch_end].iter_mut().enumerate() {
            let bot_num = batch_start + idx;
            bot.client
                .connect(&addr_str, format!("Bot{bot_num:03}"), 0x1001)
                .expect("start bot connect");
        }
        let deadline = Instant::now() + Duration::from_secs(10);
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
                        bot.hello_sent = true;
                    }
                    if !bot.bags_sent
                        && let Some(pid) = bot.client.local_player_id()
                    {
                        // 4 replicated player bags per bot -> 512 + 16 = 528 replicated state bags!
                        for k in 0..4u32 {
                            let _ = bot.client.set_state_bag(
                                BagTarget::Player(pid),
                                format!("player:custom:slot{k}"),
                                BagValue::Str(format!(
                                    "bot_{}_slot_{}_rep_payload_0123456789abcdef",
                                    pid.raw(),
                                    k
                                )),
                                true,
                            );
                        }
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
                        bot.bags_sent = true;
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
        "all {BOT_COUNT} WAN-impaired bots must complete LMP2 handshake"
    );

    // Wait briefly so all 128 bots' LMP3 hello + 528 state bags land and settle on the server.
    let settle_until = Instant::now() + Duration::from_millis(1200);
    while Instant::now() < settle_until {
        let now = Instant::now();
        server.step(now);
        for bot in &mut bots {
            let _ = bot.client.poll();
            bot.snapbacks += bot.client.drain_force_teleports().len() as u64;
        }
        thread::sleep(Duration::from_millis(15));
    }

    let total_state_bags = server.state_bags().all_entries_snapshot().len();
    assert!(
        total_state_bags >= 500,
        "expected >= 500 replicated state bags in world before late-join burst check, got {total_state_bags}"
    );

    // 2. Late-joining 129th V3 client burst measurement under WAN impairment (100 ms RTT, 2% loss/reorder).
    let mut late_v3 = ClientTransport::new();
    late_v3.set_identity(PlayerIdentity::generate().expect("generate late v3 id"));
    late_v3.set_timeouts(Duration::from_secs(15), Duration::from_secs(20));
    late_v3.set_impairment(Some(NetImpairmentConfig {
        loss_pct: 2.0,
        rtt_ms: 100,
        jitter_ms: 15,
        reorder_pct: 2.0,
        duplicate_pct: 0.0,
        mtu_bytes: 1280,
        seed: 0x5633_4C41_5445_0129,
    }));
    late_v3
        .connect(&addr_str, "LateJoinV3", 0x1001)
        .expect("connect late joiner");

    let mut late_hello_sent = false;
    let mut late_connected_at: Option<Instant> = None;
    let mut late_snapbacks = 0u64;
    let late_deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < late_deadline {
        let now = Instant::now();
        server.step(now);
        for bot in &mut bots {
            let _ = bot.client.poll();
            bot.snapbacks += bot.client.drain_force_teleports().len() as u64;
        }
        let _ = late_v3.poll();
        late_snapbacks += late_v3.drain_force_teleports().len() as u64;
        if late_v3.status() == ConnectionStatus::Connected {
            if !late_hello_sent {
                let _ = late_v3.send_net_event(EVENT_LMP3_HELLO, &hello_payload);
                let _ = late_v3.send_local_state(&PlayerState {
                    pos: [14.0, 4.0, 20.0],
                    seq: 1,
                    ..PlayerState::default()
                });
                late_hello_sent = true;
                late_connected_at = Some(now);
            } else if late_connected_at.is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_millis(900)) {
                break;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(
        late_v3.status(),
        ConnectionStatus::Connected,
        "129th V3 client must connect cleanly under WAN impairment"
    );
    let join_burst_bytes = late_v3.rx_wire_bytes();
    let late_bags_received = late_v3.state_bags().all_entries_snapshot().len();

    // 3. Steady-state 129-peer soak: 100 server ticks @ 25 Hz (4.0 s) with smooth 4.5 m/s motion.
    //    Measures exact `server.step()` wall-clock duration on every broadcast tick!
    let mut tick_durations_us: Vec<u64> = Vec::with_capacity(SOAK_TICKS);
    let mut sim_t = Instant::now();
    let dt_s = 0.04f32; // 40 ms = 25 Hz
    for tick in 0..SOAK_TICKS {
        // Every bot moves smoothly along a circular walk (~4.5 m/s < 16 m/s on-foot cap).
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
        let _ = late_v3.send_local_state(&PlayerState {
            pos: [14.0 + (tick as f32) * 0.12, 4.0, 20.0],
            vel: [3.0, 0.0, 0.0],
            seq: (tick as u32) + 2,
            ..PlayerState::default()
        });

        let step_start = Instant::now();
        server.step(step_start);
        tick_durations_us.push(step_start.elapsed().as_micros() as u64);

        for bot in &mut bots {
            let _ = bot.client.poll();
            bot.snapbacks += bot.client.drain_force_teleports().len() as u64;
        }
        let _ = late_v3.poll();
        late_snapbacks += late_v3.drain_force_teleports().len() as u64;

        // Pace close to 25 Hz (40 ms/tick) so WAN impairment queues & timers advance authentically.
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

    let total_snapbacks: u64 = bots.iter().map(|b| b.snapbacks).sum::<u64>() + late_snapbacks;
    let connected_bots = bots
        .iter()
        .filter(|b| b.client.status() == ConnectionStatus::Connected)
        .count()
        + usize::from(late_v3.status() == ConnectionStatus::Connected);
    let client_replay_drops: u64 = bots
        .iter()
        .map(|b| b.client.replay_window_drops())
        .sum::<u64>()
        + late_v3.replay_window_drops();
    let server_replay_drops = server.replay_window_drops();

    eprintln!(
        "[v3_wan_soak_128] peers={connected_bots}/{} bags_total={total_state_bags} late_v3_bags={late_bags_received} join_burst={}B ({:.1} KiB) tick_p50={p50_ms:.2}ms tick_p95={p95_ms:.2}ms tick_p99={p99_ms:.2}ms tick_max={max_ms:.2}ms snapbacks={total_snapbacks} replay_drops_srv={server_replay_drops} replay_drops_cli={client_replay_drops}",
        BOT_COUNT + 1,
        join_burst_bytes,
        join_burst_bytes as f64 / 1024.0
    );

    // V3.0 EXIT GATES:
    assert_eq!(
        connected_bots,
        BOT_COUNT + 1,
        "0 false kicks/disconnects across all {} WAN-impaired bots",
        BOT_COUNT + 1
    );
    assert!(
        join_burst_bytes < MAX_V3_JOIN_BURST_BYTES,
        "V3 join burst must stay < 120 KiB with {total_state_bags} bags (got {} B / {:.1} KiB)",
        join_burst_bytes,
        join_burst_bytes as f64 / 1024.0
    );
    assert!(
        late_bags_received < total_state_bags / 2,
        "V3_SCOPED_STATE_BAGS must cull out-of-scope remote bags on join (got {late_bags_received}/{total_state_bags})"
    );
    assert_eq!(
        total_snapbacks, 0,
        "expected 0 anti-cheat snapbacks during 128-bot WAN-impaired movement soak"
    );
    assert_eq!(
        server_replay_drops, 0,
        "expected 0 server ReplayWindow(1024) drops under 2% reorder + 50-150 ms RTT"
    );
    assert_eq!(
        client_replay_drops, 0,
        "expected 0 client ReplayWindow(1024) drops under 2% reorder + 50-150 ms RTT"
    );
    #[cfg(not(debug_assertions))]
    assert!(
        p99_ms <= 12.0,
        "V3.0 exit gate: release p99 server tick must be <= 12.0 ms (got {p99_ms:.2} ms)"
    );
    #[cfg(debug_assertions)]
    assert!(
        p99_ms <= 80.0,
        "debug p99 server tick sanity bound exceeded (got {p99_ms:.2} ms)"
    );

    let _ = fs::remove_dir_all(&tmp);
}
