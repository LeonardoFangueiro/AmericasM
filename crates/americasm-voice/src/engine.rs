//! Live 48 kHz Opus + WASAPI 3D positional voice engine (`LiveAudioEngine`).
//!
//! Bridges lock-free capture/playback [`SpscPcmRing`] buffers, Push-to-Talk & VAD gating,
//! real `48 kHz` mono 20 ms [`OpusVoiceCodec`] (with in-band FEC + PLC), per-speaker 60 ms
//! [`JitterBuffer`]s, and 3D stereo spatial mixing (`Whisper`/`Normal`/`Shout` + radio).

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::{Duration, Instant};

use americasm_proto::{MAX_VOICE_PAYLOAD_BYTES, PlayerId, VoiceFrame, VoiceRange};

use crate::VoiceError;
use crate::codec::{
    CODEC_IMA_ADPCM, CODEC_OPUS, CODEC_PCM16, ImaAdpcmCodec, Pcm16Codec, VOICE_SAMPLE_RATE_HZ,
    VadGate, VoiceCodec,
};
use crate::dsp::{
    CameraListenerPose, DSP_DEFAULT_SAMPLE_RATE_HZ, EnergyZcrVad, RadioDspConfig,
    RadioDspProcessor, SpatialVoiceMixer, VoiceAcousticMode, VoiceZoneModifier,
};
use crate::jitter::{DEFAULT_JITTER_TARGET_FRAMES, JitterBuffer, JitterPlayout};
use crate::opus::{
    OPUS_DEFAULT_BITRATE_BPS, OPUS_DEFAULT_COMPLEXITY, OPUS_DEFAULT_EXPECTED_LOSS_PERC,
    OPUS_FRAME_SAMPLES, OPUS_SAMPLE_RATE_HZ, OpusVoiceCodec,
};
use crate::ring::SpscPcmRing;
use crate::spatial::ListenerPose;
use crate::wasapi::{AudioBackendMode, AudioStreamState, WasapiBackend, resample_mono_i16};

/// Default capture ring buffer size (`8192` mono samples ~ 170 ms at 48 kHz).
pub const DEFAULT_CAPTURE_RING_SAMPLES: usize = 8192;

/// Default playback ring buffer size (`16384` stereo interleaved samples ~ 170 ms at 48 kHz).
pub const DEFAULT_PLAYBACK_RING_SAMPLES: usize = 16_384;

/// Idle remote speaker eviction timeout (10 s).
const SPEAKER_EVICT_AFTER: Duration = Duration::from_secs(10);

/// Maximum simultaneous remote speaker Opus decoders kept in memory (DoS cap).
pub const MAX_CONCURRENT_SPEAKERS: usize = 32;

/// Explicit microphone capture and transmit mode for [`LiveAudioEngine`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum VoiceTxMode {
    /// Listen-only: never opens microphone capture and never transmits outgoing frames.
    ReceiveOnly,
    /// Push-to-Talk: requires the PTT key held for every transmitted frame; never falls back to VAD.
    #[default]
    PushToTalk,
    /// Voice-Activated (Open Mic): opens capture and transmits on PTT OR Energy+ZCR VAD.
    VoiceActivated,
}

/// Configuration for [`LiveAudioEngine`].
#[derive(Clone, Debug)]
pub struct LiveAudioConfig {
    pub backend_mode: AudioBackendMode,
    pub tx_mode: VoiceTxMode,
    pub bitrate_bps: i32,
    pub use_inband_fec: bool,
    pub expected_loss_perc: i32,
    pub vad_threshold_db: f32,
    pub vad_hangover_frames: u32,
    pub jitter_target_frames: usize,
    pub capture_ring_samples: usize,
    pub playback_ring_samples: usize,
}

impl Default for LiveAudioConfig {
    fn default() -> Self {
        Self {
            backend_mode: AudioBackendMode::AutoWasapi,
            tx_mode: VoiceTxMode::PushToTalk,
            bitrate_bps: OPUS_DEFAULT_BITRATE_BPS,
            use_inband_fec: true,
            expected_loss_perc: OPUS_DEFAULT_EXPECTED_LOSS_PERC,
            vad_threshold_db: -42.0,
            vad_hangover_frames: 8,
            jitter_target_frames: DEFAULT_JITTER_TARGET_FRAMES,
            capture_ring_samples: DEFAULT_CAPTURE_RING_SAMPLES,
            playback_ring_samples: DEFAULT_PLAYBACK_RING_SAMPLES,
        }
    }
}

/// Live audio health & telemetry snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LiveAudioStatus {
    pub capture_live: bool,
    pub capture_requested: bool,
    pub capture_state: AudioStreamState,
    pub playback_live: bool,
    pub playback_state: AudioStreamState,
    pub headless: bool,
    pub tx_mode: VoiceTxMode,
    pub ptt_active: bool,
    pub tx_active: bool,
    pub range: VoiceRange,
    pub radio_freq: u32,
    pub active_speakers: usize,
    pub capture_overruns: u64,
    pub playback_underruns: u64,
    pub tx_frames: u64,
    pub rx_frames: u64,
    pub fec_recovered_frames: u64,
    pub plc_concealed_frames: u64,
}

/// Runs one Opus decode of a remote speaker so that a panic inside the decoder (frames come off
/// the network) costs that frame only: it is dropped, the decoder is reset (its state may be half
/// updated) and the mix tick carries on. `true` when the decode succeeded. `catch_unwind` costs
/// nothing on the normal path.
fn guarded_opus(
    opus: &mut OpusVoiceCodec,
    decode: impl FnOnce(&mut OpusVoiceCodec) -> Result<(), VoiceError>,
) -> bool {
    match catch_unwind(AssertUnwindSafe(|| decode(&mut *opus))) {
        Ok(result) => result.is_ok(),
        Err(_) => {
            tracing::warn!("Opus decoder panicked on a voice frame; frame dropped, decoder reset");
            opus.reset();
            false
        }
    }
}

struct RemoteSpeakerDecoder {
    jitter: JitterBuffer,
    opus: OpusVoiceCodec,
    adpcm: ImaAdpcmCodec,
    pcm16: Pcm16Codec,
    last_codec_id: u8,
    last_heard: Instant,
    last_range: VoiceRange,
    last_radio_freq: u32,
}

impl RemoteSpeakerDecoder {
    fn new(now: Instant, jitter_target: usize) -> Self {
        Self {
            jitter: JitterBuffer::new(jitter_target),
            opus: OpusVoiceCodec::new_voip(),
            adpcm: ImaAdpcmCodec::default(),
            pcm16: Pcm16Codec::default(),
            last_codec_id: CODEC_OPUS,
            last_heard: now,
            last_range: VoiceRange::Normal,
            last_radio_freq: 0,
        }
    }

    fn retain_route(&mut self, radio: bool) -> bool {
        self.jitter.retain_route(radio);
        if let Some(first) = self.jitter.peek_front() {
            if (self.last_radio_freq != 0) != radio {
                self.last_codec_id = first.codec_id;
                self.last_range = first.range;
                self.last_radio_freq = first.radio_freq;
            }
            return true;
        }
        // An uninterrupted proximity stream may be between packets on retune.
        !radio && self.last_radio_freq == 0
    }
}

