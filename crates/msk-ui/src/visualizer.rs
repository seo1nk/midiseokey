//! High-FPS GPU-batched `PianoVisualizerElement` built on `gpui::canvas`,
//! `Window::paint_quad`, `Window::paint_drop_shadows`, and `Window::paint_inset_shadows`.
//!
//! Renders a [`msk_scene::VisualizerScene`] including:
//! - Dark Oklch pedal-responsive background gradient, OBS Transparent 88px horizon glow,
//!   or ChromaKey spill-suppressed solid backdrop
//! - Light strings with per-channel envelopes or classic key-width note bars
//! - Accurate 88-key (`A0`..=`C8`) white & black piano keyboard with active hit highlights
//! - Window-local projection buffers fed by the shared controller timeline.

pub(crate) mod canvas;
mod names;
mod strings;

use crate::controller::{AppController, DEFAULT_KEYBOARD_HEIGHT_RATIO, DisplayTarget, VisualFrame};
use gpui::{
    App, BorderStyle, Bounds, BoxShadow, ColorSpace, Corners, Edges, Entity, Hsla, IntoElement,
    Pixels, Point, Rgba as GpuiRgba, Styled, Window, canvas, linear_color_stop, linear_gradient,
    point, px, quad, size, transparent_black,
};
use self::canvas::{Canvas, Fill};
use msk_core::{ColorTheme, Rgba};
use msk_scene::{
    BackgroundVisual, ProjectableNote, ProjectedNoteBar, SceneError, Viewport, VisualizerProjector, VisualizerScene,
};

pub(crate) use names::paint_names;

pub(crate) struct WindowProjection {
    projector: VisualizerProjector,
    pub scene: VisualizerScene,
}

pub(crate) fn part_swatch(
    style: msk_scene::PartStyle,
    palette: Option<u16>,
    theme: msk_core::ColorThemeId,
) -> impl IntoElement {
    let shape = style.marker_at(palette);
    let color = rgba_to_hsla(style.color_at(&ColorTheme::from_id(theme), palette, 0.6).to_rgba(1.));
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let center = bounds.center();
            strings::marker(window, shape, center.x.into(), center.y.into(), 5., color);
        },
    )
    .size(px(14.))
}

impl WindowProjection {
    pub fn update(
        slot: &mut Option<Self>,
        viewport: Viewport,
        frame: VisualFrame<'_>,
    ) -> Result<(), SceneError> {
        let surface = match slot {
            Some(surface) => surface,
            None => slot.insert(Self {
                projector: VisualizerProjector::new(viewport, frame.config.clone())?,
                scene: VisualizerScene::with_capacity(viewport, 160),
            }),
        };
        if surface.scene.viewport != viewport {
            surface.projector.set_viewport(viewport)?;
        }
        if surface.projector.config() != frame.config {
            surface.projector.set_config(frame.config.clone())?;
        }
        surface.projector.project_with_controls(
            frame.song_notes.iter().copied(),
            frame.song_time,
            frame.live_notes.iter()
                .filter(|note| note.port_id == 0 || frame.visible_channels & (1 << note.channel) != 0)
                .copied()
                .map(|note| {
                    let mut projected = ProjectableNote::from(note);
                    if note.port_id == 0 {
                        projected.part_index = frame.live_styles.len() as u16;
                    } else {
                        if frame.live_styles.len() == 1 {
                            projected.part_index = 0;
                        }
                        if let Some(appearance) = frame.live_styles.get(usize::from(projected.part_index)) {
                            projected.style = appearance.style;
                        }
                    }
                    projected
                }),
            frame.live_time,
            frame.pedal,
            frame.timing,
            &mut surface.scene,
        );
        Ok(())
    }
}

/// Creates a full-size GPU-batched piano visualizer element bound to `controller`.
pub fn piano_visualizer_element(controller: Entity<AppController>) -> impl IntoElement {
    studio_visualizer_element(controller, false)
}

