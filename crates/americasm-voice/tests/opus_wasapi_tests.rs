use std::collections::HashMap;
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use americasm_proto::{MAX_VOICE_PAYLOAD_BYTES, PlayerId, VoiceFrame, VoiceRange};
use americasm_voice::{
    AudioBackendMode, CODEC_IMA_ADPCM, CODEC_OPUS, ImaAdpcmCodec, ListenerPose, LiveAudioConfig,
    LiveAudioEngine, OPUS_FRAME_SAMPLES, OPUS_SAMPLE_RATE_HZ, OpusVoiceCodec, SpscPcmRing,
    VOICE_FRAME_SAMPLES, VOICE_SAMPLE_RATE_HZ, VoiceCodec, VoiceError, VoiceTxMode,
    create_codec_for_id,
};

fn synth_sine_48k(frame_idx: usize, freq_hz: f32, amp: f32) -> Vec<i16> {
    let base = frame_idx * OPUS_FRAME_SAMPLES;
    (0..OPUS_FRAME_SAMPLES)
        .map(|i| {
            let t = ((base + i) as f32) / f32::from(OPUS_SAMPLE_RATE_HZ);
            ((t * freq_hz * std::f32::consts::TAU).sin() * amp) as i16
        })
        .collect()
}

/// Computes maximum normalized cross-correlation over small lag offsets (accounting for Opus
/// algorithmic lookahead of ~312 samples at 48 kHz).
fn max_normalized_correlation(orig: &[i16], decoded: &[i16], max_lag: usize) -> f64 {
    let mut best = -1.0f64;
    let n = orig.len().min(decoded.len());
    for lag in 0..=max_lag.min(n / 2) {
        let len = n - lag;
        let mut dot = 0.0f64;
        let mut norm_a = 0.0f64;
        let mut norm_b = 0.0f64;
        for i in 0..len {
            let a = f64::from(orig[i]);
            let b = f64::from(decoded[i + lag]);
            dot += a * b;
            norm_a += a * a;
            norm_b += b * b;
        }
        if norm_a > 0.0 && norm_b > 0.0 {
            let corr = dot / (norm_a.sqrt() * norm_b.sqrt());
            if corr > best {
                best = corr;
            }
        }
    }
    best
}

#[test]
fn opus_48khz_roundtrip_frame_integrity_and_waveform_correlation() {
    let mut codec = OpusVoiceCodec::new_voip();
    assert_eq!(codec.codec_id(), CODEC_OPUS);
    assert_eq!(codec.sample_rate(), OPUS_SAMPLE_RATE_HZ);
    assert_eq!(codec.frame_samples(), OPUS_FRAME_SAMPLES);

    // Reject wrong frame lengths and invalid packets cleanly.
    assert_eq!(
        codec.encode(&[0i16; 320]),
        Err(VoiceError::InvalidFrameLength {
            expected: OPUS_FRAME_SAMPLES,
            got: 320,
        })
    );
    assert!(matches!(
        codec.decode(&[]),
        Err(VoiceError::InvalidPacket(_))
    ));
    assert!(create_codec_for_id(CODEC_OPUS).is_ok());
    assert!(matches!(
        create_codec_for_id(99),
        Err(VoiceError::UnsupportedCodec(99))
    ));

    // Encode & decode 10 consecutive 20 ms frames of a 440 Hz tone at 48 kHz mono.
    let mut all_in = Vec::with_capacity(10 * OPUS_FRAME_SAMPLES);
    let mut all_out = Vec::with_capacity(10 * OPUS_FRAME_SAMPLES);
    let mut pkt_buf = Vec::new();
    let mut dec_buf = Vec::new();

    for f in 0..10 {
        let pcm = synth_sine_48k(f, 440.0, 16_000.0);
        codec.encode_into(&pcm, &mut pkt_buf).expect("opus encode");
        assert!(!pkt_buf.is_empty());
        assert!(
            pkt_buf.len() <= MAX_VOICE_PAYLOAD_BYTES,
            "opus packet {} exceeds wire cap",
            pkt_buf.len()
        );
        assert!(
            pkt_buf.len() < 320,
            "expected strong Opus compression (<320 B vs 1920 B PCM), got {} B",
            pkt_buf.len()
        );

        codec
            .decode_into(&pkt_buf, &mut dec_buf)
            .expect("opus decode");
        assert_eq!(dec_buf.len(), OPUS_FRAME_SAMPLES);
        all_in.extend_from_slice(&pcm);
        all_out.extend_from_slice(&dec_buf);
    }

    // Skip the initial 2-frame warm-up window and check waveform correlation with lag compensation.
    let start = 2 * OPUS_FRAME_SAMPLES;
    let corr = max_normalized_correlation(&all_in[start..], &all_out[start..], 512);
    assert!(
        corr > 0.90,
        "Opus 48 kHz round-trip waveform correlation too low: {corr:.4}"
    );
}

