//! Resolve routed channels in capture order before time sorting, cropping or
//! injecting synthetic events. Only an export copy uses port_id as a track tag.
use super::*;
use msk_core::routing::InputLayout;
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Assignment {
    pub(super) parts: Vec<(String, String)>,
}

impl From<&InputLayout> for Assignment {
    fn from(layout: &InputLayout) -> Self {
        Self {
            parts: layout
                .parts
                .iter()
                .enumerate()
                .map(|(i, part)| {
                    let name = if part.name.trim().is_empty() {
                        format!("Part {}", i + 1)
                    } else {
                        part.name.clone()
                    };
                    (part.id.0.clone(), name)
                })
                .collect(),
        }
    }
}

impl Assignment {
    fn owner(&self, channel: usize) -> Option<&str> {
        self.parts
            .get(if self.parts.len() == 1 { 0 } else { channel })
            .map(|(id, _)| id.as_str())
    }
}

#[derive(Clone, Default)]
pub(super) struct TrackHistory(VecDeque<(u64, Arc<Assignment>)>);

impl TrackHistory {
    pub(super) fn changed_channels(&self, next: &Assignment) -> u16 {
        let Some((_, prev)) = self.0.back() else {
            return 0;
        };
        (0..16)
            .filter(|&ch| prev.owner(ch) != next.owner(ch))
            .fold(0, |mask, ch| mask | (1 << ch))
    }

    pub(super) fn apply(&mut self, assignment: Assignment, ring: &RetrospectiveMidiBuffer) {
        if self.0.back().is_some_and(|(_, old)| **old == assignment) {
            return;
        }
        let cursor = ring.total_pushed();
        let first = cursor.saturating_sub(ring.len() as u64);
        // Keep the layout just before the oldest event for notes crossing the cut.
        while self.0.get(1).is_some_and(|(next, _)| *next < first) {
            self.0.pop_front();
        }
        if self.0.back().is_some_and(|(last, _)| *last == cursor) {
            self.0.pop_back();
        }
        self.0.push_back((cursor, Arc::new(assignment)));
    }

    pub(super) fn current(&self) -> Self {
        Self(
            self.0
                .back()
                .map(|(_, a)| (0, a.clone()))
                .into_iter()
                .collect(),
        )
    }

    pub(super) fn compile(&self) -> Result<TrackMap, MidiError> {
        TrackMap::new(
            self.0
                .iter()
                .map(|(cursor, a)| (*cursor, a.parts.as_slice())),
        )
    }
}

pub(super) struct TrackMap {
    names: Vec<String>,
    recording_keys: Vec<u128>,
    routes: Vec<(u64, [u16; 16])>,
    fallback: u16,
}

impl TrackMap {
    fn new<'a>(
        changes: impl DoubleEndedIterator<Item = (u64, &'a [(String, String)])>,
    ) -> Result<Self, MidiError> {
        // The newest name and order win, even when a retained part moved.
        let mut names = Vec::new();
        let mut recording_keys = Vec::new();
        let mut indices = HashMap::new();
        let mut routes = Vec::new();
        for (cursor, parts) in changes.rev() {
            let mut tags = [0; 16];
            for (i, (id, name)) in parts.iter().enumerate() {
                let tag = *indices.entry(id).or_insert_with(|| {
                    recording_keys.push(crate::playback_parts::recording_key(id));
                    names.push(name.clone());
                    names.len()
                });
                let tag = u16::try_from(tag)
                    .map_err(|_| MidiError::SmfWrite("Too many recorded Parts".into()))?;
                if parts.len() == 1 {
                    tags.fill(tag);
                } else {
                    tags[i] = tag;
                }
            }
            routes.push((cursor, tags));
        }
        routes.reverse();
        names.push("MIDI input".into());
        let fallback = u16::try_from(names.len())
            .map_err(|_| MidiError::SmfWrite("Too many recorded Parts".into()))?;
        names.push("Computer keyboard".into());
        Ok(Self {
            names,
            recording_keys,
            routes,
            fallback,
        })
    }

