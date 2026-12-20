//! Zero-allocation 64-voice polyphonic built-in acoustic grand piano synthesizer.
//!
//! Designed so `midiseokey` plays immediately out of the box with a warm, expressive grand piano
//! tone before loading any external VST3 / AudioUnit / SoundFont library:
//! - 64-voice polyphony with fixed stack/inline voice pool (zero heap allocations in `process`)
//! - Velocity-dependent harmonic brightness & hammer strike transient (preserves 14-bit velocity)
//! - Acoustic string inharmonicity ($B$-coefficient) + gently detuned unison pair for natural warmth
//! - Continuous `CC64` damper half-pedal (`0..=127` smooth interpolation between damped & sustained)
//! - `CC66` sostenuto pedal (latches only notes physically held at the moment CC66 crosses >= 64)
//! - `CC67` soft pedal / una corda (mellows upper partials, hammer attack, and gain)
//! - Stereo keyboard-position panning (`A0` slightly left -> `C8` slightly right) & soft master limiter

use crate::error::PluginError;
use crate::processor::{
    PluginCategory, PluginEventKind, PluginFormat, ProcessTransportContext,
    RealtimeAudioProcessor, SampleAccurateEvent, validate_prepare_params,
};
use core::f32::consts::TAU;
use msk_core::{CC_ALL_NOTES_OFF, CC_ALL_SOUND_OFF, CC_SOFT, CC_SOSTENUTO, CC_SUSTAIN};

/// Parameter ID for the normalized master gain.
pub const PIANO_PARAM_VOLUME: u32 = 0;

/// Initial piano level in percent, shared with the control surface.
pub const DEFAULT_VOLUME_PERCENT: u8 = 48;

/// Maximum simultaneous polyphonic voices in [`BuiltInPianoProcessor`].
pub const PIANO_MAX_VOICES: usize = 64;

/// Number of harmonic partials per voice (fundamental + 5 upper partials).
const NUM_PARTIALS: usize = 6;

/// Default pitch-bend range in semitones (`±2` semitones).
const PITCH_BEND_SEMITONES: f32 = 2.0;

#[derive(Debug, Clone, Copy)]
struct PianoVoice {
    active: bool,
    channel: u8,
    pitch: u8,
    age_counter: u64,
    key_held: bool,
    sostenuto_latched: bool,
    base_freq_hz: f32,
    inharmonicity_b: f32,
    unison_detune_ratio: f32,
    velocity_norm: f32,
    brightness: f32,
    soft_pedal_at_strike: f32,
    pan_left: f32,
    pan_right: f32,

    // Oscillator phases
    partial_phases: [f32; NUM_PARTIALS],
    partial_amps: [f32; NUM_PARTIALS],
    partial_env: [f32; NUM_PARTIALS],
    partial_decay_mult: [f32; NUM_PARTIALS],
    unison_phase: f32,

    // Master attack / body envelope
    attack_env: f32,
    attack_inc: f32,
    sustain_body_env: f32,
    free_decay_mult: f32,
    fast_damp_mult: f32,

    // Hammer thump transient (short filtered burst)
    hammer_env: f32,
    hammer_decay_mult: f32,
    hammer_lp: f32,
    noise_state: u32,
}

impl Default for PianoVoice {
    fn default() -> Self {
        Self {
            active: false,
            channel: 0,
            pitch: 60,
            age_counter: 0,
            key_held: false,
            sostenuto_latched: false,
            base_freq_hz: 261.6256,
            inharmonicity_b: 0.0001,
            unison_detune_ratio: 1.0004,
            velocity_norm: 0.0,
            brightness: 0.5,
            soft_pedal_at_strike: 0.0,
            pan_left: 0.707,
            pan_right: 0.707,
            partial_phases: [0.0; NUM_PARTIALS],
            partial_amps: [0.0; NUM_PARTIALS],
            partial_env: [0.0; NUM_PARTIALS],
            partial_decay_mult: [0.9999; NUM_PARTIALS],
            unison_phase: 0.0,
            attack_env: 0.0,
            attack_inc: 0.01,
            sustain_body_env: 0.0,
            free_decay_mult: 0.99995,
            fast_damp_mult: 0.999,
            hammer_env: 0.0,
            hammer_decay_mult: 0.99,
            hammer_lp: 0.0,
            noise_state: 0x1234_5678,
        }
    }
}