pub(crate) fn studio_visualizer_element(
    controller: Entity<AppController>,
    show_keys: bool,
) -> impl IntoElement {
    display_element(controller, DisplayTarget::Local, show_keys)
}

pub(crate) fn display_element(
    controller: Entity<AppController>,
    target: DisplayTarget,
    show_keys: bool,
) -> impl IntoElement {
    canvas(
        move |bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App| {
            let viewport = Viewport::new(
                f32::from(bounds.size.width),
                f32::from(bounds.size.height),
                DEFAULT_KEYBOARD_HEIGHT_RATIO,
            )
            .ok()?;
            controller.update(cx, |ctrl, _| ctrl.present(target));
            // GPUI keeps this entity with the element in this window across frames.
            let projection = window.use_state(cx, |_, _| None);
            let border = projection.update(cx, |slot, cx| {
                let frame = controller.read(cx).visual_frame(target);
                let border = ColorTheme::from_id(frame.config.theme_id).key_border;
                WindowProjection::update(slot, viewport, frame)
                    .ok()
                    .map(|()| border)
            })?;
            let names = controller.read(cx).names(target);
            Some((projection, border, names))
        },
        move |bounds, state, window, cx| {
            if let Some((projection, key_border, names)) = state {
                projection.update(cx, |slot, cx| {
                    let Some(surface) = slot else {
                        return;
                    };
                    paint_visualizer_scene(bounds, &surface.scene, key_border, window);
                    paint_names(bounds, &mut surface.scene, names, window);
                    if show_keys {
                        paint_shortcuts(bounds, &surface.scene, window, cx);
                    }
                });
            }
        },
    )
    .size_full()
}

fn paint_shortcuts(
    bounds: Bounds<Pixels>,
    scene: &VisualizerScene,
    window: &mut Window,
    cx: &mut App,
) {
    use crate::controller::{PC_KEY_START, PC_KEYS};
    for key in &scene.keys {
        let g = &key.geometry;
        let Some(&label) = g
            .pitch
            .checked_sub(PC_KEY_START)
            .and_then(|i| PC_KEYS.get(usize::from(i)))
        else {
            continue;
        };
        let rect = g.rect;
        if rect.height < 24. || rect.width < 9. {
            continue;
        }
        let mut run = window.text_style().to_run(1);
        run.color = gpui::rgb(if g.is_black { 0xd9deea } else { 0x474c5b }).into();
        let line = window
            .text_system()
            .shape_line(label.into(), px(10.), &[run], None);
        let origin = bounds.origin + point(px(rect.x), px(rect.y + rect.height - 16.));
        let _ = line.paint(
            origin,
            px(13.),
            gpui::TextAlign::Center,
            Some(px(rect.width)),
            window,
            cx,
        );
    }
}

/// Paints a complete [`VisualizerScene`] into `window` within `bounds` using batched
/// `paint_quad`, `paint_drop_shadows`, and `paint_inset_shadows` primitives.
pub fn paint_visualizer_scene(
    bounds: Bounds<Pixels>,
    scene: &VisualizerScene,
    key_border: Rgba,
    window: &mut Window,
) {
    paint_scene(bounds, scene, key_border, window);
}

