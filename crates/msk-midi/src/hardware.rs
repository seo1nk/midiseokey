//! Hardware MIDI input wrapper built on `midir` with unified `std::time::Instant` stamping.
//!
//! Instead of trusting platform-dependent MIDI driver timestamps (such as WinMM's `1 ms`
//! quantized clock), every incoming message is stamped immediately upon callback entry using a
//! shared [`MonotonicClock`] anchored to `std::time::Instant`.

use crate::error::MidiError;
use midir::{Ignore, MidiInput, MidiInputConnection};
use msk_core::{EVENT_FLAG_LIVE_INPUT, TimestampedMidiEvent};
use rtrb::Producer;
use std::time::Instant;

/// Application-wide monotonic clock anchor (`std::time::Instant`).
#[derive(Debug, Clone, Copy)]
pub struct MonotonicClock {
    origin: Instant,
}

impl Default for MonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl MonotonicClock {
    /// Captures the current instant as the `0 us` clock origin.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }

    /// Creates a clock anchored at a specific [`Instant`].
    #[inline]
    #[must_use]
    pub const fn from_origin(origin: Instant) -> Self {
        Self { origin }
    }

    /// Returns monotonic microseconds elapsed since this clock's origin.
    #[inline]
    #[must_use]
    pub fn now_us(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    /// Returns the underlying `Instant` origin.
    #[inline]
    #[must_use]
    pub const fn origin(&self) -> Instant {
        self.origin
    }
}

/// Metadata describing an enumerated hardware/virtual MIDI input port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MidiPortInfo {
    /// Zero-based port index as reported by `midir`.
    pub index: usize,
    /// Human-readable OS port name.
    pub name: String,
}

/// Converts a raw `midir` message slice into a [`TimestampedMidiEvent`] stamped with `monotonic_us`.
///
/// Ignores empty payloads and SysEx messages (`0xF0`..=`0xF7`) without heap allocation.
#[inline]
#[must_use]
pub fn stamp_raw_midi_message(
    raw: &[u8],
    monotonic_us: u64,
    port_id: u16,
) -> Option<TimestampedMidiEvent> {
    if raw.is_empty() || raw.len() > 3 {
        return None;
    }
    let status = raw[0];
    // Ignore SysEx / System Common messages while allowing channel voice (0x80..=0xEF)
    // and optional single-byte system real-time messages (0xF8..=0xFF).
    if (0xF0..=0xF7).contains(&status) || status < 0x80 {
        return None;
    }

    let mut bytes = [0_u8; 3];
    for (dst, &src) in bytes.iter_mut().zip(raw.iter()) {
        *dst = src;
    }

    Some(TimestampedMidiEvent::new(
        monotonic_us,
        bytes,
        raw.len() as u8,
        port_id,
        EVENT_FLAG_LIVE_INPUT,
    ))
}

/// Enumerates all currently available MIDI input ports on the system.
pub fn list_input_ports() -> Result<Vec<MidiPortInfo>, MidiError> {
    let mut midi_in = MidiInput::new("midiseokey-enum")
        .map_err(|e| MidiError::MidiInit(e.to_string()))?;
    midi_in.ignore(Ignore::SysexAndTime);

    let ports = midi_in.ports();
    let mut out = Vec::with_capacity(ports.len());
    for (index, port) in ports.iter().enumerate() {
        let name = midi_in
            .port_name(port)
            .unwrap_or_else(|_| format!("Unknown MIDI Input #{index}"));
        out.push(MidiPortInfo { index, name });
    }
    Ok(out)
}

/// Active RAII connection to a hardware/virtual MIDI input port.
///
/// Dropping this handle cleanly closes the underlying `midir` stream.
pub struct HardwareMidiInput {
    _connection: MidiInputConnection<()>,
    port_name: String,
    port_id: u16,
    clock: MonotonicClock,
}

