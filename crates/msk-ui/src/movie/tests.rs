//! Files are read back with the system's own decoder, as a player would.
#![allow(unsafe_code)]
use super::*;
use crate::offscreen::{VideoRenderer, VideoSize};
use msk_audio::{
    AudioEngineConfig, AudioEngineHandle, ExportOutput, ExportRequest, ExportResult, ExportUpdate,
    PreparedSmfPlayback, WavFormat, create_default_audio_engine,
};
use msk_core::{TempoChange, TimestampedMidiEvent, VelocityCurve, VelocityCurvePreset};
use msk_midi::{SmfWriteEvent, load_smf_bytes, write_smf_960_multitrack};
use objc2::rc::autoreleasepool;
use objc2::runtime::AnyObject;
use objc2_av_foundation::{
    AVAssetReader, AVAssetReaderStatus, AVAssetReaderTrackOutput, AVMediaTypeAudio,
    AVMediaTypeVideo, AVURLAsset,
};
use objc2_core_video::{
    CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
};
use objc2_foundation::{NSDictionary, NSNumber, NSString, NSURL};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

/// The app never exports two videos at once either.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn alone() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner)
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const RATE: u32 = 48_000;

/// Keys strike at 0, 1 and 2 seconds, each held for a quarter of a second.
fn song(dir: &Path) -> TestResult<PathBuf> {
    let mut track = Vec::new();
    for (second, pitch) in [(0, 48), (1, 60), (2, 72)] {
        let start = second * 960;
        track.push(SmfWriteEvent {
            tick: start,
            event: TimestampedMidiEvent::note_on(0, 0, pitch, 100, 0, 0),
        });
        track.push(SmfWriteEvent {
            tick: start + 240,
            event: TimestampedMidiEvent::note_off(0, 0, pitch, 0, 0, 0),
        });
    }
    let tempo = TempoChange {
        tick: 0,
        us_per_quarter: 1_000_000,
    };
    let path = dir.join("song.mid");
    std::fs::write(
        &path,
        write_smf_960_multitrack(&[track], &[None], &[tempo])?,
    )?;
    Ok(path)
}

/// One loud sample at every strike, over a quiet tone.
fn clicks(seconds: f64, rate: u32) -> Vec<[f32; 2]> {
    (0..(seconds * f64::from(rate)) as usize)
        .map(|i| {
            let tone = 0.01 * (i as f32 * 0.05).sin();
            let struck = i % rate as usize == 0 && i < 3 * rate as usize;
            let level = if struck { 0.8 } else { tone };
            [level, -level]
        })
        .collect()
}

fn file(path: &Path, format: MovieFormat) -> MovieFile {
    MovieFile {
        path: path.into(),
        unfinished: msk_audio::unfinished_export(path),
        format,
        real_time: false,
    }
}

fn feed(movie: &mut Movie, sound: &[[f32; 2]]) -> io::Result<()> {
    for block in sound.chunks(512) {
        let (left, right): (Vec<_>, Vec<_>) = block.iter().map(|&[l, r]| (l, r)).unzip();
        movie.write(&left, &right)?;
    }
    Ok(())
}

fn export(
    dir: &Path,
    format: MovieFormat,
    size: VideoSize,
    sound: &[[f32; 2]],
    rate: u32,
) -> TestResult<(PathBuf, Written)> {
    let path = dir.join(format!("movie.{}", format.extension()));
    let video = Video::open(&song(dir)?, size, rate)?;
    let mut movie = Movie::open(video, file(&path, format), rate, Arc::default())?;
    feed(&mut movie, sound)?;
    let written = Box::new(movie).finish(&mut |_| {})?;
    // Only the song and the finished file are left.
    assert_eq!(std::fs::read_dir(dir)?.count(), 2);
    Ok((path, written))
}

struct Decoded {
    /// Every sixtieth of a second has one picture.
    pictures: u64,
    kept: Vec<(u64, Vec<u8>)>,
    /// Left and right in turn, as 24-bit integers.
    sound: Vec<[i32; 2]>,
    sound_starts: f64,
}

