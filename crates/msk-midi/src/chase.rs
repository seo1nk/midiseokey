//! MIDI State Chase index and active-voice tracking for click-free Seek and A-B Looping.
//!
//! During normal seek or A-B loop wrap-around, we avoid calling a hard `reset()` (which cuts
//! off piano string resonance and reverb tails abruptly). Instead, [`ActiveVoiceBitset`] emits
//! `NoteOff` only for currently sounding keys, while [`MidiStateChaseIndex`] restores the exact
//! controller state (`CC64`, `CC66`, `CC67`, `PitchBend`, `ProgramChange`, and any other CCs)
//! active at the destination timestamp via O(log N) binary search.

use crate::error::MidiError;
use crate::smf::{LoadedSmf, SmfTimelineEvent};
use msk_core::{
    CC_HIGH_RES_VELOCITY, CC_SOFT, CC_SOSTENUTO, CC_SUSTAIN, EVENT_FLAG_SYNTHETIC,
    ParsedMidiMessage, TimestampedMidiEvent,
};
use std::collections::BTreeMap;

/// Default center pitch-bend value (`8192`).
pub const PITCH_BEND_CENTER: u16 = 8192;

/// 16-channel × 128-note bitset tracking currently held physical MIDI keys without allocation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ActiveVoiceBitset {
    channels: [u128; 16],
}

impl ActiveVoiceBitset {
    /// Creates an empty bitset with no active voices.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { channels: [0; 16] }
    }

    /// Marks `(channel, pitch)` as sounding.
    #[inline]
    pub fn note_on(&mut self, channel: u8, pitch: u8) {
        let ch = (channel & 0x0F) as usize;
        let bit = 1_u128 << (pitch & 0x7F);
        self.channels[ch] |= bit;
    }

    /// Marks `(channel, pitch)` as released.
    #[inline]
    pub fn note_off(&mut self, channel: u8, pitch: u8) {
        let ch = (channel & 0x0F) as usize;
        let bit = 1_u128 << (pitch & 0x7F);
        self.channels[ch] &= !bit;
    }

    /// Applies a [`TimestampedMidiEvent`] to the bitset (`NoteOn` vel > 0 sets bit, `NoteOff` / `NoteOn` vel == 0 clears it).
    #[inline]
    pub fn apply_event(&mut self, event: TimestampedMidiEvent) {
        match event.parse() {
            ParsedMidiMessage::NoteOn {
                channel,
                pitch,
                velocity,
            } => {
                if velocity > 0 {
                    self.note_on(channel, pitch);
                } else {
                    self.note_off(channel, pitch);
                }
            }
            ParsedMidiMessage::NoteOff { channel, pitch, .. } => {
                self.note_off(channel, pitch);
            }
            _ => {}
        }
    }

    /// Returns `true` if `(channel, pitch)` is currently active.
    #[inline]
    #[must_use]
    pub const fn is_active(&self, channel: u8, pitch: u8) -> bool {
        let ch = (channel & 0x0F) as usize;
        (self.channels[ch] & (1_u128 << (pitch & 0x7F))) != 0
    }

    /// Returns the total number of active notes across all 16 channels.
    #[inline]
    #[must_use]
    pub fn active_count(&self) -> u32 {
        self.channels.iter().map(|bits| bits.count_ones()).sum()
    }

    /// Returns `true` if no keys are currently held on any channel.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.channels.iter().all(|&bits| bits == 0)
    }

    /// Clears all active voice bits.
    #[inline]
    pub fn clear(&mut self) {
        self.channels = [0; 16];
    }

    /// Emits synthetic `NoteOff` events for every currently active voice and clears the bitset.
    pub fn drain_note_offs(&mut self, timestamp_us: u64) -> Vec<TimestampedMidiEvent> {
        let mut out = Vec::with_capacity(self.active_count() as usize);
        for (ch, bits) in self.channels.iter_mut().enumerate() {
            let mut remaining = *bits;
            while remaining != 0 {
                let pitch = remaining.trailing_zeros() as u8;
                out.push(TimestampedMidiEvent::note_off(
                    timestamp_us,
                    ch as u8,
                    pitch,
                    0,
                    0,
                    EVENT_FLAG_SYNTHETIC,
                ));
                remaining &= remaining - 1;
            }
            *bits = 0;
        }
        out
    }
}

