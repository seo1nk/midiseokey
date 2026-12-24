//! Compact sampled concert grand. The built-in SF2 is parsed once during preparation.
//! Our own sample reader preserves sample-accurate events, 14-bit touch, continuous
//! damping and sostenuto without a separate block renderer per event phase.

use crate::error::PluginError;
use crate::processor::{
    PluginCategory, PluginEventKind, PluginFormat, ProcessTransportContext, RealtimeAudioProcessor,
    SampleAccurateEvent, validate_prepare_params,
};
use core::f32::consts::{FRAC_PI_4, TAU};
use msk_core::piano_envelope::{damper_lift, decay_times, strike_gain};
use msk_core::{
    CC_ALL_NOTES_OFF, CC_ALL_SOUND_OFF, CC_RESET_CONTROLLERS, CC_SOFT, CC_SOSTENUTO, CC_SUSTAIN,
};
use rustysynth::SoundFont;
use std::sync::OnceLock;

/// Parameter ID for the normalized master gain.
pub const PIANO_PARAM_VOLUME: u32 = 0;

/// Initial piano level in percent, shared with the control surface.
pub const DEFAULT_VOLUME_PERCENT: u8 = 48;

/// Maximum simultaneous polyphonic voices in [`BuiltInPianoProcessor`].
pub const PIANO_MAX_VOICES: usize = 64;

const PITCH_BEND_SEMITONES: f32 = 2.0;
// Alexander Holm, Salamander Grand Piano v3, CC BY 3.0. See assets/README.md.
const SF2: &[u8] = include_bytes!("../../../assets/default_piano.sf2");

fn piano_bank() -> Result<&'static SoundFont, PluginError> {
    static BANK: OnceLock<Result<SoundFont, String>> = OnceLock::new();
    BANK.get_or_init(|| {
        let font = SoundFont::new(&mut &SF2[..]).map_err(|err| err.to_string())?;
        let Some(instrument) = font.get_instruments().first() else {
            return Err("Bundled piano has no instrument".into());
        };
        for r in instrument.get_regions() {
            if r.get_sample_start_loop() <= r.get_sample_start()
                || r.get_sample_end_loop() <= r.get_sample_start_loop()
                || r.get_sample_end_loop() + 2 > r.get_sample_end()
            {
                return Err("Invalid loop in bundled piano".into());
            }
        }
        Ok(font)
    })
    .as_ref()
    .map_err(|err| PluginError::SoundFontLoad(err.clone()))
}

#[derive(Debug, Clone, Copy, Default)]
struct PianoVoice {
    active: bool,
    channel: u8,
    hardware: bool,
    gain: [f32; 2],
    target: [f32; 2],
    ramp: u8,
    pitch: u8,
    age_counter: u64,
    key_held: bool,
    sostenuto_latched: bool,
    /// The damper fell on this note. Pressing the pedal again cannot revive it.
    damped: bool,
    samples: &'static [i16],
    position: f64,
    step: f64,
    loop_start: f64,
    loop_end: f64,
    pan_left: f32,
    pan_right: f32,
    sustain_body_env: f32,
    free_decay_mult: f32,
    fast_damp_mult: f32,
    tone: f32,
    filtered: f32,
}

