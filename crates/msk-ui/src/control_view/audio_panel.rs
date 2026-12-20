//! Audio output settings live only in the control window.
use super::*;
use msk_audio::{AudioOutputDeviceInfo, OutputSettings, list_output_devices};

#[derive(Default)]
pub(super) struct AudioPanel {
    devices: Vec<AudioOutputDeviceInfo>,
    draft: Option<OutputSettings>,
    error: Option<String>,
    applied: bool,
    scan: Option<gpui::Task<()>>,
}

impl AudioPanel {
    fn choose(&mut self, index: usize, preferred_rate: u32, preferred_buffer: u32) {
        let Some(device) = self.devices.get(index) else {
            return;
        };
        let Some(mode) = device
            .modes
            .iter()
            .find(|m| m.sample_rate == preferred_rate)
            .or_else(|| {
                device
                    .modes
                    .iter()
                    .find(|m| m.sample_rate == device.default_sample_rate)
            })
            .or_else(|| device.modes.first())
        else {
            return;
        };
        let buffer_frames = [preferred_buffer, 128, 0]
            .into_iter()
            .find(|b| mode.buffers.contains(b))
            .unwrap_or(0);
        self.draft = Some(OutputSettings {
            device_name: device.name.clone(),
            sample_rate: mode.sample_rate,
            buffer_frames,
        });
        self.error = None;
        self.applied = false;
    }

    fn populate(&mut self, devices: Vec<AudioOutputDeviceInfo>, current: Option<&OutputSettings>) {
        self.devices = devices;
        let Some(index) = current
            .and_then(|s| self.devices.iter().position(|d| d.name == s.device_name))
            .or_else(|| self.devices.iter().position(|d| d.is_default))
            .or_else(|| (!self.devices.is_empty()).then_some(0))
        else {
            self.error = Some("No audio outputs found. Connect an interface and refresh.".into());
            return;
        };
        self.choose(
            index,
            current.map_or(0, |s| s.sample_rate),
            current.map_or(128, |s| s.buffer_frames),
        );
    }
}

impl ControlWindowView {
    pub(super) fn open_audio(&mut self, cx: &mut Context<Self>) {
        self.capture_edit = None;
        self.controller.update(cx, AppController::release_pc_keys);
        let scan = cx.background_spawn(async { list_output_devices() });
        let task = cx.spawn(async move |this, cx| {
            let result = scan.await;
            let _ = this.update(cx, |view, cx| {
                let current = view.controller.read(cx).audio_settings();
                if let Some(panel) = &mut view.audio_panel {
                    panel.scan = None;
                    match result {
                        Ok(devices) => panel.populate(devices, current.as_ref()),
                        Err(err) => panel.error = Some(err.to_string()),
                    }
                    cx.notify();
                }
            });
        });
        self.audio_panel = Some(AudioPanel {
            scan: Some(task),
            ..Default::default()
        });
        cx.notify();
    }

