//! Display-only edits. Resolve saved values when input assignments change, never
//! on the audio thread or in either window's per-note projection.
use super::*;
use msk_core::{
    Oklch, Rgba,
    part::{Part, PartId},
};
use msk_scene::{PartStyle, strings::Marker};

#[derive(Clone, Debug)]
pub(crate) enum StyleTarget {
    Live(PartId),
    Song { generation: u64, index: usize },
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum StyleChange {
    Color(Option<u32>),
    Marker(Option<Marker>),
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub(crate) struct Appearance {
    // Preserve the exact sRGB choice independently of gamut mapping on display.
    pub rgb: Option<u32>,
    pub style: PartStyle,
}

pub(crate) fn parse_rgb(text: &str) -> Option<u32> {
    let text = text.trim();
    let hex = text.strip_prefix('#').unwrap_or(text);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

pub(crate) fn marker_name(marker: Marker) -> &'static str {
    match marker {
        Marker::Round => "Round",
        Marker::Square => "Square",
        Marker::Diamond => "Diamond",
    }
}

impl Appearance {
    fn from_part(part: &Part) -> Self {
        let mut result = Self::default();
        result.change(StyleChange::Color(
            part.color.as_deref().and_then(parse_rgb),
        ));
        result.style.marker = [Marker::Round, Marker::Square, Marker::Diamond]
            .into_iter()
            .find(|m| part.marker.as_deref() == Some(marker_name(*m)));
        result
    }

    fn change(&mut self, change: StyleChange) {
        match change {
            StyleChange::Color(rgb) => {
                self.rgb = rgb;
                self.style.color = rgb.map(|value| {
                    let [_, r, g, b] = value.to_be_bytes();
                    Oklch::from_rgba(Rgba::from_rgb_u8(r, g, b))
                });
            }
            StyleChange::Marker(marker) => self.style.marker = marker,
        }
    }

    fn edit_live(part: &mut Part, change: StyleChange) -> Self {
        match change {
            StyleChange::Color(rgb) => part.color = rgb.map(|c| format!("#{c:06X}")),
            StyleChange::Marker(marker) => part.marker = marker.map(|m| marker_name(m).into()),
        }
        Self::from_part(part)
    }
}

pub(crate) struct StyleInfo<'a> {
    pub number: usize,
    pub name: &'a str,
    pub appearance: Appearance,
    pub palette: Option<u16>,
}

impl IndexedSong {
    /// Snapshot the live overrides once when a file opens. Subsequent edits on
    /// either side cannot affect the other, even while playing along.
    pub(super) fn inherit_styles(&mut self, layout: &InputLayout, live: &[Appearance]) {
        for (part, &appearance) in layout.parts.iter().zip(live) {
            if appearance != Appearance::default() {
                for i in self.playback.smf.parts.recorded_indices(&part.id) {
                    self.styles[i] = appearance;
                }
            }
        }
    }
}

impl AppController {
    pub(super) fn refresh_live_styles(&mut self) {
        self.live_styles = self
            .input_layout
            .parts
            .iter()
            .map(Appearance::from_part)
            .collect();
    }

    pub(crate) fn song_target(&self, index: usize) -> StyleTarget {
        StyleTarget::Song {
            generation: self.song_generation,
            index,
        }
    }

    pub(crate) fn style_info(&self, target: &StyleTarget) -> Option<StyleInfo<'_>> {
        let mode = self.visualizer_config.coloring_mode;
        match target {
            StyleTarget::Live(id) => {
                let (i, part) = self
                    .input_layout
                    .parts
                    .iter()
                    .enumerate()
                    .find(|(_, p)| p.id == *id)?;
                let channel =
                    if self.input_layout.parts.len() == 1 && self.input_layout.pedals.is_empty() {
                        part.input.channel.unwrap_or(1).saturating_sub(1)
                    } else {
                        i as u8
                    };
                Some(StyleInfo {
                    number: i + 1,
                    name: &part.name,
                    appearance: self.live_styles[i],
                    palette: mode.palette_index(i as u16, 0, channel),
                })
            }
            StyleTarget::Song { generation, index } if *generation == self.song_generation => {
                let song = self.song.as_ref()?;
                let part = song.playback.smf.parts.as_slice().get(*index)?;
                Some(StyleInfo {
                    number: *index + 1,
                    name: &part.name,
                    appearance: song.styles[*index],
                    palette: mode.palette_index(
                        *index as u16,
                        part.track_index,
                        part.channels.trailing_zeros() as u8,
                    ),
                })
            }
            _ => None,
        }
    }