#[test]
fn opus_plc_and_inband_fec_recover_dropped_packets() {
    let mut enc = OpusVoiceCodec::with_config(32_000, true, 20, 6);
    let mut dec = OpusVoiceCodec::new_voip();

    let mut packets = Vec::new();
    for f in 0..8 {
        let pcm = synth_sine_48k(f, 440.0, 14_000.0);
        packets.push(enc.encode(&pcm).expect("encode"));
    }

    // Decode frames 0..=3 normally.
    for pkt in &packets[..4] {
        let out = dec.decode(pkt).expect("decode");
        assert_eq!(out.len(), OPUS_FRAME_SAMPLES);
    }

    // Drop packet 4 and recover it from packet 5 using in-band FEC.
    let fec_out = dec.decode_fec(&packets[5]).expect("opus fec decode");
    assert_eq!(fec_out.len(), OPUS_FRAME_SAMPLES);
    let fec_peak = fec_out.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    assert!(
        fec_peak > 500,
        "FEC recovered frame should contain audible waveform (peak={fec_peak})"
    );

    // Decode packet 5 normally after FEC recovery.
    let pkt5_out = dec.decode(&packets[5]).expect("decode pkt 5");
    assert_eq!(pkt5_out.len(), OPUS_FRAME_SAMPLES);

    // Drop packet 6 and invoke Opus PLC (packet loss concealment without next packet).
    let plc1 = dec.decode_plc();
    assert_eq!(plc1.len(), OPUS_FRAME_SAMPLES);
    let plc1_peak = plc1.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    assert!(
        plc1_peak > 200,
        "first Opus PLC frame should smoothly conceal tone (peak={plc1_peak})"
    );

    // Sustained packet loss (20 consecutive PLC frames) must remain finite/bounded and decay.
    let mut last_plc = plc1;
    for _ in 0..20 {
        last_plc = dec.decode_plc();
        assert_eq!(last_plc.len(), OPUS_FRAME_SAMPLES);
    }
    let final_peak = last_plc.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    assert!(
        final_peak < plc1_peak,
        "extended Opus PLC should attenuate (initial={plc1_peak}, final={final_peak})"
    );
}

#[test]
fn spsc_ring_buffer_overrun_underrun_and_concurrent_thread_safety() {
    let ring = SpscPcmRing::new(100);
    assert_eq!(ring.capacity(), 128); // power-of-two rounding
    assert_eq!(ring.available(), 0);
    assert_eq!(ring.free_space(), 128);

    // Overrun safety: pushing 160 samples into 128-cap ring writes 128 and counts 32 overruns.
    let src: Vec<i16> = (0..160).map(|i| i as i16).collect();
    assert_eq!(ring.push_slice(&src), 128);
    assert_eq!(ring.overruns(), 32);
    assert_eq!(ring.available(), 128);

    // pop_exact returns false without consuming if more than available requested.
    let mut too_big = [99i16; 200];
    assert!(!ring.pop_exact(&mut too_big));
    assert_eq!(too_big[0], 99);
    assert_eq!(ring.available(), 128);

    // pop_or_silence drains 128 real samples + pads remaining 32 with 0 and counts 32 underruns.
    let mut dst = [77i16; 160];
    assert_eq!(ring.pop_or_silence(&mut dst), 128);
    assert_eq!(ring.underruns(), 32);
    assert_eq!(&dst[..128], &src[..128]);
    assert!(dst[128..].iter().all(|&s| s == 0));

    // Real two-thread wait-free SPSC transfer of 100,000 samples (exact FIFO integrity).
    let shared = Arc::new(SpscPcmRing::new(2048));
    let prod_ring = Arc::clone(&shared);
    const TOTAL: usize = 100_000;

    let producer = thread::spawn(move || {
        let mut sent = 0usize;
        let mut chunk = [0i16; 96];
        while sent < TOTAL {
            let n = chunk.len().min(TOTAL - sent);
            for (i, slot) in chunk[..n].iter_mut().enumerate() {
                *slot = ((sent + i) % 30_000) as i16;
            }
            let mut off = 0;
            while off < n {
                let wrote = prod_ring.push_slice(&chunk[off..n]);
                off += wrote;
                if wrote == 0 {
                    thread::yield_now();
                }
            }
            sent += n;
        }
    });

    let mut received = 0usize;
    let mut out = [0i16; 64];
    while received < TOTAL {
        let n = out.len().min(TOTAL - received);
        if shared.pop_exact(&mut out[..n]) {
            for (i, &val) in out[..n].iter().enumerate() {
                let expected = ((received + i) % 30_000) as i16;
                assert_eq!(val, expected, "FIFO mismatch at sample {}", received + i);
            }
            received += n;
        } else {
            thread::yield_now();
        }
    }
    producer.join().expect("producer thread");
    assert_eq!(shared.available(), 0);
}

