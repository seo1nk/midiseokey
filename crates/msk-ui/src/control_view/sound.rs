//! The built-in piano is playable and adjustable without opening a plug-in browser.
use super::icons::*;
use super::*;

const THUMB: f32 = 12.0;

fn percent_at(bounds: Bounds<Pixels>, x: Pixels) -> u8 {
    let travel = (f32::from(bounds.size.width) - THUMB).max(1.);
    let offset = f32::from(x - bounds.origin.x) - THUMB / 2.;
    (100. * offset / travel).round().clamp(0., 100.) as u8
}

impl ControlWindowView {
    pub(super) fn drag_level(
        &mut self,
        event: &gpui::MouseMoveEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.drag_part_fader(event, cx);
        if event.pressed_button != Some(MouseButton::Left) {
            self.dragging = None;
        } else if let Some((level, bounds)) = self.dragging {
            self.controller.update(cx, |c, cx| {
                c.set_sound_level(level, percent_at(bounds, event.position.x), cx)
            });
        }
    }

    fn fader(&self, level: SoundLevel, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let value = ctrl.sound_level(level);
        let enabled = level == SoundLevel::Piano || ctrl.reverb_enabled();
        let color = if enabled { ACCENT_GOLD } else { TEXT_MUTED };
        let name = match level {
            SoundLevel::Piano => "Piano volume",
            SoundLevel::Reverb => "Reverb",
        };
        let mut header = row().gap_2().h(px(26.)).child(name);
        if level == SoundLevel::Reverb {
            header = header.child(
                action("reverb-toggle")
                    .h(px(22.))
                    .px_2()
                    .text_xs()
                    .bg(rgb(BG_BTN))
                    .text_color(rgb(if enabled { ACCENT_GREEN } else { TEXT_MUTED }))
                    .child(if enabled { "On" } else { "Off" })
                    .on_click(cx.listener(|v, _, _, cx| {
                        v.controller.update(cx, AppController::toggle_reverb)
                    })),
            );
        }
        let bounds = Rc::new(Cell::new(Bounds::default()));
        let track = bounds.clone();
        let slider = row()
            .id(name)
            .h(px(30.))
            .w_full()
            .relative()
            .px(px(THUMB / 2.))
            .child(
                canvas(move |b, _, _| track.set(b), |_, _, _, _| {})
                    .absolute()
                    .inset_0(),
            )
            .child(
                div()
                    .rounded_full()
                    .bg(rgb(0x394354))
                    .w_full()
                    .h(px(4.))
                    .child(
                        div()
                            .rounded_full()
                            .bg(rgb(color))
                            .h_full()
                            .relative()
                            .w(gpui::relative(f32::from(value) / 100.))
                            .child(
                                div()
                                    .absolute()
                                    .top(px(-4.))
                                    .right(px(-THUMB / 2.))
                                    .size(px(THUMB))
                                    .rounded_full()
                                    .bg(rgb(if enabled { TEXT_PRIMARY } else { TEXT_MUTED })),
                            ),
                    ),
            );
        let slider = if enabled {
            slider.cursor_pointer().on_mouse_down(
                MouseButton::Left,
                cx.listener(move |v, e: &MouseDownEvent, _, cx| {
                    let b = bounds.get();
                    v.dragging = Some((level, b));
                    v.controller.update(cx, |c, cx| {
                        c.set_sound_level(level, percent_at(b, e.position.x), cx)
                    });
                }),
            )
        } else {
            slider.opacity(0.55)
        };
        column()
            .flex_1()
            .gap_1()
            .child(
                header
                    .child(div().flex_1())
                    .child(div().text_color(rgb(color)).child(format!("{value}%"))),
            )
            .child(slider)
    }

