use super::*;
use msk_midi::{SmfWriteEvent, load_smf_bytes, write_smf_960_multitrack};
use msk_scene::BackgroundVisual;

const RATE: u32 = 48_000;

fn demo() -> Result<IndexedSong, UiError> {
    IndexedSong::new(msk_midi::generate_expressive_piano_demo()?)
}

fn video(song: IndexedSong, config: VisualizerConfig) -> Video {
    Video::new(song, config, Names::default(), VideoSize::FullHd, RATE)
}

/// One chord after another, each held for most of a second.
fn chords(chords: &[&[u8]]) -> Result<IndexedSong, UiError> {
    const SECOND: u64 = 2 * 960;
    let mut events = Vec::new();
    for (second, chord) in (0..).zip(chords) {
        let mut add = |tick, event| events.push(SmfWriteEvent { tick, event });
        for &pitch in *chord {
            let on = TimestampedMidiEvent::note_on(0, 0, pitch, 90, 0, 0);
            add(second * SECOND, on);
        }
        for &pitch in *chord {
            let off = TimestampedMidiEvent::note_off(0, 0, pitch, 0, 0, 0);
            add(second * SECOND + SECOND * 9 / 10, off);
        }
    }
    let bytes = write_smf_960_multitrack(&[events], &[None], &[])?;
    IndexedSong::new(load_smf_bytes(&bytes)?)
}

/// Notes in view and lights at the keyboard.
fn lights(video: &mut Video, frame: u64) -> Result<(usize, usize), UiError> {
    video.picture(frame)?;
    Ok(video.projection.as_ref().map_or((0, 0), |p| {
        (p.scene.note_bars.len(), p.scene.contacts.len())
    }))
}

#[test]
fn every_picture_starts_on_its_own_sample_and_never_drifts() {
    for rate in [44_100, 48_000, 88_200, 96_000] {
        for second in [0, 1, 59, 3_600, 36_000] {
            assert_eq!(sample_at(second * 60, rate), second * u64::from(rate));
            assert_eq!(time_at(second * 60, rate), second * 1_000_000);
        }
    }
    // 11,025 samples per second do not divide into 60 pictures.
    let steps: Vec<_> = (0..60)
        .map(|k| sample_at(k + 1, 11_025) - sample_at(k, 11_025))
        .collect();
    assert!(steps.iter().all(|n| [183, 184].contains(n)));
    assert_eq!(steps.iter().sum::<u64>(), 11_025);
}

#[test]
fn a_picture_does_not_depend_on_what_was_drawn_before() -> Result<(), UiError> {
    let mut one = video(demo()?, VisualizerConfig::default());
    let mut other = video(demo()?, VisualizerConfig::default());
    let expected = one.picture(500)?.clone();
    for frame in [0, 900, 499, 501, one.frames() - 1] {
        other.picture(frame)?;
    }
    assert_eq!(*other.picture(500)?, expected);
    assert_ne!(*other.picture(501)?, expected);
    Ok(())
}

#[test]
fn both_sizes_show_the_same_layout() -> Result<(), UiError> {
    let mut hd = video(demo()?, VisualizerConfig::default());
    let mut uhd = Video::new(
        demo()?,
        VisualizerConfig::default(),
        Names::default(),
        VideoSize::UltraHd,
        RATE,
    );
    assert_eq!(hd.frames(), uhd.frames());
    hd.picture(700)?;
    uhd.picture(700)?;
    let bars = |video: &Video| video.projection.as_ref().map(|p| p.scene.note_bars.clone());
    assert!(bars(&hd).is_some_and(|bars| !bars.is_empty()));
    assert_eq!(bars(&hd), bars(&uhd));
    Ok(())
}

#[test]
fn it_ends_once_the_notes_and_the_pedal_glow_are_gone() -> Result<(), UiError> {
    for flow_mode in [FlowMode::Rising, FlowMode::Falling] {
        for note_style in [
            msk_scene::NoteStyle::LightStrings,
            msk_scene::NoteStyle::Bars,
        ] {
            let config = VisualizerConfig {
                flow_mode,
                note_style,
                ..Default::default()
            };
            let song = demo()?;
            let notes = &song.playback.smf.notes;
            let last = notes.iter().map(|n| n.end_us).max().unwrap_or(0);
            let mut video = video(song, config);
            let end = video.frames() - 1;
            assert_eq!(lights(&mut video, end)?, (0, 0));
            assert_eq!(lights(&mut video, end + 600)?, (0, 0));
            assert!(video.pedals[end as usize] < PEDAL_GONE);
            // Still there while it sounds.
            let sounding = (last - 50_000) * u64::from(VIDEO_FPS) / 1_000_000;
            assert!(lights(&mut video, sounding)?.0 > 0);
        }
    }
    Ok(())
}

