//! Sleek, modern dark studio control window (`ControlWindowView`).
//!
//! Hosts the full interactive workspace while keeping the separated [`crate::ViewOnlyWindowView`]
//! completely free of UI chrome for OBS streaming and recording.

mod audio_panel;
mod dock;
mod effects;
mod export;
mod icons;
mod inputs;
mod part_name;
mod part_style;
mod mixer;
mod song_parts;
mod reassign;
mod recording;
mod sound;
mod sound_files;
mod transport;

use crate::controller::SoundLevel;
use dock::Tab;

use crate::controller::{
    AppController, InstrumentChoice, InstrumentSelection, PLAYBACK_SPEED_PRESETS, ViewOnlyPreset, format_offset_ms,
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

pub(crate) fn is_save_recent(event: &KeyDownEvent, cx: &App) -> bool {
    let modifiers = event.keystroke.modifiers;
    !event.is_held
        && event.keystroke.key.eq_ignore_ascii_case("s")
        && modifiers.secondary(cx)
        && modifiers.number_of_modifiers() == 1
}

const BG_APP: u32 = 0x0B0D12;
const BG_BAR: u32 = 0x121620;
const BG_CARD: u32 = 0x171C28;
const BG_BTN: u32 = 0x252E3D;
const BG_BTN_HOVER: u32 = 0x2A3346;
const BORDER_SUBTLE: u32 = 0x30394B;
const TEXT_PRIMARY: u32 = 0xF1F5F9;
const TEXT_MUTED: u32 = 0xA8B3C5;
const ACCENT_GOLD: u32 = 0xEFBE68;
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
    tab: Tab,
    response_channel: Option<usize>,
    show_keys: Option<bool>,
    part_drag: Option<mixer::PartDrag>,
    show_song_parts: Option<bool>,
    part_style: Option<part_style::Editor>,
    dragging: Option<(SoundLevel, Bounds<Pixels>)>,
    /// Whose rack the Instruments and Effects tabs change. None is the shared one.
    instrument_part: Option<msk_core::part::PartId>,
    #[cfg(target_os = "macos")]
    au_page: usize,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    vst3_page: usize,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    effect_page: usize,
    /// Marked for a moment, until the task ends.
    moved_effect: Option<(u8, gpui::Task<()>)>,
    capture_edit: Option<(CaptureField, String)>,
    picking_file: bool,
    renaming: Option<sound_files::Renaming>,
    audio_panel: Option<audio_panel::AudioPanel>,
    assignments: Option<inputs::Assignments>,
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
        // Input assignments may reconnect while GPUI suspends this window.
        let visibility = window.observe_window_visibility(|state, window, _| {
            if state == gpui::WindowVisibility::Visible {
                window.refresh();
            }
        });
        let activation = cx.observe_window_activation(window, |view, window, cx| {
            if !window.is_window_active() {
                view.capture_edit = None;
                view.dragging = None;
                view.part_drag = None;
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
            tab: Tab::Sound,
            response_channel: None,
            show_keys: None,
            part_drag: None,
            show_song_parts: None,
            part_style: None,
            dragging: None,
            instrument_part: None,
            #[cfg(target_os = "macos")]
            au_page: 0,
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            vst3_page: 0,
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            effect_page: 0,
            moved_effect: None,
            capture_edit: None,
            picking_file: false,
            renaming: None,
            audio_panel: None,
            assignments: None,
            _subscriptions: vec![sub, display, visibility, activation, blur],
        }
    }

    fn prompt_for_midi(&mut self, cx: &mut Context<Self>) {
        self.prompt_for_file("Open MIDI", cx);
    }

    fn prompt_for_file(&mut self, title: &'static str, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.picking_file, true) {
            return;
        }
        self.capture_edit = None;
        self.controller.update(cx, AppController::release_pc_keys);
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(title.into()),
        });
        cx.spawn(async move |this, cx| {
            let selection = match prompt.await {
                Ok(Ok(None)) => None,
                Ok(Ok(Some(paths))) => Some(Ok(paths)),
                Ok(Err(err)) => Some(Err(format!("Cannot open file picker — {err}"))),
                Err(_) => Some(Err("File picker unavailable".into())),
            };
            let _ = this.update(cx, |view, cx| {
                view.picking_file = false;
                match selection {
                    None => {}
                    Some(Ok(paths)) => view.open_files(&paths, cx),
                    Some(Err(problem)) => view
                        .controller
                        .update(cx, |ctrl, cx| ctrl.open_midi_selection(Err(problem), cx)),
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
        if self.assignments.is_some() {
            self.assignment_key(&key, window, cx);
            return;
        }
        if self.audio_panel.is_some() {
            if key == "escape" {
                self.audio_panel = None;
                cx.notify();
            }
            return;
        }
        if self.effect_name_key(&key, window, cx) {
            return;
        }
        let modifiers = event.keystroke.modifiers;
        if self.style_key(&key, modifiers.secondary(cx), cx) {
            return;
        }
        if is_save_recent(event, cx) {
            self.controller.update(cx, AppController::save_recent);
            return;
        }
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
            event.modifiers.shift && self.capture_edit.is_none() && self.audio_panel.is_none()
            && self.assignments.is_none() && !self.editing_hex() && self.renaming.is_none();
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
                            "Unsaved performance · {} MIDI events · {}{}",
                            info.events.len(),
                            if info.assignments.is_empty() { "Single track" } else { "Part names saved" },
                            if info.truncated_tail_bytes > 0 { " · Incomplete ending" } else { "" }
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
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(Self::handle_seekbar_mouse_down),
            )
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

    /// Scans for instruments and effects alike.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn vst3_scan_buttons(&self, cx: &Context<Self>) -> Vec<Stateful<Div>> {
        let button = |id: &'static str, label: &'static str, color, retry_failed| {
            pill_btn(id, label, false, color).on_click(cx.listener(move |view, _, _, cx| {
                view.vst3_page = 0;
                view.effect_page = 0;
                view.controller.update(cx, |controller, cx| {
                    controller.scan_vst3_plugins(retry_failed, cx)
                });
            }))
        };
        let mut buttons = vec![button("scan-vst3", "Scan VST3", ACCENT_CYAN, false)];
        if self.controller.read(cx).vst3_catalog().can_retry {
            buttons.push(button("retry-vst3", "Retry failed VST3", TEXT_MUTED, true));
        }
        buttons
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn render_vst3_picker(&self, cx: &Context<Self>) -> Div {
        const PAGE_SIZE: usize = 3;
        let controller = self.controller.read(cx);
        let catalog = controller.vst3_catalog();
        let mut row = div().flex().flex_wrap().items_center().gap_1();
        if !catalog.scanning {
            row = row.children(self.vst3_scan_buttons(cx));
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
                let choice = InstrumentChoice::Vst3(desc.clone());
                let name: String = desc.name.chars().take(24).collect();
                row = row.child(
                    pill_btn(
                        SharedString::from(format!("vst3-inst-{index}")),
                        format!("VST3 {name}"),
                        choice.is(self.current_instrument(cx)),
                        ACCENT_CYAN,
                    )
                    .on_click(cx.listener(move |v, _, _, cx| v.choose_instrument(&choice, cx))),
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
        if self
            .current_instrument(cx)
            .is_some_and(|i| *i != InstrumentSelection::BuiltInPiano)
        {
            let part = self.instrument_part.clone();
            if let Some(open) = controller.editor_open(part.as_ref()) {
                let ctrl = self.controller.clone();
                row = row.child(
                    pill_btn(
                        "vst3-editor",
                        if open { "Close Editor" } else { "Open Editor" },
                        open,
                        ACCENT_GOLD,
                    )
                    .on_click(move |_, _, cx| {
                        ctrl.update(cx, |ctrl, cx| ctrl.toggle_editor(part.clone(), 0, cx))
                    }),
                );
            } else if controller.instrument_problem_text(part.as_ref()).is_none() {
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
}

impl Render for ControlWindowView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let hud_hidden = self.controller.read(cx).is_hud_hidden();
        if hud_hidden || self.part_style.as_ref().is_some_and(|e| {
            self.controller.read(cx).style_info(&e.target).is_none()
        }) {
            self.part_style = None;
        }

        let mut root = div()
            .id("midiseokey-control-root")
            .track_focus(&self.focus_handle)
            .key_context("MidiseokeyControl")
            .on_mouse_move(cx.listener(Self::drag_level))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|v, _, _, _| { v.dragging = None; v.part_drag = None; }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|v, _, _, _| { v.dragging = None; v.part_drag = None; }),
            )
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
                view.open_files(files.paths(), cx);
            }))
            .size_full()
            .bg(rgb(BG_APP))
            .text_color(rgb(TEXT_PRIMARY))
            .flex()
            .flex_col()
            .relative();

        if let Some(panel) = &self.assignments {
            return root.child(self.render_assignments(panel, cx));
        }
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
                        pill_btn("dismiss-midi-error", "Dismiss", false, ACCENT_AMBER).on_click(
                            move |_, _, cx| {
                                controller.update(cx, AppController::dismiss_smf_error);
                            },
                        ),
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
                    row()
                        .absolute()
                        .top_2()
                        .right_2()
                        .gap_2()
                        .text_xs()
                        .when_some(
                            self.controller.read(cx).recording_notice(),
                            |row, message| {
                                row.child(
                                    div()
                                        .px_2()
                                        .py_1()
                                        .rounded_md()
                                        .bg(rgb(BG_BAR))
                                        .max_w(px(440.))
                                        .truncate()
                                        .child(message.to_owned()),
                                )
                            },
                        )
                        .child(
                            self.recent_button(cx)
                                .h(px(28.))
                                .px_2()
                                .bg(rgba(0x121620BB))
                                .border_1()
                                .border_color(rgba(0xFFFFFF22)),
                        )
                        .child(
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
                                .child("Show controls  ·  Esc"),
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
            .child(div().flex_1().w_full().min_h(px(96.0)).child(
                crate::visualizer::studio_visualizer_element(
                    self.controller.clone(),
                    self.key_guide_enabled(cx) && !self.controller.read(cx).playing_requested(),
                ),
            ))
            .child(self.render_studio_dock(cx));

        root
    }
}

struct Hint(SharedString);

impl Render for Hint {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .rounded_md()
            .px_3()
            .py_2()
            .bg(rgb(BG_BTN))
            .border_1()
            .border_color(rgb(BORDER_SUBTLE))
            .max_w(px(440.))
            .text_xs()
            .text_color(rgb(TEXT_PRIMARY))
            .child(self.0.clone())
    }
}

fn hint(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> gpui::AnyView {
    let text = text.into();
    move |_, cx| cx.new(|_| Hint(text.clone())).into()
}

fn row() -> Div {
    div().flex().items_center()
}
fn column() -> Div {
    div().flex().flex_col()
}
fn divider() -> Div {
    div()
        .flex_none()
        .mx_1()
        .w(px(1.))
        .h(px(18.))
        .bg(rgb(BORDER_SUBTLE))
}
fn caption(text: impl Into<SharedString>) -> Div {
    div()
        .text_xs()
        .text_color(rgb(TEXT_MUTED))
        .child(text.into())
}
/// The knob is on the right and the track is lit while on.
fn switch(id: impl Into<gpui::ElementId>, on: bool) -> Stateful<Div> {
    row()
        .id(id)
        .flex_none()
        .w(px(30.))
        .h(px(18.))
        .px(px(2.))
        .rounded_full()
        .border_1()
        .border_color(rgb(if on { ACCENT_GREEN } else { TEXT_MUTED }))
        .when(on, |d| d.justify_end().bg(rgb(ACCENT_GREEN)))
        .cursor_pointer()
        .hover(|s| s.border_color(rgb(TEXT_PRIMARY)))
        .child(
            div()
                .size(px(12.))
                .rounded_full()
                .bg(rgb(if on { TEXT_PRIMARY } else { TEXT_MUTED })),
        )
}
fn action(id: &'static str) -> Stateful<Div> {
    row()
        .id(id)
        .flex_none()
        .px_3()
        .h(px(34.))
        .rounded_md()
        .cursor_pointer()
        .hover(|s| s.bg(rgb(BG_BTN_HOVER)).text_color(rgb(TEXT_PRIMARY)))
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
            .bg(rgb(0x2E3340))
            .border_color(rgb(0x485062))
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
    let color_l = if peak_l > 0.92 {
        ACCENT_RED
    } else {
        ACCENT_GREEN
    };
    let color_r = if peak_r > 0.92 {
        ACCENT_RED
    } else {
        ACCENT_GREEN
    };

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