#[test]
fn live_audio_engine_headless_ptt_vad_3d_spatial_fec_and_legacy_peer() {
    let mut tx = LiveAudioEngine::headless();
    assert!(tx.status().headless);
    assert!(!tx.status().capture_live);
    assert!(!tx.status().playback_live);

    // 1. Silence with PTT OFF -> VAD suppresses transmission.
    let silence = vec![0i16; OPUS_FRAME_SAMPLES];
    tx.push_capture_pcm(&silence);
    assert!(tx.poll_tx_frame(PlayerId(1)).is_none());

    // 2. Silence with PTT ON -> transmits Opus 48 kHz frame.
    tx.set_push_to_talk(true);
    tx.push_capture_pcm(&silence);
    let ptt_frame = tx.poll_tx_frame(PlayerId(1)).expect("PTT Opus frame");
    assert_eq!(ptt_frame.codec_id, CODEC_OPUS);
    assert_eq!(ptt_frame.sample_rate, OPUS_SAMPLE_RATE_HZ);

    // 3. Explicit VoiceActivated (VAD) mode with loud tone produces 6 Opus 48 kHz frames.
    tx.set_push_to_talk(false);
    tx.set_vad_enabled(true);
    tx.set_range(VoiceRange::Normal);
    let mut opus_frames = Vec::new();
    for f in 0..6 {
        let tone = synth_sine_48k(f, 440.0, 16_000.0);
        tx.push_capture_pcm(&tone);
        let vf = tx.poll_tx_frame(PlayerId(1)).expect("VAD Opus frame");
        assert_eq!(vf.codec_id, CODEC_OPUS);
        opus_frames.push(vf);
    }

    // 4. Feed frames [0, 1, 2, 4, 5] (dropping seq for frame #3!) into a headless receiver
    //    with speaker positioned to the RIGHT (+X = 3.0 m) -> verifies Opus FEC + 3D right pan!
    let mut rx = LiveAudioEngine::headless();
    let now = Instant::now();
    rx.ingest_rx_frames(
        [
            opus_frames[0].clone(),
            opus_frames[1].clone(),
            opus_frames[2].clone(),
            // opus_frames[3] intentionally dropped!
            opus_frames[4].clone(),
            opus_frames[5].clone(),
        ],
        now,
    );

    let listener = ListenerPose::from_pos_heading([0.0, 0.0, 0.0], 0.0); // right = +X
    let mut positions = HashMap::new();
    positions.insert(PlayerId(1), [3.0, 0.0, 0.0]);

    let mut left_energy = 0.0f64;
    let mut right_energy = 0.0f64;
    let mut stereo_buf = vec![0i16; OPUS_FRAME_SAMPLES * 2];

    for _ in 0..6 {
        if rx.step_rx_mix(listener, &positions, now) {
            let popped = rx.pop_playback_pcm(&mut stereo_buf);
            assert_eq!(popped, OPUS_FRAME_SAMPLES * 2);
            for pair in stereo_buf.chunks_exact(2) {
                left_energy += f64::from(pair[0]).powi(2);
                right_energy += f64::from(pair[1]).powi(2);
            }
        }
    }

    let st = rx.status();
    assert_eq!(
        st.fec_recovered_frames, 1,
        "missing Opus frame must trigger in-band FEC"
    );
    assert!(
        right_energy > left_energy * 2.0,
        "speaker at +X must pan strongly right (L={left_energy}, R={right_energy})"
    );

    // 5. Backwards-compatibility: legacy 16 kHz IMA-ADPCM peer mixes cleanly onto 48 kHz stereo bus.
    let mut legacy_codec = ImaAdpcmCodec::default();
    let legacy_pcm: Vec<i16> = (0..VOICE_FRAME_SAMPLES)
        .map(|i| {
            let t = (i as f32) / f32::from(VOICE_SAMPLE_RATE_HZ);
            ((t * 330.0 * std::f32::consts::TAU).sin() * 14_000.0) as i16
        })
        .collect();
    let legacy_data = legacy_codec.encode(&legacy_pcm).unwrap();
    let mut rx_legacy = LiveAudioEngine::headless();
    for seq in 1..=3u32 {
        rx_legacy.ingest_rx_frames(
            [VoiceFrame {
                speaker_id: PlayerId(9),
                seq,
                codec_id: CODEC_IMA_ADPCM,
                sample_rate: VOICE_SAMPLE_RATE_HZ,
                channels: 1,
                range: VoiceRange::Normal,
                radio_freq: 0,
                data: legacy_data.clone(),
            }],
            now,
        );
    }
    let mut pos9 = HashMap::new();
    pos9.insert(PlayerId(9), [-2.5, 0.0, 0.0]);
    assert!(rx_legacy.step_rx_mix(listener, &pos9, now));
    assert_eq!(
        rx_legacy.pop_playback_pcm(&mut stereo_buf),
        OPUS_FRAME_SAMPLES * 2
    );
    assert!(stereo_buf.iter().any(|&s| s != 0));
}