impl PianoVoice {
    #[inline]
    fn next_noise(&mut self) -> f32 {
        // Fast xorshift32 PRNG (deterministic, zero allocation).
        let mut x = self.noise_state;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.noise_state = x;
        ((x as f32) / (u32::MAX as f32)) * 2.0 - 1.0
    }

    #[allow(clippy::too_many_arguments)]
    fn trigger(
        &mut self,
        channel: u8,
        pitch: u8,
        velocity_norm: f32,
        soft_pedal_norm: f32,
        sample_rate: f32,
        age_counter: u64,
    ) {
        let vel = velocity_norm.clamp(0.001, 1.0);
        let soft = soft_pedal_norm.clamp(0.0, 1.0);

        self.active = true;
        self.channel = channel & 0x0F;
        self.pitch = pitch & 0x7F;
        self.age_counter = age_counter;
        self.key_held = true;
        self.sostenuto_latched = false;
        self.velocity_norm = vel;
        self.soft_pedal_at_strike = soft;

        // Equal temperament A4 = 440 Hz.
        let semitones_from_a4 = (f32::from(self.pitch) - 69.0) / 12.0;
        self.base_freq_hz = 440.0 * semitones_from_a4.exp2();

        // Acoustic string stiffness inharmonicity B increases with pitch.
        let key_pos = ((f32::from(self.pitch) - 21.0) / 87.0).clamp(0.0, 1.0);
        self.inharmonicity_b = 0.00004 + 0.00075 * key_pos * key_pos;

        // Subtle unison string beating (~0.4 to 1.4 cents across keyboard).
        self.unison_detune_ratio = 1.0 + (0.00035 + 0.00045 * (1.0 - key_pos));

        // Stereo grand piano perspective: bass slightly left (-0.38), treble slightly right (+0.38).
        let pan = (key_pos * 2.0 - 1.0) * 0.38;
        let angle = (pan + 1.0) * core::f32::consts::FRAC_PI_4;
        self.pan_left = angle.cos();
        self.pan_right = angle.sin();

        // Velocity-dependent harmonic brightness, mellowed by Una Corda (CC67).
        let vel_bright = vel.powf(0.85);
        let una_corda_mellow = 1.0 - 0.42 * soft;
        self.brightness = (0.18 + 0.82 * vel_bright) * una_corda_mellow;

        // Soft pedal also gently attenuates strike gain (~-2.8 dB at full una corda).
        let gain_scale = (0.12 + 0.88 * vel.powf(1.35)) * (1.0 - 0.28 * soft);

        // Register-dependent free string decay time: bass ~6.5s, middle C ~3.2s, top treble ~0.75s.
        let base_tau_sec = 6.5 * (0.115_f32).powf(key_pos);
        self.free_decay_mult = (-1.0 / (base_tau_sec * sample_rate)).exp();

        // Natural felt damper release decay (~65ms treble to ~145ms bass).
        let damp_tau_sec = 0.145 - 0.080 * key_pos;
        self.fast_damp_mult = (-1.0 / (damp_tau_sec * sample_rate)).exp();

        // Hammer attack speed: sharper at forte (~1.8 ms), gentler at pianissimo / una corda (~6 ms).
        let attack_sec = (0.0055 - 0.0037 * vel) * (1.0 + 0.45 * soft);
        self.attack_env = 0.0;
        self.attack_inc = 1.0 / (attack_sec * sample_rate).max(1.0);
        self.sustain_body_env = gain_scale;

        // Configure 6 harmonic partials with velocity-controlled spectral tilt.
        // At pp: fundamental dominates; at ff: partials 2..6 bloom richly.
        let nyquist_limit = sample_rate * 0.45;
        let bright = self.brightness;
        let base_weights: [f32; NUM_PARTIALS] = [
            1.00,
            0.34 + 0.38 * bright,
            0.14 + 0.30 * bright * bright,
            0.06 + 0.22 * bright * bright,
            0.025 + 0.14 * bright.powi(3),
            0.012 + 0.09 * bright.powi(3),
        ];

        // Normalize partial sum so loudness scales predictably with velocity.
        let mut weight_sum = 0.0_f32;
        for (i, &w) in base_weights.iter().enumerate() {
            let n = (i + 1) as f32;
            let partial_freq =
                self.base_freq_hz * n * (1.0 + self.inharmonicity_b * n * n).sqrt();
            if partial_freq < nyquist_limit {
                self.partial_amps[i] = w;
                weight_sum += w;
            } else {
                self.partial_amps[i] = 0.0;
            }
            self.partial_phases[i] = 0.0;
            self.partial_env[i] = 1.0;

            // Upper partials decay progressively faster than the fundamental (authentic string physics).
            let partial_tau = (base_tau_sec / (1.0 + 0.65 * (n - 1.0).powf(1.35))).max(0.04);
            self.partial_decay_mult[i] = (-1.0 / (partial_tau * sample_rate)).exp();
        }
        let inv_norm = if weight_sum > 0.0 {
            1.0 / weight_sum
        } else {
            1.0
        };
        for amp in &mut self.partial_amps {
            *amp *= inv_norm;
        }
        self.unison_phase = 0.17; // slight phase offset for natural width

        // Percussive felt hammer strike transient (~12 ms decay).
        self.hammer_env = (0.04 + 0.18 * vel * vel) * (1.0 - 0.55 * soft);
        self.hammer_decay_mult = (-1.0 / (0.012 * sample_rate)).exp();
        self.hammer_lp = 0.0;
        self.noise_state = 0x9E37_79B9_u32
            ^ (u32::from(self.pitch).wrapping_mul(2_654_435_761))
            ^ (age_counter as u32);
    }