fn decode(path: &Path, size: VideoSize, keep: &[u64]) -> TestResult<Decoded> {
    let (width, height) = size.pixels();
    let number = |n: u32| -> objc2::rc::Retained<AnyObject> { NSNumber::new_u32(n).into() };
    let mut out = Decoded {
        pictures: 0,
        kept: Vec::new(),
        sound: Vec::new(),
        sound_starts: -1.,
    };
    // SAFETY: Settings follow the documentation. Buffers are only read while
    // they are held and locked.
    unsafe {
        let url = NSURL::from_file_path(path).ok_or("bad path")?;
        let asset = AVURLAsset::URLAssetWithURL_options(&url, None);
        for (media, keys, values) in [
            (
                AVMediaTypeVideo.ok_or("no video")?,
                vec!["PixelFormatType"],
                vec![number(objc2_core_video::kCVPixelFormatType_32BGRA)],
            ),
            (
                AVMediaTypeAudio.ok_or("no audio")?,
                vec![
                    "AVFormatIDKey",
                    "AVLinearPCMBitDepthKey",
                    "AVLinearPCMIsFloatKey",
                    "AVLinearPCMIsBigEndianKey",
                    "AVLinearPCMIsNonInterleaved",
                ],
                [0x6c70_636d, 24, 0, 0, 0].map(number).into(),
            ),
        ] {
            let keys: Vec<_> = keys.into_iter().map(NSString::from_str).collect();
            let keys: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
            let settings = NSDictionary::from_retained_objects(&keys, &values);
            #[allow(deprecated)]
            let tracks = asset.tracksWithMediaType(media);
            assert_eq!(tracks.count(), 1);
            let track = tracks.objectAtIndex(0);
            let reader = AVAssetReader::assetReaderWithAsset_error(&asset)?;
            let output = AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(
                &track,
                Some(&settings),
            );
            reader.addOutput(&output);
            assert!(reader.startReading());
            while let Some(buffer) = autoreleasepool(|_| output.copyNextSampleBuffer()) {
                let time = buffer.presentation_time_stamp();
                let seconds = time.value as f64 / f64::from(time.timescale);
                if let Some(image) = buffer.image_buffer() {
                    let k = out.pictures;
                    assert!((seconds * 60. - k as f64).abs() < 1e-6, "{k} at {seconds}");
                    if keep.contains(&k) {
                        CVPixelBufferLockBaseAddress(&image, CVPixelBufferLockFlags::ReadOnly);
                        let row = CVPixelBufferGetBytesPerRow(&image);
                        let base = CVPixelBufferGetBaseAddress(&image).cast::<u8>();
                        let mut pixels = Vec::with_capacity(width * height * 4);
                        for y in 0..height {
                            let line = std::slice::from_raw_parts(base.add(y * row), width * 4);
                            pixels.extend_from_slice(line);
                        }
                        CVPixelBufferUnlockBaseAddress(&image, CVPixelBufferLockFlags::ReadOnly);
                        out.kept.push((k, pixels));
                    }
                    out.pictures += 1;
                } else if let Some(block) = buffer.data_buffer() {
                    if out.sound_starts < 0. {
                        out.sound_starts = seconds;
                    }
                    let mut bytes = vec![0u8; block.data_length()];
                    let into = NonNull::from(&mut bytes[..]).cast();
                    block.copy_data_bytes(0, bytes.len(), into);
                    let one = |b: &[u8]| i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8;
                    let frames = bytes.chunks_exact(6);
                    out.sound
                        .extend(frames.map(|f| [one(&f[..3]), one(&f[3..])]));
                }
            }
            assert_eq!(reader.status(), AVAssetReaderStatus::Completed);
        }
    }
    Ok(out)
}

