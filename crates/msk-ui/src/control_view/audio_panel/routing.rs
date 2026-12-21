//! Independent sends for the player and OBS.
use super::*;
use crate::controller::OutputAction;
use msk_audio::OutputBus;

impl ControlWindowView {
    fn route_action(&mut self, action: OutputAction, cx: &mut Context<Self>) {
        if let Some(panel) = &mut self.audio_panel {
            panel.error = self
                .controller
                .update(cx, |c, cx| c.update_output(action, cx))
                .err();
            cx.notify();
        }
    }

    fn bus_controls(&self, bus: OutputBus, cx: &Context<Self>) -> Div {
        let mut controls = choices().items_center();
        let Some(levels) = self.controller.read(cx).output_levels(bus) else {
            return controls;
        };
        let i = usize::from(bus == OutputBus::Master);
        let [left, right] = levels.peaks;
        let gain = levels.gain_percent;
        let muted = levels.muted;
        controls = controls
            .child(render_stereo_meter(left, right))
            .child(caption("Volume"));
        for (key, text, value) in [
            ("less", "−", gain.saturating_sub(5)),
            ("more", "+", (gain + 5).min(100)),
        ] {
            if key == "more" {
                controls = controls.child(div().w(px(44.)).text_sm().child(format!("{gain}%")));
            }
            controls = controls.child(pill_btn((key, i), text, false, ACCENT_CYAN).on_click(
                cx.listener(move |v, _, _, cx| v.route_action(OutputAction::Gain(bus, value), cx)),
            ));
        }
        controls = controls
            .child(
                pill_btn(
                    ("mute", i),
                    if muted { "Unmute" } else { "Mute" },
                    muted,
                    ACCENT_AMBER,
                )
                .on_click(cx.listener(move |v, _, _, cx| {
                    v.route_action(OutputAction::Mute(bus, !muted), cx)
                })),
            )
            .child(pill_btn(("test", i), "Test", false, ACCENT_CYAN).on_click(
                cx.listener(move |v, _, _, cx| v.route_action(OutputAction::Test(bus), cx)),
            ));
        if levels.failed && bus == OutputBus::Monitor {
            controls = controls.child(
                caption("Output failed. Reconnect and reopen this device.")
                    .text_color(rgb(ACCENT_AMBER)),
            );
        } else if levels.errors > 0 || levels.underruns > 0 {
            controls = controls.child(caption(format!(
                "Errors {} · Underruns {}",
                levels.errors, levels.underruns
            )));
        }
        controls
    }