impl PianoVoice {
    fn trigger(
        &mut self,
        bank: &'static SoundFont,
        channel: u8,
        pitch: u8,
        velocity: f32,
        soft: f32,
        sample_rate: f32,
    ) {
        let vel = velocity.clamp(0.0, 1.0);
        let touch = vel * (1.0 - 0.30 * soft);
        // Only the recording choice is discrete. The complete velocity still
        // controls gain and hammer brightness between the three layers.
        let layer = (touch * 127.0).round() as i32;
        let Some(region) = bank.get_instruments()[0]
            .get_regions()
            .iter()
            .find(|r| r.contains(i32::from(pitch), layer))
        else {
            return;
        };
        let header = &bank.get_sample_headers()[region.get_sample_id()];
        let start = region.get_sample_start();
        self.samples = &bank.get_wave_data()[start as usize..region.get_sample_end() as usize];
        self.loop_start = f64::from(region.get_sample_start_loop() - start);
        self.loop_end = f64::from(region.get_sample_end_loop() - start);
        self.position = 0.0;
        let semitones = i32::from(pitch) - region.get_root_key();
        self.step = f64::from(header.get_sample_rate()) / f64::from(sample_rate)
            * (f64::from(semitones) / 12.0).exp2();

        self.active = true;
        self.channel = channel;
        self.pitch = pitch;
        self.key_held = true;
        self.sostenuto_latched = false;
        self.damped = false;
        let key = ((f32::from(pitch) - 21.0) / 87.0).clamp(0.0, 1.0);
        let pan = (key * 2.0 - 1.0) * 0.38;
        (self.pan_right, self.pan_left) = ((1.0 + pan) * FRAC_PI_4).sin_cos();
        let (free, damped) = decay_times(pitch);
        self.free_decay_mult = (-1.0 / (free * sample_rate)).exp();
        self.fast_damp_mult = (-1.0 / (damped * sample_rate)).exp();
        self.sustain_body_env = strike_gain(vel) * (1.0 - 0.28 * soft);

        let cutoff =
            (1400.0 + 14500.0 * touch * touch + 3600.0 * key.powi(4)) * (1.0 - 0.45 * soft);
        self.tone = 1.0 - (-TAU * cutoff / sample_rate).exp();
        self.filtered = 0.0;
    }

    // Sample positions are relative to one recording. The SF2 stores guard
    // points after each loop, including the first two samples for interpolation.
    #[inline]
    fn interpolate(&self) -> f32 {
        let i = self.position as usize;
        let t = (self.position - i as f64) as f32;
        let y0 = f32::from(self.samples[i.saturating_sub(1)]);
        let y1 = f32::from(self.samples[i]);
        let y2 = f32::from(self.samples[i + 1]);
        let y3 = f32::from(self.samples[i + 2]);
        let a = 0.5 * (y2 - y0);
        let b = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
        let c = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
        y1 + t * (a + t * (b + t * c))
    }

    fn mix(&mut self, left: &mut [f32], right: &mut [f32], bend: f32, pedal: f32) {
        // The scheduler splits the range at every MIDI event, including CCs.
        let lift = if self.damped {
            0.0
        } else if self.key_held || self.sostenuto_latched {
            1.0
        } else {
            damper_lift(pedal)
        };
        let decay = self.fast_damp_mult + (self.free_decay_mult - self.fast_damp_mult) * lift;
        let tone = self.tone * (0.36 + 0.64 * lift);
        let step = self.step * f64::from(bend);
        for (l, r) in left.iter_mut().zip(right) {
            let sample = self.interpolate();
            self.filtered += tone * (sample - self.filtered);
            let signal = self.filtered * self.sustain_body_env * (1.45 / 32768.0);
            if self.ramp > 0 {
                for (value, target) in self.gain.iter_mut().zip(self.target) {
                    *value += (target - *value) / f32::from(self.ramp);
                }
                self.ramp -= 1;
            }
            *l += signal * self.pan_left * self.gain[0];
            *r += signal * self.pan_right * self.gain[1];
            self.position += step;
            if self.position >= self.loop_end {
                self.position = self.loop_start
                    + (self.position - self.loop_end) % (self.loop_end - self.loop_start);
            }
            self.sustain_body_env *= decay;
            if self.sustain_body_env < 1.5e-5 {
                self.active = false;
                break;
            }
        }
    }
}

// Hardware and host playback may use the same channel at the same time.
// The hardware bank includes separately routed pedals for each live part.
#[derive(Debug, Clone, Copy)]
struct PianoControls {
    sustain: f32,
    sostenuto: bool,
    soft: f32,
    bend: f32,
}

impl PianoControls {
    const NEUTRAL: Self = Self {
        sustain: 0.,
        sostenuto: false,
        soft: 0.,
        bend: 1.,
    };
}

