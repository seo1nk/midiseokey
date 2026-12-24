//! Hardware MIDI input wrapper built on `midir` with unified `std::time::Instant` stamping.
//!
//! Instead of trusting platform-dependent MIDI driver timestamps (such as WinMM's `1 ms`
//! quantized clock), every incoming message is stamped immediately upon callback entry using a
//! shared [`MonotonicClock`] anchored to `std::time::Instant`.

use crate::error::MidiError;
use crate::{ActiveVoiceBitset, PITCH_BEND_CENTER, recording::RecordingInput};
use midir::{Ignore, MidiInput, MidiInputConnection};
use msk_core::{
    CC_RESET_CONTROLLERS, CC_SOFT, CC_SOSTENUTO, CC_SUSTAIN, EVENT_FLAG_LIVE_INPUT,
    EVENT_FLAG_SYNTHETIC, ParsedMidiMessage, TimestampedMidiEvent,
};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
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
    /// Stable OS endpoint identifier for detecting hot-unplug and reordering.
    pub id: String,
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
    let open = || MidiInput::new("midiseokey-enum").map_err(|e| MidiError::MidiInit(e.to_string()));
    // CoreMIDI retains client objects until process exit. Reuse one for
    // discovery, including when polling for a saved but unplugged device.
    // This lock is never accessed by a MIDI or audio callback.
    #[cfg(target_os = "macos")]
    static ENUMERATOR: std::sync::Mutex<Option<MidiInput>> = std::sync::Mutex::new(None);
    #[cfg(target_os = "macos")]
    let mut client = ENUMERATOR.lock().unwrap_or_else(|err| err.into_inner());
    #[cfg(target_os = "macos")]
    let midi_in = match &*client {
        Some(input) => input,
        None => client.insert(open()?),
    };
    #[cfg(not(target_os = "macos"))]
    let midi_in = &open()?;

    Ok(describe_ports(midi_in, &midi_in.ports()))
}

fn describe_ports(midi_in: &MidiInput, ports: &[midir::MidiInputPort]) -> Vec<MidiPortInfo> {
    let mut out: Vec<_> = ports
        .iter()
        .enumerate()
        .map(|(index, port)| MidiPortInfo {
            index,
            name: midi_in
                .port_name(port)
                .unwrap_or_else(|_| format!("Unknown MIDI Input #{index}")),
            id: port.id(),
        })
        .collect();
    tell_apart(&mut out);
    out
}

/// Windows identifies the device, not the port. A keyboard with several ports
/// can report one ID for all of them. Their names still tell them apart.
fn tell_apart(ports: &mut [MidiPortInfo]) {
    let shared: Vec<bool> = ports
        .iter()
        .map(|port| {
            let twins = || ports.iter().filter(|p| p.id == port.id);
            // CoreMIDI reports zero for an endpoint without an ID.
            !port.id.trim().is_empty()
                && port.id != "0"
                && twins().count() > 1
                && twins().filter(|p| p.name == port.name).count() == 1
        })
        .collect();
    for (port, _) in ports.iter_mut().zip(shared).filter(|(_, shared)| *shared) {
        port.id = format!("{}#{}", port.id, port.name);
    }
}

/// One callback owns all three producers. Audio is supplied by msk-audio to
/// keep its panic generation and overflow policy independent of the other sinks.
pub struct HardwareMidiFanout<A> {
    audio: A,
    recording: RecordingInput,
    visual: Producer<TimestampedMidiEvent>,
    ready: Arc<AtomicBool>,
    overflow: Arc<AtomicBool>,
}

/// Drawing-only receiver. Poll the flag off the callback thread to coalesce wakes.
pub struct VisualMidiReceiver {
    rx: Consumer<TimestampedMidiEvent>,
    ready: Arc<AtomicBool>,
    overflow: Arc<AtomicBool>,
}

impl<A: FnMut(TimestampedMidiEvent)> HardwareMidiFanout<A> {
    /// Allocates the visual ring before installing the callback.
    pub fn new(audio: A, recording: RecordingInput, capacity: usize) -> (Self, VisualMidiReceiver) {
        let (visual, rx) = RingBuffer::new(capacity.max(1));
        let ready = Arc::new(AtomicBool::new(false));
        let overflow = Arc::new(AtomicBool::new(false));
        (
            Self {
                audio,
                recording,
                visual,
                ready: ready.clone(),
                overflow: overflow.clone(),
            },
            VisualMidiReceiver {
                rx,
                ready,
                overflow,
            },
        )
    }

    /// Bounded callback work. A full or stalled consumer never blocks another sink.
    #[inline]
    pub fn push(&mut self, event: TimestampedMidiEvent) {
        (self.audio)(event);
        self.recording.push(event);
        if self.visual.push(event).is_err() {
            self.overflow.store(true, Ordering::Relaxed);
        }
        self.ready.store(true, Ordering::Release);
    }
}

impl VisualMidiReceiver {
    /// Shared non-blocking notification flag for a background wake task.
    pub fn notification(&self) -> Arc<AtomicBool> {
        self.ready.clone()
    }

