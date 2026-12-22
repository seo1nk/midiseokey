//! WAV-01 offline Master takes against the MIDI clock, the dry monitor and faults.
use msk_audio::{
    AudioEngineConfig, AudioEngineHandle, AudioEngineKernel, AudioError, MasterRecorder, WavFormat,
    WavUpdate, create_audio_engine,
};
use msk_midi::{load_smf_file, recording::RecordingWorker, stamp_raw_midi_message};
use msk_plugin::{
    PluginCategory, PluginError, PluginEventKind, ProcessTransportContext, RealtimeAudioProcessor,
    SampleAccurateEvent, SimulatedHighPdcFxProcessor as Delay,
};
use std::{
    path::Path,
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

type TestResult = Result<(), Box<dyn std::error::Error>>;
const TIMEOUT: Duration = Duration::from_secs(5);
const BLOCK: u64 = 256;

/// One full-scale sample per key, so any other sound in the file is a leak.
struct Impulse(Option<Receiver<()>>);
impl RealtimeAudioProcessor for Impulse {
    fn name(&self) -> &str {
        "Impulse"
    }
    fn category(&self) -> PluginCategory {
        PluginCategory::Instrument
    }
    fn prepare(&mut self, _: f64, _: usize) -> Result<(), PluginError> {
        Ok(())
    }
    fn reset(&mut self) {}
    fn process(
        &mut self,
        l: &mut [f32],
        r: &mut [f32],
        events: &[SampleAccurateEvent],
        _: &ProcessTransportContext,
    ) {
        if let Some(gate) = self.0.take() {
            let _ = gate.recv_timeout(TIMEOUT);
        }
        l.fill(0.);
        r.fill(0.);
        for event in events {
            if let PluginEventKind::NoteOn { .. } = event.kind {
                l[event.sample_offset as usize] = 0.5;
                r[event.sample_offset as usize] = -0.25;
            }
        }
    }
}

struct Rig {
    handle: AudioEngineHandle,
    audio: AudioEngineKernel,
    wav: MasterRecorder,
    updates: Receiver<(u64, WavUpdate)>,
    frame: u64,
}

fn us(frame: u64) -> u64 {
    frame * 1_000_000 / 48_000
}

impl Rig {
    fn new(gate: Option<Receiver<()>>) -> Result<Self, AudioError> {
        let (mut handle, audio) = create_audio_engine(AudioEngineConfig::default())?;
        handle.insert_processor(0, Box::new(Impulse(gate)), None)?;
        let (tx, updates) = mpsc::channel();
        let wav = MasterRecorder::start(&mut handle, move |id, update| {
            let _ = tx.send((id, update));
        })?;
        Ok(Self {
            handle,
            audio,
            wav,
            updates,
            frame: 0,
        })
    }

    /// Renders whole blocks up to `frame` and returns the monitor's peak.
    fn render(&mut self, frame: u64) -> f32 {
        let mut peak = 0f32;
        while self.frame < frame {
            let mut l = [0.; BLOCK as usize];
            let mut r = [0.; BLOCK as usize];
            self.audio.process_stereo(&mut l, &mut r, us(self.frame));
            peak = l.iter().fold(peak, |p, s| p.max(s.abs()));
            self.frame += BLOCK;
        }
        peak
    }

    fn note(&mut self, frame: u64) -> TestResult {
        self.handle.push_live_midi(
            stamp_raw_midi_message(&[0x90, 60, 100], us(frame), 0).ok_or("invalid note")?,
        )?;
        Ok(())
    }

    fn begin(&mut self, id: u64, dir: &Path, format: WavFormat, frame: u64) -> TestResult {
        self.wav
            .begin(&self.handle, id, dir.into(), format, us(frame))?;
        Ok(())
    }

    fn end(&self, frame: u64) -> TestResult {
        Ok(self.wav.end(&self.handle, us(frame))?)
    }
}

/// Stereo frames of a finished file, scaled to -1..1.
fn read(path: &Path) -> Result<Vec<[f32; 2]>, Box<dyn std::error::Error>> {
    let bytes = std::fs::read(path)?;
    let width = usize::from(bytes[34]) / 8;
    let (header, data) = bytes.split_at(80);
    assert_eq!(header[76..80], (data.len() as u32).to_le_bytes());
    Ok(data
        .chunks_exact(width * 2)
        .map(|frame| {
            [&frame[..width], &frame[width..]].map(|s| match *s {
                [a, b, c] => (i32::from_le_bytes([0, a, b, c]) >> 8) as f32 / 8_388_608.,
                [a, b, c, d] => f32::from_le_bytes([a, b, c, d]),
                _ => f32::NAN,
            })
        })
        .collect())
}

fn impulses(frames: &[[f32; 2]]) -> Vec<(usize, [f32; 2])> {
    let sounding = frames.iter().copied().enumerate();
    sounding.filter(|(_, f)| *f != [0.; 2]).collect()
}

#[test]
fn midi_and_master_share_one_origin_and_length_in_both_monitor_modes() -> TestResult {
    for split in [false, true] {
        let dir = tempfile::tempdir()?;
        let (midi, saved) =
            RecordingWorker::start(Some(dir.path().join("wal")), dir.path().into())?;
        let mut rig = Rig::new(None)?;
        rig.handle
            .insert_processor(1, Box::new(Delay::new(703)), None)?;
        rig.handle.set_split_monitor(split, 1.)?;
        rig.render(1_024);
        // Records start and stop between callbacks, off the block grid.
        let format = if split {
            WavFormat::Float32
        } else {
            WavFormat::Pcm24
        };
        rig.begin(9, dir.path(), format, 1_100)?;
        midi.start_take(us(1_100), 9)?;
        rig.render(24_064);
        rig.note(24_064)?;
        for bytes in [[0x90, 60, 100], [0x80, 60, 0]] {
            let event = stamp_raw_midi_message(&bytes, us(24_064), 0).ok_or("invalid note")?;
            midi.push_pc(event)?;
        }
        let monitor = rig.render(48_128);
        // The piano plays only in the split monitor, which stays out of the file.
        assert_eq!(monitor == 0.5, !split, "{monitor}");
        // This key is still inside the 703-frame delay when the take ends.
        rig.note(48_128)?;
        rig.render(48_384);
        rig.end(48_300)?;
        midi.set_recording_at(false, us(48_300))?;
        assert!(rig.updates.recv_timeout(Duration::from_millis(50)).is_err());
        rig.render(50_000);
        let (id, update) = rig.updates.recv_timeout(TIMEOUT)?;
        let WavUpdate::Saved {
            path,
            clipped,
            latency_changed,
        } = update
        else {
            return Err(format!("{update:?}").into());
        };
        assert_eq!((id, clipped, latency_changed), (9, false, false));
        assert_eq!(path, dir.path().join("rec_9_0.wav"));
        let audio = read(&path)?;
        assert_eq!(audio.len(), 48_300 - 1_100);
        assert_eq!(
            impulses(&audio),
            [
                (24_064 - 1_100, [0.5, -0.25]),
                (48_128 - 1_100, [0.5, -0.25])
            ]
        );

        midi.shutdown(us(50_000))?;
        let done = midi.completion();
        let deadline = Instant::now() + TIMEOUT;
        while done.try_recv().is_err() && !done.is_closed() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        drop(saved);
        // The same stem, and the key at the same place within one MIDI tick.
        let song = load_smf_file(dir.path().join("rec_9_0.mid"))?;
        let note = song.notes.first().ok_or("missing MIDI note")?;
        assert!(note.start_us.abs_diff(us(24_064 - 1_100)) <= 521);
    }
    Ok(())
}

#[test]
fn takes_can_overlap_and_nothing_is_copied_between_them() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut rig = Rig::new(None)?;
    assert!(rig.begin(1, dir.path(), WavFormat::Pcm24, 0).is_err());
    // Far more than the queue holds. It would report drops if it were in use.
    rig.render(300_000);
    assert_eq!(rig.handle.monitor_status().dropped_blocks, 0);
    let start = rig.frame;
    rig.begin(2, dir.path(), WavFormat::Pcm24, start)?;
    rig.render(start + 2_048);
    rig.end(start + 2_048)?;
    // Recorded again at once, before the first file has been finished.
    rig.begin(3, dir.path(), WavFormat::Pcm24, start + 2_048)?;
    rig.note(start + 2_048)?;
    rig.render(start + 4_096);
    rig.end(start + 4_000)?;
    let mut lengths = Vec::new();
    for _ in 0..2 {
        let (id, update) = rig.updates.recv_timeout(TIMEOUT)?;
        let WavUpdate::Saved { path, .. } = update else {
            return Err(format!("{id} {update:?} {start}").into());
        };
        let audio = read(&path)?;
        lengths.push((id, audio.len(), impulses(&audio).len()));
    }
    lengths.sort_unstable();
    assert_eq!(lengths, [(2, 2_048, 0), (3, 1_952, 1)]);

    // Quitting keeps an open take up to the last block.
    let start = rig.frame;
    rig.begin(4, dir.path(), WavFormat::Pcm24, start)?;
    rig.render(start + 1_024);
    assert!(rig.wav.close().join().is_ok());
    assert_eq!(read(&dir.path().join("rec_4_0.wav"))?.len(), 1_024);
    Ok(())
}

