use super::*;
use msk_midi::{SmfWriteEvent, load_smf_bytes, write_smf_960_multitrack};

fn tick(now: u64, config: &VisualizerConfig) -> Tick<'_> {
    Tick {
        now,
        config,
        channels: u16::MAX,
        song: None,
        manual_ms: 0.,
    }
}

fn ms(ms: u64) -> Option<Duration> {
    Some(Duration::from_millis(ms))
}

#[test]
fn master_and_local_latencies_do_not_stack() {
    let mut t = AudioTelemetry::new(48_000, 240).snapshot();
    t.driver_out_latency_frames = 480;
    t.effective_pdc_samples = 96;
    let local = Timing::local(&t, ms(8));
    let split = msk_audio::MonitorStatus {
        split: true,
        master_effective_ms: 4096. / 48.,
        ..Default::default()
    };
    let master = Timing::capture(&t, Some(20_000), Some(split), ms(16), 25.);
    assert_eq!((master.route_us, master.pdc_us), (20_000, 85_333));
    assert_eq!(master.output_time(500_000), Some(471_000));
    assert_eq!((local.route_us, local.pdc_us), (15_000, 2_000));
    assert_eq!(local.output_time(500_000), Some(493_000));
    let direct = Timing::capture(&t, Some(20_000), None, ms(16), 0.);
    assert_eq!((direct.route_us, direct.pdc_us), (20_000, 2_000));
    let offline = Timing::capture(&t, None, Some(split), ms(16), -100.);
    assert_eq!(
        (offline.route_us, offline.pdc_us),
        (local.route_us, local.pdc_us)
    );
    assert_eq!(Timing::new(0, 0, ms(8), 0.).output_time(0), Some(8_000));
    assert_eq!(Timing::new(20_000, 0, ms(8), 0.).output_time(0), None);
    assert_eq!(Timing::local(&t, None).lead_us, 8_333);
}

#[test]
fn live_cursors_follow_independent_pedals_and_survive_reopening() {
    let config = VisualizerConfig::default();
    let local = Timing::new(0, 0, ms(8), 0.);
    let delayed = Timing::new(10_000, 0, ms(10), 200.);
    let mut views = Timeline::default();
    views.ingest(TimestampedMidiEvent::note_on(100_000, 0, 60, 100, 1, 0));
    views.ingest(TimestampedMidiEvent::control_change(
        110_000, 0, 64, 127, 1, 0,
    ));
    views.advance(&tick(150_000, &config), local, delayed, true);
    let frame = |target| views.frame(target, &config, u16::MAX, &[], None);
    assert_eq!(frame(DisplayTarget::Local).pedal, 1.);
    assert_eq!(frame(DisplayTarget::ViewOnly).pedal, 0.);
    assert!(frame(DisplayTarget::ViewOnly).live_notes.is_empty());
    views.ingest(TimestampedMidiEvent::note_off(230_000, 0, 60, 0, 1, 0));
    views.ingest(TimestampedMidiEvent::control_change(
        245_000, 0, 64, 0, 1, 0,
    ));
    views.advance(&tick(300_000, &config), local, local, false);
    assert!(views.capture.is_none());
    views.advance(&tick(350_000, &config), local, delayed, true);
    let frame = |target| views.frame(target, &config, u16::MAX, &[], None);
    let remote = frame(DisplayTarget::ViewOnly);
    assert_eq!(remote.live_time, 150_000);
    assert_eq!(remote.pedal, 1.);
    let here = frame(DisplayTarget::Local);
    assert_eq!(here.live_time, 350_000);
    assert!(here.pedal < remote.pedal);
    let span = remote.live_notes[0];
    assert!(
        span.end_us
            .is_some_and(|end| end > remote.live_time && end < here.live_time)
    );
    assert!(std::ptr::eq(here.live_notes, remote.live_notes));
    views.clear();
    assert!(!views.active());
    assert!(views.history.spans().is_empty());
}