/// Validated A-B loop range in song microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbLoopRange {
    /// Loop start timestamp (A) in song microseconds.
    pub start_us: u64,
    /// Loop end timestamp (B) in song microseconds.
    pub end_us: u64,
    /// Whether looping is active.
    pub enabled: bool,
}

impl AbLoopRange {
    /// Creates a new validated A-B loop range (`start_us < end_us`).
    pub fn new(start_us: u64, end_us: u64, enabled: bool) -> Result<Self, MidiError> {
        if start_us >= end_us {
            return Err(MidiError::InvalidLoopRange { start_us, end_us });
        }
        Ok(Self {
            start_us,
            end_us,
            enabled,
        })
    }

    /// Returns `true` if playback at `current_us` should wrap back to `start_us`.
    #[inline]
    #[must_use]
    pub const fn should_wrap(self, current_us: u64) -> bool {
        self.enabled && current_us >= self.end_us
    }
}

/// Snapshot of MIDI controller states recovered at a specific song timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChasedMidiState {
    /// Per-channel Sustain Pedal (`CC64`) values (`0..=127`).
    pub sustain_cc64: [u8; 16],
    /// Per-channel Sostenuto Pedal (`CC66`) values (`0..=127`).
    pub sostenuto_cc66: [u8; 16],
    /// Per-channel Soft Pedal (`CC67`) values (`0..=127`).
    pub soft_cc67: [u8; 16],
    /// Per-channel 14-bit Pitch Bend (`0..=16383`, default `8192`).
    pub pitch_bend: [u16; 16],
    /// Per-channel last Program Change (`0..=127`), if any occurred at or before the target time.
    pub program_change: [Option<u8>; 16],
    /// Any additional controllers `(channel, controller) -> value` seen in the SMF.
    pub extra_ccs: BTreeMap<(u8, u8), u8>,
}

impl ChasedMidiState {
    /// Returns the maximum normalized sustain pedal value (`0.0..=1.0`) across all channels,
    /// suitable for snapping [`msk_core::PedalSmoother`] on seek.
    #[must_use]
    pub fn max_sustain_norm(&self) -> f32 {
        let max_val = self.sustain_cc64.iter().copied().max().unwrap_or(0);
        f32::from(max_val.min(127)) / 127.0
    }
}

/// Complete sequence of synthetic MIDI events needed to perform a clean seek or A-B loop wrap.
#[derive(Debug, Clone)]
pub struct ChaseTransition {
    /// Targeted `NoteOff` events for voices that were sounding before the seek.
    pub note_offs: Vec<TimestampedMidiEvent>,
    /// Controller, Pitch Bend, and Program Change restoration events at the target timestamp.
    pub chase_events: Vec<TimestampedMidiEvent>,
    /// Full chased controller snapshot.
    pub state: ChasedMidiState,
}

impl ChaseTransition {
    /// Returns all events in exact dispatch order: `note_offs` followed by `chase_events`.
    #[must_use]
    pub fn all_events(&self) -> Vec<TimestampedMidiEvent> {
        let mut all = Vec::with_capacity(self.note_offs.len() + self.chase_events.len());
        all.extend_from_slice(&self.note_offs);
        all.extend_from_slice(&self.chase_events);
        all
    }
}

/// Pre-indexed controller timeline supporting O(log N) MIDI State Chase at any song position.
#[derive(Debug, Clone)]
pub struct MidiStateChaseIndex {
    cc_timelines: BTreeMap<(u8, u8), Vec<(u64, u8)>>,
    pitch_bend_timelines: [Vec<(u64, u16)>; 16],
    program_timelines: [Vec<(u64, u8)>; 16],
    active_channels: u16,
}

impl MidiStateChaseIndex {
    /// Builds a chase index from a [`LoadedSmf`].
    #[must_use]
    pub fn from_smf(smf: &LoadedSmf) -> Self {
        Self::from_events(&smf.events)
    }