/// Zero-allocation 64-voice polyphonic built-in acoustic grand piano synthesizer.
#[derive(Debug, Clone)]
pub struct BuiltInPianoProcessor {
    sample_rate: f32,
    bank: Option<&'static SoundFont>,
    voices: [PianoVoice; PIANO_MAX_VOICES],
    voice_age_seq: u64,
    controls: [[PianoControls; 16]; 2],
    master_gain: f32,
    hardware_mix: [[f32; 2]; 16],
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
            bank: None,
            voices: [PianoVoice::default(); PIANO_MAX_VOICES],
            voice_age_seq: 0,
            controls: [[PianoControls::NEUTRAL; 16]; 2],
            hardware_mix: [[1.0; 2]; 16],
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
        self.controls
            .iter()
            .map(|bank| bank[(channel & 15) as usize].sustain)
            .fold(0., f32::max)
    }

    /// Returns `true` if the sostenuto pedal (`CC66`) is currently engaged on `channel`.
    #[inline]
    #[must_use]
    pub fn sostenuto_down(&self, channel: u8) -> bool {
        self.controls
            .iter()
            .any(|bank| bank[(channel & 15) as usize].sostenuto)
    }

    /// Returns the current normalized soft pedal (`CC67`) position on `channel` (`0.0..=1.0`).
    #[inline]
    #[must_use]
    pub fn soft_pedal_norm(&self, channel: u8) -> f32 {
        self.controls
            .iter()
            .map(|bank| bank[(channel & 15) as usize].soft)
            .fold(0., f32::max)
    }

    fn allocate_voice_slot(&self, channel: u8, pitch: u8, hardware: bool) -> usize {
        // 1. Prefer reusing an inactive slot.
        if let Some(idx) = self.voices.iter().position(|v| !v.active) {
            return idx;
        }
        // 2. If the same (channel, pitch) is already ringing, steal it to avoid duplicate unison pileup.
        if let Some(idx) = self.voices.iter().position(|v| {
            v.active && v.hardware == hardware && v.channel == channel && v.pitch == pitch
        }) {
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

    fn apply_event(&mut self, kind: PluginEventKind, hardware: bool) {
        match kind {
            PluginEventKind::NoteOn {
                channel,
                pitch,
                velocity_norm,
                ..
            } => {
                let ch = channel & 0x0F;
                if velocity_norm <= 0.0 {
                    self.release_note(ch, pitch & 0x7F, hardware);
                    return;
                }
                let Some(bank) = self.bank else { return };
                // When striking the same string again under the sustain pedal,
                // let the old tail recede instead of stacking identical loops.
                for v in &mut self.voices {
                    if v.active
                        && !v.key_held
                        && v.hardware == hardware
                        && v.channel == ch
                        && v.pitch == pitch & 0x7F
                    {
                        v.damped = true;
                    }
                }
                let slot = self.allocate_voice_slot(ch, pitch & 0x7F, hardware);
                self.voice_age_seq = self.voice_age_seq.wrapping_add(1);
                let soft = self.controls[usize::from(hardware)][ch as usize].soft;
                let voice = &mut self.voices[slot];
                voice.hardware = hardware;
                voice.gain = if hardware {
                    self.hardware_mix[ch as usize]
                } else {
                    [1.0; 2]
                };
                voice.target = voice.gain;
                voice.ramp = 0;
                voice.age_counter = self.voice_age_seq;
                voice.trigger(
                    bank,
                    ch,
                    pitch & 0x7F,
                    velocity_norm,
                    soft,
                    self.sample_rate,
                );
            }
            PluginEventKind::NoteOff { channel, pitch, .. } => {
                self.release_note(channel & 0x0F, pitch & 0x7F, hardware);
            }
            PluginEventKind::ControlChange {
                channel,
                controller,
                value,
            } => {
                let ch = (channel & 0x0F) as usize;
                let norm = f32::from(value.min(127)) / 127.0;
                let state = &mut self.controls[usize::from(hardware)][ch];
                match controller {
                    CC_SUSTAIN => {
                        state.sustain = norm;
                        self.drop_dampers(ch, hardware);
                    }
                    CC_SOSTENUTO => {
                        let now_down = value >= 64;
                        let was_down = state.sostenuto;
                        state.sostenuto = now_down;
                        if now_down && !was_down {
                            // Rising edge: latch ONLY notes whose physical key is currently held.
                            for v in &mut self.voices {
                                if v.active
                                    && v.hardware == hardware
                                    && v.channel as usize == ch
                                    && v.key_held
                                {
                                    v.sostenuto_latched = true;
                                }
                            }
                        } else if !now_down && was_down {
                            // Release sostenuto latch.
                            for v in &mut self.voices {
                                if v.active && v.hardware == hardware && v.channel as usize == ch {
                                    v.sostenuto_latched = false;
                                }
                            }
                            self.drop_dampers(ch, hardware);
                        }
                    }
                    CC_SOFT => {
                        state.soft = norm;
                    }
                    CC_RESET_CONTROLLERS => {
                        *state = PianoControls::NEUTRAL;
                        for v in &mut self.voices {
                            if v.hardware == hardware && v.channel as usize == ch {
                                v.sostenuto_latched = false;
                            }
                        }
                        self.drop_dampers(ch, hardware);
                    }
                    CC_ALL_NOTES_OFF => {
                        for v in &mut self.voices {
                            if v.active && v.hardware == hardware && v.channel as usize == ch {
                                v.key_held = false;
                            }
                        }
                    }
                    CC_ALL_SOUND_OFF => {
                        for v in &mut self.voices {
                            if v.hardware == hardware && v.channel as usize == ch {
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
                self.controls[usize::from(hardware)][ch].bend = (semitones / 12.0).exp2();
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

    /// A pedal that comes all the way up ends the notes of released keys, even
    /// if it is down again at once. Files often change the pedal within 1 ms.
    fn drop_dampers(&mut self, channel: usize, hardware: bool) {
        if damper_lift(self.controls[usize::from(hardware)][channel].sustain) > 0. {
            return;
        }
        for v in &mut self.voices {
            if v.hardware == hardware
                && usize::from(v.channel) == channel
                && !v.key_held
                && !v.sostenuto_latched
            {
                v.damped = true;
            }
        }
    }

    #[inline]
    fn release_note(&mut self, channel: u8, pitch: u8, hardware: bool) {
        for v in &mut self.voices {
            if v.active
                && v.hardware == hardware
                && v.channel == channel
                && v.pitch == pitch
                && v.key_held
            {
                v.key_held = false;
            }
        }
    }

    fn render_range(&mut self, left: &mut [f32], right: &mut [f32]) {
        left.fill(0.0);
        right.fill(0.0);
        for voice in &mut self.voices {
            if voice.active {
                let ch = voice.channel as usize;
                let state = self.controls[usize::from(voice.hardware)][ch];
                voice.mix(left, right, state.bend, state.sustain);
            }
        }
        for sample in left.iter_mut().chain(right) {
            *sample = (*sample * self.master_gain).tanh();
        }
    }
}

impl RealtimeAudioProcessor for BuiltInPianoProcessor {
    fn set_hardware_mix(&mut self, gains: &[[f32; 2]; 16]) {
        if self.hardware_mix == *gains {
            return;
        }
        self.hardware_mix = *gains;
        for voice in &mut self.voices {
            if voice.active && voice.hardware && voice.target != gains[voice.channel as usize] {
                voice.target = gains[voice.channel as usize];
                voice.ramp = 64;
            }
        }
    }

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
        self.bank = Some(piano_bank()?);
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
            self.apply_event(ev.kind, ev.hardware_input);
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
        self.controls = [[PianoControls::NEUTRAL; 16]; 2];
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
    fn hardware_pedals_bend_and_release_do_not_cross_into_playback() -> Result<(), PluginError> {
        let mut piano = BuiltInPianoProcessor::new();
        piano.prepare(48_000., 256)?;
        let on = SampleAccurateEvent::note_on(0, 0, 60, 0.8);
        for hardware in [false, true] {
            piano.apply_event(on.kind, hardware);
        }
        for cc in [CC_SUSTAIN, CC_SOSTENUTO, CC_SOFT] {
            piano.apply_event(SampleAccurateEvent::control_change(0, 0, cc, 93).kind, true);
        }
        piano.apply_event(SampleAccurateEvent::pitch_bend(0, 0, 14000).kind, true);
        assert!(!piano.voices[0].sostenuto_latched);
        assert!(piano.voices[1].sostenuto_latched);
        assert_eq!(piano.controls[0][0].sustain, 0.);
        assert_eq!(piano.controls[0][0].soft, 0.);
        assert_eq!(piano.controls[0][0].bend, 1.);
        assert!(piano.controls[1][0].bend > 1.);
        assert_eq!(piano.controls[1][0].soft, 93. / 127.);
        piano.apply_event(
            SampleAccurateEvent::control_change(0, 0, CC_RESET_CONTROLLERS, 0).kind,
            true,
        );
        assert!(!piano.voices[1].sostenuto_latched);
        assert_eq!(piano.controls[1][0].bend, 1.);
        assert_eq!(piano.sustain_pedal_norm(0), 0.);
        piano.apply_event(
            SampleAccurateEvent::control_change(0, 0, CC_ALL_SOUND_OFF, 0).kind,
            true,
        );
        assert!(piano.voices[0].active && piano.voices[0].key_held);
        assert!(!piano.voices[1].active);
        Ok(())
    }

    #[test]
    fn bundled_sf2_covers_every_key_and_velocity_with_seamless_guards() -> Result<(), PluginError> {
        let bank = piano_bank()?;
        assert_eq!(bank.get_presets().len(), 1);
        assert_eq!(bank.get_sample_headers().len(), 90);
        let regions = bank.get_instruments()[0].get_regions();
        for pitch in 0..128 {
            for velocity in 1..128 {
                let mut matches = regions.iter().filter(|r| r.contains(pitch, velocity));
                let Some(region) = matches.next() else {
                    return Err(PluginError::SoundFontLoad(format!(
                        "Missing key {pitch} at {velocity}"
                    )));
                };
                assert!(matches.next().is_none());
                if (21..=108).contains(&pitch) {
                    assert!((region.get_root_key() - pitch).abs() <= 1);
                }
            }
        }
        for r in regions {
            let start = r.get_sample_start_loop() as usize;
            let end = r.get_sample_end_loop() as usize;
            let pcm = bank.get_wave_data();
            assert_eq!(&pcm[start - 8..start + 8], &pcm[end - 8..end + 8]);
        }
        Ok(())
    }

    #[test]
    fn touch_is_continuous_within_a_layer_and_selects_real_recordings() -> Result<(), PluginError> {
        let mut piano = BuiltInPianoProcessor::new();
        piano.prepare(48_000.0, 256)?;
        let strike = |p: &mut BuiltInPianoProcessor, v: u16| {
            p.reset();
            p.apply_event(
                SampleAccurateEvent::note_on_14bit(0, 0, 60, f32::from(v) / 16383.0, v).kind,
                false,
            );
            p.voices[0]
        };
        let soft = strike(&mut piano, 3000);
        let mid = strike(&mut piano, 8192);
        let next = strike(&mut piano, 8193);
        let hard = strike(&mut piano, 15000);
        assert_ne!(soft.samples.as_ptr(), mid.samples.as_ptr());
        assert_ne!(hard.samples.as_ptr(), mid.samples.as_ptr());
        assert_eq!(mid.samples.as_ptr(), next.samples.as_ptr());
        assert!(next.sustain_body_env > mid.sustain_body_env);
        assert!(next.tone > mid.tone);
        Ok(())
    }

    #[test]
    fn held_sample_loops_at_device_rate_and_restrike_releases_only_the_old_tail()
    -> Result<(), PluginError> {
        for rate in [44_100.0, 48_000.0, 96_000.0] {
            let ctx = ProcessTransportContext::new(rate);
            let mut piano = BuiltInPianoProcessor::new();
            piano.prepare(rate, 512)?;
            let mut l = [0.; 512];
            let mut r = [0.; 512];
            let on = SampleAccurateEvent::note_on(0, 0, 48, 0.65);
            piano.process(
                &mut l,
                &mut r,
                &[
                    SampleAccurateEvent::control_change(0, 0, CC_SUSTAIN, 127),
                    on,
                    SampleAccurateEvent::note_on(0, 1, 48, 0.6),
                    SampleAccurateEvent::note_off(100, 0, 48, 0.0),
                ],
                &ctx,
            );
            assert!((piano.voices[0].position * rate - 512.0 * 24_000.0).abs() < 0.01);
            for _ in 0..(rate as usize * 5 / 512) {
                piano.process(&mut l, &mut r, &[], &ctx);
            }
            assert!(rms(&l) > 0.001);
            piano.process(&mut l, &mut r, &[on], &ctx);
            assert!(piano.voices[0].damped);
            assert!(!piano.voices[1].damped);
            for _ in 0..(rate as usize * 2 / 512) {
                piano.process(&mut l, &mut r, &[], &ctx);
            }
            assert_eq!(piano.active_voice_count(), 2);
            assert!(!piano.voices[0].active);
        }
        Ok(())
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
        soft_piano.process(
            &mut soft_l,
            &mut soft_r,
            &[SampleAccurateEvent::note_on(0, 0, 60, 0.15)],
            &ctx,
        );

        let mut loud_piano = BuiltInPianoProcessor::new();
        loud_piano.prepare(48_000.0, 512)?;
        let mut loud_l = vec![0.0_f32; 512];
        let mut loud_r = vec![0.0_f32; 512];
        loud_piano.process(
            &mut loud_l,
            &mut loud_r,
            &[SampleAccurateEvent::note_on(0, 0, 60, 0.98)],
            &ctx,
        );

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
    fn a_pedal_change_within_a_millisecond_ends_old_notes_but_not_held_ones()
    -> Result<(), PluginError> {
        let ctx = ProcessTransportContext::new(48_000.0);
        let mut p = BuiltInPianoProcessor::new();
        p.prepare(48_000.0, 512)?;
        let (mut l, mut r) = ([0.0; 512], [0.0; 512]);
        let pedal = |at, value| SampleAccurateEvent::control_change(at, 0, CC_SUSTAIN, value);
        p.process(
            &mut l,
            &mut r,
            &[
                pedal(0, 127),
                SampleAccurateEvent::note_on(0, 0, 48, 0.8),
                SampleAccurateEvent::note_on(0, 0, 55, 0.8),
                SampleAccurateEvent::note_off(100, 0, 48, 0.0),
                // Half way up still keeps the note.
                pedal(200, 60),
                pedal(220, 127),
            ],
            &ctx,
        );
        assert!(!p.voices[0].damped);
        p.process(&mut l, &mut r, &[pedal(100, 0), pedal(126, 127)], &ctx);
        assert!(p.voices[0].damped && !p.voices[1].damped);
        for _ in 0..180 {
            p.process(&mut l, &mut r, &[], &ctx);
        }
        assert!(!p.voices[0].active);
        assert!(p.voices[1].active);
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
        normal.process(
            &mut nl,
            &mut nr,
            &[SampleAccurateEvent::note_on(0, 0, 60, 0.85)],
            &ctx,
        );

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
        p.process(
            &mut l,
            &mut r,
            &[SampleAccurateEvent::note_on(100, 0, 69, 0.9)],
            &ctx,
        );
        assert!(l[..100].iter().all(|&s| s == 0.0));
        assert!(rms(&l[100..]) > 0.01);

        // Trigger 80 notes (> 64 voices) -> cleanly steals without panic or NaN.
        for pitch in 21..101_u8 {
            p.process(
                &mut l,
                &mut r,
                &[SampleAccurateEvent::note_on(0, 0, pitch, 0.6)],
                &ctx,
            );
        }
        assert!(p.active_voice_count() <= PIANO_MAX_VOICES);
        assert!(l.iter().all(|s| s.is_finite()));
        assert!(r.iter().all(|s| s.is_finite()));
        Ok(())
    }
}
