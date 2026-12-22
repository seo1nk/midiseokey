//! Keys and pedals that a plug-in believes are down. Stopping its processing
//! does not release them in every product.
use crate::processor::{PluginEventKind, SampleAccurateEvent};

/// Sustain, sostenuto and hold 2, which keep a released key sounding.
const PEDALS: [u8; 3] = [64, 66, 69];

/// The most releases that can ever be due.
pub(crate) const RELEASE_CAPACITY: usize = 16 * (128 + PEDALS.len());

#[derive(Default)]
pub(crate) struct HeldKeys {
    keys: [u128; 16],
    pedals: [u8; 16],
}

impl HeldKeys {
    pub(crate) fn track(&mut self, event: &SampleAccurateEvent) {
        match event.kind {
            PluginEventKind::NoteOn { channel, pitch, .. } => {
                self.keys[usize::from(channel & 15)] |= 1 << (pitch & 127);
            }
            PluginEventKind::NoteOff { channel, pitch, .. } => {
                self.keys[usize::from(channel & 15)] &= !(1 << (pitch & 127));
            }
            PluginEventKind::ControlChange {
                channel,
                controller,
                value,
            } => {
                if let Some(pedal) = PEDALS.iter().position(|&cc| cc == controller) {
                    let down = &mut self.pedals[usize::from(channel & 15)];
                    *down = *down & !(1 << pedal) | u8::from(value > 0) << pedal;
                }
            }
            _ => {}
        }
    }

    /// What lets go of everything, for the start of a block.
    pub(crate) fn releases(&self) -> impl Iterator<Item = SampleAccurateEvent> + '_ {
        (0..16u8).flat_map(move |channel| {
            let pedals = self.pedals[usize::from(channel)];
            let keys = self.keys[usize::from(channel)];
            let pedals = PEDALS
                .into_iter()
                .enumerate()
                .filter(move |(bit, _)| pedals >> bit & 1 == 1)
                .map(move |(_, cc)| SampleAccurateEvent::control_change(0, channel, cc, 0));
            let keys = (0..128u8)
                .filter(move |pitch| keys >> pitch & 1 == 1)
                .map(move |pitch| SampleAccurateEvent::note_off(0, channel, pitch, 0.));
            pedals.chain(keys)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_exactly_what_is_still_down() {
        let mut held = HeldKeys::default();
        for event in [
            SampleAccurateEvent::note_on(0, 0, 60, 0.5),
            SampleAccurateEvent::note_on(0, 0, 127, 0.5),
            SampleAccurateEvent::note_on(3, 15, 60, 0.5),
            SampleAccurateEvent::control_change(0, 0, 64, 127),
            SampleAccurateEvent::control_change(0, 0, 66, 127),
            SampleAccurateEvent::control_change(0, 0, 1, 127),
            SampleAccurateEvent::note_off(5, 0, 60, 0.5),
            SampleAccurateEvent::control_change(5, 0, 66, 0),
        ] {
            held.track(&event);
        }
        let expected = [
            SampleAccurateEvent::control_change(0, 0, 64, 0),
            SampleAccurateEvent::note_off(0, 0, 127, 0.),
            SampleAccurateEvent::note_off(0, 15, 60, 0.),
        ];
        assert!(held.releases().eq(expected));

        for channel in 0..16 {
            for pitch in 0..128 {
                held.track(&SampleAccurateEvent::note_on(0, channel, pitch, 0.5));
            }
            for pedal in PEDALS {
                held.track(&SampleAccurateEvent::control_change(0, channel, pedal, 1));
            }
        }
        assert_eq!(held.releases().count(), RELEASE_CAPACITY);
    }
}