    pub(crate) fn change_style(
        &mut self,
        target: &StyleTarget,
        change: StyleChange,
        cx: &mut Context<Self>,
    ) {
        match target {
            StyleTarget::Live(id) => {
                let Some((i, part)) = self
                    .input_layout
                    .parts
                    .iter_mut()
                    .enumerate()
                    .find(|(_, p)| p.id == *id)
                else {
                    return;
                };
                self.live_styles[i] = Appearance::edit_live(part, change);
                self.save_inputs();
            }
            StyleTarget::Song { generation, index } if *generation == self.song_generation => {
                let Some(style) = self.song.as_mut().and_then(|s| s.styles.get_mut(*index)) else {
                    return;
                };
                style.change(change);
                let timeline = &mut self.timeline;
                for note in std::iter::once(&mut timeline.local)
                    .chain(&mut timeline.capture)
                    .flat_map(|v| &mut v.notes)
                {
                    if usize::from(note.part_index) == *index {
                        note.style = style.style;
                    }
                }
            }
            _ => return,
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input_preferences;
    use msk_core::part::ensure_keyboard;

    #[test]
    fn hex_colors_are_exact_and_extremes_still_show_velocity() {
        assert_eq!(parse_rgb(" #ffAa01 "), Some(0xFFAA01));
        assert_eq!(parse_rgb("00cafe"), Some(0x00CAFE));
        for invalid in ["", "+12345", "#bad", "12345G", "12345678", "＃fff"] {
            assert_eq!(parse_rgb(invalid), None);
        }
        let theme = msk_core::ColorTheme::ice_cyan();
        for color in [0x000000, 0xffffff] {
            let mut appearance = Appearance::default();
            appearance.change(StyleChange::Color(Some(color)));
            assert_eq!(appearance.rgb, Some(color));
            let lightness = |v| appearance.style.color_at(&theme, None, v).l;
            assert!(lightness(0.1) < lightness(0.5) && lightness(0.5) < lightness(0.9));
        }
    }

    #[test]
    fn live_edits_round_trip_and_reset_separately() -> Result<(), Box<dyn std::error::Error>> {
        let mut layout = InputLayout::default();
        ensure_keyboard(&mut layout.parts, "a", "Piano");
        ensure_keyboard(&mut layout.parts, "b", "Piano");
        let part = &mut layout.parts[1];
        part.marker = Some("future-marker".into());
        let color = Appearance::edit_live(part, StyleChange::Color(Some(0x0066FF)));
        assert!(color.style.marker.is_none());
        assert_eq!(part.marker.as_deref(), Some("future-marker"));
        assert_eq!(part.color.as_deref(), Some("#0066FF"));
        let both = Appearance::edit_live(part, StyleChange::Marker(Some(Marker::Square)));
        assert_eq!(both.style.color, color.style.color);
        assert_eq!(both.style.marker, Some(Marker::Square));
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("midi-inputs.json");
        input_preferences::save(&path, &layout)?;
        let mut restored = input_preferences::load(&path)?.ok_or("no input settings")?;
        restored.parts.reverse();
        assert_eq!(
            Appearance::from_part(&restored.parts[1]),
            Appearance::default()
        );
        let part = &mut restored.parts[0];
        assert_eq!(Appearance::from_part(part), both);
        let marker = Appearance::edit_live(part, StyleChange::Color(None));
        assert_eq!(marker.style.color, None);
        assert_eq!(marker.style.marker, Some(Marker::Square));
        assert_eq!(
            Appearance::edit_live(part, StyleChange::Marker(None)),
            Appearance::default()
        );
        Ok(())
    }

    #[test]
    fn saved_take_matches_the_original_part_after_reordering_and_edits_stay_local()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let mut layout = InputLayout::default();
        ensure_keyboard(&mut layout.parts, "a", "Piano");
        ensure_keyboard(&mut layout.parts, "b", "Piano");
        let (mut recorder, updates) = RecordingWorker::start(None, root.path().to_owned())?;
        recorder.set_input_layout(&layout, 0)?;
        let (mut source, _display) = HardwareMidiFanout::new(|_| {}, recorder.connect(1, 0)?, 16);
        recorder.set_recording_at(true, 0)?;
        source.push(TimestampedMidiEvent::note_on(10, 1, 60, 100, 1, 1));
        source.push(TimestampedMidiEvent::note_off(500_000, 1, 60, 0, 1, 1));
        recorder.set_recording_at(false, 600_000)?;
        recorder.shutdown(610_000)?;
        recorder.completion().recv_blocking()?;
        let path = std::iter::from_fn(|| updates.try_recv().ok())
            .find_map(|update| match update {
                RecordingUpdate::Saved(path) => Some(path),
                _ => None,
            })
            .ok_or("missing take")?;
        let mut song = IndexedSong::open(&path)?;
        layout.parts.reverse();
        layout.parts[0].name = "Renamed".into();
        layout.parts[0].marker = Some("Diamond".into());
        layout.parts[0].color = Some("#AA11CC".into());
        layout.parts[1].marker = Some("Square".into());
        let live: Vec<_> = layout.parts.iter().map(Appearance::from_part).collect();
        song.inherit_styles(&layout, &live);
        let mut notes = Vec::new();
        song.project_notes(0, 100_000, &mut notes);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].style, live[0].style);
        assert_eq!(notes[0].style.marker, Some(Marker::Diamond));
        song.styles[0].change(StyleChange::Marker(None));
        notes.clear();
        song.project_notes(0, 100_000, &mut notes);
        assert_eq!(notes[0].style.marker, None);
        assert_eq!(notes[0].style.color, live[0].style.color);
        assert_eq!(live[0].style.marker, Some(Marker::Diamond));
        assert_eq!(layout.parts[0].marker.as_deref(), Some("Diamond"));
        Ok(())
    }
}
