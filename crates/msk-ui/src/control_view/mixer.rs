//! Session controls for the live keyboard mix. Topology edits live in MIDI inputs.
use super::*;
use crate::controller::PartChange;
use msk_core::part::Part;

const MIDI_RED: u32 = 0xFF899B;
const THUMB: f32 = 12.;

#[derive(Clone, Copy)]
enum Fader {
    Volume,
    Pan,
}

struct Switch {
    label: &'static str,
    tip: &'static str,
    active: bool,
    color: u32,
    change: PartChange,
}

#[derive(Clone, Copy)]
pub(super) struct PartDrag {
    part: usize,
    fader: Fader,
    bounds: Bounds<Pixels>,
}

impl PartDrag {
    fn change(self, x: Pixels) -> PartChange {
        let travel = (f32::from(self.bounds.size.width) - THUMB).max(1.);
        let at = ((f32::from(x - self.bounds.origin.x) - THUMB / 2.) / travel).clamp(0., 1.);
        match self.fader {
            Fader::Volume => PartChange::Volume((at * 100.).round() as u8),
            Fader::Pan => PartChange::Pan((at * 200. - 100.).round() as i8),
        }
    }
}

fn pan_label(pan: i8) -> String {
    match pan {
        0 => "C".into(),
        1.. => format!("R {pan}"),
        _ => format!("L {}", pan.unsigned_abs()),
    }
}

fn strip() -> Div {
    row().w_full().gap_4().px_5()
}

fn part_column() -> Div {
    row().flex_1().min_w_0().gap_3()
}

fn monitor_column() -> Div {
    row().gap_1().w(px(126.)).flex_none()
}

fn output_column() -> Div {
    row()
        .gap_2()
        .w(px(173.))
        .flex_none()
        .border_l_1()
        .border_color(rgb(BORDER_SUBTLE))
        .pl_3()
}

impl ControlWindowView {
    pub(super) fn drag_part_fader(&mut self, event: &gpui::MouseMoveEvent, cx: &mut Context<Self>) {
        if event.pressed_button != Some(MouseButton::Left) {
            self.part_drag = None;
        } else if let Some(drag) = self.part_drag {
            self.controller.update(cx, |ctrl, cx| {
                ctrl.change_part(drag.part, drag.change(event.position.x), cx)
            });
        }
    }

