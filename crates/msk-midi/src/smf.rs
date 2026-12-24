//! Standard MIDI File (Format 0 / 1) reader and 960 PPQN writer powered by `midly`.

use crate::PlaybackParts;
use crate::error::MidiError;
use midly::num::{u4, u7, u14, u15, u24, u28};
use midly::{
    Format, Header, MetaMessage, MidiMessage, Smf, Timing, Track, TrackEvent, TrackEventKind,
};
use msk_core::{
    Cc88StateMachine, DEFAULT_TEMPO_US_PER_QUARTER, EVENT_FLAG_SMF_PLAYBACK, ParsedMidiMessage,
    ResolvedMidiEvent, SmfNoteSpan, TempoChange, TempoMap, TimestampedMidiEvent,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::Path;

/// Standard high-resolution export PPQN (`960` ticks per quarter note).
pub const EXPORT_PPQN: u16 = 960;

/// Supported Standard MIDI File formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SmfFormat {
    /// Format 0: single merged track.
    Format0,
    /// Format 1: multiple parallel synchronous tracks.
    Format1,
}

/// A single channel-voice MIDI event on an SMF timeline with both tick and microsecond coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmfTimelineEvent {
    /// Musical tick position from start of file.
    pub tick: u64,
    /// Absolute song time in microseconds (at `1.0x` playback speed).
    pub time_us: u64,
    /// Source SMF track index (`0..track_count`).
    pub track_index: u16,
    /// CC88 prefix belonging to this note on its own track and channel.
    pub velocity_lsb: Option<u8>,
    /// Encoded 16-byte MIDI event (its `monotonic_us` is set to `time_us`).
    pub event: TimestampedMidiEvent,
}

/// Fully parsed Standard MIDI File ready for playback, State Chase, minimap, and visualization.
#[derive(Debug, Clone)]
pub struct LoadedSmf {
    /// SMF container format (`Format0` or `Format1`).
    pub format: SmfFormat,
    /// Original PPQN timing resolution.
    pub ppqn: u16,
    /// Number of tracks present in the file.
    pub track_count: u16,
    /// Optional track names extracted from `MetaMessage::TrackName`.
    pub track_names: Vec<Option<String>>,
    /// Song-local performance parts. Original track and channel data remain intact.
    pub parts: PlaybackParts,
    /// Variable-tempo map constructed from all `MetaMessage::Tempo` events.
    pub tempo_map: TempoMap,
    /// All channel MIDI events sorted chronologically by `(tick, track_index, source_order)`.
    pub events: Vec<SmfTimelineEvent>,
    /// Physical key-press note spans (`start_us..end_us`) preserving `track_index` and `CC88` velocity.
    pub notes: Vec<SmfNoteSpan>,
    /// Total file length in ticks.
    pub total_ticks: u64,
    /// Total file length in song microseconds (`1.0x` nominal speed).
    pub duration_us: u64,
    /// Strikes that the file gives almost no strength in the middle of normal
    /// music. They were raised to the level around them.
    pub raised_strikes: usize,
}

impl LoadedSmf {
    /// Builds an interval index over [`Self::notes`] for repeated visible-window queries.
    #[must_use]
    pub fn build_note_index(&self) -> SmfNoteIndex {
        SmfNoteIndex::from_notes(&self.notes)
    }
}

/// Time-interval index over SMF notes with `O(log N + K)` overlap queries for `K` matches.
#[derive(Debug, Clone, Default)]
pub struct SmfNoteIndex {
    nodes: Vec<SmfNoteNode>,
}

// A flat priority search tree. Each subtree stores its longest-reaching note last,
// and its two children divide the remaining notes at the median start time.
#[derive(Debug, Clone)]
struct SmfNoteNode {
    note: SmfNoteSpan,
    right_min_start_us: u64,
}

impl SmfNoteIndex {
    /// Builds an index from an arbitrary slice of [`SmfNoteSpan`].
    #[must_use]
    pub fn from_notes(input: &[SmfNoteSpan]) -> Self {
        let mut nodes: Vec<_> = input
            .iter()
            .map(|&note| SmfNoteNode {
                note,
                right_min_start_us: 0,
            })
            .collect();
        Self::build_tree(&mut nodes);
        Self { nodes }
    }

    /// Returns the total number of indexed notes.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Returns `true` if no notes are indexed.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Appends all notes overlapping `[win_lo, win_hi]` (`end_us >= win_lo && start_us <= win_hi`)
    /// into `out` in `O(log N + K)` time for `K` matches. Results have no specified order.
    /// An inverted window leaves `out` unchanged.
    pub fn query_overlapping_into(&self, win_lo: u64, win_hi: u64, out: &mut Vec<SmfNoteSpan>) {
        self.for_each_overlapping(win_lo, win_hi, |note| out.push(note));
    }

    /// Visits matching spans directly so a display can filter and project them
    /// into a reusable buffer without copying hidden notes.
    pub fn for_each_overlapping(
        &self,
        win_lo: u64,
        win_hi: u64,
        mut visit: impl FnMut(SmfNoteSpan),
    ) {
        if win_lo > win_hi {
            return;
        }
        Self::visit_tree(&self.nodes, win_hi, &mut |note| {
            if note.end_us < win_lo {
                return false;
            }
            if note.start_us <= win_hi {
                visit(note);
            }
            true
        });
    }

