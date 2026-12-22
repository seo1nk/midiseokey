//! Playback and recording stay visible independently of the selected dock tab.
use super::icons::*;
use super::*;

fn speed_step(speed: f64, faster: bool) -> Option<f64> {
    let mut speeds = PLAYBACK_SPEED_PRESETS.into_iter();
    if faster {
        speeds.find(|s| *s > speed)
    } else {
        speeds.rfind(|s| *s < speed)
    }
}

impl ControlWindowView {
    pub(super) fn recent_button(&self, cx: &Context<Self>) -> Stateful<Div> {
        action("save-last-two")
            .tooltip(hint(if cfg!(target_os = "macos") {
                "Save up to two minutes of live MIDI · Cmd+S"
            } else {
                "Save up to two minutes of live MIDI · Ctrl+S"
            }))
            .gap_2()
            .child(icon(HISTORY, 16.))
            .child("Save last 2 min")
            .on_click(
                cx.listener(|v, _, _, cx| v.controller.update(cx, AppController::save_recent)),
            )
    }

    pub(super) fn render_top_bar(&self, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let name = ctrl.loaded_smf_name();
        let demo =
            (name == crate::controller::DEMO_NAME).then(|| name.trim_start_matches("Demo: "));
        let mut title = div().flex().flex_col().min_w_0().child(
            div()
                .id("song-title")
                .truncate()
                .tooltip(hint(name.to_owned()))
                .text_size(px(18.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(demo.unwrap_or(name).to_owned()),
        );
        let source =
            if demo.is_some() {
                caption("Demo song").into_any_element()
            } else {
                div()
                    .id("demo")
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .hover(|s| s.text_color(rgb(ACCENT_GOLD)))
                    .on_click(cx.listener(|v, _, _, cx| {
                        v.controller.update(cx, AppController::load_demo_song)
                    }))
                    .child("Load demo song")
                    .into_any_element()
            };
        if ctrl.song_duration_us() > 0 {
            title = title.child(row().gap_3().child(source).child(self.export_link(cx)));
        } else {
            title = title.child(source);
        }
        let song = row()
            .flex_1()
            .min_w_0()
            .gap_4()
            .child(
                action("open-midi")
                    .bg(rgb(BG_BTN))
                    .gap_2()
                    .child(icon(FOLDER, 18.).text_color(rgb(ACCENT_GOLD)))
                    .child(if ctrl.smf_loading() {
                        "Loading…"
                    } else {
                        "Open MIDI…"
                    })
                    .on_click(cx.listener(|v, _, _, cx| v.prompt_for_midi(cx))),
            )
            .child(title);
        let playback = row()
            .gap_2()
            .mx_4()
            .child(
                row()
                    .id("play")
                    .tooltip(hint(if ctrl.playing_requested() {
                        "Pause  ·  Space"
                    } else {
                        "Play  ·  Space"
                    }))
                    .size(px(44.))
                    .justify_center()
                    .rounded_full()
                    .cursor_pointer()
                    .bg(rgb(ACCENT_GOLD))
                    .hover(|s| s.bg(rgb(0xffd990)))
                    .child(
                        icon(
                            if ctrl.playing_requested() {
                                PAUSE
                            } else {
                                PLAY
                            },
                            22.,
                        )
                        .text_color(rgb(BG_APP)),
                    )
                    .on_click(cx.listener(|v, _, _, cx| {
                        v.controller.update(cx, AppController::toggle_play_pause)
                    })),
            )
            .child(
                action("stop")
                    .tooltip(hint("Stop and rewind"))
                    .size(px(36.))
                    .justify_center()
                    .px_0()
                    .child(div().size(px(14.)).rounded_sm().bg(rgb(TEXT_PRIMARY)))
                    .on_click(cx.listener(|v, _, _, cx| {
                        v.controller.update(cx, AppController::stop_playback)
                    })),
            )
            .child(
                row()
                    .gap_2()
                    .min_w(px(150.))
                    .child(
                        div()
                            .text_size(px(20.))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .child(format_time_us(ctrl.current_song_us())),
                    )
                    .child(
                        div()
                            .text_color(rgb(TEXT_MUTED))
                            .child(format!("/  {}", format_time_us(ctrl.song_duration_us()))),
                    ),
            );
        let recording = ctrl.is_recording();
        let record = row()
            .flex_1()
            .justify_end()
            .gap_2()
            .child(
                // Not an action(): GPUI accepts only one hover style per element.
                row()
                    .id("record")
                    .flex_none()
                    .px_3()
                    .h(px(34.))
                    .rounded_md()
                    .cursor_pointer()
                    .gap_2()
                    .bg(rgb(if recording { 0xb53745 } else { 0x35232d }))
                    .hover(move |s| s.bg(rgb(if recording { 0xc7424c } else { 0x4a2b35 })))
                    .child(
                        div()
                            .size(px(10.))
                            .when(!recording, |d| d.rounded_full())
                            .bg(rgb(if recording { TEXT_PRIMARY } else { 0xff6977 })),
                    )
                    .child(if recording {
                        "Stop recording"
                    } else {
                        "Record"
                    })
                    .on_click(cx.listener(|v, _, _, cx| {
                        v.controller.update(cx, AppController::toggle_recording)
                    })),
            )
            .child(self.record_target_button(cx))
            .child(self.recent_button(cx));
        div()
            .flex_none()
            .bg(rgb(BG_BAR))
            .text_size(px(13.))
            .child(
                row()
                    .px_5()
                    .h(px(70.))
                    .child(song)
                    .child(playback)
                    .child(record),
            )
            .child(self.practice_bar(cx))
    }

    fn practice_bar(&self, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let speed = ctrl.playback_speed();
        let (a, b, enabled) = ctrl.ab_loop_state();
        let step = |id: &'static str, label: String, next: Option<f64>| {
            let button = action(id).h(px(27.)).px_2().justify_center().child(label);
            if let Some(next) = next {
                button.on_click(cx.listener(move |v, _, _, cx| {
                    v.controller
                        .update(cx, |c, cx| c.set_playback_speed(next, cx))
                }))
            } else {
                button.text_color(rgb(TEXT_MUTED)).cursor_default()
            }
        };
        let mut practice = row()
            .h(px(46.))
            .px_5()
            .gap_2()
            .bg(rgb(BG_CARD))
            .child(caption("Speed"))
            .child(
                row()
                    .rounded_md()
                    .bg(rgb(BG_APP))
                    .child(step("slower", "−".into(), speed_step(speed, false)))
                    .child(
                        step("tempo", format!("{speed}×"), Some(1.))
                            .tooltip(hint("Reset speed to 1×"))
                            .w(px(56.)),
                    )
                    .child(step("faster", "+".into(), speed_step(speed, true))),
            )
            .child(divider())
            .child(
                action("loop")
                    .tooltip(hint(if a.is_some() && b.is_some() {
                        "Toggle the marked loop"
                    } else {
                        "Loop the middle half of the song. Use Set A and Set B for a custom range."
                    }))
                    .gap_2()
                    .child(icon(LOOP, 17.))
                    .child(if enabled { "Loop on" } else { "Loop" })
                    .when(enabled, |d| d.text_color(rgb(ACCENT_GREEN)))
                    .on_click(cx.listener(|v, _, _, cx| {
                        v.controller.update(cx, AppController::toggle_ab_loop)
                    })),
            )
            .child(
                pill_btn(
                    "loop-a",
                    a.map_or_else(|| "Set A".into(), |us| format!("A  {}", format_time_us(us))),
                    a.is_some(),
                    ACCENT_GOLD,
                )
                .on_click(
                    cx.listener(|v, _, _, cx| v.controller.update(cx, AppController::set_loop_a)),
                ),
            )
            .child(
                pill_btn(
                    "loop-b",
                    b.map_or_else(|| "Set B".into(), |us| format!("B  {}", format_time_us(us))),
                    b.is_some(),
                    ACCENT_GOLD,
                )
                .on_click(
                    cx.listener(|v, _, _, cx| v.controller.update(cx, AppController::set_loop_b)),
                ),
            );
        if a.is_some() || b.is_some() {
            practice = practice.child(action("clear").child("Clear").on_click(
                cx.listener(|v, _, _, cx| v.controller.update(cx, AppController::clear_ab_loop)),
            ));
        }
        practice = practice.child(div().flex_1()).child(caption("Notes"));
        for (label, mode) in [
            ("↑  Rising", FlowMode::Rising),
            ("↓  Falling", FlowMode::Falling),
        ] {
            practice = practice.child(
                pill_btn(
                    label,
                    label,
                    mode == ctrl.visualizer_config().flow_mode,
                    ACCENT_GOLD,
                )
                .on_click(cx.listener(move |v, _, _, cx| {
                    v.controller.update(cx, |c, cx| c.set_flow_mode(mode, cx))
                })),
            );
        }
        practice.child(divider()).child(
            action("focus")
                .gap_2()
                .child(icon(FOCUS, 16.))
                .child("Focus")
                .child(caption("Esc"))
                .on_click(cx.listener(|v, _, _, cx| {
                    v.capture_edit = None;
                    v.controller.update(cx, AppController::toggle_hud_hidden);
                })),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn step_through_speed_presets_without_wrapping() {
        assert_eq!(speed_step(0.25, false), None);
        assert_eq!(speed_step(2., true), None);
        for pair in PLAYBACK_SPEED_PRESETS.windows(2) {
            assert_eq!(speed_step(pair[0], true), Some(pair[1]));
            assert_eq!(speed_step(pair[1], false), Some(pair[0]));
        }
    }
}
