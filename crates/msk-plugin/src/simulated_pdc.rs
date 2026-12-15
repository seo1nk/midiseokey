//! Simulated high-PDC (Plugin Delay Compensation) effect processor for latency warning,
//! Live Low-Latency FX Bypass, and A/V synchronization verification.
//!
//! Introduces an exact sample-accurate stereo delay of `pdc_samples` (default `2048`, ~42.7 ms at
//! 48 kHz) using a pre-allocated ring buffer with zero allocation in `process`.

use crate::error::PluginError;
use crate::processor::{
    PluginCategory, PluginFormat, ProcessTransportContext, RealtimeAudioProcessor,
    SampleAccurateEvent, validate_prepare_params,
};

/// Default simulated high-PDC latency in samples (`2048` samples ≈ `42.67 ms` at 48 kHz).
pub const DEFAULT_SIMULATED_PDC_SAMPLES: u32 = 2048;

/// Stereo linear-phase delay simulator reporting exact `latency_samples() == pdc_samples`.
#[derive(Debug, Clone)]
pub struct SimulatedHighPdcFxProcessor {
    name: String,
    pdc_samples: u32,
    ring_l: Vec<f32>,
    ring_r: Vec<f32>,
    cursor: usize,
}

impl Default for SimulatedHighPdcFxProcessor {
    fn default() -> Self {
        Self::new(DEFAULT_SIMULATED_PDC_SAMPLES)
    }
}

impl SimulatedHighPdcFxProcessor {
    /// Creates a simulated high-PDC effect introducing an exact `pdc_samples` stereo delay.
    #[must_use]
    pub fn new(pdc_samples: u32) -> Self {
        let cap = (pdc_samples as usize).max(1);
        Self {
            name: format!("Simulated High-PDC FX ({pdc_samples} smp)"),
            pdc_samples,
            ring_l: vec![0.0; cap],
            ring_r: vec![0.0; cap],
            cursor: 0,
        }
    }
}

impl RealtimeAudioProcessor for SimulatedHighPdcFxProcessor {
    fn name(&self) -> &str {
        &self.name
    }

    fn category(&self) -> PluginCategory {
        PluginCategory::Effect
    }

    fn format(&self) -> PluginFormat {
        PluginFormat::BuiltIn
    }

    fn prepare(&mut self, sample_rate: f64, max_block_frames: usize) -> Result<(), PluginError> {
        validate_prepare_params(sample_rate, max_block_frames)?;
        let cap = (self.pdc_samples as usize).max(1);
        if self.ring_l.len() != cap {
            self.ring_l.resize(cap, 0.0);
            self.ring_r.resize(cap, 0.0);
        }
        self.reset();
        Ok(())
    }

    fn process(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        _events: &[SampleAccurateEvent],
        _transport: &ProcessTransportContext,
    ) {
        let delay = self.pdc_samples as usize;
        if delay == 0 {
            return;
        }
        let frames = left.len().min(right.len());
        let mut idx = self.cursor;
        for i in 0..frames {
            let delayed_l = self.ring_l[idx];
            let delayed_r = self.ring_r[idx];
            self.ring_l[idx] = left[i];
            self.ring_r[idx] = right[i];
            left[i] = delayed_l;
            right[i] = delayed_r;
            idx += 1;
            if idx >= delay {
                idx = 0;
            }
        }
        self.cursor = idx;
    }

    fn reset(&mut self) {
        self.ring_l.fill(0.0);
        self.ring_r.fill(0.0);
        self.cursor = 0;
    }

    fn latency_samples(&self) -> u32 {
        self.pdc_samples
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simulated_high_pdc_delays_impulse_by_exact_sample_count() -> Result<(), PluginError> {
        let pdc = 2048_u32;
        let mut fx = SimulatedHighPdcFxProcessor::new(pdc);
        fx.prepare(48_000.0, 512)?;
        assert_eq!(fx.latency_samples(), pdc);

        let ctx = ProcessTransportContext::new(48_000.0);
        let mut output_l = Vec::new();
        let mut l = vec![0.0_f32; 512];
        let mut r = vec![0.0_f32; 512];

        // Inject impulse at sample 17 of block 0.
        l[17] = 1.0;
        r[17] = -0.5;
        fx.process(&mut l, &mut r, &[], &ctx);
        output_l.extend_from_slice(&l);

        // Process 5 more zero blocks (total 3072 samples).
        for _ in 0..5 {
            l.fill(0.0);
            r.fill(0.0);
            fx.process(&mut l, &mut r, &[], &ctx);
            output_l.extend_from_slice(&l);
        }

        let expected_idx = 17 + pdc as usize;
        for (i, &val) in output_l.iter().enumerate() {
            if i == expected_idx {
                assert!((val - 1.0).abs() < 1e-6, "impulse missing at {expected_idx}");
            } else {
                assert!(val.abs() < 1e-6, "unexpected non-zero sample {val} at {i}");
            }
        }
        Ok(())
    }
}