    /// Builds a chase index from chronologically sorted [`SmfTimelineEvent`]s.
    #[must_use]
    pub fn from_events(events: &[SmfTimelineEvent]) -> Self {
        let mut cc_timelines: BTreeMap<(u8, u8), Vec<(u64, u8)>> = BTreeMap::new();
        let mut pitch_bend_timelines: [Vec<(u64, u16)>; 16] = Default::default();
        let mut program_timelines: [Vec<(u64, u8)>; 16] = Default::default();
        let mut active_channels = 0_u16;

        for ev in events {
            match ev.event.parse() {
                ParsedMidiMessage::NoteOn { channel, .. }
                | ParsedMidiMessage::NoteOff { channel, .. } => {
                    active_channels |= 1_u16 << (channel & 0x0F);
                }
                ParsedMidiMessage::ControlChange {
                    channel,
                    controller,
                    value,
                } => {
                    active_channels |= 1_u16 << (channel & 0x0F);
                    // Never chase transient CA-031 CC88 prefixes across seek boundaries.
                    if controller == CC_HIGH_RES_VELOCITY {
                        continue;
                    }
                    let series = cc_timelines.entry((channel, controller)).or_default();
                    if let Some(last) = series.last_mut()
                        && last.0 == ev.time_us
                    {
                        last.1 = value;
                    } else {
                        series.push((ev.time_us, value));
                    }
                }
                ParsedMidiMessage::PitchBend { channel, value } => {
                    let ch = (channel & 0x0F) as usize;
                    active_channels |= 1_u16 << ch;
                    let series = &mut pitch_bend_timelines[ch];
                    if let Some(last) = series.last_mut()
                        && last.0 == ev.time_us
                    {
                        last.1 = value;
                    } else {
                        series.push((ev.time_us, value));
                    }
                }
                ParsedMidiMessage::ProgramChange { channel, program } => {
                    let ch = (channel & 0x0F) as usize;
                    active_channels |= 1_u16 << ch;
                    let series = &mut program_timelines[ch];
                    if let Some(last) = series.last_mut()
                        && last.0 == ev.time_us
                    {
                        last.1 = program;
                    } else {
                        series.push((ev.time_us, program));
                    }
                }
                _ => {}
            }
        }

        // Ensure timeline invariants even if input wasn't pre-sorted.
        for series in cc_timelines.values_mut() {
            series.sort_by_key(|&(t, _)| t);
        }
        for series in &mut pitch_bend_timelines {
            series.sort_by_key(|&(t, _)| t);
        }
        for series in &mut program_timelines {
            series.sort_by_key(|&(t, _)| t);
        }

        Self {
            cc_timelines,
            pitch_bend_timelines,
            program_timelines,
            active_channels,
        }
    }

    /// Queries the exact MIDI controller state at `target_us` (inclusive of events at `target_us`).
    #[must_use]
    pub fn state_at(&self, target_us: u64) -> ChasedMidiState {
        let mut sustain_cc64 = [0_u8; 16];
        let mut sostenuto_cc66 = [0_u8; 16];
        let mut soft_cc67 = [0_u8; 16];
        let mut pitch_bend = [PITCH_BEND_CENTER; 16];
        let mut program_change = [None; 16];
        let mut extra_ccs = BTreeMap::new();

        for (&(ch, cc), series) in &self.cc_timelines {
            let val = lookup_latest_u8(series, target_us).unwrap_or(0);
            let idx = (ch & 0x0F) as usize;
            match cc {
                CC_SUSTAIN => sustain_cc64[idx] = val,
                CC_SOSTENUTO => sostenuto_cc66[idx] = val,
                CC_SOFT => soft_cc67[idx] = val,
                _ => {
                    extra_ccs.insert((ch, cc), val);
                }
            }
        }

        for ch in 0..16 {
            if let Some(pb) = lookup_latest_u16(&self.pitch_bend_timelines[ch], target_us) {
                pitch_bend[ch] = pb;
            }
            program_change[ch] = lookup_latest_u8(&self.program_timelines[ch], target_us);
        }

        ChasedMidiState {
            sustain_cc64,
            sostenuto_cc66,
            soft_cc67,
            pitch_bend,
            program_change,
            extra_ccs,
        }
    }

