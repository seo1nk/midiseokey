//! High-FPS GPU-batched `PianoVisualizerElement` built on `gpui::canvas`,
//! `Window::paint_quad`, `Window::paint_drop_shadows`, and `Window::paint_inset_shadows`.
//!
//! Renders a [`msk_scene::VisualizerScene`] including:
//! - Dark Oklch pedal-responsive background gradient, OBS Transparent 88px horizon glow,
//!   or ChromaKey spill-suppressed solid backdrop
//! - Rounded note bars with velocity-linked vertical gradient & analytical box-shadow glow
//! - Accurate 88-key (`A0`..=`C8`) white & black piano keyboard with active hit highlights
//! - Automatic **0% GPU idle** frame scheduling: only calls `window.request_animation_frame()`
//!   when [`AppController::needs_animation`] is `true`.

use crate::controller::{AppController, DEFAULT_KEYBOARD_HEIGHT_RATIO};
use gpui::{
    App, BorderStyle, Bounds, BoxShadow, ColorSpace, Corners, Edges, Entity, Hsla, IntoElement,
    Pixels, Rgba as GpuiRgba, Styled, Window, canvas, fill, linear_color_stop, linear_gradient,
    point, px, quad, size, transparent_black,
};
use msk_core::{ColorTheme, Rgba};
use msk_scene::{BackgroundVisual, Viewport, VisualizerScene};

/// Creates a full-size GPU-batched piano visualizer element bound to `controller`.
pub fn piano_visualizer_element(controller: Entity<AppController>) -> impl IntoElement {
    canvas(
        move |bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App| {
            let width = f32::from(bounds.size.width).max(1.0);
            let height = f32::from(bounds.size.height).max(1.0);
            let viewport = Viewport::new(width, height, DEFAULT_KEYBOARD_HEIGHT_RATIO)
                .unwrap_or(Viewport {
                    width,
                    height,
                    keyboard_height_ratio: DEFAULT_KEYBOARD_HEIGHT_RATIO,
                });

            let mut scene = VisualizerScene::with_capacity(viewport, 160);
            let (theme_key_border, animate) = controller.update(cx, |ctrl, _cx| {
                ctrl.advance_and_project(viewport, &mut scene);
                let border = ColorTheme::from_id(ctrl.visualizer_config().theme_id).key_border;
                let animate = ctrl.needs_animation();
                (border, animate)
            });

            // Zero-idle GPU policy: request the next VSync frame ONLY while notes, playback,
            // delayed live events, or sustain pedal decay are actively changing.
            if animate {
                window.request_animation_frame();
            }

            (scene, theme_key_border)
        },
        move |bounds: Bounds<Pixels>,
              (scene, key_border): (VisualizerScene, Rgba),
              window: &mut Window,
              _cx: &mut App| {
            paint_visualizer_scene(bounds, &scene, key_border, window);
        },
    )
    .size_full()
}