pub(crate) fn paint_scene(
    bounds: Bounds<Pixels>,
    scene: &VisualizerScene,
    key_border: Rgba,
    canvas: &mut impl Canvas,
) {
    let origin_x = f32::from(bounds.origin.x);
    let origin_y = f32::from(bounds.origin.y);
    let field = scene.viewport.keyboard_top_y();
    let pixel = canvas.pixel();
    let spill_suppressed = scene.spill_suppressed;
    let is_transparent_mode = matches!(scene.background, BackgroundVisual::Transparent { .. });

    // 1. Background & Sustain Pedal Ambient Layer
    match scene.background {
        BackgroundVisual::DarkGradient {
            top_rgba,
            bottom_rgba,
        } => {
            let bg = Fill::oklab(rgba_to_hsla(top_rgba), rgba_to_hsla(bottom_rgba), 1.0);
            canvas.quad(bounds, Corners::default(), bg);
        }
        BackgroundVisual::Transparent { horizon_glow, .. } => {
            // Upper playfield stays 100% untouched (alpha = 0.0 for OBS overlay).
            // Only paint the localized 88px horizon glow band above the keyboard when pedal > 0.
            if horizon_glow.bottom_rgba_premul.a > 0.002 && horizon_glow.rect.height > 0.5 {
                let glow_bounds = local_rect_to_bounds(origin_x, origin_y, horizon_glow.rect);
                let bottom_straight = premul_to_straight_hsla(horizon_glow.bottom_rgba_premul);
                let top_clear = bottom_straight.opacity(0.0);
                let grad = Fill::oklab(top_clear, bottom_straight, 1.0);
                canvas.quad(glow_bounds, Corners::default(), grad);
            }
        }
        BackgroundVisual::ChromaKeySolid { key_rgba, .. } => {
            canvas.quad(bounds, Corners::default(), rgba_to_hsla(key_rgba).into());
        }
    }

    // 2. Note Bars — Analytical Outer Glow Pass (disabled in ChromaKey mode to eliminate color spill)
    if !spill_suppressed {
        for bar in &scene.note_bars {
            if bar.trace.is_some()
                || bar.outer_glow_radius_px <= 0.1
                || bar.outer_glow_rgba.a <= 0.002
            {
                continue;
            }
            let bar_bounds = steady(origin_x, origin_y, bar, field, pixel);
            let glow_hsla = if is_transparent_mode {
                premul_to_straight_hsla(bar.outer_glow_rgba)
            } else {
                rgba_to_hsla(bar.outer_glow_rgba)
            };
            let shadow = BoxShadow {
                color: glow_hsla,
                offset: point(px(0.0), px(0.0)),
                blur_radius: px(bar.outer_glow_radius_px),
                spread_radius: px(1.0),
                inset: false,
            };
            canvas.shadow(bar_bounds, Corners::all(px(bar.corner_radius_px)), shadow);
        }
    }

    if scene
        .note_bars
        .first()
        .is_some_and(|bar| bar.trace.is_some())
    {
        let playfield = Bounds::new(
            bounds.origin,
            size(bounds.size.width, px(scene.viewport.keyboard_top_y())),
        );
        canvas.clipped(playfield, |canvas| {
            for bar in &scene.note_bars {
                if let Some(trace) = &bar.trace {
                    strings::paint_string(canvas, origin_x, origin_y + field, bar, trace, spill_suppressed);
                }
            }
        });
    } else {
        // 3. Note Bars — Rounded Body with Velocity-Linked Gradient & Inner Specular Edge
        for bar in &scene.note_bars {
            let bar_bounds = steady(origin_x, origin_y, bar, field, pixel);
            let radii = Corners::all(px(bar.corner_radius_px));
            let fill_hsla = rgba_to_hsla(bar.fill_rgba);
            let highlight_hsla = rgba_to_hsla(bar.inner_highlight_rgba);

            canvas.quad(bar_bounds, radii, Fill::oklab(highlight_hsla, fill_hsla, 0.35));

            // In ChromaKey spill-suppression mode (or active hit), add crisp inner luminance
            // without translucent outer halo bleeding into the green/blue key background.
            if (spill_suppressed || bar.is_active_hit) && bar.rect.height >= 4.0 {
                let inset_shadow = BoxShadow {
                    color: highlight_hsla.opacity(if spill_suppressed { 0.65 } else { 0.38 }),
                    offset: point(px(0.0), px(0.0)),
                    blur_radius: px(3.0),
                    spread_radius: px(0.5),
                    inset: true,
                };
                canvas.shadow(bar_bounds, radii, inset_shadow);
            }
        }
    }

    // 4. Keyboard Horizon Seam (1px crisp bar directly above the 88 keys)
    let y_key = scene.viewport.keyboard_top_y();
    let seam_bounds = Bounds::new(
        point(px(origin_x), px(origin_y + (y_key - 1.5).max(0.0))),
        size(px(scene.viewport.width), px(1.5)),
    );
    let seam_color = if spill_suppressed {
        Hsla::from(GpuiRgba {
            r: 0.14,
            g: 0.14,
            b: 0.16,
            a: 1.0,
        })
    } else {
        Hsla::from(GpuiRgba {
            r: 0.28 + 0.30 * scene.pedal_smoothed,
            g: 0.28 + 0.25 * scene.pedal_smoothed,
            b: 0.34 + 0.18 * scene.pedal_smoothed,
            a: 0.65,
        })
    };
    canvas.quad(seam_bounds, Corners::default(), seam_color.into());

    // 5. Piano Keyboard — 52 White Keys Pass
    let border_hsla = rgba_to_hsla(key_border);
    let white_radii = Corners {
        top_left: px(0.0),
        top_right: px(0.0),
        bottom_right: px(3.0),
        bottom_left: px(3.0),
    };

    for key in scene.keys.iter().filter(|k| !k.geometry.is_black) {
        let key_bounds = local_rect_to_bounds(origin_x, origin_y, key.geometry.rect);
        let fill_hsla = rgba_to_hsla(key.fill_rgba);

        if key.pressed && !spill_suppressed && key.glow_rgba.a > 0.002 {
            let glow_hsla = if is_transparent_mode {
                premul_to_straight_hsla(key.glow_rgba)
            } else {
                rgba_to_hsla(key.glow_rgba)
            };
            let shadow = BoxShadow {
                color: glow_hsla,
                offset: point(px(0.0), px(-2.0)),
                blur_radius: px(10.0),
                spread_radius: px(1.0),
                inset: false,
            };
            canvas.shadow(key_bounds, white_radii, shadow);
        }

        let key_bg = if key.pressed {
            Fill::srgb(fill_hsla, pressed_white_bottom(fill_hsla, spill_suppressed), 1.0)
        } else {
            let bottom_tint = Hsla::from(GpuiRgba {
                r: (key.fill_rgba.r * 0.90).clamp(0.0, 1.0),
                g: (key.fill_rgba.g * 0.90).clamp(0.0, 1.0),
                b: (key.fill_rgba.b * 0.92).clamp(0.0, 1.0),
                a: 1.0,
            });
            Fill::srgb(fill_hsla, bottom_tint, 1.0)
        };

        canvas.bordered(
            key_bounds,
            white_radii,
            key_bg,
            Edges {
                top: px(0.0),
                right: px(1.0),
                bottom: px(1.0),
                left: px(0.0),
            },
            border_hsla,
        );
    }

    // 6. Piano Keyboard — 36 Black Keys Pass (painted cleanly above white keys)
    let black_radii = Corners {
        top_left: px(0.0),
        top_right: px(0.0),
        bottom_right: px(2.5),
        bottom_left: px(2.5),
    };
    let black_border = Hsla::from(GpuiRgba {
        r: 0.03,
        g: 0.03,
        b: 0.04,
        a: 1.0,
    });

    for key in scene.keys.iter().filter(|k| k.geometry.is_black) {
        let key_bounds = local_rect_to_bounds(origin_x, origin_y, key.geometry.rect);
        let fill_hsla = rgba_to_hsla(key.fill_rgba);

        if key.pressed && !spill_suppressed && key.glow_rgba.a > 0.002 {
            let glow_hsla = if is_transparent_mode {
                premul_to_straight_hsla(key.glow_rgba)
            } else {
                rgba_to_hsla(key.glow_rgba)
            };
            let shadow = BoxShadow {
                color: glow_hsla,
                offset: point(px(0.0), px(-1.0)),
                blur_radius: px(8.0),
                spread_radius: px(1.0),
                inset: false,
            };
            canvas.shadow(key_bounds, black_radii, shadow);
        }

        let key_bg = if key.pressed {
            fill_hsla.into()
        } else {
            let sheen = Hsla::from(GpuiRgba {
                r: (key.fill_rgba.r + 0.07).clamp(0.0, 1.0),
                g: (key.fill_rgba.g + 0.07).clamp(0.0, 1.0),
                b: (key.fill_rgba.b + 0.09).clamp(0.0, 1.0),
                a: 1.0,
            });
            Fill::srgb(fill_hsla, sheen, 0.85)
        };

        canvas.bordered(
            key_bounds,
            black_radii,
            key_bg,
            Edges::all(px(0.75)),
            black_border,
        );
    }
    strings::paint_contacts(canvas, origin_x, origin_y, scene);
}

