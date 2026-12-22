//! Asymmetric live A/V sync delay queue (`LiveVisualDelayQueue`) and live note span tracker.
//!
//! Per `docs/architecture.md` §5.2:
//! - Audio path has zero artificial delay so the performer hears the instrument with minimum latency.
//! - Visual path delays live MIDI events by:
//!   `t_emit = t_midi_in + max(0, L_audio_live - L_gpu + delta_obs)`
//!   where `L_audio_live = (buffer_frames + driver_out_frames + pdc_frames) / sample_rate`.

use crate::chord::CHORD_RING_US;
use crate::error::SceneError;
use msk_core::{
    CC_ALL_NOTES_OFF, CC_ALL_SOUND_OFF, CC_RESET_CONTROLLERS, CC_SUSTAIN, Cc88StateMachine,
    ParsedMidiMessage, ResolvedMidiEvent, TimestampedMidiEvent,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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

/// A physical MIDI event with a separate presentation deadline.
#[derive(Debug, Clone, Copy, Default)]
pub struct ScheduledVisualEvent {
    /// Monotonic visual presentation time.
    pub emit_us: u64,
    /// Unmodified input timestamp and bytes.
    pub event: TimestampedMidiEvent,
    reset_cc88_after: bool,
}

impl From<TimestampedMidiEvent> for ScheduledVisualEvent {
    fn from(event: TimestampedMidiEvent) -> Self {
        Self {
            emit_us: event.monotonic_us,
            event,
            reset_cc88_after: false,
        }
    }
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
    onset_delays: Box<[[[Option<u64>; 128]; 16]]>,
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
            onset_delays: vec![[[None; 128]; 16]; 17].into_boxed_slice(),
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
        self.onset_delays.fill([[None; 128]; 16]);
    }

    /// End a port's CC88 history after its pending events, even when the ring is full.
    pub fn reset_cc88(&mut self, port_id: u16, tracker: &mut LiveNoteStateTracker) {
        for i in (0..self.len).rev() {
            let entry = &mut self.ring[(self.head + i) % self.capacity];
            if entry.event.port_id == port_id {
                entry.reset_cc88_after = true;
                return;
            }
        }
        tracker.reset_cc88(port_id);
    }

    /// A burst from one input must not evict another port's next release.
    /// Only called when the shared presentation queue is already full.
    pub fn busiest_port(&self) -> Option<u16> {
        let mut counts = [0usize; 17];
        let mut max = 0;
        let mut selected = None;
        for i in 0..self.len {
            let port = self.ring[(self.head + i) % self.capacity].event.port_id;
            if let Some(count) = counts.get_mut(usize::from(port)) {
                *count += 1;
                if *count > max {
                    max = *count;
                    selected = Some(port);
                }
            }
        }
        selected
    }

    /// Recover from lost events by removing just this input from the queue and display.
    pub fn discard_port(&mut self, port_id: u16, now_us: u64, tracker: &mut LiveNoteStateTracker) {
        let mut kept = 0;
        for i in 0..self.len {
            let entry = self.ring[(self.head + i) % self.capacity];
            if entry.event.port_id != port_id {
                self.ring[(self.head + kept) % self.capacity] = entry;
                kept += 1;
            }
        }
        self.len = kept;
        self.last_emit_us = if kept == 0 {
            0
        } else {
            self.ring[(self.head + kept - 1) % self.capacity].emit_us
        };
        if let Some(delays) = self.onset_delays.get_mut(usize::from(port_id)) {
            delays.fill([None; 128]);
        }
        tracker.discard_port(port_id, now_us);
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
        event: TimestampedMidiEvent,
        timing: &LiveSyncTiming,
    ) -> Result<u64, SceneError> {
        if self.len >= self.capacity {
            return Err(SceneError::DelayQueueFull {
                capacity: self.capacity,
            });
        }
        let mut emit_us = timing
            .emit_timestamp_us(event.monotonic_us)
            .max(self.last_emit_us);
        // Keep the key's presentation delay for its release. A sudden PDC drop
        // must not move that release onto the same frame as the attack.
        // Port zero is the computer keyboard, ports 1..=16 are hardware slots.
        if let Some(delays) = self.onset_delays.get_mut(usize::from(event.port_id)) {
            match event.parse() {
                ParsedMidiMessage::NoteOn {
                    channel,
                    pitch,
                    velocity: 1..,
                } => {
                    delays[channel as usize][pitch as usize] =
                        Some(emit_us.saturating_sub(event.monotonic_us));
                }
                ParsedMidiMessage::NoteOff { channel, pitch, .. }
                | ParsedMidiMessage::NoteOn {
                    channel,
                    pitch,
                    velocity: 0,
                } => {
                    if let Some(delay) = delays[channel as usize][pitch as usize].take() {
                        emit_us = event
                            .monotonic_us
                            .saturating_add(delay)
                            .max(self.last_emit_us);
                    }
                }
                ParsedMidiMessage::ControlChange {
                    channel,
                    controller: CC_ALL_NOTES_OFF | CC_ALL_SOUND_OFF,
                    ..
                } => delays[usize::from(channel)].fill(None),
                _ => {}
            }
        }
        self.last_emit_us = emit_us;
        let tail = (self.head + self.len) % self.capacity;
        self.ring[tail] = ScheduledVisualEvent {
            emit_us,
            event,
            reset_cc88_after: false,
        };
        self.len += 1;
        Ok(emit_us)
    }

    /// Drains all events with `emit_us <= now_us` into `out`, returning the number of events drained.
    pub fn drain_ready(&mut self, now_us: u64, out: &mut Vec<ScheduledVisualEvent>) -> usize {
        let mut drained = 0_usize;
        while self.len > 0 {
            let entry = self.ring[self.head];
            if entry.emit_us > now_us {
                break;
            }
            out.push(entry);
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
    /// Input port. Zero is reserved for the computer keyboard.
    pub port_id: u16,
    /// Visual onset timestamp in microseconds.
    pub start_us: u64,
    /// Visual release timestamp derived from the physical duration.
    pub end_us: Option<u64>,
    /// Original physical onset before any latency compensation.
    pub physical_start_us: u64,
    /// Original physical release before any latency compensation.
    pub physical_end_us: Option<u64>,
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
    cc88: BTreeMap<u16, Cc88StateMachine>,
    spans: Vec<LiveNoteSpan>,
    controls: crate::StringControls,
    computer_controls: crate::StringControls,
    // Routed expression is last-writer-wins within a channel.
    expression_owner: [Option<u16>; 16],
    pedals: BTreeMap<u16, [u8; 16]>,
}

impl LiveNoteStateTracker {
    /// Creates an empty live note tracker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget any pending high-resolution velocity prefix for this input.
    pub fn reset_cc88(&mut self, port_id: u16) {
        self.cc88.remove(&port_id);
    }

    /// Close this input's notes and restore controller state after event loss.
    pub fn discard_port(&mut self, port_id: u16, now_us: u64) {
        self.reset_cc88(port_id);
        for span in &mut self.spans {
            if span.port_id == port_id && span.end_us.is_none() {
                span.physical_end_us = Some(now_us.max(span.physical_start_us));
                span.end_us = Some(now_us.max(span.start_us));
            }
        }
        for channel in 0..16 {
            let owner = &mut self.expression_owner[channel];
            if port_id == 0 || *owner == Some(port_id) {
                if port_id != 0 {
                    *owner = None;
                }
                self.controls_mut(port_id).push(
                    now_us,
                    TimestampedMidiEvent::control_change(
                        now_us,
                        channel as u8,
                        11,
                        127,
                        port_id,
                        0,
                    ),
                );
            }
        }
        if let Some(depths) = self.pedals.remove(&port_id) {
            for (channel, depth) in depths.into_iter().enumerate() {
                if depth != 0 {
                    self.update_pedal(now_us, port_id, channel as u8);
                }
            }
        }
    }

    /// Feeds a ready visual [`TimestampedMidiEvent`] into the tracker.
    pub fn apply_event(&mut self, ready: impl Into<ScheduledVisualEvent>) {
        let ScheduledVisualEvent {
            emit_us,
            event,
            reset_cc88_after,
        } = ready.into();
        if let ParsedMidiMessage::ControlChange {
            channel,
            controller: cc @ (CC_SUSTAIN | CC_RESET_CONTROLLERS | 11),
            value,
        } = event.parse()
        {
            let port = event.port_id;
            if cc != CC_SUSTAIN {
                if port != 0 {
                    self.expression_owner[usize::from(channel)] = (cc == 11).then_some(port);
                }
                self.controls_mut(port).push(emit_us, event);
            }
            if cc != 11 {
                self.pedals.entry(port).or_default()[usize::from(channel)] =
                    if cc == CC_RESET_CONTROLLERS { 0 } else { value };
                self.update_pedal(emit_us, port, channel);
            }
        }
        let resolved = self
            .cc88
            .entry(event.port_id)
            .or_default()
            .process_event(event);
        if reset_cc88_after {
            self.reset_cc88(event.port_id);
        }
        match resolved {
            ResolvedMidiEvent::NoteOn {
                monotonic_us,
                channel,
                pitch,
                velocity_norm,
                ..
            } => {
                // Retriggering on the same input closes its previous span.
                self.close_oldest_open(event.port_id, channel, pitch, monotonic_us);
                self.spans.push(LiveNoteSpan {
                    port_id: event.port_id,
                    start_us: emit_us,
                    physical_start_us: monotonic_us,
                    physical_end_us: None,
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
                self.close_oldest_open(event.port_id, channel, pitch, monotonic_us);
            }
            ResolvedMidiEvent::PassThrough {
                message:
                    ParsedMidiMessage::ControlChange {
                        channel,
                        controller: CC_ALL_NOTES_OFF | CC_ALL_SOUND_OFF,
                        ..
                    },
                ..
            } => {
                for span in &mut self.spans {
                    if span.port_id == event.port_id
                        && span.channel == channel
                        && span.end_us.is_none()
                    {
                        span.close(event.monotonic_us);
                    }
                }
            }
            ResolvedMidiEvent::Cc88PrefixLatched { .. } | ResolvedMidiEvent::PassThrough { .. } => {
            }
        }
    }

    /// Prunes released spans that have completely scrolled off the rising window
    /// (`end_us < cutoff_us`), except those that the pedal keeps for the chord.
    pub fn prune_before(&mut self, cutoff_us: u64) {
        self.controls.prune(cutoff_us);
        self.computer_controls.prune(cutoff_us);
        self.spans.retain(|s| {
            let controls = if s.port_id == 0 {
                &self.computer_controls
            } else {
                &self.controls
            };
            s.end_us.is_none_or(|end| {
                end >= cutoff_us
                    || (end.saturating_add(CHORD_RING_US) >= cutoff_us
                        && controls.rings_until(s.channel, end) >= cutoff_us)
            })
        });
    }

    /// Returns all currently active and recently released live spans.
    #[inline]
    #[must_use]
    pub fn spans(&self) -> &[LiveNoteSpan] {
        &self.spans
    }

    /// Per-channel pedal and expression history for routed hardware strings.
    #[must_use]
    pub fn controls(&self) -> &crate::StringControls {
        &self.controls
    }

    /// Independent pedal and expression history for computer keyboard strings.
    #[must_use]
    pub fn computer_controls(&self) -> &crate::StringControls {
        &self.computer_controls
    }

    fn controls_mut(&mut self, port: u16) -> &mut crate::StringControls {
        if port == 0 {
            &mut self.computer_controls
        } else {
            &mut self.controls
        }
    }

    /// Returns the maximum current sustain depth across live channels.
    #[inline]
    #[must_use]
    pub fn sustain_cc64(&self) -> u8 {
        self.controls
            .max_pedal()
            .max(self.computer_controls.max_pedal())
    }

    /// Sustain contribution to the background from visible parts and computer keys.
    pub fn visible_sustain(&self, channels: u16) -> u8 {
        self.visible_sustain_at(channels, u64::MAX)
    }

    /// Sample visible hardware channels and all computer channels at presentation time.
    #[must_use]
    pub fn visible_sustain_at(&self, channels: u16, time_us: u64) -> u8 {
        self.controls
            .max_pedal_at(channels, time_us)
            .max(self.computer_controls.max_pedal_at(u16::MAX, time_us))
    }

    fn update_pedal(&mut self, us: u64, port: u16, channel: u8) {
        let depth = self
            .pedals
            .iter()
            .filter(|&(&id, _)| (id == 0) == (port == 0))
            .map(|(_, p)| p[usize::from(channel)])
            .max()
            .unwrap_or(0);
        self.controls_mut(port).push(
            us,
            TimestampedMidiEvent::control_change(us, channel, 64, depth, port, 0),
        );
    }

    /// Clears all tracked notes and resets `CC88` and pedal state.
    pub fn clear(&mut self) {
        self.cc88.clear();
        self.spans.clear();
        self.controls = crate::StringControls::default();
        self.computer_controls = crate::StringControls::default();
        self.expression_owner.fill(None);
        self.pedals.clear();
    }

    fn close_oldest_open(&mut self, port_id: u16, channel: u8, pitch: u8, end_us: u64) {
        if let Some(span) = self.spans.iter_mut().find(|s| {
            s.end_us.is_none() && s.port_id == port_id && s.channel == channel && s.pitch == pitch
        }) {
            span.close(end_us);
        }
    }
}

impl LiveNoteSpan {
    fn close(&mut self, end_us: u64) {
        self.physical_end_us = Some(end_us);
        let held = end_us.saturating_sub(self.physical_start_us);
        self.end_us = Some(self.start_us.saturating_add(held));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pedal_keeps_released_notes_for_the_chord() {
        let mut tracker = LiveNoteStateTracker::new();
        let pedal = |us, depth| TimestampedMidiEvent::control_change(us, 0, 64, depth, 1, 0);
        tracker.apply_event(pedal(0, 127));
        tracker.apply_event(TimestampedMidiEvent::note_on(10, 0, 60, 90, 1, 0));
        tracker.apply_event(TimestampedMidiEvent::note_off(20, 0, 60, 0, 1, 0));
        // The computer keyboard has a pedal of its own.
        tracker.apply_event(TimestampedMidiEvent::note_on(10, 0, 64, 90, 0, 0));
        tracker.apply_event(TimestampedMidiEvent::note_off(20, 0, 64, 0, 0, 0));
        tracker.prune_before(5_000_000);
        let pitches =
            |t: &LiveNoteStateTracker| t.spans().iter().map(|s| s.pitch).collect::<Vec<_>>();
        assert_eq!(pitches(&tracker), [60]);
        tracker.apply_event(pedal(6_000_000, 0));
        tracker.prune_before(5_900_000);
        assert_eq!(pitches(&tracker), [60]);
        tracker.prune_before(6_100_000);
        assert!(tracker.spans().is_empty());

        tracker.apply_event(pedal(7_000_000, 127));
        tracker.apply_event(TimestampedMidiEvent::note_on(7_000_010, 0, 60, 90, 1, 0));
        tracker.apply_event(TimestampedMidiEvent::note_off(7_000_020, 0, 60, 0, 1, 0));
        tracker.prune_before(7_000_020 + CHORD_RING_US + 1);
        assert!(tracker.spans().is_empty());
    }

    #[test]
    fn computer_and_routed_pedals_have_independent_histories() {
        let mut tracker = LiveNoteStateTracker::new();
        let mut queue = LiveVisualDelayQueue::with_capacity(16);
        for (port, depth) in [(0, 100), (1, 60), (2, 80)] {
            tracker.apply_event(TimestampedMidiEvent::control_change(
                1, 0, 64, depth, port, 0,
            ));
        }
        assert_eq!(tracker.controls().max_pedal(), 80);
        assert_eq!(tracker.computer_controls().max_pedal(), 100);
        tracker.apply_event(TimestampedMidiEvent::control_change(2, 0, 121, 0, 2, 0));
        tracker.prune_before(3);
        assert_eq!(tracker.controls().max_pedal(), 60);
        assert_eq!(tracker.sustain_cc64(), 100);
        queue.discard_port(0, 4, &mut tracker);
        assert_eq!(tracker.computer_controls().max_pedal(), 0);
        assert_eq!(tracker.sustain_cc64(), 60);
        tracker.clear();
        assert_eq!(tracker.sustain_cc64(), 0);
    }

    #[test]
    fn delayed_prefixes_follow_port_and_connection_boundaries() -> Result<(), SceneError> {
        let timing = LiveSyncTiming::new(48_000, 0, 0, 0, 0, 50.0)?;
        let mut queue = LiveVisualDelayQueue::default();
        let mut tracker = LiveNoteStateTracker::new();
        for port in [1, 2] {
            queue.push(
                TimestampedMidiEvent::control_change(0, 0, 88, 12, port, 0),
                &timing,
            )?;
        }
        queue.push(TimestampedMidiEvent::note_on(1, 0, 60, 90, 0, 0), &timing)?;
        queue.reset_cc88(1, &mut tracker);
        for port in [1, 2] {
            queue.push(
                TimestampedMidiEvent::note_on(2, 0, 60, 90, port, 0),
                &timing,
            )?;
        }
        let mut ready = Vec::new();
        queue.drain_ready(60_000, &mut ready);
        for event in ready {
            tracker.apply_event(event);
        }
        let plain = msk_core::normalize_velocity_14bit(90 << 7);
        assert_eq!(tracker.spans()[0].velocity_norm, plain);
        assert_eq!(tracker.spans()[1].velocity_norm, plain);
        assert_eq!(
            tracker.spans()[2].velocity_norm,
            msk_core::normalize_velocity_14bit((90 << 7) | 12)
        );
        Ok(())
    }

    #[test]
    fn discard_preserves_other_ports_in_wrapped_full_ring() -> Result<(), SceneError> {
        let mut timing = LiveSyncTiming::new(48_000, 0, 0, 0, 0, 50.0)?;
        let mut queue = LiveVisualDelayQueue::with_capacity(16);
        let mut tracker = LiveNoteStateTracker::new();
        for (port, depth) in [(0, 44), (16, 127)] {
            queue.push(
                TimestampedMidiEvent::note_on(0, 0, 60, 90, port, 0),
                &timing,
            )?;
            queue.push(
                TimestampedMidiEvent::control_change(0, 0, 64, depth, port, 0),
                &timing,
            )?;
            timing.obs_visual_offset_ms = 0.0;
        }
        let mut ready = Vec::new();
        queue.drain_ready(50_000, &mut ready);
        for event in ready.drain(..) {
            tracker.apply_event(event);
        }
        for i in 0..16 {
            queue.push(
                TimestampedMidiEvent::control_change(60_000 + i, 0, 88, 1, (i % 2 * 16) as u16, 0),
                &timing,
            )?;
        }
        queue.discard_port(16, 70_000, &mut tracker);
        assert_eq!(tracker.spans()[0].end_us, None);
        assert_eq!(tracker.spans()[1].end_us, Some(70_000));
        assert_eq!(tracker.sustain_cc64(), 44);
        assert_eq!(tracker.visible_sustain(u16::MAX), 44);
        assert_eq!(queue.drain_ready(80_000, &mut ready), 8);
        for (i, event) in ready.iter().enumerate() {
            assert_eq!(event.event.port_id, 0);
            assert_eq!(event.emit_us, 60_000 + 2 * i as u64);
        }
        Ok(())
    }

    #[test]
    fn burst_recovery_and_channel_releases_leave_other_ports_visible() -> Result<(), SceneError> {
        let timing = LiveSyncTiming::new(48_000, 0, 0, 0, 0, 0.0)?;
        let mut queue = LiveVisualDelayQueue::with_capacity(16);
        let mut tracker = LiveNoteStateTracker::new();
        for (port, channel) in [(1, 0), (2, 0), (2, 1), (3, 0)] {
            tracker.apply_event(TimestampedMidiEvent::note_on(1, channel, 60, 90, port, 0));
        }
        for _ in 0..15 {
            queue.push(
                TimestampedMidiEvent::control_change(2, 0, 64, 127, 1, 0),
                &timing,
            )?;
        }
        queue.push(
            TimestampedMidiEvent::control_change(3, 0, 123, 0, 2, 0),
            &timing,
        )?;
        assert_eq!(queue.busiest_port(), Some(1));
        queue.discard_port(1, 4, &mut tracker);
        queue.push(
            TimestampedMidiEvent::control_change(5, 1, 120, 0, 2, 0),
            &timing,
        )?;
        let mut ready = Vec::new();
        assert_eq!(queue.drain_ready(6, &mut ready), 2);
        for event in ready {
            tracker.apply_event(event);
        }
        assert_eq!(
            tracker.spans().iter().map(|s| s.end_us).collect::<Vec<_>>(),
            [Some(4), Some(3), Some(5), None]
        );
        Ok(())
    }

    #[test]
    fn same_key_release_uses_its_own_ports_delay() -> Result<(), SceneError> {
        let mut timing = LiveSyncTiming::new(48_000, 0, 0, 0, 0, 50.0)?;
        let mut queue = LiveVisualDelayQueue::default();
        queue.push(TimestampedMidiEvent::note_on(0, 0, 60, 90, 0, 0), &timing)?;
        timing.obs_visual_offset_ms = 0.0;
        queue.push(
            TimestampedMidiEvent::note_on(60_000, 0, 60, 90, 1, 0),
            &timing,
        )?;
        let off = queue.push(
            TimestampedMidiEvent::note_off(70_000, 0, 60, 0, 0, 0),
            &timing,
        )?;
        assert_eq!(off, 120_000);
        Ok(())
    }

    #[test]
    fn hiding_hardware_preserves_computer_keys_and_pedal_on_the_same_channel() {
        let mut tracker = LiveNoteStateTracker::new();
        for (port, pedal) in [(0, 44), (1, 127)] {
            tracker.apply_event(TimestampedMidiEvent::note_on(0, 0, 60, 80, port, 0));
            tracker.apply_event(TimestampedMidiEvent::control_change(
                1, 0, 64, pedal, port, 0,
            ));
        }
        tracker.apply_event(TimestampedMidiEvent::note_off(2, 0, 60, 0, 1, 0));
        assert_eq!(tracker.spans()[0].end_us, None);
        assert_eq!(tracker.spans()[1].end_us, Some(2));
        assert_eq!(tracker.visible_sustain(0), 44);
        assert_eq!(tracker.visible_sustain(1), 127);
        tracker.apply_event(TimestampedMidiEvent::control_change(3, 0, 121, 0, 1, 0));
        assert_eq!(tracker.visible_sustain(1), 44);
        tracker.clear();
        assert_eq!(tracker.visible_sustain(u16::MAX), 0);
    }

    #[test]
    fn pdc_drop_preserves_twenty_ms_physical_and_visual_duration() -> Result<(), SceneError> {
        let mut timing = LiveSyncTiming::new(48_000, 0, 0, 2048, 0, 0.0)?;
        let mut queue = LiveVisualDelayQueue::default();
        let on = queue.push(TimestampedMidiEvent::note_on(0, 0, 65, 100, 0, 0), &timing)?;
        timing.pdc_frames = 0;
        let off = queue.push(
            TimestampedMidiEvent::note_off(20_000, 0, 65, 0, 0, 0),
            &timing,
        )?;
        assert_eq!(off - on, 20_000);
        let mut ready = Vec::new();
        assert_eq!(queue.drain_ready(off - 1, &mut ready), 1);
        assert_eq!(queue.drain_ready(off, &mut ready), 1);
        let mut tracker = LiveNoteStateTracker::new();
        for ev in ready {
            tracker.apply_event(ev);
        }
        let span = tracker.spans()[0];
        assert_eq!(
            (span.physical_start_us, span.physical_end_us),
            (0, Some(20_000))
        );
        assert_eq!((span.start_us, span.end_us), (42_667, Some(62_667)));
        Ok(())
    }

    #[test]
    fn delay_queue_aligns_with_audio_pdc_minus_gpu_plus_obs_offset() -> Result<(), SceneError> {
        // 48kHz, buffer=128, driver=256, pdc=4096 => total=4480 frames => 93_333 us audio latency.
        // GPU frame = 8_333 us (120fps), OBS offset = +10.0 ms (+10_000 us).
        // Expected visual delay = 93_333 - 8_333 + 10_000 = 95_000 us.
        let timing = LiveSyncTiming::new(48_000, 128, 256, 4096, 8_333, 10.0)?;
        assert_eq!(timing.audio_latency_us(), 93_333);
        assert_eq!(timing.effective_visual_delay_us(), 95_000);

        let mut queue = LiveVisualDelayQueue::default();
        let emit_us = queue.push(
            TimestampedMidiEvent::note_on(100_000, 0, 60, 100, 0, 0),
            &timing,
        )?;
        assert_eq!(emit_us, 195_000);

        let mut ready = Vec::new();
        assert_eq!(queue.drain_ready(194_999, &mut ready), 0);
        assert!(ready.is_empty());

        assert_eq!(queue.drain_ready(195_000, &mut ready), 1);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].emit_us, 195_000);
        assert_eq!(ready[0].event.monotonic_us, 100_000);
        Ok(())
    }

    #[test]
    fn live_note_tracker_ends_span_on_physical_note_off_even_with_pedal_down() {
        let mut tracker = LiveNoteStateTracker::new();
        tracker.apply_event(TimestampedMidiEvent::control_change(
            1_000,
            0,
            msk_core::CC_SUSTAIN,
            127,
            0,
            0,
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
