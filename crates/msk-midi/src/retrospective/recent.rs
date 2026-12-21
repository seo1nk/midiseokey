//! An explicit clock cut across silence gaps, including notes crossing either edge.
use super::*;
use msk_core::{Cc88StateMachine, ResolvedMidiEvent};

/// Duration of the performer-view shortcut in microseconds.
pub const RECENT_WINDOW_US: u64 = 120_000_000;

const CONTROLLERS: [u8; 9] = [0, 32, 1, 7, 10, 11, CC_SUSTAIN, CC_SOSTENUTO, CC_SOFT];

#[derive(Debug, Clone, Copy, Default)]
struct Strike {
    velocity: u8,
    port: u16,
    prefix: Option<(u8, u16)>,
}

#[derive(Debug, Clone, Copy)]
struct Setting {
    value: u8,
    port: u16,
    cursor: u64,
}

/// State immediately before the oldest retained event. Updated only on ring
/// overwrite. No event history or heap growth is needed to carry a held key.
#[derive(Debug, Clone)]
pub(super) struct CutState {
    last_us: Option<u64>,
    prefix_ports: [u16; 16],
    voices: ActiveVoiceBitset,
    strikes: [[Strike; 128]; 16],
    pending: Cc88StateMachine,
    cc: [[Option<Setting>; CONTROLLERS.len()]; 16],
    program: [Option<Setting>; 16],
    bend: [(u16, u16); 16],
}

impl Default for CutState {
    fn default() -> Self {
        Self {
            last_us: None,
            prefix_ports: [0; 16],
            voices: ActiveVoiceBitset::new(),
            strikes: [[Strike::default(); 128]; 16],
            pending: Cc88StateMachine::new(),
            cc: [[None; CONTROLLERS.len()]; 16],
            program: [None; 16],
            bend: [(PITCH_BEND_CENTER, 0); 16],
        }
    }
}

impl CutState {
    pub(super) fn apply(&mut self, event: TimestampedMidiEvent) {
        // Retained events already carry their resolved track when cropping.
        self.apply_at(event, 0);
    }

    pub(super) fn apply_at(&mut self, event: TimestampedMidiEvent, cursor: u64) {
        let setting = |value| Setting {
            value,
            port: event.port_id,
            cursor,
        };
        self.last_us = Some(self.last_us.unwrap_or_default().max(event.monotonic_us));
        self.voices.apply_event(event);
        if let ResolvedMidiEvent::NoteOn {
            channel,
            pitch,
            velocity_14bit,
            used_cc88,
            ..
        } = self.pending.process_event(event)
        {
            self.strikes[channel as usize][pitch as usize] = Strike {
                velocity: (velocity_14bit >> 7) as u8,
                port: event.port_id,
                prefix: used_cc88.then_some((
                    (velocity_14bit & 127) as u8,
                    self.prefix_ports[channel as usize],
                )),
            };
        }
        match event.parse() {
            ParsedMidiMessage::ProgramChange { channel, program } => {
                self.program[channel as usize] = Some(setting(program))
            }
            ParsedMidiMessage::PitchBend { channel, value } => {
                self.bend[channel as usize] = (value, event.port_id)
            }
            ParsedMidiMessage::ControlChange {
                channel,
                controller,
                value,
            } => {
                let ch = channel as usize;
                if controller == CC_HIGH_RES_VELOCITY {
                    self.prefix_ports[ch] = event.port_id;
                } else if controller == 121 {
                    self.cc[ch][2..].fill(None);
                    self.bend[ch] = (PITCH_BEND_CENTER, 0);
                    self.pending.reset_channel(channel);
                } else if let Some(index) = CONTROLLERS.iter().position(|&cc| cc == controller) {
                    self.cc[ch][index] = if matches!(
                        controller,
                        CC_SUSTAIN | CC_SOFT | CC_SOSTENUTO
                    ) && value == 0
                    {
                        None
                    } else {
                        Some(setting(value))
                    };
                }
            }
            _ => {}
        }
    }

    pub(super) fn voices(&self) -> ActiveVoiceBitset {
        self.voices.clone()
    }

    pub(super) fn sustain(&self) -> [u8; 16] {
        let index = CONTROLLERS.iter().position(|&cc| cc == CC_SUSTAIN);
        self.cc
            .map(|row| index.and_then(|i| row[i]).map_or(0, |s| s.value))
    }

