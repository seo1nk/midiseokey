//! Fixed-size (`262,144` elements / `4.0 MiB`) always-on retrospective MIDI ring buffer.
//!
//! Continuously records incoming hardware MIDI events without heap allocations after creation.
//! Supports automatic take boundary detection via silence gaps (all keys released AND `CC64 < 10`
//! for at least 5.0 seconds), leading controller state completion, and trailing `NoteOff`
//! completion for broken-take safety.

use crate::chase::{ActiveVoiceBitset, PITCH_BEND_CENTER};
use crate::error::MidiError;
use crate::smf::write_smf_960_from_events;
use msk_core::{
    CC_HIGH_RES_VELOCITY, CC_SOFT, CC_SOSTENUTO, CC_SUSTAIN, DEFAULT_TEMPO_US_PER_QUARTER, EVENT_FLAG_SYNTHETIC,
    ParsedMidiMessage, TimestampedMidiEvent,
};

/// Fixed capacity of [`RetrospectiveMidiBuffer`]: `2^18 = 262,144` events (`4.0 MiB`).
pub const RETROSPECTIVE_CAPACITY: usize = 262_144;
/// Default silence gap threshold used to separate takes (`5.0 seconds`).
pub const DEFAULT_TAKE_SILENCE_GAP_US: u64 = 5_000_000;
/// Sustain pedal threshold below which the damper is considered lifted (`CC64 < 10`).
pub const SILENCE_PEDAL_THRESHOLD: u8 = 10;

/// Logical index range (in chronological buffer order `0..len`) of an automatically detected take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetrospectiveTakeRange {
    /// Inclusive chronological start index in the buffer.
    pub start_index: usize,
    /// Exclusive chronological end index in the buffer.
    pub end_index: usize,
    /// Timestamp (`monotonic_us`) of the first event in this take.
    pub start_us: u64,
    /// Timestamp (`monotonic_us`) of the last event in this take.
    pub end_us: u64,
}

/// Self-contained take extracted from [`RetrospectiveMidiBuffer`], complete with leading CC
/// initialization and trailing `NoteOff` completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedTake {
    /// Complete chronological event list ready for `960 PPQN` SMF export.
    pub events: Vec<TimestampedMidiEvent>,
    /// Number of synthetic leading CC/PitchBend/Program events prepended.
    pub leading_cc_count: usize,
    /// Number of synthetic trailing NoteOff / pedal-release events appended.
    pub trailing_completion_count: usize,
}

/// Fixed-capacity `262,144`-element (`4.0 MiB`) always-on retrospective MIDI ring buffer.
#[derive(Debug, Clone)]
pub struct RetrospectiveMidiBuffer {
    storage: Box<[TimestampedMidiEvent]>,
    write_pos: usize,
    len: usize,
    total_pushed: u64,
}

impl Default for RetrospectiveMidiBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl RetrospectiveMidiBuffer {
    /// Allocates a new fixed `262,144`-element (`4.0 MiB`) ring buffer on the heap.
    #[must_use]
    pub fn new() -> Self {
        let storage = vec![TimestampedMidiEvent::default(); RETROSPECTIVE_CAPACITY].into_boxed_slice();
        Self {
            storage,
            write_pos: 0,
            len: 0,
            total_pushed: 0,
        }
    }

    /// Returns the fixed buffer capacity (`262,144`).
    #[inline]
    #[must_use]
    pub const fn capacity(&self) -> usize {
        RETROSPECTIVE_CAPACITY
    }

    /// Returns the number of events currently retained (`0..=262_144`).
    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when no events are stored.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the cumulative number of events pushed since creation or last [`Self::clear`].
    #[inline]
    #[must_use]
    pub const fn total_pushed(&self) -> u64 {
        self.total_pushed
    }

    /// Pushes an event in O(1) time with zero allocations, overwriting the oldest entry when full.
    #[inline]
    pub fn push(&mut self, event: TimestampedMidiEvent) {
        self.storage[self.write_pos] = event;
        self.write_pos = (self.write_pos + 1) & (RETROSPECTIVE_CAPACITY - 1);
        if self.len < RETROSPECTIVE_CAPACITY {
            self.len += 1;
        }
        self.total_pushed = self.total_pushed.saturating_add(1);
    }

    /// Clears the ring buffer without deallocating storage.
    #[inline]
    pub fn clear(&mut self) {
        self.write_pos = 0;
        self.len = 0;
        self.total_pushed = 0;
    }

