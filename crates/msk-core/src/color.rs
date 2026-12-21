//! Perceptually uniform Oklch color space interpolation and preset color themes.

use crate::error::CoreError;
use serde::{Deserialize, Serialize};
use std::f32::consts::PI;

/// Maximum lightness shift allowed for ambient pedal background response (architecture §7.2).
pub const MAX_PEDAL_LIGHTNESS_DELTA: f32 = 0.035;

/// Linear / sRGB RGBA color with components in `[0.0, 1.0]`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rgba {
    /// Red channel in sRGB `[0.0, 1.0]`.
    pub r: f32,
    /// Green channel in sRGB `[0.0, 1.0]`.
    pub g: f32,
    /// Blue channel in sRGB `[0.0, 1.0]`.
    pub b: f32,
    /// Alpha channel in `[0.0, 1.0]`.
    pub a: f32,
}

impl Rgba {
    /// Fully transparent black `(0, 0, 0, 0)`.
    pub const TRANSPARENT: Self = Self {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 0.0,
    };

    /// Creates an RGBA color from normalized `[0.0, 1.0]` sRGB channels.
    #[inline]
    #[must_use]
    pub const fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    /// Creates an opaque RGBA color from 8-bit sRGB channels.
    #[inline]
    #[must_use]
    pub fn from_rgb_u8(r: u8, g: u8, b: u8) -> Self {
        Self {
            r: f32::from(r) / 255.0,
            g: f32::from(g) / 255.0,
            b: f32::from(b) / 255.0,
            a: 1.0,
        }
    }

    /// Parses `#RRGGBB` or `RRGGBB` hex color strings.
    pub fn from_hex(hex: &str) -> Result<Self, CoreError> {
        let trimmed = hex.trim().strip_prefix('#').unwrap_or(hex.trim());
        if trimmed.len() != 6 || !trimmed.is_ascii() {
            return Err(CoreError::InvalidHexColor {
                input: hex.to_owned(),
            });
        }
        let r = u8::from_str_radix(&trimmed[0..2], 16).map_err(|_| CoreError::InvalidHexColor {
            input: hex.to_owned(),
        })?;
        let g = u8::from_str_radix(&trimmed[2..4], 16).map_err(|_| CoreError::InvalidHexColor {
            input: hex.to_owned(),
        })?;
        let b = u8::from_str_radix(&trimmed[4..6], 16).map_err(|_| CoreError::InvalidHexColor {
            input: hex.to_owned(),
        })?;
        Ok(Self::from_rgb_u8(r, g, b))
    }

    /// Returns a copy with `a` replaced by `alpha.clamp(0.0, 1.0)`.
    #[inline]
    #[must_use]
    pub fn with_alpha(self, alpha: f32) -> Self {
        Self {
            a: alpha.clamp(0.0, 1.0),
            ..self
        }
    }

    /// Converts to premultiplied-alpha RGBA (required for OBS / macOS ScreenCaptureKit transparency).
    #[inline]
    #[must_use]
    pub fn to_premultiplied(self) -> Self {
        let a = self.a.clamp(0.0, 1.0);
        Self {
            r: self.r * a,
            g: self.g * a,
            b: self.b * a,
            a,
        }
    }

    /// Quantizes to 8-bit `[r, g, b, a]`.
    #[inline]
    #[must_use]
    pub fn to_u8(self) -> [u8; 4] {
        [
            (self.r.clamp(0.0, 1.0) * 255.0).round() as u8,
            (self.g.clamp(0.0, 1.0) * 255.0).round() as u8,
            (self.b.clamp(0.0, 1.0) * 255.0).round() as u8,
            (self.a.clamp(0.0, 1.0) * 255.0).round() as u8,
        ]
    }
}

/// Perceptually uniform Oklch color (`L` lightness, `C` chroma, `H` hue in degrees).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Oklch {
    /// Perceptual lightness in `[0.0, 1.0]`.
    pub l: f32,
    /// Chroma (`>= 0.0`, typically `0.0..=0.37` in sRGB gamut).
    pub c: f32,
    /// Hue angle in degrees (`0.0..360.0`).
    pub h: f32,
}

