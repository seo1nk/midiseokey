//! Compile saved keyboard and pedal assignments into per-port MIDI routes.
use crate::{
    CC_HIGH_RES_VELOCITY, CC_SOFT, CC_SOSTENUTO, CC_SUSTAIN, ParsedMidiMessage,
    TimestampedMidiEvent,
    part::{Part, PartId},
};
use std::collections::HashSet;

/// Additional pedal source independent of keyboard assignments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PedalInput {
    /// Stable endpoint identifier.
    pub device_id: String,
    /// Last known label.
    pub device_name: String,
    /// One-based channel or all channels.
    pub channel: Option<u8>,
    /// Recipients for sustain, sostenuto and soft pedals.
    pub targets: Vec<PartId>,
}

/// All assignments in one performance.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InputLayout {
    /// Ordered parts. Index selects the output channel in multi-input mode.
    pub parts: Vec<Part>,
    /// Additional pedal assignments.
    pub pedals: Vec<PedalInput>,
}

impl InputLayout {
    /// Check references and MIDI limits before replacing the active layout.
    pub fn validate(&self) -> Result<(), String> {
        if self.parts.len() > 16 {
            return Err("At most 16 parts are supported".into());
        }
        let mut ids = HashSet::new();
        for part in &self.parts {
            if part.id.0.trim().is_empty() || !ids.insert(&part.id) {
                return Err(format!("Invalid or duplicate part ID: {}", part.id.0));
            }
            let [low, high] = part.input.key_range;
            if low > high || high > 127 {
                return Err(format!("Invalid key range for {}", part.name));
            }
        }
        let mut devices = HashSet::new();
        let keyboards = self
            .parts
            .iter()
            .map(|p| (&p.input.device_id, p.input.channel, &p.pedal_targets));
        let pedals = self
            .pedals
            .iter()
            .map(|p| (&p.device_id, p.channel, &p.targets));
        for (device, channel, targets) in keyboards.chain(pedals) {
            devices.insert(device);
            if devices.len() > 16 {
                return Err("At most 16 input devices are supported".into());
            }
            if device.trim().is_empty() || channel.is_some_and(|c| !(1..=16).contains(&c)) {
                return Err(format!("Invalid input device or channel: {device}"));
            }
            let mut seen = HashSet::new();
            for id in targets {
                if !ids.contains(id) || !seen.insert(id) {
                    return Err(format!("Unknown or duplicate pedal target: {}", id.0));
                }
            }
        }
        Ok(())
    }

    /// Compile routes off the callback thread. Unassigned ports emit nothing.
    pub fn router(&self, device_id: &str) -> Result<InputRouter, String> {
        self.validate()?;
        let mut channels = Box::new([ChannelRoute::default(); 16]);
        let preserve = self.parts.len() == 1 && self.pedals.is_empty();
        for (ch, route) in channels.iter_mut().enumerate() {
            let matches = |id: &str, channel: Option<u8>| {
                id == device_id && channel.is_none_or(|c| usize::from(c) == ch + 1)
            };
            let output = |index| 1u16 << if preserve { ch } else { index };
            let targets = |ids: &[PartId]| {
                self.parts
                    .iter()
                    .enumerate()
                    .filter(|(_, part)| ids.contains(&part.id))
                    .fold(0, |mask, (i, _)| mask | output(i))
            };
            for (i, part) in self.parts.iter().enumerate() {
                if matches(&part.input.device_id, part.input.channel) {
                    route.controls |= output(i);
                    route.pedals |= targets(&part.pedal_targets);
                    let [low, high] = part.input.key_range;
                    for pitch in low..=high {
                        route.notes[usize::from(pitch)] |= output(i);
                    }
                }
            }
            for pedal in &self.pedals {
                if matches(&pedal.device_id, pedal.channel) {
                    route.pedals |= targets(&pedal.targets);
                }
            }
        }
        Ok(InputRouter { channels })
    }
}

// Each set bit selects one destination channel, deduplicating shared pedals.
#[derive(Debug, Clone, Copy)]
struct ChannelRoute {
    notes: [u16; 128],
    controls: u16,
    pedals: u16,
    prefix: Option<TimestampedMidiEvent>,
}

impl Default for ChannelRoute {
    fn default() -> Self {
        Self {
            notes: [0; 128],
            controls: 0,
            pedals: 0,
            prefix: None,
        }
    }
}

/// Per-port routing table and independent source-channel CC88 state.
#[derive(Debug)]
pub struct InputRouter {
    channels: Box<[ChannelRoute; 16]>,
}

impl InputRouter {
    /// Compare effective destinations without considering pending velocity prefixes.
    pub fn same_routes(&self, other: &Self) -> bool {
        self.channels
            .iter()
            .zip(other.channels.iter())
            .all(|(a, b)| a.notes == b.notes && a.controls == b.controls && a.pedals == b.pedals)
    }