/// Keeps the length of a moving bar while both of its ends are in view. Rounded
/// on their own, they would make it a pixel longer and shorter in turn.
fn steady(x: f32, y: f32, bar: &ProjectedNoteBar, field: f32, pixel: f32) -> Bounds<Pixels> {
    let mut bounds = local_rect_to_bounds(x, y, bar.rect);
    let (top, bottom) = (bar.rect.y > 0., bar.rect.bottom() < field);
    let strike = px(bar.strike_row(y + field, pixel) * pixel);
    let height = px((bar.rect.height / pixel).round().max(1.) * pixel);
    match (bar.rising, top, bottom) {
        (true, true, true) => (bounds.origin.y, bounds.size.height) = (strike, height),
        (false, true, true) => (bounds.origin.y, bounds.size.height) = (strike - height, height),
        // One end is beyond the edge. The strike still follows the others.
        (true, true, false) => {
            bounds.size.height = bounds.bottom() - strike;
            bounds.origin.y = strike;
        }
        (false, false, true) => bounds.size.height = strike - bounds.origin.y,
        _ => {}
    }
    bounds
}

#[inline]
fn local_rect_to_bounds(origin_x: f32, origin_y: f32, rect: msk_scene::Rect) -> Bounds<Pixels> {
    Bounds::new(
        point(px(origin_x + rect.x), px(origin_y + rect.y)),
        size(px(rect.width.max(0.5)), px(rect.height.max(0.5))),
    )
}