impl Oklch {
    /// Apply the same velocity response to a palette entry or a custom note color.
    #[must_use]
    pub fn for_note_velocity(self, velocity_norm: f32) -> Self {
        let v = velocity_norm.clamp(0.0, 1.0);
        Self::new(
            (self.l + (v - 0.5) * 0.28).clamp(0.32, 0.96),
            self.c * (0.80 + 0.35 * v),
            self.h,
        )
    }

    /// Creates a new Oklch color with hue normalized into `[0.0, 360.0)`.
    #[inline]
    #[must_use]
    pub fn new(l: f32, c: f32, h: f32) -> Self {
        Self {
            l: l.clamp(0.0, 1.0),
            c: c.max(0.0),
            h: h.rem_euclid(360.0),
        }
    }

    /// Interpolates between `self` and `other` along the shortest hue arc in Oklch space.
    ///
    /// When either endpoint is achromatic (`c < 1e-4`), the chromatic endpoint's hue is preserved
    /// so interpolation does not swing through arbitrary hues.
    #[must_use]
    pub fn lerp(self, other: Self, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        let l = self.l + (other.l - self.l) * t;
        let c = self.c + (other.c - self.c) * t;

        let h = if self.c < 1e-4 {
            other.h
        } else if other.c < 1e-4 {
            self.h
        } else {
            let mut dh = (other.h - self.h).rem_euclid(360.0);
            if dh > 180.0 {
                dh -= 360.0;
            }
            (self.h + dh * t).rem_euclid(360.0)
        };

        Self::new(l, c, h)
    }

    /// Converts Oklch into sRGB [`Rgba`] with alpha `a`, softly clamping out-of-gamut colors
    /// by binary-searching chroma inside the sRGB gamut to preserve perceptual hue and lightness.
    #[must_use]
    pub fn to_rgba(self, alpha: f32) -> Rgba {
        let (r, g, b) = oklch_to_srgb_gamut_mapped(self);
        Rgba::new(r, g, b, alpha.clamp(0.0, 1.0))
    }

    /// Converts an sRGB [`Rgba`] color into Oklch.
    #[must_use]
    pub fn from_rgba(rgba: Rgba) -> Self {
        let lr = srgb_to_linear(rgba.r.clamp(0.0, 1.0));
        let lg = srgb_to_linear(rgba.g.clamp(0.0, 1.0));
        let lb = srgb_to_linear(rgba.b.clamp(0.0, 1.0));

        let l = 0.412_221_46 * lr + 0.536_332_55 * lg + 0.051_445_995 * lb;
        let m = 0.211_903_5 * lr + 0.680_699_5 * lg + 0.107_396_96 * lb;
        let s = 0.088_302_46 * lr + 0.281_718_85 * lg + 0.629_978_7 * lb;

        let l_ = l.cbrt();
        let m_ = m.cbrt();
        let s_ = s.cbrt();

        let ok_l = 0.210_454_26 * l_ + 0.793_617_8 * m_ - 0.004_072_047 * s_;
        let ok_a = 1.977_998_5 * l_ - 2.428_592_2 * m_ + 0.450_593_7 * s_;
        let ok_b = 0.025_904_037 * l_ + 0.782_771_77 * m_ - 0.808_675_77 * s_;

        let c = ok_a.hypot(ok_b);
        let h = if c < 1e-6 {
            0.0
        } else {
            ok_b.atan2(ok_a).to_degrees().rem_euclid(360.0)
        };
        Self::new(ok_l, c, h)
    }
}

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.040_45 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(c: f32) -> f32 {
    let clamped = c.clamp(0.0, 1.0);
    if clamped <= 0.003_130_8 {
        12.92 * clamped
    } else {
        1.055 * clamped.powf(1.0 / 2.4) - 0.055
    }
}

