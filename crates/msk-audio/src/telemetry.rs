//! Lock-free atomic audio telemetry and 1st-order Delay-Locked Loop (`AudioClockDll`).
//!
//! Publishes the audio thread's authoritative sample clock, current SMF song position,
//! DLL-filtered callback anchor timestamp, active PDC latency/warning state, and stereo peak
//! meters to UI / visualization threads with zero locking and zero allocation.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Plain value snapshot of [`AudioTelemetry`] read atomically by the UI or visualizer thread.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioTelemetrySnapshot {
    /// Master cumulative audio frames rendered since stream start.
    pub total_frames_processed: u64,
    /// Current SMF song timeline position in microseconds.
    pub song_position_us: u64,
    /// DLL-filtered monotonic timestamp (microseconds) corresponding to the latest audio block anchor.
    pub callback_anchor_us: u64,
    /// Active audio stream sample rate in Hz.
    pub sample_rate: u32,
    /// Nominal audio callback buffer size in frames.
    pub buffer_frames: u32,
    /// OS driver + hardware output latency in frames (CoreAudio / ASIO / WASAPI).
    pub driver_out_latency_frames: u32,
    /// Total un-bypassed chain PDC in samples.
    pub raw_pdc_samples: u32,
    /// Effective active chain PDC in samples (reduced when Live Low-Latency FX Bypass is ON).
    pub effective_pdc_samples: u32,
    /// `true` when `raw_pdc_samples` exceeds the configured millisecond warning threshold.
    pub pdc_warning_active: bool,
    /// `true` when Live Low-Latency FX Bypass is active.
    pub live_bypass_high_pdc: bool,
    /// `true` when SMF transport is actively playing.
    pub is_playing: bool,
    /// Current left-channel linear peak amplitude (`0.0..=1.0+`).
    pub peak_left: f32,
    /// Current right-channel linear peak amplitude (`0.0..=1.0+`).
    pub peak_right: f32,
    /// Number of dropped MIDI events, including lower-priority events displaced by releases.
    pub event_drop_count: u64,
    /// Stream errors and other non-MIDI overflows.
    pub overflow_count: u64,
}

impl AudioTelemetrySnapshot {
    /// Returns total live audio output latency in frames: `buffer + driver_out + effective_pdc`.
    #[inline]
    #[must_use]
    pub const fn total_output_latency_frames(&self) -> u32 {
        self.buffer_frames
            .saturating_add(self.driver_out_latency_frames)
            .saturating_add(self.effective_pdc_samples)
    }

    /// Returns total live audio output latency in microseconds.
    #[inline]
    #[must_use]
    pub fn total_output_latency_us(&self) -> u64 {
        if self.sample_rate == 0 {
            return 0;
        }
        let frames = u64::from(self.total_output_latency_frames());
        (((frames as f64) * 1_000_000.0) / f64::from(self.sample_rate)).round() as u64
    }

    /// Returns the raw (un-bypassed) PDC in milliseconds.
    #[inline]
    #[must_use]
    pub fn raw_pdc_ms(&self) -> f32 {
        if self.sample_rate == 0 {
            return 0.0;
        }
        (self.raw_pdc_samples as f32) * 1000.0 / (self.sample_rate as f32)
    }

    /// Returns the effective active PDC in milliseconds.
    #[inline]
    #[must_use]
    pub fn effective_pdc_ms(&self) -> f32 {
        if self.sample_rate == 0 {
            return 0.0;
        }
        (self.effective_pdc_samples as f32) * 1000.0 / (self.sample_rate as f32)
    }
}

/// Shared atomic telemetry hub updated on every audio callback and read lock-free from UI/scene.
#[derive(Debug)]
pub struct AudioTelemetry {
    total_frames_processed: AtomicU64,
    song_position_us: AtomicU64,
    callback_anchor_us: AtomicU64,
    sample_rate: AtomicU32,
    buffer_frames: AtomicU32,
    driver_out_latency_frames: AtomicU32,
    raw_pdc_samples: AtomicU32,
    effective_pdc_samples: AtomicU32,
    pdc_warning_active: AtomicBool,
    live_bypass_high_pdc: AtomicBool,
    is_playing: AtomicBool,
    peak_left_bits: AtomicU32,
    peak_right_bits: AtomicU32,
    overflow_count: AtomicU64,
    event_drop_count: AtomicU64,
}

