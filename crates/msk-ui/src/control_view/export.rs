//! Turns the open song into a file, opened from the link below its title.
use super::*;
use crate::VideoSize;
use crate::controller::export::ExportKind;
use crate::export_preferences::ExportSettings;
use msk_audio::WavFormat;
use msk_scene::BackgroundMode;

/// Every kind of file that this computer can write.
const KINDS: &[(&str, &str, ExportKind)] = &[
    ("WAV", "Sound only", ExportKind::Wav),
    #[cfg(target_os = "macos")]
    (
        "MOV",
        "Video with uncompressed 24-bit sound, for YouTube and editing",
        ExportKind::Movie(crate::movie::MovieFormat::Mov),
    ),
    #[cfg(target_os = "macos")]
    (
        "MP4",
        "Video with AAC sound, for social media",
        ExportKind::Movie(crate::movie::MovieFormat::Mp4),
    ),
];

impl ControlWindowView {
    /// Leads to the choices, and shows a running export from everywhere.
    pub(super) fn export_link(&self, cx: &Context<Self>) -> Stateful<Div> {
        let ctrl = self.controller.read(cx);
        let progress = ctrl.export_progress();
        let active = progress.is_some() || self.tab == Tab::Export;
        let unseen = ctrl.export_unseen() && self.tab != Tab::Export;
        let (label, color) = match progress {
            Some(share) => (exporting(share), ACCENT_GOLD),
            None if unseen => ("Export failed".into(), ACCENT_AMBER),
            None => (
                "Export…".into(),
                if active { ACCENT_GOLD } else { TEXT_MUTED },
            ),
        };
        div()
            .id("export")
            .flex_none()
            .cursor_pointer()
            .text_xs()
            .text_color(rgb(color))
            .hover(|s| s.text_color(rgb(ACCENT_GOLD)))
            .tooltip(hint("Turn this song into a sound or video file"))
            .child(label)
            .on_click(cx.listener(|v, _, _, cx| v.select_tab(Tab::Export, cx)))
    }

