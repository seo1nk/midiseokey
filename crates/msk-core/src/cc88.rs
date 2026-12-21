//! MIDI CA-031 High Resolution Velocity Prefix (`CC88`) state machine.
//!
//! Per MIDI Association CA-031:
//! - Each MIDI channel independently tracks a pending 7-bit LSB from `CC88`.
//! - Intervening unrelated Control Changes (such as `CC64` sustain pedal) or other
//!   non-note messages MUST NOT clear the pending `CC88` prefix.
//! - A `NoteOn` with `vel_msb == 0` (Running Status Note Off) discards any pending `CC88`
//!   and resolves as a `NoteOff`.
//! - A `NoteOn` with `vel_msb > 0` combines `((vel_msb as u16) << 7) | lsb.unwrap_or(0)`
//!   into a 14-bit velocity (`0..=16383`) and normalized `f32` (`0.0..=1.0`), then
//!   immediately clears the channel's pending `CC88` prefix.
//! - An explicit `NoteOff` (`0x8n`) also consumes any pending `CC88` prefix as release velocity.

use crate::midi::{CC_HIGH_RES_VELOCITY, ParsedMidiMessage, TimestampedMidiEvent};

/// Maximum 14-bit MIDI velocity value (`(127 << 7) | 127 = 16383`).
pub const MAX_VELOCITY_14BIT: u16 = 16_383;

/// Resolved event produced by [`Cc88StateMachine`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ResolvedMidiEvent {
    /// Note On with CA-031 14-bit velocity resolved.
    NoteOn {
        /// Event timestamp in microseconds.
        monotonic_us: u64,
        /// MIDI channel (`0..=15`).
        channel: u8,
        /// MIDI note number (`0..=127`).
        pitch: u8,
        /// Raw 14-bit velocity (`128..=16383`).
        velocity_14bit: u16,
        /// Normalized velocity in `[0.0, 1.0]`.
        velocity_norm: f32,
        /// Whether a `CC88` LSB prefix was combined into this note.
        used_cc88: bool,
    },
    /// Note Off (either explicit `0x8n` or `NoteOn` with velocity 0).
    NoteOff {
        /// Event timestamp in microseconds.
        monotonic_us: u64,
        /// MIDI channel (`0..=15`).
        channel: u8,
        /// MIDI note number (`0..=127`).
        pitch: u8,
        /// Raw 14-bit release velocity (`0..=16383`).
        release_velocity_14bit: u16,
        /// Normalized release velocity in `[0.0, 1.0]`.
        release_velocity_norm: f32,
    },
    /// `CC88` prefix was stored; no musical event is emitted yet.
    Cc88PrefixLatched {
        /// MIDI channel (`0..=15`).
        channel: u8,
        /// Stored 7-bit LSB (`0..=127`).
        lsb: u8,
    },
    /// Any non-note, non-CC88 MIDI message passed through without clearing pending CC88.
    PassThrough {
        /// Original timestamped event.
        event: TimestampedMidiEvent,
        /// Parsed MIDI representation.
        message: ParsedMidiMessage,
    },
}

/// Converts a 14-bit velocity (`0..=16383`) into a normalized `f32` in `[0.0, 1.0]`.
#[inline]
#[must_use]
pub fn normalize_velocity_14bit(raw_14bit: u16) -> f32 {
    let clamped = raw_14bit.min(MAX_VELOCITY_14BIT);
    (clamped as f32) / (MAX_VELOCITY_14BIT as f32)
}

/// Combines a 7-bit velocity MSB and optional 7-bit `CC88` LSB into a 14-bit velocity.
#[inline]
#[must_use]
pub const fn combine_velocity_14bit(vel_msb: u8, cc88_lsb: Option<u8>) -> u16 {
    let msb = (vel_msb & 0x7F) as u16;
    let lsb = match cc88_lsb {
        Some(v) => (v & 0x7F) as u16,
        None => 0,
    };
    (msb << 7) | lsb
}

/// Per-channel CA-031 `CC88` High Resolution Velocity Prefix state machine.
///
/// Zero-allocation and `Copy`-friendly; safe for real-time audio threads as well as SMF parsing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cc88StateMachine {
    pending_cc88_lsb: [Option<u8>; 16],
}

