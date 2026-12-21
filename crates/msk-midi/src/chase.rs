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

/// Per-key reference counts with a bitset for sparse, allocation-free release scans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveVoiceBitset {
    channels: [u128; 16],
    counts: [[u16; 128]; 16],
}

impl Default for ActiveVoiceBitset {
    fn default() -> Self {
        Self::new()
    }
}

impl ActiveVoiceBitset {
    /// Creates an empty tracker.
    #[must_use]
    pub const fn new() -> Self {
        Self { channels: [0; 16], counts: [[0; 128]; 16] }
    }

    /// Snapshot of two independent sources, counting overlapping strikes.
    #[must_use]
    pub fn combined(&self, other: &Self) -> Self {
        let mut result = self.clone();
        for ch in 0..16 {
            let mut bits = other.channels[ch];
            result.channels[ch] |= bits;
            while bits != 0 {
                let key = bits.trailing_zeros() as usize;
                result.counts[ch][key] =
                    result.counts[ch][key].saturating_add(other.counts[ch][key]);
                bits &= bits - 1;
            }
        }
        result
    }

    /// Adds a voice, including repeated strikes of an already held key.
    pub fn note_on(&mut self, channel: u8, pitch: u8) {
        let ch = usize::from(channel & 15);
        let key = usize::from(pitch & 127);
        let count = &mut self.counts[ch][key];
        *count = count.saturating_add(1);
        self.channels[ch] |= 1_u128 << key;
    }