    /// Drains a bounded snapshot and reports whether a visual event was lost.
    pub fn drain(&mut self, out: &mut Vec<TimestampedMidiEvent>) -> bool {
        self.ready.store(false, Ordering::Release);
        let overflow = self.overflow.swap(false, Ordering::AcqRel);
        for _ in 0..self.rx.slots() {
            if let Ok(event) = self.rx.pop() {
                out.push(event);
            }
        }
        overflow
    }
}

/// Per-input key, pedal and pitch bend state. Each consumer tracks only events it received.
#[derive(Clone)]
pub struct HeldMidi {
    notes: ActiveVoiceBitset,
    pedals: [[u8; 16]; 3],
    bends: [u16; 16],
}

impl Default for HeldMidi {
    fn default() -> Self {
        Self {
            notes: ActiveVoiceBitset::new(),
            pedals: [[0; 16]; 3],
            bends: [PITCH_BEND_CENTER; 16],
        }
    }
}

fn pedal_index(controller: u8) -> Option<usize> {
    match controller {
        CC_SUSTAIN => Some(0),
        CC_SOSTENUTO => Some(1),
        CC_SOFT => Some(2),
        _ => None,
    }
}

impl HeldMidi {
    /// Whether the key is currently down on the specified MIDI channel.
    pub const fn key_down(&self, channel: u8, pitch: u8) -> bool {
        self.notes.is_active(channel, pitch)
    }

    /// Whether sustain has a nonzero value on the specified channel.
    pub const fn sustain_down(&self, channel: u8) -> bool {
        self.pedals[0][(channel & 0x0f) as usize] != 0
    }

    /// Last continuous value for CC64, 66 or 67.
    pub fn pedal_value(&self, channel: u8, controller: u8) -> Option<u8> {
        let index = pedal_index(controller)?;
        Some(self.pedals[index][usize::from(channel & 15)])
    }

    /// Last 14-bit bend value, initially centered.
    pub fn pitch_bend(&self, channel: u8) -> u16 {
        self.bends[usize::from(channel & 15)]
    }

    pub(crate) fn holds_release(&self, event: TimestampedMidiEvent) -> bool {
        match event.parse() {
            ParsedMidiMessage::NoteOff { channel, pitch, .. }
            | ParsedMidiMessage::NoteOn {
                channel,
                pitch,
                velocity: 0,
            } => self.key_down(channel, pitch),
            ParsedMidiMessage::ControlChange {
                channel,
                controller,
                value: 0,
            } => self
                .pedal_value(channel, controller)
                .is_some_and(|v| v != 0),
            _ => false,
        }
    }

    /// Tracks physical keys, including velocity-zero releases and half pedals.
    pub fn apply(&mut self, event: TimestampedMidiEvent) {
        self.notes.apply_event(event);
        match event.parse() {
            ParsedMidiMessage::ControlChange {
                channel,
                controller: CC_RESET_CONTROLLERS,
                ..
            } => {
                for pedal in &mut self.pedals {
                    pedal[usize::from(channel)] = 0;
                }
                self.bends[usize::from(channel)] = PITCH_BEND_CENTER;
            }
            ParsedMidiMessage::ControlChange {
                channel,
                controller,
                value,
            } => {
                if let Some(index) = pedal_index(controller) {
                    self.pedals[index][usize::from(channel)] = value;
                }
            }
            ParsedMidiMessage::PitchBend { channel, value } => {
                self.bends[usize::from(channel)] = value
            }
            _ => {}
        }
    }

    /// Emits releases without allocating, including on the audio thread.
    pub fn release(&mut self, now: u64, port: u16, emit: impl FnMut(TimestampedMidiEvent)) {
        self.release_channels(u16::MAX, now, port, emit);
    }

    /// Releases only channels selected by the mask (bit zero is channel 1).
    pub(crate) fn release_channels(
        &mut self,
        mask: u16,
        now: u64,
        port: u16,
        mut emit: impl FnMut(TimestampedMidiEvent),
    ) {
        let flags = EVENT_FLAG_LIVE_INPUT | EVENT_FLAG_SYNTHETIC;
        for ch in 0..16 {
            if mask & (1 << ch) == 0 {
                continue;
            }
            for (index, cc) in [CC_SUSTAIN, CC_SOSTENUTO, CC_SOFT].into_iter().enumerate() {
                if std::mem::take(&mut self.pedals[index][ch as usize]) != 0 {
                    emit(TimestampedMidiEvent::control_change(
                        now, ch, cc, 0, port, flags,
                    ));
                }
            }
            if self.pitch_bend(ch) != PITCH_BEND_CENTER {
                self.bends[usize::from(ch)] = PITCH_BEND_CENTER;
                emit(TimestampedMidiEvent::pitch_bend(
                    now,
                    ch,
                    PITCH_BEND_CENTER,
                    port,
                    flags,
                ));
            }
            while let Some(pitch) = self.notes.first_pitch(ch) {
                self.notes.note_off(ch, pitch);
                emit(TimestampedMidiEvent::note_off(now, ch, pitch, 0, port, flags));
            }
        }
    }
}