    fn part_fader(
        &self,
        index: usize,
        part: &Part,
        fader: Fader,
        enabled: bool,
        cx: &Context<Self>,
    ) -> Div {
        let (name, value, label, color, reset) = match fader {
            Fader::Volume => (
                "volume",
                f32::from(part.volume) / 100.,
                format!("{}%", part.volume),
                ACCENT_GOLD,
                PartChange::Volume(100),
            ),
            Fader::Pan => (
                "pan",
                (f32::from(part.pan) + 100.) / 200.,
                pan_label(part.pan),
                ACCENT_CYAN,
                PartChange::Pan(0),
            ),
        };
        let start = if matches!(fader, Fader::Pan) { 0.5 } else { 0. };
        let bounds = Rc::new(Cell::new(Bounds::default()));
        let measured = bounds.clone();
        let rail = div()
            .relative()
            .w_full()
            .h(px(4.))
            .bg(rgb(0x394354))
            .rounded_full()
            .when(matches!(fader, Fader::Pan), |d| {
                d.child(
                    div()
                        .absolute()
                        .left(gpui::relative(0.5))
                        .top(px(-3.))
                        .h(px(10.))
                        .w(px(1.))
                        .bg(rgb(TEXT_MUTED)),
                )
            })
            .child(
                div()
                    .absolute()
                    .h_full()
                    .rounded_full()
                    .left(gpui::relative(value.min(start)))
                    .w(gpui::relative((value - start).abs()))
                    .bg(rgb(color)),
            )
            .child(
                div()
                    .absolute()
                    .left(gpui::relative(value))
                    .ml(px(-THUMB / 2.))
                    .top(px(-4.))
                    .size(px(THUMB))
                    .rounded_full()
                    .bg(rgb(TEXT_PRIMARY)),
            );
        let slider = row()
            .id(format!("part-{index}-{name}"))
            .relative()
            .flex_1()
            .h(px(32.))
            .px(px(THUMB / 2.))
            .child(
                canvas(move |b, _, _| measured.set(b), |_, _, _, _| {})
                    .absolute()
                    .inset_0(),
            )
            .child(rail)
            .when(enabled, |d| {
                d.cursor_pointer().on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |v, e: &MouseDownEvent, _, cx| {
                        let drag = PartDrag {
                            part: index,
                            fader,
                            bounds: bounds.get(),
                        };
                        v.part_drag = Some(drag);
                        v.controller.update(cx, |ctrl, cx| {
                            ctrl.change_part(index, drag.change(e.position.x), cx)
                        });
                    }),
                )
            });
        let number = div()
            .id(format!("reset-{index}-{name}"))
            .text_color(rgb(color))
            .text_xs()
            .text_right()
            .w(px(44.))
            .child(label)
            .when(enabled, |d| {
                d.cursor_pointer()
                    .tooltip(hint(format!("Reset {name}")))
                    .on_click(cx.listener(move |v, _, _, cx| {
                        v.controller
                            .update(cx, |ctrl, cx| ctrl.change_part(index, reset, cx))
                    }))
            });
        row()
            .gap_1()
            .child(slider)
            .child(number)
            .when(matches!(fader, Fader::Volume), |d| d.flex_1().min_w_0())
            .when(matches!(fader, Fader::Pan), |d| d.w(px(164.)).flex_none())
    }

    fn part_switch(
        &self,
        index: usize,
        switch: Switch,
        enabled: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let Switch {
            label,
            tip,
            active,
            color,
            change,
        } = switch;
        row()
            .id(format!("part-{index}-{label}"))
            .flex_1()
            .justify_center()
            .h(px(28.))
            .rounded_md()
            .text_xs()
            .font_weight(gpui::FontWeight::MEDIUM)
            .bg(if active {
                rgba(color << 8 | 0x25)
            } else {
                rgba(BG_BTN << 8 | 0xff)
            })
            .text_color(rgb(if active { color } else { TEXT_MUTED }))
            .child(label)
            .when(enabled, |d| {
                d.cursor_pointer()
                    .tooltip(hint(tip))
                    .hover(|s| s.bg(rgb(BG_BTN_HOVER)))
                    .on_click(cx.listener(move |v, _, _, cx| {
                        v.controller
                            .update(cx, |ctrl, cx| ctrl.change_part(index, change, cx))
                    }))
            })
    }

    pub(super) fn mixer_panel(&self, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let layout = &ctrl.input_layout;
        // One part has no instrument apart from the shared one.
        let choosing = layout.parts.len() > 1 && ctrl.audio_settings().is_some();
        let setup_label = if choosing {
            "Inputs…"
        } else {
            "Set up inputs…"
        };
        let setup = pill_btn("mixer-setup", setup_label, false, ACCENT_GOLD)
            .flex_none()
            .on_click(cx.listener(|v, _, _, cx| v.open_assignments(cx)));
        if layout.parts.is_empty() {
            return strip()
                .h(px(108.))
                .child(
                    column()
                        .gap_1()
                        .flex_1()
                        .child("Play and mix your MIDI keyboards")
                        .child(caption(
                            "Connect a keyboard, then assign its first part in MIDI inputs.",
                        )),
                )
                .child(setup);
        }
        // The shared rack mixes keyboards only inside the built-in piano.
        let mixed = matches!(
            ctrl.selected_instrument(),
            InstrumentSelection::BuiltInPiano
        ) || ctrl.monitor_status().is_some_and(|s| s.split);
        let solo = layout.parts.iter().any(|p| p.solo);
        // Preserve room for a keyboard name beside the style button at 960 px.
        let track = || strip().when(choosing, |d| d.gap_2());
        let name = || part_column().when(choosing, |d| d.min_w(px(187.)).gap_2());
        let header = track()
            .h(px(42.))
            .bg(rgb(BG_BAR))
            .child(name().child(caption("Part")).child(setup))
            .when(choosing, |d| {
                d.child(caption("Instrument").w(px(118.)).flex_none())
            })
            .child(monitor_column().child(caption("Monitor")))
            .child(caption("Volume").flex_1().min_w_0())
            .child(caption("Pan").w(px(164.)).flex_none())
            .child(
                output_column()
                    .child(caption("Display").flex_1().text_center())
                    .child(caption("MIDI rec").flex_1().text_center()),
            );
        let unmixed = !mixed
            && layout
                .parts
                .iter()
                .any(|p| ctrl.part_sound(&p.id).is_none());
        let mut tracks = column().w_full();
        for (index, part) in layout.parts.iter().enumerate() {
            let own = ctrl.part_sound(&part.id);
            let enabled = mixed || own.is_some();
            let quiet = part.muted || (solo && !part.solo) || part.volume == 0;
            let monitor = monitor_column()
                .child(self.part_switch(
                    index,
                    Switch {
                        label: "Mute",
                        tip: "Silence this part in what you hear. MIDI recording stays independent.",
                        active: part.muted,
                        color: MIDI_RED,
                        change: PartChange::Mute,
                    },
                    enabled,
                    cx,
                ))
                .child(self.part_switch(
                    index,
                    Switch {
                        label: "Solo",
                        tip: "Listen to the solo group. Mute takes priority.",
                        active: part.solo,
                        color: ACCENT_GOLD,
                        change: PartChange::Solo,
                    },
                    enabled,
                    cx,
                ));
            let targets = output_column()
                .child(self.part_switch(
                    index,
                    Switch {
                        label: if part.visible { "Shown" } else { "Hidden" },
                        tip: "Show keys and bars in both windows",
                        active: part.visible,
                        color: ACCENT_CYAN,
                        change: PartChange::Visible,
                    },
                    true,
                    cx,
                ))
                .child(self.part_switch(
                    index,
                    Switch {
                        label: if part.record_midi { "Armed" } else { "Off" },
                        tip: "Include in MIDI recording and the last two minutes",
                        active: part.record_midi,
                        color: MIDI_RED,
                        change: PartChange::Record,
                    },
                    true,
                    cx,
                ));
            let [lo, hi] = part.input.key_range;
            let range = if [lo, hi] == [0, 127] {
                "Full range".into()
            } else {
                format!("{}–{}", inputs::pitch(lo), inputs::pitch(hi))
            };
            let source = if ctrl.input_activity(&part.input.device_id).is_none() {
                "Offline".into()
            } else if let Some(ch) = part.input.channel {
                format!("Ch {ch}   {range}")
            } else {
                range
            };
            let info = name()
                .child(
                    div()
                        .w(px(20.))
                        .text_color(rgb(if quiet && enabled {
                            TEXT_MUTED
                        } else {
                            ACCENT_GOLD
                        }))
                        .child((index + 1).to_string()),
                )
                .child(
                    column()
                        .min_w_0()
                        .flex_1()
                        .child(
                            div()
                                .id(("part-name", index))
                                .truncate()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .tooltip(hint(format!(
                                    "{}   ·   {}",
                                    part.name, part.input.device_name
                                )))
                                .child(part.name.clone()),
                        )
                        .child(caption(source).truncate()),
                )
                .child(part_style::style_button(
                    cx.entity().downgrade(),
                    ctrl,
                    crate::controller::StyleTarget::Live(part.id.clone()),
                    index,
                ));
            let opacity = if !enabled {
                0.32
            } else if quiet {
                0.5
            } else {
                1.
            };
            tracks = tracks.child(
                track()
                    .h(px(54.))
                    .flex_none()
                    .border_b_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .child(info)
                    .when(choosing, |d| {
                        let id = part.id.clone();
                        let title = match own {
                            None => "Same as Sound".into(),
                            Some(InstrumentSelection::BuiltInPiano) => "Grand Piano".into(),
                            Some(
                                InstrumentSelection::AudioUnit { name, .. }
                                | InstrumentSelection::Vst3 { name, .. },
                            ) => name.clone(),
                        };
                        d.child(
                            pill_btn(
                                ("instrument", index),
                                title.clone(),
                                own.is_some(),
                                ACCENT_GOLD,
                            )
                            .w(px(118.))
                            .flex_none()
                            .truncate()
                            .text_center()
                            .tooltip(hint(format!("{title}. Click to change this part.")))
                            .on_click(cx.listener(
                                move |v, _, _, cx| v.open_instruments(Some(id.clone()), cx),
                            )),
                        )
                    })
                    .child(monitor.opacity(if enabled { 1. } else { 0.32 }))
                    .child(
                        self.part_fader(index, part, Fader::Volume, enabled, cx)
                            .opacity(opacity),
                    )
                    .child(
                        self.part_fader(index, part, Fader::Pan, enabled, cx)
                            .opacity(opacity),
                    )
                    .child(targets),
            );
        }
        column()
            .child(header)
            .when(unmixed, |d| {
                let help = if choosing {
                    "To mix a dimmed part, give it its own instrument or choose Low latency in Sound."
                } else {
                    "Switch to the built-in piano for monitor controls. Display and MIDI recording stay available."
                };
                d.child(caption(help).px_5().py_1())
            })
            .child(div().id("part-strips").max_h(px(162.)).overflow_y_scroll().child(tracks))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pan_and_volume_use_the_full_range_between_thumb_centers() {
        let mut drag = PartDrag {
            part: 0,
            fader: Fader::Pan,
            bounds: Bounds::new(point(px(0.), px(0.)), size(px(112.), px(32.))),
        };
        for (x, value) in [(0., -100), (56., 0), (106., 100), (150., 100)] {
            assert!(matches!(drag.change(px(x)), PartChange::Pan(n) if n==value));
        }
        drag.fader = Fader::Volume;
        assert!(matches!(drag.change(px(56.)), PartChange::Volume(50)));
    }
}