    fn build_tree(nodes: &mut [SmfNoteNode]) {
        let Some((root, children)) = nodes.split_last_mut() else {
            return;
        };
        for child in children.iter_mut() {
            if child.note.end_us > root.note.end_us {
                std::mem::swap(child, root);
            }
        }
        if children.is_empty() {
            return;
        }

        let mid = children.len() / 2;
        let (left, split, _) = children.select_nth_unstable_by_key(mid, |node| node.note.start_us);
        root.right_min_start_us = split.note.start_us;
        Self::build_tree(left);
        Self::build_tree(&mut children[mid..]);
    }

    fn visit_tree(nodes: &[SmfNoteNode], win_hi: u64, visit: &mut impl FnMut(SmfNoteSpan) -> bool) {
        let Some((root, children)) = nodes.split_last() else {
            return;
        };
        if !visit(root.note) || children.is_empty() {
            return;
        }

        // At most one child straddles win_hi. In subtrees entirely before it, each
        // visited node either reports a match or prunes its subtree by end time.
        let (left, right) = children.split_at(children.len() / 2);
        Self::visit_tree(left, win_hi, visit);
        if root.right_min_start_us <= win_hi {
            Self::visit_tree(right, win_hi, visit);
        }
    }
}

/// Event input used for multi-track 960 PPQN SMF writing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmfWriteEvent {
    /// Absolute tick position (at `EXPORT_PPQN` = 960 ticks/quarter).
    pub tick: u64,
    /// Raw MIDI event bytes and length (`1..=3`).
    pub event: TimestampedMidiEvent,
}

/// Loads and parses a Standard MIDI File (Format 0 or Format 1) from disk.
pub fn load_smf_file(path: impl AsRef<Path>) -> Result<LoadedSmf, MidiError> {
    let bytes = fs::read(path)?;
    load_smf_bytes(&bytes)
}

/// Loads and parses a Standard MIDI File (Format 0 or Format 1) from raw bytes.
pub fn load_smf_bytes(data: &[u8]) -> Result<LoadedSmf, MidiError> {
    let smf = Smf::parse(data).map_err(|e| MidiError::SmfParse(e.to_string()))?;

    let format = match smf.header.format {
        Format::SingleTrack => SmfFormat::Format0,
        Format::Parallel => SmfFormat::Format1,
        Format::Sequential => return Err(MidiError::UnsupportedSmfFormat),
    };

    let ppqn = match smf.header.timing {
        Timing::Metrical(ticks) => ticks.as_int(),
        Timing::Timecode(_, _) => return Err(MidiError::UnsupportedTimecodeTiming),
    };

    let track_count = u16::try_from(smf.tracks.len()).unwrap_or(u16::MAX);
    let mut track_names: Vec<Option<String>> = vec![None; smf.tracks.len()];
    let mut recording_keys = vec![None; smf.tracks.len()];
    let mut tempo_changes: Vec<TempoChange> = Vec::new();
    let mut raw_events: Vec<(u64, u16, usize, [u8; 3], u8)> = Vec::new();
    let mut max_tick = 0_u64;
    let mut seq = 0_usize;

    for (track_idx_usize, track) in smf.tracks.iter().enumerate() {
        let track_index = u16::try_from(track_idx_usize).unwrap_or(u16::MAX);
        let mut abs_tick = 0_u64;

        for trk_ev in track {
            abs_tick = abs_tick.saturating_add(u64::from(trk_ev.delta.as_int()));
            if abs_tick > max_tick {
                max_tick = abs_tick;
            }

            match trk_ev.kind {
                TrackEventKind::Meta(MetaMessage::Tempo(us_per_q)) => {
                    let val = us_per_q.as_int();
                    if val > 0 {
                        tempo_changes.push(TempoChange {
                            tick: abs_tick,
                            us_per_quarter: val,
                        });
                    }
                }
                TrackEventKind::Meta(MetaMessage::TrackName(name_bytes)) => {
                    if track_names[track_idx_usize].is_none() {
                        let name = String::from_utf8_lossy(name_bytes).trim().to_owned();
                        if !name.is_empty() {
                            track_names[track_idx_usize] = Some(name);
                        }
                    }
                }
                TrackEventKind::Meta(MetaMessage::SequencerSpecific(data)) if abs_tick == 0 => {
                    if let Some(key) = crate::playback_parts::decode_key(data) {
                        recording_keys[track_idx_usize] = Some(key);
                    }
                }
                TrackEventKind::Midi { channel, message } => {
                    let ch = channel.as_int();
                    if let Some((bytes, len)) = encode_midly_message(ch, message) {
                        raw_events.push((abs_tick, track_index, seq, bytes, len));
                        seq = seq.saturating_add(1);
                    }
                }
                TrackEventKind::Meta(_) | TrackEventKind::SysEx(_) | TrackEventKind::Escape(_) => {}
            }
        }
    }

    let tempo_map = TempoMap::new(ppqn, tempo_changes)?;
    raw_events.sort_by_key(|&(tick, track_index, order, _, _)| (tick, track_index, order));

    let mut events = Vec::with_capacity(raw_events.len());
    for (tick, track_index, _, bytes, len) in raw_events {
        let time_us = tempo_map.tick_to_us(tick);
        let event = TimestampedMidiEvent::new(time_us, bytes, len, 0, EVENT_FLAG_SMF_PLAYBACK);
        events.push(SmfTimelineEvent {
            tick,
            time_us,
            track_index,
            velocity_lsb: None,
            event,
        });
    }

    // The player's own touch in a recording stays as it is.
    let raised_strikes = if recording_keys.iter().all(Option::is_none) {
        raise_lost_strikes(&mut events)
    } else {
        0
    };
    let mut notes = build_note_spans(&mut events, tempo_map.tick_to_us(max_tick));
    release_before_strike(&mut events);
    notes.sort_by_key(|n| (n.start_us, n.pitch, n.track_index));

    let last_note_end = notes.iter().map(|n| n.end_us).max().unwrap_or(0);
    let last_event_us = events.last().map_or(0, |e| e.time_us);
    let duration_us = tempo_map
        .tick_to_us(max_tick)
        .max(last_note_end)
        .max(last_event_us);

    Ok(LoadedSmf {
        format,
        ppqn,
        track_count,
        parts: PlaybackParts::build(format, &track_names, &events, &recording_keys),
        track_names,
        tempo_map,
        events,
        notes,
        total_ticks: max_tick,
        duration_us,
        raised_strikes,
    })
}