    /// Computes a complete seek / A-B loop transition:
    /// 1. Emits `NoteOff` only for voices active in `active_voices` (and clears them).
    /// 2. Restores `CC64`, `CC66`, `CC67`, `PitchBend`, `ProgramChange`, and any other tracked CCs
    ///    for channels used in the SMF at `target_us`.
    pub fn build_seek_transition(
        &self,
        active_voices: &mut ActiveVoiceBitset,
        target_us: u64,
        emit_timestamp_us: u64,
    ) -> ChaseTransition {
        let note_offs = active_voices.drain_note_offs(emit_timestamp_us);
        let state = self.state_at(target_us);
        let mut chase_events = Vec::new();

        for ch in 0..16_u8 {
            if (self.active_channels & (1_u16 << ch)) == 0 {
                continue;
            }
            let idx = ch as usize;

            if let Some(prog) = state.program_change[idx] {
                chase_events.push(TimestampedMidiEvent::program_change(
                    emit_timestamp_us,
                    ch,
                    prog,
                    0,
                    EVENT_FLAG_SYNTHETIC,
                ));
            }

            // Always restore the three piano pedals on active channels so a seek back to a
            // pedal-up section properly releases an earlier held sustain pedal.
            for (cc, val) in [
                (CC_SUSTAIN, state.sustain_cc64[idx]),
                (CC_SOSTENUTO, state.sostenuto_cc66[idx]),
                (CC_SOFT, state.soft_cc67[idx]),
            ] {
                if self.cc_timelines.contains_key(&(ch, cc)) || val != 0 {
                    chase_events.push(TimestampedMidiEvent::control_change(
                        emit_timestamp_us,
                        ch,
                        cc,
                        val,
                        0,
                        EVENT_FLAG_SYNTHETIC,
                    ));
                }
            }

            if !self.pitch_bend_timelines[idx].is_empty()
                || state.pitch_bend[idx] != PITCH_BEND_CENTER
            {
                chase_events.push(TimestampedMidiEvent::pitch_bend(
                    emit_timestamp_us,
                    ch,
                    state.pitch_bend[idx],
                    0,
                    EVENT_FLAG_SYNTHETIC,
                ));
            }
        }

        for (&(ch, cc), &val) in &state.extra_ccs {
            chase_events.push(TimestampedMidiEvent::control_change(
                emit_timestamp_us,
                ch,
                cc,
                val,
                0,
                EVENT_FLAG_SYNTHETIC,
            ));
        }

        ChaseTransition {
            note_offs,
            chase_events,
            state,
        }
    }
}

fn lookup_latest_u8(series: &[(u64, u8)], target_us: u64) -> Option<u8> {
    let pos = series.partition_point(|&(t, _)| t <= target_us);
    if pos == 0 {
        None
    } else {
        Some(series[pos - 1].1)
    }
}

fn lookup_latest_u16(series: &[(u64, u16)], target_us: u64) -> Option<u16> {
    let pos = series.partition_point(|&(t, _)| t <= target_us);
    if pos == 0 {
        None
    } else {
        Some(series[pos - 1].1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_transition_silences_only_active_notes_and_chases_pedals() -> Result<(), MidiError> {
        let events = vec![
            SmfTimelineEvent {
                tick: 0,
                time_us: 0,
                track_index: 0,
                event: TimestampedMidiEvent::control_change(0, 0, CC_SUSTAIN, 0, 0, 0),
            },
            SmfTimelineEvent {
                tick: 480,
                time_us: 250_000,
                track_index: 0,
                event: TimestampedMidiEvent::control_change(250_000, 0, CC_SUSTAIN, 110, 0, 0),
            },
            SmfTimelineEvent {
                tick: 960,
                time_us: 500_000,
                track_index: 0,
                event: TimestampedMidiEvent::pitch_bend(500_000, 0, 10_000, 0, 0),
            },
            SmfTimelineEvent {
                tick: 1920,
                time_us: 1_000_000,
                track_index: 0,
                event: TimestampedMidiEvent::control_change(1_000_000, 0, CC_SUSTAIN, 0, 0, 0),
            },
        ];

        let index = MidiStateChaseIndex::from_events(&events);
        let mut voices = ActiveVoiceBitset::new();
        voices.note_on(0, 60);
        voices.note_on(0, 64);

        // Seek to 750ms: CC64 should be 110, PitchBend 10_000, only notes 60 & 64 turned off.
        let transition = index.build_seek_transition(&mut voices, 750_000, 999_000);
        assert!(voices.is_empty());
        assert_eq!(transition.note_offs.len(), 2);
        assert_eq!(transition.state.sustain_cc64[0], 110);
        assert_eq!(transition.state.pitch_bend[0], 10_000);
        assert!((transition.state.max_sustain_norm() - 110.0 / 127.0).abs() < 1e-4);

        // Verify A-B loop range validation.
        let ab = AbLoopRange::new(250_000, 1_000_000, true)?;
        assert!(!ab.should_wrap(999_999));
        assert!(ab.should_wrap(1_000_000));
        assert!(AbLoopRange::new(500, 500, true).is_err());
        Ok(())
    }
}
