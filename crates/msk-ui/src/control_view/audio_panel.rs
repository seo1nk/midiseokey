//! Audio output settings live only in the control window.
use super::*;
mod routing;
use msk_audio::{
    AudioOutputDeviceInfo, AudioTelemetrySnapshot, OutputSettings, list_output_devices,
};

#[derive(Default)]
pub(super) struct AudioPanel {
    routing: bool,
    selected: Option<String>,
    devices: Vec<AudioOutputDeviceInfo>,
    draft: Option<OutputSettings>,
    error: Option<String>,
    applied: bool,
    scan: Option<gpui::Task<()>>,
    _monitor: Option<gpui::Task<()>>,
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
        self.open_outputs(false, cx);
    }

    pub(super) fn open_routing(&mut self, cx: &mut Context<Self>) {
        self.open_outputs(true, cx);
    }

    fn open_outputs(&mut self, routing: bool, cx: &mut Context<Self>) {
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
                        Ok(devices) if routing => panel.devices = devices,
                        Ok(devices) => panel.populate(devices, current.as_ref()),
                        Err(err) => panel.error = Some(err.to_string()),
                    }
                    cx.notify();
                }
            });
        });
        // Only routing needs live meters. Device settings poll slower diagnostics.
        let monitor = cx.spawn(async move |this, cx| {
            let mut previous = None;
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(if routing {
                        66
                    } else {
                        500
                    }))
                    .await;
                if this
                    .update(cx, |view, cx| {
                        if routing {
                            cx.notify();
                            return;
                        }
                        let t = view.controller.read(cx).telemetry();
                        let values = (
                            t.has_measured_buffer,
                            t.buffer_frames,
                            t.raw_pdc_samples,
                            t.instrument_pdc_samples,
                            t.effective_pdc_samples,
                            t.deadline_miss_count,
                            t.event_drop_count,
                            t.overflow_count,
                        );
                        if previous.replace(values) != Some(values) {
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        self.audio_panel = Some(AudioPanel {
            routing,
            scan: Some(task),
            _monitor: Some(monitor),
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
            }
            Err(err) => panel.error = Some(format!("Could not switch output. {err}")),
        }
        cx.notify();
    }

    pub(super) fn render_audio(&self, panel: &AudioPanel, cx: &Context<Self>) -> Div {
        if panel.routing {
            return self.render_routing(panel, cx);
        }
        let ctrl = self.controller.read(cx);
        let active = ctrl.audio_settings();
        let current = match active.as_ref() {
            Some(settings) => {
                output_readout(settings, ctrl.telemetry(), ctrl.driver_latency_known())
            }
            None => div()
                .text_color(rgb(ACCENT_AMBER))
                .child(ctrl.audio_device_name().to_owned()),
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
                    .text_color(rgb(TEXT_PRIMARY))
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

pub(super) fn estimated_latency(t: AudioTelemetrySnapshot, driver_known: bool) -> String {
    if t.has_measured_buffer && t.sample_rate != 0 && driver_known {
        format!("{:.1} ms", t.total_output_latency_us() as f64 / 1000.)
    } else {
        "Unknown".into()
    }
}

fn buffer_readout(requested: u32, t: AudioTelemetrySnapshot) -> String {
    let request = if requested == 0 {
        "Auto".into()
    } else {
        requested.to_string()
    };
    let measured = if t.has_measured_buffer {
        t.buffer_frames.to_string()
    } else {
        "Unknown".into()
    };
    format!("Buffer (frames)   {request} requested   ·   {measured} measured")
}

fn output_readout(settings: &OutputSettings, t: AudioTelemetrySnapshot, driver_known: bool) -> Div {
    let estimate = estimated_latency(t, driver_known);
    let frames = |n: u32, known: bool| {
        if known {
            n.to_string()
        } else {
            "Unknown".into()
        }
    };
    let driver = frames(t.driver_out_latency_frames, driver_known);
    let instrument = frames(t.instrument_pdc_samples, t.has_measured_buffer);
    let fx = frames(
        t.raw_pdc_samples.saturating_sub(t.instrument_pdc_samples),
        t.has_measured_buffer,
    );
    let bypass = if t.has_measured_buffer && t.raw_pdc_samples > t.effective_pdc_samples {
        " (bypassed)"
    } else {
        ""
    };
    let count = |label, value| {
        div()
            .text_color(rgb(if value > 0 { ACCENT_AMBER } else { TEXT_MUTED }))
            .child(format!("{label}  {value}"))
    };
    column().gap_1()
        .child(row().gap_3().justify_between()
            .child(div().flex_1().min_w_0().truncate().text_color(rgb(ACCENT_GREEN))
                .child(format!("{}   ·   {} Hz", settings.device_name, t.sample_rate)))
            .child(format!("Estimated output   {estimate}")))
        .child(buffer_readout(settings.buffer_frames, t))
        .child(format!("Reported delay (frames)   Driver {driver}   ·   Instrument {instrument}   ·   FX {fx}{bypass}"))
        .child(row().flex_wrap().gap_3().text_xs()
            .child(label("This session"))
            .child(count("Late callbacks", t.deadline_miss_count))
            .child(count("Dropped MIDI events", t.event_drop_count))
            .child(count("Stream errors", t.overflow_count)))
}

fn choices() -> Div {
    div().flex().flex_wrap().gap_2()
}
fn label(text: &'static str) -> Div {
    div().text_xs().text_color(rgb(TEXT_MUTED)).child(text)
}

fn compatible_master(device: &AudioOutputDeviceInfo, monitor: &OutputSettings) -> bool {
    device.name != monitor.device_name
        && device
            .modes
            .iter()
            .any(|mode| mode.sample_rate == monitor.sample_rate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use msk_audio::OutputMode;
    #[test]
    fn estimates_require_a_measured_buffer_and_known_driver_delay() {
        let mut t = msk_audio::AudioTelemetry::new(48_000, 128).snapshot();
        assert_eq!(estimated_latency(t, true), "Unknown");
        assert!(buffer_readout(128, t).contains("Unknown measured"));
        t.has_measured_buffer = true;
        t.buffer_frames = 144;
        assert_eq!(estimated_latency(t, false), "Unknown");
        assert_eq!(estimated_latency(t, true), "3.0 ms");
        assert!(buffer_readout(0, t).contains("Auto requested   ·   144 measured"));
        t.driver_out_latency_frames = 48;
        t.raw_pdc_samples = 2144;
        t.instrument_pdc_samples = 96;
        t.effective_pdc_samples = 96;
        assert_eq!(estimated_latency(t, true), "6.0 ms");
    }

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
    fn master_requires_a_distinct_output_supporting_the_monitor_rate() {
        let monitor = OutputSettings {
            device_name: "USB".into(),
            sample_rate: 48000,
            buffer_frames: 128,
        };
        assert!(!compatible_master(
            &device("USB", 48000, vec![128]),
            &monitor
        ));
        assert!(!compatible_master(
            &device("Cable", 44100, vec![128]),
            &monitor
        ));
        assert!(compatible_master(
            &device("Cable", 48000, vec![128]),
            &monitor
        ));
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
