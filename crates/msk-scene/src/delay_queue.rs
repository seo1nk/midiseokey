//! Asymmetric live A/V sync delay queue (`LiveVisualDelayQueue`) and live note span tracker.
//!
//! Per `docs/architecture.md` §5.2:
//! - Audio path has zero artificial delay so the performer hears the instrument with minimum latency.
//! - Visual path delays live MIDI events by:
//!   `t_emit = t_midi_in + max(0, L_audio_live - L_gpu + delta_obs)`
//!   where `L_audio_live = (buffer_frames + driver_out_frames + pdc_frames) / sample_rate`.

use crate::error::SceneError;
use msk_core::{
    CC_SUSTAIN, Cc88StateMachine, ParsedMidiMessage, ResolvedMidiEvent, TimestampedMidiEvent,
};
use serde::{Deserialize, Serialize};

/// Default fixed capacity of [`LiveVisualDelayQueue`] (power of two, zero-alloc push/drain).
pub const DEFAULT_DELAY_QUEUE_CAPACITY: usize = 4096;

/// Audio/video timing parameters for live asymmetric visual synchronization.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LiveSyncTiming {
    /// Audio device sample rate in Hz (e.g., `48_000`).
    pub sample_rate: u32,
    /// Audio callback buffer size in frames (e.g., `128`).
    pub buffer_frames: u32,
    /// OS driver + hardware output latency in frames (CoreAudio/ASIO/WASAPI).
    pub driver_out_frames: u32,
    /// Total Plugin Delay Compensation (PDC) frames across the active plugin chain.
    pub pdc_frames: u32,
    /// Estimated GPU presentation latency in microseconds (approximately `1_000_000 / fps`).
    pub gpu_frame_us: u64,
    /// User-configurable OBS pipeline offset in milliseconds (`-100.0..=+300.0`, default `0.0`).
    pub obs_visual_offset_ms: f32,
}

impl LiveSyncTiming {
    /// Creates a new timing configuration with validated sample rate.
    pub fn new(
        sample_rate: u32,
        buffer_frames: u32,
        driver_out_frames: u32,
        pdc_frames: u32,
        gpu_frame_us: u64,
        obs_visual_offset_ms: f32,
    ) -> Result<Self, SceneError> {
        if sample_rate == 0 {
            return Err(SceneError::ZeroSampleRate);
        }
        Ok(Self {
            sample_rate,
            buffer_frames,
            driver_out_frames,
            pdc_frames,
            gpu_frame_us,
            obs_visual_offset_ms: obs_visual_offset_ms.clamp(-100.0, 300.0),
        })
    }

    /// Computes total live audio output latency `L_audio_live` in microseconds.
    #[must_use]
    pub fn audio_latency_us(&self) -> u64 {
        if self.sample_rate == 0 {
            return 0;
        }
        let total_frames = u64::from(self.buffer_frames)
            .saturating_add(u64::from(self.driver_out_frames))
            .saturating_add(u64::from(self.pdc_frames));
        (((total_frames as f64) * 1_000_000.0) / f64::from(self.sample_rate)).round() as u64
    }

    /// Computes effective live visual delay `max(0, L_audio_live - L_gpu + delta_obs)` in microseconds.
    #[must_use]
    pub fn effective_visual_delay_us(&self) -> u64 {
        let audio_us = self.audio_latency_us() as i64;
        let gpu_us = self.gpu_frame_us as i64;
        let obs_us = (f64::from(self.obs_visual_offset_ms) * 1_000.0).round() as i64;
        let net = audio_us.saturating_sub(gpu_us).saturating_add(obs_us);
        if net <= 0 { 0 } else { net as u64 }
    }

    /// Computes the emission timestamp `t_emit` for a MIDI event stamped at `midi_in_us`.
    #[inline]
    #[must_use]
    pub fn emit_timestamp_us(&self, midi_in_us: u64) -> u64 {
        midi_in_us.saturating_add(self.effective_visual_delay_us())
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ScheduledVisualEvent {
    emit_us: u64,
    event: TimestampedMidiEvent,
}

/// Fixed-capacity ring queue delaying live MIDI visual events to match speaker/OBS audio output.
///
/// Guarantees zero heap allocation on [`Self::push`] and [`Self::drain_ready`], and enforces
/// non-decreasing emission order even if PDC or OBS offset decreases dynamically mid-performance.
#[derive(Debug, Clone)]
pub struct LiveVisualDelayQueue {
    ring: Box<[ScheduledVisualEvent]>,
    capacity: usize,
    head: usize,
    len: usize,
    last_emit_us: u64,
}

impl Default for LiveVisualDelayQueue {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_DELAY_QUEUE_CAPACITY)
    }
}

