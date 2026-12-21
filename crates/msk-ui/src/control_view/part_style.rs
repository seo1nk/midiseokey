//! Inline part appearance editor. The performance display stays visible while editing.
use super::*;
use crate::controller::{StyleChange, StyleInfo, StyleTarget, marker_name, parse_rgb};
use crate::visualizer::part_swatch;
use msk_scene::{NoteStyle, strings::Marker};

const PALETTE: [(&str, u32); 8] = [
    ("Gold", 0xEFBE68),
    ("Coral", 0xFF846B),
    ("Rose", 0xF782AB),
    ("Violet", 0xB494FA),
    ("Blue", 0x719CFF),
    ("Cyan", 0x38BDF8),
    ("Mint", 0x5CDEBC),
    ("Pearl", 0xE2E8F0),
];

pub(super) struct Editor {
    pub(super) target: StyleTarget,
    hex: Option<String>,
}

pub(super) fn style_button(
    view: gpui::WeakEntity<ControlWindowView>,
    ctrl: &AppController,
    target: StyleTarget,
    index: usize,
) -> Div {
    let Some(info) = ctrl.style_info(&target) else {
        return div();
    };
    row().flex_none().child(
        row()
            .id(("part-style", index))
            .gap_1()
            .px_2()
            .h(px(28.))
            .rounded_md()
            .bg(rgb(BG_BTN))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(BG_BTN_HOVER)))
            .tooltip(hint("Choose the color and marker for this part"))
            .child(part_swatch(
                info.appearance.style,
                info.palette,
                ctrl.visualizer_config().theme_id,
            ))
            .child(div().text_xs().child("Style"))
            .on_click(move |_, _, cx| {
                let _ = view.update(cx, |v, cx| {
                    v.part_drag = None;
                    v.part_style = Some(Editor {
                        target: target.clone(),
                        hex: None,
                    });
                    cx.notify();
                });
            }),
    )
}

impl ControlWindowView {
    pub(super) fn editing_hex(&self) -> bool {
        self.part_style.as_ref().is_some_and(|e| e.hex.is_some())
    }

    fn apply_style(&mut self, change: StyleChange, cx: &mut Context<Self>) {
        if let Some(editor) = &mut self.part_style {
            if matches!(change, StyleChange::Color(_)) {
                editor.hex = None;
            }
            self.controller
                .update(cx, |c, cx| c.change_style(&editor.target, change, cx));
        }
    }

    fn apply_hex(&mut self, cx: &mut Context<Self>) {
        if let Some(color) = self
            .part_style
            .as_ref()
            .and_then(|e| e.hex.as_deref())
            .and_then(parse_rgb)
        {
            self.apply_style(StyleChange::Color(Some(color)), cx);
        }
    }

    // The hex field borrows the computer keyboard only while it is active.
    pub(super) fn style_key(&mut self, key: &str, secondary: bool, cx: &mut Context<Self>) -> bool {
        let Some(editor) = &mut self.part_style else {
            return false;
        };
        if key == "escape" {
            if editor.hex.take().is_none() {
                self.part_style = None;
            }
            cx.notify();
            return true;
        }
        let Some(text) = &mut editor.hex else {
            return false;
        };
        match key {
            "v" if secondary => {
                if let Some(rgb) = cx
                    .read_from_clipboard()
                    .and_then(|c| c.text())
                    .and_then(|s| parse_rgb(&s))
                {
                    *text = format!("{rgb:06X}");
                }
            }
            "o" | "s" if secondary => return false,
            "enter" | "return" => self.apply_hex(cx),
            "backspace" | "delete" => {
                text.pop();
            }
            k if !secondary
                && k.len() == 1
                && k.as_bytes()[0].is_ascii_hexdigit()
                && text.len() < 6 =>
            {
                text.push(k.as_bytes()[0].to_ascii_uppercase() as char);
            }
            _ => {}
        }
        cx.notify();
        true
    }