    #[inline]
    fn render_sample(
        &mut self,
        inv_sample_rate: f32,
        pitch_bend_mult: f32,
        sustain_norm: f32,
    ) -> (f32, f32) {
        if !self.active {
            return (0.0, 0.0);
        }

        // Update attack ramp.
        if self.attack_env < 1.0 {
            self.attack_env = (self.attack_env + self.attack_inc).min(1.0);
        }

        // Determine effective body decay multiplier based on physical key, sostenuto, and half-pedal CC64.
        let body_decay = if self.key_held || self.sostenuto_latched {
            self.free_decay_mult
        } else if sustain_norm >= 0.75 {
            // Full damper lift.
            self.free_decay_mult
        } else if sustain_norm <= 0.15 {
            // Full felt damper engaged.
            self.fast_damp_mult
        } else {
            // Half-pedal continuous zone (0.15..0.75): smooth log-domain blend between damped and free decay!
            let t = (sustain_norm - 0.15) / 0.60;
            let shaped = t * t * (3.0 - 2.0 * t); // smoothstep
            self.fast_damp_mult + (self.free_decay_mult - self.fast_damp_mult) * shaped
        };

        self.sustain_body_env *= body_decay;

        // Extra upper-partial damping when half-pedaling or releasing.
        let extra_partial_damp = if self.key_held || self.sostenuto_latched || sustain_norm >= 0.75
        {
            1.0
        } else {
            // Felt touches the string lightly in half-pedal -> upper partials damp faster than fundamental.
            0.9985 + 0.0014 * ((sustain_norm - 0.15).max(0.0) / 0.60).min(1.0)
        };

        let freq = self.base_freq_hz * pitch_bend_mult;
        let base_phase_inc = freq * TAU * inv_sample_rate;

        let mut sig = 0.0_f32;
        for i in 0..NUM_PARTIALS {
            let amp = self.partial_amps[i];
            if amp <= 0.0 {
                continue;
            }
            let n = (i + 1) as f32;
            let stretch = (1.0 + self.inharmonicity_b * n * n).sqrt();
            let inc = base_phase_inc * n * stretch;
            let mut ph = self.partial_phases[i] + inc;
            if ph >= TAU {
                ph -= TAU;
            }
            self.partial_phases[i] = ph;

            let p_env = self.partial_env[i];
            sig += ph.sin() * (amp * p_env);

            // Fundamental (i == 0) decays only at its natural rate; upper partials also feel half-pedal damping.
            let damp = if i == 0 {
                self.partial_decay_mult[i]
            } else {
                self.partial_decay_mult[i] * extra_partial_damp
            };
            self.partial_env[i] = p_env * damp;
        }

        // Add subtle coupled detuned unison fundamental for warm acoustic chorus.
        let unison_inc = base_phase_inc * self.unison_detune_ratio;
        self.unison_phase += unison_inc;
        if self.unison_phase >= TAU {
            self.unison_phase -= TAU;
        }
        sig = sig * 0.80 + self.unison_phase.sin() * (self.partial_amps[0] * self.partial_env[0] * 0.24);

        // Add percussive felt hammer thump transient.
        if self.hammer_env > 1e-5 {
            let n_raw = self.next_noise();
            // Simple 1-pole lowpass to shape woody felt strike.
            let lp_alpha = 0.14 + 0.26 * self.brightness;
            self.hammer_lp += lp_alpha * (n_raw - self.hammer_lp);
            sig += self.hammer_lp * self.hammer_env;
            self.hammer_env *= self.hammer_decay_mult;
        }

        let out = sig * self.attack_env * self.sustain_body_env;

        // Auto-retire voice once decayed below -96 dBFS.
        if self.sustain_body_env < 1.5e-5 && !self.key_held {
            self.active = false;
            self.sostenuto_latched = false;
        }

        (out * self.pan_left, out * self.pan_right)
    }
}

