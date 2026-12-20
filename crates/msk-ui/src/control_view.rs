//! Sleek, modern dark studio control window (`ControlWindowView`).
//!
//! Hosts the full interactive workspace while keeping the separated [`crate::ViewOnlyWindowView`]
//! completely free of UI chrome for OBS streaming and recording.

mod audio_panel;

use crate::controller::{
    AppController, InstrumentSelection, PLAYBACK_SPEED_PRESETS, ViewOnlyPreset, format_offset_ms,
    format_time_us, pc_key_to_midi_pitch,
};
use crate::visualizer::piano_visualizer_element;
use gpui::{
    App, BorderStyle, Bounds, Context, Corners, Div, Edges, Entity, ExternalPaths, FocusHandle,
    Hsla, InteractiveElement, IntoElement, KeyDownEvent, KeyUpEvent, ModifiersChangedEvent,
    MouseButton, MouseDownEvent, PathPromptOptions, Pixels, Render, Rgba as GpuiRgba, SharedString,
    Stateful, Subscription, Window, canvas, div, fill, point, prelude::*, px, quad, rgb, rgba,
    size, transparent_black,
};
use msk_core::{ColorThemeId, VelocityCurvePreset};
use msk_midi::NoteDensityMinimap;
use msk_scene::{BackgroundMode, ColoringMode, FlowMode};
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;

const BG_APP: u32 = 0x0B0D12;
const BG_BAR: u32 = 0x121620;
const BG_CARD: u32 = 0x171C28;
const BG_BTN: u32 = 0x202736;
const BG_BTN_HOVER: u32 = 0x2A3346;
const BORDER_SUBTLE: u32 = 0x273042;
const TEXT_PRIMARY: u32 = 0xF1F5F9;
const TEXT_MUTED: u32 = 0x94A3B8;
const ACCENT_GOLD: u32 = 0xE8B959;
const ACCENT_CYAN: u32 = 0x38BDF8;
const ACCENT_GREEN: u32 = 0x10B981;
const ACCENT_AMBER: u32 = 0xF59E0B;
const ACCENT_RED: u32 = 0xEF4444;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptureField {
    Width,
    Height,
    X,
    Y,
}

impl CaptureField {
    fn range(self) -> std::ops::RangeInclusive<i32> {
        match self {
            Self::Width | Self::Height => 1..=16384,
            Self::X | Self::Y => -32768..=32767,
        }
    }

    fn apply(self, value: i32, ctrl: &mut AppController, cx: &mut Context<AppController>) {
        let (w, h) = ctrl.view_only_preset().dimensions_px();
        let [x, y] = ctrl.capture_origin();
        match self {
            Self::Width => {
                ctrl.set_view_only_preset(ViewOnlyPreset::Custom(value as u16, h as u16), cx)
            }
            Self::Height => {
                ctrl.set_view_only_preset(ViewOnlyPreset::Custom(w as u16, value as u16), cx)
            }
            Self::X => ctrl.set_capture_origin([value as f32, y], cx),
            Self::Y => ctrl.set_capture_origin([x, value as f32], cx),
        }
    }
}

fn midi_selection(paths: &[PathBuf]) -> Result<PathBuf, String> {
    let [path] = paths else {
        return Err("Choose one MIDI file (.mid or .midi)".into());
    };
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mid") || ext.eq_ignore_ascii_case("midi"))
    {
        return Err("Choose a Standard MIDI File (.mid or .midi)".into());
    }
    Ok(path.clone())
}

/// Main studio control window view.
pub struct ControlWindowView {
    controller: Entity<AppController>,
    focus_handle: FocusHandle,
    seekbar_bounds: Rc<Cell<Bounds<Pixels>>>,
    au_page_offset: usize,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    vst3_page: usize,
    capture_edit: Option<(CaptureField, String)>,
    picking_midi: bool,
    audio_panel: Option<audio_panel::AudioPanel>,
    _subscriptions: Vec<Subscription>,
}

impl ControlWindowView {
    /// Constructs a new [`ControlWindowView`] bound to `controller`.
    pub fn new(
        controller: Entity<AppController>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        controller.update(cx, |ctrl, cx| ctrl.observe_control_display(window, cx));
        let display = cx.observe_window_display(window, |view, window, cx| {
            view.controller
                .update(cx, |ctrl, cx| ctrl.observe_control_display(window, cx));
        });
        let sub = cx.observe(&controller, |_, _, cx| cx.notify());
        let activation = cx.observe_window_activation(window, |view, window, cx| {
            if !window.is_window_active() {
                view.capture_edit = None;
                view.controller.update(cx, AppController::release_pc_keys);
            }
        });
        let blur = cx.on_blur(&focus_handle, window, |view, _, cx| {
            view.controller.update(cx, AppController::release_pc_keys);
        });
        Self {
            controller,
            focus_handle,
            seekbar_bounds: Rc::new(Cell::new(Bounds::default())),
            au_page_offset: 0,
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            vst3_page: 0,
            capture_edit: None,
            picking_midi: false,
            audio_panel: None,
            _subscriptions: vec![sub, display, activation, blur],
        }
    }