impl LiveVisualDelayQueue {
    /// Creates a delay queue with fixed `capacity` (minimum `16`).
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(16);
        let ring = vec![ScheduledVisualEvent::default(); cap].into_boxed_slice();
        Self {
            ring,
            capacity: cap,
            head: 0,
            len: 0,
            last_emit_us: 0,
        }
    }

    /// Returns the fixed capacity of the queue.
    #[inline]
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns the number of events currently awaiting emission.
    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if no delayed events are queued.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Clears all queued events and resets monotonic tracking.
    #[inline]
    pub fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
        self.last_emit_us = 0;
    }

    /// Returns the next scheduled emission timestamp, if the queue is non-empty.
    #[inline]
    #[must_use]
    pub fn peek_next_emit_us(&self) -> Option<u64> {
        if self.len == 0 {
            None
        } else {
            Some(self.ring[self.head].emit_us)
        }
    }

    /// Enqueues a live MIDI event scheduled according to `timing`.
    ///
    /// Returns the effective `emit_us` assigned to the event.
    pub fn push(
        &mut self,
        mut event: TimestampedMidiEvent,
        timing: &LiveSyncTiming,
    ) -> Result<u64, SceneError> {
        if self.len >= self.capacity {
            return Err(SceneError::DelayQueueFull {
                capacity: self.capacity,
            });
        }
        let raw_emit_us = timing.emit_timestamp_us(event.monotonic_us);
        // Preserve strict chronological order even if latency decreases dynamically.
        let emit_us = raw_emit_us.max(self.last_emit_us);
        self.last_emit_us = emit_us;

        // Stamp the event's monotonic_us to its visual emission time so downstream spans align
        // directly with the visual clock.
        event.monotonic_us = emit_us;
        let tail = (self.head + self.len) % self.capacity;
        self.ring[tail] = ScheduledVisualEvent { emit_us, event };
        self.len += 1;
        Ok(emit_us)
    }

    /// Drains all events with `emit_us <= now_us` into `out`, returning the number of events drained.
    pub fn drain_ready(&mut self, now_us: u64, out: &mut Vec<TimestampedMidiEvent>) -> usize {
        let mut drained = 0_usize;
        while self.len > 0 {
            let entry = self.ring[self.head];
            if entry.emit_us > now_us {
                break;
            }
            out.push(entry.event);
            self.head = (self.head + 1) % self.capacity;
            self.len -= 1;
            drained += 1;
        }
        drained
    }
}

/// A live note bar span whose end timestamp is `None` while the physical key is still held.
///
/// Sustain pedal (`CC64`) NEVER extends `end_us`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LiveNoteSpan {
    /// Visual onset timestamp in microseconds.
    pub start_us: u64,
    /// Physical Note Off timestamp (`None` while key is currently depressed).
    pub end_us: Option<u64>,
    /// MIDI channel (`0..=15`).
    pub channel: u8,
    /// MIDI pitch (`0..=127`).
    pub pitch: u8,
    /// CA-031 14-bit normalized velocity (`0.0..=1.0`).
    pub velocity_norm: f32,
}

/// Tracks live physical key presses and raw sustain pedal (`CC64`) state from delayed visual events.
#[derive(Debug, Clone, Default)]
pub struct LiveNoteStateTracker {
    cc88: Cc88StateMachine,
    spans: Vec<LiveNoteSpan>,
    sustain_cc64: u8,
}