impl Cc88StateMachine {
    /// Creates a fresh state machine with no pending `CC88` prefixes.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            pending_cc88_lsb: [None; 16],
        }
    }

    /// Clears pending `CC88` state across all 16 channels.
    #[inline]
    pub fn reset(&mut self) {
        self.pending_cc88_lsb = [None; 16];
    }

    /// Clears pending `CC88` state for a single channel (`0..=15`).
    #[inline]
    pub fn reset_channel(&mut self, channel: u8) {
        let idx = (channel & 0x0F) as usize;
        self.pending_cc88_lsb[idx] = None;
    }

    /// Returns the currently latched `CC88` LSB for `channel` (`0..=15`), if any.
    #[inline]
    #[must_use]
    pub const fn pending_lsb(&self, channel: u8) -> Option<u8> {
        self.pending_cc88_lsb[(channel & 0x0F) as usize]
    }

    /// Resolve one pre-indexed song event independently of the playback cursor.
    /// No pending prefix survives into another track or a later loop iteration.
    #[inline]
    pub fn resolve_with_prefix(
        event: TimestampedMidiEvent,
        prefix: Option<u8>,
    ) -> ResolvedMidiEvent {
        Self {
            pending_cc88_lsb: [prefix; 16],
        }
        .process_event(event)
    }

    /// Feeds a [`TimestampedMidiEvent`] through the CA-031 state machine.
    #[inline]
    pub fn process_event(&mut self, event: TimestampedMidiEvent) -> ResolvedMidiEvent {
        let message = event.parse();
        match message {
            ParsedMidiMessage::ControlChange {
                channel,
                controller: CC_HIGH_RES_VELOCITY,
                value,
            } => {
                let lsb = value & 0x7F;
                self.pending_cc88_lsb[(channel & 0x0F) as usize] = Some(lsb);
                ResolvedMidiEvent::Cc88PrefixLatched { channel, lsb }
            }
            ParsedMidiMessage::NoteOn {
                channel,
                pitch,
                velocity,
            } => {
                let idx = (channel & 0x0F) as usize;
                let lsb = self.pending_cc88_lsb[idx].take();
                if velocity == 0 {
                    // Running Status Note Off: discard pending CC88 per CA-031 / architecture §6.2.
                    ResolvedMidiEvent::NoteOff {
                        monotonic_us: event.monotonic_us,
                        channel,
                        pitch,
                        release_velocity_14bit: 0,
                        release_velocity_norm: 0.0,
                    }
                } else {
                    let raw_14bit = combine_velocity_14bit(velocity, lsb);
                    ResolvedMidiEvent::NoteOn {
                        monotonic_us: event.monotonic_us,
                        channel,
                        pitch,
                        velocity_14bit: raw_14bit,
                        velocity_norm: normalize_velocity_14bit(raw_14bit),
                        used_cc88: lsb.is_some(),
                    }
                }
            }
            ParsedMidiMessage::NoteOff {
                channel,
                pitch,
                velocity,
            } => {
                let idx = (channel & 0x0F) as usize;
                let lsb = self.pending_cc88_lsb[idx].take();
                let raw_14bit = if velocity == 0 {
                    0
                } else {
                    combine_velocity_14bit(velocity, lsb)
                };
                ResolvedMidiEvent::NoteOff {
                    monotonic_us: event.monotonic_us,
                    channel,
                    pitch,
                    release_velocity_14bit: raw_14bit,
                    release_velocity_norm: normalize_velocity_14bit(raw_14bit),
                }
            }
            other => ResolvedMidiEvent::PassThrough {
                event,
                message: other,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::midi::CC_SUSTAIN;

    #[test]
    fn cc88_survives_intervening_sustain_pedal_and_clears_after_note_on() {
        let mut sm = Cc88StateMachine::new();

        let latched = sm.process_event(TimestampedMidiEvent::control_change(
            100,
            0,
            CC_HIGH_RES_VELOCITY,
            95,
            0,
            0,
        ));
        assert_eq!(
            latched,
            ResolvedMidiEvent::Cc88PrefixLatched {
                channel: 0,
                lsb: 95,
            }
        );

        // Intervening CC64 sustain pedal must NOT clear pending CC88.
        let pedal = sm.process_event(TimestampedMidiEvent::control_change(
            110, 0, CC_SUSTAIN, 127, 0, 0,
        ));
        assert!(matches!(pedal, ResolvedMidiEvent::PassThrough { .. }));
        assert_eq!(sm.pending_lsb(0), Some(95));

        // NoteOn consumes CC88 and clears it immediately.
        let note = sm.process_event(TimestampedMidiEvent::note_on(120, 0, 60, 100, 0, 0));
        let expected_raw = (100u16 << 7) | 95u16;
        assert_eq!(
            note,
            ResolvedMidiEvent::NoteOn {
                monotonic_us: 120,
                channel: 0,
                pitch: 60,
                velocity_14bit: expected_raw,
                velocity_norm: normalize_velocity_14bit(expected_raw),
                used_cc88: true,
            }
        );
        assert_eq!(sm.pending_lsb(0), None);

        // Subsequent NoteOn without CC88 uses LSB = 0.
        let second = sm.process_event(TimestampedMidiEvent::note_on(200, 0, 64, 100, 0, 0));
        assert_eq!(
            second,
            ResolvedMidiEvent::NoteOn {
                monotonic_us: 200,
                channel: 0,
                pitch: 64,
                velocity_14bit: 100u16 << 7,
                velocity_norm: normalize_velocity_14bit(100u16 << 7),
                used_cc88: false,
            }
        );
    }

    #[test]
    fn running_status_note_off_discards_pending_cc88() {
        let mut sm = Cc88StateMachine::new();
        sm.process_event(TimestampedMidiEvent::control_change(
            10,
            1,
            CC_HIGH_RES_VELOCITY,
            120,
            0,
            0,
        ));
        assert_eq!(sm.pending_lsb(1), Some(120));

        let off = sm.process_event(TimestampedMidiEvent::note_on(20, 1, 60, 0, 0, 0));
        assert_eq!(
            off,
            ResolvedMidiEvent::NoteOff {
                monotonic_us: 20,
                channel: 1,
                pitch: 60,
                release_velocity_14bit: 0,
                release_velocity_norm: 0.0,
            }
        );
        assert_eq!(sm.pending_lsb(1), None);
    }

    #[test]
    fn channels_keep_independent_cc88_prefixes() {
        let mut sm = Cc88StateMachine::new();
        sm.process_event(TimestampedMidiEvent::control_change(
            1,
            0,
            CC_HIGH_RES_VELOCITY,
            10,
            0,
            0,
        ));
        sm.process_event(TimestampedMidiEvent::control_change(
            2,
            2,
            CC_HIGH_RES_VELOCITY,
            77,
            0,
            0,
        ));

        let _ = sm.process_event(TimestampedMidiEvent::note_on(3, 0, 60, 64, 0, 0));
        assert_eq!(sm.pending_lsb(0), None);
        assert_eq!(sm.pending_lsb(2), Some(77));
    }
}
