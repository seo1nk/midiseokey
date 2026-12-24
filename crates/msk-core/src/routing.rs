//! Compile saved keyboard and pedal assignments into per-port MIDI routes.
use crate::{
    CC_HIGH_RES_VELOCITY, CC_SOFT, CC_SOSTENUTO, CC_SUSTAIN, ParsedMidiMessage,
    TimestampedMidiEvent,
    part::{Part, PartId},
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Additional pedal source independent of keyboard assignments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputLayout {
    /// Ordered parts. Index selects the output channel in multi-input mode.
    pub parts: Vec<Part>,
    /// Additional pedal assignments.
    pub pedals: Vec<PedalInput>,
    /// Devices turned off on purpose. Playing one does not add a part.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<String>,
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
            if part.volume > 100 || !(-100..=100).contains(&part.pan) {
                return Err(format!("Invalid volume or pan for {}", part.name));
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

    /// Check completed assignments. Drafts may still have unassigned pedals.
    pub fn validate_saved(&self) -> Result<(), String> {
        self.validate()?;
        let mut devices = HashSet::new();
        let mut targets = HashSet::new();
        for part in &self.parts {
            devices.insert(&part.input.device_id);
            if part.pedal_targets.iter().any(|id| !targets.insert(id)) {
                return Err("Choose only one pedal source per part.".into());
            }
        }
        for pedal in &self.pedals {
            if !devices.insert(&pedal.device_id) {
                return Err(format!("Duplicate pedal device: {}", pedal.device_id));
            }
            if pedal.targets.is_empty() {
                return Err("Choose a destination for each separate pedal.".into());
            }
            if pedal.targets.iter().any(|id| !targets.insert(id)) {
                return Err("Choose only one pedal source per part.".into());
            }
        }
        Ok(())
    }

    fn preserves_channels(&self) -> bool {
        self.parts.len() == 1 && self.pedals.is_empty()
    }

    fn output_parts(&self) -> impl Iterator<Item = Option<&Part>> {
        let preserve = self.preserves_channels();
        (0..16).map(move |channel| self.parts.get(if preserve { 0 } else { channel }))
    }

    /// Linear left and right gains indexed by routed MIDI channel.
    pub fn hardware_mix(&self) -> [[f32; 2]; 16] {
        if self.parts.is_empty() {
            return [[1.0; 2]; 16];
        }
        let solo = self.parts.iter().any(|part| part.solo);
        let mut mix = [[0.0; 2]; 16];
        for (gain, part) in mix.iter_mut().zip(self.output_parts()) {
            let Some(part) = part else { continue };
            if part.muted || (solo && !part.solo) {
                continue;
            }
            let volume = f32::from(part.volume) / 100.0;
            let pan = f32::from(part.pan) / 100.0;
            *gain = [volume * (1.0 - pan.max(0.0)), volume * (1.0 + pan.min(0.0))];
        }
        mix
    }

    fn channel_mask(&self, enabled: impl Fn(&Part) -> bool) -> u16 {
        if self.parts.is_empty() {
            return u16::MAX;
        }
        self.output_parts().enumerate().fold(0, |mask, (i, part)| {
            mask | (u16::from(part.is_some_and(&enabled)) << i)
        })
    }

    /// Routed channels shown on performance displays.
    pub fn visible_channels(&self) -> u16 {
        self.channel_mask(|part| part.visible)
    }

    /// Routed channels enabled for MIDI recording.
    pub fn recorded_channels(&self) -> u16 {
        self.channel_mask(|part| part.record_midi)
    }

    /// Append a separately editable copy and mirror incoming pedal routes.
    pub fn add_layer(&mut self, index: usize) -> Result<(), String> {
        if self.parts.len() >= 16 {
            return Err("At most 16 parts are supported".into());
        }
        self.validate()?;
        let source = self
            .parts
            .get(index)
            .ok_or_else(|| format!("Unknown part index: {index}"))?;
        let mut layer = source.clone();
        let mut suffix = 2;
        loop {
            layer.id = PartId(format!("{}:layer:{suffix}", source.id.0));
            layer.name = format!("{} {suffix}", source.name);
            if !self
                .parts
                .iter()
                .any(|p| p.id == layer.id || p.chain_id == layer.id.0 || p.name == layer.name)
            {
                break;
            }
            suffix += 1;
        }
        layer.chain_id.clone_from(&layer.id.0);
        // Mirror the original's pedal source, never its outgoing sends to other parts.
        let original = source.id.clone();
        layer.pedal_targets.clear();
        if source.pedal_targets.contains(&original) {
            layer.pedal_targets.push(layer.id.clone());
        }
        let keyboard_targets = self
            .parts
            .iter_mut()
            .filter(|p| p.id != original)
            .map(|p| &mut p.pedal_targets);
        let pedal_targets = self.pedals.iter_mut().map(|p| &mut p.targets);
        for targets in keyboard_targets.chain(pedal_targets) {
            if targets.contains(&original) {
                targets.push(layer.id.clone());
            }
        }
        self.parts.push(layer);
        Ok(())
    }

    /// Compile routes off the callback thread. Unassigned ports emit nothing.
    pub fn router(&self, device_id: &str) -> Result<InputRouter, String> {
        self.validate()?;
        let mut channels = Box::new([ChannelRoute::default(); 16]);
        let preserve = self.preserves_channels();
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
        self.same_routes_on(other, u16::MAX)
    }

    /// Compare only the source channels set in `channels`. If they agree,
    /// notes held on those channels survive a change of tables.
    pub fn same_routes_on(&self, other: &Self, channels: u16) -> bool {
        self.channels
            .iter()
            .zip(other.channels.iter())
            .enumerate()
            .filter(|(ch, _)| channels & (1 << ch) != 0)
            .all(|(_, (a, b))| {
                a.notes == b.notes && a.controls == b.controls && a.pedals == b.pedals
            })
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

    #[test]
    fn empty_and_single_part_follow_channel_preservation() -> Result<(), String> {
        let empty = InputLayout::default();
        assert_eq!(empty.hardware_mix(), [[1.0; 2]; 16]);
        assert_eq!(empty.visible_channels(), u16::MAX);
        assert_eq!(empty.recorded_channels(), u16::MAX);
        let mut l = layout();
        l.parts[0].volume = 50;
        l.parts[0].pan = -50;
        l.parts[0].visible = false;
        assert_eq!(l.hardware_mix(), [[0.5, 0.25]; 16]);
        assert_eq!(l.visible_channels(), 0);
        assert_eq!(l.recorded_channels(), u16::MAX);
        l.parts[0].pedal_targets.clear();
        l.pedals.push(PedalInput {
            device_id: "b".into(),
            device_name: "Foot".into(),
            channel: None,
            targets: vec![l.parts[0].id.clone()],
        });
        assert_eq!(l.recorded_channels(), 1);
        assert_eq!(l.hardware_mix()[1], [0.0; 2]);
        l.add_layer(0)?;
        assert!(l.parts.iter().all(|p| p.pedal_targets.is_empty()));
        assert_eq!(l.pedals[0].targets[1], l.parts[1].id);
        Ok(())
    }

    #[test]
    fn layers_mix_independently_of_display_and_recording() -> Result<(), String> {
        let mut l = layout();
        l.parts[0].input.key_range = [24, 54];
        for _ in 0..3 {
            l.add_layer(0)?;
        }
        assert_eq!(l.parts[3].input, l.parts[0].input);
        for p in &l.parts {
            assert_eq!(p.pedal_targets, std::slice::from_ref(&p.id));
        }
        assert_ne!(l.parts[1].chain_id, l.parts[2].chain_id);
        assert_ne!(l.parts[1].name, l.parts[2].name);
        l.parts[0].pan = -100;
        l.parts[1].pan = 100;
        l.parts[0].visible = false;
        l.parts[1].record_midi = false;
        for part in &mut l.parts[..3] {
            part.solo = true;
        }
        l.parts[2].muted = true;
        assert_eq!(
            &l.hardware_mix()[..4],
            &[[1., 0.], [0., 1.], [0., 0.], [0., 0.]]
        );
        assert_eq!(l.visible_channels(), 0b1110);
        assert_eq!(l.recorded_channels(), 0b1101);
        Ok(())
    }

    #[test]
    fn invalid_mix_and_layer_limits_are_rejected() -> Result<(), String> {
        let mut l = layout();
        assert!(l.add_layer(1).is_err());
        l.parts[0].volume = 101;
        assert!(l.validate().is_err());
        l.parts[0].volume = 0;
        for pan in [-101, 101] {
            l.parts[0].pan = pan;
            assert!(l.validate().is_err());
        }
        l.parts[0].pan = 0;
        for _ in 1..16 {
            l.add_layer(0)?;
        }
        l.validate()?;
        let before = l.clone();
        assert!(l.add_layer(0).is_err());
        assert_eq!(l, before);
        Ok(())
    }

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