/// Zero-allocation 64-voice polyphonic built-in acoustic grand piano synthesizer.
#[derive(Debug, Clone)]
pub struct BuiltInPianoProcessor {
    sample_rate: f32,
    inv_sample_rate: f32,
    voices: [PianoVoice; PIANO_MAX_VOICES],
    voice_age_seq: u64,
    sustain_cc64: [f32; 16],
    sostenuto_cc66_down: [bool; 16],
    soft_cc67: [f32; 16],
    pitch_bend_mult: [f32; 16],
    master_gain: f32,
}

impl Default for BuiltInPianoProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl BuiltInPianoProcessor {
    /// Creates a new built-in grand piano synthesizer configured for 48 kHz (call `prepare` before use).
    #[must_use]
    pub fn new() -> Self {
        Self {
            sample_rate: 48_000.0,
            inv_sample_rate: 1.0 / 48_000.0,
            voices: [PianoVoice::default(); PIANO_MAX_VOICES],
            voice_age_seq: 0,
            sustain_cc64: [0.0; 16],
            sostenuto_cc66_down: [false; 16],
            soft_cc67: [0.0; 16],
            pitch_bend_mult: [1.0; 16],
            master_gain: DEFAULT_VOLUME_PERCENT as f32 / 100.0,
        }
    }

    /// Returns the number of currently sounding voices (`0..=64`).
    #[must_use]
    pub fn active_voice_count(&self) -> usize {
        self.voices.iter().filter(|v| v.active).count()
    }

    /// Returns the current normalized sustain pedal (`CC64`) position on `channel` (`0.0..=1.0`).
    #[inline]
    #[must_use]
    pub fn sustain_pedal_norm(&self, channel: u8) -> f32 {
        self.sustain_cc64[(channel & 0x0F) as usize]
    }