#[test]
fn v01_ptt_privacy_key_up_never_leaks_and_listen_only_never_requests_capture() {
    let mut engine = LiveAudioEngine::headless();
    assert_eq!(engine.tx_mode(), VoiceTxMode::PushToTalk);
    assert!(!engine.status().capture_requested);

    // Incoming peer audio starts playback path while PTT is up and VAD is disabled.
    let now = Instant::now();
    let mut legacy = ImaAdpcmCodec::default();
    let peer_pcm: Vec<i16> = (0..VOICE_FRAME_SAMPLES)
        .map(|i| {
            let t = (i as f32) / f32::from(VOICE_SAMPLE_RATE_HZ);
            ((t * 330.0 * std::f32::consts::TAU).sin() * 12_000.0) as i16
        })
        .collect();
    let encoded = legacy.encode(&peer_pcm).unwrap();
    for seq in 1..=3u32 {
        engine.ingest_rx_frames(
            [VoiceFrame {
                speaker_id: PlayerId(7),
                seq,
                codec_id: CODEC_IMA_ADPCM,
                sample_rate: VOICE_SAMPLE_RATE_HZ,
                channels: 1,
                range: VoiceRange::Normal,
                radio_freq: 0,
                data: encoded.clone(),
            }],
            now,
        );
    }
    let listener = ListenerPose::from_pos_heading([0.0; 3], 0.0);
    let positions = HashMap::from([(PlayerId(7), [2.0, 0.0, 0.0])]);
    assert!(engine.step_rx_mix(listener, &positions, now));
    assert!(!engine.status().capture_requested);

    // 1,000 key-up frames with loud synthetic PCM and silence hangover -> zero TX packets.
    let silence = vec![0i16; OPUS_FRAME_SAMPLES];
    for f in 0..1_000usize {
        if f % 10 < 4 {
            let loud = synth_sine_48k(f, 440.0, 24_000.0);
            engine.push_capture_pcm(&loud);
        } else {
            engine.push_capture_pcm(&silence);
        }
        assert!(
            engine.poll_tx_frame(PlayerId(1)).is_none(),
            "key-up frame {f} must never transmit in PushToTalk mode"
        );
    }
    assert_eq!(engine.status().tx_frames, 0);

    // ReceiveOnly suppresses transmission even if PTT is held.
    engine.set_tx_mode(VoiceTxMode::ReceiveOnly);
    engine.set_push_to_talk(true);
    engine.push_capture_pcm(&synth_sine_48k(0, 440.0, 24_000.0));
    assert!(engine.poll_tx_frame(PlayerId(1)).is_none());
    assert!(!engine.status().capture_requested);
}

#[test]
fn auto_wasapi_backend_starts_and_shuts_down_without_panicking() {
    // Must succeed cleanly on machines with OR without audio hardware (graceful headless fallback).
    let engine = LiveAudioEngine::new(LiveAudioConfig {
        backend_mode: AudioBackendMode::AutoWasapi,
        ..LiveAudioConfig::default()
    });
    let _status = engine.status();
    drop(engine);
}

