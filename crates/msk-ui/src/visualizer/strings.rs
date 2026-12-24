//! Bounded quad batches for strings. Only the diamond endpoints need a vector path.
//!
//! The renderer rounds every edge to a whole pixel on its own. A strand would
//! change its width and tear between its slices while it moves. Therefore only
//! its strike is rounded, and everything else keeps whole pixels from there.
use super::*;
use msk_scene::{ProjectedNoteBar, StringTrace, strings::Marker};

fn spot(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
    Bounds::new(point(px(x - w * 0.5), px(y - h * 0.5)), size(px(w), px(h)))
}

fn glow(canvas: &mut impl Canvas, bounds: Bounds<Pixels>, radius: f32, color: Hsla) {
    canvas.shadow(
        bounds,
        Corners::all(px(f32::from(bounds.size.height) * 0.5)),
        BoxShadow {
            color,
            offset: point(px(0.), px(0.)),
            blur_radius: px(radius),
            spread_radius: px(radius * 0.22),
            inset: false,
        },
    );
}

pub(super) fn marker(canvas: &mut impl Canvas, shape: Marker, x: f32, y: f32, r: f32, fill: Hsla) {
    if shape == Marker::Diamond {
        canvas.diamond(point(px(x), px(y)), r, fill);
        return;
    }
    let radius = if shape == Marker::Square { r * 0.25 } else { r };
    canvas.quad(
        spot(x, y, 2. * r, 2. * r),
        Corners::all(px(radius)),
        fill.into(),
    );
}

/// Vertical center line of a string in whole pixels.
struct Axis {
    pixel: f32,
    left: f32,
    /// Width of the thin core, which everything else is centered on.
    core: f32,
}

impl Axis {
    fn new(canvas: &impl Canvas, x: f32, core: f32) -> Self {
        let pixel = canvas.pixel();
        let core = (core / pixel).round().max(1.);
        let left = (x / pixel - core * 0.5).round();
        Self { pixel, left, core }
    }

    /// Whole pixels closest to `size` that leave the same space on both sides.
    fn even(&self, size: f32) -> f32 {
        let extra = (size / self.pixel - self.core) * 0.5;
        self.core + 2. * extra.round().max(-((self.core - 1.) * 0.5).floor())
    }

    /// A rectangle from pixel row `top` to `bottom`.
    fn rect(&self, width: f32, top: f32, bottom: f32) -> Bounds<Pixels> {
        let left = self.left - (width - self.core) * 0.5;
        let at = |v: f32| px(v * self.pixel);
        Bounds::new(point(at(left), at(top)), size(at(width), at(bottom - top)))
    }

    fn marker(&self, canvas: &mut impl Canvas, shape: Marker, row: f32, r: f32, fill: Hsla) {
        let width = self.even(2. * r);
        let top = row - (width * 0.5).floor();
        let center = self.rect(width, top, top + width).center();
        let r = width * 0.5 * self.pixel;
        marker(canvas, shape, center.x.into(), center.y.into(), r, fill);
    }
}

