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
    let max_width = (rect.width * 0.34).clamp(0.75, 12.).min(rect.width * 0.8);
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
        .min(rect.width * 0.43)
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
        let r = (radius * 0.78).clamp(1., 5.5).min(rect.width * 0.43);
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
    for part in &scene.contacts {
        let x = ox + part.x + part.width * 0.5;
        let intensity = part.power.sqrt();
        let color = rgba_to_hsla(part.color);
        if part.power >= 0.01 {
            let width = part.width * (0.22 + 0.75 * intensity);
            let contact = spot(x, y, width, 1. + 3. * part.power);
            let fill = if scene.spill_suppressed {
                color
            } else {
                glow(
                    window,
                    contact,
                    (6. + 14. * part.power).min(part.width),
                    color.opacity(intensity * 0.92),
                );
                color.opacity(intensity)
            };
            window.paint_quad(quad(
                contact,
                Corners::all(px(2.)),
                fill,
                Edges::default(),
                transparent_black(),
                BorderStyle::Solid,
            ));
        }
        // A bright pedal tail never inherits the pressed marker of its neighbor.
        if part.pressed {
            let radius = (1.2 + intensity * 2.6).min(part.width * 0.43);
            marker(
                window,
                part.marker,
                x,
                y,
                radius,
                gpui::rgb(0xfff6de).into(),
            );
        }
    }
}
