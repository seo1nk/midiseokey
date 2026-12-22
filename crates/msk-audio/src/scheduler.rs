//! Sample-accurate SMF playback scheduler and zero-delay live MIDI event dispatcher.
//!
//! Responsibilities:
//! - Live MIDI events from `midir` are processed through [`Cc88StateMachine`] and the latest
//!   [`RtVelocityCurve`], tracked in `live_active_voices`, and emitted at **`sample_offset = 0`**
//!   (zero artificial delay for performers per `docs/architecture.md` §5.2).
//! - SMF playback events are scheduled with sample-accurate `sample_offset` (`0..frames`),
//!   supporting variable playback speed (`0.25x..=2.0x`), Seek, and mid-block A-B loop wrap-around.
//! - Seek and A-B loop wrap-around silence ONLY active voices tracked in [`ActiveVoiceBitset`]
//!   and restore controller state (`CC64`/`CC66`/`CC67`/`PitchBend`/`ProgramChange`) computed from
//!   [`MidiStateChaseIndex`] with **zero heap allocation on the real-time audio thread**.

use crate::error::AudioError;
use crate::slicer::{Admission, admit};
use crate::velocity_bridge::RtVelocityCurve;
use msk_core::{
    CC_ALL_NOTES_OFF, CC_ALL_SOUND_OFF, Cc88StateMachine, ParsedMidiMessage, ResolvedMidiEvent,
    TempoMap, TimestampedMidiEvent,
};
use msk_midi::{AbLoopRange, ActiveVoiceBitset, LoadedSmf, MidiStateChaseIndex};
use msk_plugin::{PluginEventKind, ProcessTransportContext, SampleAccurateEvent};
use std::sync::Arc;

/// Pre-built SMF playback payload prepared off the audio thread so loading never allocates on RT.
#[derive(Debug, Clone)]
pub struct PreparedSmfPlayback {
    /// Immutable parsed SMF song.
    pub smf: Arc<LoadedSmf>,
    /// Pre-indexed O(log N) MIDI State Chase table for this SMF.
    pub chase_index: Arc<MidiStateChaseIndex>,
}

impl PreparedSmfPlayback {
    /// Prepares a [`LoadedSmf`] together with its [`MidiStateChaseIndex`] on a non-RT thread.
    #[must_use]
    pub fn from_smf(smf: Arc<LoadedSmf>) -> Self {
        let chase_index = Arc::new(MidiStateChaseIndex::from_smf(&smf));
        Self { smf, chase_index }
    }
}

/// Pre-computed seek payload built off the audio thread using [`MidiStateChaseIndex`].
#[derive(Debug, Clone)]
pub struct PreparedSeek {
    /// Target song position in microseconds.
    pub target_us: u64,
    /// First event index in `LoadedSmf::events` with `time_us >= target_us`.
    pub event_cursor: usize,
    /// Pre-computed MIDI controller restoration events (`CC64`/`CC66`/`CC67`/`PitchBend`/etc.).
    pub chase_events: Vec<TimestampedMidiEvent>,
}

impl PreparedSeek {
    /// Computes a [`PreparedSeek`] using [`MidiStateChaseIndex::build_seek_transition`] off-RT.
    #[must_use]
    pub fn compute(playback: &PreparedSmfPlayback, target_us: u64) -> Self {
        let clamped_us = target_us.min(playback.smf.duration_us);
        let event_cursor = playback
            .smf
            .events
            .partition_point(|ev| ev.time_us < clamped_us);
        let mut empty_voices = ActiveVoiceBitset::new();
        let transition =
            playback
                .chase_index
                .build_seek_transition(&mut empty_voices, clamped_us, clamped_us);
        Self {
            target_us: clamped_us,
            event_cursor,
            chase_events: transition.chase_events,
        }
    }
}

/// Pre-computed A-B loop configuration with cached loop-start MIDI State Chase events.
///
/// Precomputing `loop_start_chase_events` off-RT guarantees that mid-block `B -> A` wrap-arounds
/// on the audio thread perform **zero heap allocations** while restoring exact `MidiStateChaseIndex` state!
#[derive(Debug, Clone)]
pub struct PreparedAbLoop {
    /// Validated A-B loop microsecond range (`start_us < end_us`).
    pub range: AbLoopRange,
    /// Event cursor corresponding to `range.start_us`.
    pub start_cursor: usize,
    /// Pre-computed MIDI controller restoration events at `range.start_us`.
    pub loop_start_chase_events: Vec<TimestampedMidiEvent>,
}

impl PreparedAbLoop {
    /// Builds a [`PreparedAbLoop`] off-RT from `playback` and `range`.
    #[must_use]
    pub fn compute(playback: &PreparedSmfPlayback, range: AbLoopRange) -> Self {
        let start_cursor = playback
            .smf
            .events
            .partition_point(|ev| ev.time_us < range.start_us);
        let mut empty_voices = ActiveVoiceBitset::new();
        let transition = playback.chase_index.build_seek_transition(
            &mut empty_voices,
            range.start_us,
            range.start_us,
        );
        Self {
            range,
            start_cursor,
            loop_start_chase_events: transition.chase_events,
        }
    }
}