#[test]
fn a_panic_is_silence_but_an_overload_marks_the_file_incomplete() -> TestResult {
    for overload in [false, true] {
        let dir = tempfile::tempdir()?;
        let (release, gate) = mpsc::channel();
        let mut rig = Rig::new(Some(gate))?;
        rig.handle.set_split_monitor(true, 1.)?;
        rig.render(256);
        rig.begin(5, dir.path(), WavFormat::Pcm24, 256)?;
        // The Master chain is stuck in its first block.
        rig.render(if overload { 256 * 64 } else { 256 * 8 });
        assert_eq!(rig.handle.monitor_status().dropped_blocks > 0, overload);
        if !overload {
            rig.handle.panic()?;
        }
        release.send(())?;
        let end = rig.frame + 8_192;
        while rig.frame < end + 1_024 {
            let next = rig.frame + 1;
            rig.render(next);
            thread::sleep(Duration::from_millis(1));
        }
        rig.end(end)?;
        let mut updates = Vec::new();
        loop {
            let (_, update) = rig.updates.recv_timeout(TIMEOUT)?;
            let last = !matches!(update, WavUpdate::Interrupted(_));
            updates.push(update);
            if last {
                break;
            }
        }
        let path = match updates.as_slice() {
            [WavUpdate::Saved { path, .. }] if !overload => path,
            [
                WavUpdate::Interrupted(_),
                WavUpdate::Incomplete {
                    path: Some(path),
                    reason,
                },
            ] if overload => {
                assert!(reason.contains("audio missing"), "{reason}");
                path
            }
            other => return Err(format!("overload {overload}: {other:?}").into()),
        };
        let name = path.file_name().and_then(|n| n.to_str());
        assert_eq!(
            name,
            Some(if overload {
                "rec_5_0.incomplete.wav"
            } else {
                "rec_5_0.wav"
            })
        );
        // Silence keeps everything after the gap in its place.
        assert_eq!(read(path)?.len() as u64, end - 256);
    }
    Ok(())
}