/// Mean difference per color, 0 to 255, over every seventh value.
fn difference(a: &[u8], b: &[u8]) -> f64 {
    let pairs = a.iter().zip(b).step_by(7);
    let count = pairs.len() as f64;
    let sum: u64 = pairs.map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
    sum as f64 / count
}

/// The decoded picture `k` is the one drawn for `k`, not one of its neighbors.
fn assert_pictures(dir: &Path, size: VideoSize, decoded: &Decoded) -> TestResult {
    let mut video = Video::open(&dir.join("song.mid"), size, RATE)?;
    let mut renderer = VideoRenderer::new(size)?;
    let mut drawn = |k: u64| -> TestResult<Vec<u8>> {
        renderer.draw(video.picture(k)?)?;
        Ok(renderer.read()?)
    };
    for (k, pixels) in &decoded.kept {
        let expected = drawn(*k)?;
        let same = difference(pixels, &expected);
        assert!(same < 1., "picture {k} differs by {same:.2}");
        for other in [k.saturating_sub(1), k + 1] {
            if other != *k && other < decoded.pictures {
                let neighbor = drawn(other)?;
                let shifted = difference(pixels, &neighbor);
                let still = neighbor == expected;
                assert!(
                    still || same < shifted,
                    "{k} looks like {other}: {same} {shifted}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn a_mov_holds_every_sample_and_every_picture_at_its_time() -> TestResult {
    let _alone = alone();
    let dir = tempfile::tempdir()?;
    let sound = clicks(3., RATE);
    let (path, written) = export(
        dir.path(),
        MovieFormat::Mov,
        VideoSize::FullHd,
        &sound,
        RATE,
    )?;
    let expected = Video::open(&dir.path().join("song.mid"), VideoSize::FullHd, RATE)?;
    let frames = expected.frames();
    // The last note ends at 2.25 s and leaves the screen three seconds later.
    assert_eq!(frames, 316);

    let decoded = decode(&path, VideoSize::FullHd, &[0, 1, 59, 61, 121, 150, 200])?;
    assert_eq!(decoded.pictures, frames);
    assert_eq!(decoded.kept.len(), 7);
    assert_pictures(dir.path(), VideoSize::FullHd, &decoded)?;

    // Bit for bit what a 24-bit WAV file holds, then silence to the end.
    assert_eq!(decoded.sound_starts, 0.);
    assert_eq!(decoded.sound.len() as u64, expected.sample(frames));
    let one = |s: f32| {
        let [a, b, c] = msk_audio::pcm24(s);
        i32::from_le_bytes([0, a, b, c]) >> 8
    };
    let (music, rest) = decoded.sound.split_at(sound.len());
    assert!(music.iter().zip(&sound).all(|(a, b)| *a == b.map(one)));
    assert!(rest.iter().all(|s| *s == [0, 0]));
    assert_eq!(
        (written.clipped, written.silence),
        (false, rest.len() as u64)
    );
    Ok(())
}

#[test]
fn an_mp4_keeps_sound_and_pictures_together() -> TestResult {
    let _alone = alone();
    // macOS converts 96 kHz for AAC.
    for (rate, decoded_rate) in [(48_000, 48_000), (44_100, 44_100), (96_000, 48_000)] {
        let dir = tempfile::tempdir()?;
        let sound = clicks(3., rate);
        let (path, _) = export(
            dir.path(),
            MovieFormat::Mp4,
            VideoSize::FullHd,
            &sound,
            rate,
        )?;
        let decoded = decode(&path, VideoSize::FullHd, &[61, 121])?;
        assert_eq!(decoded.kept.len(), 2);
        if rate == RATE {
            assert_pictures(dir.path(), VideoSize::FullHd, &decoded)?;
        }
        // AAC smears a click, but its peak stays.
        for second in 1..3 {
            let around = second * decoded_rate - 2_000..second * decoded_rate + 2_000;
            let peak = around
                .max_by_key(|&i| decoded.sound[i][0].abs())
                .ok_or("no sound")?;
            let off = (peak as f64 / decoded_rate as f64 - second as f64).abs();
            assert!(off < 1e-3, "{rate}: the click is {off} s off");
        }
        let length = decoded.sound.len() as f64 / decoded_rate as f64;
        assert!(
            (length - decoded.pictures as f64 / 60.).abs() < 0.05,
            "{length}"
        );
    }
    Ok(())
}

#[test]
fn four_k_and_sound_that_rings_longer_than_the_notes_are_seen() -> TestResult {
    let _alone = alone();
    let dir = tempfile::tempdir()?;
    // Ends in the middle of a picture.
    let sound = clicks(6.01, RATE);
    let (path, written) = export(
        dir.path(),
        MovieFormat::Mov,
        VideoSize::UltraHd,
        &sound,
        RATE,
    )?;
    let decoded = decode(&path, VideoSize::UltraHd, &[121, 360])?;
    assert_eq!(decoded.pictures, 361);
    assert_eq!(decoded.sound.len(), 361 * 800);
    assert_eq!(written.silence, 361 * 800 - sound.len() as u64);
    assert_pictures(dir.path(), VideoSize::UltraHd, &decoded)
}

#[test]
fn a_cancelled_or_failed_video_leaves_what_was_there() -> TestResult {
    let _alone = alone();
    let dir = tempfile::tempdir()?;
    let song = song(dir.path())?;
    let path = dir.path().join("movie.mov");
    std::fs::write(&path, b"older")?;
    let open = |path: &Path| -> TestResult<Movie> {
        let video = Video::open(&song, VideoSize::FullHd, RATE)?;
        Ok(Movie::open(
            video,
            file(path, MovieFormat::Mov),
            RATE,
            Arc::default(),
        )?)
    };
    let mut movie = open(&path)?;
    feed(&mut movie, &clicks(1.5, RATE))?;
    drop(movie);
    assert_eq!(std::fs::read(&path)?, b"older");
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 2);

    // The last pictures take a while. They can be cancelled as well.
    let video = Video::open(&song, VideoSize::FullHd, RATE)?;
    let cancel = Arc::<AtomicBool>::default();
    let mut movie = Movie::open(video, file(&path, MovieFormat::Mov), RATE, cancel.clone())?;
    feed(&mut movie, &clicks(0.5, RATE))?;
    let finishing = std::thread::spawn(move || Box::new(movie).finish(&mut |_| {}));
    std::thread::sleep(Duration::from_millis(200));
    let unfinished = |dir: &Path| std::fs::read_dir(dir).map(Iterator::count);
    assert!(unfinished(dir.path())? > 2);
    cancel.store(true, Ordering::Release);
    assert!(finishing.join().map_err(|_| "panicked")?.is_err());
    assert_eq!(std::fs::read(&path)?, b"older");
    assert_eq!(unfinished(dir.path())?, 2);

    // The reason reaches the one who waits for the file.
    let mut movie = open(&dir.path().join("missing/movie.mov"))?;
    let failed =
        feed(&mut movie, &clicks(3., RATE)).and_then(|()| Box::new(movie).finish(&mut |_| {}));
    let reason = failed.err().ok_or("no error")?.to_string();
    assert!(reason.starts_with("Video error: "), "{reason}");
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 2);

    // An older file is replaced only by a complete one.
    let mut movie = open(&path)?;
    let mut loud = clicks(1., RATE);
    loud[100] = [1.5, 0.];
    feed(&mut movie, &loud)?;
    assert!(Box::new(movie).finish(&mut |_| {})?.clipped);
    assert!(std::fs::metadata(&path)?.len() > 10_000);
    Ok(())
}

/// Through the engine and the built-in piano, as the Export button does it.
fn export_from_engine(
    handle: &mut AudioEngineHandle,
    song: &Path,
    path: PathBuf,
    movie: bool,
) -> TestResult<ExportResult> {
    let output = if movie {
        let (song, path) = (song.to_owned(), path.clone());
        ExportOutput::Writer(Box::new(move |rate, cancel| {
            let video = Video::open(&song, VideoSize::FullHd, rate).map_err(io::Error::other)?;
            Ok(Box::new(Movie::open(
                video,
                file(&path, MovieFormat::Mov),
                rate,
                cancel,
            )?))
        }))
    } else {
        ExportOutput::Wav(WavFormat::Pcm24)
    };
    let (tx, rx) = mpsc::channel();
    let request = ExportRequest {
        unfinished: msk_audio::unfinished_export(&path),
        path,
        output,
        song: PreparedSmfPlayback::from_smf(Arc::new(load_smf_bytes(&std::fs::read(song)?)?)),
        velocity: VelocityCurve::from_preset(VelocityCurvePreset::Linear),
        real_time: false,
        listen: false,
    };
    let _export = handle.export(request, move |update| {
        let _ = tx.send(update);
    })?;
    let mut share = 0.;
    loop {
        match rx.recv_timeout(Duration::from_secs(60))? {
            ExportUpdate::Progress(now) => {
                assert!((share..=1.).contains(&now), "{share} {now}");
                share = now;
            }
            // The pictures are counted to the end, not only the sound.
            ExportUpdate::Finished(result) => {
                assert!(!movie || share > 0.8, "{share}");
                return Ok(result);
            }
            other => return Err(format!("{other:?}").into()),
        }
    }
}

#[test]
fn the_piano_in_a_mov_is_the_piano_in_a_wav_and_fades_out() -> TestResult {
    let _alone = alone();
    let dir = tempfile::tempdir()?;
    let song = song(dir.path())?;
    let (mut handle, audio) = create_default_audio_engine(AudioEngineConfig::default())?;
    let mut audio = Box::new(audio);
    handle.set_split_monitor(true, 1.)?;
    let start = Instant::now();
    while handle.monitor_status().pending || !handle.monitor_status().split {
        assert!(start.elapsed() < Duration::from_secs(20), "no handover");
        audio.process_stereo(&mut [0.; 512], &mut [0.; 512], 0);
        std::thread::sleep(Duration::from_millis(1));
    }
    let wav = dir.path().join("song.wav");
    export_from_engine(&mut handle, &song, wav.clone(), false)?;
    let mov = dir.path().join("song.mov");
    let result = export_from_engine(&mut handle, &song, mov.clone(), true)?;

    let size = VideoSize::FullHd;
    let decoded = decode(&mov, size, &[0, 59, 60, 61, 119, 120, 121])?;
    assert_pictures(dir.path(), size, &decoded)?;
    // The length that the app reports is that of the file.
    let length = decoded.sound.len() as f64 / f64::from(RATE);
    assert!((result.length.as_secs_f64() - length).abs() < 1e-6);
    assert_eq!(decoded.sound.len() as u64, decoded.pictures * 800);

    // Same attacks, ringing and fade, sample by sample.
    let bytes = std::fs::read(&wav)?;
    let data = bytes
        .windows(4)
        .position(|w| w == b"data")
        .ok_or("no data")?
        + 8;
    let one = |b: &[u8]| i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8;
    let wav: Vec<_> = bytes[data..]
        .chunks_exact(6)
        .map(|f| [one(&f[..3]), one(&f[3..])])
        .collect();
    let (music, rest) = decoded.sound.split_at(wav.len());
    assert!(music == wav, "the sound differs");
    assert!(rest.iter().all(|s| *s == [0, 0]));

    // A strike is heard within the picture that first shows it.
    let peak = |range: std::ops::Range<usize>| music[range].iter().map(|s| s[0].abs()).max();
    for second in [48_000, 96_000] {
        assert!(peak(second..second + 800) > peak(second - 800..second).map(|p| p * 3));
    }
    // It rings on after the last key was released at 2.25 s, and ends in silence.
    assert!(peak(108_000..112_800) > Some(1_000));
    assert!(peak(music.len() - 480..music.len()) < Some(100));
    Ok(())
}