/// Real-time sample-accurate scheduler combining zero-delay live MIDI input and SMF playback.
pub struct SampleAccurateScheduler {
    playback: Option<Box<PreparedSmfPlayback>>,
    ab_loop: Option<Box<PreparedAbLoop>>,
    is_playing: bool,
    playback_speed: f64,
    song_pos_us: f64,
    event_cursor: usize,
    revision: u64,

    live_cc88: Cc88StateMachine,
    accepted: AcceptedEvents,
}

impl Default for SampleAccurateScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl SampleAccurateScheduler {
    /// Creates an idle scheduler with no loaded SMF.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            playback: None,
            ab_loop: None,
            is_playing: false,
            playback_speed: 1.0,
            song_pos_us: 0.0,
            event_cursor: 0,
            revision: 0,
            live_cc88: Cc88StateMachine::new(),
            accepted: AcceptedEvents {
                live: ActiveVoiceBitset::new(),
                hardware: ActiveVoiceBitset::new(),
                smf: ActiveVoiceBitset::new(),
                drops: 0,
            },
        }
    }

    pub(crate) fn load_retirements(&self) -> usize {
        usize::from(self.playback.is_some()) + self.loop_retirements()
    }

    pub(crate) fn loop_retirements(&self) -> usize {
        usize::from(self.ab_loop.is_some())
    }

    /// Installs a newly prepared SMF playback object, returning any previous one for off-RT disposal.
    pub fn load_smf(
        &mut self,
        playback: Box<PreparedSmfPlayback>,
        out_events: &mut Vec<SampleAccurateEvent>,
    ) -> (Option<Box<PreparedSmfPlayback>>, Option<Box<PreparedAbLoop>>) {
        self.accepted.release_smf(0, out_events);
        let old_smf = self.playback.replace(playback);
        let old_ab = self.ab_loop.take();
        self.is_playing = false;
        self.revision = self.revision.wrapping_add(1);
        self.song_pos_us = 0.0;
        self.event_cursor = 0;
        self.accepted.smf.clear();
        (old_smf, old_ab)
    }

    /// Sets playing state. When pausing, caller may pass an output buffer to emit active NoteOffs.
    pub fn set_playing(&mut self, playing: bool, out_events: &mut Vec<SampleAccurateEvent>) {
        if self.is_playing && !playing {
            // Release active SMF notes cleanly on pause without hard-cutting reverb tails.
            self.accepted.release_smf(0, out_events);
        }
        if self.is_playing != playing {
            self.revision = self.revision.wrapping_add(1);
        }
        self.is_playing = playing;
    }

    /// Updates playback speed multiplier (`0.25..=2.0`).
    pub fn set_playback_speed(&mut self, speed: f64) -> Result<(), AudioError> {
        let validated = TempoMap::validate_speed(speed)?;
        if self.playback_speed != validated {
            self.revision = self.revision.wrapping_add(1);
        }
        self.playback_speed = validated;
        Ok(())
    }

    /// Installs or clears a pre-computed A-B loop, returning any previous one for off-RT disposal.
    pub fn set_ab_loop(
        &mut self,
        ab_loop: Option<Box<PreparedAbLoop>>,
    ) -> Option<Box<PreparedAbLoop>> {
        let prev = self.ab_loop.take();
        self.ab_loop = ab_loop;
        self.revision = self.revision.wrapping_add(1);
        prev
    }

    /// Executes a click-free Seek on the audio thread with ZERO heap allocation:
    /// 1. Emits `NoteOff` only for voices currently sounding in `smf_active_voices` (`sample_offset = 0`).
    /// 2. Replays precomputed controller chase events from `MidiStateChaseIndex` (`sample_offset = 0`).
    /// 3. Moves `song_pos_us` and `event_cursor` to `seek.target_us`.
    pub fn apply_prepared_seek(
        &mut self,
        seek: &PreparedSeek,
        out_events: &mut Vec<SampleAccurateEvent>,
    ) {
        self.accepted.release_smf(0, out_events);
        for &ev in &seek.chase_events {
            if let Some(plugin_ev) = convert_non_note_chase_event(ev, 0) {
                self.accepted.emit(Source::Smf, plugin_ev, out_events);
            }
        }
        self.song_pos_us = seek.target_us as f64;
        self.event_cursor = seek.event_cursor;
        self.revision = self.revision.wrapping_add(1);
    }

    /// Resets voice bitsets and live CA-031 state (called on emergency Panic).
    pub fn reset_panic(&mut self) {
        self.live_cc88.reset();
        self.accepted.live.clear();
        self.accepted.hardware.clear();
        self.accepted.smf.clear();
        self.is_playing = false;
        self.revision = self.revision.wrapping_add(1);
    }

    /// Changes whenever the song stops following its previous straight line.
    /// Loop wraps are visible from the position itself and are not counted.
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn take_event_drops(&mut self) -> u64 {
        core::mem::take(&mut self.accepted.drops)
    }

    /// Returns current SMF song position in microseconds.
    #[inline]
    #[must_use]
    pub fn song_position_us(&self) -> u64 {
        let rounded = self.project_position(self.song_pos_us).round() as u64;
        self.loop_range().map_or(rounded, |r| rounded.min(r.end_us - 1))
    }

    pub(crate) fn loop_range(&self) -> Option<AbLoopRange> {
        self.ab_loop.as_ref().map(|ab| ab.range)
            .filter(|r| r.enabled && r.start_us < r.end_us)
    }

    // The event cursor may still owe a wrap at offset zero of the next block.
    // Project the clock into [A,B) independently of that dispatch decision.
    fn project_position(&self, us: f64) -> f64 {
        if let Some(range) = self.loop_range()
            && us >= range.end_us as f64
        {
            let period = (range.end_us - range.start_us) as f64;
            return range.start_us as f64 + (us - range.end_us as f64) % period;
        }
        us
    }

    pub(crate) fn transport_start(&self, rate: u32, frames: u64) -> (f64, ProcessTransportContext) {
        let start = self.project_position(self.song_pos_us);
        let base = ProcessTransportContext {
            continuous_time_samples: frames as i64,
            is_playing: self.is_playing,
            ..ProcessTransportContext::new(f64::from(rate))
        };
        (start, self.transport_at(start, base, 0))
    }

    pub(crate) fn transport_at(&self, start: f64, mut ctx: ProcessTransportContext, offset: usize) -> ProcessTransportContext {
        ctx.continuous_time_samples = ctx.continuous_time_samples.saturating_add(offset as i64);
        let Some(pb) = &self.playback else { return ctx };
        let mut pos = start;
        if ctx.is_playing {
            pos = self.project_position(start + offset as f64 * 1_000_000.0 * self.playback_speed / ctx.sample_rate);
            if self.loop_range().is_none() && pos >= pb.smf.duration_us as f64 && offset != 0 {
                pos = pb.smf.duration_us as f64;
                ctx.is_playing = false;
            }
        }
        let (beats, bpm) = pb.smf.tempo_map.beats_and_bpm_at_us(pos);
        ctx.song_beats = Some(beats);
        ctx.tempo_bpm = bpm * self.playback_speed;
        ctx.project_time_samples = (pos * ctx.sample_rate / 1_000_000.0).round() as i64;
        ctx
    }

    pub(crate) fn playback_speed(&self) -> f64 {
        self.playback_speed
    }

    /// Returns whether SMF transport is actively playing.
    #[inline]
    #[must_use]
    pub const fn is_playing(&self) -> bool {
        self.is_playing
    }

    /// Returns the active musical tempo in BPM at the current song position (or `120.0` if none).
    #[must_use]
    pub fn current_tempo_bpm(&self) -> f64 {
        let Some(pb) = self.playback.as_ref() else {
            return 120.0;
        };
        pb.smf.tempo_map.beats_and_bpm_at_us(self.project_position(self.song_pos_us)).1 * self.playback_speed
    }

    /// Returns the currently held SMF physical voice bitset.
    #[inline]
    #[must_use]
    pub const fn smf_active_voices(&self) -> &ActiveVoiceBitset {
        &self.accepted.smf
    }

    /// Returns the currently held live physical voice bitset.
    #[inline]
    #[must_use]
    pub fn live_active_voices(&self) -> ActiveVoiceBitset {
        self.accepted.live.combined(&self.accepted.hardware)
    }

    /// Converts a live hardware MIDI event into a [`SampleAccurateEvent`] pinned at
    /// **`sample_offset = 0`** (immediate zero-delay performer monitoring), applying CA-031
    /// `CC88` resolution and the latest [`RtVelocityCurve`].
    #[inline]
    pub fn push_live_event(
        &mut self,
        event: TimestampedMidiEvent,
        velocity_curve: &RtVelocityCurve,
        out_events: &mut Vec<SampleAccurateEvent>,
    ) {
        if let Some(ev) =
            translate_midi_event(self.live_cc88.process_event(event), 0, velocity_curve)
        {
            self.accepted.emit(Source::Live, ev, out_events);
        }
    }

    // A lost UI release must never trigger transport Panic or touch hardware.
    pub(crate) fn release_ui_channels(&mut self, mask: u16, out: &mut Vec<SampleAccurateEvent>) {
        for channel in 0..16 {
            if mask & (1 << channel) != 0 {
                self.live_cc88.reset_channel(channel);
                for cc in [CC_ALL_SOUND_OFF, msk_core::CC_RESET_CONTROLLERS] {
                    let reset = SampleAccurateEvent::control_change(0, channel, cc, 0);
                    self.accepted.emit(Source::Live, reset, out);
                }
            }
        }
    }

    pub(crate) fn push_hardware_event(
        &mut self,
        event: TimestampedMidiEvent,
        cc88: &mut Cc88StateMachine,
        velocity_curve: &RtVelocityCurve,
        out_events: &mut Vec<SampleAccurateEvent>,
    ) {
        if let Some(mut ev) = translate_midi_event(cc88.process_event(event), 0, velocity_curve) {
            ev.hardware_input = true;
            self.accepted.emit(Source::Live, ev, out_events);
        }
    }

    /// Advances the SMF timeline by `block_frames` at `sample_rate` Hz, emitting sample-accurate
    /// events (`0..block_frames`) into `out_events` with **zero heap allocation**.
    ///
    /// Handles exact mid-block A-B loop wrap-around with `ActiveVoiceBitset` silencing and
    /// `MidiStateChaseIndex` controller restoration.
    pub fn advance_smf_block(
        &mut self,
        block_frames: usize,
        sample_rate: u32,
        velocity_curve: &RtVelocityCurve,
        out_events: &mut Vec<SampleAccurateEvent>,
    ) {
        if !self.is_playing || block_frames == 0 || sample_rate == 0 {
            return;
        }
        if self.playback.is_none() {
            return;
        }

        let step = 1_000_000.0 * self.playback_speed / f64::from(sample_rate);
        let duration = block_frames as f64 * step;
        // offset_us is the time of song zero relative to the callback. Add exact
        // loop periods, never rounded frame counts. Round only at MIDI delivery.
        let mut offset_us = -self.song_pos_us;
        let range = self.loop_range();
        let end = range.map_or(u64::MAX, |r| r.end_us);

        loop {
            if let Some(pb) = &self.playback {
                while let Some(ev) = pb.smf.events.get(self.event_cursor) {
                    let frame = ((offset_us + ev.time_us as f64) / step).round() as usize;
                    if ev.time_us >= end || frame >= block_frames {
                        break;
                    }
                    // Resolved on the source track at load time, even when a seek
                    // or loop lands between the CC88 prefix and its note.
                    let resolved = Cc88StateMachine::resolve_with_prefix(ev.event, ev.velocity_lsb);
                    if let Some(event) =
                        translate_midi_event(resolved, frame as u32, velocity_curve)
                    {
                        self.accepted.emit(Source::Smf, event, out_events);
                    }
                    self.event_cursor += 1;
                }
            }
            let Some(range) = range else { break };
            let wrap_us = offset_us + range.end_us as f64;
            let frame = (wrap_us / step).round() as usize;
            if frame >= block_frames {
                // Keep both the cursor and fractional overshoot. Releases, chase
                // and the next A belong together at offset zero next callback.
                break;
            }
            self.wrap_loop(frame as u32, out_events);
            let period = (range.end_us - range.start_us) as f64;
            offset_us += period;
            // Coalesce sub-sample cycles mapping to the same sample. Preserve
            // phase while bounding the number of transitions by the frame count.
            if period < step || wrap_us < 0.0 {
                let next_boundary = (frame as f64 + 0.5) * step;
                let cycles = ((next_boundary - wrap_us) / period).ceil().max(1.0);
                offset_us += (cycles - 1.0) * period;
            }
        }
        self.song_pos_us = duration - offset_us;
        if range.is_none() && let Some(pb) = &self.playback {
            let end_us = pb.smf.duration_us as f64;
            if self.event_cursor >= pb.smf.events.len() && self.song_pos_us >= end_us {
                self.accepted.release_smf((block_frames - 1) as u32, out_events);
                self.song_pos_us = end_us;
                self.is_playing = false;
                self.revision = self.revision.wrapping_add(1);
            }
        }
        insertion_sort_by_offset(out_events);
    }

    fn wrap_loop(&mut self, frame: u32, out: &mut Vec<SampleAccurateEvent>) {
        let Some(ab) = &self.ab_loop else { return };
        self.accepted.release_smf(frame, out);
        self.event_cursor = ab.start_cursor;
        for &event in &ab.loop_start_chase_events {
            if let Some(ev) = convert_non_note_chase_event(event, frame) {
                self.accepted.emit(Source::Smf, ev, out);
            }
        }
    }
}