    fn tag(&self, cursor: u64, channel: u8) -> u16 {
        let count = self.routes.partition_point(|(start, _)| *start <= cursor);
        count
            .checked_sub(1)
            .map(|i| self.routes[i].1[usize::from(channel)])
            .filter(|&tag| tag != 0)
            .unwrap_or(self.fallback)
    }

    pub(super) fn prepare(&self, ring: &mut RetrospectiveMidiBuffer) {
        ring.prepare_export(|cursor, channel| self.tag(cursor, channel));
    }

    fn tagged(&self, cursor: u64, mut event: TimestampedMidiEvent) -> TimestampedMidiEvent {
        if event.port_id != 0 {
            event.port_id = self.tag(cursor, event.channel().unwrap_or(0));
        }
        event
    }

    pub(super) fn write_take(
        &self,
        events: impl Iterator<Item = TimestampedMidiEvent> + Clone,
        len: usize,
        origin: Option<u64>,
        stop: Option<u64>,
    ) -> Result<Vec<u8>, MidiError> {
        self.write(events.map(|event| self.tagged(0, event)), len, origin, stop)
    }

    pub(super) fn write_clip(&self, events: &[TimestampedMidiEvent]) -> Result<Vec<u8>, MidiError> {
        // A stale program or expression value before the cut must not create
        // a controller-only track for a keyboard removed before this clip.
        let mut included = vec![false; self.names.len() + 1];
        for &event in events {
            if event.flags != msk_core::EVENT_FLAG_SYNTHETIC
                || matches!(
                    event.parse(),
                    ParsedMidiMessage::NoteOn { velocity: 1.., .. }
                )
            {
                included[usize::from(event.port_id)] = true;
            }
        }
        let selected = events
            .iter()
            .copied()
            .filter(|e| included[usize::from(e.port_id)]);
        self.write(selected, events.len(), None, None)
    }

    fn write(
        &self,
        events: impl Iterator<Item = TimestampedMidiEvent> + Clone,
        len: usize,
        origin: Option<u64>,
        stop: Option<u64>,
    ) -> Result<Vec<u8>, MidiError> {
        if self.routes.is_empty() && origin.is_none() {
            return crate::smf::write_recorded_events(events, len, DEFAULT_TEMPO_US_PER_QUARTER);
        }
        let pc = self.names.len() - 1;
        let index = |e: TimestampedMidiEvent| usize::from(e.port_id).checked_sub(1).unwrap_or(pc);
        // When one channel has changed hands, keep the two Part tracks
        // independent on playback if a spare channel is available.
        let mut masks = vec![0u16; self.names.len()];
        for event in events.clone() {
            if let Some(ch) = event.channel() {
                masks[index(event)] |= 1 << ch;
            }
        }
        let mut reserved = masks.iter().fold(0u16, |all, mask| all | mask);
        let mut taken = 0u16;
        let mut changes = HashMap::new();
        for (track, mask) in masks.into_iter().enumerate() {
            let mut collisions = mask & taken;
            while collisions != 0 && reserved != u16::MAX {
                let channel = collisions.trailing_zeros() as u8;
                let free = reserved.trailing_ones() as u8;
                changes.insert((track, channel), free);
                reserved |= 1 << free;
                collisions &= collisions - 1;
            }
            taken |= mask;
        }
        let mapped = events.map(|mut event| {
            let track = index(event);
            if !changes.is_empty()
                && let Some(ch) = event.channel()
                && let Some(&next) = changes.get(&(track, ch))
            {
                event.bytes[0] = (event.bytes[0] & 0xf0) | next;
            }
            (track, event)
        });
        crate::smf::write_recorded_parts(mapped, &self.names, &self.recording_keys, origin, stop)
    }
}

