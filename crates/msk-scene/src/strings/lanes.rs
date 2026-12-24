//! Assign simultaneous light strings to lanes before either window draws them.
use super::Marker;
use crate::ProjectedNoteBar;
use msk_core::Rgba;

/// One part's contribution at the keyboard edge, including pedal-held tails.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PartContact {
    /// Left edge of the string's lane.
    pub x: f32,
    /// Width of the lane in display points.
    pub width: f32,
    /// Width that the marker is drawn for, equal on black and white keys.
    pub gauge: f32,
    /// MIDI key.
    pub pitch: u8,
    /// Part within its source.
    pub part_index: u16,
    /// Live input rather than file playback.
    pub live: bool,
    /// Computer keyboard within the live layer.
    pub computer: bool,
    /// A physical key is still down. A pedal alone never sets this.
    pub pressed: bool,
    /// Velocity-adjusted string color.
    pub color: Rgba,
    /// Remaining intensity after expression, pedal and decay.
    pub power: f32,
    /// Part marker for a pressed key.
    pub marker: Marker,
    pub(crate) source: Source,
}

/// Who plays a string: live layer, computer keyboard, part, optional channel
/// subdivision.
pub(crate) type Source = (bool, bool, u16, u8);

/// A note on its key. Both times count back from now in real microseconds, so
/// that they compare across windows and between playback and live playing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Lane {
    pub pitch: u8,
    pub source: Source,
    pub struck: f64,
    /// Not reached yet while the key is down.
    pub released: f64,
    pub bar: Option<usize>,
    pub contact: Option<PartContact>,
}

/// A player who follows the song strikes a little before or after it.
const TOGETHER_US: f64 = 100_000.;

impl Lane {
    /// Whether another source holds the key at the strike of `self`.
    fn joins(&self, other: &Self) -> bool {
        let (live, other_live) = (self.source.0, other.source.0);
        if self.pitch != other.pitch || self.source == other.source || (other_live && !live) {
            return false;
        }
        let strike = if live && !other_live {
            self.struck - TOGETHER_US
        } else {
            self.struck
        };
        other.struck >= strike && other.released < self.struck
    }
}

/// Parts that hold the same key share its width.
///
/// The place of a string is settled at its strike by the notes that sound then,
/// and the file never makes way for live playing. A later note or a pedal tail
/// must not change a string that is already on its way.
pub(crate) fn separate_parts(
    lanes: &[Lane],
    bars: &mut [ProjectedNoteBar],
    contacts: &mut Vec<PartContact>,
) {
    // Ordinary solo playing, including fast repetitions, compares nothing.
    let mut seen = [None; 128];
    let mut shared = 0_u128;
    for lane in lanes {
        let last = seen[usize::from(lane.pitch)].replace(lane.source);
        if last.is_some_and(|last| last != lane.source) {
            shared |= 1 << lane.pitch;
        }
    }
    let mut owners = [None::<usize>; 128];
    for lane in lanes {
        if lane.bar.is_none() && lane.contact.is_none() {
            continue;
        }
        let mut contact = lane.contact;
        if shared & (1 << lane.pitch) != 0 {
            // Parts of the same layer, and parts of the song beside live ones.
            let (mut before, mut count, mut song) = (0, 1, 0);
            for (n, other) in lanes.iter().enumerate() {
                let counted = |old: &Lane| old.source == other.source && lane.joins(old);
                if !lane.joins(other) || lanes[..n].iter().any(counted) {
                    continue;
                }
                if other.source.0 == lane.source.0 {
                    count += 1;
                    before += usize::from(other.source < lane.source);
                } else {
                    song += 1;
                }
            }
            let fit = |x: &mut f32, width: &mut f32, gauge: &mut f32| {
                // The song keeps its place, so live parts share the last lane.
                let lane = *width / (song + 1) as f32;
                *width = lane / count as f32;
                *gauge /= ((song + 1) * count) as f32;
                *x += lane * song as f32 + *width * before as f32;
            };
            if let Some(index) = lane.bar {
                let ProjectedNoteBar { rect, trace, .. } = &mut bars[index];
                if let Some(trace) = trace {
                    fit(&mut rect.x, &mut rect.width, &mut trace.gauge);
                }
            }
            if let Some(contact) = &mut contact {
                fit(&mut contact.x, &mut contact.width, &mut contact.gauge);
            }
        }
        // Repeated strikes on one part still have just one key contact.
        let Some(contact) = contact else {
            continue;
        };
        let owner = if shared & (1 << lane.pitch) == 0 {
            owners[usize::from(lane.pitch)]
        } else {
            contacts
                .iter()
                .position(|c| (c.pitch, c.source) == (contact.pitch, contact.source))
        };
        if let Some(index) = owner {
            if priority(&contact, &contacts[index]).is_gt() {
                contacts[index] = contact;
            }
        } else {
            owners[usize::from(lane.pitch)] = Some(contacts.len());
            contacts.push(contact);
        }
    }
    // A pressed key shows above the tail of the part that held it before.
    if shared != 0 {
        contacts.sort_unstable_by_key(|c| (c.pitch, c.pressed, c.source));
    }
}

fn priority(a: &PartContact, b: &PartContact) -> std::cmp::Ordering {
    a.pressed
        .cmp(&b.pressed)
        .then_with(|| a.power.total_cmp(&b.power))
}