    pub(super) fn seed(
        &mut self,
        at: u64,
        out: &mut Vec<TimestampedMidiEvent>,
        include_pending: bool,
    ) {
        const FLAG: u16 = EVENT_FLAG_SYNTHETIC;
        for channel in 0..16_u8 {
            let ch = channel as usize;

            let cc = |id, (value, port)| {
                TimestampedMidiEvent::control_change(at, channel, id, value, port, FLAG)
            };
            for (id, value) in CONTROLLERS.into_iter().zip(self.cc[ch]) {
                if let Some(s) = value {
                    out.push(cc(id, (s.value, s.port)));
                }
            }
            if let Some(s) = self.program[ch] {
                out.push(TimestampedMidiEvent::program_change(
                    at, channel, s.value, s.port, FLAG,
                ));
            }
            let (bend, port) = self.bend[ch];
            if bend != PITCH_BEND_CENTER {
                out.push(TimestampedMidiEvent::pitch_bend(
                    at, channel, bend, port, FLAG,
                ));
            }
            while let Some(pitch) = self.voices.first_pitch(channel) {
                self.voices.note_off(channel, pitch);
                let strike = self.strikes[ch][pitch as usize];
                if let Some(prefix) = strike.prefix {
                    out.push(cc(CC_HIGH_RES_VELOCITY, prefix));
                }
                out.push(TimestampedMidiEvent::note_on(
                    at,
                    channel,
                    pitch,
                    strike.velocity,
                    strike.port,
                    FLAG,
                ));
            }
            // A prefix just before the cut belongs to the next real event.
            if include_pending && let Some(lsb) = self.pending.pending_lsb(channel) {
                out.push(cc(CC_HIGH_RES_VELOCITY, (lsb, self.prefix_ports[ch])));
            }
        }
    }
}

impl RetrospectiveMidiBuffer {
    /// Resolve assignment changes against the original write positions on
    /// the exporter thread. Synthetic notes and controllers inherit these tags.
    pub(crate) fn prepare_export(&mut self, tag: impl Fn(u64, u8) -> u16) {
        let start = self.total_pushed - self.storage.len() as u64;
        let first = self.oldest_physical_index();
        self.storage.rotate_left(first);
        self.write_pos = self.storage.len() & (RETROSPECTIVE_CAPACITY - 1);
        for (index, event) in self.storage.iter_mut().enumerate() {
            if event.port_id != 0 {
                event.port_id = tag(start + index as u64, event.channel().unwrap_or(0));
            }
        }
        if start != 0 {
            // Any key still held through ring overwrite belongs to the
            // assignment immediately preceding the first retained event.
            let hardware = &mut self.before_oldest[1];
            for ch in 0..16 {
                let part = tag(start - 1, ch as u8);
                hardware.prefix_ports[ch] = part;
                for strike in &mut hardware.strikes[ch] {
                    strike.port = part;
                    if let Some((_, port)) = &mut strike.prefix {
                        *port = part;
                    }
                }
                // Unlike held keys and pedals, expression and program changes
                // need not have a matching release when the owner changes.
                for (cc, setting) in CONTROLLERS.into_iter().zip(&mut hardware.cc[ch]) {
                    if let Some(s) = setting {
                        s.port = if matches!(cc, CC_SUSTAIN | CC_SOFT | CC_SOSTENUTO) {
                            part
                        } else {
                            tag(s.cursor, ch as u8)
                        };
                    }
                }
                if let Some(s) = &mut hardware.program[ch] {
                    s.port = tag(s.cursor, ch as u8);
                }
                hardware.bend[ch].1 = part;
            }
        }
        if !self.storage.is_sorted_by_key(|e| e.monotonic_us) {
            self.storage.sort_by_key(|e| e.monotonic_us);
        }
    }