pub(crate) fn recovered_smf(report: &WalRecoveryReport) -> Result<Vec<u8>, MidiError> {
    if report.assignments.is_empty() {
        return write_smf_960_from_events(&report.events, DEFAULT_TEMPO_US_PER_QUARTER);
    }
    // A torn frame may follow a complete assignment with no events yet.
    let tracks = TrackMap::new(
        report
            .assignments
            .iter()
            .filter(|a| a.event_index < report.events.len())
            .map(|a| (a.event_index as u64, a.parts.as_slice())),
    )?;
    let events = report
        .events
        .iter()
        .enumerate()
        .map(|(i, &e)| tracks.tagged(i as u64, e));
    let mut held = [HeldMidi::default(), HeldMidi::default()];
    let mut last = 0;
    let mut owners = [0u16; 16];
    for e in events.clone() {
        last = last.max(e.monotonic_us);
        held[usize::from(e.port_id != 0)].apply(e);
        if e.port_id != 0
            && let Some(ch) = e.channel()
        {
            owners[usize::from(ch)] = e.port_id;
        }
    }
    let mut tail = Vec::new();
    let end = last.saturating_add(1_000);
    held[0].release(end, 0, |e| tail.push(e));
    for (ch, &owner) in owners.iter().enumerate() {
        if owner != 0 {
            held[1].release_channels(1 << ch, end, owner, |e| tail.push(e));
        }
    }
    tracks.write(
        events.chain(tail.iter().copied()),
        report.events.len() + tail.len(),
        None,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SmfFormat, load_smf_file};
    use msk_core::part::ensure_keyboard;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn stop_completes_only_the_copy_and_keeps_computer_keys_separate() -> TestResult {
        let root = tempfile::tempdir()?;
        let (mut recorder, updates) =
            RecordingWorker::start(Some(root.path().join("wal")), root.path().join("mid"))?;
        let mut layout = InputLayout::default();
        ensure_keyboard(&mut layout.parts, "a", "Piano");
        recorder.set_input_layout(&layout, 0)?;
        let mut a = recorder.connect(1, 0)?;
        recorder.set_recording_at(true, 100_000)?;
        a.push(TimestampedMidiEvent::note_on(200_000, 0, 60, 80, 1, 1));
        a.push(TimestampedMidiEvent::control_change(
            250_000, 0, 64, 103, 1, 1,
        ));
        recorder.push_pc(TimestampedMidiEvent::note_on(300_000, 0, 60, 90, 0, 1))?;
        recorder.set_recording_at(false, 600_000)?;
        // A later save sees the real releases, never the earlier Stop.
        recorder.push_pc(TimestampedMidiEvent::note_off(700_000, 0, 60, 0, 0, 1))?;
        a.push(TimestampedMidiEvent::note_off(800_000, 0, 60, 0, 1, 1));
        a.push(TimestampedMidiEvent::control_change(
            900_000, 0, 64, 0, 1, 1,
        ));
        recorder.save_recent(1_000_000)?;
        recorder.shutdown(1_100_000)?;
        recorder.completion().recv_blocking()?;
        let mut saved = Vec::new();
        while let Ok(update) = updates.try_recv() {
            match update {
                RecordingUpdate::Saved(path) => saved.push(load_smf_file(path)?),
                RecordingUpdate::Status(message) => return Err(message.into()),
                RecordingUpdate::Recovery(_) => {}
            }
        }
        assert_eq!(saved.len(), 2);
        for song in &saved {
            assert_eq!(
                song.track_names,
                [None, Some("Piano".into()), Some("Computer keyboard".into())]
            );
            assert_eq!(song.notes.len(), 2);
            assert_eq!((song.notes[0].channel, song.notes[1].channel), (0, 1));
            assert_eq!(song.events.iter().filter(|e| e.track_index == 2).count(), 2);
            assert!(
                song.events
                    .iter()
                    .any(|e| e.event.bytes == [0xb0, 64, 0] && e.track_index == 1)
            );
        }
        assert!(saved[0].notes.iter().all(|n| n.end_us == 500_000));
        assert_eq!(saved[1].notes[0].end_us, 600_000);
        assert_eq!(saved[1].notes[1].end_us, 500_000);
        assert_eq!(saved[1].duration_us, 700_000);
        Ok(())
    }

    #[test]
    fn cut_at_the_exact_reassignment_keeps_the_old_prefix_pedal_and_key() -> TestResult {
        use TimestampedMidiEvent as Event;
        const CUT: u64 = 10_000_000;
        let mut tracks = TrackHistory::default();
        let mut ring = RetrospectiveMidiBuffer::new();
        let mut first = InputLayout::default();
        ensure_keyboard(&mut first.parts, "a", "Old");
        tracks.apply((&first).into(), &ring);
        for event in [
            Event::control_change(1, 0, 64, 85, 7, 1),
            Event::control_change(2, 0, 88, 29, 4, 1),
            Event::note_on(2, 0, 60, 95, 4, 1),
            Event::control_change(CUT, 0, 64, 0, 7, 1),
            Event::note_off(CUT, 0, 60, 0, 4, 1),
        ] {
            ring.push(event);
        }
        let mut second = InputLayout::default();
        ensure_keyboard(&mut second.parts, "b", "New");
        tracks.apply((&second).into(), &ring);
        ring.push(Event::note_on(CUT, 0, 60, 90, 4, 1));
        ring.push(Event::note_off(CUT + 500_000, 0, 60, 0, 4, 1));
        let map = tracks.compile()?;
        map.prepare(&mut ring);
        let (events, truncated) = ring.recent(CUT + crate::retrospective::RECENT_WINDOW_US);
        assert!(!truncated);
        let song = crate::load_smf_bytes(&map.write_clip(&events.ok_or("no clip")?)?)?;
        assert_eq!(
            song.track_names,
            [None, Some("New".into()), Some("Old".into())]
        );
        assert_eq!(song.notes.len(), 2);
        let new = song
            .notes
            .iter()
            .find(|n| n.track_index == 1)
            .ok_or("new")?;
        let old = song
            .notes
            .iter()
            .find(|n| n.track_index == 2)
            .ok_or("old")?;
        assert_ne!(new.channel, old.channel);
        assert_eq!(new.end_us, 500_000);
        assert_eq!(old.end_us, 0);
        assert_eq!((old.velocity_norm * 16_383.).round() as u16, 95 * 128 + 29);
        let pedals: Vec<_> = song
            .events
            .iter()
            .filter(|e| e.event.bytes[1] == 64)
            .map(|e| (e.track_index, e.event.bytes[2]))
            .collect();
        assert_eq!(pedals, [(2, 85), (2, 0)]);
        Ok(())
    }

    #[test]
    fn wrapped_take_recovers_the_owner_of_a_held_key_before_the_first_retained_release()
    -> TestResult {
        use TimestampedMidiEvent as Event;
        let mut tracks = TrackHistory::default();
        let mut ring = RetrospectiveMidiBuffer::new();
        let mut layout = InputLayout::default();
        ensure_keyboard(&mut layout.parts, "a", "Old");
        tracks.apply((&layout).into(), &ring);
        ring.push(Event::control_change(10, 0, 88, 45, 7, 1));
        ring.push(Event::note_on(10, 0, 61, 87, 7, 1));
        ring.push(Event::control_change(20, 0, 64, 120, 8, 1));
        // These are the first events left after the ring wraps.
        ring.push(Event::note_off(100_000, 0, 61, 0, 7, 1));
        ring.push(Event::control_change(100_000, 0, 64, 0, 8, 1));
        layout.parts.clear();
        ensure_keyboard(&mut layout.parts, "b", "New");
        tracks.apply((&layout).into(), &ring);
        ring.push(Event::note_on(100_000, 0, 61, 105, 7, 1));
        for i in 3..ring.capacity() {
            ring.push(Event::control_change(100_000 + i as u64, 0, 11, 48, 7, 1));
        }
        tracks.compile()?.prepare(&mut ring);
        let take = ring
            .extract_latest_take(DEFAULT_TAKE_SILENCE_GAP_US)
            .ok_or("missing take")?;
        let opening: Vec<_> = take
            .events
            .iter()
            .take(6)
            .map(|e| (e.port_id, e.bytes))
            .collect();
        assert_eq!(
            opening,
            [
                (2, [0xb0, 64, 120]),
                (2, [0xb0, 88, 45]),
                (2, [0x90, 61, 87]),
                (2, [0x80, 61, 0]),
                (2, [0xb0, 64, 0]),
                (1, [0x90, 61, 105])
            ]
        );
        assert_eq!(
            take.events.last().map(|e| (e.port_id, e.bytes)),
            Some((1, [0x80, 61, 0]))
        );
        Ok(())
    }

    #[test]
    fn wrapped_settings_do_not_follow_a_reassigned_channel() -> TestResult {
        use TimestampedMidiEvent as Event;
        let mut history = TrackHistory::default();
        let mut ring = RetrospectiveMidiBuffer::new();
        let mut layout = InputLayout::default();
        ensure_keyboard(&mut layout.parts, "a", "Earlier");
        history.apply((&layout).into(), &ring);
        ring.push(Event::control_change(1, 0, 11, 30, 2, 1));
        ring.push(Event::program_change(2, 0, 12, 2, 1));
        layout.parts.clear();
        ensure_keyboard(&mut layout.parts, "b", "Current");
        history.apply((&layout).into(), &ring);
        ring.push(Event::control_change(3, 0, 7, 100, 3, 1));
        ring.push(Event::note_on(4, 0, 64, 100, 3, 1));
        for i in 0..ring.capacity() {
            ring.push(Event::control_change(5 + i as u64, 0, 1, 42, 3, 1));
        }
        let map = history.compile()?;
        map.prepare(&mut ring);
        let take = ring
            .extract_latest_take(DEFAULT_TAKE_SILENCE_GAP_US)
            .ok_or("no take")?;
        let song = crate::load_smf_bytes(&map.write_clip(&take.events)?)?;
        assert_eq!(song.track_names, [Some("Current".into())]);
        assert_eq!(song.events[0].event.bytes, [0xb0, 7, 100]);
        assert_eq!(song.events[1].event.bytes, [0x90, 64, 100]);
        Ok(())
    }

    #[test]
    fn old_expression_does_not_create_a_track_beyond_the_silence_gap() -> TestResult {
        use TimestampedMidiEvent as Event;
        let mut history = TrackHistory::default();
        let mut ring = RetrospectiveMidiBuffer::new();
        let mut layout = InputLayout::default();
        ensure_keyboard(&mut layout.parts, "a", "Earlier");
        history.apply((&layout).into(), &ring);
        ring.push(Event::control_change(1, 0, 11, 30, 2, 1));
        ring.push(Event::note_on(2, 0, 64, 90, 2, 1));
        ring.push(Event::note_off(10, 0, 64, 0, 2, 1));
        layout.parts.clear();
        ensure_keyboard(&mut layout.parts, "b", "Current");
        history.apply((&layout).into(), &ring);
        ring.push(Event::note_on(8_000_000, 0, 64, 100, 3, 1));
        let map = history.compile()?;
        map.prepare(&mut ring);
        let take = ring
            .extract_latest_take(DEFAULT_TAKE_SILENCE_GAP_US)
            .ok_or("no take")?;
        let song = crate::load_smf_bytes(&map.write_clip(&take.events)?)?;
        assert_eq!(song.track_names, [Some("Current".into())]);
        assert_eq!(song.events.len(), 2);
        Ok(())
    }

    #[test]
    fn reused_channel_keeps_old_take_separate_from_the_new_assignment() -> TestResult {
        let mut ring = RetrospectiveMidiBuffer::new();
        let mut tracks = TrackHistory::default();
        for (id, name, start) in [("a", "First", 0), ("b", "Second", 1_000_000)] {
            let mut layout = InputLayout::default();
            ensure_keyboard(&mut layout.parts, id, name);
            tracks.apply((&layout).into(), &ring);
            ring.push(TimestampedMidiEvent::note_on(start, 0, 60, 90, 1, 1));
            ring.push(TimestampedMidiEvent::note_off(
                start + 500_000,
                0,
                60,
                0,
                1,
                1,
            ));
        }
        let map = tracks.compile()?;
        map.prepare(&mut ring);
        let take = ring
            .extract_latest_take(DEFAULT_TAKE_SILENCE_GAP_US)
            .ok_or("no take")?;
        let song = crate::load_smf_bytes(&map.write_clip(&take.events)?)?;
        assert_eq!(song.format, SmfFormat::Format1);
        assert_eq!(
            song.track_names,
            [None, Some("Second".into()), Some("First".into())]
        );
        assert_eq!(song.notes.len(), 2);
        assert_eq!(
            (song.notes[0].track_index, song.notes[1].track_index),
            (2, 1)
        );
        assert_eq!(song.notes[1].start_us, 1_000_000);
        Ok(())
    }
}
