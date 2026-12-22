//! Letters for a [`Picture`](super::Picture), drawn by the system as in a
//! window. Works on any thread.
#![allow(unsafe_code)] // Core Text calls are isolated in this adapter.
use objc2_core_foundation::{
    CFAttributedString, CFBoolean, CFDictionary, CFRetained, CFString, CFType,
};
use objc2_core_graphics::{CGBitmapContextCreate, CGColorSpace, CGContext, CGImageAlphaInfo};
use objc2_core_text::{
    CTFont, CTFontUIFontType, CTLine, kCTFontAttributeName,
    kCTForegroundColorFromContextAttributeName,
};

/// Room for strokes that reach beyond their letter.
const MARGIN: usize = 2;

/// How much of each pixel a line of text covers, row by row from the top.
#[derive(Debug, Clone, PartialEq, Default)]
pub(super) struct Letters {
    pub coverage: Vec<u8>,
    pub width: usize,
    pub height: usize,
    /// Pixels from the left and top to where the first letter stands.
    pub origin: [f32; 2],
    /// Where the next letter would stand.
    pub advance: f32,
}

impl Letters {
    /// Empty if the system cannot draw the text.
    pub fn new(text: &str, size: f32, bold: bool) -> Self {
        Self::draw(text, size, bold).unwrap_or_default()
    }

    fn draw(text: &str, size: f32, bold: bool) -> Option<Self> {
        let line = line(text, size, bold)?;
        let (mut ascent, mut descent) = (0., 0.);
        // SAFETY: Both numbers outlive the call. The third may be absent.
        let advance = unsafe {
            line.typographic_bounds(&raw mut ascent, &raw mut descent, std::ptr::null_mut())
        };
        let (above, below) = (ascent.ceil() as usize, descent.ceil() as usize);
        let width = advance.ceil() as usize + 2 * MARGIN;
        let height = above + below + 2 * MARGIN;
        let mut coverage = vec![0; width * height];
        let gray = CGColorSpace::new_device_gray()?;
        // SAFETY: The context is dropped before the bytes that it draws on, one
        // for each pixel.
        let context = unsafe {
            CGBitmapContextCreate(
                coverage.as_mut_ptr().cast(),
                width,
                height,
                8,
                width,
                Some(&gray),
                CGImageAlphaInfo::None.0,
            )
        }?;
        CGContext::set_gray_fill_color(Some(&context), 1., 1.);
        // Counted from the bottom.
        CGContext::set_text_position(Some(&context), MARGIN as f64, (below + MARGIN) as f64);
        // SAFETY: Both objects are valid.
        unsafe { line.draw(&context) };
        CGContext::flush(Some(&context));
        drop(context);
        Some(Self {
            coverage,
            width,
            height,
            origin: [MARGIN as f32, (above + MARGIN) as f32],
            advance: advance as f32,
        })
    }
}

fn line(text: &str, size: f32, bold: bool) -> Option<CFRetained<CTLine>> {
    let kind = if bold {
        CTFontUIFontType::EmphasizedSystem
    } else {
        CTFontUIFontType::System
    };
    // SAFETY: Every value has the type that its key asks for.
    unsafe {
        let font = CTFont::new_ui_font_for_language(kind, f64::from(size), None)?;
        let from_context: &CFType = CFBoolean::new(true).as_ref();
        let attributes = CFDictionary::<CFString, CFType>::from_slices(
            &[
                kCTFontAttributeName,
                kCTForegroundColorFromContextAttributeName,
            ],
            &[font.as_ref(), from_context],
        );
        let text = CFString::from_str(text);
        let text = CFAttributedString::new(None, Some(&text), Some(attributes.as_opaque()))?;
        Some(CTLine::with_attributed_string(&text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_fit_their_room_and_scale() {
        for bold in [false, true] {
            let small = Letters::new("F♯m7♭5/C", 48., bold);
            let large = Letters::new("F♯m7♭5/C", 96., bold);
            assert_eq!(small.coverage.len(), small.width * small.height);
            assert!((large.advance / small.advance - 2.).abs() < 0.05);
            assert!(small.coverage.contains(&255));
            let edge = |x: usize, y: usize| small.coverage[y * small.width + x];
            assert!((0..small.width).all(|x| edge(x, 0) == 0 && edge(x, small.height - 1) == 0));
            assert!((0..small.height).all(|y| edge(0, y) == 0 && edge(small.width - 1, y) == 0));
        }
        assert_ne!(Letters::new("C", 48., false), Letters::new("C", 48., true));
    }

    #[test]
    fn letters_stand_upright_on_their_line() {
        let l = Letters::new("L", 48., false);
        let ink = |rows: std::ops::Range<usize>| -> u32 {
            l.coverage[rows.start * l.width..rows.end * l.width]
                .iter()
                .map(|c| u32::from(*c))
                .sum()
        };
        let line = l.origin[1] as usize;
        // The foot is wider than the stem, and nothing hangs below the line.
        assert!(ink(line - 3..line) > 2 * ink(line - 23..line - 20));
        assert_eq!(ink(line + 1..l.height), 0);
    }
}
