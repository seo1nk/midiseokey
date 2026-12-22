//! Monochrome masks tinted by GPUI so icons follow the control state.
use super::*;

pub(super) fn icon(data: &'static [u8], size: f32) -> gpui::Svg {
    gpui::svg()
        .data(data)
        .size(px(size))
        .flex_none()
        .text_color(rgb(TEXT_MUTED))
}

macro_rules! outline {
    ($d:literal) => {
        concat!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" width="24" height="24"><path fill="none" stroke="black" stroke-width="1.8" stroke-linejoin="round" stroke-linecap="round" d=""#, $d, r#""/></svg>"#).as_bytes()
    }
}

pub(super) const FOLDER: &[u8] =
    outline!("M2 18V5a1 1 0 0 1 1-1h6l3 3h8a1 1 0 0 1 1 1v2M2 19l3-9h17l-3 9z");
pub(super) const HISTORY: &[u8] = outline!("M3 4v5h5M3 9a9 9 0 1 1 1 8M12 7v5l4 2");
pub(super) const LOOP: &[u8] =
    outline!("M3 12v-1a5 5 0 0 1 5-5h11m-3-3 3 3-3 3M21 12v1a5 5 0 0 1-5 5H5m3 3-3-3 3-3");
pub(super) const FOCUS: &[u8] = outline!("M3 9V4h5m8 0h5v5m0 6v5h-5m-8 0H3v-5");
pub(super) const SOUND: &[u8] = outline!("M3 10v4m4-8v12m5-15v18m5-14v10m4-7v4");
pub(super) const KEYS: &[u8] = outline!("M2 5h20v14H2zM7 5v14m5-14v14m5-14v14M6 5v8h2V5m8 0v8h2V5");
pub(super) const DISPLAY: &[u8] =
    outline!("M2 4h20v13H2zM12 18v3m-4 0h8M6 13v-2m4 2V7m4 6V9m4 4v-3");
pub(super) const BROADCAST: &[u8] = outline!(
    "M12 10a2 2 0 1 1 0 4 2 2 0 1 1 0-4M8 7a6 6 0 0 0 0 10M16 7a6 6 0 0 1 0 10M5 4a10.5 10.5 0 0 0 0 16M19 4a10.5 10.5 0 0 1 0 16"
);
pub(super) const AUDIO: &[u8] = outline!("M3 10h4l6-5v14l-6-5H3zM16 9q3 3 0 6M19 6q6 6 0 12");
pub(super) const PLAY: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24"><path d="M6 4Q6 2 8 3L21 11Q23 12 21 13L8 21Q6 22 6 20Z"/></svg>"#;
pub(super) const PAUSE: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24"><path d="M5 4h5v16H5zM14 4h5v16h-5z"/></svg>"#;
pub(super) const GRAND: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="80" height="80" viewBox="0 0 80 80">
<path d="M5 10Q4 7 8 8L74 31v4L5 13zM7 36h65v6q-1 7-15 7H27v3H4v-8h5V36zM9 54h6l-2 17h-3zm14 0h5l-2 13h-2zm36-4h6l-2 18h-3z"/>
<path d="M14 36l4-20m18 33v10h-6m10-10v13h-6" stroke="black" stroke-width="2.5" fill="none"/>
<path d="M4 42h18v-3H4z"/></svg>"#;

pub(super) const SWAP: &[u8] = outline!("M4 8h15m-4-4 4 4-4 4M20 16H5m4-4-4 4 4 4");
pub(super) const GRIP: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24"><path d="M7 3h4v4H7zM14 3h4v4h-4zM7 10h4v4H7zM14 10h4v4h-4zM7 17h4v4H7zM14 17h4v4h-4z"/></svg>"#;
pub(super) const MIXER: &[u8] =
    outline!("M5 3v7m0 5v6M12 3v12m0 5v1M19 3v2m0 5v11M2 10h6v5H2zM9 15h6v5H9zM16 5h6v5h-6z");
