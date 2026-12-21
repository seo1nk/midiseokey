//! Song-local playback destinations derived from sounding notes.

use crate::{SmfFormat, SmfTimelineEvent};
use msk_core::{ParsedMidiMessage, part::PartId};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

// Sequencer-specific meta event, non-commercial ID, application and schema.
const PREFIX: &[u8] = b"\x7dmidiseokey:part\x01";

// Live Part IDs can contain the OS endpoint. Keep the stable reference without
// serializing the raw ID or using external metadata to configure a device.
pub(crate) fn recording_key(id: &str) -> u128 {
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&Sha256::digest(id.as_bytes())[..16]);
    u128::from_be_bytes(bytes)
}

pub(crate) fn encode_key(key: u128) -> Vec<u8> {
    [PREFIX, &key.to_be_bytes()].concat()
}

pub(crate) fn decode_key(data: &[u8]) -> Option<u128> {
    Some(u128::from_be_bytes(
        data.strip_prefix(PREFIX)?.try_into().ok()?,
    ))
}

/// A performing track (Format 1) or channel (Format 0).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackPart {
    /// Identity based on the recorded part or source coordinates, independent of name.
    pub id: PartId,
    /// Source name with a channel suffix when a named track is split.
    pub name: String,
    /// Zero-based source track.
    pub track_index: u16,
    /// Bit N indicates that zero-based MIDI channel N plays notes in this part.
    pub channels: u16,
    recording_key: Option<u128>,
}

impl PlaybackPart {
    /// Whether the file carries this live part's reference. One Format 0
    /// recording can expose several channels from the same live part.
    #[must_use]
    pub fn recorded_from(&self, id: &PartId) -> bool {
        self.recording_key
            .is_some_and(|key| key == recording_key(&id.0))
    }
}

/// Playback parts and their indices grouped by original wire channel.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaybackParts {
    parts: Vec<PlaybackPart>,
    by_channel: [Vec<usize>; 16],
}

impl PlaybackParts {
    /// Groups positive-velocity note-ons in source order. Control-only tracks
    /// and channels never create a destination.
    #[must_use]
    pub(crate) fn build(
        format: SmfFormat,
        names: &[Option<String>],
        events: &[SmfTimelineEvent],
        keys: &[Option<u128>],
    ) -> Self {
        let mut masks = vec![0u16; names.len()];
        for event in events {
            if let ParsedMidiMessage::NoteOn {
                channel,
                velocity: 1..,
                ..
            } = event.event.parse()
            {
                masks[usize::from(event.track_index)] |= 1 << channel;
            }
        }
        let mut result = Self::default();
        let mut seen = HashSet::new();
        for (track, channels) in masks.into_iter().enumerate() {
            if channels == 0 {
                continue;
            }
            let track_index = track as u16;
            let recording_key = keys.get(track).copied().flatten();
            // An editor can duplicate a whole track, including our metadata.
            // Never merge those copies under one playback identity.
            let base = match recording_key {
                Some(key) if seen.insert(key) => format!("smf:recorded:{key:032x}"),
                _ => format!("smf:track:{track_index}"),
            };
            let name = names
                .get(usize::from(track_index))
                .and_then(Option::as_deref)
                .filter(|s| !s.trim().is_empty());
            match format {
                SmfFormat::Format1 => result.parts.push(PlaybackPart {
                    id: PartId(base),
                    name: name.map_or_else(
                        || format!("Track {}", u32::from(track_index) + 1),
                        str::to_owned,
                    ),
                    track_index,
                    channels,
                    recording_key,
                }),
                SmfFormat::Format0 => {
                    for channel in 0..16 {
                        if channels & (1 << channel) == 0 {
                            continue;
                        }
                        let label = format!("Ch.{}", channel + 1);
                        result.parts.push(PlaybackPart {
                            id: PartId(format!("{base}:channel:{channel}")),
                            name: match name {
                                Some(s) if channels.count_ones() > 1 => format!("{s} · {label}"),
                                Some(s) => s.to_owned(),
                                None => label,
                            },
                            track_index,
                            channels: 1 << channel,
                            recording_key,
                        });
                    }
                }
            }
        }
        for (index, part) in result.parts.iter().enumerate() {
            for (channel, indices) in result.by_channel.iter_mut().enumerate() {
                if part.channels & (1 << channel) != 0 {
                    indices.push(index);
                }
            }
        }
        result
    }

    /// Parts ordered by source track, then channel.
    #[must_use]
    pub fn as_slice(&self) -> &[PlaybackPart] {
        &self.parts
    }