    fn prompt_for_midi(&mut self, cx: &mut Context<Self>) {
        if self.picking_midi {
            return;
        }
        self.picking_midi = true;
        self.capture_edit = None;
        self.controller.update(cx, AppController::release_pc_keys);
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Open MIDI".into()),
        });
        cx.spawn(async move |this, cx| {
            let selection = match prompt.await {
                Ok(Ok(None)) => None,
                Ok(Ok(Some(paths))) => Some(midi_selection(&paths)),
                Ok(Err(err)) => Some(Err(format!("Cannot open file picker — {err}"))),
                Err(_) => Some(Err("MIDI file picker unavailable".into())),
            };
            let _ = this.update(cx, |view, cx| {
                view.picking_midi = false;
                if let Some(selection) = selection {
                    view.controller
                        .update(cx, |ctrl, cx| ctrl.open_midi_selection(selection, cx));
                }
            });
        })
        .detach();
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !window.is_window_active() {
            return;
        }
        let key = event.keystroke.key.to_lowercase();
        if self.audio_panel.is_some() {
            if key == "escape" {
                self.audio_panel = None;
                cx.notify();
            }
            return;
        }
        let modifiers = event.keystroke.modifiers;
        if key == "o" && modifiers.secondary(cx) && modifiers.number_of_modifiers() == 1 {
            if !event.is_held {
                self.prompt_for_midi(cx);
            }
            return;
        }
        if let Some((field, input)) = &mut self.capture_edit {
            match key.as_str() {
                "escape" => self.capture_edit = None,
                "enter" | "return" => {
                    let field = *field;
                    if let Ok(value) = input.parse::<i32>()
                        && field.range().contains(&value)
                    {
                        self.controller
                            .update(cx, |ctrl, cx| field.apply(value, ctrl, cx));
                        self.capture_edit = None;
                    }
                }
                "backspace" | "delete" => {
                    input.pop();
                }
                "-" if input.is_empty() && field.range().contains(&-1) => input.push('-'),
                k if k.len() == 1 && k.as_bytes()[0].is_ascii_digit() && input.len() < 6 => {
                    input.push_str(k)
                }
                _ => {}
            }
            cx.notify();
            return;
        }
        if key == "escape" {
            self.controller
                .update(cx, |ctrl, cx| ctrl.toggle_hud_hidden(cx));
            return;
        }
        if key == "space" {
            if !event.is_held {
                self.controller
                    .update(cx, |ctrl, cx| ctrl.toggle_play_pause(cx));
            }
            return;
        }
        if !event.is_held
            && !event.keystroke.modifiers.platform
            && !event.keystroke.modifiers.control
            && let Some(pitch) = pc_key_to_midi_pitch(&key)
        {
            self.controller
                .update(cx, |ctrl, cx| ctrl.pc_key_note_on(pitch, cx));
        }
    }

    fn handle_key_up(&mut self, event: &KeyUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !window.is_window_active() {
            return;
        }
        let key = event.keystroke.key.to_lowercase();
        if let Some(pitch) = pc_key_to_midi_pitch(&key) {
            self.controller
                .update(cx, |ctrl, cx| ctrl.pc_key_note_off(pitch, cx));
        }
    }

    fn handle_modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !window.is_window_active() {
            return;
        }
        let shift_down =
            event.modifiers.shift && self.capture_edit.is_none() && self.audio_panel.is_none();
        self.controller
            .update(cx, |ctrl, cx| ctrl.pc_set_sustain(shift_down, cx));
    }

    fn handle_seekbar_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button != MouseButton::Left {
            return;
        }
        let bounds = self.seekbar_bounds.get();
        let width = f32::from(bounds.size.width);
        if width <= 1.0 {
            return;
        }
        let rel_x = f32::from(event.position.x) - f32::from(bounds.origin.x);
        let ratio = (rel_x / width).clamp(0.0, 1.0);
        self.controller
            .update(cx, |ctrl, cx| ctrl.seek_to_ratio(ratio, cx));
    }

    fn render_top_bar(&self, cx: &mut Context<Self>) -> Div {
        let ctrl_ref = self.controller.read(cx);
        let is_playing = ctrl_ref.playing_requested();
        let is_recording = ctrl_ref.is_recording();
        let flow_mode = ctrl_ref.visualizer_config().flow_mode;
        let speed = ctrl_ref.playback_speed();
        let (loop_a, loop_b, loop_enabled) = ctrl_ref.ab_loop_state();
        let song_name = ctrl_ref.loaded_smf_name().to_owned();
        let loading = ctrl_ref.smf_loading();
        let pos_str = format_time_us(ctrl_ref.current_song_us());
        let dur_str = format_time_us(ctrl_ref.song_duration_us());
        let retro_count = ctrl_ref.retrospective_event_count();
        let view_only_open = ctrl_ref.is_view_only_open();
        let ctrl = self.controller.clone();

        let mut bar = div()
            .w_full()
            .bg(rgb(BG_BAR))
            .border_b_1()
            .border_color(rgb(BORDER_SUBTLE))
            .px_3()
            .py_2()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2();

        // Left: Brand + Song + Transport
        let c_play = ctrl.clone();
        let c_stop = ctrl.clone();
        let c_demo = ctrl.clone();
        let c_panic = ctrl.clone();
        let left_group = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(rgb(0x1E2534))
                    .border_1()
                    .border_color(rgb(ACCENT_GOLD))
                    .text_xs()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(rgb(ACCENT_GOLD))
                    .child("midiseokey"),
            )
            .child(
                pill_btn(
                    "btn-open-midi",
                    if loading { "Loading…" } else { "Open MIDI…" },
                    loading,
                    ACCENT_CYAN,
                )
                .on_click(cx.listener(|view, _, _, cx| view.prompt_for_midi(cx))),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_PRIMARY))
                    .max_w(px(160.0))
                    .truncate()
                    .child(song_name),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child(format!("{pos_str} / {dur_str}")),
            )
            .child(
                pill_btn(
                    "btn-play",
                    if is_playing { "❚❚ Pause" } else { "▶ Play" },
                    is_playing,
                    ACCENT_GOLD,
                )
                .on_click(move |_, _, cx| {
                    c_play.update(cx, |c, cx| c.toggle_play_pause(cx));
                }),
            )
            .child(
                pill_btn("btn-stop", "■ Stop", false, ACCENT_CYAN).on_click(move |_, _, cx| {
                    c_stop.update(cx, |c, cx| c.stop_playback(cx));
                }),
            )
            .child(
                pill_btn("btn-demo", "Demo SMF", false, ACCENT_CYAN).on_click(move |_, _, cx| {
                    c_demo.update(cx, |c, cx| c.load_demo_song(cx));
                }),
            )
            .child(
                pill_btn("btn-panic", "Panic", false, ACCENT_RED).on_click(move |_, _, cx| {
                    c_panic.update(cx, |c, cx| c.panic(cx));
                }),
            );

        // Middle: Flow + Speed + A-B Loop
        let c_rise = ctrl.clone();
        let c_fall = ctrl.clone();
        let c_a = ctrl.clone();
        let c_b = ctrl.clone();
        let c_loop = ctrl.clone();
        let c_clear = ctrl.clone();

        let mut speed_row = div().flex().items_center().gap_1();
        for &sp in &PLAYBACK_SPEED_PRESETS {
            let active = (speed - sp).abs() < 0.01;
            let c_sp = ctrl.clone();
            let id = SharedString::from(format!("speed-{}", (sp * 100.0).round() as u32));
            let label = format!("{sp:.2}x")
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_owned()
                + "x";
            let label = if label.ends_with("xx") {
                label.trim_end_matches('x').to_owned() + "x"
            } else {
                label
            };
            speed_row = speed_row.child(
                pill_btn(id, label, active, ACCENT_CYAN).on_click(move |_, _, cx| {
                    c_sp.update(cx, |c, cx| c.set_playback_speed(sp, cx));
                }),
            );
        }

        let mid_group = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        pill_btn(
                            "flow-rising",
                            "↑ Rising",
                            flow_mode == FlowMode::Rising,
                            ACCENT_GOLD,
                        )
                        .on_click(move |_, _, cx| {
                            c_rise.update(cx, |c, cx| c.set_flow_mode(FlowMode::Rising, cx));
                        }),
                    )
                    .child(
                        pill_btn(
                            "flow-falling",
                            "↓ Falling",
                            flow_mode == FlowMode::Falling,
                            ACCENT_GOLD,
                        )
                        .on_click(move |_, _, cx| {
                            c_fall.update(cx, |c, cx| c.set_flow_mode(FlowMode::Falling, cx));
                        }),
                    ),
            )
            .child(speed_row)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        pill_btn("loop-a", "A", loop_a.is_some(), ACCENT_CYAN).on_click(
                            move |_, _, cx| {
                                c_a.update(cx, |c, cx| c.set_loop_a(cx));
                            },
                        ),
                    )
                    .child(
                        pill_btn("loop-b", "B", loop_b.is_some(), ACCENT_CYAN).on_click(
                            move |_, _, cx| {
                                c_b.update(cx, |c, cx| c.set_loop_b(cx));
                            },
                        ),
                    )
                    .child(
                        pill_btn("loop-toggle", "A-B", loop_enabled, ACCENT_GREEN).on_click(
                            move |_, _, cx| {
                                c_loop.update(cx, |c, cx| c.toggle_ab_loop(cx));
                            },
                        ),
                    )
                    .child(
                        pill_btn("loop-clr", "×", false, TEXT_MUTED).on_click(move |_, _, cx| {
                            c_clear.update(cx, |c, cx| c.clear_ab_loop(cx));
                        }),
                    ),
            );

        // Right: Recording, Retrospective Save, ViewOnly, Hide HUD
        let c_rec = ctrl.clone();
        let c_retro = ctrl.clone();
        let c_vo = ctrl.clone();
        let c_hud = ctrl;
        let right_group = div()
            .flex()
            .items_center()
            .gap_1()
            .child(
                pill_btn(
                    "btn-rec",
                    if is_recording { "■ Stop Rec" } else { "● Rec" },
                    is_recording,
                    ACCENT_RED,
                )
                .on_click(move |_, _, cx| {
                    c_rec.update(cx, |c, cx| c.toggle_recording(cx));
                }),
            )
            .child(
                pill_btn(
                    "btn-retro",
                    format!("⟲ Retro Save ({retro_count})"),
                    false,
                    ACCENT_AMBER,
                )
                .on_click(move |_, _, cx| {
                    c_retro.update(cx, |c, cx| c.save_retrospective_take(cx));
                }),
            )
            .child(
                pill_btn(
                    "btn-viewonly",
                    if view_only_open {
                        "OBS ViewOnly ON"
                    } else {
                        "Open ViewOnly"
                    },
                    view_only_open,
                    ACCENT_GREEN,
                )
                .on_click(move |_, _, cx| {
                    c_vo.update(cx, |c, cx| c.toggle_view_only_window(cx));
                }),
            )
            .child(
                pill_btn("btn-hud", "Hide HUD [Esc]", false, TEXT_MUTED).on_click(
                    move |_, _, cx| {
                        c_hud.update(cx, |c, cx| c.toggle_hud_hidden(cx));
                    },
                ),
            );

        bar = bar.child(left_group).child(mid_group).child(right_group);
        bar
    }

    fn render_crash_recovery_banner(&self, cx: &mut Context<Self>) -> Option<Div> {
        let info = &self.controller.read(cx).crash_recovery()?.report;
        let c_rec = self.controller.clone();
        let c_dis = self.controller.clone();
        Some(
            div()
                .w_full()
                .bg(rgb(0x2B1F0A))
                .border_b_1()
                .border_color(rgb(ACCENT_AMBER))
                .px_3()
                .py_1()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0xFDE68A))
                        .child(format!(
                            "⚠ Crash Recovery WAL detected: {} MIDI events ({} valid frames, {} truncated tail bytes)",
                            info.events.len(),
                            info.valid_frames,
                            info.truncated_tail_bytes
                        )),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            pill_btn("btn-wal-recover", "Recover .mid", true, ACCENT_AMBER)
                                .on_click(move |_, _, cx| {
                                    c_rec.update(cx, |c, cx| c.recover_crash_wal(cx));
                                }),
                        )
                        .child(
                            pill_btn("btn-wal-dismiss", "Discard WAL", false, TEXT_MUTED).on_click(
                                move |_, _, cx| {
                                    c_dis.update(cx, |c, cx| c.discard_crash_recovery(cx));
                                },
                            ),
                        ),
                ),
        )
    }

    fn render_minimap_seekbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ctrl_ref = self.controller.read(cx);
        let controller = self.controller.clone();
        let duration_us = ctrl_ref.song_duration_us();
        let current_us = ctrl_ref.current_song_us();
        let (loop_a, loop_b, loop_enabled) = ctrl_ref.ab_loop_state();
        let bounds_cell = Rc::clone(&self.seekbar_bounds);

        div()
            .id("minimap-seekbar")
            .w_full()
            .h(px(34.0))
            .bg(rgb(0x0E121A))
            .border_b_1()
            .border_color(rgb(BORDER_SUBTLE))
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::handle_seekbar_mouse_down))
            .child(
                canvas(
                    move |bounds: Bounds<Pixels>, _window: &mut Window, _cx: &mut App| {
                        bounds_cell.set(bounds);
                    },
                    move |bounds: Bounds<Pixels>, (), window: &mut Window, cx: &mut App| {
                        paint_minimap_seekbar(
                            bounds,
                            controller.read(cx).minimap(),
                            duration_us,
                            current_us,
                            loop_a,
                            loop_b,
                            loop_enabled,
                            window,
                        );
                    },
                )
                .size_full(),
            )
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn render_vst3_picker(&self, cx: &Context<Self>) -> Div {
        const PAGE_SIZE: usize = 3;
        let controller = self.controller.read(cx);
        let catalog = controller.vst3_catalog();
        let mut row = div().flex().flex_wrap().items_center().gap_1();
        if !catalog.scanning {
            row = row.child(
                pill_btn("scan-vst3", "Scan VST3", false, ACCENT_CYAN).on_click(cx.listener(
                    |view, _, _, cx| {
                        view.vst3_page = 0;
                        view.controller.update(cx, |controller, cx| {
                            controller.scan_vst3_instruments(false, cx)
                        });
                    },
                )),
            );
            if catalog.can_retry {
                row = row.child(
                    pill_btn("retry-vst3", "Retry failed VST3", false, TEXT_MUTED).on_click(
                        cx.listener(|view, _, _, cx| {
                            view.vst3_page = 0;
                            view.controller.update(cx, |controller, cx| {
                                controller.scan_vst3_instruments(true, cx);
                            });
                        }),
                    ),
                );
            }
            let pages = catalog.instruments.len().div_ceil(PAGE_SIZE);
            let page = self.vst3_page.min(pages.saturating_sub(1));
            let start = page * PAGE_SIZE;
            for (index, desc) in catalog
                .instruments
                .iter()
                .enumerate()
                .skip(start)
                .take(PAGE_SIZE)
            {
                let active = matches!(
                    controller.selected_instrument(),
                    InstrumentSelection::Vst3 { uid, .. } if uid == &desc.uid
                );
                let name: String = desc.name.chars().take(24).collect();
                let controller = self.controller.clone();
                let instruments = catalog.instruments.clone();
                row = row.child(
                    pill_btn(
                        SharedString::from(format!("vst3-inst-{index}")),
                        format!("VST3 {name}"),
                        active,
                        ACCENT_CYAN,
                    )
                    .on_click(move |_, _, cx| {
                        controller.update(cx, |controller, cx| {
                            controller.select_vst3_instrument(&instruments[index], cx);
                        });
                    }),
                );
            }
            if pages > 1 {
                row = row.child(
                    pill_btn(
                        "vst3-next-page",
                        format!("Next VST3 {}/{}", page + 1, pages),
                        false,
                        TEXT_MUTED,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.vst3_page = (page + 1) % pages;
                        cx.notify();
                    })),
                );
            }
        }
        if matches!(
            controller.selected_instrument(),
            InstrumentSelection::Vst3 { .. }
        ) {
            if let Some(open) = controller.vst3_editor_open() {
                let ctrl = self.controller.clone();
                row = row.child(
                    pill_btn(
                        "vst3-editor",
                        if open { "Close Editor" } else { "Open Editor" },
                        open,
                        ACCENT_GOLD,
                    )
                    .on_click(move |_, _, cx| ctrl.update(cx, AppController::toggle_vst3_editor)),
                );
            } else {
                row = row.child(
                    div()
                        .text_xs()
                        .text_color(rgb(TEXT_MUTED))
                        .child("No native editor"),
                );
            }
        }
        let mut picker = div().flex().flex_col().gap_1().child(row);
        if let Some(status) = &catalog.status {
            picker = picker.child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child(status.clone()),
            );
        }
        picker
    }

    fn render_studio_dock(&self, cx: &mut Context<Self>) -> Div {
        let ctrl_ref = self.controller.read(cx);
        let telemetry = ctrl_ref.telemetry();
        let audio_device = ctrl_ref.audio_device_name().to_owned();
        let midi_label = ctrl_ref.active_midi_port_label();
        let pc_sustain = ctrl_ref.pc_sustain_held();
        let selected_inst = ctrl_ref.selected_instrument();
        let au_list = ctrl_ref.available_au_instruments();
        let reverb_on = ctrl_ref.reverb_enabled();
        let high_pdc_added = ctrl_ref.high_pdc_fx_added();
        let live_bypass = ctrl_ref.live_bypass_high_pdc();
        let audio_curve = ctrl_ref.audio_curve_preset();
        let visual_curve = ctrl_ref.visual_curve_preset();
        let linked_curve = ctrl_ref.visualizer_config().velocity_curves.link_visual_to_audio;
        let theme_id = ctrl_ref.visualizer_config().theme_id;
        let coloring_mode = ctrl_ref.visualizer_config().coloring_mode;
        let bg_mode = ctrl_ref.visualizer_config().background_mode;
        let vo_preset = ctrl_ref.view_only_preset();
        let manual_av_ms = ctrl_ref.manual_av_offset_ms();
        let obs_visual_ms = ctrl_ref.obs_visual_offset_ms();
        let status = ctrl_ref.status_message().to_owned();
        let ctrl = self.controller.clone();

        // Card 1: MIDI Input & Instrument Source
        let c_midi_cycle = ctrl.clone();
        let c_midi_ref = ctrl.clone();
        let c_ped = ctrl.clone();
        let c_builtin = ctrl.clone();
        let c_scan_au = ctrl.clone();

        let mut inst_row = div().flex().flex_wrap().items_center().gap_1().child(
            pill_btn(
                "inst-builtin",
                "Built-in Piano",
                matches!(selected_inst, InstrumentSelection::BuiltInPiano),
                ACCENT_GOLD,
            )
            .on_click(move |_, _, cx| {
                c_builtin.update(cx, |c, cx| c.select_builtin_piano(cx));
            }),
        );

        let page_size = 3_usize;
        let page_start = if au_list.is_empty() {
            0
        } else {
            self.au_page_offset % au_list.len()
        };
        for (idx, desc) in au_list.iter().skip(page_start).take(page_size).enumerate() {
            let is_active = matches!(
                selected_inst,
                InstrumentSelection::AudioUnit { uid, .. } if uid == &desc.uid
            );
            let instruments = au_list.clone();
            let c_au = ctrl.clone();
            let short_name: String = desc.name.chars().take(18).collect();
            inst_row = inst_row.child(
                pill_btn(
                    SharedString::from(format!("au-inst-{idx}")),
                    format!("AU: {short_name}"),
                    is_active,
                    ACCENT_CYAN,
                )
                .on_click(move |_, _, cx| {
                    c_au.update(cx, |c, cx| {
                        c.select_au_instrument(&instruments[page_start + idx], cx)
                    });
                }),
            );
        }
        if au_list.len() > page_size {
            inst_row = inst_row.child(
                pill_btn(
                    "au-next-page",
                    format!("Next AU ({})", au_list.len()),
                    false,
                    TEXT_MUTED,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.au_page_offset = this.au_page_offset.saturating_add(3);
                    cx.notify();
                })),
            );
        }

        let card_midi_inst = dock_card("MIDI IN & INSTRUMENT")
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .child(
                        pill_btn("midi-port", format!("MIDI: {midi_label}"), false, ACCENT_CYAN)
                            .on_click(move |_, _, cx| {
                                c_midi_cycle.update(cx, |c, cx| c.cycle_midi_port(cx));
                            }),
                    )
                    .child(
                        pill_btn("midi-refresh", "↻", false, TEXT_MUTED).on_click(
                            move |_, _, cx| {
                                c_midi_ref.update(cx, |c, cx| c.refresh_midi_ports(cx));
                            },
                        ),
                    )
                    .child(
                        pill_btn(
                            "pc-sustain",
                            if pc_sustain {
                                "Pedal CC64: ON"
                            } else {
                                "Pedal [Shift]"
                            },
                            pc_sustain,
                            ACCENT_GOLD,
                        )
                        .on_click(move |_, _, cx| {
                            c_ped.update(cx, |c, cx| c.pc_set_sustain(!pc_sustain, cx));
                        }),
                    )
                    .child(
                        pill_btn("scan-au", "Scan AU", false, ACCENT_CYAN).on_click(
                            move |_, _, cx| {
                                c_scan_au.update(cx, |c, cx| c.scan_au_instruments(cx));
                            },
                        ),
                    ),
            )
            .child(inst_row);
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        let card_midi_inst = card_midi_inst.child(self.render_vst3_picker(cx));
        let card_midi_inst = card_midi_inst.child(
            div()
                .text_xs()
                .text_color(rgb(TEXT_MUTED))
                .child("PC Keys: Z-M (C3–B3), Q-P (C4–E5) • Shift = Sustain"),
        );

        // Card 2: FX Rack, High-PDC Warning & Live Bypass
        let c_rev = ctrl.clone();
        let c_pdc = ctrl.clone();
        let c_live = ctrl.clone();
        let raw_pdc_ms = telemetry.raw_pdc_ms();
        let eff_pdc_ms = telemetry.effective_pdc_ms();
        let total_lat_ms = (telemetry.total_output_latency_us() as f32) / 1000.0;
        let peak_l = telemetry.peak_left.clamp(0.0, 1.0);
        let peak_r = telemetry.peak_right.clamp(0.0, 1.0);

        let mut fx_row = div()
            .child(
                pill_btn("audio-settings", "Audio…", false, ACCENT_CYAN)
                    .on_click(cx.listener(|view, _, _, cx| view.open_audio(cx))),
            )
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .child(
                pill_btn(
                    "fx-reverb",
                    if reverb_on {
                        "Reverb: ON"
                    } else {
                        "Reverb: OFF"
                    },
                    reverb_on,
                    ACCENT_GREEN,
                )
                .on_click(move |_, _, cx| {
                    c_rev.update(cx, |c, cx| c.toggle_reverb(cx));
                }),
            )
            .child(
                pill_btn(
                    "fx-high-pdc",
                    if high_pdc_added {
                        "− High-PDC FX"
                    } else {
                        "+ High-PDC FX (2048)"
                    },
                    high_pdc_added,
                    ACCENT_AMBER,
                )
                .on_click(move |_, _, cx| {
                    c_pdc.update(cx, |c, cx| c.toggle_simulated_high_pdc_fx(cx));
                }),
            );

        if telemetry.pdc_warning_active || high_pdc_added {
            fx_row = fx_row
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(rgb(0x3B1D0A))
                        .border_1()
                        .border_color(rgb(ACCENT_AMBER))
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(rgb(0xFCD34D))
                        .child(format!("⚠ +{raw_pdc_ms:.1} ms PDC")),
                )
                .child(
                    pill_btn(
                        "fx-live-bypass",
                        if live_bypass {
                            "⚡ Live Bypass: ON"
                        } else {
                            "⚡ Live Low-Latency Bypass"
                        },
                        live_bypass,
                        ACCENT_GREEN,
                    )
                    .on_click(move |_, _, cx| {
                        c_live.update(cx, |c, cx| c.toggle_live_bypass_high_pdc(cx));
                    }),
                );
        }

        let av_offset_row = render_offset_stepper(
            "av-offset",
            "A/V:",
            manual_av_ms,
            ACCENT_CYAN,
            &ctrl,
            AppController::adjust_manual_av_offset_ms,
            AppController::reset_manual_av_offset_ms,
        );

        let card_fx = dock_card("FX RACK & AUDIO TELEMETRY")
            .child(fx_row)
            .child(av_offset_row)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child(format!(
                        "{} • {}Hz • {}f • Eff PDC {:.1}ms • Lat {:.1}ms",
                        truncate_str(&audio_device, 18),
                        telemetry.sample_rate,
                        telemetry.buffer_frames,
                        eff_pdc_ms,
                        total_lat_ms
                    )),
            )
            .child(render_stereo_meter(peak_l, peak_r));

        // Card 3: Velocity Curves & Theme
        let c_link = ctrl.clone();
        let c_col_vel = ctrl.clone();
        let c_col_trk = ctrl.clone();

        let mut audio_curve_row = div()
            .flex()
            .items_center()
            .gap_1()
            .child(div().text_xs().text_color(rgb(TEXT_MUTED)).child("Aud:"));
        for (id_s, label, preset) in [
            ("ac-soft", "Soft", VelocityCurvePreset::Soft),
            ("ac-lin", "Lin", VelocityCurvePreset::Linear),
            ("ac-hard", "Hard", VelocityCurvePreset::Hard),
        ] {
            let c_p = ctrl.clone();
            audio_curve_row = audio_curve_row.child(
                pill_btn(id_s, label, audio_curve == preset, ACCENT_GOLD).on_click(
                    move |_, _, cx| {
                        c_p.update(cx, |c, cx| c.set_audio_curve_preset(preset, cx));
                    },
                ),
            );
        }

        let mut visual_curve_row = div()
            .flex()
            .items_center()
            .gap_1()
            .child(div().text_xs().text_color(rgb(TEXT_MUTED)).child("Vis:"));
        for (id_s, label, preset) in [
            ("vc-soft", "Soft", VelocityCurvePreset::Soft),
            ("vc-lin", "Lin", VelocityCurvePreset::Linear),
            ("vc-hard", "Hard", VelocityCurvePreset::Hard),
        ] {
            let c_p = ctrl.clone();
            visual_curve_row = visual_curve_row.child(
                pill_btn(
                    id_s,
                    label,
                    !linked_curve && visual_curve == preset,
                    ACCENT_CYAN,
                )
                .on_click(move |_, _, cx| {
                    c_p.update(cx, |c, cx| c.set_visual_curve_preset(preset, cx));
                }),
            );
        }
        visual_curve_row = visual_curve_row.child(
            pill_btn("vc-link", "Link", linked_curve, ACCENT_GREEN).on_click(move |_, _, cx| {
                c_link.update(cx, |c, cx| c.toggle_link_visual_to_audio(cx));
            }),
        );

        let mut theme_row = div().flex().flex_wrap().items_center().gap_1();
        for (id_s, label, tid) in [
            ("th-gold", "Gold", ColorThemeId::ObsidianGold),
            ("th-cyan", "Cyan", ColorThemeId::IceCyan),
            ("th-rose", "Rose", ColorThemeId::AmberRose),
            ("th-mono", "Mono", ColorThemeId::Monochrome),
        ] {
            let c_t = ctrl.clone();
            theme_row = theme_row.child(
                pill_btn(id_s, label, theme_id == tid, ACCENT_GOLD).on_click(move |_, _, cx| {
                    c_t.update(cx, |c, cx| c.set_theme(tid, cx));
                }),
            );
        }
        theme_row = theme_row
            .child(
                pill_btn(
                    "col-vel",
                    "Vel",
                    coloring_mode == ColoringMode::Velocity,
                    ACCENT_CYAN,
                )
                .on_click(move |_, _, cx| {
                    c_col_vel.update(cx, |c, cx| c.set_coloring_mode(ColoringMode::Velocity, cx));
                }),
            )
            .child(
                pill_btn(
                    "col-trk",
                    "Trk",
                    coloring_mode == ColoringMode::Track,
                    ACCENT_CYAN,
                )
                .on_click(move |_, _, cx| {
                    c_col_trk.update(cx, |c, cx| c.set_coloring_mode(ColoringMode::Track, cx));
                }),
            );

        let card_curves_theme = dock_card("VELOCITY CURVES & THEME")
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(audio_curve_row)
                    .child(visual_curve_row),
            )
            .child(theme_row);

        // Card 4: OBS Broadcast Background & ViewOnly Resolution Presets
        let c_bg_dark = ctrl.clone();
        let c_bg_trans = ctrl.clone();
        let c_bg_green = ctrl.clone();
        let c_bg_blue = ctrl.clone();

        let bg_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .child(
                pill_btn(
                    "bg-dark",
                    "Dark",
                    matches!(bg_mode, BackgroundMode::Dark),
                    ACCENT_GOLD,
                )
                .on_click(move |_, _, cx| {
                    c_bg_dark.update(cx, |c, cx| c.set_background_mode(BackgroundMode::Dark, cx));
                }),
            )
            .child(
                pill_btn(
                    "bg-trans",
                    "Transparent",
                    matches!(bg_mode, BackgroundMode::Transparent),
                    ACCENT_CYAN,
                )
                .on_click(move |_, _, cx| {
                    c_bg_trans.update(cx, |c, cx| {
                        c.set_background_mode(BackgroundMode::Transparent, cx)
                    });
                }),
            )
            .child(
                pill_btn(
                    "bg-chroma-g",
                    "Chroma G",
                    bg_mode == BackgroundMode::chroma_green(),
                    ACCENT_GREEN,
                )
                .on_click(move |_, _, cx| {
                    c_bg_green.update(cx, |c, cx| {
                        c.set_background_mode(BackgroundMode::chroma_green(), cx)
                    });
                }),
            )
            .child(
                pill_btn(
                    "bg-chroma-b",
                    "Chroma B",
                    bg_mode == BackgroundMode::chroma_blue(),
                    ACCENT_CYAN,
                )
                .on_click(move |_, _, cx| {
                    c_bg_blue.update(cx, |c, cx| {
                        c.set_background_mode(BackgroundMode::chroma_blue(), cx)
                    });
                }),
            );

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
            "OBS:",
            obs_visual_ms,
            ACCENT_GREEN,
            &ctrl,
            AppController::adjust_obs_visual_offset_ms,
            AppController::reset_obs_visual_offset_ms,
        );

        let card_obs = dock_card("OBS CAPTURE & VIEWONLY")
            .child(bg_row)
            .child(res_row)
            .child(geometry)
            .children(
                geometry_help.map(|text| div().text_xs().text_color(rgb(ACCENT_CYAN)).child(text)),
            )
            .child(obs_offset_row)
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .overflow_hidden()
                    .child(status),
            );

        div()
            .w_full()
            .bg(rgb(BG_BAR))
            .border_t_1()
            .border_color(rgb(BORDER_SUBTLE))
            .p_2()
            .flex()
            .flex_wrap()
            .gap_2()
            .child(card_midi_inst)
            .child(card_fx)
            .child(card_curves_theme)
            .child(card_obs)
    }
}