#[inline]
fn rgba_to_hsla(c: Rgba) -> Hsla {
    Hsla::from(GpuiRgba {
        r: c.r.clamp(0.0, 1.0),
        g: c.g.clamp(0.0, 1.0),
        b: c.b.clamp(0.0, 1.0),
        a: c.a.clamp(0.0, 1.0),
    })
}

#[inline]
fn premul_to_straight_hsla(c: Rgba) -> Hsla {
    let a = c.a.clamp(0.0, 1.0);
    if a <= 1e-4 {
        return transparent_black();
    }
    Hsla::from(GpuiRgba {
        r: (c.r / a).clamp(0.0, 1.0),
        g: (c.g / a).clamp(0.0, 1.0),
        b: (c.b / a).clamp(0.0, 1.0),
        a,
    })
}

fn pressed_white_bottom(fill: Hsla, chroma_key: bool) -> Hsla {
    if chroma_key { fill } else { fill.opacity(0.92) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use msk_scene::{LiveNoteSpan, VisualizerConfig};

    #[test]
    fn chroma_key_keeps_pressed_white_key_opaque() {
        let fill = rgba_to_hsla(Rgba::new(0.4, 0.6, 0.9, 1.0));
        assert_eq!(pressed_white_bottom(fill, true).a, 1.0);
        assert_eq!(pressed_white_bottom(fill, false).a, 0.92);
    }

    #[test]
    fn both_windows_use_song_part_colors_and_markers_on_a_shared_channel() -> Result<(), SceneError>
    {
        use msk_scene::{ColoringMode, VisualizerConfig, strings::Marker};
        let config = VisualizerConfig {
            coloring_mode: ColoringMode::Part,
            ..Default::default()
        };
        let notes = [0, 1].map(|part_index| ProjectableNote {
            computer: false,
            style: Default::default(),
            start_us: 0,
            end_us: Some(1_000_000),
            track_index: part_index + 2,
            part_index,
            channel: 5,
            pitch: 60,
            velocity_norm: 0.7,
        });
        let mut appearances = Vec::new();
        for (w, h) in [(960., 720.), (1920., 360.)] {
            let mut surface = None;
            let frame = VisualFrame {
                config: &config,
                song_notes: &notes,
                song_time: Some(500_000),
                visible_channels: 0,
                live_styles: &[],
                live_notes: &[],
                live_time: 0,
                pedal: 0.,
                timing: Default::default(),
            };
            WindowProjection::update(&mut surface, Viewport::new(w, h, 0.2)?, frame)?;
            let bars: Vec<_> = surface
                .iter()
                .flat_map(|s| &s.scene.note_bars)
                .map(|b| (b.track_index, b.trace.map(|t| t.marker), b.fill_rgba))
                .collect();
            assert_eq!(bars.len(), 2);
            assert_eq!((bars[0].0, bars[0].1), (2, Some(Marker::Round)));
            assert_eq!((bars[1].0, bars[1].1), (3, Some(Marker::Square)));
            assert_ne!(bars[0].2, bars[1].2);
            appearances.push(bars);
        }
        assert_eq!(appearances[0], appearances[1]);
        Ok(())
    }

    #[test]
    fn song_midi_and_computer_lanes_agree_across_windows() -> Result<(), SceneError> {
        use crate::controller::Appearance;
        use msk_scene::{LiveNoteStateTracker, StringTiming, strings::Marker};
        let config = VisualizerConfig::default();
        let mut styles = [Appearance::default()];
        styles[0].style.marker = Some(Marker::Diamond);
        let mut live = [0, 1].map(|port_id| LiveNoteSpan {
            port_id,
            start_us: 100_000,
            end_us: None,
            physical_start_us: 100_000,
            physical_end_us: None,
            channel: 0,
            pitch: 60,
            velocity_norm: 0.8,
        });
        let mut song = ProjectableNote::from(live[1]);
        song.style.marker = Some(Marker::Square);
        song.end_us = Some(1_000_000);
        let mut tracker = LiveNoteStateTracker::new();
        tracker.apply_event(msk_core::TimestampedMidiEvent::control_change(200_000, 0, 11, 32, 1, 0));
        let mut windows = Vec::new();
        for (width, height) in [(960., 720.), (1920., 360.)] {
            live.reverse();
            let frame = VisualFrame {
                config: &config,
                song_notes: &[song],
                song_time: Some(500_000),
                visible_channels: u16::MAX,
                live_styles: &styles,
                live_notes: &live,
                live_time: 500_000,
                pedal: 0.,
                timing: StringTiming {
                    live: Some(tracker.controls()),
                    computer: Some(tracker.computer_controls()),
                    ..Default::default()
                },
            };
            let mut surface = None;
            WindowProjection::update(&mut surface, Viewport::new(width, height, 0.2)?, frame)?;
            let scene = surface.as_ref().map(|s| &s.scene);
            assert!(scene.is_some());
            if let Some(scene) = scene {
                let parts = &scene.contacts;
                assert_eq!(parts.len(), 3);
                assert_eq!(scene.note_bars.len(), 3);
                assert!(!parts[0].live && parts[1].live && !parts[1].computer && parts[2].computer);
                assert_eq!(parts[0].marker, Marker::Square);
                assert_eq!(parts[1].marker, Marker::Diamond);
                assert!(parts[1].power < parts[2].power);
                assert_eq!(parts[0].power, parts[2].power);
                // The song keeps the whole key. Live parts share its right half.
                let [song, midi, computer] = [0, 1, 2].map(|i| (parts[i].x, parts[i].width));
                assert!((midi.0 - song.0 - song.1 * 0.5).abs() < 0.001);
                assert!((midi.0 + midi.1 - computer.0).abs() < 0.001);
                assert!((computer.0 + computer.1 - song.0 - song.1).abs() < 0.001);
                for part in parts {
                    assert!(scene.note_bars.iter().any(|bar| {
                        bar.rect.x == part.x && bar.rect.width == part.width
                            && bar.trace.is_some_and(|t| t.live == part.live
                                && t.computer == part.computer && t.marker == part.marker)
                    }));
                }
                windows.push(parts.iter().map(|p| (p.marker, p.color, p.power)).collect::<Vec<_>>());
            }
        }
        assert_eq!(windows[0], windows[1]);
        Ok(())
    }

    #[test]
    fn two_windows_reuse_independent_layouts_and_read_the_same_live_frame() -> Result<(), SceneError>
    {
        use crate::controller::Appearance;
        use msk_scene::{PartStyle, strings::Marker};
        let config = VisualizerConfig::default();
        let style = PartStyle {
            marker: Some(Marker::Diamond),
            color: Some(msk_core::Oklch::new(0.67, 0.13, 185.)),
        };
        let live_styles = [Appearance { style, ..Default::default() }];
        let live = [LiveNoteSpan {
            port_id: 1,
            start_us: 100,
            end_us: None,
            physical_start_us: 100,
            physical_end_us: None,
            channel: 15,
            pitch: 60,
            velocity_norm: 0.5,
        }];
        let frame = || VisualFrame {
            config: &config,
            song_notes: &[],
            song_time: None,
            visible_channels: u16::MAX,
            live_styles: &live_styles,
            live_notes: &live,
            live_time: 500_100,
            pedal: 0.6,
            timing: Default::default(),
        };
        let wide = Viewport::new(1920.0, 360.0, 0.2)?;
        let tall = Viewport::new(960.0, 720.0, 0.2)?;
        let (mut control, mut obs) = (None, None);
        WindowProjection::update(&mut control, tall, frame())?;
        let ptr = control.as_ref().map(|c| c.scene.note_bars.as_ptr());
        WindowProjection::update(&mut obs, wide, frame())?;
        WindowProjection::update(&mut control, tall, frame())?;
        assert!(control.is_some() && obs.is_some());
        if let (Some(c), Some(o)) = (&control, &obs) {
            assert_eq!(ptr, Some(c.scene.note_bars.as_ptr()));
            assert_eq!(c.scene.viewport, tall);
            assert_eq!(o.scene.viewport, wide);
            assert_eq!(c.scene.pedal_smoothed, o.scene.pedal_smoothed);
            assert_eq!(c.scene.visual_time_us, o.scene.visual_time_us);
            let control_bar = &c.scene.note_bars[0];
            let obs_bar = &o.scene.note_bars[0];
            assert_eq!(control_bar.fill_rgba, obs_bar.fill_rgba);
            assert_eq!(control_bar.trace.map(|t| t.marker), Some(Marker::Diamond));
            assert_eq!(obs_bar.trace.map(|t| t.marker), Some(Marker::Diamond));
            assert_eq!(
                control_bar.fill_rgba,
                style.color_at(&ColorTheme::from_id(config.theme_id), None, control_bar.visual_velocity).to_rgba(1.)
            );
            assert_eq!(
                c.scene.note_bars[0].rect.height,
                2.0 * o.scene.note_bars[0].rect.height
            );
        }
        for (window, viewport) in [(&mut control, tall), (&mut obs, wide)] {
            let mut hidden = frame();
            hidden.visible_channels = 0;
            WindowProjection::update(window, viewport, hidden)?;
            assert!(window.as_ref().is_some_and(|w| w.scene.note_bars.is_empty()));
            WindowProjection::update(window, viewport, frame())?;
            assert!(window.as_ref().is_some_and(|w| w.scene.note_bars.len() == 1));
        }
        Ok(())
    }
}
