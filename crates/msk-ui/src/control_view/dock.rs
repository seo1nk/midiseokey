//! Task-oriented controls below the keyboard.
use super::icons::*;
use super::*;
use crate::controller::DisplayTarget;
use crate::display_preferences::Names;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tab {
    Sound,
    Instruments,
    Effects,
    Input,
    Mixer,
    Display,
    Broadcast,
    Recording,
    Export,
}

impl ControlWindowView {
    pub(super) fn key_guide_enabled(&self, cx: &App) -> bool {
        self.show_keys
            .unwrap_or_else(|| !self.controller.read(cx).hardware_midi_connected())
    }

    pub(super) fn select_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.capture_edit = None;
        self.dragging = None;
        self.part_drag = None;
        self.part_style = None;
        self.renaming = None;
        // Whatever stood there has been seen when it is left, too.
        if tab == Tab::Export || self.tab == Tab::Export {
            self.controller.update(cx, |ctrl, _| ctrl.see_export());
        }
        self.tab = tab;
        cx.notify();
    }

    pub(super) fn master_status(ctrl: &AppController) -> (&'static str, bool) {
        let levels = ctrl
            .output_levels(msk_audio::OutputBus::Master)
            .unwrap_or_default();
        let warning = ctrl.master_error().is_some() || ctrl.master_overloaded();
        if ctrl.master_device().is_none() {
            ("Master off", warning)
        } else if levels.failed {
            ("Master disconnected", true)
        } else if ctrl
            .monitor_status()
            .is_some_and(|s| s.master_alignment_limited)
        {
            ("Master muted · Delay limit", true)
        } else if levels.muted || levels.gain_percent == 0 {
            ("Master muted", true)
        } else if ctrl.master_overloaded() {
            ("Master overloaded", true)
        } else {
            ("Master on", warning)
        }
    }

    pub(super) fn render_studio_dock(&self, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let (_, master_warning) = Self::master_status(ctrl);
        let mut nav = row()
            .px_4()
            .gap_2()
            .h(px(46.))
            .bg(rgb(BG_BAR))
            .border_b_1()
            .border_color(rgb(BORDER_SUBTLE));
        for (tab, label, mark) in [
            (Tab::Sound, "Sound", SOUND),
            (Tab::Mixer, "Parts", MIXER),
            (Tab::Input, "MIDI input", KEYS),
            (Tab::Display, "Display", DISPLAY),
            (Tab::Broadcast, "Broadcast", BROADCAST),
        ] {
            let picking = matches!(self.tab, Tab::Instruments | Tab::Effects)
                && tab
                    == if self.instrument_part.is_some() {
                        Tab::Mixer
                    } else {
                        Tab::Sound
                    };
            let active = self.tab == tab || picking;
            nav = nav.child(
                action(label)
                    .h_full()
                    .rounded_none()
                    .gap_2()
                    .when(active, |d| d.border_b_2().border_color(rgb(ACCENT_GOLD)))
                    .text_color(rgb(if active { ACCENT_GOLD } else { TEXT_MUTED }))
                    .child(icon(mark, 17.).text_color(rgb(if active {
                        ACCENT_GOLD
                    } else {
                        TEXT_MUTED
                    })))
                    .child(label)
                    .when(tab == Tab::Broadcast && master_warning, |d| {
                        d.child(div().text_color(rgb(ACCENT_AMBER)).child("!"))
                    })
                    .on_click(cx.listener(move |v, _, _, cx| v.select_tab(tab, cx))),
            );
        }
        nav = nav
            .child(div().flex_1())
            .child(
                action("panic")
                    .tooltip(hint("Stop playback and silence all notes"))
                    .text_color(rgb(TEXT_MUTED))
                    .child("All notes off")
                    .on_click(
                        cx.listener(|v, _, _, cx| v.controller.update(cx, AppController::panic)),
                    ),
            )
            .child(divider())
            .child(
                action("output")
                    .gap_2()
                    .child(icon(AUDIO, 17.))
                    .child("Audio settings…")
                    .on_click(cx.listener(|v, _, _, cx| v.open_audio(cx))),
            );
        let body = match self.tab {
            Tab::Sound => self.sound_panel(cx),
            Tab::Input => self.input_panel(cx),
            Tab::Mixer => self.style_panel(cx).unwrap_or_else(|| self.parts_panel(cx)),
            Tab::Display => self.display_panel(cx),
            Tab::Broadcast => self.broadcast_panel(cx),
            Tab::Instruments => self.instruments_panel(cx),
            Tab::Effects => self.effects_panel(cx),
            Tab::Recording => self.recording_panel(cx),
            Tab::Export => self.export_panel(cx),
        };
        let mut dock = column()
            .flex_none()
            .text_size(px(13.))
            .bg(rgb(BG_CARD))
            .child(nav);
        dock = if self.tab == Tab::Mixer {
            dock.child(body)
        } else {
            dock.child(
                div()
                    .id("dock-body")
                    .max_h(px(200.))
                    .overflow_y_scroll()
                    .child(row().min_h(px(108.)).px_6().py_3().child(body)),
            )
        };
        let t = ctrl.telemetry();
        let master = ctrl.monitor_status().filter(|s| s.split);
        let warning = master.map_or(t.pdc_warning_active, |s| s.master_warning);
        if warning || ctrl.high_pdc_fx_added() || ctrl.live_bypass_high_pdc() {
            let split = master.is_some();
            dock = dock.child(
                row()
                    .px_5()
                    .py_1()
                    .gap_3()
                    .bg(rgb(0x342817))
                    .child(format!(
                        "{} latency   {:.1} ms   ·   Effective   {:.1} ms",
                        if split { "Master plug-in" } else { "Plug-in" },
                        master.map_or_else(|| t.raw_pdc_ms(), |s| s.master_raw_ms),
                        master.map_or_else(|| t.effective_pdc_ms(), |s| s.master_effective_ms)
                    ))
                    .child(
                        pill_btn(
                            "bypass",
                            if split { "Master FX bypass" } else { "Low-latency bypass" },
                            ctrl.live_bypass_high_pdc(),
                            ACCENT_GREEN,
                        )
                        .on_click(cx.listener(|v, _, _, cx| {
                            v.controller
                                .update(cx, AppController::toggle_live_bypass_high_pdc)
                        })),
                    ),
            );
        }
        let sustain = ctrl.pc_sustain_held();
        let input = if ctrl.hardware_midi_connected() {
            ctrl.active_midi_port_label()
        } else {
            "Computer keyboard".into()
        };
        let status = if ctrl.status_message() == input {
            let parts = &ctrl.input_layout.parts;
            let armed = parts.iter().filter(|part| part.record_midi).count();
            format!("MIDI rec   {armed} of {} armed", parts.len())
        } else {
            ctrl.status_message().to_owned()
        };
        dock.child(
            row()
                .gap_3()
                .px_5()
                .h(px(36.))
                .bg(rgb(BG_BAR))
                .text_xs()
                .text_color(rgb(TEXT_MUTED))
                .child(icon(KEYS, 16.))
                .child(div().truncate().max_w(px(180.)).child(input))
                .child(
                    action("sustain")
                        .text_xs()
                        .h(px(23.))
                        .bg(rgb(BG_BTN))
                        .when(sustain, |d| d.text_color(rgb(ACCENT_GOLD)))
                        .child(if sustain {
                            "Sustain on  ·  Shift"
                        } else {
                            "Sustain  ·  Shift"
                        })
                        .on_click(cx.listener(move |v, _, _, cx| {
                            v.controller
                                .update(cx, |c, cx| c.pc_set_sustain(!sustain, cx))
                        })),
                )
                .child(divider())
                .child(
                    div()
                        .id("status")
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(rgb(TEXT_PRIMARY))
                        .tooltip(hint(status.clone()))
                        .child(status),
                )
                .child(render_stereo_meter(t.peak_left, t.peak_right))
                .child(divider())
                .child(
                    div()
                        .max_w(px(210.))
                        .truncate()
                        .child(ctrl.audio_device_name().to_owned()),
                )
                .child(audio_panel::estimated_latency(t, ctrl.driver_latency_known())),
        )
    }

    fn input_panel(&self, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        row().gap_6().child(column().gap_2().flex_1().min_w_0()
            .child(caption("MIDI inputs")).child(row().gap_2()
                .child(div().min_w_0().truncate().child(ctrl.active_midi_port_label()))
                .child(pill_btn("assign-inputs", "Set up inputs…", true, ACCENT_GOLD)
                    .flex_none()
                    .on_click(cx.listener(|v,_,_,cx|v.open_assignments(cx))))))
            .child(divider().h(px(56.)))
            .child(column().gap_2().child(caption("Computer keyboard"))
                .child(row().gap_3().child("Z–M   C3–B3      Q–P   C4–E5      Shift   Sustain")
                    .child(pill_btn("key-guide","Show keys",self.key_guide_enabled(cx),ACCENT_GOLD)
                        .on_click(cx.listener(|v,_,_,cx|{v.show_keys=Some(!v.key_guide_enabled(cx));cx.notify();})))))
            .child(divider().h(px(56.)))
            .child(column().gap_2().child(caption("Split at 5 s of silence"))
                .child(pill_btn("retro", "Save last take",false,ACCENT_GOLD)
                    .tooltip(hint("Save the latest continuous take from live MIDI input"))
                    .on_click(cx.listener(|v,_,_,cx|v.controller.update(cx,AppController::save_retrospective_take)))))
    }

    /// Opens the picker for one part, or for the shared instrument.
    pub(super) fn open_instruments(
        &mut self,
        part: Option<msk_core::part::PartId>,
        cx: &mut Context<Self>,
    ) {
        self.instrument_part = part;
        self.select_tab(Tab::Instruments, cx);
    }

    /// Name of the part whose rack is on screen.
    pub(super) fn rack_part_name(&self, cx: &Context<Self>) -> Option<String> {
        let id = self.instrument_part.as_ref()?;
        let parts = &self.controller.read(cx).input_layout.parts;
        let part = parts.iter().find(|p| &p.id == id);
        Some(part.map_or("Part removed".into(), |p| p.name.clone()))
    }

    /// None while a part shares the instrument chosen in Sound.
    pub(super) fn current_instrument<'a>(
        &self,
        cx: &'a Context<Self>,
    ) -> Option<&'a InstrumentSelection> {
        let ctrl = self.controller.read(cx);
        match &self.instrument_part {
            Some(id) => ctrl.part_sound(id),
            None => Some(ctrl.selected_instrument()),
        }
    }

    pub(super) fn choose_instrument(&mut self, choice: &InstrumentChoice, cx: &mut Context<Self>) {
        let part = self.instrument_part.clone();
        self.controller
            .update(cx, |c, cx| c.choose_instrument(part.as_ref(), choice, cx));
    }

    fn instruments_panel(&self, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let part = self.instrument_part.as_ref();
        let name = self.rack_part_name(cx);
        let effects = ctrl.effects(part).map(|effects| effects.len());
        let back = if part.is_some() {
            Tab::Mixer
        } else {
            Tab::Sound
        };
        let current = self.current_instrument(cx);
        let choice = |id: &'static str, label: &'static str, choice: InstrumentChoice| {
            pill_btn(id, label, choice.is(current), ACCENT_GOLD)
                .flex_none()
                .on_click(cx.listener(move |v, _, _, cx| {
                    v.choose_instrument(&choice, cx);
                    if v.instrument_part.is_none() && choice.is(v.current_instrument(cx)) {
                        v.select_tab(Tab::Sound, cx);
                    }
                }))
        };
        let title = match current {
            Some(InstrumentSelection::BuiltInPiano) | None => None,
            Some(plugin) => Some(plugin.display_name()),
        };
        let problem = ctrl.instrument_problem_text(part);
        let panel = column().w_full().gap_2().child(
            row()
                .gap_3()
                .child(
                    action("back")
                        .flex_none()
                        .child(if part.is_some() {
                            "‹  Parts"
                        } else {
                            "‹  Sound"
                        })
                        .on_click(cx.listener(move |v, _, _, cx| v.select_tab(back, cx))),
                )
                .when_some(name, |d, name| {
                    d.child(
                        div()
                            .max_w(px(180.))
                            .truncate()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(name),
                    )
                    .child(choice(
                        "shared",
                        "Same as Sound",
                        InstrumentChoice::Shared,
                    ))
                })
                .child(choice(
                    "builtin",
                    "Built-in Grand Piano",
                    InstrumentChoice::BuiltInPiano,
                ))
                .when_some(effects, |d, count| {
                    let label = format!("Effects ({count})");
                    d.child(
                        pill_btn("to-effects", label, false, ACCENT_GOLD)
                            .flex_none()
                            .on_click(cx.listener(|v, _, _, cx| v.select_tab(Tab::Effects, cx))),
                    )
                })
                .child(divider())
                .child(caption("Optional plug-ins").flex_none())
                .when_some(title, |d, title| {
                    d.child(div().min_w_0().truncate().child(title))
                }),
        );
        let panel = panel.children(problem.map(|p| self.problem_row(vec![0], p, cx)));
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        let panel = panel.child(self.render_vst3_picker(cx));
        #[cfg(target_os = "macos")]
        let panel = panel.child(self.au_picker(cx));
        panel
    }

    #[cfg(target_os = "macos")]
    fn au_picker(&self, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let list = ctrl.available_au_instruments();
        let mut choices = row().gap_1().flex_wrap().child(
            pill_btn("scan-au", "Scan Audio Units", false, ACCENT_GOLD).on_click(cx.listener(
                |v, _, _, cx| {
                    v.au_page = 0;
                    v.controller.update(cx, AppController::scan_au_instruments);
                },
            )),
        );
        let pages = list.len().div_ceil(3);
        let page = self.au_page.min(pages.saturating_sub(1));
        for (index, desc) in list.iter().enumerate().skip(page * 3).take(3) {
            let choice = InstrumentChoice::AudioUnit(desc.clone());
            choices = choices.child(
                pill_btn(
                    ("au", index),
                    desc.name.chars().take(24).collect::<String>(),
                    choice.is(self.current_instrument(cx)),
                    ACCENT_GOLD,
                )
                .on_click(cx.listener(move |v, _, _, cx| v.choose_instrument(&choice, cx))),
            );
        }
        if pages > 1 {
            choices = choices.child(
                pill_btn(
                    "next-au",
                    format!("Next  {}/{}", page + 1, pages),
                    false,
                    ACCENT_GOLD,
                )
                .on_click(cx.listener(move |v, _, _, cx| {
                    v.au_page = (page + 1) % pages;
                    cx.notify();
                })),
            );
        }
        choices
    }

    fn display_panel(&self, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let config = ctrl.visualizer_config();
        let mut themes = row().gap_1().child(caption("Theme").mr_2());
        for (name, theme, color) in [
            ("Gold", ColorThemeId::ObsidianGold, ACCENT_GOLD),
            ("Cyan", ColorThemeId::IceCyan, ACCENT_CYAN),
            ("Rose", ColorThemeId::AmberRose, 0xff9da4),
            ("Mono", ColorThemeId::Monochrome, TEXT_PRIMARY),
        ] {
            themes = themes.child(
                pill_btn(name, name, config.theme_id == theme, color).on_click(cx.listener(
                    move |v, _, _, cx| v.controller.update(cx, |c, cx| c.set_theme(theme, cx)),
                )),
            );
        }
        let mut colors = row().gap_1().child(caption("Color by").mr_2());
        for (name, mode) in [
            ("Velocity", ColoringMode::Velocity),
            ("Part", ColoringMode::Part),
            ("Track", ColoringMode::Track),
            ("Channel", ColoringMode::Channel),
        ] {
            colors = colors.child(
                pill_btn(name, name, config.coloring_mode == mode, ACCENT_GOLD).on_click(
                    cx.listener(move |v, _, _, cx| {
                        v.controller
                            .update(cx, |c, cx| c.set_coloring_mode(mode, cx))
                    }),
                ),
            );
        }
        let label = |text| caption(text).w(px(78.)).flex_none();
        let names = column()
            .gap_2()
            .child(row().child(label("Names here")).child(self.names_buttons(
                "window-names",
                ctrl.names(DisplayTarget::Local),
                |c, names, cx| c.set_names(DisplayTarget::Local, names, cx),
                cx,
            )))
            .child(row().child(label("In ViewOnly")).child(self.names_buttons(
                "view-only-names",
                ctrl.names(DisplayTarget::ViewOnly),
                |c, names, cx| c.set_names(DisplayTarget::ViewOnly, names, cx),
                cx,
            )));
        let settings = row()
            .flex_wrap()
            .gap_4()
            .child(column().gap_2().child(themes).child(colors))
            .child(divider().h(px(60.)))
            .child(
                column()
                    .gap_2()
                    .child(
                        row()
                            .gap_3()
                            .child(caption("Visual response"))
                            .child(self.curve_buttons(true, cx)),
                    )
                    .child(render_offset_stepper(
                        "av-offset",
                        "Song offset · both views",
                        ctrl.manual_av_offset_ms(),
                        ACCENT_GOLD,
                        &self.controller,
                        AppController::adjust_manual_av_offset_ms,
                        AppController::reset_manual_av_offset_ms,
                    )),
            )
            .child(names);
        column()
            .gap_2()
            .child(self.string_settings(cx))
            .child(settings)
    }

    /// Chooses the names that one picture shows.
    pub(super) fn names_buttons(
        &self,
        id: &'static str,
        names: Names,
        set: fn(&mut AppController, Names, &mut Context<AppController>),
        cx: &Context<Self>,
    ) -> Div {
        let Names { notes, chord } = names;
        let mut buttons = row().gap_1();
        for (n, label, tip, on, new) in [
            (
                0_usize,
                "Notes",
                "Names of the held keys, such as C4",
                notes,
                Names {
                    notes: !notes,
                    chord,
                },
            ),
            (
                1,
                "Chord",
                "Name of the chord that the held keys form, such as Cmaj7",
                chord,
                Names {
                    notes,
                    chord: !chord,
                },
            ),
        ] {
            buttons = buttons.child(
                pill_btn((id, n), label, on, ACCENT_GOLD)
                    .tooltip(hint(tip))
                    .on_click(cx.listener(move |v, _, _, cx| {
                        v.controller.update(cx, |c, cx| set(c, new, cx));
                    })),
            );
        }
        buttons
    }

    fn string_settings(&self, cx: &Context<Self>) -> Div {
        use msk_scene::{NoteStyle, Response};
        let config = self.controller.read(cx).visualizer_config();
        let mut settings = row().gap_1().child(caption("Notes").mr_2());
        for (label, style) in [
            ("Light strings", NoteStyle::LightStrings),
            ("Bars", NoteStyle::Bars),
        ] {
            settings = settings.child(
                pill_btn(label, label, config.note_style == style, ACCENT_GOLD).on_click(
                    cx.listener(move |v, _, _, cx| {
                        v.controller.update(cx, |c, cx| c.set_note_style(style, cx))
                    }),
                ),
            );
        }
        if config.note_style == NoteStyle::Bars {
            return settings;
        }
        let ch = self.response_channel;
        let pick = |label: &'static str, direction: usize| {
            pill_btn(label, label, false, TEXT_MUTED).on_click(cx.listener(move |v, _, _, cx| {
                let index = (v.response_channel.map_or(0, |n| n + 1) + direction) % 17;
                v.response_channel = index.checked_sub(1);
                cx.notify();
            }))
        };
        settings = settings
            .child(divider().mx_3())
            .child(caption("Envelope").mr_2())
            .child(pick("‹", 16))
            .child(
                div()
                    .w(px(84.))
                    .text_center()
                    .text_xs()
                    .child(ch.map_or_else(
                        || "All channels".to_owned(),
                        |n| format!("Channel {}", n + 1),
                    )),
            )
            .child(pick("›", 1))
            .child(divider());
        for (label, response) in [
            ("Piano", Response::Piano),
            ("Organ", Response::Organ),
            ("Strings", Response::Strings),
            ("Bass", Response::Bass),
        ] {
            let selected = ch.map_or_else(
                || config.responses.iter().all(|&p| p == response),
                |n| config.responses[n] == response,
            );
            settings=settings.child(pill_btn(label,label,selected,ACCENT_GOLD)
                .tooltip(hint("Changes the visual envelope only. Use the arrows to select a MIDI channel."))
                .on_click(cx.listener(move |v,_,_,cx|v.controller.update(cx,|c,cx|c.set_response(ch,response,cx)))));
        }
        settings
    }

    fn broadcast_panel(&self, cx: &Context<Self>) -> Div {
        let ctrl_ref = self.controller.read(cx);
        let ctrl = self.controller.clone();
        let vo_preset = ctrl_ref.view_only_preset();
        let open = ctrl_ref.is_view_only_open();
        let mut bg_row = row().gap_1().child(caption("Background").mr_2());
        for (label, mode) in [
            ("Dark", BackgroundMode::Dark),
            ("Transparent", BackgroundMode::Transparent),
            ("Green", BackgroundMode::chroma_green()),
            ("Blue", BackgroundMode::chroma_blue()),
        ] {
            bg_row = bg_row.child(
                pill_btn(
                    label,
                    label,
                    mode == ctrl_ref.visualizer_config().background_mode,
                    ACCENT_GOLD,
                )
                .on_click(cx.listener(move |v, _, _, cx| {
                    v.controller
                        .update(cx, |c, cx| c.set_background_mode(mode, cx))
                })),
            );
        }
        let mut res_row = div().flex().flex_wrap().items_center().gap_1();
        for (id_s, preset) in [
            ("vo-720", ViewOnlyPreset::Hd720),
            ("vo-1080", ViewOnlyPreset::Fhd1080),
            ("vo-strip", ViewOnlyPreset::Banner1920x360),
        ] {
            let c_vo = ctrl.clone();
            res_row = res_row.child(
                pill_btn(id_s, preset.label(), vo_preset == preset, ACCENT_GOLD).on_click(
                    move |_, _, cx| {
                        c_vo.update(cx, |c, cx| c.set_view_only_preset(preset, cx));
                    },
                ),
            );
        }

        let (width, height) = vo_preset.dimensions_px();
        let [x, y] = ctrl_ref.capture_origin();
        let capture_status = ctrl_ref.capture_status();
        let (status, warning) = Self::master_status(ctrl_ref);
        let routing_label = if ctrl_ref.pending_master_device().is_some() {
            "Audio routing · Connecting…".to_owned()
        } else if ctrl_ref.master_error().is_some() {
            "Audio routing · Connection failed".to_owned()
        } else {
            format!("Audio routing · {status}")
        };
        let routing_color = if warning { ACCENT_AMBER } else { ACCENT_GREEN };
        let mut geometry = div().flex().flex_wrap().items_center().gap_1();
        for (field, label, value) in [
            (CaptureField::Width, "W", width),
            (CaptureField::Height, "H", height),
            (CaptureField::X, "X", x),
            (CaptureField::Y, "Y", y),
        ] {
            if !cfg!(target_os = "macos") && matches!(field, CaptureField::X | CaptureField::Y) {
                continue;
            }
            let edit = self.capture_edit.as_ref().filter(|(f, _)| *f == field);
            let text = edit.map_or_else(
                || format!("{label} {value:.0}"),
                |(_, input)| format!("{label} {input}▏"),
            );
            geometry = geometry.child(pill_btn(label, text, edit.is_some(), ACCENT_CYAN).on_click(
                cx.listener(move |this, _, window, cx| {
                    this.controller.update(cx, AppController::release_pc_keys);
                    window.focus(&this.focus_handle, cx);
                    this.capture_edit = Some((field, String::new()));
                    cx.notify();
                }),
            ));
        }
        #[cfg(target_os = "macos")]
        {
            let locked = ctrl_ref.capture_locked();
            let c_lock = ctrl.clone();
            geometry = geometry.child(
                pill_btn(
                    "vo-lock",
                    if locked { "Locked" } else { "Lock" },
                    locked,
                    ACCENT_GOLD,
                )
                .on_click(move |_, _, cx| c_lock.update(cx, AppController::toggle_capture_lock)),
            );
        }
        let geometry_help = self
            .capture_edit
            .as_ref()
            .map(|(field, _)| {
                let range = field.range();
                format!(
                    "{}…{}   Enter to apply · Esc to cancel",
                    range.start(),
                    range.end()
                )
            })
            .or(capture_status);

        let obs_offset_row = render_offset_stepper(
            "obs-offset",
            "OBS offset · ViewOnly",
            ctrl_ref.obs_visual_offset_ms(),
            ACCENT_GREEN,
            &ctrl,
            AppController::adjust_obs_visual_offset_ms,
            AppController::reset_obs_visual_offset_ms,
        );

        column()
            .gap_2()
            .child(
                row()
                    .gap_4()
                    .child(
                        pill_btn(
                            "view-only",
                            if open {
                                "Close ViewOnly"
                            } else {
                                "Open ViewOnly"
                            },
                            open,
                            ACCENT_GREEN,
                        )
                        .on_click(cx.listener(|v, _, _, cx| {
                            v.controller
                                .update(cx, AppController::toggle_view_only_window)
                        })),
                    )
                    .child(caption("Resolution"))
                    .child(res_row)
                    .child(geometry),
            )
            .child(
                row()
                    .flex_wrap()
                    .gap_3()
                    .child(bg_row)
                    .child(obs_offset_row)
                    .child(
                        pill_btn(
                            "routing",
                            routing_label,
                            ctrl_ref.master_device().is_some() || ctrl_ref.master_error().is_some(),
                            routing_color,
                        )
                        .on_click(cx.listener(|v, _, _, cx| v.open_routing(cx))),
                    ),
            )
            .child(
                row()
                    .gap_4()
                    .child(caption(if ctrl_ref.capture_follows_master() {
                        "ViewOnly follows Master · + delays live and song video"
                    } else {
                        "ViewOnly follows Monitor · + delays live and song video"
                    }))
                    .children(geometry_help.map(|text| caption(text).truncate())),
            )
    }
}