    /// Releases one strike without silencing any overlapping strikes.
    pub fn note_off(&mut self, channel: u8, pitch: u8) {
        let ch = usize::from(channel & 15);
        let key = usize::from(pitch & 127);
        let count = &mut self.counts[ch][key];
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.channels[ch] &= !(1_u128 << key);
        }
    }

    /// Clears all strikes on a channel after All Notes Off or All Sound Off.
    pub fn clear_channel(&mut self, channel: u8) {
        let ch = usize::from(channel & 15);
        self.channels[ch] = 0;
        self.counts[ch].fill(0);
    }

    /// Returns the lowest active pitch on a channel, if any.
    pub fn first_pitch(&self, channel: u8) -> Option<u8> {
        let bits = self.channels[usize::from(channel & 15)];
        (bits != 0).then_some(bits.trailing_zeros() as u8)
    }

    /// Applies a [`TimestampedMidiEvent`] to the per-key counts.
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
            ParsedMidiMessage::ControlChange {
                channel, controller: msk_core::CC_ALL_SOUND_OFF | msk_core::CC_ALL_NOTES_OFF, ..
            } => self.clear_channel(channel),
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
        self.counts.iter().flatten().copied().map(u32::from).sum()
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
        *self = Self::new();
    }

    /// Emits synthetic `NoteOff` events for every currently active voice and clears the bitset.
    pub fn drain_note_offs(&mut self, timestamp_us: u64) -> Vec<TimestampedMidiEvent> {
        let mut out = Vec::with_capacity(self.active_count() as usize);
        for ch in 0..16 {
            while let Some(pitch) = self.first_pitch(ch) {
                self.note_off(ch, pitch);
                out.push(TimestampedMidiEvent::note_off(
                    timestamp_us, ch, pitch, 0, 0, EVENT_FLAG_SYNTHETIC,
                ));
            }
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
    pub sustain_cc64: [Option<u8>; 16],
    /// Per-channel Sostenuto Pedal (`CC66`) values (`0..=127`).
    pub sostenuto_cc66: [Option<u8>; 16],
    /// Per-channel Soft Pedal (`CC67`) values (`0..=127`).
    pub soft_cc67: [Option<u8>; 16],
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
        let max_val = self.sustain_cc64.iter().flatten().copied().max().unwrap_or(0);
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
                    // Exclude velocity prefixes, data increments/decrements and channel-mode commands.
                    if matches!(controller, CC_HIGH_RES_VELOCITY | 96 | 97 | 120..=127) {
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
        self.state_through(Some(target_us))
    }

    /// Returns the maximum current `CC64` sustain value across all 16 channels at `target_us`.
    /// Looks up only sustain events, including those at `target_us`, without allocating.
    #[must_use]
    pub fn sustain_cc64_at(&self, target_us: u64) -> u8 {
        self.sustain_for_channels(target_us, u16::MAX)
    }

    /// Maximum pedal value for the visible channels (bit 0 is MIDI channel 1).
    #[must_use]
    pub fn sustain_for_channels(&self, target_us: u64, channels: u16) -> u8 {
        let mut max_val = 0_u8;
        let mut mask = self.active_channels & channels;
        while mask != 0 {
            let ch = mask.trailing_zeros() as u8;
            mask &= mask - 1;
            if let Some(series) = self.cc_timelines.get(&(ch, CC_SUSTAIN))
                && let Some(val) = lookup_latest(series, target_us)
            {
                max_val = max_val.max(val);
            }
        }
        max_val
    }

    fn state_through(&self, through_us: Option<u64>) -> ChasedMidiState {
        let mut sustain_cc64 = [None; 16];
        let mut sostenuto_cc66 = [None; 16];
        let mut soft_cc67 = [None; 16];
        let mut pitch_bend = [PITCH_BEND_CENTER; 16];
        let mut program_change = [None; 16];
        let mut extra_ccs = BTreeMap::new();

        for (&(ch, cc), series) in &self.cc_timelines {
            let Some(val) = through_us.and_then(|t| lookup_latest(series, t)) else { continue };
            let idx = (ch & 0x0F) as usize;
            match cc {
                CC_SUSTAIN => sustain_cc64[idx] = Some(val),
                CC_SOSTENUTO => sostenuto_cc66[idx] = Some(val),
                CC_SOFT => soft_cc67[idx] = Some(val),
                _ => {
                    extra_ccs.insert((ch, cc), val);
                }
            }
        }

        for ch in 0..16 {
            if let Some(pb) = through_us.and_then(|t| lookup_latest(&self.pitch_bend_timelines[ch], t)) {
                pitch_bend[ch] = pb;
            }
            program_change[ch] = through_us.and_then(|t| lookup_latest(&self.program_timelines[ch], t));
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
        // The scheduler owns events exactly at the target, including at time zero.
        let state = self.state_through(target_us.checked_sub(1));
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

            for (cc, val) in [
                (CC_SUSTAIN, state.sustain_cc64[idx]),
                (CC_SOSTENUTO, state.sostenuto_cc66[idx]),
                (CC_SOFT, state.soft_cc67[idx]),
            ] {
                if let Some(val) = val {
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

            if self.pitch_bend_timelines[idx].first().is_some_and(|&(t, _)| t < target_us)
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

fn lookup_latest<T: Copy>(series: &[(u64, T)], through_us: u64) -> Option<T> {
    let pos = series.partition_point(|&(t, _)| t <= through_us);
    Some(series[pos.checked_sub(1)?].1)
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
                velocity_lsb: None,
                event: TimestampedMidiEvent::control_change(0, 0, CC_SUSTAIN, 0, 0, 0),
            },
            SmfTimelineEvent {
                tick: 480,
                time_us: 250_000,
                track_index: 0,
                velocity_lsb: None,
                event: TimestampedMidiEvent::control_change(250_000, 0, CC_SUSTAIN, 110, 0, 0),
            },
            SmfTimelineEvent {
                tick: 960,
                time_us: 500_000,
                track_index: 0,
                velocity_lsb: None,
                event: TimestampedMidiEvent::pitch_bend(500_000, 0, 10_000, 0, 0),
            },
            SmfTimelineEvent {
                tick: 1920,
                time_us: 1_000_000,
                track_index: 0,
                velocity_lsb: None,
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
        assert_eq!(transition.state.sustain_cc64[0], Some(110));
        assert_eq!(transition.state.pitch_bend[0], 10_000);
        assert!((transition.state.max_sustain_norm() - 110.0 / 127.0).abs() < 1e-4);

        // Verify A-B loop range validation.
        let ab = AbLoopRange::new(250_000, 1_000_000, true)?;
        assert!(!ab.should_wrap(999_999));
        assert!(ab.should_wrap(1_000_000));
        assert!(AbLoopRange::new(500, 500, true).is_err());
        Ok(())
    }

    #[test]
    fn chase_excludes_all_channel_mode_ccs_120_to_127_and_never_synthesizes_unseen_zeros() {
        let mut events = vec![SmfTimelineEvent {
            tick: 0,
            time_us: 0,
            track_index: 0,
            velocity_lsb: None,
            event: TimestampedMidiEvent::note_on(0, 0, 60, 100, 0, 0),
        }];
        // Every excluded controller (CC88, 96, 97, and all channel-mode CCs 120..=127) at t = 1_000.
        for cc in [CC_HIGH_RES_VELOCITY, 96, 97]
            .into_iter()
            .chain(120_u8..=127)
        {
            events.push(SmfTimelineEvent {
                tick: 10,
                time_us: 1_000,
                track_index: 0,
                velocity_lsb: None,
                event: TimestampedMidiEvent::control_change(1_000, 0, cc, 64, 0, 0),
            });
        }
        // Legitimate controllers appear later at t = 10_000.
        events.push(SmfTimelineEvent {
            tick: 100,
            time_us: 10_000,
            track_index: 0,
            velocity_lsb: None,
            event: TimestampedMidiEvent::control_change(10_000, 0, CC_SUSTAIN, 127, 0, 0),
        });
        events.push(SmfTimelineEvent {
            tick: 100,
            time_us: 10_000,
            track_index: 0,
            velocity_lsb: None,
            event: TimestampedMidiEvent::control_change(10_000, 0, CC_SOSTENUTO, 100, 0, 0),
        });
        events.push(SmfTimelineEvent {
            tick: 100,
            time_us: 10_000,
            track_index: 0,
            velocity_lsb: None,
            event: TimestampedMidiEvent::control_change(10_000, 0, CC_SOFT, 80, 0, 0),
        });
        events.push(SmfTimelineEvent {
            tick: 100,
            time_us: 10_000,
            track_index: 0,
            velocity_lsb: None,
            event: TimestampedMidiEvent::control_change(10_000, 0, 7, 95, 0, 0),
        });
        events.push(SmfTimelineEvent {
            tick: 100,
            time_us: 10_000,
            track_index: 0,
            velocity_lsb: None,
            event: TimestampedMidiEvent::pitch_bend(10_000, 0, 12_000, 0, 0),
        });
        events.push(SmfTimelineEvent {
            tick: 100,
            time_us: 10_000,
            track_index: 0,
            velocity_lsb: None,
            event: TimestampedMidiEvent::program_change(10_000, 0, 5, 0, 0),
        });

        let index = MidiStateChaseIndex::from_events(&events);

        // At t = 5_000: excluded CCs at t = 1_000 must NOT be chased, and future CCs at t = 10_000
        // must NOT synthesize zero/default events.
        let mid_state = index.state_at(5_000);
        assert_eq!(mid_state.sustain_cc64[0], None);
        assert_eq!(mid_state.sostenuto_cc66[0], None);
        assert_eq!(mid_state.soft_cc67[0], None);
        assert_eq!(mid_state.program_change[0], None);
        assert!(mid_state.extra_ccs.is_empty());

        let mut voices = ActiveVoiceBitset::new();
        let before_future = index.build_seek_transition(&mut voices, 5_000, 5_000);
        assert!(before_future.chase_events.is_empty());

        // At t = 15_000: only the 6 legitimate events from t = 10_000 are chased; 120..=127 remain absent.
        let after_future = index.build_seek_transition(&mut voices, 15_000, 15_000);
        assert_eq!(after_future.chase_events.len(), 6);
        assert!(!after_future.chase_events.iter().any(|ev| matches!(
            ev.parse(),
            ParsedMidiMessage::ControlChange {
                controller: CC_HIGH_RES_VELOCITY | 96 | 97 | 120..=127,
                ..
            }
        )));
    }

    #[test]
    fn active_voice_bitset_refcounts_overlapping_strikes_and_clears_on_all_notes_off() {
        let mut voices = ActiveVoiceBitset::new();
        voices.note_on(2, 64);
        voices.note_on(2, 64);
        voices.note_on(2, 64);
        voices.note_on(5, 72);
        assert_eq!(voices.active_count(), 4);
        assert!(voices.is_active(2, 64));

        // One release leaves two overlapping strikes active on (ch=2, pitch=64).
        voices.note_off(2, 64);
        assert!(voices.is_active(2, 64));
        assert_eq!(voices.active_count(), 3);

        // CC123 (All Notes Off) on channel 5 clears only channel 5.
        voices.apply_event(TimestampedMidiEvent::control_change(
            100,
            5,
            msk_core::CC_ALL_NOTES_OFF,
            0,
            0,
            0,
        ));
        assert!(!voices.is_active(5, 72));
        assert_eq!(voices.active_count(), 2);

        // Draining emits one NoteOff per remaining strike and empties the tracker.
        let offs = voices.drain_note_offs(500);
        assert_eq!(offs.len(), 2);
        assert!(voices.is_empty());
    }

    #[test]
    fn sustain_cc64_at_matches_full_chased_state() {
        let events = [
            (1_000, 0, CC_SUSTAIN, 64),
            (2_000, 15, CC_SUSTAIN, 110),
            (2_000, 15, CC_SUSTAIN, 100),
            (2_000, 1, CC_SOSTENUTO, 127),
            (3_000, 15, CC_SUSTAIN, 0),
        ]
        .map(|(time_us, channel, controller, value)| SmfTimelineEvent {
            tick: 0,
            time_us,
            track_index: 0,
            velocity_lsb: None,
            event: TimestampedMidiEvent::control_change(time_us, channel, controller, value, 0, 0),
        });
        let index = MidiStateChaseIndex::from_events(&events);
        for t in [0_u64, 1_000, 1_500, 2_000, 2_500, 3_000, 5_000] {
            let expected = index
                .state_at(t)
                .sustain_cc64
                .iter()
                .flatten()
                .copied()
                .max()
                .unwrap_or(0);
            assert_eq!(index.sustain_cc64_at(t), expected);
        }
    }
}