    /// Consumes an export snapshot. The right edge is the time of the request,
    /// never the time of the last key press or the eventual disk write.
    pub(crate) fn recent(mut self, now: u64) -> (Option<Vec<TimestampedMidiEvent>>, bool) {
        let start = now.saturating_sub(RECENT_WINDOW_US);
        let first = self.oldest_physical_index();
        self.storage.rotate_left(first);
        // A PC event and a hardware event can arrive in reverse timestamp order.
        if !self.storage.is_sorted_by_key(|e| e.monotonic_us) {
            self.storage.sort_by_key(|e| e.monotonic_us);
        }
        let truncated = self
            .before_oldest
            .iter()
            .any(|state| state.last_us.is_some_and(|t| t >= start));
        let lo = self.storage.partition_point(|e| e.monotonic_us < start);
        let hi = self.storage.partition_point(|e| e.monotonic_us <= now);
        for &e in &self.storage[..lo] {
            self.before_oldest[source(e)].apply(e);
        }
        let held = self
            .before_oldest
            .iter()
            .any(|state| !state.voices.is_empty());
        let slice = &self.storage[lo..hi];
        if !held
            && !slice
                .iter()
                .any(|e| matches!(e.parse(), ParsedMidiMessage::NoteOn { velocity: 1.., .. }))
        {
            return (None, truncated);
        }
        // No leading padding when the player started less than two minutes ago.
        let at = if held && !truncated {
            start
        } else {
            slice.first().map_or(start, |e| e.monotonic_us)
        };
        let mut events = Vec::with_capacity(slice.len() + 32);
        for state in self.before_oldest.iter_mut() {
            state.seed(at, &mut events, true);
        }
        events.extend_from_slice(slice);
        super::complete_release(&mut events, now);
        (Some(events), truncated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load_smf_bytes;

    const START: u64 = 10_000_000;
    const NOW: u64 = START + RECENT_WINDOW_US;
    type Event = TimestampedMidiEvent;

    fn ring(events: &[Event]) -> RetrospectiveMidiBuffer {
        let mut ring = RetrospectiveMidiBuffer::new();
        for &event in events {
            ring.push(event);
        }
        ring
    }

    #[test]
    fn clock_cut_includes_both_edges_and_rests_but_no_future_input() {
        let input = [
            Event::note_on(0, 0, 44, 75, 0, 0),
            Event::note_off(START - 1, 0, 44, 0, 0, 0),
            Event::note_on(START, 0, 60, 75, 0, 0),
            Event::note_off(START + 500_000, 0, 60, 0, 0, 0),
            Event::note_off(NOW, 0, 63, 0, 0, 0),
            Event::note_on(NOW - 500_000, 0, 63, 45, 0, 0),
            Event::note_on(NOW + 1, 0, 65, 45, 0, 0),
        ];
        let expected = vec![input[2], input[3], input[5], input[4]];
        assert_eq!(ring(&input).recent(NOW), (Some(expected), false));
        assert_eq!(ring(&input[..2]).recent(NOW), (None, false));
        assert_eq!(ring(&[]).recent(0), (None, false));
        assert_eq!(
            ring(&input[..2]).recent(START),
            (Some(input[..2].to_vec()), false)
        );
        assert_eq!(
            ring(&[Event::control_change(NOW, 1, 64, 127, 0, 0)]).recent(NOW),
            (None, false)
        );
    }

    #[test]
    fn held_across_cut_preserves_channel_state_prefix_and_duration() -> Result<(), MidiError> {
        let buf = ring(&[
            Event::program_change(0, 3, 19, 0, 0),
            Event::control_change(1, 3, 11, 43, 0, 0),
            Event::control_change(2, 3, 64, 110, 0, 0),
            Event::control_change(3, 3, 88, 72, 0, 0),
            Event::note_on(4, 3, 60, 87, 0, 0),
            Event::control_change(START - 1, 5, 88, 8, 0, 0),
            Event::note_on(START + 500_000, 5, 66, 65, 0, 0),
            Event::note_off(START + 750_000, 5, 66, 0, 0, 0),
        ]);
        let (events, short) = buf.recent(NOW);
        assert!(!short);
        let events = events.unwrap_or_default();
        assert_eq!(events.first().map(|e| e.monotonic_us), Some(START));
        assert_eq!(events.last().map(|e| e.bytes), Some([0xb3, 64, 0]));
        assert!(events.iter().any(|e| e.bytes == [0xb3, 11, 43]));
        assert!(events.iter().any(|e| e.bytes == [0xc3, 19, 0]));
        assert!(
            events
                .iter()
                .any(|e| e.bytes == [0x83, 60, 0] && e.monotonic_us == NOW)
        );
        let bytes = write_smf_960_from_events(&events, DEFAULT_TEMPO_US_PER_QUARTER)?;
        let song = load_smf_bytes(&bytes)?;
        assert_eq!(song.notes.len(), 2);
        assert_eq!(song.notes[0].end_us, RECENT_WINDOW_US);
        assert_eq!(song.notes[1].start_us, 500_000);
        assert_eq!(
            (song.notes[0].velocity_norm * 16383.).round() as u16,
            (87 << 7) | 72
        );
        assert_eq!(
            (song.notes[1].velocity_norm * 16383.).round() as u16,
            (65 << 7) | 8
        );
        Ok(())
    }

    #[test]
    fn a_single_held_note_can_span_the_entire_window() {
        let buf = ring(&[
            Event::control_change(0, 2, 88, 0, 0, 0),
            Event::note_on(1, 2, 50, 91, 0, 0),
        ]);
        let (events, truncated) = buf.recent(NOW);
        assert!(!truncated);
        let events = events.unwrap_or_default();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].bytes, [0xb2, 88, 0]);
        assert_eq!(events[1].bytes, [0x92, 50, 91]);
        assert_eq!(events[1].monotonic_us, START);
        assert_eq!(events[2].bytes, [0x82, 50, 0]);
        assert_eq!(events[2].monotonic_us, NOW);
    }