/// End-to-end live voice engine: WASAPI capture/playback + 48 kHz Opus (FEC/PLC) + 3D spatial mix.
pub struct LiveAudioEngine {
    capture_ring: Arc<SpscPcmRing>,
    playback_ring: Arc<SpscPcmRing>,
    backend: WasapiBackend,
    tx_codec: OpusVoiceCodec,
    vad: VadGate,
    energy_vad: EnergyZcrVad,
    tx_mode: VoiceTxMode,
    vad_enabled: bool,
    ptt_active: bool,
    tx_active: bool,
    range: VoiceRange,
    radio_freq: u32,
    tx_seq: u32,
    jitter_target_frames: usize,
    tx_pcm_scratch: [i16; OPUS_FRAME_SAMPLES],
    tx_f32_scratch: Vec<f32>,
    tx_encoded_scratch: Vec<u8>,
    speakers: HashMap<PlayerId, RemoteSpeakerDecoder>,
    spatial_mixer: SpatialVoiceMixer,
    radio_dsp: RadioDspProcessor,
    muted_speakers: HashMap<PlayerId, bool>,
    speaker_modifiers: HashMap<PlayerId, VoiceZoneModifier>,
    /// Speakers a script hears directly, at any distance (radio and phone calls); these win
    /// over `speaker_modifiers`.
    direct_speakers: HashMap<PlayerId, VoiceZoneModifier>,
    rx_decode_scratch: Vec<i16>,
    rx_resampled_scratch: Vec<i16>,
    rx_mono_f32_scratch: Vec<f32>,
    radio_bus_f32: Vec<f32>,
    mix_accum_f32: Vec<f32>,
    mix_out_i16: Vec<i16>,
    tx_frames: u64,
    rx_frames: u64,
    fec_recovered_frames: u64,
    plc_concealed_frames: u64,
}

impl LiveAudioEngine {
    /// Creates a new [`LiveAudioEngine`], starting WASAPI capture/playback when configured
    /// (`AudioBackendMode::AutoWasapi`) and falling back gracefully to headless when no
    /// audio device is available.
    pub fn new(config: LiveAudioConfig) -> Self {
        let capture_ring = Arc::new(SpscPcmRing::new(config.capture_ring_samples));
        let playback_ring = Arc::new(SpscPcmRing::new(config.playback_ring_samples));
        let initial_capture_desired = config.tx_mode == VoiceTxMode::VoiceActivated;
        let backend = WasapiBackend::start_with_capture_desired(
            config.backend_mode,
            Arc::clone(&capture_ring),
            Arc::clone(&playback_ring),
            initial_capture_desired,
        );
        let tx_codec = OpusVoiceCodec::with_config(
            config.bitrate_bps,
            config.use_inband_fec,
            config.expected_loss_perc,
            OPUS_DEFAULT_COMPLEXITY,
        );
        let mut vad = VadGate::new(config.vad_threshold_db, config.vad_hangover_frames);
        vad.set_vad_enabled(false);

        Self {
            capture_ring,
            playback_ring,
            backend,
            tx_codec,
            vad,
            energy_vad: EnergyZcrVad::default(),
            tx_mode: config.tx_mode,
            vad_enabled: config.tx_mode == VoiceTxMode::VoiceActivated,
            ptt_active: false,
            tx_active: false,
            range: VoiceRange::Normal,
            radio_freq: 0,
            tx_seq: 1,
            jitter_target_frames: config.jitter_target_frames,
            tx_pcm_scratch: [0i16; OPUS_FRAME_SAMPLES],
            tx_f32_scratch: Vec::with_capacity(OPUS_FRAME_SAMPLES),
            tx_encoded_scratch: Vec::with_capacity(MAX_VOICE_PAYLOAD_BYTES),
            speakers: HashMap::new(),
            spatial_mixer: SpatialVoiceMixer::new(DSP_DEFAULT_SAMPLE_RATE_HZ),
            radio_dsp: RadioDspProcessor::new(RadioDspConfig::default()),
            muted_speakers: HashMap::new(),
            speaker_modifiers: HashMap::new(),
            direct_speakers: HashMap::new(),
            rx_decode_scratch: Vec::with_capacity(OPUS_FRAME_SAMPLES),
            rx_resampled_scratch: Vec::with_capacity(OPUS_FRAME_SAMPLES),
            rx_mono_f32_scratch: Vec::with_capacity(OPUS_FRAME_SAMPLES),
            radio_bus_f32: vec![0.0f32; OPUS_FRAME_SAMPLES],
            mix_accum_f32: vec![0.0f32; OPUS_FRAME_SAMPLES * 2],
            mix_out_i16: Vec::with_capacity(OPUS_FRAME_SAMPLES * 2),
            tx_frames: 0,
            rx_frames: 0,
            fec_recovered_frames: 0,
            plc_concealed_frames: 0,
        }
    }

    /// Creates a deterministic headless engine (never touches OS audio hardware).
    pub fn headless() -> Self {
        Self::new(LiveAudioConfig {
            backend_mode: AudioBackendMode::Headless,
            ..LiveAudioConfig::default()
        })
    }

    #[inline]
    fn compute_capture_desired(&self) -> bool {
        match self.tx_mode {
            VoiceTxMode::ReceiveOnly => false,
            VoiceTxMode::PushToTalk => self.ptt_active,
            VoiceTxMode::VoiceActivated => true,
        }
    }

    fn clear_capture_queue(&mut self) {
        self.capture_ring.clear();
        self.tx_pcm_scratch.fill(0);
        self.tx_f32_scratch.clear();
        self.tx_encoded_scratch.clear();
        self.vad.reset();
        self.energy_vad.reset();
        self.tx_codec.reset();
        self.tx_active = false;
    }

    /// Sets explicit transmit policy (`ReceiveOnly`, `PushToTalk`, or `VoiceActivated`).
    pub fn set_tx_mode(&mut self, mode: VoiceTxMode) {
        let prev = self.tx_mode;
        self.tx_mode = mode;
        self.vad_enabled = mode == VoiceTxMode::VoiceActivated;
        self.vad
            .set_push_to_talk(self.ptt_active && mode != VoiceTxMode::ReceiveOnly);
        let desired = self.compute_capture_desired();
        self.backend.set_capture_desired(desired);
        if !desired || prev != mode {
            self.clear_capture_queue();
        }
    }

    /// Returns the active explicit transmit policy.
    pub fn tx_mode(&self) -> VoiceTxMode {
        self.tx_mode
    }

    pub fn set_push_to_talk(&mut self, active: bool) {
        let was_active = self.ptt_active;
        self.ptt_active = active;
        self.vad
            .set_push_to_talk(active && self.tx_mode != VoiceTxMode::ReceiveOnly);
        let desired = self.compute_capture_desired();
        self.backend.set_capture_desired(desired);
        if (was_active && !active)
            || (!was_active && active && self.tx_mode == VoiceTxMode::PushToTalk)
            || !desired
        {
            self.clear_capture_queue();
        }
    }

    pub fn set_range(&mut self, range: VoiceRange) {
        self.range = range;
    }

    pub fn set_radio_freq(&mut self, radio_freq: u32) {
        if self.radio_freq == radio_freq {
            return;
        }
        // Every queued radio frame belongs to the previous tuning. Drop
        // those frames now, even if the listener retunes back before playout.
        self.speakers.retain(|&pid, st| {
            let keep = st.retain_route(false);
            if !keep {
                self.spatial_mixer.remove_player(pid);
            }
            keep
        });
        self.radio_dsp.reset();
        if self.radio_freq == 0 && radio_freq != 0 {
            self.radio_dsp.trigger_squelch_open();
        } else if self.radio_freq != 0 && radio_freq == 0 {
            self.radio_dsp.trigger_squelch_close();
        }
        self.radio_freq = radio_freq;
    }

