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

    fn fader(&self, level: SoundLevel, split: bool, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let value = ctrl.sound_level(level);
        let enabled = level == SoundLevel::Piano || ctrl.reverb_enabled();
        let color = if enabled { ACCENT_GOLD } else { TEXT_MUTED };
        let name = match level {
            SoundLevel::Piano if split => "Monitor volume",
            SoundLevel::Reverb if split => "Master reverb",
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
            let count = ctrl.effects(None).map_or(0, |effects| effects.len());
            header = header.child(
                row()
                    .id("effects")
                    .flex_none()
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(ACCENT_GOLD))
                    .hover(|s| s.text_color(rgb(TEXT_PRIMARY)))
                    .tooltip(hint("Add an equalizer or other effects"))
                    .child(if count > 1 {
                        format!("Effects ({count})  ›")
                    } else {
                        "Effects  ›".into()
                    })
                    .on_click(cx.listener(|v, _, _, cx| {
                        v.instrument_part = None;
                        v.select_tab(Tab::Effects, cx);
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
        let monitor = ctrl.monitor_status();
        let own = ctrl.part_sound_count();
        let split = monitor.as_ref().is_some_and(|s| s.split);
        let pending = monitor.as_ref().is_some_and(|s| s.pending);
        let change = row()
            .id("change")
            .gap_1()
            .cursor_pointer()
            .text_xs()
            .text_color(rgb(ACCENT_GOLD))
            .hover(|s| s.text_color(rgb(TEXT_PRIMARY)))
            .child("Change instrument  ›")
            .on_click(cx.listener(|v, _, _, cx| v.open_instruments(None, cx)));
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
                    .when(!pending && !split, |el| el.child(change))
                    .when(split || pending, |el| {
                        el.child(caption(if pending {
                            "Switching monitor…"
                        } else {
                            "Select Direct to change"
                        }))
                    }),
            );
        let mut body = row()
            .w_full()
            .gap_4()
            .child(instrument)
            .child(divider().h(px(56.)));
        // In Low latency the piano fader below sets what the player hears.
        if !split
            && matches!(
                ctrl.selected_instrument(),
                InstrumentSelection::BuiltInPiano
            )
        {
            body = body.child(self.fader(SoundLevel::Piano, false, cx));
        } else {
            let mut details = column()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(caption(ctrl.selected_instrument().display_name()).truncate());
            if let Some(problem) = ctrl.instrument_problem_text(None) {
                details = details
                    .child(caption("Grand Piano plays instead").text_color(rgb(ACCENT_AMBER)))
                    .child(self.problem_row(vec![0], problem, cx));
            }
            if let Some(open) = ctrl.editor_open(None) {
                details = details.child(
                    row().child(
                        pill_btn(
                            "editor",
                            if open { "Close editor" } else { "Open editor" },
                            open,
                            ACCENT_GOLD,
                        )
                        .on_click(cx.listener(|v, _, _, cx| {
                            v.controller
                                .update(cx, |c, cx| c.toggle_editor(None, 0, cx))
                        })),
                    ),
                );
            }
            body = body.child(details);
        }
        let body = body
            .child(divider().h(px(56.)))
            .child(self.fader(SoundLevel::Reverb, split, cx))
            .child(divider().h(px(56.)))
            .child(
                column()
                    .gap_1()
                    .child(row().h(px(26.)).child("Touch response"))
                    .child(self.curve_buttons(false, cx)),
            );
        if ctrl.export_progress().is_some() {
            return column().w_full().gap_2().child(body).child(caption(
                "Exporting. You hear Grand Piano without effects until it is done.",
            ));
        }
        let Some(status) = monitor else {
            return column()
                .w_full()
                .gap_2()
                .child(body)
                .child(self.sound_file_row(cx));
        };
        let mut routing = row().w_full().gap_3().child("Monitor");
        for (label, enabled) in [("Direct", false), ("Low latency", true)] {
            let button = pill_btn(label, label, split == enabled, ACCENT_GOLD);
            routing = routing.child(if pending {
                button.opacity(0.55)
            } else {
                button.on_click(cx.listener(move |v, _, _, cx| {
                    v.controller
                        .update(cx, |c, cx| c.set_split_monitor(enabled, cx));
                }))
            });
        }
        if split {
            let mut paths = column()
                .gap_1()
                .child(caption("You hear Grand Piano without FX"))
                .child(if status.master_alignment_limited {
                    caption("Master muted · delay exceeds alignment limit")
                        .text_color(rgb(ACCENT_GOLD))
                } else {
                    match own {
                        0 => caption(format!("Master · {title} + FX")),
                        1 => caption(format!("Master · {title} + FX and 1 part instrument")),
                        n => caption(format!("Master · {title} + FX and {n} part instruments")),
                    }
                });
            if status.dropped_blocks > 0 {
                paths = paths.child(
                    caption(format!("Master dropped {} blocks", status.dropped_blocks))
                        .text_color(rgb(ACCENT_GOLD)),
                );
            }
            routing = routing.child(paths).child(divider().h(px(44.))).child(
                self.fader(SoundLevel::Piano, true, cx)
                    .when(pending, |el| el.opacity(0.55)),
            );
        } else {
            routing = routing.child(
                column()
                    .gap_1()
                    .child(if own == 0 {
                        caption(format!("You hear the Master · {title} + FX"))
                    } else {
                        caption("You hear each part’s own instrument, and so does Master")
                    })
                    .child(if ctrl.sound_strained() {
                        caption("Your sound is breaking up. Choose Low latency.")
                            .text_color(rgb(ACCENT_AMBER))
                    } else {
                        caption("Low latency plays you Grand Piano, however heavy these are.")
                    }),
            );
        }
        column()
            .w_full()
            .gap_2()
            .child(body)
            .child(routing)
            .child(self.sound_file_row(cx))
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