impl Render for ControlWindowView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let hud_hidden = self.controller.read(cx).is_hud_hidden();

        let mut root = div()
            .id("midiseokey-control-root")
            .track_focus(&self.focus_handle)
            .key_context("MidiseokeyControl")
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_key_up(cx.listener(Self::handle_key_up))
            .on_modifiers_changed(cx.listener(Self::handle_modifiers_changed))
            // GPUI 0.3 keeps keyboard hover suppression on FileDrop::Entered.
            // Forward the actual drag move as pointer input before hit-testing the drop.
            .on_drag_move::<ExternalPaths>(|drag, window, cx| {
                if window.last_input_was_keyboard() {
                    let event = drag.event.clone();
                    window.defer(cx, move |window, cx| {
                        if cx.has_active_drag() && window.last_input_was_keyboard() {
                            window.dispatch_event(gpui::PlatformInput::MouseMove(event), cx);
                        }
                    });
                }
            })
            .on_drop(cx.listener(|view, files: &ExternalPaths, _, cx| {
                view.controller.update(cx, |ctrl, cx| {
                    ctrl.open_midi_selection(midi_selection(files.paths()), cx);
                });
            }))
            .size_full()
            .bg(rgb(BG_APP))
            .text_color(rgb(TEXT_PRIMARY))
            .flex()
            .flex_col()
            .relative();

        if let Some(panel) = &self.audio_panel {
            return root.child(self.render_audio(panel, cx));
        }

        if let Some(message) = self.controller.read(cx).smf_open_error() {
            let controller = self.controller.clone();
            root = root.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .bg(rgb(0x2B1F0A))
                    .text_xs()
                    .text_color(rgb(ACCENT_AMBER))
                    .child(
                        pill_btn("dismiss-midi-error", "Dismiss", false, ACCENT_AMBER)
                            .on_click(move |_, _, cx| {
                                controller.update(cx, AppController::dismiss_smf_error);
                            }),
                    )
                    .child(message.to_owned()),
            );
        }
        if hud_hidden {
            let c_show = self.controller.clone();
            root = root
                .child(
                    div()
                        .flex_1()
                        .w_full()
                        .child(piano_visualizer_element(self.controller.clone())),
                )
                .child(
                    div().absolute().top_2().right_2().child(
                        div()
                            .id("hud-restore-pill")
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgba(0x121620BB))
                            .border_1()
                            .border_color(rgba(0xFFFFFF22))
                            .text_xs()
                            .text_color(rgb(TEXT_MUTED))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(BG_BTN_HOVER)).text_color(rgb(TEXT_PRIMARY)))
                            .on_click(move |_, _, cx| {
                                c_show.update(cx, |c, cx| c.toggle_hud_hidden(cx));
                            })
                            .child("Show HUD [Esc]"),
                    ),
                );
            return root;
        }

        root = root.child(self.render_top_bar(cx));
        if let Some(banner) = self.render_crash_recovery_banner(cx) {
            root = root.child(banner);
        }
        root = root
            .child(self.render_minimap_seekbar(cx))
            .child(
                div()
                    .flex_1()
                    .w_full()
                    .min_h(px(220.0))
                    .child(piano_visualizer_element(self.controller.clone())),
            )
            .child(self.render_studio_dock(cx));

        root
    }
}

