//! Core MIDI event representations and SMF note span structures.

use core::mem::{align_of, size_of};
use serde::{Deserialize, Serialize};

/// Flag bit: event originated from live hardware MIDI input.
pub const EVENT_FLAG_LIVE_INPUT: u16 = 1 << 0;
/// Flag bit: event originated from SMF playback.
pub const EVENT_FLAG_SMF_PLAYBACK: u16 = 1 << 1;
/// Flag bit: event was synthetically generated (e.g., MIDI State Chase or NoteOff completion).
pub const EVENT_FLAG_SYNTHETIC: u16 = 1 << 2;

/// MIDI Control Change 64: Damper / Sustain Pedal (continuous 0..=127 half-pedal).
pub const CC_SUSTAIN: u8 = 64;
/// MIDI Control Change 66: Sostenuto Pedal.
pub const CC_SOSTENUTO: u8 = 66;
/// MIDI Control Change 67: Soft Pedal (Una Corda).
pub const CC_SOFT: u8 = 67;
/// MIDI Control Change 88: High Resolution Velocity Prefix (CA-031).
pub const CC_HIGH_RES_VELOCITY: u8 = 88;
/// MIDI Control Change 120: All Sound Off.
pub const CC_ALL_SOUND_OFF: u8 = 120;
/// MIDI Control Change 121: Reset All Controllers.
pub const CC_RESET_CONTROLLERS: u8 = 121;
/// MIDI Control Change 123: All Notes Off.
pub const CC_ALL_NOTES_OFF: u8 = 123;

/// Lowest pitch of a standard 88-key piano (`A0`).
pub const PIANO_MIN_PITCH: u8 = 21;
/// Highest pitch of a standard 88-key piano (`C8`).
pub const PIANO_MAX_PITCH: u8 = 108;
/// Total number of keys on a standard 88-key piano.
pub const PIANO_KEY_COUNT: usize = 88;

/// Fixed-size live MIDI event for lock-free inter-thread transport (`16 bytes`, `Copy`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TimestampedMidiEvent {
    /// Monotonic microseconds since the application's shared `std::time::Instant` origin.
    pub monotonic_us: u64,
    /// Raw MIDI channel/system message bytes (`status`, `data1`, `data2`).
    pub bytes: [u8; 3],
    /// Number of valid bytes in `bytes` (`1..=3`).
    pub len: u8,
    /// Input port identifier.
    pub port_id: u16,
    /// Internal bit flags (`EVENT_FLAG_*`).
    pub flags: u16,
}

// Compile-time layout guarantees for real-time ring buffers and WAL serialization.
const _: () = assert!(size_of::<TimestampedMidiEvent>() == 16);
const _: () = assert!(align_of::<TimestampedMidiEvent>() <= 8);

/// Parsed interpretation of a short MIDI channel message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsedMidiMessage {
    /// Note On (`0x9n`, note, velocity 0..=127). Note that velocity `0` represents Running Status Note Off.
    NoteOn {
        /// MIDI channel (`0..=15`).
        channel: u8,
        /// MIDI note number (`0..=127`).
        pitch: u8,
        /// 7-bit velocity MSB (`0..=127`).
        velocity: u8,
    },
    /// Note Off (`0x8n`, note, release velocity 0..=127).
    NoteOff {
        /// MIDI channel (`0..=15`).
        channel: u8,
        /// MIDI note number (`0..=127`).
        pitch: u8,
        /// 7-bit release velocity (`0..=127`).
        velocity: u8,
    },
    /// Polyphonic Key Pressure / Aftertouch (`0xAn`).
    PolyPressure {
        /// MIDI channel (`0..=15`).
        channel: u8,
        /// MIDI note number (`0..=127`).
        pitch: u8,
        /// Pressure value (`0..=127`).
        pressure: u8,
    },
    /// Control Change (`0xBn`).
    ControlChange {
        /// MIDI channel (`0..=15`).
        channel: u8,
        /// Controller number (`0..=127`).
        controller: u8,
        /// Controller value (`0..=127`).
        value: u8,
    },
    /// Program Change (`0xCn`).
    ProgramChange {
        /// MIDI channel (`0..=15`).
        channel: u8,
        /// Program number (`0..=127`).
        program: u8,
    },
    /// Channel Pressure / Aftertouch (`0xDn`).
    ChannelPressure {
        /// MIDI channel (`0..=15`).
        channel: u8,
        /// Pressure value (`0..=127`).
        pressure: u8,
    },
    /// Pitch Bend Change (`0xEn`).
    PitchBend {
        /// MIDI channel (`0..=15`).
        channel: u8,
        /// 14-bit unsigned value (`0..=16383`, center = `8192`).
        value: u16,
    },
    /// Unparsed system or malformed message.
    Other {
        /// Raw status byte.
        status: u8,
        /// First data byte (0 if absent).
        data1: u8,
        /// Second data byte (0 if absent).
        data2: u8,
        /// Valid byte count.
        len: u8,
    },
}