    /// All playback parts derived from a live part, including split Format 0
    /// channels. Match the recording reference once, without using track names.
    pub fn recorded_indices(&self, id: &PartId) -> impl Iterator<Item = usize> + '_ {
        let key = recording_key(&id.0);
        self.parts
            .iter()
            .enumerate()
            .filter_map(move |(i, part)| (part.recording_key == Some(key)).then_some(i))
    }

    /// Finds the performing part for a zero-based track and channel pair.
    #[must_use]
    pub fn part_index(&self, track: u16, channel: u8) -> Option<usize> {
        let indices = self.channel_parts(channel);
        let pos = indices
            .binary_search_by_key(&track, |&i| self.parts[i].track_index)
            .ok()?;
        Some(indices[pos])
    }

    /// All part indices sharing this zero-based wire channel, in track order.
    #[must_use]
    pub fn channel_parts(&self, channel: u8) -> &[usize] {
        self.by_channel
            .get(usize::from(channel))
            .map_or(&[], Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use msk_core::TimestampedMidiEvent;

    fn note(track_index: u16, channel: u8, velocity: u8) -> SmfTimelineEvent {
        SmfTimelineEvent {
            tick: 0,
            time_us: 0,
            track_index,
            velocity_lsb: None,
            event: TimestampedMidiEvent::note_on(0, channel, 60, velocity, 0, 0),
        }
    }

    #[test]
    fn recorded_reference_survives_track_moves_without_merging_copies() {
        let id = PartId("keyboard:private-endpoint".into());
        let key = recording_key(&id.0);
        let tag = encode_key(key);
        assert!(!tag.windows(id.0.len()).any(|w| w == id.0.as_bytes()));
        assert_eq!(decode_key(&tag), Some(key));
        assert_eq!(decode_key(&tag[..tag.len() - 1]), None);
        assert_eq!(decode_key(b"other sequencer"), None);
        let original =
            PlaybackParts::build(SmfFormat::Format1, &[None], &[note(0, 3, 80)], &[Some(key)]);
        let copies = PlaybackParts::build(
            SmfFormat::Format1,
            &[None, Some("A".into()), Some("A".into())],
            &[note(1, 3, 80), note(2, 3, 80)],
            &[None, Some(key), Some(key)],
        );
        assert_eq!(original.parts[0].id, copies.parts[0].id);
        assert_ne!(copies.parts[0].id, copies.parts[1].id);
        assert!(copies.parts.iter().all(|part| part.recorded_from(&id)));
    }

    #[test]
    fn merged_channels_are_sorted_and_keep_identity_after_rename() {
        let events = [note(0, 15, 90), note(0, 2, 80), note(0, 2, 90)];
        let parts = PlaybackParts::build(SmfFormat::Format0, &[Some("Keys".into())], &events, &[]);
        assert_eq!(parts.as_slice().len(), 2);
        assert_eq!(parts.as_slice()[0].name, "Keys · Ch.3");
        assert_eq!(parts.as_slice()[1].name, "Keys · Ch.16");
        assert_eq!(parts.part_index(0, 15), Some(1));
        assert_ne!(parts.as_slice()[0].id, parts.as_slice()[1].id);
        let solo = PlaybackParts::build(
            SmfFormat::Format0,
            &[Some("Solo".into())],
            &events[..1],
            &[],
        );
        assert_eq!(solo.as_slice()[0].name, "Solo");
        assert_eq!(solo.as_slice()[0].id, parts.as_slice()[1].id);
    }

    #[test]
    fn parallel_tracks_share_channels_but_only_sounding_pairs_are_indexed() {
        let events = [
            note(3, 0, 80),
            note(1, 5, 80),
            note(1, 0, 90),
            note(1, 6, 0),
            SmfTimelineEvent {
                event: TimestampedMidiEvent::control_change(0, 0, 64, 127, 0, 0),
                ..note(2, 0, 0)
            },
        ];
        let names = [Some("Tempo".into()), Some("Keys".into()), None, None];
        let parts = PlaybackParts::build(SmfFormat::Format1, &names, &events, &[]);
        assert_eq!(parts.as_slice().len(), 2);
        assert_eq!(parts.as_slice()[0].name, "Keys");
        assert_eq!(parts.as_slice()[0].channels, 33);
        assert_eq!(parts.as_slice()[1].name, "Track 4");
        assert_eq!(parts.channel_parts(0), &[0, 1]);
        assert_eq!(parts.part_index(1, 5), Some(0));
        assert_eq!(parts.part_index(3, 0), Some(1));
        assert_eq!(parts.part_index(2, 0), None);
        assert_eq!(parts.part_index(1, 6), None);
        assert!(parts.channel_parts(16).is_empty());
    }
}
