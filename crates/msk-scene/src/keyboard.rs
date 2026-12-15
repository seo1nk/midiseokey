//! Accurate standard 88-key (`A0`..=`C8`) acoustic piano keyboard geometry calculation.

use crate::error::SceneError;
use msk_core::{PIANO_KEY_COUNT, PIANO_MAX_PITCH, PIANO_MIN_PITCH};
use serde::{Deserialize, Serialize};

/// Number of white keys on a standard 88-key piano (`A0` through `C8`).
pub const WHITE_KEY_COUNT: usize = 52;
/// Number of black keys on a standard 88-key piano.
pub const BLACK_KEY_COUNT: usize = 36;
/// Width of a black key relative to one white key width (standard acoustic proportion).
pub const BLACK_KEY_WIDTH_RATIO: f32 = 0.58;
/// Height of a black key relative to white key height.
pub const BLACK_KEY_HEIGHT_RATIO: f32 = 0.62;

/// Axis-aligned 2D rectangle in viewport pixels (`y` increases downward).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    /// Left X coordinate in pixels.
    pub x: f32,
    /// Top Y coordinate in pixels.
    pub y: f32,
    /// Width in pixels.
    pub width: f32,
    /// Height in pixels.
    pub height: f32,
}

impl Rect {
    /// Creates a new rectangle.
    #[inline]
    #[must_use]
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Right edge (`x + width`).
    #[inline]
    #[must_use]
    pub fn right(self) -> f32 {
        self.x + self.width
    }

    /// Bottom edge (`y + height`).
    #[inline]
    #[must_use]
    pub fn bottom(self) -> f32 {
        self.y + self.height
    }

    /// Horizontal center (`x + width * 0.5`).
    #[inline]
    #[must_use]
    pub fn center_x(self) -> f32 {
        self.x + self.width * 0.5
    }
}

/// Geometry of a single key on the 88-key keyboard.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeyGeometry {
    /// MIDI pitch (`21..=108`).
    pub pitch: u8,
    /// `true` for sharps/flats (black keys), `false` for natural white keys.
    pub is_black: bool,
    /// Pixel-space rectangle within the viewport.
    pub rect: Rect,
    /// Resolution-independent horizontal start in `[0.0, 1.0]`.
    pub norm_x: f32,
    /// Resolution-independent horizontal width in `(0.0, 1.0]`.
    pub norm_width: f32,
}

/// Returns `true` if `pitch` corresponds to a black key (C#, D#, F#, G#, A#).
#[inline]
#[must_use]
pub const fn is_black_key(pitch: u8) -> bool {
    matches!(pitch % 12, 1 | 3 | 6 | 8 | 10)
}

/// Precomputed geometry for all 88 piano keys (`A0` = 21 to `C8` = 108).
#[derive(Debug, Clone, PartialEq)]
pub struct KeyboardLayout {
    keys: [KeyGeometry; PIANO_KEY_COUNT],
    keyboard_top_y: f32,
    keyboard_height: f32,
    viewport_width: f32,
    white_key_width: f32,
}

impl KeyboardLayout {
    /// Computes exact pixel and normalized geometry for an 88-key piano occupying
    /// `[0, viewport_width] × [keyboard_top_y, keyboard_top_y + keyboard_height]`.
    pub fn compute(
        viewport_width: f32,
        keyboard_top_y: f32,
        keyboard_height: f32,
    ) -> Result<Self, SceneError> {
        if !viewport_width.is_finite()
            || !keyboard_height.is_finite()
            || !keyboard_top_y.is_finite()
            || viewport_width <= 0.0
            || keyboard_height <= 0.0
        {
            return Err(SceneError::InvalidViewport {
                width: viewport_width,
                height: keyboard_height,
            });
        }

        let norm_white_w = 1.0 / (WHITE_KEY_COUNT as f32);
        let norm_black_w = norm_white_w * BLACK_KEY_WIDTH_RATIO;
        let white_w = viewport_width * norm_white_w;
        let black_w = viewport_width * norm_black_w;
        let black_h = keyboard_height * BLACK_KEY_HEIGHT_RATIO;

        let placeholder = KeyGeometry {
            pitch: PIANO_MIN_PITCH,
            is_black: false,
            rect: Rect::new(0.0, keyboard_top_y, white_w, keyboard_height),
            norm_x: 0.0,
            norm_width: norm_white_w,
        };
        let mut keys = [placeholder; PIANO_KEY_COUNT];

        let mut white_idx = 0_usize;
        for (offset, key_slot) in keys.iter_mut().enumerate() {
            let pitch = PIANO_MIN_PITCH + (offset as u8);
            if !is_black_key(pitch) {
                let norm_x = (white_idx as f32) * norm_white_w;
                let x = norm_x * viewport_width;
                *key_slot = KeyGeometry {
                    pitch,
                    is_black: false,
                    rect: Rect::new(x, keyboard_top_y, white_w, keyboard_height),
                    norm_x,
                    norm_width: norm_white_w,
                };
                white_idx += 1;
            } else {
                // `white_idx` is the index of the white key immediately to the right of this black key,
                // so `boundary_norm` is the exact seam between the left and right adjacent white keys.
                let boundary_norm = (white_idx as f32) * norm_white_w;
                let left_fraction = black_key_left_shift_fraction(pitch % 12);
                let norm_x = boundary_norm - left_fraction * norm_black_w;
                let x = norm_x * viewport_width;
                *key_slot = KeyGeometry {
                    pitch,
                    is_black: true,
                    rect: Rect::new(x, keyboard_top_y, black_w, black_h),
                    norm_x,
                    norm_width: norm_black_w,
                };
            }
        }

        Ok(Self {
            keys,
            keyboard_top_y,
            keyboard_height,
            viewport_width,
            white_key_width: white_w,
        })
    }