enum Source {
    Live,
    Smf,
}

struct AcceptedEvents {
    live: ActiveVoiceBitset,
    hardware: ActiveVoiceBitset,
    smf: ActiveVoiceBitset,
    drops: u64,
}

impl AcceptedEvents {
    fn emit(
        &mut self,
        source: Source,
        event: SampleAccurateEvent,
        out: &mut Vec<SampleAccurateEvent>,
    ) -> bool {
        let result = admit(out, event);
        self.drops += result.drops();
        match result {
            Admission::Rejected => return false,
            Admission::HardwareReset(channel, _) => self.hardware.clear_channel(channel),
            Admission::Silenced(_) => {
                self.live.clear();
                self.smf.clear();
            }
            Admission::Accepted | Admission::Displaced => {}
        }
        let voices = match source {
            Source::Live if event.hardware_input => &mut self.hardware,
            Source::Live => &mut self.live,
            Source::Smf => &mut self.smf,
        };
        match event.kind {
            PluginEventKind::NoteOn { channel, pitch, .. } => voices.note_on(channel, pitch),
            PluginEventKind::NoteOff { channel, pitch, .. } => voices.note_off(channel, pitch),
            PluginEventKind::ControlChange {
                channel,
                controller: CC_ALL_NOTES_OFF | CC_ALL_SOUND_OFF,
                ..
            } => {
                if event.hardware_input {
                    self.hardware.clear_channel(channel);
                } else {
                    self.smf.clear_channel(channel);
                    self.live.clear_channel(channel);
                }
            }
            _ => {}
        }
        true
    }