#[test]
fn pedal_only_capture_keeps_ticking_until_the_delayed_release() {
    let config = VisualizerConfig::default();
    let local = Timing::new(0, 0, ms(8), 0.);
    let delayed = Timing::new(10_000, 0, ms(10), 300.);
    let mut views = Timeline::default();
    for (now, value) in [(500_000, 127), (900_000, 0)] {
        views.ingest(TimestampedMidiEvent::control_change(
            now, 0, 64, value, 0, 0,
        ));
        views.advance(&tick(now, &config), local, delayed, true);
        assert!(views.active());
        views.advance(&tick(now + 300_000, &config), local, delayed, true);
        assert_eq!(
            views.display(DisplayTarget::ViewOnly).target,
            f32::from(value) / 127.
        );
    }
    // The 520 ms release needs over three seconds to settle within 0.002.
    for i in 0..40 {
        views.advance(
            &tick(1_300_000 + i * 100_000, &config),
            local,
            delayed,
            true,
        );
    }
    assert!(!views.active());
}

#[test]
fn obs_offset_moves_only_the_capture_of_a_live_performance() {
    let config = VisualizerConfig::default();
    let local = Timing::new(10_000, 0, ms(8), 0.);
    let mut views = Timeline::default();
    views.ingest(TimestampedMidiEvent::note_on(500_000, 0, 60, 100, 1, 0));
    views.ingest(TimestampedMidiEvent::control_change(
        500_000, 0, 64, 127, 1, 0,
    ));
    // Later offsets also move ViewOnly back before a strike it has already shown.
    for (offset, time, target) in [
        (0., 698_000, 1.),
        (300., 398_000, 0.),
        (100., 598_000, 1.),
        (-100., 700_000, 1.),
    ] {
        let capture = Timing::new(10_000, 0, ms(8), offset);
        views.advance(&tick(700_000, &config), local, capture, true);
        let here = views.display(DisplayTarget::Local);
        assert_eq!((here.live_time, here.target), (Some(698_000), 1.));
        let remote = views.display(DisplayTarget::ViewOnly);
        assert_eq!((remote.live_time, remote.target), (Some(time), target));
    }
}

#[test]
fn view_opened_late_still_has_the_history_at_its_delayed_edge() {
    let config = VisualizerConfig {
        note_style: msk_scene::NoteStyle::Bars,
        ..Default::default()
    };
    let local = Timing::new(10_000, 0, ms(8), 0.);
    // 4096 plug-in frames plus queue and driver at 48 kHz, with the largest offset.
    let delayed = Timing::new(120_000, 0, ms(16), 300.);
    let now = 10_000_000;
    let edge = now - 404_000 - span_us(&config);
    let mut views = Timeline::default();
    for (time, value) in [(edge - 50_000, 90), (edge + 20_000, 40)] {
        views.ingest(TimestampedMidiEvent::control_change(
            time, 0, 64, value, 1, 0,
        ));
    }
    views.ingest(TimestampedMidiEvent::note_on(edge, 0, 60, 100, 1, 0));
    views.ingest(TimestampedMidiEvent::note_off(
        edge + 10_000,
        0,
        60,
        0,
        1,
        0,
    ));
    views.advance(&tick(now, &config), local, local, false);
    views.advance(&tick(now, &config), local, delayed, true);
    let frame = views.frame(DisplayTarget::ViewOnly, &config, u16::MAX, &[], None);
    assert_eq!(frame.live_time - span_us(&config), edge);
    assert_eq!(frame.live_notes.len(), 1);
    assert_eq!(views.history.visible_sustain_at(u16::MAX, edge), 90);
}

fn song() -> Result<IndexedSong, UiError> {
    let events = vec![
        SmfWriteEvent {
            tick: 0,
            event: TimestampedMidiEvent::note_on(0, 0, 60, 100, 0, 0),
        },
        SmfWriteEvent {
            tick: 192,
            event: TimestampedMidiEvent::control_change(0, 0, 64, 127, 0, 0),
        },
        SmfWriteEvent {
            tick: 960,
            event: TimestampedMidiEvent::note_off(0, 0, 60, 0, 0, 0),
        },
    ];
    let bytes = write_smf_960_multitrack(&[events], &[], &[])?;
    IndexedSong::new(load_smf_bytes(&bytes)?)
}

/// Playback of `song_us` from the given moment, as the engine reports it.
fn playing(revision: u64, at: u64, song_us: u64, speed: f64) -> AudioTelemetrySnapshot {
    let mut t = AudioTelemetry::new(48_000, 240).snapshot();
    t.transport_revision = revision;
    t.transport_start_us = at;
    t.callback_anchor_us = at;
    t.anchor_song_us = song_us;
    t.playback_speed = speed;
    t.transport_playing = true;
    t.is_playing = true;
    t
}