    fn apply_audio(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.audio_panel else {
            return;
        };
        let Some(settings) = &panel.draft else { return };
        panel.applied = false;
        match self
            .controller
            .update(cx, |c, cx| c.apply_audio_settings(settings, cx))
        {
            Ok(()) => {
                panel.applied = true;
                panel.error = crate::audio_preferences::save(settings)
                    .err()
                    .map(|e| format!("Output active, but settings could not be saved ({e})"));
                // Re-read the measured callback size after the first block, even when idle.
                cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(200))
                        .await;
                    let _ = this.update(cx, |_, cx| cx.notify());
                })
                .detach();
            }
            Err(err) => panel.error = Some(format!("Could not switch output. {err}")),
        }
        cx.notify();
    }

    pub(super) fn render_audio(&self, panel: &AudioPanel, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let active = ctrl.audio_settings();
        let t = ctrl.telemetry();
        let current = if active.is_some() {
            format!(
                "{}   ·   {} Hz   ·   {} frames measured   ·   {:.1} ms estimated output latency",
                ctrl.audio_device_name(),
                t.sample_rate,
                t.buffer_frames,
                t.total_output_latency_us() as f64 / 1000.
            )
        } else {
            ctrl.audio_device_name().to_owned()
        };
        let mut card = div()
            .flex()
            .flex_col()
            .gap_3()
            .w_full()
            .max_w(px(720.0))
            .p_5()
            .rounded_xl()
            .bg(rgb(BG_CARD))
            .border_1()
            .border_color(rgb(BORDER_SUBTLE))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("Audio output"),
                    )
                    .child(
                        pill_btn("close-audio", "Back  ·  Esc", false, ACCENT_CYAN).on_click(
                            cx.listener(|view, _, _, cx| {
                                view.audio_panel = None;
                                cx.notify();
                            }),
                        ),
                    ),
            )
            .child(
                div()
                    .bg(rgb(BG_APP))
                    .rounded_md()
                    .p_3()
                    .text_sm()
                    .text_color(rgb(ACCENT_GREEN))
                    .child(current),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(label("Output device"))
                    .child(
                        pill_btn("refresh-output", "Refresh", false, ACCENT_CYAN)
                            .on_click(cx.listener(|view, _, _, cx| view.open_audio(cx))),
                    ),
            );
        if panel.scan.is_some() {
            card = card.child(label("Finding output devices…"));
        }
        if let Some(s) = &panel.draft {
            let mut devices = choices();
            let rate = s.sample_rate;
            let buffer = s.buffer_frames;
            for (i, d) in panel.devices.iter().enumerate() {
                let name = if d.is_default {
                    format!("{}  ·  System default", d.name)
                } else {
                    d.name.clone()
                };
                devices = devices.child(
                    pill_btn(("output", i), name, d.name == s.device_name, ACCENT_CYAN).on_click(
                        cx.listener(move |view, _, _, cx| {
                            if let Some(p) = &mut view.audio_panel {
                                p.choose(i, rate, buffer);
                                cx.notify();
                            }
                        }),
                    ),
                );
            }
            card = card.child(devices);
            if let Some((i, d)) = panel
                .devices
                .iter()
                .enumerate()
                .find(|(_, d)| d.name == s.device_name)
            {
                let mut rates = choices();
                let mut buffers = choices();
                for mode in &d.modes {
                    let r = mode.sample_rate;
                    rates = rates.child(
                        pill_btn(
                            ("rate", r as usize),
                            format!("{} kHz", r as f64 / 1000.),
                            r == rate,
                            ACCENT_CYAN,
                        )
                        .on_click(cx.listener(move |view, _, _, cx| {
                            if let Some(p) = &mut view.audio_panel {
                                p.choose(i, r, buffer);
                                cx.notify();
                            }
                        })),
                    );
                    if r == rate {
                        for &b in &mode.buffers {
                            let text = if b == 0 { "Auto".into() } else { b.to_string() };
                            buffers = buffers.child(
                                pill_btn(("frames", b as usize), text, b == buffer, ACCENT_CYAN)
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        if let Some(p) = &mut view.audio_panel {
                                            p.choose(i, rate, b);
                                            cx.notify();
                                        }
                                    })),
                            );
                        }
                    }
                }
                card = card
                    .child(label("Sample rate"))
                    .child(rates)
                    .child(label("Buffer size (frames)"))
                    .child(buffers);
            }
            let change_rate = active.as_ref().is_some_and(|a| a.sample_rate != rate);
            let reset_plugin = change_rate
                && !matches!(
                    ctrl.selected_instrument(),
                    InstrumentSelection::BuiltInPiano
                );
            let hint = if reset_plugin {
                "Changing rate pauses playback and unloads the plug-in. Unsaved edits will be lost."
            } else if change_rate {
                "Changing rate pauses playback at the current position and resets the piano."
            } else {
                "Smaller buffers reduce latency. Increase the buffer if you hear clicks or dropouts."
            };
            card = card
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(if change_rate {
                            ACCENT_AMBER
                        } else {
                            TEXT_MUTED
                        }))
                        .child(hint),
                )
                .child(
                    div()
                        .flex()
                        .gap_3()
                        .items_center()
                        .child(
                            pill_btn(
                                "apply-audio",
                                if reset_plugin {
                                    "Apply & switch to Piano"
                                } else {
                                    "Apply"
                                },
                                true,
                                if reset_plugin {
                                    ACCENT_AMBER
                                } else {
                                    ACCENT_CYAN
                                },
                            )
                            .on_click(cx.listener(|view, _, _, cx| view.apply_audio(cx))),
                        )
                        .child(label(if panel.applied && panel.error.is_none() {
                            "Applied and saved"
                        } else {
                            "Applied settings are remembered on this computer."
                        })),
                );
        }
        if active.is_some() {
            let testing = ctrl.high_pdc_fx_added();
            card = card.child(
                row()
                    .gap_3()
                    .border_t_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .pt_3()
                    .child(label("Diagnostics"))
                    .child(
                        pill_btn(
                            "latency-test",
                            if testing {
                                "Stop latency test"
                            } else {
                                "Simulate 2048 frames of latency"
                            },
                            testing,
                            ACCENT_AMBER,
                        )
                        .on_click(cx.listener(|v, _, _, cx| {
                            v.controller
                                .update(cx, AppController::toggle_simulated_high_pdc_fx)
                        })),
                    ),
            );
        }
        for message in [panel.error.as_ref(), ctrl.audio_warning.as_ref()]
            .into_iter()
            .flatten()
        {
            card = card.child(
                div()
                    .text_sm()
                    .text_color(rgb(ACCENT_AMBER))
                    .child(message.clone()),
            );
        }
        div().size_full().child(
            div()
                .id("output-scroll")
                .size_full()
                .overflow_y_scroll()
                .child(div().flex().justify_center().w_full().p_5().child(card)),
        )
    }
}