pub(super) fn paint_string(
    canvas: &mut impl Canvas,
    ox: f32,
    keyboard: f32,
    bar: &ProjectedNoteBar,
    trace: &StringTrace,
    chroma: bool,
) {
    let gauge = trace.gauge;
    let color = rgba_to_hsla(bar.fill_rgba);
    let highlight = rgba_to_hsla(bar.inner_highlight_rgba);
    let max_width = (gauge * 0.34).clamp(0.75, 12.).min(gauge * 0.8);
    let core = (gauge * 0.06).clamp(0.7, 1.65).min(max_width);
    let axis = Axis::new(canvas, ox + bar.rect.x + bar.rect.width * 0.5, core);
    let pixel = axis.pixel;
    let strike = bar.strike_row(keyboard, pixel);
    let length = (trace.length / pixel).round();
    let step = (trace.step / pixel).round();
    // Rows from `a` to `b`, counted from the strike along the strand.
    let rows = |a: f32, b: f32| {
        if trace.rising {
            (strike + a, strike + b)
        } else {
            (strike - b, strike - a)
        }
    };
    // Match end colours at each joint and retain a fine centre on silent holds.
    let tint = |amp: f32| {
        if chroma {
            color
        } else {
            color.opacity(0.22 + 0.78 * amp)
        }
    };
    let slices = trace.slices.min(trace.levels.len() - 1);
    for n in 0..slices {
        let from = (trace.first + n) as f32 * step;
        let to = (from + step).min(length);
        if to <= from {
            break;
        }
        let (a, b) = (trace.levels[n], trace.levels[n + 1]);
        let end = a + (b - a) * (to - from) / step;
        let (top, bottom) = rows(from, to);
        let fill = |share: f32| {
            let (a, b) = (tint(a).opacity(share), tint(end).opacity(share));
            if trace.rising {
                Fill::srgb(a, b, 1.)
            } else {
                Fill::srgb(b, a, 1.)
            }
        };
        let swell = (max_width / pixel - axis.core).max(0.) * (0.5 * (a + b)).sqrt() * 0.5;
        // A fraction of a pixel is a fainter pixel, but not on a key color,
        // which would shine through.
        let whole = if chroma { swell.round() } else { swell.floor() };
        let body = axis.core + 2. * whole;
        canvas.quad(axis.rect(body, top, bottom), Corners::default(), fill(1.));
        let share = swell - whole;
        if share > 0.04 {
            let mut side = axis.rect(1., top, bottom);
            for x in [axis.left - whole - 1., axis.left + axis.core + whole] {
                side.origin.x = px(x * pixel);
                canvas.quad(side, Corners::default(), fill(share));
            }
        }
    }
    if slices > 0 {
        let from = trace.first as f32 * step;
        let (top, bottom) = rows(from, (from + slices as f32 * step).min(length));
        if bottom > top {
            let shade = if chroma { 1. } else { 0.78 };
            canvas.quad(
                axis.rect(axis.core, top, bottom),
                Corners::default(),
                highlight.opacity(shade).into(),
            );
        }
    }
    let dark = gpui::rgb(0x111621).into();
    if trace.release {
        let r = trace.release_radius();
        let row = if trace.rising {
            strike + length
        } else {
            strike - length
        };
        axis.marker(canvas, trace.marker, row, r, color);
        axis.marker(canvas, trace.marker, row, r * 0.58, dark);
    }
    if trace.strike {
        let r = trace.radius;
        if !chroma && r >= 2. {
            let width = axis.even(2. * r);
            let top = strike - (width * 0.5).floor();
            // A wide light would hide the space to the strike before.
            let blur = r * if trace.repeated { 0.8 } else { 1.55 };
            glow(
                canvas,
                axis.rect(width, top, top + width),
                blur,
                color.opacity(0.45),
            );
        }
        if trace.repeated {
            axis.marker(canvas, trace.marker, strike, r + 1.5, dark);
        }
        axis.marker(canvas, trace.marker, strike, r, color);
        axis.marker(canvas, trace.marker, strike, r * 0.49, highlight);
    }
}

pub(super) fn paint_contacts(canvas: &mut impl Canvas, ox: f32, oy: f32, scene: &VisualizerScene) {
    let y = oy + scene.viewport.keyboard_top_y();
    for part in &scene.contacts {
        let axis = Axis::new(canvas, ox + part.x + part.width * 0.5, 1.);
        let center = (axis.left + 0.5 * axis.core) * axis.pixel;
        let intensity = part.power.sqrt();
        let color = rgba_to_hsla(part.color);
        if part.power >= 0.01 {
            let width = axis.even(part.width * (0.22 + 0.75 * intensity)) * axis.pixel;
            let contact = spot(center, y, width, 1. + 3. * part.power);
            let fill = if scene.spill_suppressed {
                color
            } else {
                glow(
                    canvas,
                    contact,
                    (6. + 14. * part.power).min(part.width),
                    color.opacity(intensity * 0.92),
                );
                color.opacity(intensity)
            };
            canvas.quad(contact, Corners::all(px(2.)), fill.into());
        }
        // A bright pedal tail never inherits the pressed marker of its neighbor.
        if part.pressed {
            let radius = (1.2 + intensity * 2.6).min(part.gauge * 0.43);
            let row = (y / axis.pixel).round();
            axis.marker(canvas, part.marker, row, radius, gpui::rgb(0xfff6de).into());
        }
    }
}