fn oklch_to_linear_srgb_raw(l: f32, c: f32, h_rad: f32) -> (f32, f32, f32) {
    let a = c * h_rad.cos();
    let b = c * h_rad.sin();

    let l_ = l + 0.396_337_78 * a + 0.215_803_76 * b;
    let m_ = l - 0.105_561_346 * a - 0.063_854_17 * b;
    let s_ = l - 0.089_484_18 * a - 1.291_485_5 * b;

    let l3 = l_ * l_ * l_;
    let m3 = m_ * m_ * m_;
    let s3 = s_ * s_ * s_;

    let r = 4.076_741_7 * l3 - 3.307_711_6 * m3 + 0.230_969_94 * s3;
    let g = -1.268_438 * l3 + 2.609_757_4 * m3 - 0.341_319_38 * s3;
    let bl = -0.004_196_086_3 * l3 - 0.703_418_6 * m3 + 1.707_614_7 * s3;
    (r, g, bl)
}

#[inline]
fn in_srgb_gamut(r: f32, g: f32, b: f32) -> bool {
    const EPS: f32 = -1e-4;
    const MAX: f32 = 1.0 + 1e-4;
    (EPS..=MAX).contains(&r) && (EPS..=MAX).contains(&g) && (EPS..=MAX).contains(&b)
}

fn oklch_to_srgb_gamut_mapped(color: Oklch) -> (f32, f32, f32) {
    let h_rad = color.h * (PI / 180.0);
    let (r, g, b) = oklch_to_linear_srgb_raw(color.l, color.c, h_rad);
    if in_srgb_gamut(r, g, b) {
        return (linear_to_srgb(r), linear_to_srgb(g), linear_to_srgb(b));
    }

    // Binary search chroma in [0, color.c] to project onto the sRGB gamut boundary.
    let mut lo = 0.0_f32;
    let mut hi = color.c;
    for _ in 0..14 {
        let mid = 0.5 * (lo + hi);
        let (mr, mg, mb) = oklch_to_linear_srgb_raw(color.l, mid, h_rad);
        if in_srgb_gamut(mr, mg, mb) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let (fr, fg, fb) = oklch_to_linear_srgb_raw(color.l, lo, h_rad);
    (linear_to_srgb(fr), linear_to_srgb(fg), linear_to_srgb(fb))
}

/// Identifiers for the 4 built-in visualizer color themes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ColorThemeId {
    /// Deep obsidian backdrop with warm gold/champagne velocity glow.
    #[default]
    ObsidianGold,
    /// Cool midnight slate with crisp ice-cyan highlights.
    IceCyan,
    /// Velvet plum-dark backdrop with luminous amber-to-rose notes.
    AmberRose,
    /// Minimalist monochrome studio aesthetic (graphite to pure silver-white).
    Monochrome,
}

/// Complete Oklch-based visualizer color theme.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorTheme {
    /// Theme identifier.
    pub id: ColorThemeId,
    /// Dark-mode top background base color.
    pub bg_top_base: Oklch,
    /// Dark-mode bottom background base color.
    pub bg_bottom_base: Oklch,
    /// Dark-mode top background target at full sustain pedal (`ΔL <= 0.035`).
    pub bg_top_pedal: Oklch,
    /// Dark-mode bottom background target at full sustain pedal (`ΔL <= 0.035`).
    pub bg_bottom_pedal: Oklch,
    /// Transparent-mode horizon ambient glow tint.
    pub horizon_glow: Oklch,
    /// Velocity gradient stops: `[pp (0.0), mf (0.5), ff (1.0)]`.
    pub velocity_stops: [Oklch; 3],
    /// Harmonious per-track base colors (cycled modulo 8).
    pub track_palette: [Oklch; 8],
    /// Idle white key fill color.
    pub white_key_idle: Rgba,
    /// Idle black key fill color.
    pub black_key_idle: Rgba,
    /// Subtle key divider / border color.
    pub key_border: Rgba,
}