impl HardwareMidiInput {
    /// Connects to the MIDI input port at `port_index` and forwards every stamped
    /// [`TimestampedMidiEvent`] to `on_event` on the MIDI callback thread.
    pub fn connect_by_index_with_callback<F>(
        port_index: usize,
        port_id: u16,
        clock: MonotonicClock,
        mut on_event: F,
    ) -> Result<Self, MidiError>
    where
        F: FnMut(TimestampedMidiEvent) + Send + 'static,
    {
        let mut midi_in = MidiInput::new("midiseokey-in")
            .map_err(|e| MidiError::MidiInit(e.to_string()))?;
        midi_in.ignore(Ignore::SysexAndTime);

        let ports = midi_in.ports();
        let port = ports
            .get(port_index)
            .ok_or_else(|| MidiError::PortNotFound(format!("port index {port_index}")))?;
        let port_name = midi_in
            .port_name(port)
            .unwrap_or_else(|_| format!("MIDI Input #{port_index}"));

        let connection = midi_in
            .connect(
                port,
                "midiseokey-live-input",
                move |_os_timestamp_us, raw_bytes, ()| {
                    // Stamp immediately with shared monotonic Instant clock upon callback entry.
                    let monotonic_us = clock.now_us();
                    if let Some(ev) = stamp_raw_midi_message(raw_bytes, monotonic_us, port_id) {
                        on_event(ev);
                    }
                },
                (),
            )
            .map_err(|e| MidiError::MidiConnect(e.to_string()))?;

        Ok(Self {
            _connection: connection,
            port_name,
            port_id,
            clock,
        })
    }

    /// Connects to the first MIDI input port whose name contains `name_substring`.
    pub fn connect_by_name_with_callback<F>(
        name_substring: &str,
        port_id: u16,
        clock: MonotonicClock,
        on_event: F,
    ) -> Result<Self, MidiError>
    where
        F: FnMut(TimestampedMidiEvent) + Send + 'static,
    {
        let ports = list_input_ports()?;
        let found = ports
            .iter()
            .find(|p| p.name.contains(name_substring))
            .ok_or_else(|| MidiError::PortNotFound(name_substring.to_owned()))?;
        Self::connect_by_index_with_callback(found.index, port_id, clock, on_event)
    }

    /// Connects to `port_index` and pushes stamped events into a wait-free SPSC `rtrb::Producer`.
    ///
    /// If the ring buffer is full, incoming events are dropped rather than blocking the MIDI thread.
    pub fn connect_by_index_to_ring(
        port_index: usize,
        port_id: u16,
        clock: MonotonicClock,
        mut producer: Producer<TimestampedMidiEvent>,
    ) -> Result<Self, MidiError> {
        Self::connect_by_index_with_callback(port_index, port_id, clock, move |ev| {
            let _ = producer.push(ev);
        })
    }

    /// Returns the connected OS port name.
    #[inline]
    #[must_use]
    pub fn port_name(&self) -> &str {
        &self.port_name
    }

    /// Returns the logical `port_id` stamped onto events from this port.
    #[inline]
    #[must_use]
    pub const fn port_id(&self) -> u16 {
        self.port_id
    }

    /// Returns the [`MonotonicClock`] used to timestamp incoming events.
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> MonotonicClock {
        self.clock
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use msk_core::ParsedMidiMessage;

    #[test]
    fn stamp_raw_midi_message_handles_short_messages_and_ignores_sysex() {
        let ev = stamp_raw_midi_message(&[0x90, 60, 100], 42_000, 3);
        assert_eq!(
            ev.map(|e| (e.monotonic_us, e.port_id, e.flags, e.parse())),
            Some((
                42_000,
                3,
                EVENT_FLAG_LIVE_INPUT,
                ParsedMidiMessage::NoteOn {
                    channel: 0,
                    pitch: 60,
                    velocity: 100,
                }
            ))
        );

        // Program Change (2 bytes)
        let pc = stamp_raw_midi_message(&[0xC1, 5], 43_000, 3);
        assert_eq!(
            pc.map(|e| (e.len, e.parse())),
            Some((
                2,
                ParsedMidiMessage::ProgramChange {
                    channel: 1,
                    program: 5,
                }
            ))
        );

        // SysEx and empty messages are ignored cleanly.
        assert!(stamp_raw_midi_message(&[0xF0, 0x7E, 0x7F, 0xF7], 50_000, 0).is_none());
        assert!(stamp_raw_midi_message(&[], 50_000, 0).is_none());
    }

    #[test]
    fn monotonic_clock_is_non_decreasing() {
        let clock = MonotonicClock::new();
        let t0 = clock.now_us();
        let t1 = clock.now_us();
        assert!(t1 >= t0);
    }
}