/// Raises strikes that a score program exported with next to no strength.
///
/// Some programs write accented notes with velocity 1. The strongest beats of
/// the song are then missing. Such files use a few fixed strengths, unlike a
/// performance, whose faint touches are real. Therefore a faint strike counts
/// as lost only between normal strikes of few different strengths.
fn raise_lost_strikes(events: &mut [SmfTimelineEvent]) -> usize {
    const FAINT: u8 = 10;
    const NORMAL: u8 = 40;
    const NEAR: usize = 8;
    const STRENGTHS: usize = 6;

    let mut tracks: HashMap<u16, Vec<(usize, u8)>> = HashMap::new();
    for (index, ev) in events.iter().enumerate() {
        // Channel 10 holds drums, where ghost notes are common.
        if let ParsedMidiMessage::NoteOn {
            channel, velocity, ..
        } = ev.event.parse()
            && velocity > 0
            && channel != 9
        {
            tracks
                .entry(ev.track_index)
                .or_default()
                .push((index, velocity));
        }
    }
    let mut raised = 0;
    for strikes in tracks.values() {
        for (n, _) in strikes.iter().enumerate().filter(|(_, s)| s.1 <= FAINT) {
            let normal = |s: &&(usize, u8)| s.1 > FAINT;
            let before = strikes[..n].iter().rev().filter(normal).take(NEAR);
            let after = strikes[n..].iter().filter(normal).take(NEAR);
            let mut near: Vec<u8> = before.chain(after).map(|s| s.1).collect();
            near.sort_unstable();
            let level = near.get(near.len() / 2).copied().unwrap_or(0);
            let count = near.len();
            near.dedup();
            if count >= NEAR && near.len() <= STRENGTHS && level >= NORMAL {
                events[strikes[n].0].event.bytes[2] = level;
                raised += 1;
            }
        }
    }
    raised
}

