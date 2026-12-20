//! Lock-free bidirectional SPSC parameter synchronization bridge for VST3 (`IComponentHandler`).
//!
//! Per `docs/architecture.md` §6.3:
//! - Native VST3 GUI edits invoke `IComponentHandler::performEdit(param_id, value)` on the UI thread.
//! - [`Vst3UiParamEndpoint`] pushes those edits over a wait-free SPSC `rtrb` ring buffer into
//!   [`Vst3AudioParamEndpoint`], which drains them directly into the next block's
//!   `inputParameterChanges` (`sample_offset = 0`) with zero allocation.
//! - Reverse automation / meter feedback flows from the audio thread back to the UI thread over a
//!   second SPSC ring buffer.
//! - `IComponentHandler::restartComponent(flags)` (such as `kLatencyChanged`) is signaled via an
//!   atomic bitmask so the audio engine can refresh PDC without locking.

use crate::processor::{PluginEventKind, SampleAccurateEvent};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// Default capacity of each directional SPSC parameter ring buffer.
pub const DEFAULT_VST3_PARAM_QUEUE_CAPACITY: usize = 512;

/// VST3 `RestartFlags::kReloadComponent` equivalent.
pub const RESTART_FLAG_RELOAD_COMPONENT: u32 = 1 << 0;
/// VST3 `RestartFlags::kIoChanged` equivalent.
pub const RESTART_FLAG_IO_CHANGED: u32 = 1 << 1;
/// VST3 `RestartFlags::kParamValuesChanged` equivalent.
pub const RESTART_FLAG_PARAM_VALUES_CHANGED: u32 = 1 << 2;
/// VST3 `RestartFlags::kLatencyChanged` equivalent (triggers PDC recalculation).
pub const RESTART_FLAG_LATENCY_CHANGED: u32 = 1 << 3;
/// VST3 `RestartFlags::kParamTitlesChanged` equivalent.
pub const RESTART_FLAG_PARAM_TITLES_CHANGED: u32 = 1 << 4;

/// A single lock-free VST3 parameter edit (`Copy`, fixed-size).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Vst3ParamEdit {
    /// VST3 `ParamID` (`u32`).
    pub param_id: u32,
    /// Normalized parameter value (`0.0..=1.0`).
    pub normalized_value: f64,
    /// Sample offset inside the audio block (`0` for live GUI edits).
    pub sample_offset: u32,
}

impl Vst3ParamEdit {
    /// Creates a new parameter edit clamped to `[0.0, 1.0]`.
    #[inline]
    #[must_use]
    pub fn new(param_id: u32, normalized_value: f64, sample_offset: u32) -> Self {
        Self {
            param_id,
            normalized_value: normalized_value.clamp(0.0, 1.0),
            sample_offset,
        }
    }

    /// Converts this edit into a [`SampleAccurateEvent`].
    #[inline]
    #[must_use]
    pub const fn to_sample_accurate_event(self) -> SampleAccurateEvent {
        SampleAccurateEvent {
            hardware_input: false,
            sample_offset: self.sample_offset,
            kind: PluginEventKind::ParameterChange {
                param_id: self.param_id,
                normalized_value: self.normalized_value,
            },
        }
    }
}

/// UI / `IComponentHandler` side of the lock-free VST3 parameter bridge.
pub struct Vst3UiParamEndpoint {
    gui_to_audio_tx: Producer<Vst3ParamEdit>,
    audio_to_gui_rx: Consumer<Vst3ParamEdit>,
    restart_flags: Arc<AtomicU32>,
}

impl Vst3UiParamEndpoint {
    /// Sends a live GUI parameter edit (`IComponentHandler::performEdit`) to the audio thread.
    ///
    /// Returns `true` if enqueued, or `false` if the ring buffer is full.
    #[inline]
    pub fn perform_edit(&mut self, param_id: u32, normalized_value: f64) -> bool {
        let edit = Vst3ParamEdit::new(param_id, normalized_value, 0);
        self.gui_to_audio_tx.push(edit).is_ok()
    }

    /// Drains parameter updates emitted by the audio thread (`outputParameterChanges`) into `out`.
    pub fn drain_audio_updates(&mut self, out: &mut Vec<Vst3ParamEdit>) -> usize {
        let mut count = 0_usize;
        while let Ok(edit) = self.audio_to_gui_rx.pop() {
            out.push(edit);
            count += 1;
        }
        count
    }

    /// Signals VST3 `IComponentHandler::restartComponent(flags)` atomically to the audio thread.
    #[inline]
    pub fn notify_restart_component(&self, flags: u32) {
        self.restart_flags.fetch_or(flags, Ordering::Release);
    }