    /// Returns the `index`-th event in chronological order (`0` = oldest, `len - 1` = newest).
    #[inline]
    #[must_use]
    pub fn get(&self, index: usize) -> Option<TimestampedMidiEvent> {
        if index >= self.len {
            return None;
        }
        let start = self.oldest_physical_index();
        let phys = (start + index) & (RETROSPECTIVE_CAPACITY - 1);
        Some(self.storage[phys])
    }

    /// Iterates over all buffered events from oldest to newest without allocating.
    pub fn iter_chronological(&self) -> impl Iterator<Item = TimestampedMidiEvent> + '_ {
        let start = self.oldest_physical_index();
        (0..self.len).map(move |offset| {
            let phys = (start + offset) & (RETROSPECTIVE_CAPACITY - 1);
            self.storage[phys]
        })
    }

    // Keep leading CA-031 CC88 velocity prefixes with the take's opening note(s) for both
    // detected and manual cuts, even across intervening pedal CCs or multi-channel chord prefixes,
    // without crossing an earlier note boundary, previous take, or silence gap.
    fn include_velocity_prefix(&self, index: usize, min_index: usize, max_age_us: u64) -> usize {
        let Some(anchor) = self.get(index) else {
            return index;
        };
        if matches!(
            anchor.parse(),
            ParsedMidiMessage::NoteOff { .. } | ParsedMidiMessage::NoteOn { velocity: 0, .. }
        ) {
            return index;
        }
        let floor = min_index.min(index);
        let mut start = index;
        let mut cursor = index;
        while cursor > floor {
            let prev_idx = cursor - 1;
            let Some(prev) = self.get(prev_idx) else {
                break;
            };
            if anchor.monotonic_us.saturating_sub(prev.monotonic_us) >= max_age_us {
                break;
            }
            match prev.parse() {
                ParsedMidiMessage::NoteOn { .. } | ParsedMidiMessage::NoteOff { .. } => break,
                ParsedMidiMessage::ControlChange {
                    controller: CC_HIGH_RES_VELOCITY,
                    ..
                } if prev.port_id == anchor.port_id => {
                    start = prev_idx;
                }
                _ => {}
            }
            cursor = prev_idx;
        }
        start
    }

    /// Detects musical takes separated by silence gaps where all keys are released AND
    /// sustain pedal `CC64 < 10` for at least `silence_gap_us` microseconds.
    #[must_use]
    pub fn detect_takes(&self, silence_gap_us: u64) -> Vec<RetrospectiveTakeRange> {
        if self.len == 0 {
            return Vec::new();
        }

        let mut takes = Vec::new();
        let mut voices = ActiveVoiceBitset::new();
        let mut sustain_cc64 = [0_u8; 16];

        let mut current_start: Option<usize> = None;
        let mut current_last_active_idx: usize = 0;
        let mut silence_since_us: Option<u64> = None;

        for (idx, ev) in self.iter_chronological().enumerate() {
            // Check if a qualifying silence gap elapsed before this event arrived.
            if let Some(sil_start) = silence_since_us
                && ev.monotonic_us.saturating_sub(sil_start) >= silence_gap_us
                && let Some(start_idx) = current_start.take()
            {
                let end_idx = current_last_active_idx + 1;
                if let (Some(first_ev), Some(last_ev)) =
                    (self.get(start_idx), self.get(current_last_active_idx))
                {
                    takes.push(RetrospectiveTakeRange {
                        start_index: start_idx,
                        end_index: end_idx,
                        start_us: first_ev.monotonic_us,
                        end_us: last_ev.monotonic_us,
                    });
                }
                silence_since_us = None;
            }

            // Update musical state from this event.
            let is_activity_trigger = match ev.parse() {
                ParsedMidiMessage::NoteOn {
                    channel,
                    pitch,
                    velocity,
                } => {
                    if velocity > 0 {
                        voices.note_on(channel, pitch);
                        true
                    } else {
                        voices.note_off(channel, pitch);
                        false
                    }
                }
                ParsedMidiMessage::NoteOff { channel, pitch, .. } => {
                    voices.note_off(channel, pitch);
                    false
                }
                ParsedMidiMessage::ControlChange {
                    channel,
                    controller: CC_SUSTAIN,
                    value,
                } => {
                    sustain_cc64[(channel & 0x0F) as usize] = value;
                    value >= SILENCE_PEDAL_THRESHOLD
                }
                _ => false,
            };

            if current_start.is_none() {
                // Begin a take on the first actual note or meaningful pedal press (or any event if active).
                if is_activity_trigger || !voices.is_empty() {
                    let min_idx = takes
                        .last()
                        .map_or(0, |t: &RetrospectiveTakeRange| t.end_index);
                    current_start =
                        Some(self.include_velocity_prefix(idx, min_idx, silence_gap_us));
                    current_last_active_idx = idx;
                }
            } else {
                current_last_active_idx = idx;
            }

            let all_pedals_up = sustain_cc64
                .iter()
                .all(|&val| val < SILENCE_PEDAL_THRESHOLD);
            if voices.is_empty() && all_pedals_up {
                if silence_since_us.is_none() {
                    silence_since_us = Some(ev.monotonic_us);
                }
            } else {
                silence_since_us = None;
            }
        }

        if let Some(start_idx) = current_start {
            let end_idx = current_last_active_idx + 1;
            if let (Some(first_ev), Some(last_ev)) =
                (self.get(start_idx), self.get(current_last_active_idx))
            {
                takes.push(RetrospectiveTakeRange {
                    start_index: start_idx,
                    end_index: end_idx,
                    start_us: first_ev.monotonic_us,
                    end_us: last_ev.monotonic_us,
                });
            }
        }

        takes
    }

    /// Extracts a take over `range`, injecting leading CC state carried from earlier buffered
    /// events and appending trailing `NoteOff` (and pedal release) for any notes left open.
    #[must_use]
    pub fn extract_take(&self, range: RetrospectiveTakeRange) -> ExtractedTake {
        let start_idx = self.include_velocity_prefix(
            range.start_index.min(self.len),
            0,
            DEFAULT_TAKE_SILENCE_GAP_US,
        );
        let end_idx = range.end_index.min(self.len);
        if start_idx >= end_idx {
            return ExtractedTake {
                events: Vec::new(),
                leading_cc_count: 0,
                trailing_completion_count: 0,
            };
        }

        let mut pre_sustain = [0_u8; 16];
        let mut pre_sostenuto = [0_u8; 16];
        let mut pre_soft = [0_u8; 16];
        let mut pre_pitch_bend = [PITCH_BEND_CENTER; 16];
        let mut pre_program = [None; 16];

        for idx in 0..start_idx {
            if let Some(ev) = self.get(idx) {
                match ev.parse() {
                    ParsedMidiMessage::ControlChange {
                        channel,
                        controller,
                        value,
                    } => {
                        let ch = (channel & 0x0F) as usize;
                        match controller {
                            CC_SUSTAIN => pre_sustain[ch] = value,
                            CC_SOSTENUTO => pre_sostenuto[ch] = value,
                            CC_SOFT => pre_soft[ch] = value,
                            _ => {}
                        }
                    }
                    ParsedMidiMessage::PitchBend { channel, value } => {
                        pre_pitch_bend[(channel & 0x0F) as usize] = value;
                    }
                    ParsedMidiMessage::ProgramChange { channel, program } => {
                        pre_program[(channel & 0x0F) as usize] = Some(program);
                    }
                    _ => {}
                }
            }
        }

        let take_start_us = self.get(start_idx).map_or(0, |e| e.monotonic_us);
        let mut events = Vec::with_capacity((end_idx - start_idx) + 16);

        // Leading CC / controller completion at take_start_us.
        for ch in 0..16_u8 {
            let idx = ch as usize;
            if let Some(prog) = pre_program[idx] {
                events.push(TimestampedMidiEvent::program_change(
                    take_start_us,
                    ch,
                    prog,
                    0,
                    EVENT_FLAG_SYNTHETIC,
                ));
            }
            if pre_sustain[idx] > 0 {
                events.push(TimestampedMidiEvent::control_change(
                    take_start_us,
                    ch,
                    CC_SUSTAIN,
                    pre_sustain[idx],
                    0,
                    EVENT_FLAG_SYNTHETIC,
                ));
            }
            if pre_sostenuto[idx] > 0 {
                events.push(TimestampedMidiEvent::control_change(
                    take_start_us,
                    ch,
                    CC_SOSTENUTO,
                    pre_sostenuto[idx],
                    0,
                    EVENT_FLAG_SYNTHETIC,
                ));
            }
            if pre_soft[idx] > 0 {
                events.push(TimestampedMidiEvent::control_change(
                    take_start_us,
                    ch,
                    CC_SOFT,
                    pre_soft[idx],
                    0,
                    EVENT_FLAG_SYNTHETIC,
                ));
            }
            if pre_pitch_bend[idx] != PITCH_BEND_CENTER {
                events.push(TimestampedMidiEvent::pitch_bend(
                    take_start_us,
                    ch,
                    pre_pitch_bend[idx],
                    0,
                    EVENT_FLAG_SYNTHETIC,
                ));
            }
        }
        let leading_cc_count = events.len();

        // Copy raw take events while tracking active voices and pedal state.
        let mut voices = ActiveVoiceBitset::new();
        let mut end_sustain = pre_sustain;
        let mut end_sostenuto = pre_sostenuto;
        let mut end_soft = pre_soft;
        let mut last_us = take_start_us;

        for idx in start_idx..end_idx {
            if let Some(ev) = self.get(idx) {
                last_us = last_us.max(ev.monotonic_us);
                voices.apply_event(ev);
                if let ParsedMidiMessage::ControlChange {
                    channel,
                    controller,
                    value,
                } = ev.parse()
                {
                    let ch = (channel & 0x0F) as usize;
                    match controller {
                        CC_SUSTAIN => end_sustain[ch] = value,
                        CC_SOSTENUTO => end_sostenuto[ch] = value,
                        CC_SOFT => end_soft[ch] = value,
                        _ => {}
                    }
                }
                events.push(ev);
            }
        }

        // Trailing NoteOff and held-pedal completion so the exported take never has hanging notes.
        let completion_us = last_us.saturating_add(1_000);
        let note_offs = voices.drain_note_offs(completion_us);
        let mut trailing_completion_count = note_offs.len();
        events.extend(note_offs);

        for ch in 0..16_u8 {
            let idx = ch as usize;
            for (cc, held_val) in [
                (CC_SUSTAIN, end_sustain[idx]),
                (CC_SOSTENUTO, end_sostenuto[idx]),
                (CC_SOFT, end_soft[idx]),
            ] {
                if held_val > 0 {
                    events.push(TimestampedMidiEvent::control_change(
                        completion_us,
                        ch,
                        cc,
                        0,
                        0,
                        EVENT_FLAG_SYNTHETIC,
                    ));
                    trailing_completion_count += 1;
                }
            }
        }

        ExtractedTake {
            events,
            leading_cc_count,
            trailing_completion_count,
        }
    }

    /// Automatically detects takes with `silence_gap_us` (default [`DEFAULT_TAKE_SILENCE_GAP_US`])
    /// and extracts the most recent take.
    #[must_use]
    pub fn extract_latest_take(&self, silence_gap_us: u64) -> Option<ExtractedTake> {
        let takes = self.detect_takes(silence_gap_us);
        let latest = takes.last().copied()?;
        Some(self.extract_take(latest))
    }

    /// Extracts the most recent take and exports it directly as a `960 PPQN` Standard MIDI File.
    pub fn export_latest_take_smf_960(
        &self,
        silence_gap_us: u64,
    ) -> Result<Option<Vec<u8>>, MidiError> {
        let Some(take) = self.extract_latest_take(silence_gap_us) else {
            return Ok(None);
        };
        let smf = write_smf_960_from_events(&take.events, DEFAULT_TEMPO_US_PER_QUARTER)?;
        Ok(Some(smf))
    }

    #[inline]
    fn oldest_physical_index(&self) -> usize {
        if self.len < RETROSPECTIVE_CAPACITY {
            0
        } else {
            self.write_pos
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smf::load_smf_bytes;

    #[test]
    fn same_tick_chord_preserves_both_velocity_prefixes_through_take_and_smf() -> Result<(), MidiError> {
        let events = [
            TimestampedMidiEvent::control_change(100, 0, CC_HIGH_RES_VELOCITY, 30, 0, 0),
            TimestampedMidiEvent::note_on(101, 0, 65, 65, 0, 0),
            TimestampedMidiEvent::control_change(102, 0, CC_HIGH_RES_VELOCITY, 55, 0, 0),
            TimestampedMidiEvent::note_on(103, 0, 77, 77, 0, 0),
            TimestampedMidiEvent::note_off(100_000, 0, 65, 0, 0, 0),
            TimestampedMidiEvent::note_off(100_000, 0, 77, 0, 0, 0),
        ];
        let mut buf = RetrospectiveMidiBuffer::new();
        for event in events {
            buf.push(event);
        }
        let range = buf.detect_takes(DEFAULT_TAKE_SILENCE_GAP_US)[0];
        assert_eq!(range.start_index, 0);
        let take = buf.extract_take(RetrospectiveTakeRange { start_index: 1, ..range });
        assert_eq!(take.events, events);
        let loaded = load_smf_bytes(&write_smf_960_from_events(&take.events, DEFAULT_TEMPO_US_PER_QUARTER)?)?;
        for (actual, expected) in loaded.events.iter().zip(events).take(4) {
            assert_eq!(actual.tick, 0);
            assert_eq!(actual.event.parse(), expected.parse());
        }
        assert_eq!(loaded.notes.len(), 2);
        for (note, (msb, lsb)) in loaded.notes.iter().zip([(65, 30), (77, 55)]) {
            assert_eq!((note.velocity_norm * 16383.0).round() as u16, (msb << 7) | lsb);
        }
        Ok(())
    }

    #[test]
    fn retrospective_splits_on_5s_silence_and_completes_leading_cc_and_trailing_note_off()
    -> Result<(), MidiError> {
        let mut buf = RetrospectiveMidiBuffer::new();
        assert_eq!(buf.capacity(), 262_144);

        // Take 1: 0s..1s, soft pedal (CC67) left on at 90 before Take 2.
        buf.push(TimestampedMidiEvent::control_change(0, 0, CC_SOFT, 90, 0, 0));
        buf.push(TimestampedMidiEvent::note_on(100_000, 0, 60, 80, 0, 0));
        buf.push(TimestampedMidiEvent::note_off(1_000_000, 0, 60, 0, 0, 0));

        // 6-second silence gap (all keys up, CC64 == 0 < 10) -> splits Take 2 at 7.0s.
        // Take 2 has a hanging note (pitch 64 with NO NoteOff) and held sustain pedal.
        buf.push(TimestampedMidiEvent::control_change(
            7_000_000, 0, CC_SUSTAIN, 100, 0, 0,
        ));
        buf.push(TimestampedMidiEvent::note_on(7_100_000, 0, 64, 92, 0, 0));

        let takes = buf.detect_takes(DEFAULT_TAKE_SILENCE_GAP_US);
        assert_eq!(takes.len(), 2);

        let latest = buf
            .extract_latest_take(DEFAULT_TAKE_SILENCE_GAP_US)
            .ok_or_else(|| MidiError::SmfWrite("missing latest take".to_owned()))?;
        // Leading CC67=90 should be injected before Take 2's events.
        assert!(latest.leading_cc_count >= 1);
        assert!(latest.events.iter().any(|e| matches!(
            e.parse(),
            ParsedMidiMessage::ControlChange {
                channel: 0,
                controller: CC_SOFT,
                value: 90,
            }
        )));
        // Trailing NoteOff for pitch 64 and CC64=0 release should be appended.
        assert!(latest.trailing_completion_count >= 2);
        assert!(latest.events.iter().any(|e| matches!(
            e.parse(),
            ParsedMidiMessage::NoteOff {
                channel: 0,
                pitch: 64,
                ..
            }
        )));

        // Export to 960 PPQN SMF and reload cleanly.
        let smf_bytes = buf
            .export_latest_take_smf_960(DEFAULT_TAKE_SILENCE_GAP_US)?
            .ok_or_else(|| MidiError::SmfWrite("missing exported bytes".to_owned()))?;
        let loaded = load_smf_bytes(&smf_bytes)?;
        assert_eq!(loaded.ppqn, 960);
        assert_eq!(loaded.notes.len(), 1);
        assert_eq!(loaded.notes[0].pitch, 64);
        Ok(())
    }

    #[test]
    fn held_sustain_pedal_prevents_premature_silence_split() {
        let mut buf = RetrospectiveMidiBuffer::new();
        buf.push(TimestampedMidiEvent::control_change(0, 0, CC_SUSTAIN, 64, 0, 0));
        buf.push(TimestampedMidiEvent::note_on(100_000, 0, 60, 80, 0, 0));
        buf.push(TimestampedMidiEvent::note_off(500_000, 0, 60, 0, 0, 0));
        // 6 seconds pass, BUT CC64 is still >= 10 -> still the SAME take!
        buf.push(TimestampedMidiEvent::note_on(6_800_000, 0, 62, 85, 0, 0));
        buf.push(TimestampedMidiEvent::note_off(7_200_000, 0, 62, 0, 0, 0));

        let takes = buf.detect_takes(DEFAULT_TAKE_SILENCE_GAP_US);
        assert_eq!(takes.len(), 1);
    }

    #[test]
    fn ring_buffer_overwrites_oldest_without_growing_beyond_capacity() {
        let mut buf = RetrospectiveMidiBuffer::new();
        for i in 0..(RETROSPECTIVE_CAPACITY + 10) {
            buf.push(TimestampedMidiEvent::note_on(i as u64, 0, 60, 64, 0, 0));
        }
        assert_eq!(buf.len(), RETROSPECTIVE_CAPACITY);
        assert_eq!(buf.total_pushed(), (RETROSPECTIVE_CAPACITY + 10) as u64);
        assert_eq!(buf.get(0).map(|e| e.monotonic_us), Some(10));
        assert_eq!(
            buf.get(RETROSPECTIVE_CAPACITY - 1).map(|e| e.monotonic_us),
            Some((RETROSPECTIVE_CAPACITY + 9) as u64)
        );
    }

    #[test]
    fn leading_cc88_survives_intervening_pedal_and_multichannel_chord_without_crossing_silence()
    -> Result<(), MidiError> {
        let mut buf = RetrospectiveMidiBuffer::new();
        // Take 1 followed by an orphan stale CC88 before a >5s silence gap.
        buf.push(TimestampedMidiEvent::note_on(0, 0, 60, 80, 0, 0));
        buf.push(TimestampedMidiEvent::note_off(200_000, 0, 60, 0, 0, 0));
        buf.push(TimestampedMidiEvent::control_change(
            300_000,
            0,
            CC_HIGH_RES_VELOCITY,
            120,
            0,
            0,
        ));

        // Take 2 at 7.0s: two channels latch CC88 prefixes before CC64 pedal down and same-tick NoteOns.
        buf.push(TimestampedMidiEvent::control_change(
            7_000_000,
            1,
            CC_HIGH_RES_VELOCITY,
            55,
            0,
            0,
        ));
        buf.push(TimestampedMidiEvent::control_change(
            7_000_001,
            0,
            CC_HIGH_RES_VELOCITY,
            30,
            0,
            0,
        ));
        buf.push(TimestampedMidiEvent::control_change(
            7_000_002,
            0,
            CC_SUSTAIN,
            127,
            0,
            0,
        ));
        buf.push(TimestampedMidiEvent::note_on(7_000_003, 0, 65, 65, 0, 0));
        buf.push(TimestampedMidiEvent::note_on(7_000_004, 1, 77, 77, 0, 0));
        buf.push(TimestampedMidiEvent::note_off(7_200_000, 0, 65, 0, 0, 0));
        buf.push(TimestampedMidiEvent::note_off(7_200_000, 1, 77, 0, 0, 0));
        buf.push(TimestampedMidiEvent::control_change(
            7_250_000,
            0,
            CC_SUSTAIN,
            0,
            0,
            0,
        ));

        let takes = buf.detect_takes(DEFAULT_TAKE_SILENCE_GAP_US);
        assert_eq!(takes.len(), 2);
        // Take 2 must start at index 3 (CC88 ch1=55), excluding index 2 (stale pre-silence CC88=120).
        assert_eq!(takes[1].start_index, 3);

        let exported = buf
            .export_latest_take_smf_960(DEFAULT_TAKE_SILENCE_GAP_US)?
            .ok_or_else(|| MidiError::SmfWrite("missing exported take".to_owned()))?;
        let loaded = load_smf_bytes(&exported)?;
        assert_eq!(loaded.notes.len(), 2);
        assert_eq!(loaded.notes[0].pitch, 65);
        assert_eq!(
            (loaded.notes[0].velocity_norm * 16_383.0).round() as u16,
            (65_u16 << 7) | 30
        );
        assert_eq!(loaded.notes[1].pitch, 77);
        assert_eq!(
            (loaded.notes[1].velocity_norm * 16_383.0).round() as u16,
            (77_u16 << 7) | 55
        );
        Ok(())
    }
}