impl AudioTelemetry {
    /// Creates a new telemetry hub initialized with `sample_rate` and `buffer_frames`.
    #[must_use]
    pub fn new(sample_rate: u32, buffer_frames: u32) -> Self {
        Self {
            total_frames_processed: AtomicU64::new(0),
            song_position_us: AtomicU64::new(0),
            callback_anchor_us: AtomicU64::new(0),
            sample_rate: AtomicU32::new(sample_rate),
            buffer_frames: AtomicU32::new(buffer_frames),
            driver_out_latency_frames: AtomicU32::new(0),
            raw_pdc_samples: AtomicU32::new(0),
            effective_pdc_samples: AtomicU32::new(0),
            pdc_warning_active: AtomicBool::new(false),
            live_bypass_high_pdc: AtomicBool::new(false),
            is_playing: AtomicBool::new(false),
            peak_left_bits: AtomicU32::new(0.0_f32.to_bits()),
            peak_right_bits: AtomicU32::new(0.0_f32.to_bits()),
            overflow_count: AtomicU64::new(0),
            event_drop_count: AtomicU64::new(0),
        }
    }

    /// Reads an atomic snapshot of all audio engine telemetry fields.
    #[must_use]
    pub fn snapshot(&self) -> AudioTelemetrySnapshot {
        AudioTelemetrySnapshot {
            total_frames_processed: self.total_frames_processed.load(Ordering::Acquire),
            song_position_us: self.song_position_us.load(Ordering::Acquire),
            callback_anchor_us: self.callback_anchor_us.load(Ordering::Acquire),
            sample_rate: self.sample_rate.load(Ordering::Relaxed),
            buffer_frames: self.buffer_frames.load(Ordering::Relaxed),
            driver_out_latency_frames: self.driver_out_latency_frames.load(Ordering::Relaxed),
            raw_pdc_samples: self.raw_pdc_samples.load(Ordering::Acquire),
            effective_pdc_samples: self.effective_pdc_samples.load(Ordering::Acquire),
            pdc_warning_active: self.pdc_warning_active.load(Ordering::Acquire),
            live_bypass_high_pdc: self.live_bypass_high_pdc.load(Ordering::Acquire),
            is_playing: self.is_playing.load(Ordering::Acquire),
            peak_left: f32::from_bits(self.peak_left_bits.load(Ordering::Relaxed)),
            peak_right: f32::from_bits(self.peak_right_bits.load(Ordering::Relaxed)),
            overflow_count: self.overflow_count.load(Ordering::Relaxed),
            event_drop_count: self.event_drop_count.load(Ordering::Relaxed),
        }
    }

    /// Publishes stream configuration (`sample_rate`, `buffer_frames`, `driver_out_latency_frames`).
    #[inline]
    pub fn set_stream_info(
        &self,
        sample_rate: u32,
        buffer_frames: u32,
        driver_out_latency_frames: u32,
    ) {
        self.sample_rate.store(sample_rate, Ordering::Relaxed);
        self.buffer_frames.store(buffer_frames, Ordering::Relaxed);
        self.driver_out_latency_frames
            .store(driver_out_latency_frames, Ordering::Relaxed);
    }

    pub(crate) fn set_buffer_frames(&self, frames: u32) {
        self.buffer_frames.store(frames, Ordering::Relaxed);
    }

    /// Updates driver hardware output latency in frames.
    #[inline]
    pub fn set_driver_out_latency_frames(&self, frames: u32) {
        self.driver_out_latency_frames
            .store(frames, Ordering::Relaxed);
    }

    /// Publishes updated PDC status from `SlotArena`.
    #[inline]
    pub fn publish_pdc(
        &self,
        raw_pdc_samples: u32,
        effective_pdc_samples: u32,
        warning_active: bool,
        live_bypass_active: bool,
    ) {
        self.raw_pdc_samples
            .store(raw_pdc_samples, Ordering::Release);
        self.effective_pdc_samples
            .store(effective_pdc_samples, Ordering::Release);
        self.pdc_warning_active
            .store(warning_active, Ordering::Release);
        self.live_bypass_high_pdc
            .store(live_bypass_active, Ordering::Release);
    }