#[test]
fn a_pedal_held_at_the_end_is_let_go() -> Result<(), UiError> {
    let event = |tick, event| SmfWriteEvent { tick, event };
    let bytes = write_smf_960_multitrack(
        &[vec![
            event(0, TimestampedMidiEvent::control_change(0, 0, 64, 127, 0, 0)),
            event(0, TimestampedMidiEvent::note_on(0, 0, 60, 80, 0, 0)),
            event(960, TimestampedMidiEvent::note_off(0, 0, 60, 0, 0, 0)),
        ]],
        &[None],
        &[],
    )?;
    let song = IndexedSong::new(load_smf_bytes(&bytes)?)?;
    let config = VisualizerConfig {
        flow_mode: FlowMode::Falling,
        ..Default::default()
    };
    let video = video(song, config);
    assert_eq!(video.pedals[0], 1.);
    // Half a second of music, then about three until the glow is gone.
    assert!((180..240).contains(&video.frames()), "{}", video.frames());
    Ok(())
}

#[test]
fn it_keeps_the_look_that_the_parts_had() -> Result<(), UiError> {
    use msk_scene::{ColoringMode, strings::Marker};
    let config = VisualizerConfig {
        coloring_mode: ColoringMode::Part,
        ..Default::default()
    };
    let mut song = demo()?;
    let plain = video(song.clone(), config.clone()).picture(500)?.clone();
    let count = lights(&mut video(song.clone(), config.clone()), 500)?.0;

    song.styles[0].style.marker = Some(Marker::Diamond);
    song.styles[0].style.color = Some(msk_core::Oklch::new(0.67, 0.13, 185.));
    let mut styled = video(song.clone(), config.clone());
    assert_ne!(*styled.picture(500)?, plain);

    song.set_visibility(Some(0));
    let hidden = lights(&mut video(song, config), 500)?.0;
    assert!(0 < hidden && hidden < count);
    // Made before the Part was hidden.
    assert_eq!(lights(&mut styled, 500)?.0, count);
    Ok(())
}