impl TimestampedMidiEvent {
    /// Creates a new event from raw bytes.
    #[inline]
    #[must_use]
    pub const fn new(
        monotonic_us: u64,
        bytes: [u8; 3],
        len: u8,
        port_id: u16,
        flags: u16,
    ) -> Self {
        Self {
            monotonic_us,
            bytes,
            len,
            port_id,
            flags,
        }
    }

    /// Creates a Note On event (`0x90 | channel`).
    #[inline]
    #[must_use]
    pub const fn note_on(
        monotonic_us: u64,
        channel: u8,
        pitch: u8,
        velocity: u8,
        port_id: u16,
        flags: u16,
    ) -> Self {
        Self::new(
            monotonic_us,
            [0x90 | (channel & 0x0F), pitch & 0x7F, velocity & 0x7F],
            3,
            port_id,
            flags,
        )
    }

    /// Creates a Note Off event (`0x80 | channel`).
    #[inline]
    #[must_use]
    pub const fn note_off(
        monotonic_us: u64,
        channel: u8,
        pitch: u8,
        velocity: u8,
        port_id: u16,
        flags: u16,
    ) -> Self {
        Self::new(
            monotonic_us,
            [0x80 | (channel & 0x0F), pitch & 0x7F, velocity & 0x7F],
            3,
            port_id,
            flags,
        )
    }

    /// Creates a Control Change event (`0xB0 | channel`).
    #[inline]
    #[must_use]
    pub const fn control_change(
        monotonic_us: u64,
        channel: u8,
        controller: u8,
        value: u8,
        port_id: u16,
        flags: u16,
    ) -> Self {
        Self::new(
            monotonic_us,
            [0xB0 | (channel & 0x0F), controller & 0x7F, value & 0x7F],
            3,
            port_id,
            flags,
        )
    }

    /// Creates a Program Change event (`0xC0 | channel`).
    #[inline]
    #[must_use]
    pub const fn program_change(
        monotonic_us: u64,
        channel: u8,
        program: u8,
        port_id: u16,
        flags: u16,
    ) -> Self {
        Self::new(
            monotonic_us,
            [0xC0 | (channel & 0x0F), program & 0x7F, 0],
            2,
            port_id,
            flags,
        )
    }

    /// Creates a Pitch Bend event (`0xE0 | channel`) from a 14-bit value (`0..=16383`, center `8192`).
    #[inline]
    #[must_use]
    pub const fn pitch_bend(
        monotonic_us: u64,
        channel: u8,
        value_14bit: u16,
        port_id: u16,
        flags: u16,
    ) -> Self {
        let clamped = if value_14bit > 16_383 {
            16_383
        } else {
            value_14bit
        };
        let lsb = (clamped & 0x7F) as u8;
        let msb = ((clamped >> 7) & 0x7F) as u8;
        Self::new(
            monotonic_us,
            [0xE0 | (channel & 0x0F), lsb, msb],
            3,
            port_id,
            flags,
        )
    }

    /// Returns the raw status byte.
    #[inline]
    #[must_use]
    pub const fn status(self) -> u8 {
        self.bytes[0]
    }

    /// Returns the MIDI channel (`0..=15`) if this is a channel voice message (`0x80..=0xEF`).
    #[inline]
    #[must_use]
    pub const fn channel(self) -> Option<u8> {
        let s = self.bytes[0];
        if s >= 0x80 && s <= 0xEF {
            Some(s & 0x0F)
        } else {
            None
        }
    }