    /// Emit matching channel messages without allocating or locking.
    pub fn route(
        &mut self,
        mut event: TimestampedMidiEvent,
        mut emit: impl FnMut(TimestampedMidiEvent),
    ) {
        let Some(channel) = event.channel() else {
            return;
        };
        let route = &mut self.channels[usize::from(channel)];
        let mut prefix = None;
        let mut mask = match event.parse() {
            ParsedMidiMessage::ControlChange {
                controller: CC_HIGH_RES_VELOCITY,
                ..
            } => {
                route.prefix = Some(event);
                return;
            }
            ParsedMidiMessage::ControlChange {
                controller: CC_SUSTAIN | CC_SOSTENUTO | CC_SOFT,
                ..
            } => route.pedals,
            ParsedMidiMessage::NoteOn { pitch, .. } | ParsedMidiMessage::NoteOff { pitch, .. } => {
                // Even a filtered note consumes the source channel's prefix.
                prefix = route.prefix.take();
                route.notes[usize::from(pitch)]
            }
            ParsedMidiMessage::PolyPressure { pitch, .. } => route.notes[usize::from(pitch)],
            ParsedMidiMessage::Other { .. } => return,
            _ => route.controls,
        };
        while mask != 0 {
            let output = mask.trailing_zeros() as u8;
            mask &= mask - 1;
            if let Some(mut cc) = prefix {
                cc.bytes[0] = 0xb0 | output;
                cc.monotonic_us = event.monotonic_us;
                emit(cc);
            }
            event.bytes[0] = (event.status() & 0xf0) | output;
            emit(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::part::ensure_keyboard;

    fn layout() -> InputLayout {
        let mut layout = InputLayout::default();
        ensure_keyboard(&mut layout.parts, "a", "Piano");
        layout
    }

    fn send(router: &mut InputRouter, bytes: [u8; 3]) -> Vec<[u8; 3]> {
        let mut out = Vec::new();
        router.route(TimestampedMidiEvent::new(10, bytes, 3, 2, 1), |e| {
            out.push(e.bytes)
        });
        out
    }

    #[test]
    fn split_consumes_prefix_once_and_deduplicates_shared_pedals() -> Result<(), String> {
        let mut layout = layout();
        ensure_keyboard(&mut layout.parts, "b", "Piano");
        layout.parts[1].input.device_id = "a".into();
        layout.parts[0].input.key_range = [1, 59];
        layout.parts[1].input.key_range = [60, 127];
        layout.parts[0].pedal_targets = layout.parts[1].pedal_targets.clone();
        let mut r = layout.router("a")?;
        assert!(send(&mut r, [0xb3, 88, 1]).is_empty());
        assert_eq!(send(&mut r, [0xb3, 64, 90]), [[0xb1, 64, 90]]);
        assert_eq!(send(&mut r, [0x92, 59, 10]), [[0x90, 59, 10]]);
        assert_eq!(
            send(&mut r, [0x93, 60, 10]),
            [[0xb1, 88, 1], [0x91, 60, 10]]
        );
        assert_eq!(send(&mut r, [0x83, 60, 5]), [[0x81, 60, 5]]);
        assert!(send(&mut r, [0xb3, 88, 2]).is_empty());
        assert!(send(&mut r, [0x93, 0, 10]).is_empty());
        assert_eq!(send(&mut r, [0x93, 59, 10]), [[0x90, 59, 10]]);
        assert_eq!(
            send(&mut r, [0xb3, 123, 0]),
            [[0xb0, 123, 0], [0xb1, 123, 0]]
        );
        Ok(())
    }

    #[test]
    fn external_pedal_selects_only_pedal_messages_on_saved_channel() -> Result<(), String> {
        let mut layout = layout();
        let mut single = layout.router("a")?;
        assert_eq!(send(&mut single, [0x95, 60, 80]), [[0x95, 60, 80]]);
        layout.pedals.push(PedalInput {
            device_id: "usb".into(),
            device_name: "Pedal".into(),
            channel: Some(16),
            targets: vec![layout.parts[0].id.clone()],
        });
        assert_eq!(
            send(&mut layout.router("a")?, [0x95, 60, 80]),
            [[0x90, 60, 80]]
        );
        let mut r = layout.router("usb")?;
        assert!(send(&mut r, [0x9f, 60, 80]).is_empty());
        assert!(send(&mut r, [0xbe, 66, 80]).is_empty());
        for cc in [64, 66, 67] {
            assert_eq!(send(&mut r, [0xbf, cc, 80]), [[0xb0, cc, 80]]);
        }
        Ok(())
    }

    #[test]
    fn adding_an_independent_port_keeps_fixed_channel_one_routes() -> Result<(), String> {
        let mut layout = layout();
        layout.parts[0].input.channel = Some(1);
        let mut r = layout.router("a")?;
        send(&mut r, [0xb0, 88, 10]);
        ensure_keyboard(&mut layout.parts, "b", "Piano");
        assert!(r.same_routes(&layout.router("a")?));
        assert!(!r.same_routes(&layout.router("b")?));
        layout.parts[1].input.device_id = "a".into();
        layout.parts[1].input.channel = Some(2);
        let mut split = layout.router("a")?;
        assert!(!r.same_routes(&split));
        assert_eq!(send(&mut split, [0x91, 60, 80]), [[0x91, 60, 80]]);
        assert!(send(&mut split, [0x92, 60, 80]).is_empty());
        Ok(())
    }

    #[test]
    fn invalid_assignments_fail_before_connection() {
        assert!(InputLayout::default().validate().is_ok());
        let mut layout = layout();
        for range in [[90, 40], [0, 128]] {
            layout.parts[0].input.key_range = range;
            assert!(layout.validate().is_err());
        }
        layout.parts[0].input.key_range = [0, 127];
        for channel in [0, 17] {
            layout.parts[0].input.channel = Some(channel);
            assert!(layout.validate().is_err());
        }
        layout.parts[0].input.channel = None;
        layout.parts.push(layout.parts[0].clone());
        assert!(layout.validate().is_err());
        layout.parts.pop();
        layout.parts[0].pedal_targets.push(PartId("missing".into()));
        assert!(layout.validate().is_err());
    }
}
