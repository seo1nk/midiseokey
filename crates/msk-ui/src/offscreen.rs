//! Draws a scene into memory at a fixed size. No window is involved, so its
//! size, its display and whether it is minimized make no difference.
//!
//! Placement follows gpui, which rounds to whole pixels before drawing.

#[cfg(target_os = "macos")]
mod letters;
#[cfg(target_os = "macos")]
mod metal;

use crate::visualizer::canvas::{Canvas, DIAMOND, Fill};
use gpui::{Bounds, BoxShadow, Corners, Edges, Hsla, Pixels, Point, point, px, size};
#[cfg(target_os = "macos")]
pub use metal::VideoRenderer;

/// Size of the picture. Both show the same layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum VideoSize {
    /// 1920 × 1080.
    #[default]
    FullHd,
    /// 3840 × 2160.
    UltraHd,
}

impl VideoSize {
    /// The layout that both sizes share.
    pub(crate) const LAYOUT: (f32, f32) = (1920., 1080.);

    /// Width and height in pixels.
    #[must_use]
    pub const fn pixels(self) -> (usize, usize) {
        match self {
            Self::FullHd => (1920, 1080),
            Self::UltraHd => (3840, 2160),
        }
    }

    const fn scale(self) -> f32 {
        match self {
            Self::FullHd => 1.,
            Self::UltraHd => 2.,
        }
    }
}

const QUAD: u32 = 0;
const SHADOW: u32 = 1;
const INSET: u32 = 2;
const DIAMOND_SHAPE: u32 = 3;
#[cfg(target_os = "macos")]
const TEXT: u32 = 4;

/// Read as is by the shader, which declares the same fields.
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
struct Shape {
    /// Pixels to draw: left, top, right, bottom.
    area: [f32; 4],
    /// Left, top, width, height.
    shape: [f32; 4],
    /// Clockwise from the top left.
    radii: [f32; 4],
    /// The shape that an inset shadow stays within.
    around: [f32; 4],
    around_radii: [f32; 4],
    /// Clockwise from the top.
    widths: [f32; 4],
    border: [f32; 4],
    top: [f32; 4],
    bottom: [f32; 4],
    /// Share of the height where the bottom color is reached. 0 is one color.
    end: f32,
    blur: f32,
    oklab: u32,
    kind: u32,
    /// Where the coverage of a text starts in [`Picture::ink`].
    ink: u32,
    unused: [u32; 3],
}

/// One picture, ready to be drawn.
#[derive(Debug, Clone)]
pub struct Picture {
    size: VideoSize,
    /// Left, top, right, bottom.
    clip: [f32; 4],
    shapes: Vec<Shape>,
    /// How much of each pixel the texts cover, one after another.
    ink: Vec<u8>,
    /// Texts drawn so far. The same few names return again and again.
    #[cfg(target_os = "macos")]
    letters: std::collections::HashMap<(String, bool), letters::Letters>,
}

/// Pictures are the same if they look the same.
impl PartialEq for Picture {
    fn eq(&self, other: &Self) -> bool {
        self.size == other.size && self.shapes == other.shapes && self.ink == other.ink
    }
}