    #[test]
    fn ring_wrap_carries_held_keys_and_reports_only_actual_loss_in_window() {
        let mut buf = ring(&[Event::note_on(0, 0, 48, 92, 0, 0)]);
        for i in 0..RETROSPECTIVE_CAPACITY {
            buf.push(Event::control_change(START + i as u64, 0, 11, 80, 0, 0));
        }
        let (events, truncated) = buf.clone().recent(NOW);
        assert!(!truncated);
        let events = events.unwrap_or_default();
        assert_eq!(events[0].bytes, [0x90, 48, 92]);
        assert_eq!(events.last().map(|e| e.bytes), Some([0x80, 48, 0]));
        buf.push(Event::note_off(NOW, 0, 48, 0, 0, 0));
        assert!(buf.clone().recent(NOW).1);
        buf.clear();
        assert_eq!(buf.recent(NOW), (None, false));
    }

    #[test]
    fn cut_separates_identical_keys_and_keeps_pedal_and_prefix_ports() {
        let off = Event::note_off(START + 1, 0, 60, 0, 0, 0);
        let input = [
            Event::control_change(1, 0, 64, 97, 0, 0),
            Event::control_change(2, 0, 64, 110, 8, 0),
            Event::control_change(3, 0, 88, 9, 7, 0),
            Event::note_on(4, 0, 60, 81, 0, 0),
            Event::note_on(5, 0, 60, 90, 7, 0),
            off,
        ];
        let (events, _) = ring(&input).recent(NOW);
        let events = events.unwrap_or_default();
        let f = EVENT_FLAG_SYNTHETIC;
        assert_eq!(
            events,
            [
                Event::control_change(START, 0, 64, 97, 0, f),
                Event::note_on(START, 0, 60, 81, 0, f),
                Event::control_change(START, 0, 64, 110, 8, f),
                Event::control_change(START, 0, 88, 9, 7, f),
                Event::note_on(START, 0, 60, 90, 7, f),
                off,
                Event::control_change(NOW, 0, 64, 0, 0, f),
                Event::note_off(NOW, 0, 60, 0, 7, f),
                Event::control_change(NOW, 0, 64, 0, 8, f),
            ]
        );
    }

    #[test]
    fn pc_release_does_not_split_held_hardware_take() -> Result<(), &'static str> {
        let input = [
            Event::program_change(1, 0, 11, 7, 0),
            Event::program_change(2, 0, 22, 0, 0),
            Event::control_change(3, 0, 88, 45, 7, 0),
            Event::note_on(4, 0, 60, 81, 0, 0),
            Event::note_on(5, 0, 60, 90, 7, 0),
            Event::note_off(6, 0, 60, 0, 0, 0),
            Event::control_change(START, 0, 64, 127, 8, 0),
        ];
        let take = ring(&input)
            .extract_latest_take(DEFAULT_TAKE_SILENCE_GAP_US)
            .ok_or("missing take")?;
        let f = EVENT_FLAG_SYNTHETIC;
        assert_eq!(
            take.events[..2],
            [
                Event::program_change(3, 0, 22, 0, f),
                Event::program_change(3, 0, 11, 7, f)
            ]
        );
        assert_eq!(take.events[2..7], input[2..]);
        assert_eq!(
            take.events[7..],
            [
                Event::note_off(START + 1000, 0, 60, 0, 7, f),
                Event::control_change(START + 1000, 0, 64, 0, 8, f)
            ]
        );
        Ok(())
    }
}