    /// Peeks currently pending restart flags without clearing them.
    #[inline]
    #[must_use]
    pub fn peek_restart_flags(&self) -> u32 {
        self.restart_flags.load(Ordering::Acquire)
    }
}

/// Real-time audio thread side of the lock-free VST3 parameter bridge.
pub struct Vst3AudioParamEndpoint {
    gui_to_audio_rx: Consumer<Vst3ParamEdit>,
    audio_to_gui_tx: Producer<Vst3ParamEdit>,
    restart_flags: Arc<AtomicU32>,
}

impl Vst3AudioParamEndpoint {
    /// Drains pending GUI edits into a pre-allocated slice of [`SampleAccurateEvent`]s with zero
    /// heap allocation. Returns the number of events written.
    #[inline]
    pub fn drain_gui_edits_into(&mut self, out: &mut [SampleAccurateEvent]) -> usize {
        let mut written = 0_usize;
        while written < out.len() {
            match self.gui_to_audio_rx.pop() {
                Ok(edit) => {
                    out[written] = edit.to_sample_accurate_event();
                    written += 1;
                }
                Err(_) => break,
            }
        }
        written
    }

    /// Pushes an audio-thread `outputParameterChanges` update back to the UI thread (zero-alloc).
    #[inline]
    pub fn push_output_param(&mut self, edit: Vst3ParamEdit) -> bool {
        self.audio_to_gui_tx.push(edit).is_ok()
    }

    /// Atomically takes and clears all pending `restartComponent` flags.
    #[inline]
    #[must_use]
    pub fn take_restart_flags(&self) -> u32 {
        self.restart_flags.swap(0, Ordering::AcqRel)
    }

    /// Returns `true` if `RESTART_FLAG_LATENCY_CHANGED` is pending (and clears that flag bit).
    #[inline]
    #[must_use]
    pub fn take_latency_changed(&self) -> bool {
        let prev = self
            .restart_flags
            .fetch_and(!RESTART_FLAG_LATENCY_CHANGED, Ordering::AcqRel);
        (prev & RESTART_FLAG_LATENCY_CHANGED) != 0
    }
}

/// Creates a paired `(Vst3UiParamEndpoint, Vst3AudioParamEndpoint)` lock-free SPSC bridge.
#[must_use]
pub fn create_vst3_param_bridge(
    capacity: usize,
) -> (Vst3UiParamEndpoint, Vst3AudioParamEndpoint) {
    let cap = capacity.max(16);
    let (gui_to_audio_tx, gui_to_audio_rx) = RingBuffer::new(cap);
    let (audio_to_gui_tx, audio_to_gui_rx) = RingBuffer::new(cap);
    let restart_flags = Arc::new(AtomicU32::new(0));

    (
        Vst3UiParamEndpoint {
            gui_to_audio_tx,
            audio_to_gui_rx,
            restart_flags: Arc::clone(&restart_flags),
        },
        Vst3AudioParamEndpoint {
            gui_to_audio_rx,
            audio_to_gui_tx,
            restart_flags,
        },
    )
}

/// Zero-allocation lookup table caching VST3 `IMidiMapping` (`(channel, CC) -> ParamID` and `PitchBend -> ParamID`).
#[derive(Debug, Clone)]
pub struct Vst3MidiMappingCache {
    cc_params: [[Option<u32>; 128]; 16],
    pitch_bend_params: [Option<u32>; 16],
    aftertouch_params: [Option<u32>; 16],
}

impl Default for Vst3MidiMappingCache {
    fn default() -> Self {
        Self::new()
    }
}