    pub(super) fn sound_panel(&self, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let (kind, title, mark) = match ctrl.selected_instrument() {
            InstrumentSelection::BuiltInPiano => ("Built-in", "Grand Piano", GRAND),
            InstrumentSelection::Vst3 { name, .. } => ("VST3", name.as_str(), SOUND),
            InstrumentSelection::AudioUnit { name, .. } => ("Audio Unit", name.as_str(), SOUND),
        };
        let change = row()
            .id("change")
            .gap_1()
            .cursor_pointer()
            .text_xs()
            .text_color(rgb(ACCENT_GOLD))
            .hover(|s| s.text_color(rgb(TEXT_PRIMARY)))
            .child("Change instrument  ›")
            .on_click(cx.listener(|v, _, _, cx| v.select_tab(Tab::Instruments, cx)));
        let instrument = row()
            .gap_3()
            .w(px(224.))
            .child(icon(mark, 62.).text_color(rgb(ACCENT_GOLD)))
            .child(
                column()
                    .min_w_0()
                    .gap_1()
                    .child(caption(kind))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(19.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(title.to_owned()),
                    )
                    .child(change),
            );
        let mut body = row()
            .w_full()
            .gap_4()
            .child(instrument)
            .child(divider().h(px(56.)));
        if matches!(
            ctrl.selected_instrument(),
            InstrumentSelection::BuiltInPiano
        ) {
            body = body.child(self.fader(SoundLevel::Piano, cx));
        } else {
            let mut details = column()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(caption(ctrl.selected_instrument().display_name()).truncate());
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            if let Some(open) = ctrl.vst3_editor_open() {
                details = details.child(
                    row().child(
                        pill_btn(
                            "editor",
                            if open { "Close editor" } else { "Open editor" },
                            open,
                            ACCENT_GOLD,
                        )
                        .on_click(cx.listener(|v, _, _, cx| {
                            v.controller.update(cx, AppController::toggle_vst3_editor)
                        })),
                    ),
                );
            }
            body = body.child(details);
        }
        body.child(divider().h(px(56.)))
            .child(self.fader(SoundLevel::Reverb, cx))
            .child(divider().h(px(56.)))
            .child(
                column()
                    .gap_1()
                    .child(row().h(px(26.)).child("Touch response"))
                    .child(self.curve_buttons(false, cx)),
            )
    }

    pub(super) fn curve_buttons(&self, visual: bool, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let linked = visual
            && ctrl
                .visualizer_config()
                .velocity_curves
                .link_visual_to_audio;
        let active = if visual {
            ctrl.visual_curve_preset()
        } else {
            ctrl.audio_curve_preset()
        };
        let mut buttons = row().gap_1();
        for (label, preset) in [
            ("Soft", VelocityCurvePreset::Soft),
            ("Linear", VelocityCurvePreset::Linear),
            ("Hard", VelocityCurvePreset::Hard),
        ] {
            buttons = buttons.child(
                pill_btn(label, label, !linked && active == preset, ACCENT_GOLD).on_click(
                    cx.listener(move |v, _, _, cx| {
                        v.controller.update(cx, |c, cx| {
                            if visual {
                                c.set_visual_curve_preset(preset, cx);
                            } else {
                                c.set_audio_curve_preset(preset, cx);
                            }
                        })
                    }),
                ),
            );
        }
        if visual {
            buttons = buttons.child(
                pill_btn("link", "Follow touch", linked, ACCENT_GOLD).on_click(cx.listener(
                    |v, _, _, cx| {
                        v.controller
                            .update(cx, AppController::toggle_link_visual_to_audio)
                    },
                )),
            );
        }
        buttons
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fader_tracks_the_thumb_and_clamps_drag_outside_the_rail() {
        let b = Bounds::new(point(px(50.), px(10.)), size(px(112.), px(20.)));
        for (x, value) in [
            (0., 0),
            (56., 0),
            (78., 22),
            (106., 50),
            (156., 100),
            (200., 100),
        ] {
            assert_eq!(percent_at(b, px(x)), value);
        }
    }
}