    /// Returns `true` if the sostenuto pedal (`CC66`) is currently engaged on `channel`.
    #[inline]
    #[must_use]
    pub fn sostenuto_down(&self, channel: u8) -> bool {
        self.sostenuto_cc66_down[(channel & 0x0F) as usize]
    }

    /// Returns the current normalized soft pedal (`CC67`) position on `channel` (`0.0..=1.0`).
    #[inline]
    #[must_use]
    pub fn soft_pedal_norm(&self, channel: u8) -> f32 {
        self.soft_cc67[(channel & 0x0F) as usize]
    }

    fn allocate_voice_slot(&self, channel: u8, pitch: u8) -> usize {
        // 1. Prefer reusing an inactive slot.
        if let Some(idx) = self.voices.iter().position(|v| !v.active) {
            return idx;
        }
        // 2. If the same (channel, pitch) is already ringing, steal it to avoid duplicate unison pileup.
        if let Some(idx) = self
            .voices
            .iter()
            .position(|v| v.active && v.channel == channel && v.pitch == pitch)
        {
            return idx;
        }
        // 3. Steal quietest released (not physically held) voice first.
        let mut best_released: Option<(usize, f32)> = None;
        for (i, v) in self.voices.iter().enumerate() {
            if !v.key_held {
                let score = v.sustain_body_env;
                if best_released.is_none_or(|(_, best)| score < best) {
                    best_released = Some((i, score));
                }
            }
        }
        if let Some((idx, _)) = best_released {
            return idx;
        }
        // 4. Fall back to stealing the oldest voice.
        let mut oldest_idx = 0_usize;
        let mut oldest_age = u64::MAX;
        for (i, v) in self.voices.iter().enumerate() {
            if v.age_counter < oldest_age {
                oldest_age = v.age_counter;
                oldest_idx = i;
            }
        }
        oldest_idx
    }

    fn apply_event(&mut self, kind: PluginEventKind) {
        match kind {
            PluginEventKind::NoteOn {
                channel,
                pitch,
                velocity_norm,
                ..
            } => {
                let ch = channel & 0x0F;
                if velocity_norm <= 0.0 {
                    self.release_note(ch, pitch & 0x7F);
                    return;
                }
                let slot = self.allocate_voice_slot(ch, pitch & 0x7F);
                self.voice_age_seq = self.voice_age_seq.wrapping_add(1);
                let soft = self.soft_cc67[ch as usize];
                self.voices[slot].trigger(
                    ch,
                    pitch & 0x7F,
                    velocity_norm,
                    soft,
                    self.sample_rate,
                    self.voice_age_seq,
                );
            }
            PluginEventKind::NoteOff { channel, pitch, .. } => {
                self.release_note(channel & 0x0F, pitch & 0x7F);
            }
            PluginEventKind::ControlChange {
                channel,
                controller,
                value,
            } => {
                let ch = (channel & 0x0F) as usize;
                let norm = f32::from(value.min(127)) / 127.0;
                match controller {
                    CC_SUSTAIN => {
                        self.sustain_cc64[ch] = norm;
                    }
                    CC_SOSTENUTO => {
                        let now_down = value >= 64;
                        let was_down = self.sostenuto_cc66_down[ch];
                        self.sostenuto_cc66_down[ch] = now_down;
                        if now_down && !was_down {
                            // Rising edge: latch ONLY notes whose physical key is currently held.
                            for v in &mut self.voices {
                                if v.active && v.channel as usize == ch && v.key_held {
                                    v.sostenuto_latched = true;
                                }
                            }
                        } else if !now_down && was_down {
                            // Release sostenuto latch.
                            for v in &mut self.voices {
                                if v.active && v.channel as usize == ch {
                                    v.sostenuto_latched = false;
                                }
                            }
                        }
                    }
                    CC_SOFT => {
                        self.soft_cc67[ch] = norm;
                    }
                    CC_ALL_NOTES_OFF => {
                        for v in &mut self.voices {
                            if v.active && v.channel as usize == ch {
                                v.key_held = false;
                            }
                        }
                    }
                    CC_ALL_SOUND_OFF => {
                        for v in &mut self.voices {
                            if v.channel as usize == ch {
                                v.active = false;
                                v.key_held = false;
                                v.sostenuto_latched = false;
                            }
                        }
                    }
                    _ => {}
                }
            }
            PluginEventKind::PitchBend { channel, value } => {
                let ch = (channel & 0x0F) as usize;
                let centered = (f32::from(value.min(16_383)) - 8192.0) / 8192.0;
                let semitones = centered * PITCH_BEND_SEMITONES;
                self.pitch_bend_mult[ch] = (semitones / 12.0).exp2();
            }
            PluginEventKind::ParameterChange {
                param_id: PIANO_PARAM_VOLUME,
                normalized_value,
            } => {
                self.master_gain = (normalized_value as f32).clamp(0.0, 1.0);
            }
            PluginEventKind::ProgramChange { .. }
            | PluginEventKind::PolyPressure { .. }
            | PluginEventKind::ChannelPressure { .. }
            | PluginEventKind::ParameterChange { .. } => {}
        }
    }