impl Vst3MidiMappingCache {
    /// Creates an empty `IMidiMapping` cache.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            cc_params: [[None; 128]; 16],
            pitch_bend_params: [None; 16],
            aftertouch_params: [None; 16],
        }
    }

    /// Registers a `ParamID` for `(channel, controller)`.
    #[inline]
    pub fn set_cc_param(&mut self, channel: u8, controller: u8, param_id: u32) {
        self.cc_params[(channel & 0x0F) as usize][(controller & 0x7F) as usize] = Some(param_id);
    }

    /// Registers a `ParamID` for pitch bend on `channel`.
    #[inline]
    pub fn set_pitch_bend_param(&mut self, channel: u8, param_id: u32) {
        self.pitch_bend_params[(channel & 0x0F) as usize] = Some(param_id);
    }

    /// Registers a `ParamID` for channel aftertouch on `channel`.
    #[inline]
    pub fn set_aftertouch_param(&mut self, channel: u8, param_id: u32) {
        self.aftertouch_params[(channel & 0x0F) as usize] = Some(param_id);
    }

    /// Resolves a MIDI CC event to a [`Vst3ParamEdit`] (`value / 127.0`), if mapped.
    #[inline]
    #[must_use]
    pub fn map_cc(
        &self,
        channel: u8,
        controller: u8,
        value: u8,
        sample_offset: u32,
    ) -> Option<Vst3ParamEdit> {
        let param_id = self.cc_params[(channel & 0x0F) as usize][(controller & 0x7F) as usize]?;
        Some(Vst3ParamEdit::new(
            param_id,
            f64::from(value.min(127)) / 127.0,
            sample_offset,
        ))
    }

    /// Resolves a 14-bit MIDI Pitch Bend event to a [`Vst3ParamEdit`] (`value / 16383.0`), if mapped.
    #[inline]
    #[must_use]
    pub fn map_pitch_bend(
        &self,
        channel: u8,
        value_14bit: u16,
        sample_offset: u32,
    ) -> Option<Vst3ParamEdit> {
        let param_id = self.pitch_bend_params[(channel & 0x0F) as usize]?;
        Some(Vst3ParamEdit::new(
            param_id,
            f64::from(value_14bit.min(16_383)) / 16_383.0,
            sample_offset,
        ))
    }

    /// Resolves a Channel Pressure event to a [`Vst3ParamEdit`], if mapped.
    #[inline]
    #[must_use]
    pub fn map_aftertouch(
        &self,
        channel: u8,
        pressure: u8,
        sample_offset: u32,
    ) -> Option<Vst3ParamEdit> {
        let param_id = self.aftertouch_params[(channel & 0x0F) as usize]?;
        Some(Vst3ParamEdit::new(
            param_id,
            f64::from(pressure.min(127)) / 127.0,
            sample_offset,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use msk_core::CC_SUSTAIN;

    #[test]
    fn vst3_bridge_transfers_gui_edits_audio_feedback_and_latency_flags_lock_free() {
        let (mut ui, mut audio) = create_vst3_param_bridge(64);

        // UI -> Audio: performEdit
        assert!(ui.perform_edit(42, 0.75));
        assert!(ui.perform_edit(7, 1.5)); // clamped to 1.0

        let mut rt_buf = [SampleAccurateEvent::parameter_change(0, 0, 0.0); 8];
        let count = audio.drain_gui_edits_into(&mut rt_buf);
        assert_eq!(count, 2);
        assert_eq!(
            rt_buf[0],
            SampleAccurateEvent::parameter_change(0, 42, 0.75)
        );
        assert_eq!(rt_buf[1], SampleAccurateEvent::parameter_change(0, 7, 1.0));

        // Audio -> UI: outputParameterChanges
        assert!(audio.push_output_param(Vst3ParamEdit::new(99, 0.25, 16)));
        let mut ui_updates = Vec::new();
        assert_eq!(ui.drain_audio_updates(&mut ui_updates), 1);
        assert_eq!(ui_updates[0].param_id, 99);
        assert!((ui_updates[0].normalized_value - 0.25).abs() < 1e-12);

        // Atomic restartComponent(kLatencyChanged)
        ui.notify_restart_component(
            RESTART_FLAG_LATENCY_CHANGED | RESTART_FLAG_PARAM_VALUES_CHANGED,
        );
        assert!(audio.take_latency_changed());
        assert!(!audio.take_latency_changed());
        assert_eq!(
            audio.take_restart_flags(),
            RESTART_FLAG_PARAM_VALUES_CHANGED
        );
        assert_eq!(audio.take_restart_flags(), 0);
    }

    #[test]
    fn midi_mapping_cache_converts_cc64_and_pitch_bend_without_alloc() {
        let mut map = Vst3MidiMappingCache::new();
        map.set_cc_param(0, CC_SUSTAIN, 1001);
        map.set_pitch_bend_param(0, 2002);

        let sustain = map.map_cc(0, CC_SUSTAIN, 127, 24);
        assert_eq!(sustain, Some(Vst3ParamEdit::new(1001, 1.0, 24)));
        assert_eq!(map.map_cc(1, CC_SUSTAIN, 127, 0), None);

        let bend = map.map_pitch_bend(0, 8192, 12);
        assert!(bend.is_some());
        if let Some(edit) = bend {
            assert_eq!(edit.param_id, 2002);
            assert!((edit.normalized_value - (8192.0 / 16_383.0)).abs() < 1e-9);
        }
    }
}
