use crate::config::DspSettings;
use opus1::{
    Application, Bandwidth, Bitrate, Channels, ForcedMode, InbandFec, OpusDecoder, OpusEncoder,
    SampleRate, Signal,
};
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};
use std::f32::consts::{PI, TAU};
use std::num::NonZeroU32;

pub const SAMPLE_RATE: u32 = 48_000;
pub const FRAME_SAMPLES: usize = 960; // 20 ms at 48 kHz
pub const TELEMETRY_HISTORY: usize = 64;

const MAX_PACKET_BYTES: usize = 512;
const QUEUE_SLOTS: usize = 8;
const PLAYOUT_DEADLINE_MS: f32 = 40.0; // Tight 2-frame playout horizon; late packets drop cleanly
const PLAYOUT_SLOTS: usize = 2;
const DECLICK_SAMPLES: usize = 96; // 2 ms C0-continuous step decay on transitions
const MAX_PLC_FULL_FRAMES: u32 = 3; // 60 ms full Opus PLC before fast NetEQ fade-out

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FrameOutcome {
    #[default]
    Clean,
    Delivered,
    Concealed,
    Dropped,
}

#[derive(Debug, Clone, Copy)]
pub struct TelemetrySnapshot {
    pub input_db: f32,
    pub output_db: f32,
    pub effective_loss_pct: f32,
    pub bitrate_kbps: f32,
    pub bandwidth_label: &'static str,
    pub recent_frames: [FrameOutcome; TELEMETRY_HISTORY],
    pub recent_head: usize,
    pub total_frames: u64,
    pub dropped_frames: u64,
    pub enabled: bool,
}