impl Picture {
    pub(crate) fn new(size: VideoSize) -> Self {
        let (w, h) = size.pixels();
        Self {
            size,
            clip: [0., 0., w as f32, h as f32],
            shapes: Vec::new(),
            ink: Vec::new(),
            #[cfg(target_os = "macos")]
            letters: std::collections::HashMap::new(),
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn size(&self) -> VideoSize {
        self.size
    }

    pub(crate) fn clear(&mut self) {
        self.shapes.clear();
        self.ink.clear();
    }

    pub(crate) fn bounds(&self) -> Bounds<Pixels> {
        let (w, h) = VideoSize::LAYOUT;
        Bounds::new(point(px(0.), px(0.)), size(px(w), px(h)))
    }

    /// Half a pixel goes toward zero.
    fn round(&self, value: Pixels) -> f32 {
        let value = f32::from(value) * self.size.scale();
        (value.abs() - 0.5).ceil().copysign(value)
    }

    fn snapped(&self, b: Bounds<Pixels>) -> [f32; 4] {
        let (x, y) = (self.round(b.left()), self.round(b.top()));
        let (right, bottom) = (self.round(b.right()), self.round(b.bottom()));
        [x, y, (right - x).max(0.), (bottom - y).max(0.)]
    }

    /// Every pixel that the shape touches.
    fn covered(&self, b: Bounds<Pixels>) -> [f32; 4] {
        let s = self.size.scale();
        let (x, y) = (
            (f32::from(b.left()) * s).floor(),
            (f32::from(b.top()) * s).floor(),
        );
        if b.is_empty() {
            return [x, y, 0., 0.];
        }
        let (right, bottom) = (
            (f32::from(b.right()) * s).ceil(),
            (f32::from(b.bottom()) * s).ceil(),
        );
        [x, y, right - x, bottom - y]
    }

    fn radii(&self, r: Corners<Pixels>) -> [f32; 4] {
        [r.top_left, r.top_right, r.bottom_right, r.bottom_left]
            .map(|r| f32::from(r) * self.size.scale())
    }

    /// Adds a shape that reaches `margin` pixels beyond `drawn`.
    fn add(&mut self, drawn: [f32; 4], margin: f32, shape: Shape) {
        let [x, y, w, h] = drawn;
        let [left, top, right, bottom] = self.clip;
        let area = [
            (x - margin).max(left),
            (y - margin).max(top),
            (x + w + margin).min(right),
            (y + h + margin).min(bottom),
        ];
        if area[0] < area[2] && area[1] < area[3] {
            self.shapes.push(Shape { area, ..shape });
        }
    }
}

const NOTHING: Shape = Shape {
    area: [0.; 4],
    shape: [0.; 4],
    radii: [0.; 4],
    around: [0.; 4],
    around_radii: [0.; 4],
    widths: [0.; 4],
    border: [0.; 4],
    top: [0.; 4],
    bottom: [0.; 4],
    end: 0.,
    blur: 0.,
    oklab: 0,
    kind: QUAD,
    ink: 0,
    unused: [0; 3],
};

fn rgba(color: Hsla) -> [f32; 4] {
    let c = color.to_rgb();
    [c.r, c.g, c.b, c.a]
}

impl Canvas for Picture {
    fn bordered(
        &mut self,
        bounds: Bounds<Pixels>,
        radii: Corners<Pixels>,
        fill: Fill,
        widths: Edges<Pixels>,
        border: Hsla,
    ) {
        let (top, bottom, end, oklab) = match fill {
            Fill::Solid(color) => (color, color, 0., false),
            Fill::Vertical {
                top,
                bottom,
                end,
                oklab,
            } => (top, bottom, end, oklab),
        };
        // A thin line must not disappear.
        let width = |value: Pixels| {
            if value == px(0.) {
                0.
            } else {
                self.round(value.max(px(0.))).max(1.)
            }
        };
        let shape = self.snapped(bounds);
        self.add(
            shape,
            0.,
            Shape {
                shape,
                radii: self.radii(radii),
                widths: [widths.top, widths.right, widths.bottom, widths.left].map(width),
                border: rgba(border),
                top: rgba(top),
                bottom: rgba(bottom),
                end,
                oklab: oklab.into(),
                kind: QUAD,
                ..NOTHING
            },
        );
    }

    fn shadow(&mut self, bounds: Bounds<Pixels>, radii: Corners<Pixels>, shadow: BoxShadow) {
        let blur = f32::from(shadow.blur_radius) * self.size.scale();
        let color = rgba(shadow.color);
        let moved = bounds + shadow.offset;
        if shadow.inset {
            let spread = shadow.spread_radius;
            let around = self.covered(bounds);
            self.add(
                around,
                0.,
                Shape {
                    shape: self.covered(moved.dilate(-spread)),
                    radii: self.radii(radii.map(|r| (*r - spread).max(px(0.)))),
                    around,
                    around_radii: self.radii(radii),
                    top: color,
                    blur,
                    kind: INSET,
                    ..NOTHING
                },
            );
            return;
        }
        let shape = self.covered(moved.dilate(shadow.spread_radius));
        if shape[2] <= 0. || shape[3] <= 0. {
            return;
        }
        self.add(
            shape,
            // The blur has a long tail.
            blur * 3.,
            Shape {
                shape,
                radii: self.radii(radii),
                top: color,
                blur,
                kind: SHADOW,
                ..NOTHING
            },
        );
    }

    fn diamond(&mut self, center: Point<Pixels>, radius: f32, color: Hsla) {
        let s = self.size.scale();
        let (w, h) = (radius * s, radius * DIAMOND * s);
        let (x, y) = (f32::from(center.x) * s, f32::from(center.y) * s);
        let shape = [x - w, y - h, 2. * w, 2. * h];
        self.add(
            shape,
            1.,
            Shape {
                shape,
                top: rgba(color),
                kind: DIAMOND_SHAPE,
                ..NOTHING
            },
        );
    }

    #[cfg(target_os = "macos")]
    fn text(
        &mut self,
        text: &str,
        size: f32,
        bold: bool,
        places: &[(Point<Pixels>, Hsla)],
    ) -> Pixels {
        let s = self.size.scale();
        // A picture uses one size for bold text and one for the rest.
        let letters = self
            .letters
            .entry((text.to_owned(), bold))
            .or_insert_with(|| letters::Letters::new(text, size * s, bold));
        let ink = self.ink.len() as u32;
        self.ink.extend_from_slice(&letters.coverage);
        let (w, h) = (letters.width as f32, letters.height as f32);
        let ([left, above], advance) = (letters.origin, letters.advance);
        for &(place, color) in places {
            let (x, y) = (self.round(place.x) - left, self.round(place.y) - above);
            let shape = [x, y, w, h];
            self.add(
                shape,
                0.,
                Shape {
                    shape,
                    top: rgba(color),
                    kind: TEXT,
                    ink,
                    ..NOTHING
                },
            );
        }
        px(advance / s)
    }

    /// Videos are made on macOS only.
    #[cfg(not(target_os = "macos"))]
    fn text(&mut self, _: &str, _: f32, _: bool, _: &[(Point<Pixels>, Hsla)]) -> Pixels {
        px(0.)
    }

    fn clipped(&mut self, bounds: Bounds<Pixels>, paint: impl FnOnce(&mut Self)) {
        let [x, y, w, h] = self.covered(bounds);
        let outer = self.clip;
        self.clip = [
            x.max(outer[0]),
            y.max(outer[1]),
            (x + w).min(outer[2]),
            (y + h).min(outer[3]),
        ];
        paint(self);
        self.clip = outer;
    }
}