    #[inline]
    fn release_note(&mut self, channel: u8, pitch: u8) {
        for v in &mut self.voices {
            if v.active && v.channel == channel && v.pitch == pitch && v.key_held {
                v.key_held = false;
            }
        }
    }

    fn render_range(&mut self, left: &mut [f32], right: &mut [f32]) {
        let inv_sr = self.inv_sample_rate;
        let master = self.master_gain;
        let frames = left.len().min(right.len());

        for i in 0..frames {
            let mut sum_l = 0.0_f32;
            let mut sum_r = 0.0_f32;
            for v in &mut self.voices {
                if !v.active {
                    continue;
                }
                let ch = v.channel as usize;
                let (vl, vr) =
                    v.render_sample(inv_sr, self.pitch_bend_mult[ch], self.sustain_cc64[ch]);
                sum_l += vl;
                sum_r += vr;
            }
            // Gentle tanh soft-clipping protects against digital clipping on dense 10-finger chords.
            left[i] = (sum_l * master).tanh();
            right[i] = (sum_r * master).tanh();
        }
    }
}

impl RealtimeAudioProcessor for BuiltInPianoProcessor {
    fn name(&self) -> &str {
        "Built-In Concert Grand Piano"
    }

    fn category(&self) -> PluginCategory {
        PluginCategory::Instrument
    }

    fn format(&self) -> PluginFormat {
        PluginFormat::BuiltIn
    }

    fn prepare(&mut self, sample_rate: f64, max_block_frames: usize) -> Result<(), PluginError> {
        validate_prepare_params(sample_rate, max_block_frames)?;
        self.sample_rate = sample_rate as f32;
        self.inv_sample_rate = 1.0 / self.sample_rate;
        self.reset();
        Ok(())
    }

    fn process(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        events: &[SampleAccurateEvent],
        _transport: &ProcessTransportContext,
    ) {
        let frames = left.len().min(right.len());
        if frames == 0 {
            return;
        }

        let mut cursor = 0_usize;
        for ev in events {
            let offset = (ev.sample_offset as usize).min(frames);
            if offset > cursor {
                self.render_range(&mut left[cursor..offset], &mut right[cursor..offset]);
                cursor = offset;
            }
            self.apply_event(ev.kind);
        }
        if cursor < frames {
            self.render_range(&mut left[cursor..frames], &mut right[cursor..frames]);
        }
    }

    fn reset(&mut self) {
        for v in &mut self.voices {
            v.active = false;
            v.key_held = false;
            v.sostenuto_latched = false;
        }
        self.sustain_cc64 = [0.0; 16];
        self.sostenuto_cc66_down = [false; 16];
        self.soft_cc67 = [0.0; 16];
        self.pitch_bend_mult = [1.0; 16];
    }

    fn parameter_count(&self) -> usize {
        1
    }