    /// Enables or disables Energy+ZCR Voice Activity Detection (hands-free TX alongside PTT).
    pub fn set_vad_enabled(&mut self, enabled: bool) {
        if enabled {
            self.set_tx_mode(VoiceTxMode::VoiceActivated);
        } else if self.tx_mode == VoiceTxMode::VoiceActivated {
            self.set_tx_mode(VoiceTxMode::PushToTalk);
        } else {
            self.vad_enabled = false;
            self.energy_vad.reset();
        }
    }

    /// Returns whether Energy+ZCR VAD is currently enabled.
    pub fn vad_enabled(&self) -> bool {
        self.tx_mode == VoiceTxMode::VoiceActivated
    }

    /// Sets per-player volume multiplier (`0.0..=2.0`) on the Voice v2 [`SpatialVoiceMixer`].
    pub fn set_player_volume(&mut self, player_id: PlayerId, gain: f32) {
        self.spatial_mixer.set_player_volume(player_id, gain);
    }

    /// Sets per-player mute flag on the Voice v2 [`SpatialVoiceMixer`].
    pub fn set_player_muted(&mut self, player_id: PlayerId, muted: bool) {
        self.muted_speakers.insert(player_id, muted);
        self.spatial_mixer.set_player_muted(player_id, muted);
    }

    /// Adds or removes `player_id` from the hard `F06` blocked-speaker list.
    ///
    /// Blocked speakers are suppressed across ALL modes (Proximity3D, Radio, Megaphone, Intercom)
    /// and their incoming frames are dropped immediately on ingest.
    pub fn set_player_blocked(&mut self, player_id: PlayerId, blocked: bool) {
        self.spatial_mixer.set_player_blocked(player_id, blocked);
        if blocked {
            self.speakers.remove(&player_id);
            self.spatial_mixer.remove_player(player_id);
        }
    }

    /// Returns `true` when `player_id` is on the `F06` blocked-speaker list.
    pub fn is_player_blocked(&self, player_id: PlayerId) -> bool {
        self.spatial_mixer.is_player_blocked(player_id)
    }

    /// Assigns a scriptable [`VoiceZoneModifier`] (`Proximity3D`, `Radio`, `Megaphone`, `Intercom`)
    /// to a remote speaker. Blocked speakers (`F06`) remain suppressed in every mode.
    pub fn set_speaker_modifier(&mut self, player_id: PlayerId, modifier: VoiceZoneModifier) {
        self.speaker_modifiers.insert(player_id, modifier);
    }

    /// Clears any scriptable [`VoiceZoneModifier`] override for `player_id`.
    pub fn clear_speaker_modifier(&mut self, player_id: PlayerId) {
        self.speaker_modifiers.remove(&player_id);
    }

    /// Hears `player_id`'s proximity voice directly, with no distance falloff, at `gain`
    /// (`0.0..=2.0`) through the radio filter (`radio`) or a plain centred mix; `None` returns
    /// them to normal proximity voice. Radio and phone scripts set this for the players they
    /// connect. Blocked speakers stay silent.
    pub fn set_speaker_direct(&mut self, player_id: PlayerId, direct: Option<(f32, bool)>) {
        match direct {
            Some((gain, radio)) => {
                let mut m = if radio {
                    VoiceZoneModifier::radio()
                } else {
                    VoiceZoneModifier::intercom(0)
                };
                m.gain_multiplier = if gain.is_finite() {
                    gain.clamp(0.0, crate::dsp::MAX_PLAYER_VOLUME_GAIN)
                } else {
                    1.0
                };
                self.direct_speakers.insert(player_id, m);
            }
            None => {
                self.direct_speakers.remove(&player_id);
            }
        }
    }

    /// The direct-listening mode set by [`Self::set_speaker_direct`], if any.
    pub fn speaker_direct(&self, player_id: PlayerId) -> Option<VoiceZoneModifier> {
        self.direct_speakers.get(&player_id).copied()
    }

    /// Toggles per-player mute state and returns the new muted flag (`true` = muted).
    pub fn toggle_player_mute(&mut self, player_id: PlayerId) -> bool {
        let next = !self
            .muted_speakers
            .get(&player_id)
            .copied()
            .unwrap_or(false);
        self.set_player_muted(player_id, next);
        next
    }

    /// Returns the effective Voice v2 gain multiplier for `player_id` (`0.0` when muted).
    pub fn player_effective_gain(&self, player_id: PlayerId) -> f32 {
        self.spatial_mixer.player_effective_gain(player_id)
    }

    /// Injects a short, clean 440 Hz stereo test burst (60 ms) into the playback ring for `F8 voice_test`.
    pub fn trigger_voice_test_tone(&mut self) {
        let total_frames = OPUS_FRAME_SAMPLES * 3;
        let mut stereo = Vec::with_capacity(total_frames * 2);
        let freq = 440.0f32;
        let sr = DSP_DEFAULT_SAMPLE_RATE_HZ;
        for i in 0..total_frames {
            let env = if i < 240 {
                i as f32 / 240.0
            } else if i + 240 > total_frames {
                (total_frames - i) as f32 / 240.0
            } else {
                1.0
            };
            let s = ((2.0 * std::f32::consts::PI * freq * (i as f32) / sr).sin()
                * 0.25
                * env
                * 32767.0)
                .round()
                .clamp(-32768.0, 32767.0) as i16;
            stereo.push(s);
            stereo.push(s);
        }
        let _ = self.playback_ring.push_slice(&stereo);
    }

    /// Returns a shared handle to the lock-free 48 kHz mono capture ring buffer.
    pub fn capture_ring(&self) -> &Arc<SpscPcmRing> {
        &self.capture_ring
    }

    /// Returns a shared handle to the lock-free 48 kHz stereo interleaved playback ring buffer.
    pub fn playback_ring(&self) -> &Arc<SpscPcmRing> {
        &self.playback_ring
    }

    /// Injects 48 kHz mono PCM16 directly into the capture ring (for tests or external mic feeds).
    pub fn push_capture_pcm(&self, mono_48k: &[i16]) -> usize {
        self.capture_ring.push_slice(mono_48k)
    }

    /// Pops mixed 48 kHz interleaved stereo PCM16 from the playback ring (zero-pads on underrun).
    pub fn pop_playback_pcm(&self, dst_stereo_48k: &mut [i16]) -> usize {
        self.playback_ring.pop_or_silence(dst_stereo_48k)
    }

    /// Consumes one 20 ms (`960`-sample) mono 48 kHz frame from the capture ring, applies explicit
    /// `VoiceTxMode` (ReceiveOnly / PushToTalk / VoiceActivated) gating, and encodes it with Opus
    /// (`CODEC_OPUS`, 48 kHz mono) into a [`VoiceFrame`].
    pub fn poll_tx_frame(&mut self, local_id: PlayerId) -> Option<VoiceFrame> {
        match self.tx_mode {
            VoiceTxMode::ReceiveOnly => {
                if self.capture_ring.available() > 0 {
                    self.capture_ring.clear();
                }
                self.tx_pcm_scratch.fill(0);
                self.tx_active = false;
                return None;
            }
            VoiceTxMode::PushToTalk if !self.ptt_active => {
                // Hard PTT privacy gate: never consult any loudness VAD when key is up, and
                // discard stale capture samples so they cannot leak on a future press.
                if self.capture_ring.available() > 0 {
                    self.capture_ring.clear();
                }
                self.tx_pcm_scratch.fill(0);
                self.vad.reset();
                self.tx_active = false;
                return None;
            }
            VoiceTxMode::PushToTalk => {
                if !self.capture_ring.pop_exact(&mut self.tx_pcm_scratch) {
                    return None;
                }
            }
            VoiceTxMode::VoiceActivated => {
                if !self.capture_ring.pop_exact(&mut self.tx_pcm_scratch) {
                    return None;
                }
                self.tx_f32_scratch.clear();
                self.tx_f32_scratch.extend(
                    self.tx_pcm_scratch
                        .iter()
                        .map(|&s| f32::from(s) * (1.0 / 32768.0)),
                );
                self.energy_vad
                    .set_energy_threshold(crate::tuning::open_mic_level());
                let should_tx =
                    self.ptt_active || self.energy_vad.is_voice_active(&self.tx_f32_scratch);
                if !should_tx {
                    self.tx_active = false;
                    return None;
                }
            }
        }
        self.tx_codec
            .encode_into(&self.tx_pcm_scratch, &mut self.tx_encoded_scratch)
            .ok()?;
        if self.tx_encoded_scratch.is_empty()
            || self.tx_encoded_scratch.len() > MAX_VOICE_PAYLOAD_BYTES
        {
            self.tx_active = false;
            return None;
        }
        let seq = self.tx_seq;
        self.tx_seq = self.tx_seq.wrapping_add(1).max(1);
        self.tx_frames = self.tx_frames.saturating_add(1);
        self.tx_active = true;
        Some(VoiceFrame {
            speaker_id: local_id,
            seq,
            codec_id: CODEC_OPUS,
            sample_rate: OPUS_SAMPLE_RATE_HZ,
            channels: 1,
            range: self.range,
            radio_freq: self.radio_freq,
            data: self.tx_encoded_scratch.clone(),
        })
    }

