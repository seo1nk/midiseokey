//! Built-in zero-latency (`PDC = 0`) stereo concert hall reverb processor.
//!
//! Implements a classic 8-comb + 4-allpass Schroeder/Freeverb stereo concert hall algorithm with
//! all delay buffers pre-allocated in [`RealtimeAudioProcessor::prepare`] for strict zero-allocation
//! real-time execution.

use crate::error::PluginError;
use crate::processor::{
    PluginCategory, PluginEventKind, PluginFormat, ProcessTransportContext,
    RealtimeAudioProcessor, SampleAccurateEvent, validate_prepare_params,
};

/// Initial reverb level in percent, shared with the control surface. About
/// 12 dB under a dense piano song, so that quiet notes stay clear.
pub const DEFAULT_WET_PERCENT: u8 = 10;
const DEFAULT_ROOM_SIZE: f32 = 0.6;

/// Parameter ID: Wet/Dry mix (`0.0` = dry, `1.0` = 100% wet).
pub const REVERB_PARAM_WET: u32 = 0;
/// Parameter ID: Room size / decay time (`0.0..=1.0`).
pub const REVERB_PARAM_ROOM_SIZE: u32 = 1;
/// Parameter ID: High-frequency damping (`0.0..=1.0`).
pub const REVERB_PARAM_DAMPING: u32 = 2;
/// Parameter ID: Stereo width (`0.0..=1.0`).
pub const REVERB_PARAM_WIDTH: u32 = 3;

// Classic Freeverb delay lengths tuned at 44.1 kHz, scaled dynamically to host sample rate.
const COMB_TUNING_44100: [usize; 8] = [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617];
const ALLPASS_TUNING_44100: [usize; 4] = [556, 441, 341, 225];
const STEREO_SPREAD_44100: usize = 23;
const INPUT_GAIN: f32 = 0.015;
const ALLPASS_FEEDBACK: f32 = 0.5;

#[derive(Debug, Clone)]
struct CombFilter {
    buffer: Vec<f32>,
    idx: usize,
    filter_store: f32,
}

impl CombFilter {
    fn new(len: usize) -> Self {
        Self {
            buffer: vec![0.0; len.max(1)],
            idx: 0,
            filter_store: 0.0,
        }
    }

    fn reset(&mut self) {
        self.buffer.fill(0.0);
        self.idx = 0;
        self.filter_store = 0.0;
    }

    #[inline]
    fn process(&mut self, input: f32, feedback: f32, damp1: f32, damp2: f32) -> f32 {
        let output = self.buffer[self.idx];
        self.filter_store = output * damp2 + self.filter_store * damp1;
        // Defensive denormal flush in addition to CPU FTZ/DAZ guard.
        if self.filter_store.abs() < 1e-20 {
            self.filter_store = 0.0;
        }
        self.buffer[self.idx] = input + self.filter_store * feedback;
        self.idx += 1;
        if self.idx >= self.buffer.len() {
            self.idx = 0;
        }
        output
    }
}

#[derive(Debug, Clone)]
struct AllpassFilter {
    buffer: Vec<f32>,
    idx: usize,
}

impl AllpassFilter {
    fn new(len: usize) -> Self {
        Self {
            buffer: vec![0.0; len.max(1)],
            idx: 0,
        }
    }

    fn reset(&mut self) {
        self.buffer.fill(0.0);
        self.idx = 0;
    }

    #[inline]
    fn process(&mut self, input: f32) -> f32 {
        let buf_out = self.buffer[self.idx];
        let output = -input + buf_out;
        self.buffer[self.idx] = input + buf_out * ALLPASS_FEEDBACK;
        self.idx += 1;
        if self.idx >= self.buffer.len() {
            self.idx = 0;
        }
        output
    }
}

/// Zero-latency (`PDC = 0`) stereo concert hall reverb effect.
#[derive(Debug, Clone)]
pub struct BuiltInReverbProcessor {
    sample_rate: f64,
    wet: f32,
    room_size: f32,
    damping: f32,
    width: f32,
    combs_l: Vec<CombFilter>,
    combs_r: Vec<CombFilter>,
    allpasses_l: Vec<AllpassFilter>,
    allpasses_r: Vec<AllpassFilter>,
}