    /// O(1) lookup for a MIDI pitch in `21..=108` (`A0`..=`C8`).
    #[inline]
    #[must_use]
    pub fn key_for_pitch(&self, pitch: u8) -> Option<&KeyGeometry> {
        if !(PIANO_MIN_PITCH..=PIANO_MAX_PITCH).contains(&pitch) {
            return None;
        }
        Some(&self.keys[(pitch - PIANO_MIN_PITCH) as usize])
    }

    /// Returns all 88 key geometries in ascending pitch order (`A0`..=`C8`).
    #[inline]
    #[must_use]
    pub fn keys(&self) -> &[KeyGeometry; PIANO_KEY_COUNT] {
        &self.keys
    }

    /// Iterates over all 52 white keys in ascending pitch order.
    pub fn white_keys(&self) -> impl Iterator<Item = &KeyGeometry> {
        self.keys.iter().filter(|k| !k.is_black)
    }

    /// Iterates over all 36 black keys in ascending pitch order.
    pub fn black_keys(&self) -> impl Iterator<Item = &KeyGeometry> {
        self.keys.iter().filter(|k| k.is_black)
    }

    /// Y coordinate of the top edge of the keyboard (the hit-line / horizon).
    #[inline]
    #[must_use]
    pub const fn keyboard_top_y(&self) -> f32 {
        self.keyboard_top_y
    }

    /// Total height of the keyboard in pixels.
    #[inline]
    #[must_use]
    pub const fn keyboard_height(&self) -> f32 {
        self.keyboard_height
    }

    /// Width of the keyboard viewport in pixels.
    #[inline]
    #[must_use]
    pub const fn viewport_width(&self) -> f32 {
        self.viewport_width
    }

    /// Width of a single white key in pixels.
    #[inline]
    #[must_use]
    pub const fn white_key_width(&self) -> f32 {
        self.white_key_width
    }
}

/// Returns how much of a black key's width sits to the left of the seam between its neighboring
/// white keys, reproducing authentic acoustic grand piano key spacing (C#/F# shifted slightly
/// left, G# centered, D#/A# shifted slightly right).
#[inline]
const fn black_key_left_shift_fraction(pitch_class: u8) -> f32 {
    match pitch_class {
        1 => 0.57,  // C#
        3 => 0.43,  // D#
        6 => 0.60,  // F#
        8 => 0.50,  // G#
        10 => 0.40, // A#
        _ => 0.50,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn piano_88_key_counts_bounds_and_non_overlapping_layout() -> Result<(), SceneError> {
        let layout = KeyboardLayout::compute(1920.0, 900.0, 180.0)?;
        assert_eq!(layout.keys().len(), 88);
        assert_eq!(layout.white_keys().count(), 52);
        assert_eq!(layout.black_keys().count(), 36);

        // First white key starts at 0.0, last white key (C8) ends exactly at viewport_width.
        let a0 = layout
            .key_for_pitch(21)
            .ok_or(SceneError::InvalidViewport {
                width: 0.0,
                height: 0.0,
            })?;
        let c8 = layout
            .key_for_pitch(108)
            .ok_or(SceneError::InvalidViewport {
                width: 0.0,
                height: 0.0,
            })?;
        assert!((a0.rect.x - 0.0).abs() < 1e-4);
        assert!((c8.rect.right() - 1920.0).abs() < 1e-3);

        // Out-of-range pitches return None.
        assert!(layout.key_for_pitch(20).is_none());
        assert!(layout.key_for_pitch(109).is_none());

        // Black keys must strictly increase in X without overlapping one another.
        let blacks: Vec<&KeyGeometry> = layout.black_keys().collect();
        for pair in blacks.windows(2) {
            assert!(
                pair[0].rect.right() < pair[1].rect.x,
                "black keys {} and {} overlapped",
                pair[0].pitch,
                pair[1].pitch
            );
        }

        // Verify authentic acoustic offsets: C#4 (61) is left-shifted, D#4 (63) is right-shifted.
        let c4 = layout
            .key_for_pitch(60)
            .ok_or(SceneError::InvalidViewport {
                width: 0.0,
                height: 0.0,
            })?;
        let cs4 = layout
            .key_for_pitch(61)
            .ok_or(SceneError::InvalidViewport {
                width: 0.0,
                height: 0.0,
            })?;
        let d4 = layout
            .key_for_pitch(62)
            .ok_or(SceneError::InvalidViewport {
                width: 0.0,
                height: 0.0,
            })?;
        let ds4 = layout
            .key_for_pitch(63)
            .ok_or(SceneError::InvalidViewport {
                width: 0.0,
                height: 0.0,
            })?;
        assert!(cs4.rect.center_x() < c4.rect.right());
        assert!(ds4.rect.center_x() > d4.rect.right());
        Ok(())
    }
}