impl LiveNoteStateTracker {
    /// Creates an empty live note tracker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds a ready visual [`TimestampedMidiEvent`] into the tracker.
    pub fn apply_event(&mut self, event: TimestampedMidiEvent) {
        match self.cc88.process_event(event) {
            ResolvedMidiEvent::NoteOn {
                monotonic_us,
                channel,
                pitch,
                velocity_norm,
                ..
            } => {
                // Close any lingering open span on the same (channel, pitch) before opening a new one.
                self.close_oldest_open(channel, pitch, monotonic_us);
                self.spans.push(LiveNoteSpan {
                    start_us: monotonic_us,
                    end_us: None,
                    channel,
                    pitch,
                    velocity_norm,
                });
            }
            ResolvedMidiEvent::NoteOff {
                monotonic_us,
                channel,
                pitch,
                ..
            } => {
                // Physical key release closes the bar immediately regardless of CC64 sustain pedal!
                self.close_oldest_open(channel, pitch, monotonic_us);
            }
            ResolvedMidiEvent::PassThrough {
                message:
                    ParsedMidiMessage::ControlChange {
                        controller: CC_SUSTAIN,
                        value,
                        ..
                    },
                ..
            } => {
                self.sustain_cc64 = value;
            }
            ResolvedMidiEvent::Cc88PrefixLatched { .. }
            | ResolvedMidiEvent::PassThrough { .. } => {}
        }
    }

    /// Prunes released spans that have completely scrolled off the rising window (`end_us < cutoff_us`).
    pub fn prune_before(&mut self, cutoff_us: u64) {
        self.spans
            .retain(|s| s.end_us.is_none_or(|end| end >= cutoff_us));
    }

    /// Returns all currently active and recently released live spans.
    #[inline]
    #[must_use]
    pub fn spans(&self) -> &[LiveNoteSpan] {
        &self.spans
    }

    /// Returns the latest raw `CC64` sustain pedal value (`0..=127`).
    #[inline]
    #[must_use]
    pub const fn sustain_cc64(&self) -> u8 {
        self.sustain_cc64
    }

    /// Clears all tracked notes and resets `CC88` and pedal state.
    pub fn clear(&mut self) {
        self.cc88.reset();
        self.spans.clear();
        self.sustain_cc64 = 0;
    }

    fn close_oldest_open(&mut self, channel: u8, pitch: u8, end_us: u64) {
        if let Some(span) = self
            .spans
            .iter_mut()
            .find(|s| s.end_us.is_none() && s.channel == channel && s.pitch == pitch)
        {
            span.end_us = Some(end_us.max(span.start_us));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_queue_aligns_with_audio_pdc_minus_gpu_plus_obs_offset() -> Result<(), SceneError> {
        // 48kHz, buffer=128, driver=256, pdc=4096 => total=4480 frames => 93_333 us audio latency.
        // GPU frame = 8_333 us (120fps), OBS offset = +10.0 ms (+10_000 us).
        // Expected visual delay = 93_333 - 8_333 + 10_000 = 95_000 us.
        let timing = LiveSyncTiming::new(48_000, 128, 256, 4096, 8_333, 10.0)?;
        assert_eq!(timing.audio_latency_us(), 93_333);
        assert_eq!(timing.effective_visual_delay_us(), 95_000);

        let mut queue = LiveVisualDelayQueue::default();
        let emit_us = queue.push(TimestampedMidiEvent::note_on(100_000, 0, 60, 100, 0, 0), &timing)?;
        assert_eq!(emit_us, 195_000);

        let mut ready = Vec::new();
        assert_eq!(queue.drain_ready(194_999, &mut ready), 0);
        assert!(ready.is_empty());

        assert_eq!(queue.drain_ready(195_000, &mut ready), 1);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].monotonic_us, 195_000);
        Ok(())
    }

    #[test]
    fn live_note_tracker_ends_span_on_physical_note_off_even_with_pedal_down() {
        let mut tracker = LiveNoteStateTracker::new();
        tracker.apply_event(TimestampedMidiEvent::control_change(
            1_000, 0, CC_SUSTAIN, 127, 0, 0,
        ));
        tracker.apply_event(TimestampedMidiEvent::note_on(2_000, 0, 60, 90, 0, 0));
        assert_eq!(tracker.spans().len(), 1);
        assert_eq!(tracker.spans()[0].end_us, None);

        // Physical Note Off while CC64 is still 127 must close the span immediately.
        tracker.apply_event(TimestampedMidiEvent::note_off(502_000, 0, 60, 0, 0, 0));
        assert_eq!(tracker.sustain_cc64(), 127);
        assert_eq!(tracker.spans()[0].end_us, Some(502_000));
    }
}
