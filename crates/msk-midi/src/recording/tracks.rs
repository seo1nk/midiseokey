//! Track labels are resolved off the MIDI and audio callbacks. The router has
//! already copied notes, pedals and other controls to their destination channels.
use super::*;
use msk_core::{part::PartId, routing::InputLayout};
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Assignment {
    parts: Vec<(PartId, String)>,
}

impl From<&InputLayout> for Assignment {
    fn from(layout: &InputLayout) -> Self {
        Self {
            parts: layout
                .parts
                .iter()
                .enumerate()
                .map(|(index, p)| {
                    let name = if p.name.trim().is_empty() {
                        format!("Part {}", index + 1)
                    } else {
                        p.name.clone()
                    };
                    (p.id.clone(), name)
                })
                .collect(),
        }
    }
}

#[derive(Clone)]
struct Change {
    at_us: u64,
    cursor: u64,
    assignment: Arc<Assignment>,
}

/// Only assignment edits add history. Each retained change except the last
/// covers at least one recorded event. Reconnects and mix edits cost nothing.
#[derive(Clone, Default)]
pub(super) struct TrackHistory(VecDeque<Change>);

impl TrackHistory {
    pub(super) fn apply(
        &mut self,
        assignment: Assignment,
        now: u64,
        ring: &RetrospectiveMidiBuffer,
    ) {
        if self
            .0
            .back()
            .is_some_and(|old| *old.assignment == assignment)
        {
            return;
        }
        let cursor = ring.total_pushed();
        let first = cursor.saturating_sub(ring.len() as u64);
        while self.0.get(1).is_some_and(|next| next.cursor <= first) {
            self.0.pop_front();
        }
        if self.0.back().is_some_and(|last| last.cursor == cursor) {
            self.0.pop_back();
        }
        self.0.push_back(Change {
            at_us: now,
            cursor,
            assignment: Arc::new(assignment),
        });
    }

    // Wiring edits are disabled during explicit recording. Freeze labels at Record.
    pub(super) fn current(&self) -> Self {
        Self(self.0.back().cloned().into_iter().collect())
    }

    pub(super) fn write(
        &self,
        events: impl Iterator<Item = TimestampedMidiEvent> + Clone,
        len: usize,
        origin: Option<u64>,
        stop: Option<u64>,
    ) -> Result<Vec<u8>, MidiError> {
        if self.0.is_empty() && origin.is_none() {
            // Clients without an input layout keep their original merged track.
            return crate::smf::write_recorded_events(events, len, DEFAULT_TEMPO_US_PER_QUARTER);
        }
        // Order tracks by the current layout, then append any retired Parts
        // still in the retrospective window. Names alone are not identities.
        let mut names = Vec::new();
        let mut indices = HashMap::new();
        let mut routes = Vec::new();
        for change in self.0.iter().rev() {
            let mut channels = [0; 16];
            for (i, (id, name)) in change.assignment.parts.iter().enumerate() {
                let index = *indices.entry(id).or_insert_with(|| {
                    names.push(name.clone());
                    names.len() - 1
                });
                if change.assignment.parts.len() == 1 {
                    channels.fill(index);
                } else {
                    channels[i] = index;
                }
            }
            routes.push((change.at_us, channels));
        }
        routes.reverse();
        if names.is_empty() {
            names.push("MIDI input".into());
        }
        let pc = names.len();
        names.push("Computer keyboard".into());

        // SMF players often merge channels across tracks. Put the computer
        // keyboard on a free channel when its usual channel 1 is occupied.
        let mut used = 0u16;
        for event in events.clone() {
            if event.port_id != 0
                && let Some(ch) = event.channel()
            {
                used |= 1 << ch;
            }
        }
        let free = (0..16).find(|ch| used & (1 << ch) == 0);
        let mapped = events.map(|mut event| {
            if event.port_id == 0 {
                if let Some(ch) = free
                    && event.channel() == Some(0)
                {
                    event.bytes[0] = (event.bytes[0] & 0xf0) | ch;
                }
                return (pc, event);
            }
            let change = routes.partition_point(|(time, _)| *time <= event.monotonic_us);
            let track = routes
                .get(change.saturating_sub(1))
                .map_or(0, |(_, channels)| {
                    channels[usize::from(event.channel().unwrap_or(0))]
                });
            (track, event)
        });
        crate::smf::write_recorded_parts(mapped, &names, origin, stop)
    }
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
    fn reused_channel_keeps_old_take_separate_from_the_new_assignment() -> TestResult {
        let mut ring = RetrospectiveMidiBuffer::new();
        let mut tracks = TrackHistory::default();
        for (id, name, start) in [("a", "First", 0), ("b", "Second", 1_000_000)] {
            let mut layout = InputLayout::default();
            ensure_keyboard(&mut layout.parts, id, name);
            tracks.apply((&layout).into(), start, &ring);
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
        let take = ring
            .extract_latest_take(DEFAULT_TAKE_SILENCE_GAP_US)
            .ok_or("no take")?;
        let song = crate::load_smf_bytes(&tracks.write(
            take.events.iter().copied(),
            take.events.len(),
            None,
            None,
        )?)?;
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