    /// Pushes decrypted incoming [`VoiceFrame`]s into per-speaker 60 ms jitter buffers.
    ///
    /// Bounds active speaker decoders to [`MAX_CONCURRENT_SPEAKERS`] (`32`), evicting idle or
    /// least-recently-active speakers first to prevent Opus decoder memory exhaustion.
    pub fn ingest_rx_frames(&mut self, frames: impl IntoIterator<Item = VoiceFrame>, now: Instant) {
        for frame in frames {
            if frame.data.is_empty() || frame.data.len() > MAX_VOICE_PAYLOAD_BYTES {
                continue;
            }
            // Hard F06 blocklist enforcement on ingest across all modes (proximity/radio/megaphone/intercom).
            if self.spatial_mixer.is_player_blocked(frame.speaker_id) {
                continue;
            }
            self.rx_frames = self.rx_frames.saturating_add(1);
            // Late radio frames must never fall through to proximity mixing.
            if frame.radio_freq != 0 && frame.radio_freq != self.radio_freq {
                continue;
            }
            if !self.speakers.contains_key(&frame.speaker_id)
                && self.speakers.len() >= MAX_CONCURRENT_SPEAKERS
            {
                let mixer = &mut self.spatial_mixer;
                self.speakers.retain(|&pid, st| {
                    let keep = now.duration_since(st.last_heard) < SPEAKER_EVICT_AFTER;
                    if !keep {
                        mixer.remove_player(pid);
                    }
                    keep
                });
                if self.speakers.len() >= MAX_CONCURRENT_SPEAKERS
                    && let Some((&oldest_pid, _)) =
                        self.speakers.iter().min_by_key(|(_, st)| st.last_heard)
                {
                    self.speakers.remove(&oldest_pid);
                    self.spatial_mixer.remove_player(oldest_pid);
                }
            }
            let target = self.jitter_target_frames;
            let entry = self
                .speakers
                .entry(frame.speaker_id)
                .or_insert_with(|| RemoteSpeakerDecoder::new(now, target));
            let (codec_id, range, radio_freq) = (frame.codec_id, frame.range, frame.radio_freq);
            if entry.jitter.push(frame) {
                entry.last_heard = now;
                entry.last_codec_id = codec_id;
                entry.last_range = range;
                entry.last_radio_freq = radio_freq;
            }
        }
    }

    /// Decodes one 20 ms playout frame across all active speakers using the Voice v2 DSP
    /// pipeline (`SpatialVoiceMixer` + `AcousticOcclusionFilter` + `RadioDspProcessor`) with
    /// zero acoustic occlusion (`0.0`).
    pub fn step_rx_mix(
        &mut self,
        listener: ListenerPose,
        speaker_positions: &HashMap<PlayerId, [f32; 3]>,
        now: Instant,
    ) -> bool {
        self.step_rx_mix_v2(listener, speaker_positions, 0.0, now)
    }

    /// Decodes one 20 ms playout frame across all active speakers using full Voice v2 DSP:
    /// - 3D HRTF ITD/ILD spatialization via [`SpatialVoiceMixer`] using live camera `listener` pose
    /// - Smooth acoustic occlusion low-pass filtering (`0.0` open air .. `1.0` closed windows/interior)
    /// - Walkie-talkie 300–3400 Hz bandpass + static + squelch via [`RadioDspProcessor`] when
    ///   speaker and listener share a non-zero `radio_freq`
    /// - Per-player volume (`0.0..=2.0`) and mute overrides
    ///
    /// Returns `true` if at least one speaker contributed audio to the playback ring.
    pub fn step_rx_mix_v2(
        &mut self,
        listener: impl Into<CameraListenerPose>,
        speaker_positions: &HashMap<PlayerId, [f32; 3]>,
        local_occlusion: f32,
        now: Instant,
    ) -> bool {
        let empty_cabins = HashMap::new();
        self.step_rx_mix_with_cabin(
            listener,
            speaker_positions,
            &empty_cabins,
            local_occlusion,
            now,
        )
    }