    fn set_parameter(&mut self, param_id: u32, normalized_value: f64) {
        if param_id == PIANO_PARAM_VOLUME {
            self.master_gain = (normalized_value as f32).clamp(0.0, 1.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(samples: &[f32]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum_sq: f32 = samples.iter().map(|&s| s * s).sum();
        (sum_sq / samples.len() as f32).sqrt()
    }

    /// Rough high-frequency spectral brightness proxy: mean |x[n] - x[n-1]| / rms.
    fn hf_ratio(samples: &[f32]) -> f32 {
        let r = rms(samples);
        if r < 1e-6 || samples.len() < 2 {
            return 0.0;
        }
        let diff_sum: f32 = samples.windows(2).map(|w| (w[1] - w[0]).abs()).sum();
        (diff_sum / (samples.len() - 1) as f32) / r
    }

    #[test]
    fn master_volume_controls_an_already_sounding_note() -> Result<(), PluginError> {
        let ctx = ProcessTransportContext::new(48_000.0);
        let mut piano = BuiltInPianoProcessor::new();
        piano.prepare(48_000.0, 512)?;
        let mut left = [0.0; 512];
        let mut right = [0.0; 512];
        let note = SampleAccurateEvent::note_on(0, 0, 60, 0.8);
        piano.process(&mut left, &mut right, &[note], &ctx);
        assert!(rms(&left) > 0.0);
        piano.set_parameter(PIANO_PARAM_VOLUME, 0.0);
        piano.process(&mut left, &mut right, &[], &ctx);
        assert_eq!(rms(&left) + rms(&right), 0.0);
        piano.set_parameter(PIANO_PARAM_VOLUME, 0.5);
        piano.process(&mut left, &mut right, &[], &ctx);
        assert!(rms(&left) > 0.0);
        Ok(())
    }

    #[test]
    fn velocity_controls_loudness_and_harmonic_brightness() -> Result<(), PluginError> {
        let ctx = ProcessTransportContext::new(48_000.0);

        let mut soft_piano = BuiltInPianoProcessor::new();
        soft_piano.prepare(48_000.0, 512)?;
        let mut soft_l = vec![0.0_f32; 512];
        let mut soft_r = vec![0.0_f32; 512];
        soft_piano.process(&mut soft_l, &mut soft_r, &[SampleAccurateEvent::note_on(0, 0, 60, 0.15)], &ctx);

        let mut loud_piano = BuiltInPianoProcessor::new();
        loud_piano.prepare(48_000.0, 512)?;
        let mut loud_l = vec![0.0_f32; 512];
        let mut loud_r = vec![0.0_f32; 512];
        loud_piano.process(&mut loud_l, &mut loud_r, &[SampleAccurateEvent::note_on(0, 0, 60, 0.98)], &ctx);

        assert!(rms(&loud_l) > rms(&soft_l) * 3.0);
        assert!(
            hf_ratio(&loud_l) > hf_ratio(&soft_l),
            "forte must be spectrally brighter than pianissimo"
        );
        Ok(())
    }

    #[test]
    fn cc64_half_pedal_sits_between_up_and_full_sustain() -> Result<(), PluginError> {
        let ctx = ProcessTransportContext::new(48_000.0);
        let run_tail_rms = |cc64_val: u8| -> Result<f32, PluginError> {
            let mut p = BuiltInPianoProcessor::new();
            p.prepare(48_000.0, 512)?;
            let mut l = vec![0.0_f32; 512];
            let mut r = vec![0.0_f32; 512];
            p.process(
                &mut l,
                &mut r,
                &[
                    SampleAccurateEvent::control_change(0, 0, CC_SUSTAIN, cc64_val),
                    SampleAccurateEvent::note_on(0, 0, 60, 0.8),
                    SampleAccurateEvent::note_off(128, 0, 60, 0.0),
                ],
                &ctx,
            );
            // Advance ~320 ms after key release.
            for _ in 0..30 {
                p.process(&mut l, &mut r, &[], &ctx);
            }
            Ok(rms(&l))
        };

        let rms_up = run_tail_rms(0)?;
        let rms_half = run_tail_rms(58)?; // half-pedal (~0.46)
        let rms_full = run_tail_rms(127)?;

        assert!(rms_full > rms_half, "full ({rms_full}) > half ({rms_half})");
        assert!(rms_half > rms_up, "half ({rms_half}) > up ({rms_up})");
        Ok(())
    }

    #[test]
    fn cc66_sostenuto_latches_only_previously_held_notes_and_cc67_mellows_tone()
    -> Result<(), PluginError> {
        let ctx = ProcessTransportContext::new(48_000.0);
        let mut p = BuiltInPianoProcessor::new();
        p.prepare(48_000.0, 512)?;
        let mut l = vec![0.0_f32; 512];
        let mut r = vec![0.0_f32; 512];

        // Strike C3 (48), press CC66 sostenuto, THEN strike C5 (72), then release both keys.
        p.process(
            &mut l,
            &mut r,
            &[
                SampleAccurateEvent::note_on(0, 0, 48, 0.85),
                SampleAccurateEvent::control_change(32, 0, CC_SOSTENUTO, 127),
                SampleAccurateEvent::note_on(64, 0, 72, 0.85),
                SampleAccurateEvent::note_off(128, 0, 48, 0.0),
                SampleAccurateEvent::note_off(128, 0, 72, 0.0),
            ],
            &ctx,
        );

        // Advance ~1.5s: C5 (not latched) should have finished damping while C3 (latched) rings on!
        for _ in 0..140 {
            p.process(&mut l, &mut r, &[], &ctx);
        }
        assert_eq!(p.active_voice_count(), 1);
        assert!(rms(&l) > 0.01);

        // Now verify CC67 una corda softens loudness & brightness.
        let mut normal = BuiltInPianoProcessor::new();
        normal.prepare(48_000.0, 512)?;
        let mut nl = vec![0.0_f32; 512];
        let mut nr = vec![0.0_f32; 512];
        normal.process(&mut nl, &mut nr, &[SampleAccurateEvent::note_on(0, 0, 60, 0.85)], &ctx);

        let mut soft = BuiltInPianoProcessor::new();
        soft.prepare(48_000.0, 512)?;
        let mut sl = vec![0.0_f32; 512];
        let mut sr = vec![0.0_f32; 512];
        soft.process(
            &mut sl,
            &mut sr,
            &[
                SampleAccurateEvent::control_change(0, 0, CC_SOFT, 127),
                SampleAccurateEvent::note_on(0, 0, 60, 0.85),
            ],
            &ctx,
        );
        assert!(rms(&sl) < rms(&nl));
        assert!(hf_ratio(&sl) < hf_ratio(&nl));
        Ok(())
    }

    #[test]
    fn sample_accurate_offset_and_64_voice_polyphony_never_overflow() -> Result<(), PluginError> {
        let ctx = ProcessTransportContext::new(48_000.0);
        let mut p = BuiltInPianoProcessor::new();
        p.prepare(48_000.0, 512)?;
        let mut l = vec![0.0_f32; 512];
        let mut r = vec![0.0_f32; 512];

        // Trigger note at sample_offset = 100 -> frames 0..100 must be exact silence!
        p.process(&mut l, &mut r, &[SampleAccurateEvent::note_on(100, 0, 69, 0.9)], &ctx);
        assert!(l[..100].iter().all(|&s| s == 0.0));
        assert!(rms(&l[100..]) > 0.01);

        // Trigger 80 notes (> 64 voices) -> cleanly steals without panic or NaN.
        for pitch in 21..101_u8 {
            p.process(&mut l, &mut r, &[SampleAccurateEvent::note_on(0, 0, pitch, 0.6)], &ctx);
        }
        assert!(p.active_voice_count() <= PIANO_MAX_VOICES);
        assert!(l.iter().all(|s| s.is_finite()));
        assert!(r.iter().all(|s| s.is_finite()));
        Ok(())
    }
}