fn dock_card(title: &'static str) -> Div {
    div()
        .flex_1()
        .min_w(px(270.0))
        .bg(rgb(BG_CARD))
        .border_1()
        .border_color(rgb(BORDER_SUBTLE))
        .rounded_lg()
        .px_2()
        .py_2()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_xs()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(rgb(TEXT_MUTED))
                .child(title),
        )
}

fn pill_btn(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    active: bool,
    accent_hex: u32,
) -> Stateful<Div> {
    let mut el = div()
        .id(id)
        .px_2()
        .py_1()
        .rounded_md()
        .border_1()
        .text_xs()
        .cursor_pointer();
    if active {
        el = el
            .bg(rgb(0x222A3A))
            .border_color(rgb(accent_hex))
            .text_color(rgb(accent_hex))
            .font_weight(gpui::FontWeight::SEMIBOLD);
    } else {
        el = el
            .bg(rgb(BG_BTN))
            .border_color(rgb(BORDER_SUBTLE))
            .text_color(rgb(TEXT_PRIMARY))
            .hover(|s| s.bg(rgb(BG_BTN_HOVER)));
    }
    el.child(label.into())
}

fn render_offset_stepper(
    id_prefix: &'static str,
    label: &'static str,
    offset_ms: f32,
    accent_hex: u32,
    controller: &Entity<AppController>,
    on_step: fn(&mut AppController, f32, &mut Context<AppController>),
    on_reset: fn(&mut AppController, &mut Context<AppController>),
) -> Div {
    let c_m10 = controller.clone();
    let c_m1 = controller.clone();
    let c_rst = controller.clone();
    let c_p1 = controller.clone();
    let c_p10 = controller.clone();
    let non_zero = offset_ms.is_finite() && offset_ms.round() as i32 != 0;

    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_1()
        .child(div().text_xs().text_color(rgb(TEXT_MUTED)).child(label))
        .child(
            pill_btn(
                SharedString::from(format!("{id_prefix}-m10")),
                "-10",
                false,
                accent_hex,
            )
            .on_click(move |_, _, cx| {
                c_m10.update(cx, |c, cx| on_step(c, -10.0, cx));
            }),
        )
        .child(
            pill_btn(
                SharedString::from(format!("{id_prefix}-m1")),
                "-1",
                false,
                accent_hex,
            )
            .on_click(move |_, _, cx| {
                c_m1.update(cx, |c, cx| on_step(c, -1.0, cx));
            }),
        )
        .child(
            pill_btn(
                SharedString::from(format!("{id_prefix}-reset")),
                format_offset_ms(offset_ms),
                non_zero,
                accent_hex,
            )
            .on_click(move |_, _, cx| {
                c_rst.update(cx, on_reset);
            }),
        )
        .child(
            pill_btn(
                SharedString::from(format!("{id_prefix}-p1")),
                "+1",
                false,
                accent_hex,
            )
            .on_click(move |_, _, cx| {
                c_p1.update(cx, |c, cx| on_step(c, 1.0, cx));
            }),
        )
        .child(
            pill_btn(
                SharedString::from(format!("{id_prefix}-p10")),
                "+10",
                false,
                accent_hex,
            )
            .on_click(move |_, _, cx| {
                c_p10.update(cx, |c, cx| on_step(c, 10.0, cx));
            }),
        )
}