    fn choose_export_file(&mut self, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.picking_file, true) {
            return;
        }
        self.controller.update(cx, AppController::release_pc_keys);
        let (dir, name) = self.controller.read(cx).export_target();
        let prompt = cx.prompt_for_new_path(&dir, Some(&name));
        cx.spawn(async move |this, cx| {
            let chosen = prompt.await;
            let _ = this.update(cx, |view, cx| {
                view.picking_file = false;
                if let Ok(Ok(Some(path))) = chosen {
                    view.controller
                        .update(cx, |ctrl, cx| ctrl.start_export(path, cx));
                }
            });
        })
        .detach();
    }

    pub(super) fn export_panel(&self, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        if let Some(share) = ctrl.export_progress() {
            return self.export_running(share, cx);
        }
        let settings = ctrl.export_settings();
        let kind = settings.kind;
        let mut kinds = row().gap_1();
        for &(label, tip, choice) in KINDS {
            kinds = kinds.child(
                pill_btn(label, label, kind == choice, ACCENT_GOLD)
                    .tooltip(hint(tip))
                    .on_click(cx.listener(move |v, _, _, cx| {
                        v.controller.update(cx, |c, cx| {
                            c.set_export_settings(
                                ExportSettings {
                                    kind: choice,
                                    ..settings
                                },
                                cx,
                            )
                        })
                    })),
            );
        }
        let mut sizes = row().gap_1();
        for (label, tip, choice) in [
            ("1080p", "1920 × 1080 at 60 fps", VideoSize::FullHd),
            ("4K", "3840 × 2160 at 60 fps", VideoSize::UltraHd),
        ] {
            sizes = sizes.child(
                pill_btn(label, label, settings.video_size == choice, ACCENT_GOLD)
                    .tooltip(hint(tip))
                    .on_click(cx.listener(move |v, _, _, cx| {
                        v.controller.update(cx, |c, cx| {
                            c.set_export_settings(
                                ExportSettings {
                                    video_size: choice,
                                    ..settings
                                },
                                cx,
                            )
                        })
                    })),
            );
        }
        let format = ctrl.recording_settings().format;
        let mut formats = row().gap_1();
        for (label, choice) in [
            ("24-bit PCM", WavFormat::Pcm24),
            ("32-bit float", WavFormat::Float32),
        ] {
            formats = formats.child(
                pill_btn(label, label, format == choice, ACCENT_GOLD).on_click(cx.listener(
                    move |v, _, _, cx| {
                        v.controller
                            .update(cx, |c, cx| c.set_export_format(choice, cx))
                    },
                )),
            );
        }
        let mut speeds = row().gap_1();
        for (label, tip, choice) in [
            ("Fast", "As fast as this computer can", false),
            (
                "Real time",
                "Takes as long as the song. Safer for instruments that stream large sample libraries",
                true,
            ),
        ] {
            speeds = speeds.child(
                pill_btn(
                    label,
                    label,
                    ctrl.export_in_real_time() == choice,
                    ACCENT_GOLD,
                )
                .tooltip(hint(tip))
                .on_click(cx.listener(move |v, _, _, cx| {
                    v.controller
                        .update(cx, |c, cx| c.set_export_real_time(choice, cx))
                })),
            );
        }
        if ctrl.export_in_real_time() {
            speeds = speeds.child(self.listen_button(cx));
        }
        let instrument = match ctrl.selected_instrument() {
            InstrumentSelection::BuiltInPiano => "Grand Piano".into(),
            other => other.display_name(),
        };
        let problem = ctrl.export_problem();
        let label = format!("Export {}…", kind.extension().to_uppercase());
        let start = pill_btn("start-export", label, problem.is_none(), ACCENT_GOLD);
        let start = if problem.is_none() {
            start.on_click(cx.listener(|v, _, _, cx| v.choose_export_file(cx)))
        } else {
            start.opacity(0.5).cursor_default()
        };
        let note = match problem {
            Some(problem) => caption(problem).text_color(rgb(ACCENT_AMBER)),
            None if ctrl.part_sound_count() > 0 => caption(format!(
                "The whole song plays through {} and the effects in Sound, as in playback. \
                 Instruments of single parts are not used.",
                instrument
            )),
            None => caption(format!(
                "The whole song at 1× through {} and the effects in Sound, until the last sound \
                 dies away.",
                instrument
            )),
        };
        let mut panel = column()
            .w_full()
            .gap_3()
            .child(
                row()
                    .gap_4()
                    .child(caption("File"))
                    .child(kinds)
                    .child(divider())
                    .child(if kind.is_video() { sizes } else { formats })
                    .child(divider())
                    .child(caption("Speed"))
                    .child(speeds)
                    .child(divider())
                    .child(start),
            )
            .child(note);
        if kind.is_video() {
            let look = "The keyboard and the notes look as chosen in Display.";
            let look = match ctrl.visualizer_config().background_mode {
                BackgroundMode::Transparent => {
                    format!("{look} A video cannot be transparent, so its background is dark.")
                }
                _ => look.into(),
            };
            let names = self.names_buttons(
                "video-names",
                settings.names,
                |c, names, cx| {
                    let settings = ExportSettings {
                        names,
                        ..c.export_settings()
                    };
                    c.set_export_settings(settings, cx);
                },
                cx,
            );
            panel = panel.child(
                row()
                    .gap_4()
                    .child(caption("Names in the video"))
                    .child(names)
                    .child(divider())
                    .child(caption(look)),
            );
        }
        if let Some(outcome) = ctrl.export_outcome() {
            let color = if outcome.warning {
                ACCENT_AMBER
            } else {
                TEXT_PRIMARY
            };
            let mut line = row().gap_3().child(
                caption(outcome.text.clone())
                    .min_w_0()
                    .text_color(rgb(color)),
            );
            if ctrl.can_retry_export() {
                line = line.child(
                    pill_btn("retry-export", "Try again", false, ACCENT_GOLD)
                        .flex_none()
                        .on_click(cx.listener(|v, _, _, cx| {
                            v.controller.update(cx, AppController::retry_export);
                        })),
                );
            }
            if let Some(path) = outcome.path.clone() {
                let label = if cfg!(target_os = "macos") {
                    "Show in Finder"
                } else {
                    "Show in folder"
                };
                line = line.child(
                    pill_btn("reveal-export", label, false, ACCENT_GOLD)
                        .flex_none()
                        .on_click(move |_, _, cx| cx.reveal_path(&path)),
                );
            }
            panel = panel.child(line);
        }
        panel
    }

    fn listen_button(&self, cx: &Context<Self>) -> Stateful<Div> {
        let settings = self.controller.read(cx).export_settings();
        pill_btn("listen-export", "Listen", settings.listen, ACCENT_GOLD)
            .tooltip(hint(
                "Hear the export while it runs. The file stays the same, whatever you play",
            ))
            .on_click(cx.listener(move |v, _, _, cx| {
                let new = ExportSettings {
                    listen: !settings.listen,
                    ..settings
                };
                v.controller
                    .update(cx, |c, cx| c.set_export_settings(new, cx));
            }))
    }

    fn export_running(&self, share: f32, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let left = ctrl.export_time_left();
        let listen = ctrl
            .export_can_be_heard()
            .then(|| self.listen_button(cx).flex_none());
        column()
            .w_full()
            .gap_3()
            .child(
                row()
                    .gap_4()
                    .child(div().w(px(110.)).flex_none().child(exporting(share)))
                    .child(
                        div()
                            .flex_1()
                            .h(px(4.))
                            .rounded_full()
                            .bg(rgb(0x394354))
                            .child(
                                div()
                                    .h_full()
                                    .rounded_full()
                                    .bg(rgb(ACCENT_GOLD))
                                    .w(gpui::relative(share)),
                            ),
                    )
                    // As wide as the longest text, so that the bar keeps its length.
                    .child(caption(left.unwrap_or_default()).w(px(130.)).flex_none())
                    .children(listen)
                    .child(
                        pill_btn("cancel-export", "Cancel", false, ACCENT_AMBER).on_click(
                            cx.listener(|v, _, _, cx| {
                                v.controller.update(cx, AppController::cancel_export)
                            }),
                        ),
                    ),
            )
            .child(caption(format!(
                "You can keep playing. You hear {}Grand Piano without effects, and MIDI recording \
                 works. The sound and its effects cannot be changed until the export is done.",
                if ctrl.export_can_be_heard() && ctrl.export_settings().listen {
                    "the export and, for your keys, "
                } else {
                    ""
                }
            )))
    }
}

/// All that is left at the end is the last sound, or completing the file.
fn exporting(share: f32) -> String {
    if share < 1. {
        // Never 100% before the end.
        format!("Exporting {:.0}%", (share * 100.).floor())
    } else {
        "Finishing…".into()
    }
}