fn song_tick<'a>(now: u64, config: &'a VisualizerConfig, song: &'a IndexedSong) -> Tick<'a> {
    Tick {
        song: Some(song),
        ..tick(now, config)
    }
}

#[test]
fn song_offsets_apply_once_before_speed_and_do_not_move_control() -> Result<(), UiError> {
    let song = song()?;
    let config = VisualizerConfig::default();
    let mut views = Timeline::default();
    views.follow(&playing(1, 1_000_000, 0, 2.), true);
    let local = Timing::new(8_000, 0, ms(8), 0.);
    for (offset, expected) in [
        (150., None),
        (100., Some(0)),
        (80., Some(40_000)),
        (-100., Some(400_000)),
    ] {
        let mut input = song_tick(1_110_000, &config, &song);
        input.manual_ms = 10.;
        let capture = Timing::new(16_000, 0, ms(16), offset);
        views.advance(&input, local, capture, true);
        let here = views.display(DisplayTarget::Local);
        let remote = views.display(DisplayTarget::ViewOnly);
        assert_eq!(here.song_time, Some(200_000));
        assert_eq!(here.target, 1.);
        assert_eq!(remote.song_time, expected);
        assert_eq!(remote.target, if offset < 0. { 1. } else { 0. });
        assert_eq!(here.notes.len(), 1);
        assert_eq!(remote.notes.len(), usize::from(expected.is_some()));
    }
    Ok(())
}

#[test]
fn natural_end_and_pause_reach_each_display_with_its_own_sound() -> Result<(), UiError> {
    let song = song()?;
    let config = VisualizerConfig::default();
    let duration = song.playback.smf.duration_us;
    let local = Timing::new(8_000, 0, ms(8), 0.);
    let delayed = Timing::new(8_000, 0, ms(8), 100.);
    let mut views = Timeline::default();
    views.follow(&playing(1, 1_000_000, duration - 50_000, 1.), true);
    let mut stopped = playing(2, 1_050_000, duration, 1.);
    stopped.transport_playing = false;
    stopped.is_playing = false;
    views.follow(&stopped, true);
    views.advance(&song_tick(1_075_000, &config, &song), local, delayed, true);
    assert_eq!(views.local.song_time, None);
    // The seek bar follows the engine again, but ViewOnly is still playing.
    assert_eq!(views.playhead(), None);
    let remote = views.display(DisplayTarget::ViewOnly);
    assert!(remote.behind && remote.song_time.is_none());
    assert!(views.active());
    views.advance(&song_tick(1_120_000, &config, &song), local, delayed, true);
    let remote = views.display(DisplayTarget::ViewOnly);
    assert_eq!(remote.song_time, Some(duration - 30_000));
    views.advance(&song_tick(1_155_000, &config, &song), local, delayed, true);
    let remote = views.display(DisplayTarget::ViewOnly);
    assert!(!remote.behind && remote.song_time.is_none());
    Ok(())
}

#[test]
fn replacing_the_song_never_draws_it_at_the_old_position() -> Result<(), UiError> {
    let song = song()?;
    let config = VisualizerConfig::default();
    let local = Timing::new(8_000, 0, ms(8), 0.);
    let mut views = Timeline::default();
    let old = playing(7, 1_000_000, 0, 1.);
    views.follow(&old, true);
    views.clear_song();
    // The engine is still finishing the previous song.
    views.follow(&old, false);
    views.advance(&song_tick(1_100_000, &config, &song), local, local, true);
    assert!(views.local.notes.is_empty() && views.local.song_time.is_none());
    views.follow(&playing(9, 1_110_000, 0, 1.), true);
    views.advance(&song_tick(1_120_000, &config, &song), local, local, true);
    assert_eq!(views.local.song_time, Some(10_000));
    Ok(())
}

#[test]
fn plugin_delay_changes_only_affect_sound_rendered_afterwards() {
    let config = VisualizerConfig::default();
    let mut views = Timeline::default();
    let local = Timing::new(8_000, 0, ms(8), 0.);
    let fast = Timing::new(108_000, 0, ms(8), 0.);
    let slow = Timing::new(108_000, 50_000, ms(8), 0.);
    let heard = |views: &Timeline| views.display(DisplayTarget::ViewOnly).live_time;
    views.advance(&tick(1_000_000, &config), local, fast, true);
    // Changed at 1.0 s, audible 100 ms later.
    for (now, timing, expected) in [
        (1_004_000, slow, 904_000),
        (1_100_000, slow, 1_000_000),
        (1_104_000, slow, 954_000),
        (1_500_000, slow, 1_350_000),
        (1_504_000, fast, 1_354_000),
        (1_604_000, fast, 1_504_000),
    ] {
        views.advance(&tick(now, &config), local, timing, true);
        assert_eq!(heard(&views), Some(expected), "at {now}");
        assert_eq!(views.local.live_time, Some(now));
    }
}