fn render_stereo_meter(peak_l: f32, peak_r: f32) -> Div {
    let bar_w = 120.0_f32;
    let w_l = (peak_l.clamp(0.0, 1.0) * bar_w).max(2.0);
    let w_r = (peak_r.clamp(0.0, 1.0) * bar_w).max(2.0);
    let color_l = if peak_l > 0.92 { ACCENT_RED } else { ACCENT_GREEN };
    let color_r = if peak_r > 0.92 { ACCENT_RED } else { ACCENT_GREEN };

    div()
        .flex()
        .items_center()
        .gap_2()
        .child(div().text_xs().text_color(rgb(TEXT_MUTED)).child("L/R"))
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .w(px(bar_w))
                        .h(px(4.0))
                        .rounded_sm()
                        .bg(rgb(0x0F131C))
                        .child(div().w(px(w_l)).h_full().rounded_sm().bg(rgb(color_l))),
                )
                .child(
                    div()
                        .w(px(bar_w))
                        .h(px(4.0))
                        .rounded_sm()
                        .bg(rgb(0x0F131C))
                        .child(div().w(px(w_r)).h_full().rounded_sm().bg(rgb(color_r))),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn paint_minimap_seekbar(
    bounds: Bounds<Pixels>,
    minimap: Option<&NoteDensityMinimap>,
    duration_us: u64,
    current_us: u64,
    loop_a: Option<u64>,
    loop_b: Option<u64>,
    loop_enabled: bool,
    window: &mut Window,
) {
    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);
    let w = f32::from(bounds.size.width).max(1.0);
    let h = f32::from(bounds.size.height).max(1.0);

    // Paint A-B loop range highlight behind density bars.
    if duration_us > 0
        && let (Some(a), Some(b)) = (loop_a, loop_b)
        && b > a
    {
        let x0 = ox + (a as f32 / duration_us as f32).clamp(0.0, 1.0) * w;
        let x1 = ox + (b as f32 / duration_us as f32).clamp(0.0, 1.0) * w;
        let tint = if loop_enabled {
            Hsla::from(GpuiRgba {
                r: 0.06,
                g: 0.72,
                b: 0.50,
                a: 0.22,
            })
        } else {
            Hsla::from(GpuiRgba {
                r: 0.22,
                g: 0.74,
                b: 0.97,
                a: 0.12,
            })
        };
        window.paint_quad(fill(
            Bounds::new(point(px(x0), px(oy)), size(px((x1 - x0).max(2.0)), px(h))),
            tint,
        ));
    }

    // Paint note-density & velocity minimap columns.
    if let Some(map) = minimap
        && !map.buckets.is_empty()
    {
        let n = map.buckets.len() as f32;
        let col_w = (w / n).max(1.0);
        let pad_y = 4.0_f32;
        let max_bar_h = (h - 2.0 * pad_y).max(2.0);
        let progress_ratio = if duration_us > 0 {
            (current_us as f32 / duration_us as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };

        for (i, bucket) in map.buckets.iter().enumerate() {
            if bucket.note_count == 0 {
                continue;
            }
            let frac = (i as f32 + 0.5) / n;
            let bar_h = (bucket.density_norm * max_bar_h).max(2.5);
            let x = ox + (i as f32) * col_w;
            let y = oy + h - pad_y - bar_h;
            let vel = bucket.avg_velocity_norm.clamp(0.0, 1.0);
            let passed = frac <= progress_ratio;
            let color = if passed {
                Hsla::from(GpuiRgba {
                    r: 0.91,
                    g: 0.73 + 0.15 * vel,
                    b: 0.35 + 0.20 * vel,
                    a: 0.85,
                })
            } else {
                Hsla::from(GpuiRgba {
                    r: 0.32 + 0.30 * vel,
                    g: 0.42 + 0.28 * vel,
                    b: 0.58 + 0.25 * vel,
                    a: 0.55,
                })
            };
            window.paint_quad(quad(
                Bounds::new(
                    point(px(x + 0.5), px(y)),
                    size(px((col_w - 1.0).max(1.0)), px(bar_h)),
                ),
                Corners::all(px(1.0)),
                color,
                Edges::all(px(0.0)),
                transparent_black(),
                BorderStyle::Solid,
            ));
        }
    }

    // Paint playhead needle.
    if duration_us > 0 {
        let ratio = (current_us as f32 / duration_us as f32).clamp(0.0, 1.0);
        let needle_x = ox + ratio * w;
        window.paint_quad(fill(
            Bounds::new(point(px(needle_x - 1.0), px(oy)), size(px(2.0), px(h))),
            rgb(ACCENT_GOLD),
        ));
    }
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_and_drop_accept_one_midi_path_without_changing_its_case() -> Result<(), String> {
        for filename in ["Take.mid", "録音 01.MIDI", "take.02.MiD"] {
            let path = PathBuf::from("recordings").join(filename);
            assert_eq!(midi_selection(std::slice::from_ref(&path))?, path);
        }
        assert!(midi_selection(&[]).is_err());
        assert!(midi_selection(&["a.mid".into(), "b.mid".into()]).is_err());
        assert!(midi_selection(&["file.mid.wav".into()]).is_err());
        assert!(midi_selection(&["folder".into()]).is_err());
        Ok(())
    }
}