/// Active RAII connection to a hardware/virtual MIDI input port.
///
/// Dropping this handle cleanly closes the underlying `midir` stream.
pub struct HardwareMidiInput {
    _connection: MidiInputConnection<()>,
    endpoint_id: String,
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
        on_event: F,
    ) -> Result<Self, MidiError>
    where
        F: FnMut(TimestampedMidiEvent) + Send + 'static,
    {
        Self::connect(port_index, None, port_id, clock, on_event)
    }

    /// Open the selected endpoint even if another device has moved into its list position.
    pub fn connect_endpoint<F>(
        selected: &MidiPortInfo,
        port_id: u16,
        clock: MonotonicClock,
        on_event: F,
    ) -> Result<Self, MidiError>
    where
        F: FnMut(TimestampedMidiEvent) + Send + 'static,
    {
        Self::connect(selected.index, Some(&selected.id), port_id, clock, on_event)
    }

    fn connect<F>(
        port_index: usize,
        endpoint: Option<&str>,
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
        let port = if let Some(id) = endpoint {
            let known = describe_ports(&midi_in, &ports);
            let mut matches = ports
                .iter()
                .zip(&known)
                .filter(|(_, info)| info.id == id)
                .map(|(port, _)| port);
            let found = matches.next().ok_or_else(|| MidiError::PortNotFound(id.to_owned()))?;
            if id.is_empty() || matches.next().is_some() {
                return Err(MidiError::MidiConnect("Ambiguous MIDI endpoint".into()));
            }
            found
        } else {
            ports.get(port_index)
                .ok_or_else(|| MidiError::PortNotFound(format!("port index {port_index}")))?
        };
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
            endpoint_id: endpoint.map_or_else(|| port.id(), str::to_owned),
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
        Self::connect_endpoint(found, port_id, clock, on_event)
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

    /// OS identifier of the connected endpoint.
    pub fn endpoint_id(&self) -> &str {
        &self.endpoint_id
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
    fn ports_of_one_device_differ_by_name_when_they_share_an_id() {
        let port = |id: &str, name: &str| MidiPortInfo {
            index: 0,
            id: id.into(),
            name: name.into(),
        };
        let mut ports = [
            port("usb-1", "Stage 49"),
            port("usb-1", "MIDIIN2 (Stage 49)"),
            port("usb-2", "Stage"),
            port("usb-3", "Twin"),
            port("usb-3", "Twin"),
            port("0", "Lost A"),
            port("0", "Lost B"),
        ];
        tell_apart(&mut ports);
        let ids = ports.map(|p| p.id);
        assert_eq!(ids[..2], ["usb-1#Stage 49", "usb-1#MIDIIN2 (Stage 49)"]);
        // A saved ID stays valid, and unclear ports stay unclear.
        assert_eq!(ids[2..], ["usb-2", "usb-3", "usb-3", "0", "0"]);
    }

    #[test]
    fn release_selected_channels_preserves_continuous_pedals_and_bends_elsewhere() {
        let mut held = HeldMidi::default();
        for ch in [0, 15] {
            held.apply(TimestampedMidiEvent::note_on(0, ch, 60, 80, 1, 1));
            held.apply(TimestampedMidiEvent::pitch_bend(1, ch, 12000, 1, 1));
            for (cc, value) in [(64, 31), (66, 88), (67, 51)] {
                held.apply(TimestampedMidiEvent::control_change(2, ch, cc, value, 1, 1));
            }
        }
        let mut events = Vec::new();
        held.release_channels(1, 10, 1, |e| events.push(e));
        assert_eq!(events.len(), 5);
        assert!(events.iter().all(|e| e.channel() == Some(0)
            && e.monotonic_us == 10
            && e.flags & EVENT_FLAG_SYNTHETIC != 0));
        assert!(!held.key_down(0, 60));
        assert!(held.key_down(15, 60));
        assert_eq!(held.pitch_bend(0), PITCH_BEND_CENTER);
        assert_eq!(held.pitch_bend(15), 12000);
        for (cc, value) in [(64, 31), (66, 88), (67, 51)] {
            assert_eq!(held.pedal_value(0, cc), Some(0));
            assert_eq!(held.pedal_value(15, cc), Some(value));
        }
        held.apply(TimestampedMidiEvent::control_change(
            11,
            15,
            CC_RESET_CONTROLLERS,
            0,
            1,
            1,
        ));
        events.clear();
        held.release(12, 1, |e| events.push(e));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].bytes, [0x8f, 60, 0]);
    }

    #[test]
    fn unplug_releases_all_three_pedals_only_once() {
        let mut held = HeldMidi::default();
        for controller in [CC_SUSTAIN, CC_SOSTENUTO, CC_SOFT] {
            held.apply(TimestampedMidiEvent::control_change(10, 3, controller, 40, 2, 1));
        }
        let mut releases = Vec::new();
        for _ in 0..2 {
            held.release(50, 2, |event| releases.push(event.bytes));
        }
        assert_eq!(releases, [[0xb3, 64, 0], [0xb3, 66, 0], [0xb3, 67, 0]]);
    }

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