#[test]
fn pedal_glow_catches_up_after_the_computer_sleeps() {
    let config = VisualizerConfig::default();
    let local = Timing::new(8_000, 0, ms(8), 0.);
    let mut views = Timeline::default();
    let pedal = |at, value| TimestampedMidiEvent::control_change(at, 0, 64, value, 1, 0);
    views.ingest(TimestampedMidiEvent::note_on(100_000, 0, 60, 90, 1, 0));
    views.ingest(pedal(100_000, 127));
    views.advance(&tick(100_000, &config), local, local, true);
    views.ingest(pedal(200_000, 0));
    views.advance(&tick(200_000, &config), local, local, true);
    assert!(views.local.pedal.value() > 0.5);
    views.advance(&tick(60_000_000, &config), local, local, true);
    for view in [DisplayTarget::Local, DisplayTarget::ViewOnly] {
        assert!(views.display(view).pedal.value() < 0.001);
        assert_eq!(views.display(view).live_time, Some(60_000_000));
    }
}

/// Runs the real engine through a minute of transport changes in simulated time and
/// checks both displays against the audio block each of them is hearing.
#[test]
fn displays_follow_the_audible_block_through_seeks_loops_and_speed_changes() -> Result<(), UiError>
{
    const FRAMES: usize = 480;
    const LAST: u64 = 60_000_000;
    let events = vec![
        SmfWriteEvent {
            tick: 0,
            event: TimestampedMidiEvent::note_on(0, 0, 60, 100, 0, 0),
        },
        // 120 seconds at 120 bpm.
        SmfWriteEvent {
            tick: 960 * 240,
            event: TimestampedMidiEvent::note_off(0, 0, 60, 0, 0, 0),
        },
    ];
    let bytes = write_smf_960_multitrack(&[events], &[], &[])?;
    let song = IndexedSong::new(load_smf_bytes(&bytes)?)?;
    let (mut handle, mut kernel) =
        msk_audio::create_audio_engine(msk_audio::AudioEngineConfig::default())?;
    handle.load_prepared_smf(song.playback.clone())?;
    handle.set_playing(true)?;
    let config = VisualizerConfig::default();
    let local = Timing::new(12_000, 0, ms(8), 0.);
    let capture = Timing::new(60_000, 0, ms(16), 250.);
    let mut views = Timeline::default();
    let (mut l, mut r) = ([0.; FRAMES], [0.; FRAMES]);
    // The Monitor's crystal runs 200 ppm slow against the computer's clock.
    let period = 10_002.0;
    let mut blocks: Vec<AudioTelemetrySnapshot> = Vec::new();
    let mut commands = [
        (2_000_000, 0),
        (4_000_000, 1),
        (6_000_000, 2),
        (6_100_000, 0),
        (20_000_000, 3),
        (22_000_000, 4),
        (24_000_000, 5),
        (25_000_000, 0),
        (40_000_000, 6),
        (41_000_000, 5),
    ]
    .into_iter()
    .peekable();
    let mut compared = [0; 2];
    let mut n = 0u64;
    let mut now = 0;
    while now < LAST {
        // Irregular repaints, including a 200 ms stall every few seconds.
        now += if n % 700 == 0 {
            200_000
        } else {
            3_000 + n * 7 % 6_000
        };
        n += 1;
        while (blocks.len() as f64 * period) as u64 <= now {
            let at = (blocks.len() as f64 * period) as u64;
            while let Some((_, command)) = commands.next_if(|&(due, _)| due <= at) {
                match command {
                    0 => handle.seek_us(30_000_000)?,
                    1 => handle.set_playback_speed(0.5)?,
                    2 => handle.set_playback_speed(2.)?,
                    // A 730.5 ms loop, so that B falls inside a block.
                    3 => handle.set_ab_loop(Some(msk_midi::AbLoopRange::new(
                        50_000_000, 50_730_500, true,
                    )?))?,
                    4 => handle.set_playing(false)?,
                    5 => handle.set_playing(true)?,
                    _ => handle.set_ab_loop(None)?,
                }
            }
            kernel.process_stereo(&mut l, &mut r, at);
            handle.collect_garbage();
            blocks.push(handle.telemetry_snapshot());
        }
        let Some(newest) = blocks.last() else {
            continue;
        };
        views.follow(newest, true);
        views.advance(&song_tick(now, &config, &song), local, capture, true);
        for (i, (target, timing)) in [
            (DisplayTarget::Local, local),
            (DisplayTarget::ViewOnly, capture),
        ]
        .into_iter()
        .enumerate()
        {
            let Some(heard) = timing.output_time(now) else {
                continue;
            };
            let next = blocks.partition_point(|b| b.callback_anchor_us <= heard);
            // Look only at sound that has really been rendered already.
            let (Some(block), Some(following)) =
                (next.checked_sub(1).map(|i| &blocks[i]), blocks.get(next))
            else {
                continue;
            };
            let into = (heard - block.callback_anchor_us) as f64;
            let mut expected = block.anchor_song_us as f64 + into * block.playback_speed;
            if let Some((a, b)) = block.loop_range_us
                && expected >= b as f64
            {
                expected -= (b - a) as f64;
            }
            let shown = views.display(target).song_time;
            if !block.transport_playing {
                assert_eq!(shown, None, "{target:?} at {now}");
                continue;
            }
            let shown = shown.map_or(f64::NAN, |v| v as f64);
            assert!(
                (shown - expected).abs() < 2_000.,
                "{target:?} at {now}: {shown} instead of {expected}, then {}",
                following.anchor_song_us,
            );
            compared[i] += 1;
        }
    }
    // Control often looks at a block that is still being rendered.
    assert!(compared[0] > 3_000 && compared[1] > 9_000, "{compared:?}");
    assert!(commands.next().is_none());
    // The dated changes do not accumulate.
    assert!(views.transport.segments.len() < 8);
    Ok(())
}