    pub(super) fn style_panel(&self, cx: &Context<Self>) -> Option<Div> {
        let editor = self.part_style.as_ref()?;
        let ctrl = self.controller.read(cx);
        let info = ctrl.style_info(&editor.target)?;
        let config = ctrl.visualizer_config();
        let scope = match editor.target {
            StyleTarget::Live(_) if ctrl.input_warning.is_some() => {
                "Live input  ·  Check input settings"
            }
            StyleTarget::Live(_) => "Live input  ·  Saved with input settings",
            StyleTarget::Song { .. } => "MIDI file  ·  Until the next file opens",
        };
        let header = row()
            .bg(rgb(BG_BAR))
            .h(px(44.))
            .px_5()
            .gap_3()
            .child(
                pill_btn("back-parts", "Back to parts", false, TEXT_PRIMARY).on_click(cx.listener(
                    |v, _, _, cx| {
                        v.part_style = None;
                        cx.notify();
                    },
                )),
            )
            .child(divider())
            .child(part_swatch(
                info.appearance.style,
                info.palette,
                config.theme_id,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .truncate()
                    .child(format!("{}   {}", info.number, info.name)),
            )
            .child(caption(scope));
        let mut markers = row().gap_1();
        for (i, choice) in [
            None,
            Some(Marker::Round),
            Some(Marker::Square),
            Some(Marker::Diamond),
        ]
        .into_iter()
        .enumerate()
        {
            let selected = info.appearance.style.marker == choice;
            let mut button = pill_btn(
                ("marker", i),
                choice.map_or("Auto", marker_name),
                selected,
                ACCENT_CYAN,
            );
            if choice.is_some() {
                let mut preview = info.appearance.style;
                preview.marker = choice;
                button = button.flex().items_center().gap_1().child(part_swatch(
                    preview,
                    info.palette,
                    config.theme_id,
                ));
            }
            markers = markers.child(button.on_click(
                cx.listener(move |v, _, _, cx| v.apply_style(StyleChange::Marker(choice), cx)),
            ));
        }
        let marker_heading = row()
            .gap_2()
            .h(px(28.))
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("Marker"),
            )
            .when(config.note_style == NoteStyle::Bars, |r| {
                r.child(
                    pill_btn(
                        "enable-strings",
                        "Switch to Light strings to see markers",
                        false,
                        ACCENT_CYAN,
                    )
                    .on_click(cx.listener(|v, _, _, cx| {
                        v.controller
                            .update(cx, |c, cx| c.set_note_style(NoteStyle::LightStrings, cx))
                    })),
                )
            });
        let body = row()
            .px_5()
            .py_3()
            .gap_5()
            .child(self.color_choices(&info, editor, cx))
            .child(divider().h(px(60.)))
            .child(column().gap_2().child(marker_heading).child(markers));
        Some(column().child(header).child(body)
            .child(caption("Auto follows Display settings. Manual choices stay the same when you switch themes.").px_5().pb_3()))
    }

    fn color_choices(&self, info: &StyleInfo<'_>, editor: &Editor, cx: &Context<Self>) -> Div {
        let selected = info.appearance.rgb;
        let mut colors = row().gap_1().child(
            pill_btn("auto-color", "Auto", selected.is_none(), ACCENT_CYAN)
                .on_click(cx.listener(|v, _, _, cx| v.apply_style(StyleChange::Color(None), cx))),
        );
        for (i, (label, color)) in PALETTE.into_iter().enumerate() {
            colors = colors.child(
                row()
                    .id(("pick-color", i))
                    .size(px(28.))
                    .justify_center()
                    .rounded_full()
                    .border_2()
                    .border_color(rgb(if selected == Some(color) {
                        TEXT_PRIMARY
                    } else {
                        BG_CARD
                    }))
                    .cursor_pointer()
                    .hover(|s| s.border_color(rgb(TEXT_MUTED)))
                    .tooltip(hint(format!("{label}  #{color:06X}")))
                    .child(div().size(px(18.)).rounded_full().bg(rgb(color)))
                    .on_click(cx.listener(move |v, _, _, cx| {
                        v.apply_style(StyleChange::Color(Some(color)), cx)
                    })),
            );
        }
        let mut heading = row()
            .gap_2()
            .h(px(28.))
            .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child("Color"));
        if let Some(text) = &editor.hex {
            let valid = parse_rgb(text).is_some();
            heading = heading
                .child(
                    div()
                        .text_xs()
                        .px_2()
                        .bg(rgb(BG_APP))
                        .text_color(rgb(ACCENT_CYAN))
                        .child(format!("#{text:_<6}")),
                )
                .child(
                    pill_btn("apply-rgb", "Apply", valid, ACCENT_CYAN)
                        .opacity(if valid { 1. } else { 0.45 })
                        .on_click(cx.listener(|v, _, _, cx| v.apply_hex(cx))),
                )
                .child(
                    pill_btn("cancel-rgb", "Cancel", false, TEXT_MUTED).on_click(cx.listener(
                        |v, _, _, cx| {
                            if let Some(e) = &mut v.part_style {
                                e.hex = None;
                            }
                            cx.notify();
                        },
                    )),
                );
        } else {
            heading = heading.child(
                pill_btn(
                    "custom-rgb",
                    selected.map_or_else(|| "Custom…".into(), |c| format!("#{c:06X}")),
                    false,
                    TEXT_PRIMARY,
                )
                .tooltip(hint("Type or paste an RGB hex color"))
                .on_click(cx.listener(|v, _, _, cx| {
                    v.controller.update(cx, AppController::release_pc_keys);
                    if let Some(e) = &mut v.part_style {
                        e.hex = Some(String::new());
                    }
                    cx.notify();
                })),
            );
        }
        column().gap_2().child(heading).child(colors)
    }
}