#[test]
fn file_errors_and_a_dead_output_are_reported_without_a_finished_file() -> TestResult {
    let dir = tempfile::tempdir()?;
    let blocked = dir.path().join("file");
    std::fs::write(&blocked, b"")?;
    let mut rig = Rig::new(None)?;
    rig.render(256);
    rig.begin(6, &blocked, WavFormat::Pcm24, 256)?;
    let failed = rig.updates.recv_timeout(TIMEOUT)?;
    assert!(
        matches!(failed, (6, WavUpdate::Incomplete { path: None, .. })),
        "{failed:?}"
    );
    rig.begin(7, dir.path(), WavFormat::Pcm24, 256)?;
    rig.render(4_352);
    // No callback runs from here on.
    let (_, stopped) = rig.updates.recv_timeout(TIMEOUT)?;
    assert!(matches!(stopped, WavUpdate::Interrupted(_)), "{stopped:?}");
    rig.end(48_000)?;
    let (_, update) = rig.updates.recv_timeout(TIMEOUT)?;
    let WavUpdate::Incomplete {
        path: Some(path), ..
    } = update
    else {
        return Err(format!("{update:?}").into());
    };
    assert_eq!(read(&path)?.len(), 4_096);
    // The MIDI clock moved on. A new take needs a running output.
    assert!(
        rig.begin(8, dir.path(), WavFormat::Pcm24, 48_000 * 10)
            .is_err()
    );
    Ok(())
}

/// Opens the default output without sounding a note. Run with `--ignored`.
#[test]
#[ignore = "needs an audio output"]
fn silent_device_take_is_complete_and_as_long_as_the_midi_clock_says() -> TestResult {
    const SECONDS: u64 = 10;
    let dir = tempfile::tempdir()?;
    let clock = msk_midi::MonotonicClock::new();
    let (mut handle, stream) =
        msk_audio::CpalAudioStream::start(AudioEngineConfig::default(), None, clock)?;
    let (tx, updates) = mpsc::channel();
    let mut wav = MasterRecorder::start(&mut handle, move |id, update| {
        let _ = tx.send((id, update));
    })?;
    thread::sleep(Duration::from_millis(500));
    let rate = handle.telemetry_snapshot().sample_rate;
    let start = clock.now_us();
    wav.begin(&handle, 1, dir.path().into(), WavFormat::Pcm24, start)?;
    thread::sleep(Duration::from_secs(SECONDS));
    let end = clock.now_us();
    wav.end(&handle, end)?;
    let (_, update) = updates.recv_timeout(TIMEOUT)?;
    let WavUpdate::Saved { path, .. } = update else {
        return Err(format!("{update:?}").into());
    };
    let frames = read(&path)?.len() as f64;
    let error_ms = (frames / f64::from(rate) - (end - start) as f64 / 1e6) * 1e3;
    println!("{rate} Hz, {frames} frames, {error_ms:+.3} ms against the MIDI clock");
    assert!(error_ms.abs() < 5., "{error_ms}");
    assert_eq!(handle.monitor_status().dropped_blocks, 0);
    let _ = wav.close().join();
    drop(handle);
    let _ = stream.stop().join();
    Ok(())
}