    /// Parses the raw bytes into a strongly typed [`ParsedMidiMessage`].
    #[inline]
    #[must_use]
    pub const fn parse(self) -> ParsedMidiMessage {
        let status = self.bytes[0];
        let kind = status & 0xF0;
        let channel = status & 0x0F;
        let d1 = self.bytes[1] & 0x7F;
        let d2 = self.bytes[2] & 0x7F;

        match (kind, self.len) {
            (0x80, 3) => ParsedMidiMessage::NoteOff {
                channel,
                pitch: d1,
                velocity: d2,
            },
            (0x90, 3) => ParsedMidiMessage::NoteOn {
                channel,
                pitch: d1,
                velocity: d2,
            },
            (0xA0, 3) => ParsedMidiMessage::PolyPressure {
                channel,
                pitch: d1,
                pressure: d2,
            },
            (0xB0, 3) => ParsedMidiMessage::ControlChange {
                channel,
                controller: d1,
                value: d2,
            },
            (0xC0, 2..=3) => ParsedMidiMessage::ProgramChange {
                channel,
                program: d1,
            },
            (0xD0, 2..=3) => ParsedMidiMessage::ChannelPressure {
                channel,
                pressure: d1,
            },
            (0xE0, 3) => ParsedMidiMessage::PitchBend {
                channel,
                value: ((d2 as u16) << 7) | (d1 as u16),
            },
            _ => ParsedMidiMessage::Other {
                status,
                data1: self.bytes[1],
                data2: self.bytes[2],
                len: self.len,
            },
        }
    }

    /// Returns the active slice of raw MIDI bytes (`0..=3` bytes).
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        let n = (self.len as usize).min(3);
        &self.bytes[..n]
    }
}

/// Playback and visualization note span parsed from a Standard MIDI File.
///
/// Tracks physical key press duration only (`start_us..=end_us`) and preserves
/// `track_index` for per-track / hand coloring. Sustain pedal (`CC64`) never extends `end_us`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SmfNoteSpan {
    /// Note On time in song microseconds.
    pub start_us: u64,
    /// Physical Note Off time in song microseconds (never extended by `CC64`).
    pub end_us: u64,
    /// Source SMF track index (for right-hand / left-hand or multi-track coloring).
    pub track_index: u16,
    /// MIDI channel (`0..=15`).
    pub channel: u8,
    /// MIDI note number (`0..=127`; standard 88-key range is `21..=108`).
    pub pitch: u8,
    /// High-resolution (`CC88`-integrated) normalized velocity in `[0.0, 1.0]`.
    pub velocity_norm: f32,
}

impl SmfNoteSpan {
    /// Returns the physical press duration in microseconds.
    #[inline]
    #[must_use]
    pub const fn duration_us(self) -> u64 {
        self.end_us.saturating_sub(self.start_us)
    }

    /// Returns `true` if the physical key is depressed at `time_us` (`start_us <= time_us < end_us`).
    #[inline]
    #[must_use]
    pub const fn is_active_at(self, time_us: u64) -> bool {
        time_us >= self.start_us && time_us < self.end_us
    }

    /// Returns `true` if this note span overlaps the half-open window `[window_start_us, window_end_us)`.
    #[inline]
    #[must_use]
    pub const fn overlaps_window(self, window_start_us: u64, window_end_us: u64) -> bool {
        self.start_us < window_end_us && self.end_us > window_start_us
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamped_midi_event_is_16_bytes_and_copy() {
        assert_eq!(size_of::<TimestampedMidiEvent>(), 16);
        let ev = TimestampedMidiEvent::note_on(12_345, 2, 60, 100, 1, EVENT_FLAG_LIVE_INPUT);
        let copy = ev;
        assert_eq!(ev, copy);
        assert_eq!(ev.channel(), Some(2));
        assert_eq!(
            ev.parse(),
            ParsedMidiMessage::NoteOn {
                channel: 2,
                pitch: 60,
                velocity: 100,
            }
        );
    }

    #[test]
    fn pitch_bend_round_trips_14_bit_value() {
        let center = TimestampedMidiEvent::pitch_bend(100, 0, 8192, 0, 0);
        assert_eq!(
            center.parse(),
            ParsedMidiMessage::PitchBend {
                channel: 0,
                value: 8192,
            }
        );

        let max = TimestampedMidiEvent::pitch_bend(100, 3, 16_383, 0, 0);
        assert_eq!(
            max.parse(),
            ParsedMidiMessage::PitchBend {
                channel: 3,
                value: 16_383,
            }
        );
    }

    #[test]
    fn smf_note_span_window_checks() {
        let span = SmfNoteSpan {
            start_us: 1_000,
            end_us: 2_500,
            track_index: 1,
            channel: 0,
            pitch: 60,
            velocity_norm: 0.75,
        };
        assert_eq!(span.duration_us(), 1_500);
        assert!(span.is_active_at(1_000));
        assert!(!span.is_active_at(2_500));
        assert!(span.overlaps_window(2_000, 3_000));
        assert!(!span.overlaps_window(2_500, 3_000));
    }
}