/// Two hands can hand over a key at the same instant on one channel. The hand
/// that lets go must come first, or its release would end the other's new note.
fn release_before_strike(events: &mut [SmfTimelineEvent]) {
    for group in events.chunk_by_mut(|a, b| a.tick == b.tick) {
        for n in 1..group.len() {
            let (ParsedMidiMessage::NoteOff { channel, pitch, .. }
            | ParsedMidiMessage::NoteOn {
                channel,
                pitch,
                velocity: 0,
            }) = group[n].event.parse()
            else {
                continue;
            };
            let track = group[n].track_index;
            let strike = |ev: &SmfTimelineEvent| {
                matches!(ev.event.parse(), ParsedMidiMessage::NoteOn { channel: c, pitch: p, velocity }
                    if (c, p, velocity > 0) == (channel, pitch, true))
            };
            let Some(first) = group[..n].iter().position(strike) else {
                continue;
            };
            // A note without length belongs to one hand and keeps its order.
            let own = |ev: &SmfTimelineEvent| ev.track_index == track && strike(ev);
            if !group[..n].iter().any(own) {
                group[first..=n].rotate_right(1);
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PendingNote {
    start_us: u64,
    velocity_norm: f32,
}

/// Builds physical [`SmfNoteSpan`] instances per `(track_index, channel, pitch)` using a
/// per-track CA-031 `CC88` state machine. Never elongates spans by `CC64`.
fn build_note_spans(events: &mut [SmfTimelineEvent], file_end_us: u64) -> Vec<SmfNoteSpan> {
    let mut track_cc88: HashMap<u16, Cc88StateMachine> = HashMap::new();
    let mut active: HashMap<(u16, u8, u8), VecDeque<PendingNote>> = HashMap::new();
    let mut notes = Vec::new();

    for ev in events {
        let sm = track_cc88.entry(ev.track_index).or_default();
        if let ParsedMidiMessage::NoteOn { channel, .. }
        | ParsedMidiMessage::NoteOff { channel, .. } = ev.event.parse()
        {
            ev.velocity_lsb = sm.pending_lsb(channel);
        }
        match sm.process_event(ev.event) {
            ResolvedMidiEvent::NoteOn {
                monotonic_us,
                channel,
                pitch,
                velocity_norm,
                ..
            } => {
                active
                    .entry((ev.track_index, channel, pitch))
                    .or_default()
                    .push_back(PendingNote {
                        start_us: monotonic_us,
                        velocity_norm,
                    });
            }
            ResolvedMidiEvent::NoteOff {
                monotonic_us,
                channel,
                pitch,
                ..
            } => {
                if let Some(queue) = active.get_mut(&(ev.track_index, channel, pitch))
                    && let Some(start) = queue.pop_front()
                {
                    notes.push(SmfNoteSpan {
                        start_us: start.start_us,
                        end_us: monotonic_us.max(start.start_us),
                        track_index: ev.track_index,
                        channel,
                        pitch,
                        velocity_norm: start.velocity_norm,
                    });
                }
            }
            ResolvedMidiEvent::Cc88PrefixLatched { .. } | ResolvedMidiEvent::PassThrough { .. } => {
            }
        }
    }

    // Close any unclosed notes at file_end_us so visualization spans remain finite.
    for ((track_index, channel, pitch), mut queue) in active {
        while let Some(start) = queue.pop_front() {
            notes.push(SmfNoteSpan {
                start_us: start.start_us,
                end_us: file_end_us.max(start.start_us),
                track_index,
                channel,
                pitch,
                velocity_norm: start.velocity_norm,
            });
        }
    }

    notes
}

fn encode_midly_message(channel: u8, message: MidiMessage) -> Option<([u8; 3], u8)> {
    let ch = channel & 0x0F;
    match message {
        MidiMessage::NoteOff { key, vel } => Some(([0x80 | ch, key.as_int(), vel.as_int()], 3)),
        MidiMessage::NoteOn { key, vel } => Some(([0x90 | ch, key.as_int(), vel.as_int()], 3)),
        MidiMessage::Aftertouch { key, vel } => Some(([0xA0 | ch, key.as_int(), vel.as_int()], 3)),
        MidiMessage::Controller { controller, value } => {
            Some(([0xB0 | ch, controller.as_int(), value.as_int()], 3))
        }
        MidiMessage::ProgramChange { program } => Some(([0xC0 | ch, program.as_int(), 0], 2)),
        MidiMessage::ChannelAftertouch { vel } => Some(([0xD0 | ch, vel.as_int(), 0], 2)),
        MidiMessage::PitchBend { bend } => {
            let raw = bend.0.as_int();
            let lsb = (raw & 0x7F) as u8;
            let msb = ((raw >> 7) & 0x7F) as u8;
            Some(([0xE0 | ch, lsb, msb], 3))
        }
    }
}

fn decode_to_midly_kind(event: TimestampedMidiEvent) -> Option<TrackEventKind<'static>> {
    match event.parse() {
        ParsedMidiMessage::NoteOff {
            channel,
            pitch,
            velocity,
        } => Some(TrackEventKind::Midi {
            channel: u4::new(channel),
            message: MidiMessage::NoteOff {
                key: u7::new(pitch),
                vel: u7::new(velocity),
            },
        }),
        ParsedMidiMessage::NoteOn {
            channel,
            pitch,
            velocity,
        } => Some(TrackEventKind::Midi {
            channel: u4::new(channel),
            message: MidiMessage::NoteOn {
                key: u7::new(pitch),
                vel: u7::new(velocity),
            },
        }),
        ParsedMidiMessage::PolyPressure {
            channel,
            pitch,
            pressure,
        } => Some(TrackEventKind::Midi {
            channel: u4::new(channel),
            message: MidiMessage::Aftertouch {
                key: u7::new(pitch),
                vel: u7::new(pressure),
            },
        }),
        ParsedMidiMessage::ControlChange {
            channel,
            controller,
            value,
        } => Some(TrackEventKind::Midi {
            channel: u4::new(channel),
            message: MidiMessage::Controller {
                controller: u7::new(controller),
                value: u7::new(value),
            },
        }),
        ParsedMidiMessage::ProgramChange { channel, program } => Some(TrackEventKind::Midi {
            channel: u4::new(channel),
            message: MidiMessage::ProgramChange {
                program: u7::new(program),
            },
        }),
        ParsedMidiMessage::ChannelPressure { channel, pressure } => Some(TrackEventKind::Midi {
            channel: u4::new(channel),
            message: MidiMessage::ChannelAftertouch {
                vel: u7::new(pressure),
            },
        }),
        ParsedMidiMessage::PitchBend { channel, value } => Some(TrackEventKind::Midi {
            channel: u4::new(channel),
            message: MidiMessage::PitchBend {
                bend: midly::PitchBend(u14::new(value.min(16_383))),
            },
        }),
        ParsedMidiMessage::Other { .. } => None,
    }
}

/// Encodes a chronologically ordered stream of [`TimestampedMidiEvent`]s into a Format 0
/// `960 PPQN` Standard MIDI File.
///
/// Timestamps are rebased relative to the first event's `monotonic_us` so the recording starts at
/// tick `0`. `tempo_us_per_quarter` defaults to `500_000` (120 BPM) when passed `DEFAULT_TEMPO_US_PER_QUARTER`.
pub fn write_smf_960_from_events(
    events: &[TimestampedMidiEvent],
    tempo_us_per_quarter: u32,
) -> Result<Vec<u8>, MidiError> {
    write_recorded_events(events.iter().copied(), events.len(), tempo_us_per_quarter)
}

pub(crate) fn write_recorded_events(
    events: impl Iterator<Item = TimestampedMidiEvent>,
    len: usize,
    tempo_us_per_quarter: u32,
) -> Result<Vec<u8>, MidiError> {
    let tempo_map = TempoMap::constant(EXPORT_PPQN, tempo_us_per_quarter)?;
    let mut events = events.peekable();
    let origin_us = events.peek().map_or(0, |e| e.monotonic_us);

    let mut write_events = Vec::with_capacity(len);
    for ev in events {
        let rel_us = ev.monotonic_us.saturating_sub(origin_us);
        let tick = tempo_map.us_to_tick(rel_us);
        write_events.push(SmfWriteEvent { tick, event: ev });
    }

    write_smf_960_multitrack(
        &[write_events],
        &[None],
        &[TempoChange {
            tick: 0,
            us_per_quarter: tempo_us_per_quarter,
        }],
    )
}

/// Routes already-mapped events to named tracks on one recording clock.
pub(crate) fn write_recorded_parts(
    events: impl Iterator<Item = (usize, TimestampedMidiEvent)> + Clone,
    names: &[String],
    recording_keys: &[u128],
    origin_us: Option<u64>,
    stop_us: Option<u64>,
) -> Result<Vec<u8>, MidiError> {
    let tempo = TempoMap::constant(EXPORT_PPQN, DEFAULT_TEMPO_US_PER_QUARTER)?;
    let mut counts = vec![0_usize; names.len()];
    let mut earliest = u64::MAX;
    for (part, event) in events.clone() {
        earliest = earliest.min(event.monotonic_us);
        let count = counts
            .get_mut(part)
            .ok_or_else(|| MidiError::SmfWrite("Unknown recording part".into()))?;
        *count += 1;
    }
    let origin = origin_us.unwrap_or(earliest);
    let mut parts: Vec<_> = counts.into_iter().map(Vec::with_capacity).collect();
    for (part, event) in events {
        if decode_to_midly_kind(event).is_some() {
            let tick = tempo.us_to_tick(event.monotonic_us.saturating_sub(origin));
            parts[part].push(SmfWriteEvent { tick, event });
        }
    }

    let mut tracks = Vec::new();
    let mut track_names = Vec::new();
    let mut tags = Vec::new();
    if parts.iter().filter(|p| !p.is_empty()).count() > 1 {
        tracks.push(Vec::new());
        track_names.push(None);
        tags.push(None);
    }
    for (index, (name, mut part)) in names.iter().zip(parts).enumerate() {
        if part.is_empty() {
            continue;
        }
        // Order by original timestamps so equal timestamps retain their CC88 prefixes.
        part.sort_by_key(|entry| entry.event.monotonic_us);
        tracks.push(part);
        track_names.push(Some(name.as_str()));
        tags.push(
            recording_keys
                .get(index)
                .copied()
                .map(crate::playback_parts::encode_key),
        );
    }
    let end_tick = stop_us.map_or(0, |stop| tempo.us_to_tick(stop.saturating_sub(origin)));
    encode_tracks(&tracks, &track_names, &tags, &[], end_tick)
}

/// Encodes one or more tracks into a `960 PPQN` Standard MIDI File (Format 0 if 1 track, Format 1 if >1).
pub fn write_smf_960_multitrack(
    tracks: &[Vec<SmfWriteEvent>],
    track_names: &[Option<&str>],
    tempo_changes: &[TempoChange],
) -> Result<Vec<u8>, MidiError> {
    encode_tracks(tracks, track_names, &[], tempo_changes, 0)
}

fn encode_tracks<'a>(
    tracks: &[Vec<SmfWriteEvent>],
    track_names: &[Option<&'a str>],
    tags: &'a [Option<Vec<u8>>],
    tempo_changes: &[TempoChange],
    end_tick: u64,
) -> Result<Vec<u8>, MidiError> {
    if tracks.len() > usize::from(u16::MAX) {
        return Err(MidiError::SmfWrite("Too many SMF tracks".into()));
    }
    let format = if tracks.len() <= 1 {
        Format::SingleTrack
    } else {
        Format::Parallel
    };

    let header = Header {
        format,
        timing: Timing::Metrical(u15::new(EXPORT_PPQN)),
    };

    let mut smf_tracks: Vec<Track<'_>> = Vec::with_capacity(tracks.len().max(1));

    // Canonicalize tempo changes (ensure tick 0 has a tempo entry).
    let tempo_map = TempoMap::new(
        EXPORT_PPQN,
        if tempo_changes.is_empty() {
            vec![TempoChange {
                tick: 0,
                us_per_quarter: DEFAULT_TEMPO_US_PER_QUARTER,
            }]
        } else {
            tempo_changes.to_vec()
        },
    )?;
    let canonical_tempos = tempo_map.changes();

    let track_iter_count = tracks.len().max(1);
    for idx in 0..track_iter_count {
        let entries = tracks.get(idx).map_or(&[][..], Vec::as_slice);
        let mut midly_track = Track::with_capacity(entries.len() + 3);
        let mut prev_tick = 0_u64;
        let mut append = |(tick, kind): (u64, TrackEventKind<'a>)| {
            let delta = tick.saturating_sub(prev_tick).min(0x0FFF_FFFF);
            midly_track.push(TrackEvent {
                delta: u28::new(delta as u32),
                kind,
            });
            prev_tick = tick;
        };
        if let Some(Some(name)) = track_names.get(idx) {
            append((
                0,
                TrackEventKind::Meta(MetaMessage::TrackName(name.as_bytes())),
            ));
        }
        if let Some(Some(tag)) = tags.get(idx) {
            append((0, TrackEventKind::Meta(MetaMessage::SequencerSpecific(tag))));
        }
        let tempos = canonical_tempos.iter().filter(|_| idx == 0).map(|tc| {
            let tempo = u24::new(tc.us_per_quarter.min(0x00FF_FFFF));
            (tc.tick, TrackEventKind::Meta(MetaMessage::Tempo(tempo)))
        });
        let midi = entries
            .iter()
            .filter_map(|ev| decode_to_midly_kind(ev.event).map(|kind| (ev.tick, kind)));
        let combined = tempos.chain(midi);
        // Recorded tracks are ordered and use a single tempo at tick zero.
        if (idx != 0 || canonical_tempos.len() == 1) && entries.is_sorted_by_key(|entry| entry.tick)
        {
            combined.for_each(&mut append);
        } else {
            let mut staged: Vec<_> = combined.collect();
            staged.sort_by_key(|&(tick, _)| tick);
            staged.into_iter().for_each(&mut append);
        }
        // A silent tail is part of a timed take. Keep the tempo-only track at zero.
        let end = if entries.is_empty() { 0 } else { end_tick };
        append((end, TrackEventKind::Meta(MetaMessage::EndOfTrack)));
        smf_tracks.push(midly_track);
    }

    let smf = Smf {
        header,
        tracks: smf_tracks,
    };

    let mut out = Vec::new();
    smf.write_std(&mut out)
        .map_err(|e| MidiError::SmfWrite(e.to_string()))?;
    Ok(out)
}

/// Writes raw SMF bytes to a file path on disk.
pub fn write_smf_file(path: impl AsRef<Path>, smf_bytes: &[u8]) -> Result<(), MidiError> {
    fs::write(path, smf_bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use msk_core::{
        CC_HIGH_RES_VELOCITY, CC_SUSTAIN, combine_velocity_14bit, normalize_velocity_14bit,
    };

    /// One track of `(tick, pitch, velocity)`, where velocity 0 is a release.
    fn hand(events: &[(u64, u8, u8)]) -> Vec<SmfWriteEvent> {
        events
            .iter()
            .map(|&(tick, pitch, velocity)| SmfWriteEvent {
                tick,
                event: TimestampedMidiEvent::note_on(0, 0, pitch, velocity, 0, 0),
            })
            .collect()
    }

    #[test]
    fn accents_exported_without_strength_get_the_level_around_them() -> Result<(), MidiError> {
        let song = |strength: &dyn Fn(u64) -> u8| {
            let strikes: Vec<_> = (0..24)
                .flat_map(|n| [(n * 480, 60, strength(n)), (n * 480 + 240, 60, 0)])
                .collect();
            load_smf_bytes(&write_smf_960_multitrack(&[hand(&strikes)], &[], &[])?)
        };
        let score = song(&|n| if n % 8 == 4 { 1 } else { 80 })?;
        assert_eq!(score.raised_strikes, 3);
        assert!(score.notes.iter().all(|n| n.velocity_norm > 0.6));
        // A player's touch varies, a fade is meant and a quiet song has no gap.
        let player = song(&|n| {
            if n % 8 == 4 {
                1
            } else {
                60 + (n * 7 % 23) as u8
            }
        })?;
        assert_eq!(player.raised_strikes, 0);
        assert_eq!(song(&|n| 1 + 2 * n as u8)?.raised_strikes, 0);
        assert_eq!(
            song(&|n| if n % 8 == 4 { 1 } else { 20 })?.raised_strikes,
            0
        );
        Ok(())
    }

    #[test]
    fn a_key_handed_from_one_hand_to_the_other_keeps_sounding() -> Result<(), MidiError> {
        let right = hand(&[(480, 60, 80), (960, 60, 0)]);
        // The left hand lets go when the right one strikes, then plays a note
        // without length, whose release must stay behind its strike.
        let left = hand(&[(0, 60, 80), (480, 60, 0), (960, 72, 80), (960, 72, 0)]);
        let song = load_smf_bytes(&write_smf_960_multitrack(&[right, left], &[], &[])?)?;
        let order: Vec<_> = song
            .events
            .iter()
            .filter_map(|ev| match ev.event.parse() {
                ParsedMidiMessage::NoteOn {
                    pitch, velocity, ..
                } => Some((ev.tick, pitch, velocity > 0)),
                ParsedMidiMessage::NoteOff { pitch, .. } => Some((ev.tick, pitch, false)),
                _ => None,
            })
            .collect();
        assert_eq!(order[1..3], [(480, 60, false), (480, 60, true)]);
        assert_eq!(order[4..], [(960, 72, true), (960, 72, false)]);
        Ok(())
    }

    #[test]
    fn recorded_parts_share_clock_and_keep_duplicate_names() -> Result<(), MidiError> {
        let names = ["鍵盤".to_owned(), "unused".to_owned(), "鍵盤".to_owned()];
        let events = [
            (
                2,
                TimestampedMidiEvent::control_change(600_000, 4, CC_HIGH_RES_VELOCITY, 35, 0, 0),
            ),
            (2, TimestampedMidiEvent::note_on(600_000, 4, 60, 92, 0, 0)),
            (0, TimestampedMidiEvent::note_off(1_100_000, 4, 60, 0, 0, 0)),
            (
                0,
                TimestampedMidiEvent::control_change(100_000, 4, CC_SUSTAIN, 127, 0, 0),
            ),
            (0, TimestampedMidiEvent::note_on(100_000, 4, 60, 72, 0, 0)),
            (2, TimestampedMidiEvent::note_off(1_600_000, 4, 60, 0, 0, 0)),
        ];
        let bytes = write_recorded_parts(events.into_iter(), &names, &[], None, None)?;
        let loaded = load_smf_bytes(&bytes)?;
        assert_eq!(loaded.format, SmfFormat::Format1);
        assert_eq!(
            loaded.track_names,
            [None, Some(names[0].clone()), Some(names[2].clone())]
        );
        assert_eq!(loaded.events[0].event.parse(), events[3].1.parse());
        assert_eq!(loaded.events[0].track_index, 1);
        assert_eq!(loaded.events[0].tick, 0);
        assert_eq!(loaded.events[2].tick, 960);
        assert_eq!(loaded.notes.len(), 2);
        let late = loaded
            .notes
            .iter()
            .find(|note| note.track_index == 2)
            .ok_or_else(|| MidiError::SmfParse("missing late note".into()))?;
        assert_eq!((late.start_us, late.end_us), (500_000, 1_500_000));
        assert_eq!(
            (late.velocity_norm * 16_383.0).round() as u16,
            combine_velocity_14bit(92, Some(35))
        );
        Ok(())
    }

    #[test]
    fn recorded_parts_skip_empty_tracks_and_clamp_to_origin() -> Result<(), MidiError> {
        let names = ["unused".to_owned(), "Piano".to_owned()];
        let events = [
            (1, TimestampedMidiEvent::note_on(10, 7, 60, 90, 0, 0)),
            (1, TimestampedMidiEvent::note_off(600_000, 7, 60, 0, 0, 0)),
        ];
        let bytes = write_recorded_parts(
            events.into_iter(),
            &names,
            &[],
            Some(100_000),
            Some(1_100_000),
        )?;
        let loaded = load_smf_bytes(&bytes)?;
        assert_eq!(loaded.format, SmfFormat::Format0);
        assert_eq!(loaded.track_names, [Some(names[1].clone())]);
        assert_eq!(loaded.events[0].tick, 0);
        assert_eq!(loaded.events[1].tick, 960);
        assert_eq!(loaded.notes[0].channel, 7);
        assert_eq!(loaded.duration_us, 1_000_000);
        let empty = write_recorded_parts(std::iter::empty(), &names, &[], None, None)?;
        assert_eq!(load_smf_bytes(&empty)?.track_names, [None]);
        Ok(())
    }

    #[test]
    fn smf_format0_write_960_and_reload_preserves_cc88_and_physical_duration()
    -> Result<(), MidiError> {
        let events = vec![
            TimestampedMidiEvent::control_change(0, 0, CC_SUSTAIN, 127, 0, 0),
            TimestampedMidiEvent::control_change(500_000, 0, CC_HIGH_RES_VELOCITY, 73, 0, 0),
            TimestampedMidiEvent::note_on(500_000, 0, 60, 96, 0, 0),
            // Physical Note Off at 1.0s while sustain pedal stays down until 2.0s.
            TimestampedMidiEvent::note_off(1_000_000, 0, 60, 40, 0, 0),
            TimestampedMidiEvent::control_change(2_000_000, 0, CC_SUSTAIN, 0, 0, 0),
        ];

        let bytes = write_smf_960_from_events(&events, DEFAULT_TEMPO_US_PER_QUARTER)?;
        let loaded = load_smf_bytes(&bytes)?;

        assert_eq!(loaded.format, SmfFormat::Format0);
        assert_eq!(loaded.ppqn, EXPORT_PPQN);
        assert_eq!(loaded.notes.len(), 1);
        let n = loaded.notes[0];
        assert_eq!(n.track_index, 0);
        assert_eq!(n.pitch, 60);
        assert_eq!(n.start_us, 500_000);
        // Must reflect physical Note Off (1.0s), NOT pedal release (2.0s).
        assert_eq!(n.end_us, 1_000_000);

        let expected_vel = normalize_velocity_14bit(combine_velocity_14bit(96, Some(73)));
        assert!((n.velocity_norm - expected_vel).abs() < 1e-5);

        let mut visible = Vec::new();
        loaded
            .build_note_index()
            .query_overlapping_into(1_000_000, 1_000_000, &mut visible);
        assert_eq!(visible, [n]);
        Ok(())
    }

    #[test]
    fn smf_format1_preserves_distinct_track_indices() -> Result<(), MidiError> {
        let rh = vec![
            SmfWriteEvent {
                tick: 0,
                event: TimestampedMidiEvent::note_on(0, 0, 72, 90, 0, 0),
            },
            SmfWriteEvent {
                tick: 960,
                event: TimestampedMidiEvent::note_off(0, 0, 72, 0, 0, 0),
            },
        ];
        let lh = vec![
            SmfWriteEvent {
                tick: 0,
                event: TimestampedMidiEvent::note_on(0, 0, 48, 70, 0, 0),
            },
            SmfWriteEvent {
                tick: 1920,
                event: TimestampedMidiEvent::note_off(0, 0, 48, 0, 0, 0),
            },
        ];

        let bytes = write_smf_960_multitrack(
            &[rh, lh],
            &[Some("Right Hand"), Some("Left Hand")],
            &[TempoChange {
                tick: 0,
                us_per_quarter: 500_000,
            }],
        )?;

        let loaded = load_smf_bytes(&bytes)?;
        assert_eq!(loaded.format, SmfFormat::Format1);
        assert_eq!(loaded.track_count, 2);
        assert_eq!(loaded.track_names[0].as_deref(), Some("Right Hand"));
        assert_eq!(loaded.track_names[1].as_deref(), Some("Left Hand"));
        assert_eq!(loaded.notes.len(), 2);

        let rh_note = loaded.notes.iter().find(|n| n.pitch == 72);
        let lh_note = loaded.notes.iter().find(|n| n.pitch == 48);
        assert_eq!(rh_note.map(|n| n.track_index), Some(0));
        assert_eq!(lh_note.map(|n| n.track_index), Some(1));
        Ok(())
    }

    #[test]
    fn same_tick_cc88_chord_round_trips_through_960_ppqn_smf() -> Result<(), MidiError> {
        let chord = [
            TimestampedMidiEvent::control_change(0, 0, CC_HIGH_RES_VELOCITY, 30, 0, 0),
            TimestampedMidiEvent::note_on(0, 0, 65, 80, 0, 0),
            TimestampedMidiEvent::control_change(0, 0, CC_HIGH_RES_VELOCITY, 55, 0, 0),
            TimestampedMidiEvent::note_on(0, 0, 77, 92, 0, 0),
            TimestampedMidiEvent::note_off(500_000, 0, 65, 0, 0, 0),
            TimestampedMidiEvent::note_off(500_000, 0, 77, 0, 0, 0),
        ];

        let bytes = write_smf_960_from_events(&chord, DEFAULT_TEMPO_US_PER_QUARTER)?;
        let loaded = load_smf_bytes(&bytes)?;
        assert_eq!(loaded.ppqn, EXPORT_PPQN);
        assert_eq!(loaded.notes.len(), 2);

        for (actual, expected) in loaded.events.iter().zip(chord).take(4) {
            assert_eq!(actual.tick, 0);
            assert_eq!(actual.event.parse(), expected.parse());
        }

        assert_eq!(loaded.notes[0].pitch, 65);
        assert_eq!(
            (loaded.notes[0].velocity_norm * 16_383.0).round() as u16,
            combine_velocity_14bit(80, Some(30))
        );
        assert_eq!(loaded.notes[1].pitch, 77);
        assert_eq!(
            (loaded.notes[1].velocity_norm * 16_383.0).round() as u16,
            combine_velocity_14bit(92, Some(55))
        );
        Ok(())
    }

    #[test]
    fn smf_note_index_prunes_ended_notes_even_under_a_held_bass_note() {
        let mut notes = Vec::with_capacity(20_000);
        // A prefix maximum would keep earlier, already-ended notes in every query.
        notes.push(SmfNoteSpan {
            start_us: 100_000,
            end_us: 199_900_000,
            track_index: 1,
            channel: 0,
            pitch: 24,
            velocity_norm: 0.7,
        });
        for i in 0..19_999_u64 {
            let start = i * 10_000;
            notes.push(SmfNoteSpan {
                start_us: start,
                end_us: start + 25_000,
                track_index: (i % 2) as u16,
                channel: 0,
                pitch: 48 + (i % 36) as u8,
                velocity_norm: 0.6,
            });
        }

        let index = SmfNoteIndex::from_notes(&notes);
        let target_us = 199_895_000;

        let mut indexed = Vec::new();
        index.query_overlapping_into(target_us, target_us, &mut indexed);
        assert_eq!(indexed.len(), 4);
        assert!(indexed.iter().any(|n| n.pitch == 24));

        let mut visited = 0;
        SmfNoteIndex::visit_tree(&index.nodes, target_us, &mut |note| {
            visited += 1;
            note.end_us >= target_us
        });
        assert!(visited < 64, "inspected {visited} nodes for a point query");

        for (win_lo, win_hi) in [
            (0, u64::MAX),
            (100_000_000, 102_500_000),
            (target_us, target_us),
            (200_005_001, u64::MAX),
        ] {
            indexed.clear();
            index.query_overlapping_into(win_lo, win_hi, &mut indexed);
            indexed.sort_unstable_by_key(|n| (n.start_us, n.end_us));

            let mut linear: Vec<_> = notes
                .iter()
                .copied()
                .filter(|n| n.end_us >= win_lo && n.start_us <= win_hi)
                .collect();
            linear.sort_unstable_by_key(|n| (n.start_us, n.end_us));
            assert_eq!(indexed, linear, "window [{win_lo}, {win_hi}]");
        }
    }

    #[test]
    fn smf_note_index_appends_inclusive_matches_with_duplicate_timestamps() {
        let ending_at_boundary = SmfNoteSpan {
            start_us: 0,
            end_us: 10,
            track_index: 0,
            channel: 0,
            pitch: 60,
            velocity_norm: 1.0,
        };
        let starting_at_boundary = SmfNoteSpan {
            start_us: 10,
            end_us: u64::MAX,
            ..ending_at_boundary
        };
        let notes = [
            starting_at_boundary,
            ending_at_boundary,
            starting_at_boundary,
        ];
        let mut out = vec![ending_at_boundary];

        SmfNoteIndex::default().query_overlapping_into(0, u64::MAX, &mut out);
        assert_eq!(out, [ending_at_boundary]);

        let index = SmfNoteIndex::from_notes(&notes);
        index.query_overlapping_into(11, 10, &mut out);
        assert_eq!(out, [ending_at_boundary]);

        index.query_overlapping_into(10, 10, &mut out);
        out[1..].sort_unstable_by_key(|note| note.start_us);
        assert_eq!(
            out,
            [
                ending_at_boundary,
                ending_at_boundary,
                starting_at_boundary,
                starting_at_boundary
            ]
        );

        out.clear();
        index.query_overlapping_into(u64::MAX, u64::MAX, &mut out);
        assert_eq!(out, [starting_at_boundary, starting_at_boundary]);
    }
}