#[test]
fn a_video_is_never_transparent() -> Result<(), UiError> {
    let background = |mode| -> Result<_, UiError> {
        let mut video = video(
            demo()?,
            VisualizerConfig {
                background_mode: mode,
                ..Default::default()
            },
        );
        video.picture(0)?;
        Ok(video.projection.map(|p| p.scene.background))
    };
    assert!(matches!(
        background(BackgroundMode::Transparent)?,
        Some(BackgroundVisual::DarkGradient { .. })
    ));
    assert!(matches!(
        background(BackgroundMode::chroma_green())?,
        Some(BackgroundVisual::ChromaKeySolid { .. })
    ));
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn drawing_needs_no_window_and_repeats_to_the_pixel() -> Result<(), UiError> {
    use crate::offscreen::VideoRenderer;
    for size in [VideoSize::FullHd, VideoSize::UltraHd] {
        let config = VisualizerConfig {
            background_mode: BackgroundMode::chroma_green(),
            ..Default::default()
        };
        let mut video = Video::new(demo()?, config, Names::default(), size, RATE);
        // A thread that never had a window.
        let (first, again, pixels) = std::thread::spawn(move || -> Result<_, UiError> {
            let mut renderer = VideoRenderer::new(size)?;
            renderer.draw(video.picture(500)?)?;
            let first = renderer.read()?;
            renderer.draw(video.picture(100)?)?;
            renderer.draw(video.picture(500)?)?;
            Ok((first, renderer.read()?, size.pixels()))
        })
        .join()
        .map_err(|_| UiError::Video("the thread failed".into()))??;
        let (width, height) = pixels;
        assert_eq!(first.len(), width * height * 4);
        assert!(first == again);
        assert!(first.chunks_exact(4).all(|p| p[3] == 255));
        // Green at the top left, a white key at the bottom left.
        assert_eq!(first[..4], [0, 255, 0, 255]);
        let key = (height - height / 100) * width * 4 + width / 100 * 4;
        assert!(first[key..key + 3].iter().all(|&c| c > 180));
        // Notes are drawn.
        let sky = &first[..width * height * 3];
        assert!(sky.chunks_exact(4).any(|p| p[..3] != [0, 255, 0]));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn a_picture_of_another_size_is_refused() -> Result<(), UiError> {
    let mut renderer = crate::offscreen::VideoRenderer::new(VideoSize::UltraHd)?;
    let mut hd = video(demo()?, VisualizerConfig::default());
    assert!(renderer.draw(hd.picture(0)?).is_err());
    Ok(())
}

// Only macOS draws the letters, as only macOS exports videos.
#[cfg(target_os = "macos")]
#[test]
fn names_are_shown_only_where_they_were_chosen() -> Result<(), UiError> {
    let song = chords(&[&[53, 56, 60, 63, 67], &[60]])?;
    let plain = video(song.clone(), VisualizerConfig::default())
        .picture(30)?
        .clone();
    let mut seen = vec![plain];
    for (notes, chord) in [(true, false), (false, true), (true, true)] {
        let names = Names { notes, chord };
        let config = VisualizerConfig::default();
        let mut video = Video::new(song.clone(), config, names, VideoSize::FullHd, RATE);
        let picture = video.picture(30)?.clone();
        // What was drawn before leaves nothing behind.
        video.picture(100)?;
        assert_eq!(*video.picture(30)?, picture);
        assert!(!seen.contains(&picture));
        seen.push(picture);
    }
    Ok(())
}

#[test]
fn a_video_names_each_chord_from_its_first_picture() -> Result<(), UiError> {
    for flow_mode in [FlowMode::Rising, FlowMode::Falling] {
        for note_style in [
            msk_scene::NoteStyle::LightStrings,
            msk_scene::NoteStyle::Bars,
        ] {
            let config = VisualizerConfig {
                flow_mode,
                note_style,
                ..Default::default()
            };
            let mut video = video(chords(&[&[48, 53, 56, 63, 67], &[47, 51, 54, 57]])?, config);
            let mut name = |frame| -> Result<_, UiError> {
                video.picture(frame)?;
                let chord = video.projection.as_mut().and_then(|p| p.scene.chord());
                Ok(chord.map(|chord| chord.to_string()))
            };
            // Between two chords the last name stays.
            for (frame, expected) in [
                (0, Some("Fm9/C")),
                (59, Some("Fm9/C")),
                (60, Some("B7")),
                (143, Some("B7")),
                (145, None),
            ] {
                assert_eq!(name(frame)?.as_deref(), expected, "{frame}");
            }
        }
    }
    Ok(())
}

/// The left hand of the demo plays broken chords and keeps them with the pedal.
#[test]
fn the_demo_names_every_chord_with_its_bass() -> Result<(), UiError> {
    let song = demo()?;
    let frames = song.playback.smf.duration_us * VIDEO_FPS as u64 / 1_000_000;
    let mut video = video(song, VisualizerConfig::default());
    let mut names = Vec::new();
    for frame in 0..frames {
        video.picture(frame)?;
        let chord = video.projection.as_mut().and_then(|p| p.scene.chord());
        let name = chord.map_or_else(|| "-".into(), |chord| chord.to_string());
        if names.last().is_none_or(|(_, last)| *last != name) {
            names.push((frame, name));
        }
    }
    // The first picture at or after the lowest note of each harmony.
    let expected = [
        (0, "Fadd9"),
        (190, "Dm9"),
        (379, "B♭maj7"),
        (559, "C13"),
        (739, "Am7"),
        (824, "Dmadd9"),
        (909, "B♭maj13"),
        (1_078, "Dm/G"),
        (1_171, "C9"),
        (1_263, "Fmaj9"),
    ];
    assert_eq!(names, expected.map(|(at, name)| (at, name.to_owned())));
    Ok(())
}

/// Notes as `(channel, pitch, on, off)` in eighths of a second.
fn band(notes: &[(u8, u8, u64, u64)]) -> Result<IndexedSong, UiError> {
    let mut events = Vec::new();
    for &(channel, pitch, on, off) in notes {
        for (at, event) in [
            (
                on,
                TimestampedMidiEvent::note_on(0, channel, pitch, 90, 0, 0),
            ),
            (
                off,
                TimestampedMidiEvent::note_off(0, channel, pitch, 0, 0, 0),
            ),
        ] {
            events.push(SmfWriteEvent {
                tick: at * 240,
                event,
            });
        }
    }
    let bytes = write_smf_960_multitrack(&[events], &[None], &[])?;
    IndexedSong::new(load_smf_bytes(&bytes)?)
}

#[test]
fn a_held_bass_keeps_its_name_and_drums_have_no_pitch() -> Result<(), UiError> {
    let mut notes = vec![(1, 36, 0, 16)];
    for (at, pitch) in (0..).zip([60, 64, 67, 64, 60, 64, 67, 64]) {
        notes.push((0, pitch, at, at + 1));
        notes.push((9, [36, 42, 38, 46][at as usize % 4], at, at + 1));
    }
    let mut video = video(band(&notes)?, VisualizerConfig::default());
    for frame in 0..119 {
        video.picture(frame)?;
        let chord = video.projection.as_mut().and_then(|p| p.scene.chord());
        assert_eq!(
            chord.map(|c| c.to_string()).as_deref(),
            Some("C"),
            "{frame}"
        );
    }
    Ok(())
}
