//! Names of the held keys and their chord, in the top left corner. Both lines
//! keep their place while the other one is empty.
use super::*;
use crate::display_preferences::Names;
use msk_scene::NoteName;

/// More keys than two hands hold, for example under a pile of songs.
const MOST_NOTES: usize = 12;

pub(crate) fn paint_names(
    bounds: Bounds<Pixels>,
    scene: &mut VisualizerScene,
    names: Names,
    canvas: &mut impl Canvas,
) {
    if names == Names::default() {
        return;
    }
    let chord = scene.chord();
    let scene = &*scene;
    let field = size(bounds.size.width, px(scene.viewport.keyboard_top_y()));
    let large = (f32::from(field.height) * 0.055).clamp(24., 48.);
    let small = (large * 0.5).max(13.);
    let left = bounds.left() + px(large * 0.6);
    let mut baseline = bounds.top() + px(large * 0.35);
    canvas.clipped(Bounds::new(bounds.origin, field), |canvas| {
        if names.chord {
            baseline += px(large);
            if let Some(chord) = chord {
                let at = point(left, baseline);
                outlined(canvas, &chord.to_string(), at, large, true, scene);
            }
            baseline += px(small * 0.5);
        }
        if !names.notes {
            return;
        }
        baseline += px(small);
        let mut at = point(left, baseline);
        let mut held = scene.keys.iter().filter(|key| key.pressed);
        for key in held.by_ref().take(MOST_NOTES) {
            let name = NoteName::new(key.geometry.pitch, chord.as_ref()).to_string();
            at.x += outlined(canvas, &name, at, small, false, scene) + px(small * 0.6);
        }
        if held.next().is_some() {
            outlined(canvas, "…", at, small, false, scene);
        }
    });
}

/// Light letters with a dark edge, to be read over notes and other pictures.
fn outlined(
    canvas: &mut impl Canvas,
    text: &str,
    at: Point<Pixels>,
    size: f32,
    bold: bool,
    scene: &VisualizerScene,
) -> Pixels {
    // Translucent edges would let the key color of OBS shine through.
    let edge =
        Hsla::from(gpui::rgb(0x0b0d12)).opacity(if scene.spill_suppressed { 1. } else { 0.45 });
    let light = gpui::rgb(if bold { 0xffffff } else { 0xd7dce6 }).into();
    let r = (size / 20.).max(1.);
    let d = r * std::f32::consts::FRAC_1_SQRT_2;
    let around = |x: f32, y: f32| (at + point(px(x), px(y)), edge);
    canvas.text(
        text,
        size,
        bold,
        &[
            around(-r, 0.),
            around(r, 0.),
            around(0., -r),
            around(0., r),
            around(-d, -d),
            around(d, -d),
            around(-d, d),
            around(d, d),
            (at, light),
        ],
    )
}
