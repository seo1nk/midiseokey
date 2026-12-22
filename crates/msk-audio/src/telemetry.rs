//! Lock-free atomic audio telemetry and 1st-order Delay-Locked Loop (`AudioClockDll`).
//!
//! Publishes the audio thread's authoritative sample clock, current SMF song position,
//! DLL-filtered callback anchor timestamp, active PDC latency/warning state, and stereo peak
//! meters to UI / visualization threads with zero locking and zero allocation.

use crate::arena::PdcStatus;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Plain value snapshot of [`AudioTelemetry`] read atomically by the UI or visualizer thread.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioTelemetrySnapshot {
    /// FIFO commands consumed before rendering this block.
    pub processed_commands: u64,
    /// Out-of-band panic generation applied before rendering this block.
    pub panic_generation: u64,
    /// Master cumulative audio frames rendered since stream start.
    pub total_frames_processed: u64,
    /// Stream frame at the start of the block, corresponding to callback_anchor_us.
    pub anchor_frame: u64,
    /// SMF position at the same instant as callback_anchor_us.
    pub anchor_song_us: u64,
    /// Playback speed applied to this generation.
    pub playback_speed: f64,
    /// Changes at every play, pause, seek, speed change, loop wrap or song load.
    pub transport_revision: u64,
    /// Monotonic time at which this revision took effect, on the same clock as
    /// callback_anchor_us. A loop wrap inside a block keeps its exact instant.
    pub transport_start_us: u64,
    /// Transport state at the start of the block. Unlike is_playing it stays
    /// true for the block in which the song ends.
    pub transport_playing: bool,
    /// Enabled A-B loop applied to this block.
    pub loop_range_us: Option<(u64, u64)>,
    /// SMF position at the end of the block in microseconds.
    pub song_position_us: u64,
    /// DLL-filtered monotonic timestamp (microseconds) corresponding to the latest audio block anchor.
    pub callback_anchor_us: u64,
    /// Active audio stream sample rate in Hz.
    pub sample_rate: u32,
    /// True after the first rendered block on this output, including same-rate switches.
    pub has_measured_buffer: bool,
    /// Callback size in frames, seeded with the request until the first block.
    pub buffer_frames: u32,
    /// OS driver + hardware output latency in frames (CoreAudio / ASIO / WASAPI).
    pub driver_out_latency_frames: u32,
    /// Instrument latency in samples, unaffected by the live FX bypass.
    pub instrument_pdc_samples: u32,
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
    /// Session counters are independent of block publication so errors remain
    /// visible even when the output device stops delivering callbacks.
    /// Counts dropped MIDI events, including events displaced by releases.
    pub event_drop_count: u64,
    /// Device callbacks whose processing exceeded their audio duration this session.
    pub deadline_miss_count: u64,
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

#[derive(Clone, Copy, Default)]
pub(crate) struct Transport {
    pub revision: u64,
    pub start_us: u64,
    pub playing: bool,
    pub loop_range_us: Option<(u64, u64)>,
}

pub(crate) struct BlockTelemetry {
    pub processed_commands: u64,
    pub panic_generation: u64,
    pub total_frames: u64,
    pub anchor_frame: u64,
    pub anchor_song_us: u64,
    pub playback_speed: f64,
    pub transport: Transport,
    pub song_position_us: u64,
    pub callback_anchor_us: u64,
    pub buffer_frames: u32,
    pub is_playing: bool,
    pub peaks: [f32; 2],
    pub pdc: PdcStatus,
}

/// Shared atomic telemetry hub updated on every audio callback and read lock-free from UI/scene.
#[derive(Debug)]
pub struct AudioTelemetry {
    generation: AtomicU64,
    deadline_miss_count: AtomicU64,
    instrument_pdc_samples: AtomicU32,
    has_measured_buffer: AtomicBool,
    processed_commands: AtomicU64,
    panic_generation: AtomicU64,
    anchor_frame: AtomicU64,
    anchor_song_us: AtomicU64,
    speed_bits: AtomicU64,
    transport_revision: AtomicU64,
    transport_start_us: AtomicU64,
    transport_playing: AtomicBool,
    // Equal bounds mean no loop.
    loop_range_us: [AtomicU64; 2],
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
            generation: AtomicU64::new(0),
            deadline_miss_count: AtomicU64::new(0),
            instrument_pdc_samples: AtomicU32::new(0),
            has_measured_buffer: AtomicBool::new(false),
            processed_commands: AtomicU64::new(0),
            panic_generation: AtomicU64::new(0),
            anchor_frame: AtomicU64::new(0),
            anchor_song_us: AtomicU64::new(0),
            speed_bits: AtomicU64::new(1.0_f64.to_bits()),
            transport_revision: AtomicU64::new(0),
            transport_start_us: AtomicU64::new(0),
            transport_playing: AtomicBool::new(false),
            loop_range_us: [AtomicU64::new(0), AtomicU64::new(0)],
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

    /// Reads a consistent block snapshot plus independent session counters.
    #[must_use]
    pub fn snapshot(&self) -> AudioTelemetrySnapshot {
        loop {
            let before = self.generation.load(Ordering::SeqCst);
            if before & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let snapshot = AudioTelemetrySnapshot {
                processed_commands: self.processed_commands.load(Ordering::SeqCst),
                deadline_miss_count: self.deadline_miss_count.load(Ordering::SeqCst),
                instrument_pdc_samples: self.instrument_pdc_samples.load(Ordering::SeqCst),
                has_measured_buffer: self.has_measured_buffer.load(Ordering::SeqCst),
                panic_generation: self.panic_generation.load(Ordering::SeqCst),
                anchor_frame: self.anchor_frame.load(Ordering::SeqCst),
                anchor_song_us: self.anchor_song_us.load(Ordering::SeqCst),
                playback_speed: f64::from_bits(self.speed_bits.load(Ordering::SeqCst)),
                transport_revision: self.transport_revision.load(Ordering::SeqCst),
                transport_start_us: self.transport_start_us.load(Ordering::SeqCst),
                transport_playing: self.transport_playing.load(Ordering::SeqCst),
                loop_range_us: {
                    let [a, b] = self
                        .loop_range_us
                        .each_ref()
                        .map(|v| v.load(Ordering::SeqCst));
                    (a < b).then_some((a, b))
                },
                total_frames_processed: self.total_frames_processed.load(Ordering::SeqCst),
                song_position_us: self.song_position_us.load(Ordering::SeqCst),
                callback_anchor_us: self.callback_anchor_us.load(Ordering::SeqCst),
                sample_rate: self.sample_rate.load(Ordering::SeqCst),
                buffer_frames: self.buffer_frames.load(Ordering::SeqCst),
                driver_out_latency_frames: self.driver_out_latency_frames.load(Ordering::SeqCst),
                raw_pdc_samples: self.raw_pdc_samples.load(Ordering::SeqCst),
                effective_pdc_samples: self.effective_pdc_samples.load(Ordering::SeqCst),
                pdc_warning_active: self.pdc_warning_active.load(Ordering::SeqCst),
                live_bypass_high_pdc: self.live_bypass_high_pdc.load(Ordering::SeqCst),
                is_playing: self.is_playing.load(Ordering::SeqCst),
                peak_left: f32::from_bits(self.peak_left_bits.load(Ordering::SeqCst)),
                peak_right: f32::from_bits(self.peak_right_bits.load(Ordering::SeqCst)),
                overflow_count: self.overflow_count.load(Ordering::SeqCst),
                event_drop_count: self.event_drop_count.load(Ordering::SeqCst),
            };
            if self.generation.load(Ordering::SeqCst) == before {
                return snapshot;
            }
        }
    }

    // The UI owns the kernel exclusively while moving it between callbacks.
    pub(crate) fn switch_output(&self, rate: u32, buffer: u32, latency: u32, pdc: PdcStatus) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        if self.sample_rate.swap(rate, Ordering::SeqCst) != rate {
            self.total_frames_processed.store(0, Ordering::SeqCst);
            self.anchor_frame.store(0, Ordering::SeqCst);
            self.callback_anchor_us.store(0, Ordering::SeqCst);
            self.is_playing.store(false, Ordering::SeqCst);
            self.transport_playing.store(false, Ordering::SeqCst);
            self.peak_left_bits.store(0, Ordering::SeqCst);
            self.peak_right_bits.store(0, Ordering::SeqCst);
            self.publish_pdc(pdc);
        }
        self.has_measured_buffer.store(false, Ordering::SeqCst);
        self.buffer_frames.store(buffer, Ordering::SeqCst);
        self.set_driver_out_latency_frames(latency);
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn set_driver_out_latency_frames(&self, frames: u32) {
        self.driver_out_latency_frames
            .store(frames, Ordering::SeqCst);
    }

    // Single writer (the stream kernel). All payload accesses participate in the
    // same total order as the sequence checks. Only readers ever retry.
    pub(crate) fn publish_block(&self, block: BlockTelemetry) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.processed_commands
            .store(block.processed_commands, Ordering::SeqCst);
        self.panic_generation
            .store(block.panic_generation, Ordering::SeqCst);
        self.total_frames_processed
            .store(block.total_frames, Ordering::SeqCst);
        self.anchor_frame
            .store(block.anchor_frame, Ordering::SeqCst);
        self.anchor_song_us
            .store(block.anchor_song_us, Ordering::SeqCst);
        self.speed_bits
            .store(block.playback_speed.to_bits(), Ordering::SeqCst);
        self.transport_revision
            .store(block.transport.revision, Ordering::SeqCst);
        self.transport_start_us
            .store(block.transport.start_us, Ordering::SeqCst);
        self.transport_playing
            .store(block.transport.playing, Ordering::SeqCst);
        let (a, b) = block.transport.loop_range_us.unwrap_or_default();
        self.loop_range_us[0].store(a, Ordering::SeqCst);
        self.loop_range_us[1].store(b, Ordering::SeqCst);
        self.song_position_us
            .store(block.song_position_us, Ordering::SeqCst);
        self.callback_anchor_us
            .store(block.callback_anchor_us, Ordering::SeqCst);
        self.buffer_frames
            .store(block.buffer_frames, Ordering::SeqCst);
        self.has_measured_buffer
            .store(block.buffer_frames != 0, Ordering::SeqCst);
        self.is_playing.store(block.is_playing, Ordering::SeqCst);
        self.peak_left_bits.store(block.peaks[0].to_bits(), Ordering::SeqCst);
        self.peak_right_bits.store(block.peaks[1].to_bits(), Ordering::SeqCst);
        self.publish_pdc(block.pdc);
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    fn publish_pdc(&self, pdc: PdcStatus) {
        self.instrument_pdc_samples
            .store(pdc.instrument_pdc_samples, Ordering::SeqCst);
        self.raw_pdc_samples
            .store(pdc.raw_total_pdc_samples, Ordering::SeqCst);
        self.effective_pdc_samples
            .store(pdc.effective_pdc_samples, Ordering::SeqCst);
        self.pdc_warning_active
            .store(pdc.warning_active, Ordering::SeqCst);
        self.live_bypass_high_pdc
            .store(pdc.live_bypass_active, Ordering::SeqCst);
    }

    // Once per full device buffer, including splitting and sample conversion.
    // Compare in integer nanoseconds without rounding the period to whole milliseconds.
    pub(crate) fn finish_callback(&self, frames: usize, elapsed: std::time::Duration) {
        let rate = self.sample_rate.load(Ordering::Relaxed);
        if frames != 0 && elapsed.as_nanos() * u128::from(rate) > frames as u128 * 1_000_000_000 {
            self.deadline_miss_count.fetch_add(1, Ordering::Relaxed);
        }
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
    previous_duration_us: Option<f64>,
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
            previous_duration_us: None,
            filtered_us: 0.0,
            alpha: alpha.clamp(0.005, 1.0),
        }
    }

    /// Updates the DLL with the measured callback timestamp (`measured_us`) and expected block
    /// duration (`block_frames / sample_rate`), returning the jitter-filtered anchor in microseconds.
    #[inline]
    pub fn update(&mut self, measured_us: u64, block_frames: usize, sample_rate: u32) -> u64 {
        let meas = measured_us as f64;
        // The measured instant is the START of this callback. Only the
        // preceding callback's actual frame count has elapsed since the last one.
        let duration = (sample_rate != 0).then(|| block_frames as f64 * 1_000_000.0 / f64::from(sample_rate));
        let previous = std::mem::replace(&mut self.previous_duration_us, duration);
        let (Some(expected_step_us), Some(_)) = (previous, duration) else {
            self.filtered_us = meas;
            return measured_us;
        };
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
        self.previous_duration_us = None;
        self.filtered_us = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_survive_a_stopped_callback() {
        let hub = AudioTelemetry::new(48_000, 128);
        hub.record_event_drops(3);
        hub.record_overflow(1);
        let snapshot = hub.snapshot();
        assert_eq!(snapshot.event_drop_count, 3);
        assert_eq!(snapshot.overflow_count, 1);
        assert!(!snapshot.has_measured_buffer);
    }

    #[test]
    fn deadlines_use_the_full_callback_and_actual_rate() {
        use std::time::Duration;
        let hub = AudioTelemetry::new(48_000, 128);
        assert!(!hub.snapshot().has_measured_buffer);
        hub.finish_callback(0, Duration::from_millis(5));
        hub.finish_callback(240, Duration::from_millis(5));
        hub.finish_callback(512, Duration::from_millis(10));
        assert_eq!(hub.snapshot().deadline_miss_count, 0);
        hub.finish_callback(240, Duration::from_nanos(5_000_001));
        hub.finish_callback(64, Duration::from_millis(2));
        let snapshot = hub.snapshot();
        assert_eq!(snapshot.deadline_miss_count, 2);
        assert_eq!(snapshot.overflow_count, 0);
        assert_eq!(snapshot.event_drop_count, 0);
    }

    #[test]
    fn concurrent_readers_never_mix_pdc_peaks_and_clock_generations() {
        let hub = AudioTelemetry::new(48_000, 0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for n in 1..=20_000_u32 {
                    hub.publish_block(BlockTelemetry {
                        processed_commands: u64::from(n),
                        panic_generation: u64::from(n),
                        total_frames: u64::from(n),
                        anchor_frame: 0,
                        anchor_song_us: u64::from(n),
                        playback_speed: 1.0,
                        transport: Transport::default(),
                        song_position_us: u64::from(n) * 2,
                        callback_anchor_us: u64::from(n) * 3,
                        buffer_frames: n,
                        is_playing: n % 2 == 1,
                        peaks: [n as f32, -(n as f32)],
                        pdc: PdcStatus {
                            instrument_pdc_samples: n,
                            raw_total_pdc_samples: n * 2, effective_pdc_samples: n,
                            raw_pdc_ms: 0.0, effective_pdc_ms: 0.0,
                            warning_active: n % 2 == 1, live_bypass_active: false,
                        },
                    });
                }
            });
            loop {
                let snap = hub.snapshot();
                let n = snap.total_frames_processed;
                assert_eq!(u64::from(snap.instrument_pdc_samples), n);
                assert_eq!(snap.processed_commands, n);
                assert_eq!(snap.panic_generation, n);
                assert_eq!(snap.song_position_us, n * 2);
                assert_eq!(snap.callback_anchor_us, n * 3);
                assert_eq!(snap.anchor_song_us, n);
                assert_eq!(snap.buffer_frames, n as u32);
                assert_eq!(snap.raw_pdc_samples, n as u32 * 2);
                assert_eq!(snap.effective_pdc_samples, n as u32);
                assert_eq!(snap.pdc_warning_active, snap.is_playing);
                assert_eq!(snap.peak_left, n as f32);
                assert_eq!(snap.peak_right, -(n as f32));
                if n == 20_000 { break; }
            }
        });
    }

    #[test]
    fn variable_blocks_predict_start_from_previous_frame_count() {
        let mut dll = AudioClockDll::default();
        assert_eq!(dll.update(0, 17, 48_000), 0);
        assert!(dll.update(354, 2048, 48_000).abs_diff(354) < 500);
        assert!(dll.update(43_021, 17, 48_000).abs_diff(43_021) <= 1);
    }

    #[test]
    fn telemetry_publishes_and_computes_total_latency_atomically() {
        let t = AudioTelemetry::new(48_000, 128);
        t.set_driver_out_latency_frames(256);
        t.publish_block(BlockTelemetry {
            processed_commands: 0,
            panic_generation: 0,
            total_frames: 9600,
            anchor_frame: 9472,
            anchor_song_us: 197_333,
            playback_speed: 1.0,
            transport: Transport::default(),
            song_position_us: 200_000,
            callback_anchor_us: 1_500_000,
            buffer_frames: 128,
            is_playing: true,
            peaks: [0.72, 0.68],
            pdc: PdcStatus {
                instrument_pdc_samples: 0,
                raw_total_pdc_samples: 2048,
                effective_pdc_samples: 2048,
                raw_pdc_ms: 42.67,
                effective_pdc_ms: 42.67,
                warning_active: true,
                live_bypass_active: false,
            },
        });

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
