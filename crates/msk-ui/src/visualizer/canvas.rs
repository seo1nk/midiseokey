//! The few shapes a scene is made of. A window and a video draw the same ones,
//! so what the player sees is what the video shows.
use super::*;

/// What a shape is filled with. Gradients run from top to bottom.
#[derive(Clone, Copy)]
pub(crate) enum Fill {
    Solid(Hsla),
    Vertical {
        top: Hsla,
        bottom: Hsla,
        /// Share of the height where the bottom color is reached.
        end: f32,
        oklab: bool,
    },
}

impl From<Hsla> for Fill {
    fn from(color: Hsla) -> Self {
        Self::Solid(color)
    }
}

impl Fill {
    pub fn srgb(top: Hsla, bottom: Hsla, end: f32) -> Self {
        Self::Vertical {
            top,
            bottom,
            end,
            oklab: false,
        }
    }

    pub fn oklab(top: Hsla, bottom: Hsla, end: f32) -> Self {
        Self::Vertical {
            top,
            bottom,
            end,
            oklab: true,
        }
    }
}

pub(crate) trait Canvas: Sized {
    fn bordered(
        &mut self,
        bounds: Bounds<Pixels>,
        radii: Corners<Pixels>,
        fill: Fill,
        widths: Edges<Pixels>,
        border: Hsla,
    );

    /// Around the shape, or within it if the shadow is an inset one.
    fn shadow(&mut self, bounds: Bounds<Pixels>, radii: Corners<Pixels>, shadow: BoxShadow);

    /// A little taller than wide.
    fn diamond(&mut self, center: Point<Pixels>, radius: f32, color: Hsla);

    fn clipped(&mut self, bounds: Bounds<Pixels>, paint: impl FnOnce(&mut Self));

    fn quad(&mut self, bounds: Bounds<Pixels>, radii: Corners<Pixels>, fill: Fill) {
        self.bordered(bounds, radii, fill, Edges::default(), transparent_black());
    }
}

/// Height of a diamond over its width.
pub(crate) const DIAMOND: f32 = 1.14;

impl Canvas for Window {
    fn bordered(
        &mut self,
        bounds: Bounds<Pixels>,
        radii: Corners<Pixels>,
        fill: Fill,
        widths: Edges<Pixels>,
        border: Hsla,
    ) {
        let background = match fill {
            Fill::Solid(color) => color.into(),
            Fill::Vertical {
                top,
                bottom,
                end,
                oklab,
            } => linear_gradient(
                180.,
                linear_color_stop(top, 0.),
                linear_color_stop(bottom, end),
            )
            .color_space(if oklab {
                ColorSpace::Oklab
            } else {
                ColorSpace::Srgb
            }),
        };
        self.paint_quad(quad(
            bounds,
            radii,
            background,
            widths,
            border,
            BorderStyle::Solid,
        ));
    }

    fn shadow(&mut self, bounds: Bounds<Pixels>, radii: Corners<Pixels>, shadow: BoxShadow) {
        if shadow.inset {
            self.paint_inset_shadows(bounds, radii, &[shadow]);
        } else {
            self.paint_drop_shadows(bounds, radii, &[shadow]);
        }
    }

    fn diamond(&mut self, center: Point<Pixels>, radius: f32, color: Hsla) {
        let (w, h) = (px(radius), px(radius * DIAMOND));
        let mut path = gpui::PathBuilder::fill();
        path.move_to(center - point(px(0.), h));
        path.line_to(center + point(w, px(0.)));
        path.line_to(center + point(px(0.), h));
        path.line_to(center - point(w, px(0.)));
        path.close();
        if let Ok(path) = path.build() {
            self.paint_path(path, color);
        }
    }

    fn clipped(&mut self, bounds: Bounds<Pixels>, paint: impl FnOnce(&mut Self)) {
        self.with_content_mask(Some(gpui::ContentMask { bounds }), paint);
    }
}