    /// Publishes per-block master sample clock, song timeline, anchor timestamp, and stereo peaks.
    #[inline]
    pub fn publish_block(
        &self,
        total_frames: u64,
        song_position_us: u64,
        callback_anchor_us: u64,
        is_playing: bool,
        peak_left: f32,
        peak_right: f32,
    ) {
        self.callback_anchor_us
            .store(callback_anchor_us, Ordering::Release);
        self.song_position_us
            .store(song_position_us, Ordering::Release);
        self.is_playing.store(is_playing, Ordering::Release);
        self.peak_left_bits
            .store(peak_left.to_bits(), Ordering::Relaxed);
        self.peak_right_bits
            .store(peak_right.to_bits(), Ordering::Relaxed);
        // Release store on `total_frames_processed` publishes the latest frame boundary.
        self.total_frames_processed
            .store(total_frames, Ordering::Release);
    }

    pub(crate) fn record_event_drops(&self, count: u64) {
        if count != 0 {
            self.event_drop_count.fetch_add(count, Ordering::Relaxed);
        }
    }

    /// Increments the stream overflow diagnostic counter.
    #[inline]
    pub fn record_overflow(&self, count: u64) {
        self.overflow_count.fetch_add(count, Ordering::Relaxed);
    }
}

/// First-order Delay-Locked Loop (DLL) smoothing OS audio callback timing jitter
/// (`docs/architecture.md` §5.1).
#[derive(Debug, Clone, Copy)]
pub struct AudioClockDll {
    initialized: bool,
    filtered_us: f64,
    alpha: f64,
}

impl Default for AudioClockDll {
    fn default() -> Self {
        Self::new(0.08)
    }
}

impl AudioClockDll {
    /// Creates a DLL filter with smoothing coefficient `alpha` in `(0.0, 1.0]` (default `0.08`).
    #[must_use]
    pub fn new(alpha: f64) -> Self {
        Self {
            initialized: false,
            filtered_us: 0.0,
            alpha: alpha.clamp(0.005, 1.0),
        }
    }

    /// Updates the DLL with the measured callback timestamp (`measured_us`) and expected block
    /// duration (`block_frames / sample_rate`), returning the jitter-filtered anchor in microseconds.
    #[inline]
    pub fn update(&mut self, measured_us: u64, block_frames: usize, sample_rate: u32) -> u64 {
        let meas = measured_us as f64;
        if !self.initialized || sample_rate == 0 {
            self.initialized = true;
            self.filtered_us = meas;
            return measured_us;
        }
        let expected_step_us = ((block_frames as f64) * 1_000_000.0) / f64::from(sample_rate);
        let predicted = self.filtered_us + expected_step_us;
        let error = meas - predicted;
        // Re-lock immediately on large discontinuities (e.g., sleep/wake or offline jumps > 100 ms).
        if error.abs() > 100_000.0 {
            self.filtered_us = meas;
        } else {
            self.filtered_us = predicted + self.alpha * error;
        }
        self.filtered_us.round().max(0.0) as u64
    }

    /// Resets the DLL state.
    #[inline]
    pub fn reset(&mut self) {
        self.initialized = false;
        self.filtered_us = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_publishes_and_computes_total_latency_atomically() {
        let t = AudioTelemetry::new(48_000, 128);
        t.set_driver_out_latency_frames(256);
        t.publish_pdc(2048, 2048, true, false);
        t.publish_block(9600, 200_000, 1_500_000, true, 0.72, 0.68);

        let snap = t.snapshot();
        assert_eq!(snap.total_frames_processed, 9600);
        assert_eq!(snap.song_position_us, 200_000);
        assert_eq!(snap.callback_anchor_us, 1_500_000);
        assert_eq!(snap.total_output_latency_frames(), 128 + 256 + 2048);
        assert!(snap.pdc_warning_active);
        assert!(!snap.live_bypass_high_pdc);
        assert!((snap.peak_left - 0.72).abs() < 1e-6);
        assert!((snap.peak_right - 0.68).abs() < 1e-6);
    }

    #[test]
    fn dll_smooths_callback_jitter_and_relocks_on_large_jump() {
        let mut dll = AudioClockDll::new(0.1);
        let a0 = dll.update(10_000, 128, 48_000);
        assert_eq!(a0, 10_000);
        // Expected next at 10_000 + 2666.67 = 12_667; inject +600 us jitter -> should smooth strongly.
        let a1 = dll.update(13_267, 128, 48_000);
        assert!(a1 > 12_667 && a1 < 12_800, "unexpected smoothed value {a1}");

        // Large jump (> 100ms) re-locks immediately.
        let a2 = dll.update(500_000, 128, 48_000);
        assert_eq!(a2, 500_000);
    }
}