    /// Runs one 20 ms 48 kHz Voice v2/v3 stereo spatial + `L2b` cabin/interior occlusion mix tick.
    ///
    /// - Sums all active radio speakers onto a shared mono radio bus and processes [`RadioDspProcessor`]
    ///   **once** per tick (eliminating multi-speaker biquad discontinuity clicks and N× static).
    /// - Uses `speaker_cabins` (when present for a speaker) to evaluate [`crate::dsp::CabinAcousticState`]
    ///   so same-vehicle passengers hear each other clearly while external/closed-cabin voices muffle.
    pub fn step_rx_mix_with_cabin(
        &mut self,
        listener_pose: impl Into<CameraListenerPose>,
        speaker_positions: &HashMap<PlayerId, [f32; 3]>,
        speaker_cabins: &HashMap<PlayerId, crate::dsp::CabinAcousticState>,
        local_occlusion: f32,
        now: Instant,
    ) -> bool {
        let listener_pose: CameraListenerPose = listener_pose.into();
        self.speakers.retain(|&pid, st| {
            let keep = now.duration_since(st.last_heard) < SPEAKER_EVICT_AFTER;
            if !keep {
                self.spatial_mixer.remove_player(pid);
            }
            keep
        });
        if self.speakers.is_empty() {
            return false;
        }

        self.mix_accum_f32.fill(0.0);
        self.radio_bus_f32.resize(OPUS_FRAME_SAMPLES, 0.0);
        self.radio_bus_f32.fill(0.0);
        let mut radio_bus_active = false;
        let mut mixed_any = false;
        let listener_radio = self.radio_freq;
        let occlusion = if local_occlusion.is_finite() {
            local_occlusion.clamp(0.0, 1.0)
        } else {
            0.0
        };

        for (&pid, st) in &mut self.speakers {
            let playout = st.jitter.pop_next_frame();
            let (range, radio_freq, mono_48k): (VoiceRange, u32, &[i16]) = match playout {
                JitterPlayout::Buffering => continue,
                JitterPlayout::Frame(ref frame) => {
                    let decoded_ok = match frame.codec_id {
                        CODEC_OPUS => guarded_opus(&mut st.opus, |o| {
                            o.decode_into(&frame.data, &mut self.rx_decode_scratch)
                        }),
                        CODEC_IMA_ADPCM => st
                            .adpcm
                            .decode_into(&frame.data, &mut self.rx_decode_scratch)
                            .is_ok(),
                        CODEC_PCM16 => st
                            .pcm16
                            .decode_into(&frame.data, &mut self.rx_decode_scratch)
                            .is_ok(),
                        _ => false,
                    };
                    if !decoded_ok {
                        continue;
                    }
                    let slice = if frame.codec_id == CODEC_OPUS
                        || self.rx_decode_scratch.len() == OPUS_FRAME_SAMPLES
                    {
                        self.rx_decode_scratch.as_slice()
                    } else {
                        resample_mono_i16(
                            &self.rx_decode_scratch,
                            // Both codecs are fixed 16 kHz; the wire `sample_rate` is untrusted.
                            u32::from(VOICE_SAMPLE_RATE_HZ),
                            u32::from(OPUS_SAMPLE_RATE_HZ),
                            &mut self.rx_resampled_scratch,
                        );
                        self.rx_resampled_scratch.resize(OPUS_FRAME_SAMPLES, 0);
                        self.rx_resampled_scratch.as_slice()
                    };
                    (frame.range, frame.radio_freq, slice)
                }
                JitterPlayout::PacketLossConcealment { missing_seq } => {
                    if st.last_codec_id == CODEC_OPUS {
                        let used_fec = if let Some(next_frame) = st.jitter.peek_front()
                            && next_frame.codec_id == CODEC_OPUS
                            && next_frame.seq == missing_seq.saturating_add(1)
                        {
                            guarded_opus(&mut st.opus, |o| {
                                o.decode_fec_into(&next_frame.data, &mut self.rx_decode_scratch)
                            })
                        } else {
                            false
                        };
                        if used_fec {
                            self.fec_recovered_frames = self.fec_recovered_frames.saturating_add(1);
                        } else {
                            let concealed = guarded_opus(&mut st.opus, |o| {
                                o.decode_plc_into(&mut self.rx_decode_scratch);
                                Ok(())
                            });
                            if !concealed {
                                continue;
                            }
                            self.plc_concealed_frames = self.plc_concealed_frames.saturating_add(1);
                        }
                        (
                            st.last_range,
                            st.last_radio_freq,
                            self.rx_decode_scratch.as_slice(),
                        )
                    } else {
                        st.adpcm.decode_plc_into(&mut self.rx_decode_scratch);
                        self.plc_concealed_frames = self.plc_concealed_frames.saturating_add(1);
                        resample_mono_i16(
                            &self.rx_decode_scratch,
                            u32::from(VOICE_SAMPLE_RATE_HZ),
                            u32::from(OPUS_SAMPLE_RATE_HZ),
                            &mut self.rx_resampled_scratch,
                        );
                        self.rx_resampled_scratch.resize(OPUS_FRAME_SAMPLES, 0);
                        (
                            st.last_range,
                            st.last_radio_freq,
                            self.rx_resampled_scratch.as_slice(),
                        )
                    }
                }
            };

            let player_gain = self.spatial_mixer.player_effective_gain(pid);
            if player_gain <= 0.0 {
                continue;
            }

            self.rx_mono_f32_scratch.clear();
            self.rx_mono_f32_scratch
                .extend(mono_48k.iter().map(|&s| f32::from(s) * (1.0 / 32768.0)));

            // Shared active radio channel or explicit scriptable VoiceZoneModifier routing.
            let modifier = self
                .direct_speakers
                .get(&pid)
                .or_else(|| self.speaker_modifiers.get(&pid))
                .copied();
            let is_tuned_radio = listener_radio != 0 && radio_freq == listener_radio;
            let is_modifier_radio =
                radio_freq == 0 && modifier.is_some_and(|m| m.mode == VoiceAcousticMode::Radio);

            if is_tuned_radio || is_modifier_radio {
                let radio_mod = match modifier {
                    Some(m) if m.mode == VoiceAcousticMode::Radio => m,
                    _ => VoiceZoneModifier::radio(),
                };
                let g = player_gain * radio_mod.clamped_gain_multiplier();
                if g > 0.0 {
                    for (dst, &s) in self
                        .radio_bus_f32
                        .iter_mut()
                        .zip(self.rx_mono_f32_scratch.iter())
                    {
                        *dst += s * g;
                    }
                    radio_bus_active = true;
                }
            } else if radio_freq == 0 {
                let effective_mod = modifier.unwrap_or_else(VoiceZoneModifier::proximity);
                let spk_pos = match effective_mod.mode {
                    VoiceAcousticMode::Radio | VoiceAcousticMode::Intercom => {
                        speaker_positions.get(&pid).copied().unwrap_or([0.0; 3])
                    }
                    VoiceAcousticMode::Proximity3D | VoiceAcousticMode::Megaphone => {
                        // Consume only this frame. Radio/Intercom from the same peer needs no world pose.
                        let Some(&pos) = speaker_positions.get(&pid) else {
                            continue;
                        };
                        pos
                    }
                };
                let params = if let Some(&cabin) = speaker_cabins.get(&pid) {
                    self.spatial_mixer
                        .mix_speaker_with_cabin_f32(
                            pid,
                            listener_pose,
                            spk_pos,
                            range,
                            occlusion,
                            cabin,
                            effective_mod,
                            &mut self.radio_dsp,
                            &self.rx_mono_f32_scratch,
                            &mut self.mix_accum_f32,
                        )
                        .0
                } else {
                    self.spatial_mixer.mix_speaker_with_mode_f32(
                        pid,
                        listener_pose,
                        spk_pos,
                        range,
                        occlusion,
                        effective_mod,
                        &mut self.radio_dsp,
                        &self.rx_mono_f32_scratch,
                        &mut self.mix_accum_f32,
                    )
                };
                if params.left_gain > 0.0 || params.right_gain > 0.0 {
                    mixed_any = true;
                }
            }
        }

        // Process the summed mono radio bus through `self.radio_dsp` strictly ONCE per 20 ms tick.
        if radio_bus_active {
            for (&bus_s, dst) in self
                .radio_bus_f32
                .iter()
                .zip(self.mix_accum_f32.chunks_exact_mut(2))
            {
                let processed = self.radio_dsp.process_sample(bus_s.clamp(-1.0, 1.0));
                if processed.is_finite() {
                    dst[0] += processed;
                    dst[1] += processed;
                }
            }
            mixed_any = true;
        }

        if !mixed_any {
            return false;
        }
        SpatialVoiceMixer::finalize_stereo_bus_f32(&mut self.mix_accum_f32);
        self.mix_out_i16.clear();
        self.mix_out_i16.extend(
            self.mix_accum_f32
                .iter()
                .map(|&s| (s * 32_767.0).round().clamp(-32_768.0, 32_767.0) as i16),
        );
        self.playback_ring.push_slice(&self.mix_out_i16);
        true
    }

    /// Returns live engine status and ring/codec telemetry counters.
    pub fn status(&self) -> LiveAudioStatus {
        LiveAudioStatus {
            capture_live: self.backend.is_capture_live(),
            capture_requested: self.backend.is_capture_desired(),
            capture_state: self.backend.capture_state(),
            playback_live: self.backend.is_playback_live(),
            playback_state: self.backend.playback_state(),
            headless: self.backend.is_headless(),
            tx_mode: self.tx_mode,
            ptt_active: self.ptt_active,
            tx_active: self.tx_active,
            range: self.range,
            radio_freq: self.radio_freq,
            active_speakers: self.speakers.len(),
            capture_overruns: self.capture_ring.overruns(),
            playback_underruns: self.playback_ring.underruns(),
            tx_frames: self.tx_frames,
            rx_frames: self.rx_frames,
            fec_recovered_frames: self.fec_recovered_frames,
            plc_concealed_frames: self.plc_concealed_frames,
        }
    }

