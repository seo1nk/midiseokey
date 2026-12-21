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
}

/// Distances from the keyboard in timeline microseconds. Using time instead of
/// rounded pixels gives identical overlaps in different sized windows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Lane {
    pub pitch: u8,
    // Live layer, computer keyboard, part, optional channel subdivision.
    pub source: (bool, bool, u16, u8),
    pub near: u64,
    pub far: u64,
    pub bar: Option<usize>,
    pub contact: Option<PartContact>,
}

fn priority(a: &PartContact, b: &PartContact) -> std::cmp::Ordering {
    a.pressed
        .cmp(&b.pressed)
        .then_with(|| a.power.total_cmp(&b.power))
}

/// Overlapping intervals, including a tail extending to the keyboard, share
/// the key width. Keep the original physical length of every visible string.
pub(crate) fn separate_parts(
    lanes: &mut [Lane],
    bars: &mut [ProjectedNoteBar],
    contacts: &mut Vec<PartContact>,
) {
    // Ordinary solo playing, including fast repetitions, needs no sorting.
    let mut seen = [None; 128];
    if !lanes.iter().any(|l| {
        seen[l.pitch as usize]
            .replace(l.source)
            .is_some_and(|prev| prev != l.source)
    }) {
        let mut by_pitch: [Option<usize>; 128] = [None; 128];
        for contact in lanes.iter().filter_map(|l| l.contact) {
            let slot = &mut by_pitch[contact.pitch as usize];
            if let Some(index) = *slot {
                if priority(&contact, &contacts[index]).is_gt() {
                    contacts[index] = contact;
                }
            } else {
                *slot = Some(contacts.len());
                contacts.push(contact);
            }
        }
        return;
    }
    lanes.sort_unstable_by_key(|l| (l.pitch, l.near));
    let mut start = 0;
    while start < lanes.len() {
        let mut far = lanes[start].far;
        let mut end = start + 1;
        while end < lanes.len()
            && lanes[end].pitch == lanes[start].pitch
            && (lanes[end].near < far || lanes[end].near == 0)
        {
            far = far.max(lanes[end].far);
            end += 1;
        }
        let group = &mut lanes[start..end];
        group.sort_unstable_by_key(|l| l.source);
        let same = |a: &Lane, b: &Lane| a.source == b.source;
        let count = group.chunk_by(same).count() as f32;
        for (i, part) in group.chunk_by(same).enumerate() {
            let fit = |x: &mut f32, width: &mut f32| {
                *width /= count;
                *x += *width * i as f32;
            };
            for index in part.iter().filter_map(|l| l.bar) {
                let rect = &mut bars[index].rect;
                fit(&mut rect.x, &mut rect.width);
            }
            // Repeated strikes on one part still have just one key contact.
            if let Some(mut contact) = part.iter().filter_map(|l| l.contact).max_by(priority) {
                fit(&mut contact.x, &mut contact.width);
                contacts.push(contact);
            }
        }
        start = end;
    }
}
