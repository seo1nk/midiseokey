//! Draws pictures of a MIDI file without a window and saves them as PNG.
//! Usage: video_frames <song.mid> <folder> [--4k] [seconds …]
//! Without seconds it draws every picture and only measures the speed.

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("Drawing a video is available on macOS");
}

#[cfg(target_os = "macos")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use msk_ui::{VIDEO_FPS, Video, VideoRenderer, VideoSize};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    let mut args: Vec<_> = std::env::args().skip(1).collect();
    let size = if args.iter().any(|arg| arg == "--4k") {
        VideoSize::UltraHd
    } else {
        VideoSize::FullHd
    };
    args.retain(|arg| arg != "--4k");
    let [song, folder, seconds @ ..] = args.as_slice() else {
        return Err("usage: video_frames <song.mid> <folder> [--4k] [seconds …]".into());
    };
    let mut video = Video::open(&PathBuf::from(song), size, 48_000)?;
    let mut renderer = VideoRenderer::new(size)?;
    let (width, height) = size.pixels();
    let frames = video.frames();
    println!("{width} × {height} · {frames} pictures");

    if seconds.is_empty() {
        let start = Instant::now();
        let mut gpu = Vec::new();
        let mut worst = Duration::ZERO;
        for frame in 0..frames {
            let one = Instant::now();
            gpu.push(renderer.draw(video.picture(frame)?)?);
            worst = worst.max(one.elapsed());
        }
        gpu.sort();
        println!(
            "{:.0} pictures per second · slowest {worst:.2?} · graphics processor {:.2?} typical, {:.2?} at most",
            frames as f64 / start.elapsed().as_secs_f64(),
            gpu[gpu.len() / 2],
            gpu[gpu.len() - 1],
        );
        return Ok(());
    }
    for at in seconds {
        let frame = (at.parse::<f64>()? * f64::from(VIDEO_FPS)).round() as u64;
        renderer.draw(video.picture(frame)?)?;
        let mut pixels = renderer.read()?;
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        let path = PathBuf::from(folder).join(format!("frame_{frame:06}.png"));
        let file = std::io::BufWriter::new(std::fs::File::create(&path)?);
        let mut png = png::Encoder::new(file, width as u32, height as u32);
        png.set_color(png::ColorType::Rgba);
        png.set_depth(png::BitDepth::Eight);
        png.write_header()?.write_image_data(&pixels)?;
        println!("{}", path.display());
    }
    Ok(())
}
