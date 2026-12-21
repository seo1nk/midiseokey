//! Separate song display choices from the live input and recording mix.
use super::*;
use msk_midi::PlaybackParts;

fn channels(mask: u16) -> String {
    let mut labels = Vec::new();
    let mut ch = 0;
    while ch < 16 {
        if mask & (1 << ch) != 0 {
            let start = ch + 1;
            while ch < 15 && mask & (1 << (ch + 1)) != 0 {
                ch += 1;
            }
            labels.push(if ch + 1 == start {
                start.to_string()
            } else {
                format!("{start}–{}", ch + 1)
            });
        }
        ch += 1;
    }
    format!("Ch. {}", labels.join(", "))
}

impl ControlWindowView {
    pub(super) fn parts_panel(&self, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let Some((map, _)) = ctrl.song_parts() else {
            return self.mixer_panel(cx);
        };
        let song = self
            .show_song_parts
            .unwrap_or(ctrl.input_layout.parts.is_empty());
        let mut header = row().px_5().gap_2().h(px(40.)).bg(rgb(BG_BAR));
        for (title, file) in [("Live inputs", false), ("MIDI file", true)] {
            header = header.child(pill_btn(title, title, song == file, ACCENT_GOLD).on_click(
                cx.listener(move |v, _, _, cx| {
                    v.part_drag = None;
                    v.show_song_parts = Some(file);
                    cx.notify();
                }),
            ));
        }
        if !song {
            return column().child(header).child(self.mixer_panel(cx));
        }
        let count = map.as_slice().len();
        header = header.child(divider()).child(
            caption(ctrl.loaded_smf_name().to_owned())
                .flex_1()
                .min_w_0()
                .truncate(),
        );
        if count == 0 {
            return column()
                .child(header)
                .child(caption("This file contains no notes.").px_5().py_3());
        }
        header = header
            .child(
                pill_btn(
                    "color-parts",
                    "Color by part",
                    ctrl.visualizer_config().coloring_mode == ColoringMode::Part,
                    ACCENT_GOLD,
                )
                .tooltip(hint(
                    "Use part colors and markers. Choose other color modes in Display.",
                ))
                .on_click(cx.listener(|v, _, _, cx| {
                    v.controller
                        .update(cx, |c, cx| c.set_coloring_mode(ColoringMode::Part, cx))
                })),
            )
            .child(
                pill_btn("show-all-parts", "Show all", false, ACCENT_CYAN).on_click(cx.listener(
                    |v, _, _, cx| {
                        v.controller
                            .update(cx, |c, cx| c.change_song_visibility(None, cx))
                    },
                )),
            );
        let controller = self.controller.clone();
        let config = ctrl.visualizer_config();
        let theme = (config.coloring_mode == ColoringMode::Part).then_some(config.theme_id);
        let list = gpui::uniform_list("song-parts", count, move |range, _, cx| {
            let Some((map, visible)) = controller.read(cx).song_parts() else {
                return Vec::new();
            };
            range
                .filter(|&i| i < visible.len())
                .map(|i| song_row(&controller, map, i, visible[i], theme))
                .collect()
        })
        .w_full()
        .h(px(44. * count.min(4) as f32));
        column().child(header).child(list).child(
            caption("Display changes apply to both windows. Audio and recording stay unchanged.")
                .px_5()
                .py_1(),
        )
    }
}

fn song_row(
    ctrl: &Entity<AppController>,
    map: &PlaybackParts,
    index: usize,
    shown: bool,
    theme: Option<ColorThemeId>,
) -> Div {
    let part = &map.as_slice()[index];
    let shared =
        (0..16).any(|ch| part.channels & (1 << ch) != 0 && map.channel_parts(ch).len() > 1);
    let controller = ctrl.clone();
    row().w_full().px_5().h(px(44.)).gap_3().border_b_1().border_color(rgb(BORDER_SUBTLE))
        .child(caption((index + 1).to_string()).w(px(28.)))
        .when_some(theme, |row, theme| row.child(crate::visualizer::part_swatch(index as u16, theme)))
        .child(div().id(("song-part-name", index)).flex_1().min_w_0().truncate()
            .text_color(rgb(if shown { TEXT_PRIMARY } else { TEXT_MUTED }))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .tooltip(hint(part.name.clone())).child(part.name.clone()))
        .child(caption(format!("Track {}", u32::from(part.track_index) + 1)).w(px(90.)))
        .child(caption(channels(part.channels)).w(px(212.)))
        .child(div().w(px(108.)).when(shared, |d| d.child(
            caption("Shared channel").id(("shared", index)).text_color(rgb(ACCENT_AMBER))
                .tooltip(hint("Pedals and other channel controls also affect parts using the same MIDI channel.")))))
        .child(pill_btn(("show-song-part", index), if shown { "Shown" } else { "Hidden" }, shown, ACCENT_CYAN)
            .w(px(76.)).text_center()
            .tooltip(hint("Show or hide this part in both windows"))
            .on_click(move |_, _, cx| controller.update(cx, |c, cx| c.change_song_visibility(Some(index), cx))))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn channel_labels_use_one_based_inclusive_ranges() {
        assert_eq!(channels(0x8001), "Ch. 1, 16");
        assert_eq!(channels(0b10111), "Ch. 1–3, 5");
        assert_eq!(channels(u16::MAX), "Ch. 1–16");
    }
}