impl ColorTheme {
    /// Returns the built-in theme definition for `id`.
    #[must_use]
    pub fn from_id(id: ColorThemeId) -> Self {
        match id {
            ColorThemeId::ObsidianGold => Self::obsidian_gold(),
            ColorThemeId::IceCyan => Self::ice_cyan(),
            ColorThemeId::AmberRose => Self::amber_rose(),
            ColorThemeId::Monochrome => Self::monochrome(),
        }
    }

    /// Preset 1: Obsidian Gold.
    #[must_use]
    pub fn obsidian_gold() -> Self {
        Self {
            id: ColorThemeId::ObsidianGold,
            bg_top_base: Oklch::new(0.145, 0.008, 260.0),
            bg_bottom_base: Oklch::new(0.185, 0.012, 255.0),
            bg_top_pedal: Oklch::new(0.168, 0.018, 75.0),
            bg_bottom_pedal: Oklch::new(0.218, 0.028, 72.0),
            horizon_glow: Oklch::new(0.76, 0.13, 78.0),
            velocity_stops: [
                Oklch::new(0.56, 0.09, 58.0),
                Oklch::new(0.74, 0.145, 76.0),
                Oklch::new(0.90, 0.12, 92.0),
            ],
            track_palette: [
                Oklch::new(0.76, 0.14, 78.0),
                Oklch::new(0.72, 0.12, 215.0),
                Oklch::new(0.74, 0.13, 35.0),
                Oklch::new(0.72, 0.11, 155.0),
                Oklch::new(0.73, 0.12, 310.0),
                Oklch::new(0.75, 0.12, 115.0),
                Oklch::new(0.72, 0.12, 260.0),
                Oklch::new(0.74, 0.13, 12.0),
            ],
            white_key_idle: Rgba::from_rgb_u8(236, 234, 228),
            black_key_idle: Rgba::from_rgb_u8(24, 24, 28),
            key_border: Rgba::new(0.08, 0.08, 0.10, 0.75),
        }
    }

    /// Preset 2: Ice Cyan.
    #[must_use]
    pub fn ice_cyan() -> Self {
        Self {
            id: ColorThemeId::IceCyan,
            bg_top_base: Oklch::new(0.145, 0.014, 245.0),
            bg_bottom_base: Oklch::new(0.185, 0.022, 235.0),
            bg_top_pedal: Oklch::new(0.170, 0.024, 220.0),
            bg_bottom_pedal: Oklch::new(0.218, 0.036, 212.0),
            horizon_glow: Oklch::new(0.78, 0.13, 205.0),
            velocity_stops: [
                Oklch::new(0.55, 0.11, 240.0),
                Oklch::new(0.76, 0.13, 206.0),
                Oklch::new(0.92, 0.07, 194.0),
            ],
            track_palette: [
                Oklch::new(0.76, 0.13, 205.0),
                Oklch::new(0.74, 0.12, 255.0),
                Oklch::new(0.76, 0.12, 170.0),
                Oklch::new(0.74, 0.11, 290.0),
                Oklch::new(0.76, 0.11, 130.0),
                Oklch::new(0.74, 0.12, 330.0),
                Oklch::new(0.76, 0.11, 75.0),
                Oklch::new(0.74, 0.12, 225.0),
            ],
            white_key_idle: Rgba::from_rgb_u8(234, 240, 244),
            black_key_idle: Rgba::from_rgb_u8(20, 26, 34),
            key_border: Rgba::new(0.06, 0.10, 0.14, 0.78),
        }
    }