#[test]
fn p1_10_and_p2_04_jitter_resync_spsc_concurrent_reset_and_idle_zero_underruns() {
    use americasm_voice::{JitterBuffer, JitterPlayout};
    use std::sync::atomic::{AtomicBool, Ordering};

    // 1. P1-10: JitterBuffer recovers within <= 3 frames on forward jump (50 -> 500) and reset (500 -> 1).
    let mk_frame = |seq: u32| VoiceFrame {
        speaker_id: PlayerId(4),
        seq,
        codec_id: CODEC_OPUS,
        sample_rate: OPUS_SAMPLE_RATE_HZ,
        channels: 1,
        range: VoiceRange::Normal,
        radio_freq: 0,
        data: vec![1, 2, 3],
    };

    let mut jb = JitterBuffer::new(3);
    for s in 48..=50 {
        jb.push(mk_frame(s));
    }
    assert!(matches!(jb.pop_next_frame(), JitterPlayout::Frame(f) if f.seq == 48));

    // Forward jump 50 -> 500 (speaker re-entered voice range).
    for s in 500..=502 {
        jb.push(mk_frame(s));
    }
    assert!(
        matches!(jb.pop_next_frame(), JitterPlayout::Frame(f) if f.seq == 500),
        "forward seq jump 50 -> 500 must recover within <= 3 frames"
    );

    // Backward reset 500 -> 1 (speaker reconnected).
    for s in 1..=3 {
        jb.push(mk_frame(s));
    }
    assert!(
        matches!(jb.pop_next_frame(), JitterPlayout::Frame(f) if f.seq == 1),
        "backward seq reset 500 -> 1 must recover within <= 3 frames"
    );

    // Drain remaining frames 2 & 3, then introduce a 10-frame gap (next expected = 4, buffered = 14)
    // to verify fast-forward to earliest buffered slot after > 5 PLC frames instead of stalling.
    assert!(matches!(jb.pop_next_frame(), JitterPlayout::Frame(f) if f.seq == 2));
    assert!(matches!(jb.pop_next_frame(), JitterPlayout::Frame(f) if f.seq == 3));
    jb.push(mk_frame(14)); // gap of 10 frames (within MAX_JITTER_FRAMES = 16)
    let mut recovered = false;
    for _ in 0..8 {
        if let JitterPlayout::Frame(f) = jb.pop_next_frame() {
            assert_eq!(f.seq, 14);
            recovered = true;
            break;
        }
    }
    assert!(
        recovered,
        "JitterBuffer must fast-forward to buffered frame after > 5 PLC"
    );

    // 2. P1-10: Concurrent producer `push_slice` + `request_clear` + consumer `pop_or_silence`
    //    must NEVER observe `available() > capacity()`.
    let ring = Arc::new(SpscPcmRing::new(512));
    let stop = Arc::new(AtomicBool::new(false));
    let prod_ring = Arc::clone(&ring);
    let prod_stop = Arc::clone(&stop);
    let producer = thread::spawn(move || {
        let chunk = [123i16; 64];
        for i in 0..2000u32 {
            prod_ring.push_slice(&chunk);
            if i % 17 == 0 {
                prod_ring.request_clear();
            }
            assert!(prod_ring.available() <= prod_ring.capacity());
        }
        prod_stop.store(true, Ordering::Release);
    });
    let mut out = [0i16; 96];
    while !stop.load(Ordering::Acquire) {
        let _ = ring.pop_or_silence(&mut out);
        assert!(ring.available() <= ring.capacity());
    }
    producer.join().expect("producer thread");

    // 3. P2-04: 5 seconds of idle silence (250 x 20 ms stereo frames) records 0 playback underruns!
    let idle_ring = SpscPcmRing::new(4096);
    let mut stereo = vec![0i16; OPUS_FRAME_SAMPLES * 2];
    for _ in 0..250 {
        let n = idle_ring.pop_or_silence(&mut stereo);
        assert_eq!(n, 0);
    }
    assert_eq!(
        idle_ring.underruns(),
        0,
        "idle silence must record 0 playback underruns"
    );
}

/// Other players' voice frames come off the network: random garbage must make the decoder return
/// an error or audio, never panic (the engine also guards each speaker's decode, see
/// `engine::guarded_opus`).
#[test]
fn opus_decoder_survives_random_malformed_frames() {
    let mut state = 0x5eed_1234_abcd_0001u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut codec = OpusVoiceCodec::new_voip();
    let mut out = Vec::new();
    for i in 0..20_000u32 {
        let len = 1 + (next() % 400) as usize;
        let data: Vec<u8> = (0..len).map(|_| next() as u8).collect();
        let _ = if i % 4 == 3 {
            codec.decode_fec_into(&data, &mut out)
        } else {
            codec.decode_into(&data, &mut out)
        };
    }
}
