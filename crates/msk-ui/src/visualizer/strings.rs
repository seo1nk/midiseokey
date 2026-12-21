//! Bounded quad batches for strings. Only the diamond endpoints need a vector path.
use super::*;
use msk_scene::{ProjectedNoteBar, StringTrace, strings::Marker};

fn spot(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
    Bounds::new(point(px(x - w * 0.5), px(y - h * 0.5)), size(px(w), px(h)))
}

fn glow(window: &mut Window, bounds: Bounds<Pixels>, radius: f32, color: Hsla) {
    window.paint_drop_shadows(
        bounds,
        Corners::all(px(f32::from(bounds.size.height) * 0.5)),
        &[BoxShadow {
            color,
            offset: point(px(0.), px(0.)),
            blur_radius: px(radius),
            spread_radius: px(radius * 0.22),
            inset: false,
        }],
    );
}

pub(super) fn marker(window: &mut Window, shape: Marker, x: f32, y: f32, r: f32, fill: Hsla) {
    if shape == Marker::Diamond {
        let mut path = gpui::PathBuilder::fill();
        path.move_to(point(px(x), px(y - r * 1.14)));
        path.line_to(point(px(x + r), px(y)));
        path.line_to(point(px(x), px(y + r * 1.14)));
        path.line_to(point(px(x - r), px(y)));
        path.close();
        if let Ok(path) = path.build() {
            window.paint_path(path, fill);
            return;
        }
    }
    let radius = if shape == Marker::Square { r * 0.25 } else { r };
    window.paint_quad(quad(
        spot(x, y, 2. * r, 2. * r),
        Corners::all(px(radius)),
        fill,
        Edges::default(),
        transparent_black(),
        BorderStyle::Solid,
    ));
}

pub(super) fn paint_string(
    window: &mut Window,
    ox: f32,
    oy: f32,
    bar: &ProjectedNoteBar,
    trace: &StringTrace,
    chroma: bool,
) {
    let rect = bar.rect;
    let x = ox + rect.x + rect.width * 0.5;
    let top = oy + rect.y;
    let bottom = top + rect.height;
    let color = rgba_to_hsla(bar.fill_rgba);
    let highlight = rgba_to_hsla(bar.inner_highlight_rgba);
    let max_width = (rect.width * 0.34).clamp(0.75, 12.);
    let core = (rect.width * 0.06).clamp(0.7, 1.65).min(max_width);
    let steps = trace.segments.clamp(1, trace.levels.len() - 1);
    // Match end colours at each joint and retain a fine centre on silent holds.
    let tint = |amp: f32| {
        if chroma {
            color
        } else {
            color.opacity(0.22 + 0.78 * amp)
        }
    };
    for n in 0..steps {
        let a = trace.levels[n];
        let b = trace.levels[n + 1];
        let width = core + (max_width - core) * (0.5 * (a + b)).sqrt();
        let y = top + rect.height * (n as f32 + 0.5) / steps as f32;
        let bounds = spot(x, y, width, rect.height / steps as f32);
        window.paint_quad(fill(
            bounds,
            linear_gradient(
                180.,
                linear_color_stop(tint(a), 0.),
                linear_color_stop(tint(b), 1.),
            ),
        ));
    }
    window.paint_quad(fill(
        spot(x, top + rect.height * 0.5, core, rect.height),
        if chroma {
            highlight
        } else {
            highlight.opacity(0.78)
        },
    ));
    let (on, off) = if trace.rising {
        (top, bottom)
    } else {
        (bottom, top)
    };
    let radius = (rect.width * (0.15 + 0.21 * bar.visual_velocity))
        .clamp(1., 9.)
        .min(if trace.release && trace.strike {
            (rect.height * 0.27).max(1.)
        } else {
            9.
        });
    if trace.strike {
        let head = spot(x, on, 2. * radius, 2. * radius);
        if !chroma && radius >= 2. {
            glow(window, head, radius * 1.55, color.opacity(0.45));
        }
        marker(window, trace.marker, x, on, radius, color);
        let r = radius * 0.49;
        marker(window, trace.marker, x, on, r, highlight);
    }
    if trace.release {
        let r = (radius * 0.78).clamp(1., 5.5);
        marker(window, trace.marker, x, off, r, color);
        marker(
            window,
            trace.marker,
            x,
            off,
            r * 0.58,
            gpui::rgb(0x111621).into(),
        );
    }
}

pub(super) fn paint_contacts(window: &mut Window, ox: f32, oy: f32, scene: &VisualizerScene) {
    let y = oy + scene.viewport.keyboard_top_y();
    // Follow the actual split lane when two parts share a physical key.
    let mut split = [false; 128];
    for bar in scene
        .note_bars
        .iter()
        .filter(|b| b.is_active_hit && b.trace.is_some())
    {
        let Some(key) = scene.keys.get(usize::from(
            bar.pitch.saturating_sub(msk_core::PIANO_MIN_PITCH),
        )) else {
            continue;
        };
        if bar.rect.width < key.geometry.rect.width * 0.7 {
            if let Some(slot) = split.get_mut(usize::from(bar.pitch)) {
                *slot = true;
            }
            let x = ox + bar.rect.x + bar.rect.width * 0.5;
            let r = (bar.rect.width * 0.28).clamp(1., 3.6);
            marker(
                window,
                bar.trace.map_or(Marker::Round, |trace| trace.marker),
                x,
                y,
                r,
                rgba_to_hsla(bar.inner_highlight_rgba),
            );
        }
    }
    for key in &scene.keys {
        if split.get(usize::from(key.geometry.pitch)) == Some(&true) {
            continue;
        }
        let power = key.resonance.a;
        if power < 0.01 {
            continue;
        }
        let rect = key.geometry.rect;
        let x = ox + rect.x + rect.width * 0.5;
        let color = rgba_to_hsla(key.resonance.with_alpha(1.));
        let width = rect.width * (0.22 + 0.75 * power.sqrt());
        let contact = spot(x, y, width, 1. + 3. * power);
        let fill = if scene.spill_suppressed {
            color
        } else {
            glow(
                window,
                contact,
                6. + 14. * power,
                color.opacity(power.sqrt() * 0.92),
            );
            color.opacity(power.sqrt())
        };
        window.paint_quad(quad(
            contact,
            Corners::all(px(2.)),
            fill,
            Edges::default(),
            transparent_black(),
            BorderStyle::Solid,
        ));
        if key.pressed {
            let r = 1.2 + power * 2.6;
            window.paint_quad(quad(
                spot(x, y, 2. * r, 2. * r),
                Corners::all(px(r)),
                gpui::rgb(0xfff6de),
                Edges::default(),
                transparent_black(),
                BorderStyle::Solid,
            ));
        }
    }
}