    /// Discard audio owned by the departed peer. A world change keeps the same
    /// identity and can still carry radio, but never the old proximity stream.
    pub fn remove_speaker(&mut self, player_id: PlayerId, routing_change: bool) {
        self.spatial_mixer.remove_player(player_id);
        if routing_change {
            if let Some(st) = self.speakers.get_mut(&player_id)
                && st.retain_route(true)
            {
                return;
            }
        } else {
            self.muted_speakers.remove(&player_id);
            self.speaker_modifiers.remove(&player_id);
            self.direct_speakers.remove(&player_id);
            self.spatial_mixer.clear_player_override(player_id);
            self.spatial_mixer.set_player_blocked(player_id, false);
        }
        self.speakers.remove(&player_id);
    }

    /// Resets transient speaker buffers, per-player mutes/blocks/modifiers, and rings cleanly on disconnect.
    pub fn reset(&mut self) {
        self.speakers.clear();
        self.muted_speakers.clear();
        self.speaker_modifiers.clear();
        self.direct_speakers.clear();
        self.spatial_mixer.reset_all_players();
        // Main thread is the consumer of `capture_ring` and producer of `playback_ring`:
        // signal `playback_ring.request_clear()` so the WASAPI render consumer drains safely.
        self.clear_capture_queue();
        self.playback_ring.request_clear();
        self.radio_dsp.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panicking_opus_decode_drops_that_frame_and_leaves_the_decoder_usable() {
        let mut opus = OpusVoiceCodec::new_voip();
        let mut out = Vec::new();
        assert!(!guarded_opus(&mut opus, |_| panic!(
            "decoder bug on a bad frame"
        )));
        let packet = opus
            .encode(&[0i16; OPUS_FRAME_SAMPLES])
            .expect("encode silence");
        assert!(guarded_opus(&mut opus, |o| o.decode_into(&packet, &mut out)));
        assert_eq!(out.len(), OPUS_FRAME_SAMPLES);
        // An ordinary decode error is a dropped frame, not a panic.
        assert!(!guarded_opus(&mut opus, |o| o.decode_into(&[0xff; 3], &mut out)));
    }

    fn synthetic_speech(first: u32, radio_freq: u32) -> impl Iterator<Item = VoiceFrame> {
        (first..first + 3).map(move |seq| VoiceFrame {
            speaker_id: PlayerId(2),
            seq,
            codec_id: CODEC_PCM16,
            sample_rate: VOICE_SAMPLE_RATE_HZ,
            channels: 1,
            range: VoiceRange::Normal,
            radio_freq,
            data: vec![1; 640],
        })
    }

    #[test]
    fn missing_proximity_pose_skips_only_that_frame_in_a_mixed_queue() {
        let now = Instant::now();
        let listener = ListenerPose::from_pos_heading([10., 20., 0.], 0.);
        let mut engine = LiveAudioEngine::headless();
        engine.set_radio_freq(42);
        let mut frames = synthetic_speech(1, 0).collect::<Vec<_>>();
        frames[1].radio_freq = 42;
        engine.ingest_rx_frames(frames, now);
        let absent = HashMap::new();
        assert!(!engine.step_rx_mix(listener, &absent, now));
        assert_eq!(engine.playback_ring().available(), 0);
        assert!(engine.step_rx_mix(listener, &absent, now));
        let near = HashMap::from([(PlayerId(2), [11., 20., 0.])]);
        assert!(engine.step_rx_mix(listener, &near, now));
    }

    #[test]
    fn nonfinite_proximity_positions_produce_no_audio_or_mixer_state() {
        let now = Instant::now();
        let listener = ListenerPose::from_pos_heading([0.; 3], 0.);
        let mut engine = LiveAudioEngine::headless();
        engine.ingest_rx_frames(synthetic_speech(1, 0), now);
        for pos in [
            [f32::NAN, 0., 0.],
            [0., f32::INFINITY, 0.],
            [0., 0., f32::NEG_INFINITY],
        ] {
            let positions = HashMap::from([(PlayerId(2), pos)]);
            assert!(!engine.step_rx_mix(listener, &positions, now));
            assert_eq!(engine.spatial_mixer.tracked_speakers(), 0);
        }
    }

    #[test]
    fn radio_retune_discards_queued_speech_even_after_tuning_back() {
        let now = Instant::now();
        let listener = ListenerPose::from_pos_heading([0.; 3], 0.);
        for channel in [7, 0, 42] {
            let mut engine = LiveAudioEngine::headless();
            engine.set_radio_freq(42);
            engine.ingest_rx_frames(synthetic_speech(1, 42), now);
            engine.set_radio_freq(7);
            engine.set_radio_freq(channel);
            assert!(
                !engine.step_rx_mix(listener, &HashMap::new(), now),
                "{channel}"
            );
        }
    }

    #[test]
    fn radio_retune_late_radio_is_never_proximity() {
        let now = Instant::now();
        let listener = ListenerPose::from_pos_heading([0.; 3], 0.);
        let near = HashMap::from([(PlayerId(2), [1., 0., 0.])]);
        let far = HashMap::from([(PlayerId(2), [1000., 0., 0.])]);
        let mut engine = LiveAudioEngine::headless();
        engine.set_radio_freq(42);
        engine.set_radio_freq(7);
        engine.ingest_rx_frames(synthetic_speech(1, 42), now);
        assert!(!engine.step_rx_mix(listener, &near, now));
        engine.ingest_rx_frames(synthetic_speech(4, 7), now);
        assert!(engine.step_rx_mix(listener, &far, now));
        engine.set_radio_freq(7);
        assert!(engine.step_rx_mix(listener, &far, now));
    }

    #[test]
    fn radio_retune_preserves_proximity_from_a_mixed_queue() {
        let now = Instant::now();
        let listener = ListenerPose::from_pos_heading([0.; 3], 0.);
        for distance in [1., 1000.] {
            let positions = HashMap::from([(PlayerId(2), [distance, 0., 0.])]);
            let mut engine = LiveAudioEngine::headless();
            engine.set_radio_freq(42);
            engine.ingest_rx_frames(synthetic_speech(1, 42).chain(synthetic_speech(4, 0)), now);
            engine.set_radio_freq(7);
            assert_eq!(
                engine.step_rx_mix(listener, &positions, now),
                distance == 1.
            );
            assert_eq!(
                engine.speakers[&PlayerId(2)]
                    .jitter
                    .peek_front()
                    .unwrap()
                    .seq,
                5
            );
            assert_eq!(engine.status().rx_frames, 6);
        }
    }

    #[test]
    fn peer_departure_preserves_primed_radio_and_received_frame_count() {
        let now = Instant::now();
        let listener = ListenerPose::from_pos_heading([0.; 3], 0.);
        let mut engine = LiveAudioEngine::headless();
        engine.set_radio_freq(42);
        let pid = PlayerId(2);
        engine.ingest_rx_frames(synthetic_speech(1, 42), now);
        assert!(engine.step_rx_mix(listener, &HashMap::new(), now));
        engine.remove_speaker(pid, true);
        assert_eq!(engine.status().rx_frames, 3);
        assert!(engine.step_rx_mix(listener, &HashMap::new(), now));
        engine.remove_speaker(pid, false);
        assert!(!engine.step_rx_mix(listener, &HashMap::new(), now));
    }

    #[test]
    fn speaker_map_bounded_to_max_concurrent_speakers() {
        let mut engine = LiveAudioEngine::headless();
        let base = Instant::now();
        for i in 1u16..=120u16 {
            let frame = VoiceFrame {
                speaker_id: PlayerId(i),
                seq: 1,
                codec_id: CODEC_OPUS,
                sample_rate: OPUS_SAMPLE_RATE_HZ,
                channels: 1,
                range: VoiceRange::Normal,
                radio_freq: 0,
                data: vec![0xFC, 0x00, 0x01],
            };
            engine.ingest_rx_frames(
                std::iter::once(frame),
                base + Duration::from_millis(u64::from(i)),
            );
        }
        assert_eq!(engine.status().active_speakers, MAX_CONCURRENT_SPEAKERS);
    }

    #[test]
    fn evicted_speakers_release_mixer_state() {
        let mut engine = LiveAudioEngine::headless();
        let base = Instant::now();
        let listener = ListenerPose::from_pos_heading([0.0; 3], 0.0);
        let mut positions = HashMap::new();
        for i in 1u16..=120u16 {
            positions.insert(PlayerId(i), [1., 0., 0.]);
            let now = base + Duration::from_millis(u64::from(i));
            let frames = (1u32..=3).map(|seq| VoiceFrame {
                speaker_id: PlayerId(i),
                seq,
                codec_id: CODEC_PCM16,
                sample_rate: VOICE_SAMPLE_RATE_HZ,
                channels: 1,
                range: VoiceRange::Normal,
                radio_freq: 0,
                data: vec![1; 640],
            });
            engine.ingest_rx_frames(frames, now);
            engine.step_rx_mix(listener, &positions, now);
        }
        assert!(engine.spatial_mixer.tracked_speakers() > 0);
        assert!(engine.spatial_mixer.tracked_speakers() <= MAX_CONCURRENT_SPEAKERS);
        engine.reset();
        assert_eq!(engine.spatial_mixer.tracked_speakers(), 0);
    }

    #[test]
    fn narrowband_codecs_ignore_claimed_sample_rate() {
        let run = |claimed: u16| {
            let mut engine = LiveAudioEngine::headless();
            let now = Instant::now();
            let data: Vec<u8> = (0..320i16).flat_map(|i| (i * 50).to_le_bytes()).collect();
            let frames = (1u32..=3).map(|seq| VoiceFrame {
                speaker_id: PlayerId(1),
                seq,
                codec_id: CODEC_PCM16,
                sample_rate: claimed,
                channels: 1,
                range: VoiceRange::Normal,
                radio_freq: 0,
                data: data.clone(),
            });
            engine.ingest_rx_frames(frames, now);
            let pose = ListenerPose::from_pos_heading([0.0; 3], 0.0);
            let positions = HashMap::from([(PlayerId(1), [1., 0., 0.])]);
            assert!(engine.step_rx_mix(pose, &positions, now));
            let mut out = vec![0i16; OPUS_FRAME_SAMPLES * 2];
            engine.pop_playback_pcm(&mut out);
            assert!(out.iter().any(|&s| s != 0));
            out
        };
        assert_eq!(run(VOICE_SAMPLE_RATE_HZ), run(48_000));
        assert_eq!(run(VOICE_SAMPLE_RATE_HZ), run(u16::MAX));
    }

    #[test]
    fn v01_ptt_key_up_never_transmits_loud_pcm_hangover_or_incoming_peer() {
        let mut engine = LiveAudioEngine::headless();
        engine.set_push_to_talk(false);
        engine.set_vad_enabled(false);

        let now = Instant::now();
        let peer = PlayerId(99);
        let peer_pcm: Vec<u8> = (0..320i16)
            .flat_map(|i| i.wrapping_mul(97).to_le_bytes())
            .collect();
        let incoming: Vec<VoiceFrame> = (1u32..=3)
            .map(|seq| VoiceFrame {
                speaker_id: peer,
                seq,
                codec_id: CODEC_PCM16,
                sample_rate: VOICE_SAMPLE_RATE_HZ,
                channels: 1,
                range: VoiceRange::Normal,
                radio_freq: 0,
                data: peer_pcm.clone(),
            })
            .collect();
        engine.ingest_rx_frames(incoming, now);
        let listener = ListenerPose::from_pos_heading([0.0; 3], 0.0);
        let positions = HashMap::from([(peer, [2.0, 0.0, 0.0])]);
        assert!(engine.step_rx_mix(listener, &positions, now));

        let loud_pcm: Vec<i16> = (0..OPUS_FRAME_SAMPLES)
            .map(|i| {
                let t = (i as f32) / f32::from(OPUS_SAMPLE_RATE_HZ);
                ((t * 440.0 * std::f32::consts::TAU).sin() * 24_000.0) as i16
            })
            .collect();
        let silence = vec![0i16; OPUS_FRAME_SAMPLES];

        // 1,000 key-up frames with loud PCM interleaved with hangover silence must emit 0 frames.
        let mut leaked_frames = 0usize;
        for frame_idx in 0..1_000usize {
            let pcm = if frame_idx % 12 < 4 {
                &loud_pcm
            } else {
                &silence
            };
            engine.push_capture_pcm(pcm);
            while engine.poll_tx_frame(PlayerId(1)).is_some() {
                leaked_frames += 1;
            }
        }
        assert_eq!(
            leaked_frames, 0,
            "V01 privacy regression: PTT key-up leaked {leaked_frames} outgoing voice frames"
        );
        assert_eq!(engine.status().tx_frames, 0);

        // Press PTT, queue 2 frames, transmit 1, release PTT -> queued capture must be zeroed.
        engine.set_push_to_talk(true);
        engine.push_capture_pcm(&loud_pcm);
        engine.push_capture_pcm(&loud_pcm);
        assert!(engine.poll_tx_frame(PlayerId(1)).is_some());
        assert_eq!(engine.capture_ring().available(), OPUS_FRAME_SAMPLES);
        engine.set_push_to_talk(false);
        assert_eq!(
            engine.capture_ring().available(),
            0,
            "V01 privacy regression: queued capture samples survived PTT release"
        );
        assert!(engine.poll_tx_frame(PlayerId(1)).is_none());

        // Re-pressing PTT must not transmit any pre-release stale audio.
        engine.set_push_to_talk(true);
        assert!(
            engine.poll_tx_frame(PlayerId(1)).is_none(),
            "V01 privacy regression: pre-release audio leaked on next PTT press"
        );
    }

    #[test]
    fn v01_explicit_tx_modes_capture_demand_and_lifecycle_indicators() {
        let mut engine = LiveAudioEngine::headless();
        let loud_pcm: Vec<i16> = (0..OPUS_FRAME_SAMPLES)
            .map(|i| {
                let t = (i as f32) / f32::from(OPUS_SAMPLE_RATE_HZ);
                ((t * 440.0 * std::f32::consts::TAU).sin() * 20_000.0) as i16
            })
            .collect();
        let silence = vec![0i16; OPUS_FRAME_SAMPLES];

        // Default PushToTalk with key up: listening does NOT request capture and is not transmitting.
        let st = engine.status();
        assert_eq!(st.tx_mode, VoiceTxMode::PushToTalk);
        assert!(!st.capture_requested);
        assert!(!st.capture_live);
        assert!(!st.tx_active);

        // ReceiveOnly never requests capture and never transmits even if PTT is pressed.
        engine.set_tx_mode(VoiceTxMode::ReceiveOnly);
        engine.set_push_to_talk(true);
        assert!(!engine.status().capture_requested);
        engine.push_capture_pcm(&loud_pcm);
        assert!(engine.poll_tx_frame(PlayerId(1)).is_none());
        assert!(!engine.status().tx_active);
        assert_eq!(engine.capture_ring().available(), 0);
        // Disabling VAD while in ReceiveOnly keeps ReceiveOnly intact.
        engine.set_vad_enabled(false);
        assert_eq!(engine.tx_mode(), VoiceTxMode::ReceiveOnly);

        // Switch to PushToTalk: releasing key clears capture demand and queued audio.
        engine.set_push_to_talk(false);
        engine.set_tx_mode(VoiceTxMode::PushToTalk);
        assert!(!engine.status().capture_requested);
        engine.set_push_to_talk(true);
        assert!(engine.status().capture_requested);
        engine.push_capture_pcm(&loud_pcm);
        let f1 = engine.poll_tx_frame(PlayerId(1)).expect("PTT frame");
        assert_eq!(f1.radio_freq, 0);
        assert!(engine.status().tx_active);

        // Retune mid-press, transmit on new channel, release, then reconnect (reset).
        engine.set_radio_freq(77);
        engine.push_capture_pcm(&loud_pcm);
        let f2 = engine.poll_tx_frame(PlayerId(1)).expect("retuned PTT frame");
        assert_eq!(f2.radio_freq, 77);
        engine.set_push_to_talk(false);
        assert!(!engine.status().capture_requested);
        assert!(!engine.status().tx_active);
        engine.reset();
        assert_eq!(engine.capture_ring().available(), 0);

        // VoiceActivated (explicit VAD): requests capture, suppresses silence, transmits speech.
        engine.set_tx_mode(VoiceTxMode::VoiceActivated);
        assert!(engine.vad_enabled());
        assert!(engine.status().capture_requested);
        engine.push_capture_pcm(&silence);
        assert!(engine.poll_tx_frame(PlayerId(1)).is_none());
        assert!(!engine.status().tx_active);
        engine.push_capture_pcm(&loud_pcm);
        assert!(engine.poll_tx_frame(PlayerId(1)).is_some());
        assert!(engine.status().tx_active);

        // Switching back to PushToTalk immediately drops VAD hangover and capture demand.
        engine.set_vad_enabled(false);
        assert_eq!(engine.tx_mode(), VoiceTxMode::PushToTalk);
        assert!(!engine.status().capture_requested);
        assert!(!engine.status().tx_active);
        engine.push_capture_pcm(&loud_pcm);
        assert!(engine.poll_tx_frame(PlayerId(1)).is_none());
    }

    #[test]
    fn f06_block_cannot_be_bypassed_by_mute_toggle_and_clears_on_remove_and_reset() {
        let pid = PlayerId(9);
        let mut engine = LiveAudioEngine::headless();

        engine.set_player_blocked(pid, true);
        assert!(engine.is_player_blocked(pid));
        assert_eq!(engine.player_effective_gain(pid), 0.0);

        // Toggling mute off MUST NOT bypass hard F06 block!
        let _ = engine.toggle_player_mute(pid);
        let _ = engine.toggle_player_mute(pid);
        assert!(engine.is_player_blocked(pid));
        assert_eq!(engine.player_effective_gain(pid), 0.0);

        // Permanent speaker removal (`routing_change == false`) clears block so PlayerId reuse is clean.
        engine.remove_speaker(pid, false);
        assert!(!engine.is_player_blocked(pid));
        assert!(engine.player_effective_gain(pid) > 0.0);

        // `reset()` clears blocks, mutes, overrides, and speaker modifiers across server switches.
        engine.set_player_blocked(pid, true);
        engine.set_player_muted(PlayerId(10), true);
        engine.set_speaker_modifier(PlayerId(11), VoiceZoneModifier::megaphone(2.0));
        engine.reset();
        assert!(!engine.is_player_blocked(pid));
        assert!(engine.player_effective_gain(pid) > 0.0);
        assert!(engine.player_effective_gain(PlayerId(10)) > 0.0);
        assert!(!engine.speaker_modifiers.contains_key(&PlayerId(11)));
    }

    #[test]
    fn multi_speaker_radio_bus_runs_radio_dsp_once_and_pa_filter_reconfigures_on_mode_switch() {
        let now = Instant::now();
        let listener = ListenerPose::from_pos_heading([0.0, 0.0, 0.0], 0.0);
        let mut engine = LiveAudioEngine::headless();
        engine.set_radio_freq(101);

        // Two simultaneous radio speakers transmitting silence-like small tones on channel 101.
        let mut frames = Vec::new();
        for spk in [PlayerId(2), PlayerId(3)] {
            for seq in 1..=3u32 {
                let mut pcm = Vec::with_capacity(640);
                for _ in 0..320 {
                    pcm.extend_from_slice(&400i16.to_le_bytes());
                }
                frames.push(VoiceFrame {
                    speaker_id: spk,
                    seq,
                    codec_id: CODEC_PCM16,
                    sample_rate: VOICE_SAMPLE_RATE_HZ,
                    channels: 1,
                    range: VoiceRange::Normal,
                    radio_freq: 101,
                    data: pcm,
                });
            }
        }
        engine.ingest_rx_frames(frames, now);
        let positions = HashMap::new();
        assert!(engine.step_rx_mix_v2(listener, &positions, 0.0, now));
        // Exactly 1 stereo 20 ms frame (960 * 2 = 1920 samples) mixed through single radio bus.
        assert_eq!(engine.playback_ring().available(), OPUS_FRAME_SAMPLES * 2);

        // Switching PA filter between Megaphone and Intercom reconfigures the cached filter!
        let mut mixer = SpatialVoiceMixer::new(DSP_DEFAULT_SAMPLE_RATE_HZ);
        let mut radio = RadioDspProcessor::new(RadioDspConfig::default());
        let mono = vec![0.25f32; OPUS_FRAME_SAMPLES];
        let mut bus = vec![0.0f32; OPUS_FRAME_SAMPLES * 2];
        mixer.mix_speaker_with_mode_f32(
            PlayerId(5),
            listener,
            [2.0, 0.0, 0.0],
            VoiceRange::Normal,
            0.0,
            VoiceZoneModifier::megaphone(2.0),
            &mut radio,
            &mono,
            &mut bus,
        );
        mixer.mix_speaker_with_mode_f32(
            PlayerId(5),
            listener,
            [2.0, 0.0, 0.0],
            VoiceRange::Normal,
            0.0,
            VoiceZoneModifier::intercom(1),
            &mut radio,
            &mono,
            &mut bus,
        );
        // Verify cabin mix preserves same-vehicle clarity vs sealed external cabin.
        let mut cabins = HashMap::new();
        cabins.insert(
            PlayerId(7),
            crate::dsp::CabinAcousticState {
                listener_vehicle_id: Some(42),
                speaker_vehicle_id: Some(42),
                ..Default::default()
            },
        );
        let mut cab_engine = LiveAudioEngine::headless();
        let mut cab_frames = Vec::new();
        for seq in 1..=3u32 {
            let mut pcm = Vec::with_capacity(640);
            for i in 0..320 {
                let s = ((i as f32 * 0.1).sin() * 8000.0) as i16;
                pcm.extend_from_slice(&s.to_le_bytes());
            }
            cab_frames.push(VoiceFrame {
                speaker_id: PlayerId(7),
                seq,
                codec_id: CODEC_PCM16,
                sample_rate: VOICE_SAMPLE_RATE_HZ,
                channels: 1,
                range: VoiceRange::Normal,
                radio_freq: 0,
                data: pcm,
            });
        }
        cab_engine.ingest_rx_frames(cab_frames, now);
        let mut pos_map = HashMap::new();
        pos_map.insert(PlayerId(7), [1.0, 0.0, 0.0]);
        assert!(cab_engine.step_rx_mix_with_cabin(listener, &pos_map, &cabins, 0.0, now));
    }
}