    pub(super) fn render_routing(&self, panel: &AudioPanel, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let mut card = column()
            .gap_3()
            .w_full()
            .max_w(px(720.))
            .p_5()
            .rounded_xl()
            .bg(rgb(BG_CARD))
            .child(
                row()
                    .justify_between()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("Audio routing"),
                    )
                    .child(
                        pill_btn("back", "Back  ·  Esc", false, ACCENT_CYAN).on_click(cx.listener(
                            |v, _, _, cx| {
                                v.audio_panel = None;
                                cx.notify();
                            },
                        )),
                    ),
            );
        let group = || column().gap_2().rounded_md().bg(rgb(BG_APP)).p_3();
        let settings = pill_btn("monitor-settings", "Audio output", false, ACCENT_CYAN)
            .on_click(cx.listener(|v, _, _, cx| v.open_audio(cx)));
        if let Some(monitor) = ctrl.audio_settings() {
            let selected = ctrl.selected_instrument().display_name();
            let source = if ctrl.monitor_status().is_some_and(|s| s.split) {
                "Grand Piano (dry)".to_owned()
            } else {
                format!("{selected} + FX")
            };
            card = card.child(
                group()
                    .child(row().justify_between().child("Monitor").child(settings))
                    .child(caption(format!(
                        "{source} → {} · {} Hz",
                        monitor.device_name, monitor.sample_rate
                    )))
                    .child(self.bus_controls(OutputBus::Monitor, cx)),
            );
            let active = ctrl.master_device();
            let pending = ctrl.pending_master_device();
            let failed = ctrl
                .output_levels(OutputBus::Master)
                .is_some_and(|s| s.failed);
            let retry = active
                .filter(|_| failed)
                .or_else(|| ctrl.master_error_device());
            let (status, warning) = Self::master_status(ctrl);
            let split = ctrl.monitor_status().filter(|s| s.split);
            let pianos = ctrl.master_piano_count();
            let mix = if split.is_some() && pianos > 0 {
                format!("{selected} + FX and Grand Piano")
            } else {
                format!("{selected} + FX")
            };
            let mut master = group()
                .child(
                    row()
                        .justify_between()
                        .child(
                            div()
                                .child(status)
                                .when(warning, |d| d.text_color(rgb(ACCENT_AMBER))),
                        )
                        .child(
                            pill_btn("refresh-master", "Refresh", false, ACCENT_CYAN)
                                .on_click(cx.listener(|v, _, _, cx| v.open_routing(cx))),
                        ),
                )
                .child(caption(format!(
                    "{mix} → {} · {} Hz",
                    active.unwrap_or("No output"),
                    monitor.sample_rate
                )));
            if let Some(status) = split.filter(|_| pianos > 0) {
                master = master.child(if status.master_alignment_limited {
                    caption("Delay too large. Bypass high-latency FX or switch to Direct.")
                        .text_color(rgb(ACCENT_AMBER))
                } else {
                    caption(format!(
                        "Parts aligned · {:.1} ms plug-in latency",
                        status.master_effective_ms
                    ))
                });
            }
            if let Some(name) = pending {
                master = master
                    .child(caption(format!("Connecting… {name}")).text_color(rgb(ACCENT_CYAN)));
            } else if let Some(error) = ctrl.master_error() {
                master = master.child(caption(error.to_owned()).text_color(rgb(ACCENT_AMBER)));
            }
            if active.is_some() && !failed {
                master = master.child(self.bus_controls(OutputBus::Master, cx));
                if ctrl.master_overloaded() {
                    let drops = ctrl.monitor_status().map_or(0, |s| s.dropped_blocks);
                    let warning = if drops == 0 {
                        "Output gaps detected · Resuming automatically".to_owned()
                    } else {
                        format!(
                            "Audio gaps detected · Auto recovery · Render drops this session {drops}"
                        )
                    };
                    master = master.child(caption(warning).text_color(rgb(ACCENT_AMBER)));
                }
            }
            let mut actions = choices();
            if let Some(name) = retry.filter(|_| pending.is_none()) {
                let name = name.to_owned();
                actions = actions.child(
                    pill_btn("retry-master", "Retry Master", true, ACCENT_AMBER)
                        .tooltip(hint(format!("Reconnect to {name}")))
                        .on_click(cx.listener(move |v, _, _, cx| {
                            v.route_action(OutputAction::Route(Some(name.clone())), cx)
                        })),
                );
            }
            if pending.is_some() || ctrl.master_error().is_some() {
                let label = if pending.is_some() {
                    "Cancel connection"
                } else {
                    "Dismiss"
                };
                actions = actions.child(
                    pill_btn("cancel-master", label, false, ACCENT_CYAN).on_click(cx.listener(
                        |v, _, _, cx| v.route_action(OutputAction::CancelConnection, cx),
                    )),
                );
            }
            if active.is_some() {
                actions = actions.child(
                    pill_btn("disable", "Disable Master", false, ACCENT_AMBER).on_click(
                        cx.listener(|v, _, _, cx| v.route_action(OutputAction::Route(None), cx)),
                    ),
                );
            }
            if active.is_some() || pending.is_some() || retry.is_some() {
                master = master.child(actions);
            }
            let mut picker = choices();
            let mut found = false;
            for (i, d) in panel
                .devices
                .iter()
                .enumerate()
                .filter(|(_, d)| compatible_master(d, &monitor))
            {
                found = true;
                let name = d.name.clone();
                picker = picker.child(
                    pill_btn(
                        ("master", i),
                        name.clone(),
                        panel.selected.as_ref() == Some(&name),
                        ACCENT_CYAN,
                    )
                    .on_click(cx.listener(move |v, _, _, cx| {
                        if let Some(p) = &mut v.audio_panel {
                            p.selected = Some(name.clone());
                            p.error = None;
                            cx.notify();
                        }
                    })),
                );
            }
            if panel.scan.is_some() {
                master = master.child(label("Finding devices…"));
            } else if !found {
                master = master.child(caption(format!(
                    "No separate output at {} Hz. Connect a loopback interface or virtual cable, then refresh.",
                    monitor.sample_rate
                )));
            } else {
                master = master
                    .child(label("Choose a separate output"))
                    .child(picker);
                if let Some(name) = panel.selected.clone().filter(|s| {
                    pending.is_none() && Some(s.as_str()) != active && Some(s.as_str()) != retry
                }) {
                    master = master.child(
                        choices().child(
                            pill_btn(
                                "enable",
                                if active.is_some() {
                                    "Apply device"
                                } else {
                                    "Enable Master"
                                },
                                true,
                                ACCENT_CYAN,
                            )
                            .on_click(cx.listener(
                                move |v, _, _, cx| {
                                    v.route_action(OutputAction::Route(Some(name.clone())), cx)
                                },
                            )),
                        ),
                    );
                }
            }
            card = card
                .child(master)
                .child(column().gap_1()
                    .child("Check before going live")
                    .child(label("In OBS, capture the matching cable or loopback input. Exclude the Monitor device."))
                    .child(label("Test plays a short tone on that output. The Master tone will reach OBS."))
                    .child(label("Master starts off each session.")));
        } else {
            card = card
                .child(label("Start audio to configure routing."))
                .child(choices().child(settings));
        }
        if let Some(err) = &panel.error {
            card = card.child(caption(err.clone()).text_color(rgb(ACCENT_AMBER)));
        }
        div().size_full().child(
            div()
                .id("routing-scroll")
                .size_full()
                .overflow_y_scroll()
                .child(div().flex().justify_center().w_full().p_5().child(card)),
        )
    }
}