fn choices() -> Div {
    div().flex().flex_wrap().gap_2()
}
fn label(text: &'static str) -> Div {
    div().text_xs().text_color(rgb(TEXT_MUTED)).child(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use msk_audio::OutputMode;
    fn device(name: &str, rate: u32, buffers: Vec<u32>) -> AudioOutputDeviceInfo {
        AudioOutputDeviceInfo {
            name: name.into(),
            is_default: name == "System",
            default_channels: 2,
            default_sample_rate: rate,
            modes: vec![OutputMode {
                sample_rate: rate,
                buffers,
            }],
        }
    }
    #[test]
    fn changing_devices_drops_incompatible_rates_and_fixed_buffers() {
        let mut p = AudioPanel::default();
        let current = OutputSettings {
            device_name: "USB".into(),
            sample_rate: 96_000,
            buffer_frames: 64,
        };
        p.populate(
            vec![
                device("System", 48_000, vec![0]),
                device("USB", 96_000, vec![0, 64]),
            ],
            Some(&current),
        );
        assert_eq!(p.draft.as_ref(), Some(&current));
        p.choose(0, 96_000, 64);
        assert_eq!(
            p.draft,
            Some(OutputSettings {
                device_name: "System".into(),
                sample_rate: 48_000,
                buffer_frames: 0
            })
        );
    }
    #[test]
    fn offline_picker_prefers_system_output_without_applying_it() {
        let mut p = AudioPanel::default();
        p.populate(
            vec![
                device("USB", 44_100, vec![0, 64]),
                device("System", 48_000, vec![0, 128]),
            ],
            None,
        );
        assert_eq!(
            p.draft,
            Some(OutputSettings {
                device_name: "System".into(),
                sample_rate: 48_000,
                buffer_frames: 128
            })
        );
    }
}