#[test]
fn notes_advance_in_even_steps_although_windows_draw_unevenly() -> Result<(), UiError> {
    let long = [(0, 100), (9_600, 0)].map(|(tick, velocity)| SmfWriteEvent {
        tick,
        event: TimestampedMidiEvent::note_on(0, 0, 60, velocity, 0, 0),
    });
    let bytes = write_smf_960_multitrack(&[long.to_vec()], &[], &[])?;
    let song = IndexedSong::new(load_smf_bytes(&bytes)?)?;
    let config = VisualizerConfig::default();
    let interval = Some(Duration::from_nanos(16_666_667));
    let mut views = Timeline::default();
    views.follow(&playing(1, 1_000_000, 0, 1.), true);
    let mut last = None;
    // Each picture is drawn up to 3 ms late, one is skipped, and the device
    // reports 10 or 20 ms in turn.
    for n in (0..60).filter(|&n| n != 40) {
        let late = [0, 2_900, 700, 1_900, 200][n % 5];
        let due = 1_100_000 + n as u64 * 16_667;
        let timing = Timing::new(10_000 + 10_000 * (n as u64 % 2), 0, interval, 0.);
        // The timer runs at its own pace in between.
        views.advance(
            &song_tick(due - 1_300, &config, &song),
            timing,
            timing,
            false,
        );
        let input = song_tick(due + late, &config, &song);
        views.present(DisplayTarget::Local, &input, timing, interval);
        let here = views.display(DisplayTarget::Local).song_time.unwrap_or(0) as i64;
        if let Some((before, at)) = last.replace((n, here))
            && n > 10
        {
            let steps = (n - before) as i64;
            assert!(
                (here - at - steps * 16_667).abs() < 600,
                "{n}: {}",
                here - at
            );
        }
    }
    // A real change of the delay applies at once.
    let at = 1_100_000 + 60 * 16_667;
    let moved = Timing::new(115_000, 0, interval, 0.);
    views.present(
        DisplayTarget::Local,
        &song_tick(at, &config, &song),
        moved,
        interval,
    );
    let here = views.display(DisplayTarget::Local).song_time.unwrap_or(0);
    assert!(here.abs_diff(at + 16_667 - 1_000_000 - 115_000) < 2_000);
    Ok(())
}