    fn release_smf(&mut self, sample_offset: u32, out: &mut Vec<SampleAccurateEvent>) {
        if self.smf.is_empty() {
            return;
        }
        for ch in 0..16 {
            while let Some(pitch) = self.smf.first_pitch(ch) {
                let off = SampleAccurateEvent::note_off(sample_offset, ch, pitch, 0.0);
                if !self.emit(Source::Smf, off, out) {
                    return;
                }
            }
        }
    }
}

fn translate_midi_event(
    resolved: ResolvedMidiEvent,
    sample_offset: u32,
    velocity_curve: &RtVelocityCurve,
) -> Option<SampleAccurateEvent> {
    match resolved {
        ResolvedMidiEvent::NoteOn {
            channel,
            pitch,
            velocity_norm,
            ..
        } => {
            let (mapped_norm, mapped_14bit) = velocity_curve.evaluate_with_14bit(velocity_norm);
            Some(SampleAccurateEvent::note_on_14bit(
                sample_offset,
                channel,
                pitch,
                mapped_norm,
                mapped_14bit,
            ))
        }
        ResolvedMidiEvent::NoteOff {
            channel,
            pitch,
            release_velocity_norm,
            ..
        } => Some(SampleAccurateEvent::note_off(
            sample_offset,
            channel,
            pitch,
            release_velocity_norm,
        )),
        ResolvedMidiEvent::Cc88PrefixLatched { .. } => None,
        ResolvedMidiEvent::PassThrough { message, .. } => match message {
            ParsedMidiMessage::ControlChange {
                channel,
                controller,
                value,
            } => Some(SampleAccurateEvent::control_change(
                sample_offset,
                channel,
                controller,
                value,
            )),
            ParsedMidiMessage::PitchBend { channel, value } => {
                Some(SampleAccurateEvent::pitch_bend(sample_offset, channel, value))
            }
            ParsedMidiMessage::ProgramChange { channel, program } => {
                Some(SampleAccurateEvent::program_change(
                    sample_offset,
                    channel,
                    program,
                ))
            }
            ParsedMidiMessage::PolyPressure {
                channel,
                pitch,
                pressure,
            } => Some(SampleAccurateEvent::new(
                sample_offset,
                PluginEventKind::PolyPressure {
                    channel,
                    pitch,
                    pressure,
                },
            )),
            ParsedMidiMessage::ChannelPressure { channel, pressure } => {
                Some(SampleAccurateEvent::new(
                    sample_offset,
                    PluginEventKind::ChannelPressure { channel, pressure },
                ))
            }
            ParsedMidiMessage::NoteOn { .. }
            | ParsedMidiMessage::NoteOff { .. }
            | ParsedMidiMessage::Other { .. } => None,
        },
    }
}