impl Default for TelemetrySnapshot {
    fn default() -> Self {
        Self {
            input_db: -60.0,
            output_db: -60.0,
            effective_loss_pct: 0.0,
            bitrate_kbps: 0.0,
            bandwidth_label: "48 kHz Direct",
            recent_frames: [FrameOutcome::Clean; TELEMETRY_HISTORY],
            recent_head: 0,
            total_frames: 0,
            dropped_frames: 0,
            enabled: false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn highpass(freq_hz: f32, q: f32) -> Self {
        let w0 = TAU * freq_hz / SAMPLE_RATE as f32;
        let alpha = w0.sin() / (2.0 * q);
        let c = w0.cos();
        let inv_a0 = 1.0 / (1.0 + alpha);
        Self {
            b0: (1.0 + c) * 0.5 * inv_a0,
            b1: -(1.0 + c) * inv_a0,
            b2: (1.0 + c) * 0.5 * inv_a0,
            a1: -2.0 * c * inv_a0,
            a2: (1.0 - alpha) * inv_a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn lowpass(freq_hz: f32, q: f32) -> Self {
        let w0 = TAU * freq_hz / SAMPLE_RATE as f32;
        let alpha = w0.sin() / (2.0 * q);
        let c = w0.cos();
        let inv_a0 = 1.0 / (1.0 + alpha);
        Self {
            b0: (1.0 - c) * 0.5 * inv_a0,
            b1: (1.0 - c) * inv_a0,
            b2: (1.0 - c) * 0.5 * inv_a0,
            a1: -2.0 * c * inv_a0,
            a2: (1.0 - alpha) * inv_a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn bandpass(freq_hz: f32, q: f32) -> Self {
        let w0 = TAU * freq_hz / SAMPLE_RATE as f32;
        let alpha = w0.sin() / (2.0 * q);
        let c = w0.cos();
        let inv_a0 = 1.0 / (1.0 + alpha);
        Self {
            b0: alpha * inv_a0,
            b1: 0.0,
            b2: -alpha * inv_a0,
            a1: -2.0 * c * inv_a0,
            a2: (1.0 - alpha) * inv_a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn peaking(freq_hz: f32, q: f32, gain_db: f32) -> Self {
        let a = 10.0_f32.powf(gain_db / 40.0);
        let w0 = TAU * freq_hz / SAMPLE_RATE as f32;
        let alpha = w0.sin() / (2.0 * q);
        let c = w0.cos();
        let inv_a0 = 1.0 / (1.0 + alpha / a);
        Self {
            b0: (1.0 + alpha * a) * inv_a0,
            b1: -2.0 * c * inv_a0,
            b2: (1.0 - alpha * a) * inv_a0,
            a1: -2.0 * c * inv_a0,
            a2: (1.0 - alpha / a) * inv_a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }
}

/// Slow AR(1) congestion wave (0.6-3.5 s breathing) so bad Wi-Fi fluctuates naturally
/// between brief readable moments and sudden choking bursts.
#[derive(Debug, Clone, Copy)]
struct CongestionWave {
    level: f32, // centered ~1.0, clamped to [0.35, 1.85]
}

impl CongestionWave {
    fn new() -> Self {
        Self { level: 1.0 }
    }

    fn reset(&mut self) {
        self.level = 1.0;
    }

    fn next_multiplier(&mut self, burstiness_pct: f32, rng: &mut SmallRng) -> f32 {
        let depth = 0.25 + 0.75 * (burstiness_pct / 100.0).clamp(0.0, 1.0);
        let noise = (rng.random::<f32>() + rng.random::<f32>() - 1.0) * 0.28 * depth;
        // Mean-revert toward 1.0 with ~1.4 s correlation time at 50 Hz frame rate
        self.level = (self.level * 0.96 + 1.0 * 0.04 + noise).clamp(0.35, 1.85);
        self.level
    }
}

#[derive(Debug, Clone, Copy)]
struct GilbertElliott {
    in_bad_state: bool,
}

impl GilbertElliott {
    fn new() -> Self {
        Self { in_bad_state: false }
    }

    fn reset(&mut self) {
        self.in_bad_state = false;
    }

    fn next_is_lost(&mut self, loss_pct: f32, burstiness_pct: f32, rng: &mut SmallRng) -> bool {
        let p_loss = (loss_pct / 100.0).clamp(0.0, 0.72);
        if p_loss <= 0.0001 {
            self.in_bad_state = false;
            return false;
        }
        let burst_norm = (burstiness_pct / 100.0).clamp(0.0, 1.0);
        let mean_burst = 1.0 + 9.0 * burst_norm * burst_norm;
        let r_bad_to_good = (1.0 / mean_burst).clamp(0.05, 1.0);
        let p_good_to_bad = ((p_loss * r_bad_to_good) / (1.0 - p_loss)).clamp(0.0, 1.0);

        let u: f32 = rng.random();
        if self.in_bad_state {
            if u < r_bad_to_good {
                self.in_bad_state = false;
            }
        } else if u < p_good_to_bad {
            self.in_bad_state = true;
        }
        self.in_bad_state
    }
}

#[derive(Debug, Clone, Copy)]
struct StrictDropJitter {
    congestion_ema: f32,
    stall_frames_left: u8,
}

impl StrictDropJitter {
    fn new() -> Self {
        Self {
            congestion_ema: 0.0,
            stall_frames_left: 0,
        }
    }

    fn reset(&mut self) {
        self.congestion_ema = 0.0;
        self.stall_frames_left = 0;
    }

    /// Models bursty UDP delay variance and micro-stalls distinct from Gilbert-Elliott RF loss.
    fn misses_deadline(&mut self, jitter_ms: f32, wave: f32, rng: &mut SmallRng) -> bool {
        if jitter_ms <= 0.5 {
            self.congestion_ema = 0.0;
            self.stall_frames_left = 0;
            return false;
        }
        let scaled = jitter_ms * (0.75 + 0.25 * wave);
        if self.stall_frames_left > 0 {
            self.stall_frames_left -= 1;
            return true;
        }
        let u: f32 = rng.random::<f32>().clamp(1e-5, 1.0 - 1e-6);
        let spike_p = (scaled / 1400.0).clamp(0.0, 0.14);
        if rng.random::<f32>() < spike_p {
            // Brief 1-2 frame UDP bufferbloat stall
            self.stall_frames_left = u8::from(rng.random::<f32>() < 0.35);
            self.congestion_ema = scaled * 0.55;
            return true;
        }
        let raw_delay = (-u.ln()).min(3.0) * (scaled * 0.19);
        self.congestion_ema = 0.55 * self.congestion_ema + 0.45 * raw_delay;
        let arrival_delay_ms = 0.65 * raw_delay + 0.35 * self.congestion_ema;
        arrival_delay_ms > PLAYOUT_DEADLINE_MS
    }
}

/// Realistic unshielded-3.5mm / cheap-Realtek analog noise floor synthesizer:
/// asymmetric 60 Hz mains ground-loop rectified buzzer, pink preamp hiss (+30 dB mic boost),
/// subtly drifting PSU/USB EMI flutter, loose-jack micro-crackles, cheap-electret voicing,
/// and Discord-style AGC pumping (buzz surges in speech pauses and ducks under loud voice).
#[derive(Debug, Clone, Copy)]
struct AnalogBuzzGen {
    phase_mains: f32,
    post_phase_mains: f32,
    phase_usb: f32,
    drift_phase: f32,
    mains_freq_drift: f32,
    emi_walk: f32,
    // Paul Kellet pink noise state
    pk0: f32,
    pk1: f32,
    pk2: f32,
    // Pre-Opus & post-Opus shaping filters
    buzz_hp: Biquad,
    buzz_lp: Biquad,
    buzz_nasal: Biquad,
    post_hp: Biquad,
    post_lp: Biquad,
    post_nasal: Biquad,
    emi_bp: Biquad,
    voice_hp: Biquad,
    voice_nasal: Biquad,
    crackle_bp: Biquad,
    crackle_amp: f32,
    // Envelopes
    voice_env: f32,
    agc_gain: f32,
    post_env: f32,
}

impl AnalogBuzzGen {
    fn new() -> Self {
        Self {
            phase_mains: 0.0,
            post_phase_mains: 0.0,
            phase_usb: 0.0,
            drift_phase: 0.0,
            mains_freq_drift: 0.0,
            emi_walk: 0.5,
            pk0: 0.0,
            pk1: 0.0,
            pk2: 0.0,
            buzz_hp: Biquad::highpass(160.0, 0.707),
            buzz_lp: Biquad::lowpass(3600.0, 0.75),
            buzz_nasal: Biquad::peaking(2350.0, 1.8, 5.5),
            post_hp: Biquad::highpass(210.0, 0.707),
            post_lp: Biquad::lowpass(4600.0, 0.707),
            post_nasal: Biquad::peaking(2100.0, 1.5, 4.0),
            emi_bp: Biquad::bandpass(1040.0, 5.5),
            voice_hp: Biquad::highpass(125.0, 0.707),
            voice_nasal: Biquad::peaking(2600.0, 1.4, 4.5),
            crackle_bp: Biquad::bandpass(2150.0, 2.2),
            crackle_amp: 0.0,
            voice_env: 0.0,
            agc_gain: 1.0,
            post_env: 0.0,
        }
    }

    fn reset(&mut self) {
        self.pk0 = 0.0;
        self.pk1 = 0.0;
        self.pk2 = 0.0;
        self.buzz_hp.reset();
        self.buzz_lp.reset();
        self.buzz_nasal.reset();
        self.post_hp.reset();
        self.post_lp.reset();
        self.post_nasal.reset();
        self.emi_bp.reset();
        self.voice_hp.reset();
        self.voice_nasal.reset();
        self.crackle_bp.reset();
        self.crackle_amp = 0.0;
        self.voice_env = 0.0;
        self.agc_gain = 1.0;
        self.post_env = 0.0;
    }

    #[inline]
    fn next_pink(&mut self, rng: &mut SmallRng) -> f32 {
        let white = rng.random::<f32>() * 2.0 - 1.0;
        self.pk0 = 0.997 * self.pk0 + white * 0.029;
        self.pk1 = 0.985 * self.pk1 + white * 0.032;
        self.pk2 = 0.950 * self.pk2 + white * 0.048;
        (self.pk0 + self.pk1 + self.pk2 + white * 0.16) * 2.2
    }

    #[inline]
    fn next_raw_analog(&mut self, norm: f32, rng: &mut SmallRng) -> f32 {
        let sr = SAMPLE_RATE as f32;
        // Subtle mains frequency wander (±0.15 Hz) so harmonics never lock dead-static
        let mains_hz = 60.0 + self.mains_freq_drift;
        let d_mains = TAU * mains_hz / sr;
        let raw_ac = self.phase_mains.sin();
        // Half-wave/diode-rectified asymmetric pulse generates dense 60/120/180/... harmonics
        let diode = (raw_ac.abs() - 0.62).max(0.0);
        let spike = diode * diode * 6.5;
        let asym_hum = raw_ac * 0.22 + (raw_ac * raw_ac * raw_ac) * 0.18 + (spike - 0.20) * 0.85;
        self.phase_mains = (self.phase_mains + d_mains) % TAU;

        // Slightly dithered USB/PSU coil-whine pulse (not a clean pure sine)
        let usb_hz = 1000.0 + 18.0 * self.drift_phase.sin() + (self.emi_walk - 0.5) * 26.0;
        let d_usb = TAU * usb_hz / sr;
        let usb_sq = if self.phase_usb < PI * 0.22 { 1.0 } else { -0.25 };
        let usb_emi = self.emi_bp.process(usb_sq) * (0.14 + 0.22 * self.emi_walk);
        self.phase_usb = (self.phase_usb + d_usb) % TAU;

        // Cheap Realtek +30 dB mic-boost thermal hiss (pink noise, not digital white sparkle)
        let hiss = self.next_pink(rng) * 0.28;

        // Loose 3.5 mm jack / dirty cable micro-crackle (rare band-limited impulses)
        let pop_prob = 0.00001 + 0.00012 * norm * norm;
        if rng.random::<f32>() < pop_prob {
            let sign = if rng.random::<f32>() < 0.5 { -1.0 } else { 1.0 };
            self.crackle_amp = sign * (0.28 + rng.random::<f32>() * 0.55);
        }
        let crackle = self.crackle_bp.process(self.crackle_amp);
        self.crackle_amp *= 0.92;

        self.drift_phase = (self.drift_phase + TAU * 0.37 / sr) % TAU;
        asym_hum * 0.46 + hiss + usb_emi + crackle * 0.55
    }

    /// Applies cheap-electret mic voicing, soft preamp saturation, and injects dominant
    /// pre-Opus ground-loop buzz + preamp hiss so Opus genuinely chokes and warbles around it.
    fn process_pre_opus(
        &mut self,
        src: &[f32; FRAME_SAMPLES],
        dest: &mut [f32; FRAME_SAMPLES],
        buzz_pct: f32,
        rng: &mut SmallRng,
    ) {
        if buzz_pct <= 0.1 {
            dest.copy_from_slice(src);
            return;
        }
        let norm = (buzz_pct / 100.0).clamp(0.0, 1.0);
        // Per-frame organic cable/CPU-load wander
        self.mains_freq_drift =
            (self.mains_freq_drift * 0.92 + (rng.random::<f32>() - 0.5) * 0.06).clamp(-0.18, 0.18);
        self.emi_walk = (self.emi_walk * 0.90 + rng.random::<f32>() * 0.10).clamp(0.15, 1.0);

        let buzz_gain = 0.088 * norm.powf(1.25);
        let drive = 1.0 + 1.15 * norm;
        let voice_blend = (norm * 1.1).min(0.82);

        for i in 0..FRAME_SAMPLES {
            let dry = src[i];
            let abs_s = dry.abs();
            // Fast attack (~10 ms), slow release (~320 ms) speech envelope for AGC pumping
            let env_coeff = if abs_s > self.voice_env { 0.0021 } else { 0.000065 };
            self.voice_env += (abs_s - self.voice_env) * env_coeff;

            // Background noise surges up (+4.3 dB) in speech pauses, ducks subtly under loud speech
            let target_agc = if self.voice_env > 0.06 {
                0.68
            } else {
                1.0 + 0.65 * (1.0 - (self.voice_env / 0.06)).clamp(0.0, 1.0)
            };
            let agc_coeff = if target_agc < self.agc_gain { 0.0014 } else { 0.00009 };
            self.agc_gain += (target_agc - self.agc_gain) * agc_coeff;

            // Cheap headset voicing (thin lows + slight nasal 2.6 kHz bump + subtle preamp clip)
            let hp = self.voice_hp.process(dry);
            let nasal = self.voice_nasal.process(hp);
            let sat = ((nasal * drive) + 0.03 * norm * nasal * nasal).tanh() / drive.tanh().max(0.5);
            let voiced = dry * (1.0 - voice_blend) + sat * voice_blend;

            let raw = self.next_raw_analog(norm, rng);
            let shaped = self.buzz_nasal.process(self.buzz_lp.process(self.buzz_hp.process(raw)));
            dest[i] = (voiced + shaped * buzz_gain * self.agc_gain).clamp(-0.98, 0.98);
        }
    }

    /// Injects subtle band-limited post-Opus analog ground-loop + hiss floor (~22% share)
    /// so narrowband 6-8 kbps Opus still carries authentic cheap-mic electrical grit.
    fn mix_post_opus(
        &mut self,
        output: &mut [f32; FRAME_SAMPLES],
        buzz_pct: f32,
        target_active: f32,
        rng: &mut SmallRng,
    ) {
        let norm = (buzz_pct / 100.0).clamp(0.0, 1.0);
        let target_gain = if norm <= 0.001 {
            0.0
        } else {
            0.038 * norm.powf(1.3) * target_active
        };
        let alpha = 0.015_f32;
        let d_mains = TAU * (60.0 + self.mains_freq_drift) / SAMPLE_RATE as f32;

        for sample in output.iter_mut() {
            self.post_env += (target_gain - self.post_env) * alpha;
            if self.post_env > 1e-5 {
                let white = rng.random::<f32>() * 2.0 - 1.0;
                // Secondary band-limited hiss + harmonic buzz residue (zero pure HF sine tones)
                let diode_res = (self.post_phase_mains.sin().abs() - 0.58).max(0.0) * 1.4;
                let analog = self.post_nasal.process(
                    self.post_lp
                        .process(self.post_hp.process(diode_res * 0.48 + white * 0.22)),
                );
                *sample += analog * self.post_env * self.agc_gain.min(1.45);
            }
            self.post_phase_mains = (self.post_phase_mains + d_mains) % TAU;
        }
    }
}

#[derive(Clone, Copy)]
struct QueuedPacket {
    occupied: bool,
    playout_seq: u64,
    len: u16,
    data: [u8; MAX_PACKET_BYTES],
}

impl Default for QueuedPacket {
    fn default() -> Self {
        Self {
            occupied: false,
            playout_seq: 0,
            len: 0,
            data: [0u8; MAX_PACKET_BYTES],
        }
    }
}

pub struct VoipLagEngine {
    encoder: OpusEncoder,
    decoder: OpusDecoder,
    packet_buf: [u8; MAX_PACKET_BYTES],
    pre_buf: [f32; FRAME_SAMPLES],
    playout_slots: [QueuedPacket; QUEUE_SLOTS],
    slot_jitter_miss: [bool; QUEUE_SLOTS],
    congestion: CongestionWave,
    loss_model: GilbertElliott,
    jitter_model: StrictDropJitter,
    buzz_gen: AnalogBuzzGen,
    rng: SmallRng,
    frame_seq: u64,
    consecutive_losses: u32,
    was_enabled: bool,
    was_jitter_active: bool,
    last_bitrate_bps: u32,
    last_bandwidth: Bandwidth,
    last_forced_silk: bool,
    dyn_bitrate_scale: f32,
    declick_pending: bool,
    last_output_sample: f32,
    telemetry: TelemetrySnapshot,
    window_outcomes: [bool; 50],
    window_idx: usize,
    window_filled: usize,
}

impl VoipLagEngine {
    pub fn new(seed: u64) -> Result<Self, opus1::Error> {
        let mut encoder = OpusEncoder::new(SampleRate::Hz48000, Channels::Mono, Application::Voip)?;
        encoder.set_signal(Signal::Voice);
        encoder.set_vbr(true);
        encoder.set_vbr_constraint(true);
        let _ = encoder.set_complexity(5);
        encoder.set_inband_fec(InbandFec::Off);
        let _ = encoder.set_packet_loss_perc(0);
        encoder.set_dtx(false);

        let decoder = OpusDecoder::new(SampleRate::Hz48000, Channels::Mono)?;

        let mut engine = Self {
            encoder,
            decoder,
            packet_buf: [0u8; MAX_PACKET_BYTES],
            pre_buf: [0.0; FRAME_SAMPLES],
            playout_slots: [QueuedPacket::default(); QUEUE_SLOTS],
            slot_jitter_miss: [false; QUEUE_SLOTS],
            congestion: CongestionWave::new(),
            loss_model: GilbertElliott::new(),
            jitter_model: StrictDropJitter::new(),
            buzz_gen: AnalogBuzzGen::new(),
            rng: SmallRng::seed_from_u64(seed),
            frame_seq: 0,
            consecutive_losses: 0,
            was_enabled: false,
            was_jitter_active: false,
            last_bitrate_bps: 0,
            last_bandwidth: Bandwidth::Fullband,
            last_forced_silk: false,
            dyn_bitrate_scale: 1.0,
            declick_pending: false,
            last_output_sample: 0.0,
            telemetry: TelemetrySnapshot::default(),
            window_outcomes: [false; 50],
            window_idx: 0,
            window_filled: 0,
        };
        engine.apply_codec_settings(DspSettings::default().bitrate_kbps);
        Ok(engine)
    }

    pub fn telemetry(&self) -> TelemetrySnapshot {
        self.telemetry
    }

    pub fn reset_stream(&mut self) {
        self.encoder.reset_state();
        self.decoder.reset_state();
        for slot in &mut self.playout_slots {
            slot.occupied = false;
        }
        self.slot_jitter_miss = [false; QUEUE_SLOTS];
        self.congestion.reset();
        self.loss_model.reset();
        self.jitter_model.reset();
        self.buzz_gen.reset();
        self.consecutive_losses = 0;
        self.dyn_bitrate_scale = 1.0;
        self.was_jitter_active = false;
        self.frame_seq = 0;
    }

    fn apply_codec_settings(&mut self, effective_kbps: f32) {
        let clamped_kbps = effective_kbps.clamp(6.0, 32.0);
        let target_bps = ((clamped_kbps * 1000.0).round() as u32).clamp(6_000, 32_000);
        let target_bw = bandwidth_for_bitrate(clamped_kbps);
        let force_silk = clamped_kbps <= 18.0;

        if force_silk != self.last_forced_silk {
            self.encoder.set_force_mode(if force_silk {
                Some(ForcedMode::SilkOnly)
            } else {
                None
            });
            self.last_forced_silk = force_silk;
        }
        if target_bps != self.last_bitrate_bps {
            if let Some(nz) = NonZeroU32::new(target_bps) {
                self.encoder.set_bitrate(Bitrate::BitsPerSecond(nz));
            }
            self.last_bitrate_bps = target_bps;
        }
        if target_bw != self.last_bandwidth {
            self.encoder.set_max_bandwidth(target_bw);
            self.last_bandwidth = target_bw;
        }
    }

    /// Processes exactly one 20 ms mono 48 kHz frame (960 samples) with zero heap allocations.
    pub fn process_frame(
        &mut self,
        input: &[f32; FRAME_SAMPLES],
        output: &mut [f32; FRAME_SAMPLES],
        enabled: bool,
        settings: DspSettings,
    ) -> FrameOutcome {
        let input_db = rms_db(input);
        let s = settings.clamped();

        if enabled != self.was_enabled {
            self.declick_pending = true;
            if enabled {
                self.reset_stream();
            } else {
                self.buzz_gen.reset();
            }
            self.was_enabled = enabled;
        }

        let outcome = if !enabled {
            output.copy_from_slice(input);
            self.telemetry.bitrate_kbps = 0.0;
            self.telemetry.bandwidth_label = "48 kHz Direct";
            FrameOutcome::Clean
        } else {
            let jitter_active = s.jitter_ms > 0.5;
            if !jitter_active && self.was_jitter_active {
                for slot in &mut self.playout_slots {
                    slot.occupied = false;
                }
                self.slot_jitter_miss = [false; QUEUE_SLOTS];
            }
            self.was_jitter_active = jitter_active;

            let wave = self.congestion.next_multiplier(s.burstiness_pct, &mut self.rng);
            // WebRTC-style congestion reaction: drop bitrate fast during bursts, recover slowly
            let want_throttle = s.packet_loss_pct > 2.0 && (wave > 1.28 || self.consecutive_losses >= 2);
            let target_scale = if want_throttle { 0.62 } else { 1.0 };
            let scale_rate = if target_scale < self.dyn_bitrate_scale {
                0.22
            } else {
                0.025
            };
            self.dyn_bitrate_scale += (target_scale - self.dyn_bitrate_scale) * scale_rate;
            let effective_kbps = (s.bitrate_kbps * self.dyn_bitrate_scale).clamp(6.0, 32.0);

            self.apply_codec_settings(effective_kbps);
            let playout_offset = if jitter_active {
                PLAYOUT_SLOTS as u64
            } else {
                0
            };

            self.buzz_gen
                .process_pre_opus(input, &mut self.pre_buf, s.buzz_pct, &mut self.rng);

            let encoded_len = self
                .encoder
                .encode(&self.pre_buf, FRAME_SAMPLES, &mut self.packet_buf)
                .unwrap_or(0)
                .min(MAX_PACKET_BYTES);

            let eff_loss_pct = (s.packet_loss_pct * wave).clamp(0.0, 72.0);
            let lost_burst =
                self.loss_model
                    .next_is_lost(eff_loss_pct, s.burstiness_pct, &mut self.rng);
            let lost_jitter = self
                .jitter_model
                .misses_deadline(s.jitter_ms, wave, &mut self.rng);

            let target_seq = self.frame_seq.wrapping_add(playout_offset);
            let target_idx = (target_seq as usize) % QUEUE_SLOTS;
            if encoded_len > 0 && !lost_burst && !lost_jitter {
                let slot = &mut self.playout_slots[target_idx];
                slot.occupied = true;
                slot.playout_seq = target_seq;
                slot.len = encoded_len as u16;
                slot.data[..encoded_len].copy_from_slice(&self.packet_buf[..encoded_len]);
                self.slot_jitter_miss[target_idx] = false;
            } else {
                self.slot_jitter_miss[target_idx] = lost_jitter && !lost_burst;
            }

            let cur_idx = (self.frame_seq as usize) % QUEUE_SLOTS;
            let has_packet =
                self.playout_slots[cur_idx].occupied && self.playout_slots[cur_idx].playout_seq == self.frame_seq;
            let is_jitter_only_miss = self.slot_jitter_miss[cur_idx];
            self.slot_jitter_miss[cur_idx] = false;

            let prev_losses = self.consecutive_losses;
            let (outcome, buzz_active) = if has_packet {
                let slot = &mut self.playout_slots[cur_idx];
                slot.occupied = false;
                let len = slot.len as usize;
                self.consecutive_losses = 0;
                if self.decoder.decode(&slot.data[..len], FRAME_SAMPLES, output).is_err() {
                    output.fill(0.0);
                    (FrameOutcome::Dropped, 0.0)
                } else {
                    if prev_losses >= 2 {
                        self.declick_pending = true;
                    }
                    (FrameOutcome::Delivered, 1.0)
                }
            } else {
                self.playout_slots[cur_idx].occupied = false;
                self.consecutive_losses = self.consecutive_losses.saturating_add(1);
                if self.decoder.decode(&[], FRAME_SAMPLES, output).is_err() {
                    output.fill(0.0);
                }
                if is_jitter_only_miss && self.consecutive_losses <= 2 {
                    // Distinct staccato jitter chop: attenuate PLC tail with crisp 1.5 ms edge fade
                    let chop_gain = if self.consecutive_losses == 1 { 0.36 } else { 0.14 };
                    for (i, sample) in output.iter_mut().enumerate() {
                        let ramp = if i < 72 {
                            1.0 - (i as f32 / 72.0) * (1.0 - chop_gain)
                        } else {
                            chop_gain
                        };
                        *sample *= ramp;
                    }
                    (FrameOutcome::Concealed, 0.45)
                } else if self.consecutive_losses <= MAX_PLC_FULL_FRAMES {
                    (FrameOutcome::Concealed, 0.65)
                } else {
                    let extra = (self.consecutive_losses - MAX_PLC_FULL_FRAMES) as i32;
                    let gain = if extra >= 5 {
                        0.0
                    } else {
                        0.38_f32.powi(extra)
                    };
                    for sample in output.iter_mut() {
                        *sample *= gain;
                    }
                    (FrameOutcome::Dropped, gain * 0.65)
                }
            };

            self.buzz_gen
                .mix_post_opus(output, s.buzz_pct, buzz_active, &mut self.rng);

            self.frame_seq = self.frame_seq.wrapping_add(1);
            self.telemetry.bitrate_kbps = effective_kbps;
            self.telemetry.bandwidth_label = bandwidth_label(self.last_bandwidth);
            outcome
        };

        // Mathematically C0-continuous 2 ms boundary de-click on mode toggle
        if self.declick_pending {
            let step = self.last_output_sample - output[0];
            let n = DECLICK_SAMPLES.min(FRAME_SAMPLES);
            for (i, sample) in output[..n].iter_mut().enumerate() {
                let decay = 1.0 - (i as f32 / n as f32);
                *sample += step * decay;
            }
            self.declick_pending = false;
        }

        for sample in output.iter_mut() {
            if !sample.is_finite() {
                *sample = 0.0;
            } else {
                *sample = sample.clamp(-0.98, 0.98);
            }
        }
        self.last_output_sample = output[FRAME_SAMPLES - 1];

        self.record_telemetry(input_db, rms_db(output), outcome, enabled);
        outcome
    }

    fn record_telemetry(
        &mut self,
        input_db: f32,
        output_db: f32,
        outcome: FrameOutcome,
        enabled: bool,
    ) {
        let is_lost = matches!(outcome, FrameOutcome::Concealed | FrameOutcome::Dropped);
        self.window_outcomes[self.window_idx] = is_lost;
        self.window_idx = (self.window_idx + 1) % self.window_outcomes.len();
        self.window_filled = (self.window_filled + 1).min(self.window_outcomes.len());

        let lost_in_window = self.window_outcomes[..self.window_filled]
            .iter()
            .filter(|&&x| x)
            .count();
        let eff_loss = if self.window_filled == 0 {
            0.0
        } else {
            (lost_in_window as f32 / self.window_filled as f32) * 100.0
        };

        self.telemetry.input_db = self.telemetry.input_db * 0.55 + input_db * 0.45;
        self.telemetry.output_db = self.telemetry.output_db * 0.55 + output_db * 0.45;
        self.telemetry.effective_loss_pct = eff_loss;
        self.telemetry.recent_frames[self.telemetry.recent_head] = outcome;
        self.telemetry.recent_head = (self.telemetry.recent_head + 1) % TELEMETRY_HISTORY;
        self.telemetry.total_frames = self.telemetry.total_frames.wrapping_add(1);
        if is_lost {
            self.telemetry.dropped_frames = self.telemetry.dropped_frames.wrapping_add(1);
        }
        self.telemetry.enabled = enabled;
    }
}

pub fn bandwidth_for_bitrate(bitrate_kbps: f32) -> Bandwidth {
    if bitrate_kbps <= 9.0 {
        Bandwidth::Narrowband
    } else if bitrate_kbps <= 14.0 {
        Bandwidth::Mediumband
    } else if bitrate_kbps <= 22.0 {
        Bandwidth::Wideband
    } else {
        Bandwidth::Superwideband
    }
}

pub fn bandwidth_label(bw: Bandwidth) -> &'static str {
    match bw {
        Bandwidth::Narrowband => "NB 4 kHz",
        Bandwidth::Mediumband => "MB 6 kHz",
        Bandwidth::Wideband => "WB 8 kHz",
        Bandwidth::Superwideband => "SWB 12 kHz",
        Bandwidth::Fullband => "FB 20 kHz",
    }
}

pub fn rms_db(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return -60.0;
    }
    let sum_sq: f32 = samples.iter().map(|s| s * s).sum();
    let rms = (sum_sq / samples.len() as f32).sqrt();
    if rms <= 1e-4 {
        -60.0
    } else {
        (20.0 * rms.log10()).clamp(-60.0, 0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PRESETS;

    fn make_speech_like_frame(frame_idx: usize) -> [f32; FRAME_SAMPLES] {
        let mut out = [0.0f32; FRAME_SAMPLES];
        let base_t = frame_idx * FRAME_SAMPLES;
        for (i, sample) in out.iter_mut().enumerate() {
            let t = (base_t + i) as f32 / SAMPLE_RATE as f32;
            *sample = 0.25 * (TAU * 180.0 * t).sin()
                + 0.14 * (TAU * 650.0 * t).sin()
                + 0.06 * (TAU * 1800.0 * t).sin();
        }
        out
    }

    #[test]
    fn clean_bypass_passes_audio_unchanged_even_with_max_buzz() {
        let mut engine = VoipLagEngine::new(42).expect("opus init");
        let input = make_speech_like_frame(0);
        let mut output = [0.0f32; FRAME_SAMPLES];
        let mut settings = PRESETS[4].settings;
        settings.buzz_pct = 100.0;

        let outcome = engine.process_frame(&input, &mut output, false, settings);
        assert_eq!(outcome, FrameOutcome::Clean);
        for (a, b) in input.iter().zip(output.iter()) {
            assert!((a - b).abs() < 1e-5);
        }
    }

    #[test]
    fn analog_buzz_is_broadband_realistic_and_safe_on_silence() {
        let mut engine = VoipLagEngine::new(101).expect("opus init");
        let silence = [0.0f32; FRAME_SAMPLES];
        let mut out_off = [0.0f32; FRAME_SAMPLES];
        let mut buf = [0.0f32; FRAME_SAMPLES];

        let base = DspSettings {
            packet_loss_pct: 0.0,
            burstiness_pct: 0.0,
            jitter_ms: 0.0,
            bitrate_kbps: 8.0, // Narrowband 4 kHz — analog buzz must still persist
            buzz_pct: 0.0,
        };
        for _ in 0..8 {
            engine.process_frame(&silence, &mut out_off, true, base);
        }
        let rms_no_buzz = rms_db(&out_off);

        let loud_buzz = DspSettings { buzz_pct: 90.0, ..base };
        let mut all = Vec::with_capacity(FRAME_SAMPLES * 24);
        for _ in 0..24 {
            engine.process_frame(&silence, &mut buf, true, loud_buzz);
            all.extend_from_slice(&buf);
        }
        let tail = &all[FRAME_SAMPLES * 8..];
        let rms_with_buzz = rms_db(tail);
        assert!(rms_no_buzz < -50.0, "expected silence without buzz, got {rms_no_buzz}");
        assert!(
            rms_with_buzz > -36.0 && rms_with_buzz < -12.0,
            "expected realistic audible buzz floor, got {rms_with_buzz} dB"
        );

        // Verify energy spans multiple frequency bands (mains harmonics + hiss), not a single pure sine
        let band_power = |freq: f32| -> f32 {
            let n = 4096usize;
            let (mut re, mut im) = (0.0f32, 0.0f32);
            for (i, &s) in tail[..n].iter().enumerate() {
                let a = TAU * freq * i as f32 / SAMPLE_RATE as f32;
                re += s * a.cos();
                im -= s * a.sin();
            }
            (re * re + im * im) / (n as f32 * n as f32)
        };
        let p_low = band_power(120.0) + band_power(180.0) + band_power(240.0) + band_power(360.0);
        let p_mid = band_power(600.0) + band_power(900.0) + band_power(1500.0) + band_power(2400.0);
        let p_old_sine = band_power(4380.0) + band_power(6140.0);
        let total_var: f32 = tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32;
        assert!(p_low > 1e-7 && p_mid > 1e-7, "expected mains + mid harmonic spread: low={p_low}, mid={p_mid}");
        assert!(
            p_old_sine < total_var * 0.02,
            "synthetic high-sine tones should be gone: p_old_sine={p_old_sine}, var={total_var}"
        );
    }

    #[test]
    fn opus_zero_loss_round_trip_preserves_speech_energy() {
        let mut engine = VoipLagEngine::new(7).expect("opus init");
        let settings = DspSettings {
            packet_loss_pct: 0.0,
            burstiness_pct: 0.0,
            jitter_ms: 0.0,
            bitrate_kbps: 16.0,
            buzz_pct: 0.0,
        };
        let mut output = [0.0f32; FRAME_SAMPLES];
        let mut energy = 0.0f32;
        for f in 0..25 {
            let input = make_speech_like_frame(f);
            let outcome = engine.process_frame(&input, &mut output, true, settings);
            assert_eq!(outcome, FrameOutcome::Delivered);
            if f >= 5 {
                energy += output.iter().map(|s| s * s).sum::<f32>();
            }
        }
        assert!(energy > 10.0, "expected decoded speech energy, got {energy}");
    }

    #[test]
    fn gilbert_elliott_loss_and_burstiness_match_targets() {
        let mut rng = SmallRng::seed_from_u64(12345);
        let mut low_burst = GilbertElliott::new();
        let mut high_burst = GilbertElliott::new();

        let n = 20_000;
        let mut low_lost = 0usize;
        let mut high_lost = 0usize;
        let mut low_runs = 0usize;
        let mut high_runs = 0usize;
        let mut prev_low = false;
        let mut prev_high = false;

        for _ in 0..n {
            let l = low_burst.next_is_lost(25.0, 0.0, &mut rng);
            let h = high_burst.next_is_lost(25.0, 90.0, &mut rng);
            if l {
                low_lost += 1;
                if !prev_low {
                    low_runs += 1;
                }
            }
            if h {
                high_lost += 1;
                if !prev_high {
                    high_runs += 1;
                }
            }
            prev_low = l;
            prev_high = h;
        }

        let low_rate = low_lost as f32 / n as f32;
        let high_rate = high_lost as f32 / n as f32;
        assert!((low_rate - 0.25).abs() < 0.03, "low_rate={low_rate}");
        assert!((high_rate - 0.25).abs() < 0.05, "high_rate={high_rate}");

        let low_mean_burst = low_lost as f32 / low_runs.max(1) as f32;
        let high_mean_burst = high_lost as f32 / high_runs.max(1) as f32;
        assert!(
            high_mean_burst > low_mean_burst * 2.5,
            "expected bursty runs ({high_mean_burst}) >> independent runs ({low_mean_burst})"
        );
    }

    #[test]
    fn sustained_loss_fades_plc_cleanly_to_silence() {
        let mut engine = VoipLagEngine::new(99).expect("opus init");
        let warm = DspSettings {
            packet_loss_pct: 0.0,
            burstiness_pct: 0.0,
            jitter_ms: 0.0,
            bitrate_kbps: 10.0,
            buzz_pct: 0.0,
        };
        let mut output = [0.0f32; FRAME_SAMPLES];
        for f in 0..8 {
            engine.process_frame(&make_speech_like_frame(f), &mut output, true, warm);
        }

        let dead = DspSettings {
            packet_loss_pct: 65.0,
            burstiness_pct: 100.0,
            jitter_ms: 250.0,
            bitrate_kbps: 6.0,
            buzz_pct: 50.0,
        };
        let mut saw_concealed = false;
        let mut saw_dropped = false;
        for f in 8..300 {
            let outcome = engine.process_frame(&make_speech_like_frame(f), &mut output, true, dead);
            assert!(output.iter().all(|s| s.is_finite() && s.abs() <= 0.99));
            if outcome == FrameOutcome::Concealed {
                saw_concealed = true;
            }
            if outcome == FrameOutcome::Dropped {
                saw_dropped = true;
            }
        }
        assert!(saw_concealed && saw_dropped, "expected both Concealed and Dropped frames");
    }

    #[test]
    fn all_presets_run_cleanly_with_finite_output() {
        for preset in PRESETS {
            let mut engine = VoipLagEngine::new(777).expect("opus init");
            let mut output = [0.0f32; FRAME_SAMPLES];
            let mut delivered = 0usize;
            let mut degraded = 0usize;
            for f in 0..200 {
                let outcome =
                    engine.process_frame(&make_speech_like_frame(f), &mut output, true, preset.settings);
                assert!(output.iter().all(|s| s.is_finite() && s.abs() <= 0.99));
                match outcome {
                    FrameOutcome::Delivered => delivered += 1,
                    FrameOutcome::Concealed | FrameOutcome::Dropped => degraded += 1,
                    FrameOutcome::Clean => panic!("unexpected Clean while enabled"),
                }
            }
            assert!(
                delivered > 0 && degraded > 0,
                "preset {} should mix delivered ({delivered}) and degraded ({degraded}) frames",
                preset.name
            );
        }
    }
}