/// Paints a complete [`VisualizerScene`] into `window` within `bounds` using batched
/// `paint_quad`, `paint_drop_shadows`, and `paint_inset_shadows` primitives.
pub fn paint_visualizer_scene(
    bounds: Bounds<Pixels>,
    scene: &VisualizerScene,
    key_border: Rgba,
    window: &mut Window,
) {
    let origin_x = f32::from(bounds.origin.x);
    let origin_y = f32::from(bounds.origin.y);
    let spill_suppressed = scene.spill_suppressed;
    let is_transparent_mode = matches!(scene.background, BackgroundVisual::Transparent { .. });

    // 1. Background & Sustain Pedal Ambient Layer
    match scene.background {
        BackgroundVisual::DarkGradient {
            top_rgba,
            bottom_rgba,
        } => {
            let bg = linear_gradient(
                180.0,
                linear_color_stop(rgba_to_hsla(top_rgba), 0.0),
                linear_color_stop(rgba_to_hsla(bottom_rgba), 1.0),
            )
            .color_space(ColorSpace::Oklab);
            window.paint_quad(fill(bounds, bg));
        }
        BackgroundVisual::Transparent { horizon_glow, .. } => {
            // Upper playfield stays 100% untouched (alpha = 0.0 for OBS overlay).
            // Only paint the localized 88px horizon glow band above the keyboard when pedal > 0.
            if horizon_glow.bottom_rgba_premul.a > 0.002 && horizon_glow.rect.height > 0.5 {
                let glow_bounds = local_rect_to_bounds(origin_x, origin_y, horizon_glow.rect);
                let bottom_straight = premul_to_straight_hsla(horizon_glow.bottom_rgba_premul);
                let top_clear = bottom_straight.opacity(0.0);
                let grad = linear_gradient(
                    180.0,
                    linear_color_stop(top_clear, 0.0),
                    linear_color_stop(bottom_straight, 1.0),
                )
                .color_space(ColorSpace::Oklab);
                window.paint_quad(fill(glow_bounds, grad));
            }
        }
        BackgroundVisual::ChromaKeySolid { key_rgba, .. } => {
            window.paint_quad(fill(bounds, rgba_to_hsla(key_rgba)));
        }
    }

    // 2. Note Bars — Analytical Outer Glow Pass (disabled in ChromaKey mode to eliminate color spill)
    if !spill_suppressed {
        for bar in &scene.note_bars {
            if bar.outer_glow_radius_px <= 0.1 || bar.outer_glow_rgba.a <= 0.002 {
                continue;
            }
            let bar_bounds = local_rect_to_bounds(origin_x, origin_y, bar.rect);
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
            window.paint_drop_shadows(bar_bounds, Corners::all(px(bar.corner_radius_px)), &[shadow]);
        }
    }

    // 3. Note Bars — Rounded Body with Velocity-Linked Gradient & Inner Specular Edge
    for bar in &scene.note_bars {
        let bar_bounds = local_rect_to_bounds(origin_x, origin_y, bar.rect);
        let radii = Corners::all(px(bar.corner_radius_px));
        let fill_hsla = rgba_to_hsla(bar.fill_rgba);
        let highlight_hsla = rgba_to_hsla(bar.inner_highlight_rgba);

        let bar_bg = linear_gradient(
            180.0,
            linear_color_stop(highlight_hsla, 0.0),
            linear_color_stop(fill_hsla, 0.35),
        )
        .color_space(ColorSpace::Oklab);

        window.paint_quad(quad(
            bar_bounds,
            radii,
            bar_bg,
            Edges::all(px(0.0)),
            transparent_black(),
            BorderStyle::Solid,
        ));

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
            window.paint_inset_shadows(bar_bounds, radii, &[inset_shadow]);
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
    window.paint_quad(fill(seam_bounds, seam_color));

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
            window.paint_drop_shadows(key_bounds, white_radii, &[shadow]);
        }

        let key_bg = if key.pressed {
            linear_gradient(
                180.0,
                linear_color_stop(fill_hsla, 0.0),
                linear_color_stop(fill_hsla.opacity(0.92), 1.0),
            )
        } else {
            let bottom_tint = Hsla::from(GpuiRgba {
                r: (key.fill_rgba.r * 0.90).clamp(0.0, 1.0),
                g: (key.fill_rgba.g * 0.90).clamp(0.0, 1.0),
                b: (key.fill_rgba.b * 0.92).clamp(0.0, 1.0),
                a: 1.0,
            });
            linear_gradient(
                180.0,
                linear_color_stop(fill_hsla, 0.0),
                linear_color_stop(bottom_tint, 1.0),
            )
        };

        window.paint_quad(quad(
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
            BorderStyle::Solid,
        ));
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
            window.paint_drop_shadows(key_bounds, black_radii, &[shadow]);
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
            linear_gradient(
                180.0,
                linear_color_stop(fill_hsla, 0.0),
                linear_color_stop(sheen, 0.85),
            )
        };

        window.paint_quad(quad(
            key_bounds,
            black_radii,
            key_bg,
            Edges::all(px(0.75)),
            black_border,
            BorderStyle::Solid,
        ));
    }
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