impl Default for BuiltInReverbProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl BuiltInReverbProcessor {
    /// Creates a concert hall reverb with balanced piano defaults (`wet = 0.10`, `room = 0.60`).
    #[must_use]
    pub fn new() -> Self {
        let mut r = Self {
            sample_rate: 48_000.0,
            wet: DEFAULT_WET_PERCENT as f32 / 100.0,
            room_size: DEFAULT_ROOM_SIZE,
            damping: 0.45,
            width: 0.85,
            combs_l: Vec::new(),
            combs_r: Vec::new(),
            allpasses_l: Vec::new(),
            allpasses_r: Vec::new(),
        };
        r.allocate_lines(48_000.0);
        r
    }

    /// Sets wet mix (`0.0..=1.0`).
    #[inline]
    pub fn set_wet(&mut self, wet: f32) {
        self.wet = wet.clamp(0.0, 1.0);
    }

    /// Sets room size (`0.0..=1.0`).
    #[inline]
    pub fn set_room_size(&mut self, room_size: f32) {
        self.room_size = room_size.clamp(0.0, 1.0);
    }

    /// Sets high-frequency damping (`0.0..=1.0`).
    #[inline]
    pub fn set_damping(&mut self, damping: f32) {
        self.damping = damping.clamp(0.0, 1.0);
    }

    /// Sets stereo width (`0.0..=1.0`).
    #[inline]
    pub fn set_width(&mut self, width: f32) {
        self.width = width.clamp(0.0, 1.0);
    }

    fn allocate_lines(&mut self, sample_rate: f64) {
        let scale = sample_rate / 44_100.0;
        let spread = ((STEREO_SPREAD_44100 as f64) * scale).round().max(1.0) as usize;

        self.combs_l = COMB_TUNING_44100
            .iter()
            .map(|&n| CombFilter::new(((n as f64) * scale).round().max(1.0) as usize))
            .collect();
        self.combs_r = COMB_TUNING_44100
            .iter()
            .map(|&n| CombFilter::new(((n as f64) * scale).round().max(1.0) as usize + spread))
            .collect();
        self.allpasses_l = ALLPASS_TUNING_44100
            .iter()
            .map(|&n| AllpassFilter::new(((n as f64) * scale).round().max(1.0) as usize))
            .collect();
        self.allpasses_r = ALLPASS_TUNING_44100
            .iter()
            .map(|&n| AllpassFilter::new(((n as f64) * scale).round().max(1.0) as usize + spread))
            .collect();
    }

    fn render_range(&mut self, left: &mut [f32], right: &mut [f32]) {
        let frames = left.len().min(right.len());
        let feedback = 0.70 + 0.28 * self.room_size;
        let damp1 = self.damping * 0.45;
        let damp2 = 1.0 - damp1;
        let wet1 = self.wet * (self.width * 0.5 + 0.5) * 3.0;
        let wet2 = self.wet * ((1.0 - self.width) * 0.5) * 3.0;
        let dry = 1.0 - self.wet * 0.35;

        for i in 0..frames {
            let in_l = left[i];
            let in_r = right[i];
            let mono_in = (in_l + in_r) * INPUT_GAIN;

            let mut out_l = 0.0_f32;
            let mut out_r = 0.0_f32;
            for c in &mut self.combs_l {
                out_l += c.process(mono_in, feedback, damp1, damp2);
            }
            for c in &mut self.combs_r {
                out_r += c.process(mono_in, feedback, damp1, damp2);
            }
            for ap in &mut self.allpasses_l {
                out_l = ap.process(out_l);
            }
            for ap in &mut self.allpasses_r {
                out_r = ap.process(out_r);
            }

            left[i] = in_l * dry + out_l * wet1 + out_r * wet2;
            right[i] = in_r * dry + out_r * wet1 + out_l * wet2;
        }
    }
}

impl RealtimeAudioProcessor for BuiltInReverbProcessor {
    fn name(&self) -> &str {
        "Built-In Concert Hall Reverb"
    }

    fn category(&self) -> PluginCategory {
        PluginCategory::Effect
    }

    fn format(&self) -> PluginFormat {
        PluginFormat::BuiltIn
    }