fn convert_non_note_chase_event(
    event: TimestampedMidiEvent,
    sample_offset: u32,
) -> Option<SampleAccurateEvent> {
    match event.parse() {
        ParsedMidiMessage::ControlChange {
            channel,
            controller,
            value,
        } => Some(SampleAccurateEvent::control_change(
            sample_offset,
            channel,
            controller,
            value,
        )),
        ParsedMidiMessage::PitchBend { channel, value } => {
            Some(SampleAccurateEvent::pitch_bend(sample_offset, channel, value))
        }
        ParsedMidiMessage::ProgramChange { channel, program } => {
            Some(SampleAccurateEvent::program_change(
                sample_offset,
                channel,
                program,
            ))
        }
        _ => None,
    }
}

/// Stable, zero-allocation in-place insertion sort by `sample_offset`.
#[inline]
fn insertion_sort_by_offset(events: &mut [SampleAccurateEvent]) {
    for i in 1..events.len() {
        let key = events[i];
        let mut j = i;
        while j > 0 && events[j - 1].sample_offset > key.sample_offset {
            events[j] = events[j - 1];
            j -= 1;
        }
        events[j] = key;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use msk_core::{CC_SUSTAIN, DEFAULT_TEMPO_US_PER_QUARTER};
    use msk_midi::{load_smf_bytes, write_smf_960_from_events};

    fn playback(events: &[TimestampedMidiEvent]) -> Result<PreparedSmfPlayback, AudioError> {
        // 960 us per quarter at 960 PPQN makes one tick exactly one microsecond.
        let bytes = write_smf_960_from_events(events, 960)?;
        Ok(PreparedSmfPlayback::from_smf(Arc::new(load_smf_bytes(&bytes)?)))
    }

    #[test]
    fn smf_cc88_follows_its_track_across_seek_and_loop() -> Result<(), AudioError> {
        use msk_midi::{SmfWriteEvent, write_smf_960_multitrack};
        let event = |tick, event| SmfWriteEvent { tick, event };
        let bytes = write_smf_960_multitrack(
            &[
                vec![
                    event(0, TimestampedMidiEvent::control_change(0, 0, 88, 73, 0, 0)),
                    event(2000, TimestampedMidiEvent::note_on(0, 0, 60, 100, 0, 0)),
                    event(4000, TimestampedMidiEvent::note_on(0, 0, 62, 100, 0, 0)),
                ],
                vec![event(
                    1000,
                    TimestampedMidiEvent::note_on(0, 0, 61, 100, 0, 0),
                )],
            ],
            &[],
            &[msk_core::TempoChange {
                tick: 0,
                us_per_quarter: 960,
            }],
        )?;
        let pb = PreparedSmfPlayback::from_smf(Arc::new(load_smf_bytes(&bytes)?));
        let ab = PreparedAbLoop::compute(&pb, AbLoopRange::new(1000, 3000, true)?);
        let seek = PreparedSeek::compute(&pb, 1000);
        let mut sched = SampleAccurateScheduler::new();
        let mut out = Vec::with_capacity(64);
        sched.load_smf(Box::new(pb), &mut out);
        sched.set_ab_loop(Some(Box::new(ab)));
        sched.set_playing(true, &mut out);
        for pass in 0..2 {
            if pass == 1 {
                sched.apply_prepared_seek(&seek, &mut out);
            }
            out.clear();
            sched.advance_smf_block(
                if pass == 0 { 240 } else { 192 },
                48_000,
                &RtVelocityCurve::default(),
                &mut out,
            );
            let notes: Vec<_> = out
                .iter()
                .filter_map(|event| match event.kind {
                    PluginEventKind::NoteOn {
                        pitch,
                        velocity_14bit,
                        ..
                    } => Some((pitch, velocity_14bit)),
                    _ => None,
                })
                .collect();
            assert_eq!(notes, [(61, 12800), (60, 12873), (61, 12800), (60, 12873)]);
        }
        Ok(())
    }

    fn looping(end: u64) -> Result<SampleAccurateScheduler, AudioError> {
        let pb = playback(&[
            TimestampedMidiEvent::note_on(0, 0, 60, 100, 0, 0),
            TimestampedMidiEvent::note_on(end, 0, 72, 100, 0, 0),
        ])?;
        let ab = PreparedAbLoop::compute(&pb, AbLoopRange::new(0, end, true)?);
        let mut sched = SampleAccurateScheduler::new();
        sched.load_smf(Box::new(pb), &mut Vec::new());
        sched.set_ab_loop(Some(Box::new(ab)));
        sched.set_playing(true, &mut Vec::new());
        Ok(sched)
    }

    #[test]
    fn exact_loop_end_releases_and_retriggers_only_at_next_block_zero() -> Result<(), AudioError> {
        let mut sched = looping(1000)?;
        let mut out = Vec::with_capacity(64);
        let curve = RtVelocityCurve::default();
        sched.advance_smf_block(48, 48_000, &curve, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(sched.song_position_us(), 0);
        out.clear();
        sched.advance_smf_block(48, 48_000, &curve, &mut out);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|e| e.sample_offset == 0));
        assert!(matches!(out[0].kind, PluginEventKind::NoteOff { pitch: 60, .. }));
        assert!(matches!(out[1].kind, PluginEventKind::NoteOn { pitch: 60, .. }));
        Ok(())
    }

    #[test]
    fn fractional_loop_carries_phase_across_blocks() -> Result<(), AudioError> {
        for frames in [4800, 48] {
            let mut sched = looping(1010)?;
            let mut out = Vec::with_capacity(512);
            let mut positions = Vec::new();
            for start in (0..4800).step_by(frames) {
                out.clear();
                sched.advance_smf_block(frames, 48_000, &RtVelocityCurve::default(), &mut out);
                for ev in &out {
                    if let PluginEventKind::NoteOn { pitch, .. } = ev.kind {
                        assert_eq!(pitch, 60);
                        positions.push(start + ev.sample_offset as usize);
                    }
                }
            }
            assert_eq!(sched.song_position_us(), 100_000 % 1010);
            assert_eq!(positions.len(), 99);
            out.clear();
            sched.advance_smf_block(1, 48_000, &RtVelocityCurve::default(), &mut out);
            assert_eq!(out.len(), 2);
            assert!(matches!(out[1].kind, PluginEventKind::NoteOn { pitch: 60, .. }));
            positions.push(4800 + out[1].sample_offset as usize);
            assert_eq!(positions, (0..100).map(|n| (n * 1010 * 48 + 500) / 1000).collect::<Vec<_>>());
        }
        Ok(())
    }

    #[test]
    fn sub_sample_loop_never_dispatches_b_or_runs_past_it() -> Result<(), AudioError> {
        let mut sched = looping(1)?;
        let mut out = Vec::with_capacity(512);
        sched.advance_smf_block(128, 48_000, &RtVelocityCurve::default(), &mut out);
        assert!(!out.is_empty() && out.len() <= 257);
        assert!(out.iter().all(|e| e.sample_offset < 128
            && !matches!(e.kind, PluginEventKind::NoteOn { pitch: 72, .. })));
        assert_eq!(sched.song_position_us(), 0);
        Ok(())
    }

    #[test]
    fn seek_does_not_invent_future_ccs_or_duplicate_boundary_events() -> Result<(), AudioError> {
        let pb = playback(&[
            TimestampedMidiEvent::note_on(0, 0, 61, 100, 0, 0),
            TimestampedMidiEvent::control_change(1000, 0, 7, 90, 0, 0),
            TimestampedMidiEvent::control_change(2000, 0, 120, 0, 0, 0),
            TimestampedMidiEvent::control_change(3000, 0, CC_SUSTAIN, 127, 0, 0),
        ])?;
        assert!(PreparedSeek::compute(&pb, 0).chase_events.is_empty());
        let seek = PreparedSeek::compute(&pb, 1000);
        assert!(seek.chase_events.is_empty());
        let later = PreparedSeek::compute(&pb, 2500);
        assert_eq!(later.chase_events.len(), 1);
        assert!(matches!(later.chase_events[0].parse(),
            ParsedMidiMessage::ControlChange { controller: 7, value: 90, .. }));
        let mut sched = SampleAccurateScheduler::new();
        let mut out = Vec::with_capacity(64);
        sched.load_smf(Box::new(pb), &mut out);
        sched.apply_prepared_seek(&seek, &mut out);
        sched.set_playing(true, &mut out);
        sched.advance_smf_block(1, 48_000, &RtVelocityCurve::default(), &mut out);
        assert_eq!(out, [SampleAccurateEvent::control_change(0, 0, 7, 90)]);
        Ok(())
    }

    #[test]
    fn reload_releases_all_remaining_strikes_of_the_same_pitch() -> Result<(), AudioError> {
        let on = TimestampedMidiEvent::note_on(0, 1, 60, 90, 0, 0);
        let pb = playback(&[on, on, on, TimestampedMidiEvent::note_off(995, 1, 60, 0, 0, 0),
            TimestampedMidiEvent::note_off(10_000, 1, 60, 0, 0, 0)])?;
        let mut sched = SampleAccurateScheduler::new();
        let mut out = Vec::with_capacity(64);
        sched.load_smf(Box::new(pb.clone()), &mut out);
        sched.set_playing(true, &mut out);
        let curve = RtVelocityCurve::default();
        sched.advance_smf_block(48, 48_000, &curve, &mut out);
        assert_eq!(sched.smf_active_voices().active_count(), 3);
        out.clear();
        sched.advance_smf_block(1, 48_000, &curve, &mut out);
        assert_eq!(out, [SampleAccurateEvent::note_off(0, 1, 60, 0.0)]);
        assert_eq!(sched.smf_active_voices().active_count(), 2);
        out.clear();
        sched.load_smf(Box::new(pb), &mut out);
        assert_eq!(out, [SampleAccurateEvent::note_off(0, 1, 60, 0.0); 2]);
        assert!(sched.smf_active_voices().is_empty());
        Ok(())
    }

    #[test]
    fn all_notes_off_keeps_overlapping_hardware_and_song_state_independent() {
        let mut scheduler = SampleAccurateScheduler::new();
        let mut out = Vec::with_capacity(64);
        let note = SampleAccurateEvent::note_on(0, 0, 60, 0.8);
        let hardware = SampleAccurateEvent {
            hardware_input: true,
            ..note
        };
        let off = SampleAccurateEvent::control_change(0, 0, CC_ALL_NOTES_OFF, 0);
        scheduler.accepted.emit(Source::Smf, note, &mut out);
        scheduler.accepted.emit(Source::Live, hardware, &mut out);
        scheduler.accepted.emit(
            Source::Live,
            SampleAccurateEvent {
                hardware_input: true,
                ..off
            },
            &mut out,
        );
        assert!(scheduler.live_active_voices().is_empty());
        assert!(scheduler.smf_active_voices().is_active(0, 60));
        scheduler.accepted.emit(Source::Live, hardware, &mut out);
        scheduler.accepted.emit(Source::Smf, off, &mut out);
        assert!(scheduler.smf_active_voices().is_empty());
        assert!(scheduler.live_active_voices().is_active(0, 60));
    }

    #[test]
    fn saturated_note_burst_silences_all_channels_and_resynchronizes_both_sources() {
        let mut scheduler = SampleAccurateScheduler::new();
        let mut events = Vec::with_capacity(64);
        for pitch in 0..64 {
            let source = if pitch < 32 {
                Source::Smf
            } else {
                Source::Live
            };
            scheduler.accepted.emit(
                source,
                SampleAccurateEvent::note_on(0, 1, pitch, 0.8),
                &mut events,
            );
        }
        scheduler.accepted.release_smf(5, &mut events);
        assert_eq!(scheduler.take_event_drops(), 64);
        assert!(scheduler.live_active_voices().is_empty());
        assert!(scheduler.smf_active_voices().is_empty());
        for channel in 0..16 {
            assert!(events.contains(&SampleAccurateEvent::control_change(
                5,
                channel,
                CC_ALL_SOUND_OFF,
                0
            )));
        }
    }

    #[test]
    fn live_events_emit_at_offset_zero_and_smf_ab_loop_chases_state_and_silences_active_voices()
    -> Result<(), AudioError> {
        // At 960 PPQN / 120 BPM (500_000 us/quarter), 12 ticks = 6_250 us = 300 samples @ 48 kHz exactly.
        // Build an SMF where CC64=115 at 0us, NoteOn(60) at 12_500us (frame 600, held past loop end!),
        // CC64=0 at 18_750us (frame 900), and loop range is [6_250us, 25_000us) (wrap at frame 1200).
        let raw_events = vec![
            TimestampedMidiEvent::control_change(0, 0, CC_SUSTAIN, 115, 0, 0),
            TimestampedMidiEvent::note_on(12_500, 0, 60, 100, 0, 0),
            TimestampedMidiEvent::control_change(18_750, 0, CC_SUSTAIN, 0, 0, 0),
            TimestampedMidiEvent::note_off(50_000, 0, 60, 0, 0, 0),
        ];
        let bytes = write_smf_960_from_events(&raw_events, DEFAULT_TEMPO_US_PER_QUARTER)?;
        let smf = Arc::new(load_smf_bytes(&bytes)?);
        let prepared = PreparedSmfPlayback::from_smf(smf);
        let ab_range = AbLoopRange::new(6_250, 25_000, true)?;
        let prepared_ab = PreparedAbLoop::compute(&prepared, ab_range);

        let mut sched = SampleAccurateScheduler::new();
        let mut out = Vec::with_capacity(128);
        let _ = sched.load_smf(Box::new(prepared), &mut out);
        let _ = sched.set_ab_loop(Some(Box::new(prepared_ab)));

        let curve = RtVelocityCurve::default();
        sched.set_playing(true, &mut out);

        // Live event must ALWAYS land at sample_offset = 0.
        sched.push_live_event(TimestampedMidiEvent::note_on(999, 0, 72, 110, 0, 0), &curve, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].sample_offset, 0);

        // Advance 1500 frames at 48 kHz (= 31_250 us):
        // - Crosses NoteOn(60) at 12_500 us (= frame 600)
        // - Crosses CC64=0 at 18_750 us (= frame 900)
        // - Hits A-B wrap at 25_000 us (= frame 1200): emits NoteOff(60) + chases CC64=115!
        // - Continues from 6_250 us to 12_500 us (remaining 6_250 us = 300 frames).
        sched.advance_smf_block(1500, 48_000, &curve, &mut out);

        let note_on_60 = out.iter().find(|e| {
            matches!(e.kind, PluginEventKind::NoteOn { pitch: 60, .. })
        });
        assert_eq!(note_on_60.map(|e| e.sample_offset), Some(600));

        let note_off_60 = out.iter().find(|e| {
            matches!(e.kind, PluginEventKind::NoteOff { pitch: 60, .. })
        });
        assert_eq!(note_off_60.map(|e| e.sample_offset), Some(1200));

        // Chased CC64=115 restored right at wrap offset 1200!
        let chased_sustain = out.iter().find(|e| {
            e.sample_offset == 1200
                && matches!(
                    e.kind,
                    PluginEventKind::ControlChange {
                        controller: CC_SUSTAIN,
                        value: 115,
                        ..
                    }
                )
        });
        assert!(chased_sustain.is_some(), "expected CC64=115 chased at loop wrap");
        Ok(())
    }
}