    /// Preset 3: Amber Rose.
    #[must_use]
    pub fn amber_rose() -> Self {
        Self {
            id: ColorThemeId::AmberRose,
            bg_top_base: Oklch::new(0.150, 0.016, 345.0),
            bg_bottom_base: Oklch::new(0.190, 0.022, 10.0),
            bg_top_pedal: Oklch::new(0.172, 0.026, 18.0),
            bg_bottom_pedal: Oklch::new(0.222, 0.036, 32.0),
            horizon_glow: Oklch::new(0.74, 0.15, 22.0),
            velocity_stops: [
                Oklch::new(0.56, 0.14, 355.0),
                Oklch::new(0.72, 0.16, 26.0),
                Oklch::new(0.89, 0.13, 72.0),
            ],
            track_palette: [
                Oklch::new(0.74, 0.15, 24.0),
                Oklch::new(0.72, 0.15, 348.0),
                Oklch::new(0.77, 0.14, 68.0),
                Oklch::new(0.72, 0.13, 305.0),
                Oklch::new(0.74, 0.12, 200.0),
                Oklch::new(0.75, 0.12, 140.0),
                Oklch::new(0.73, 0.14, 46.0),
                Oklch::new(0.72, 0.13, 258.0),
            ],
            white_key_idle: Rgba::from_rgb_u8(242, 234, 232),
            black_key_idle: Rgba::from_rgb_u8(28, 20, 24),
            key_border: Rgba::new(0.11, 0.07, 0.09, 0.78),
        }
    }

    /// Preset 4: Monochrome Minimal.
    #[must_use]
    pub fn monochrome() -> Self {
        Self {
            id: ColorThemeId::Monochrome,
            bg_top_base: Oklch::new(0.140, 0.0, 0.0),
            bg_bottom_base: Oklch::new(0.180, 0.0, 0.0),
            bg_top_pedal: Oklch::new(0.164, 0.0, 0.0),
            bg_bottom_pedal: Oklch::new(0.212, 0.0, 0.0),
            horizon_glow: Oklch::new(0.82, 0.0, 0.0),
            velocity_stops: [
                Oklch::new(0.52, 0.0, 0.0),
                Oklch::new(0.74, 0.0, 0.0),
                Oklch::new(0.95, 0.0, 0.0),
            ],
            track_palette: [
                Oklch::new(0.84, 0.0, 0.0),
                Oklch::new(0.68, 0.0, 0.0),
                Oklch::new(0.76, 0.0, 0.0),
                Oklch::new(0.60, 0.0, 0.0),
                Oklch::new(0.88, 0.0, 0.0),
                Oklch::new(0.64, 0.0, 0.0),
                Oklch::new(0.80, 0.0, 0.0),
                Oklch::new(0.56, 0.0, 0.0),
            ],
            white_key_idle: Rgba::from_rgb_u8(236, 236, 236),
            black_key_idle: Rgba::from_rgb_u8(22, 22, 22),
            key_border: Rgba::new(0.08, 0.08, 0.08, 0.78),
        }
    }

    /// Samples the velocity-linked Oklch gradient for `velocity_norm` in `[0.0, 1.0]`.
    #[must_use]
    pub fn note_oklch_for_velocity(&self, velocity_norm: f32) -> Oklch {
        let v = velocity_norm.clamp(0.0, 1.0);
        if v <= 0.5 {
            self.velocity_stops[0].lerp(self.velocity_stops[1], v * 2.0)
        } else {
            self.velocity_stops[1].lerp(self.velocity_stops[2], (v - 0.5) * 2.0)
        }
    }

    /// Samples the velocity-linked sRGB color for `velocity_norm` in `[0.0, 1.0]`.
    #[must_use]
    pub fn note_color_for_velocity(&self, velocity_norm: f32) -> Rgba {
        self.note_oklch_for_velocity(velocity_norm).to_rgba(1.0)
    }

    /// Samples a track-specific Oklch color modulated in lightness by `velocity_norm`.
    #[must_use]
    pub fn note_oklch_for_track(&self, track_index: u16, velocity_norm: f32) -> Oklch {
        let base = self.track_palette[(track_index as usize) % self.track_palette.len()];
        base.for_note_velocity(velocity_norm)
    }