    fn prepare(&mut self, sample_rate: f64, max_block_frames: usize) -> Result<(), PluginError> {
        validate_prepare_params(sample_rate, max_block_frames)?;
        self.sample_rate = sample_rate;
        self.allocate_lines(sample_rate);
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
            if let PluginEventKind::ParameterChange {
                param_id,
                normalized_value,
            } = ev.kind
            {
                let offset = (ev.sample_offset as usize).min(frames);
                if offset > cursor {
                    self.render_range(&mut left[cursor..offset], &mut right[cursor..offset]);
                    cursor = offset;
                }
                self.set_parameter(param_id, normalized_value);
            }
        }
        if cursor < frames {
            self.render_range(&mut left[cursor..frames], &mut right[cursor..frames]);
        }
    }

    fn reset(&mut self) {
        for c in &mut self.combs_l {
            c.reset();
        }
        for c in &mut self.combs_r {
            c.reset();
        }
        for ap in &mut self.allpasses_l {
            ap.reset();
        }
        for ap in &mut self.allpasses_r {
            ap.reset();
        }
    }

    fn latency_samples(&self) -> u32 {
        0
    }

    fn parameter_count(&self) -> usize {
        4
    }

    fn set_parameter(&mut self, param_id: u32, normalized_value: f64) {
        let v = (normalized_value as f32).clamp(0.0, 1.0);
        match param_id {
            REVERB_PARAM_WET => self.wet = v,
            REVERB_PARAM_ROOM_SIZE => self.room_size = v,
            REVERB_PARAM_DAMPING => self.damping = v,
            REVERB_PARAM_WIDTH => self.width = v,
            _ => {}
        }
    }

    fn save_state(&self) -> Result<Vec<u8>, PluginError> {
        let mut out = Vec::with_capacity(16);
        out.extend_from_slice(&self.wet.to_le_bytes());
        out.extend_from_slice(&self.room_size.to_le_bytes());
        out.extend_from_slice(&self.damping.to_le_bytes());
        out.extend_from_slice(&self.width.to_le_bytes());
        Ok(out)
    }

    fn load_state(&mut self, state: &[u8]) -> Result<(), PluginError> {
        if state.len() != 16 {
            return Err(PluginError::InvalidState(format!(
                "expected 16 bytes for reverb state, got {}",
                state.len()
            )));
        }
        self.wet = f32::from_le_bytes([state[0], state[1], state[2], state[3]]).clamp(0.0, 1.0);
        self.room_size =
            f32::from_le_bytes([state[4], state[5], state[6], state[7]]).clamp(0.0, 1.0);
        self.damping =
            f32::from_le_bytes([state[8], state[9], state[10], state[11]]).clamp(0.0, 1.0);
        self.width =
            f32::from_le_bytes([state[12], state[13], state[14], state[15]]).clamp(0.0, 1.0);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverb_is_zero_pdc_produces_stereo_tail_and_round_trips_state() -> Result<(), PluginError> {
        let mut rev = BuiltInReverbProcessor::new();
        rev.prepare(48_000.0, 512)?;
        assert_eq!(rev.latency_samples(), 0);

        let ctx = ProcessTransportContext::new(48_000.0);
        let mut l = vec![0.0_f32; 512];
        let mut r = vec![0.0_f32; 512];
        l[0] = 1.0;
        r[0] = 1.0;
        rev.process(&mut l, &mut r, &[], &ctx);

        // Process subsequent silence blocks to collect reverb tail.
        let mut tail_l = vec![0.0_f32; 512];
        let mut tail_r = vec![0.0_f32; 512];
        let mut energy = 0.0_f32;
        let mut stereo_diff = 0.0_f32;
        for _ in 0..8 {
            tail_l.fill(0.0);
            tail_r.fill(0.0);
            rev.process(&mut tail_l, &mut tail_r, &[], &ctx);
            for (&sl, &sr) in tail_l.iter().zip(tail_r.iter()) {
                assert!(sl.is_finite() && sr.is_finite());
                energy += sl * sl + sr * sr;
                stereo_diff += (sl - sr).abs();
            }
        }
        assert!(energy > 1e-4, "reverb must generate audible hall tail");
        assert!(stereo_diff > 1e-3, "reverb must produce stereo decorrelation");

        // State persistence round-trip.
        rev.set_parameter(REVERB_PARAM_WET, 0.42);
        rev.set_parameter(REVERB_PARAM_ROOM_SIZE, 0.91);
        let blob = rev.save_state()?;
        let mut rev2 = BuiltInReverbProcessor::new();
        rev2.load_state(&blob)?;
        assert!((rev2.wet - 0.42).abs() < 1e-6);
        assert!((rev2.room_size - 0.91).abs() < 1e-6);
        Ok(())
    }
}
