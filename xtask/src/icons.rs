//! The icon files of both systems, drawn from `packaging/icon/midiseokey.svg`.
use crate::{Result, at, root};
use resvg::{tiny_skia, usvg};
use std::fs;
use std::path::PathBuf;

/// Side of the drawing, and the margin that macOS wants around the icon.
const SIDE: f32 = 1024.;
const MARGIN: f32 = 100.;

/// Names of the sizes in an `.icns` file. Those for 16 and 32 pixels on old
/// screens cannot hold a PNG: macOS shows noise. It shrinks the next size then.
const MACOS: [(&[u8; 4], u32); 8] = [
    (b"ic07", 128),
    (b"ic08", 256),
    (b"ic09", 512),
    (b"ic10", 1024),
    (b"ic11", 32),
    (b"ic12", 64),
    (b"ic13", 256),
    (b"ic14", 512),
];
/// Sizes that Windows shows at 100 to 400 %.
const WINDOWS: [u32; 9] = [16, 20, 24, 32, 40, 48, 64, 128, 256];

/// Both files are kept in the repository, as the Windows app is compiled with
/// its own.
pub(crate) fn write() -> Result<[PathBuf; 2]> {
    let dir = root().join("packaging/icon");
    let source = dir.join("midiseokey.svg");
    let svg = fs::read(&source).map_err(at(&source))?;
    let svg = usvg::Tree::from_data(&svg, &usvg::Options::default())
        .map_err(|err| format!("{}: {err}", source.display()))?;
    let files = [
        (dir.join("midiseokey.icns"), icns(&svg)?),
        (dir.join("midiseokey.ico"), ico(&svg)?),
    ];
    for (path, bytes) in &files {
        fs::write(path, bytes).map_err(at(path))?;
    }
    Ok(files.map(|(path, _)| path))
}

fn png(svg: &usvg::Tree, size: u32, margin: f32) -> Result<Vec<u8>> {
    let mut picture = tiny_skia::Pixmap::new(size, size).ok_or("an icon size is zero")?;
    let scale = size as f32 / (SIDE - 2. * margin);
    let place = tiny_skia::Transform::from_translate(-margin, -margin).post_scale(scale, scale);
    resvg::render(svg, place, &mut picture.as_mut());
    picture.encode_png().map_err(|err| err.to_string())
}

fn icns(svg: &usvg::Tree) -> Result<Vec<u8>> {
    let mut parts = Vec::new();
    for (name, size) in MACOS {
        let png = png(svg, size, 0.)?;
        parts.extend_from_slice(name);
        parts.extend_from_slice(&(png.len() as u32 + 8).to_be_bytes());
        parts.extend_from_slice(&png);
    }
    let mut file = b"icns".to_vec();
    file.extend_from_slice(&(parts.len() as u32 + 8).to_be_bytes());
    file.extend_from_slice(&parts);
    Ok(file)
}

fn ico(svg: &usvg::Tree) -> Result<Vec<u8>> {
    let mut file = vec![0, 0, 1, 0];
    file.extend_from_slice(&(WINDOWS.len() as u16).to_le_bytes());
    let mut pictures = Vec::new();
    let start = file.len() + 16 * WINDOWS.len();
    for size in WINDOWS {
        // Windows icons reach the edge.
        let png = png(svg, size, MARGIN)?;
        // 256 is written as 0.
        let side = size as u8;
        file.extend_from_slice(&[side, side, 0, 0, 1, 0, 32, 0]);
        file.extend_from_slice(&(png.len() as u32).to_le_bytes());
        file.extend_from_slice(&((start + pictures.len()) as u32).to_le_bytes());
        pictures.extend_from_slice(&png);
    }
    file.extend_from_slice(&pictures);
    Ok(file)
}