    /// Samples a track-specific sRGB color modulated by `velocity_norm`.
    #[must_use]
    pub fn note_color_for_track(&self, track_index: u16, velocity_norm: f32) -> Rgba {
        self.note_oklch_for_track(track_index, velocity_norm)
            .to_rgba(1.0)
    }

    /// Computes the `(top_rgba, bottom_rgba)` dark background gradient shifted smoothly
    /// by `pedal_smoothed` (`0.0..=1.0`) in Oklch space (guaranteeing `ΔL <= 0.035`).
    #[must_use]
    pub fn dark_background_gradient(&self, pedal_smoothed: f32) -> (Rgba, Rgba) {
        let s = pedal_smoothed.clamp(0.0, 1.0);
        let top = self.bg_top_base.lerp(self.bg_top_pedal, s);
        let bottom = self.bg_bottom_base.lerp(self.bg_bottom_pedal, s);
        (top.to_rgba(1.0), bottom.to_rgba(1.0))
    }

    /// Computes the horizon ambient glow color for Transparent mode (`alpha = 0.26 * pedal_smoothed`).
    #[must_use]
    pub fn transparent_horizon_glow_rgba(&self, pedal_smoothed: f32) -> Rgba {
        let s = pedal_smoothed.clamp(0.0, 1.0);
        self.horizon_glow.to_rgba(0.26 * s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_rejects_six_byte_non_ascii_input() {
        for value in ["あい", "#あい", "1é234"] {
            assert!(matches!(
                Rgba::from_hex(value),
                Err(CoreError::InvalidHexColor { .. })
            ));
        }
    }

    #[test]
    fn oklch_srgb_round_trip_is_accurate() {
        let samples = [
            Rgba::from_rgb_u8(220, 175, 80),
            Rgba::from_rgb_u8(64, 196, 224),
            Rgba::from_rgb_u8(218, 94, 122),
            Rgba::from_rgb_u8(128, 128, 128),
        ];
        for s in samples {
            let ok = Oklch::from_rgba(s);
            let back = ok.to_rgba(1.0);
            assert!((s.r - back.r).abs() < 0.01);
            assert!((s.g - back.g).abs() < 0.01);
            assert!((s.b - back.b).abs() < 0.01);
        }
    }

    #[test]
    fn oklch_lerp_uses_shortest_hue_arc() {
        let a = Oklch::new(0.7, 0.12, 350.0);
        let b = Oklch::new(0.7, 0.12, 10.0);
        let mid = a.lerp(b, 0.5);
        // Midpoint between 350 deg and 10 deg should wrap through 0 deg, not 180 deg.
        let dist_to_zero = mid.h.min(360.0 - mid.h);
        assert!(dist_to_zero < 1e-3, "expected hue ~0 deg, got {}", mid.h);
    }

    #[test]
    fn all_four_themes_respect_pedal_lightness_delta_limit() {
        for id in [
            ColorThemeId::ObsidianGold,
            ColorThemeId::IceCyan,
            ColorThemeId::AmberRose,
            ColorThemeId::Monochrome,
        ] {
            let theme = ColorTheme::from_id(id);
            let top_dl = (theme.bg_top_pedal.l - theme.bg_top_base.l).abs();
            let bot_dl = (theme.bg_bottom_pedal.l - theme.bg_bottom_base.l).abs();
            assert!(
                top_dl <= MAX_PEDAL_LIGHTNESS_DELTA + 1e-6,
                "{id:?} top ΔL {top_dl} exceeded {MAX_PEDAL_LIGHTNESS_DELTA}"
            );
            assert!(
                bot_dl <= MAX_PEDAL_LIGHTNESS_DELTA + 1e-6,
                "{id:?} bottom ΔL {bot_dl} exceeded {MAX_PEDAL_LIGHTNESS_DELTA}"
            );
            let glow = theme.transparent_horizon_glow_rgba(1.0);
            assert!((glow.a - 0.26).abs() < 1e-5);
        }
    }
}
