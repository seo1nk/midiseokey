//! WAV-01 offline Master takes against the MIDI clock, the dry monitor and faults.
use msk_audio::{
    AudioEngineConfig, AudioEngineHandle, AudioEngineKernel, AudioError, MasterRecorder,
    PluginSlot, RackEdit, RoutingPlan, SlotArena, WavFormat, WavRequest, WavResult, WavUpdate,
    create_audio_engine, recover_wav, unfinished_wavs,
};
use msk_midi::{load_smf_file, recording::RecordingWorker, stamp_raw_midi_message};
use msk_plugin::{
    BuiltInReverbProcessor, PluginCategory, PluginError, PluginEventKind, ProcessTransportContext,
    RealtimeAudioProcessor, SampleAccurateEvent, SimulatedHighPdcFxProcessor as Delay,
};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const TIMEOUT: Duration = Duration::from_secs(5);
const BLOCK: u64 = 256;

/// One full-scale sample per key, so any other sound in the file is a leak.
#[derive(Default)]
struct Impulse {
    gate: Option<Receiver<()>>,
    /// Frame up to which the chain has rendered.
    done: Arc<AtomicI64>,
}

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
        ctx: &ProcessTransportContext,
    ) {
        if let Some(gate) = self.gate.take() {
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
        let end = ctx.continuous_time_samples + l.len() as i64;
        self.done.store(end, Ordering::Release);
    }
}

struct Rig {
    handle: AudioEngineHandle,
    audio: AudioEngineKernel,
    wav: MasterRecorder,
    updates: Receiver<(u64, WavUpdate)>,
    frame: u64,
    /// None if the test wants the Master chain to fall behind.
    done: Option<Arc<AtomicI64>>,
}

fn us(frame: u64) -> u64 {
    frame * 1_000_000 / 48_000
}

impl Rig {
    fn new(gate: Option<Receiver<()>>) -> Result<Self, AudioError> {
        let (mut handle, audio) = create_audio_engine(AudioEngineConfig::default())?;
        let done = Arc::<AtomicI64>::default();
        let paced = gate.is_none().then(|| done.clone());
        handle.insert_processor(0, Box::new(Impulse { gate, done }), None)?;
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
            done: paced,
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
            self.pace();
        }
        peak
    }

    /// Tests render faster than real time. Do not overload the Master worker.
    fn pace(&self) {
        let status = self.handle.monitor_status();
        let Some(done) = self
            .done
            .as_ref()
            .filter(|_| status.split && !status.pending)
        else {
            return;
        };
        let target = self.frame.saturating_sub(8 * BLOCK) as i64;
        let deadline = Instant::now() + TIMEOUT;
        while done.load(Ordering::Acquire) < target && Instant::now() < deadline {
            thread::sleep(Duration::from_micros(100));
        }
    }

    fn note(&mut self, frame: u64) -> TestResult {
        self.handle.push_live_midi(
            stamp_raw_midi_message(&[0x90, 60, 100], us(frame), 0).ok_or("invalid note")?,
        )?;
        Ok(())
    }

    fn begin(&mut self, id: u64, dir: &Path, format: WavFormat, frame: u64) -> TestResult {
        self.wav
            .begin(&mut self.handle, request(id, dir, format), us(frame))?;
        Ok(())
    }

    fn finished(&self) -> Result<(u64, WavResult), Box<dyn std::error::Error>> {
        loop {
            if let (id, WavUpdate::Finished(result)) = self.updates.recv_timeout(TIMEOUT)? {
                return Ok((id, result));
            }
        }
    }

    fn saved(&self, id: u64) -> Result<WavResult, Box<dyn std::error::Error>> {
        let (got, update) = self.updates.recv_timeout(TIMEOUT)?;
        match update {
            WavUpdate::Finished(result) if got == id && result.incomplete.is_empty() => Ok(result),
            other => Err(format!("{got} {other:?}").into()),
        }
    }

    fn end(&self, frame: u64) -> TestResult {
        Ok(self.wav.end(&self.handle, us(frame))?)
    }
}

fn request(id: u64, dir: &Path, format: WavFormat) -> WavRequest {
    WavRequest {
        id,
        dir: dir.into(),
        format,
        parts: None,
    }
}

/// Stereo frames of a finished file, scaled to -1..1.
fn read(path: &Path) -> Result<Vec<[f32; 2]>, Box<dyn std::error::Error>> {
    let bytes = std::fs::read(path)?;
    let width = usize::from(bytes[70]) / 8;
    let (header, data) = bytes.split_at(116);
    assert_eq!(header[112..116], (data.len() as u32).to_le_bytes());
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
        let result = rig.saved(9)?;
        assert!(!result.clipped && !result.latency_changed);
        let path = dir.path().join("rec_9_0.wav");
        assert_eq!(result.saved, std::slice::from_ref(&path));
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
        let (id, result) = rig.finished()?;
        assert!(result.incomplete.is_empty(), "{result:?}");
        let audio = read(result.saved.first().ok_or("missing file")?)?;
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
        let mut troubles = 0;
        let result = loop {
            match rig.updates.recv_timeout(TIMEOUT)?.1 {
                WavUpdate::Trouble(_) => troubles += 1,
                WavUpdate::Finished(result) => break result,
            }
        };
        let path = if overload {
            assert_eq!((troubles, result.saved.len()), (1, 0));
            let [(Some(path), reason)] = result.incomplete.as_slice() else {
                return Err(format!("{result:?}").into());
            };
            assert!(reason.starts_with("Master: ") && reason.contains("audio missing"));
            assert_eq!(path, &dir.path().join("rec_5_0.incomplete.wav"));
            path.clone()
        } else {
            assert_eq!((troubles, result.incomplete.len()), (0, 0));
            assert_eq!(result.saved, [dir.path().join("rec_5_0.wav")]);
            dir.path().join("rec_5_0.wav")
        };
        // Silence keeps everything after the gap in its place.
        assert_eq!(read(&path)?.len() as u64, end - 256);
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
    let (id, failed) = rig.finished()?;
    assert_eq!((id, failed.saved.len()), (6, 0));
    assert!(matches!(failed.incomplete.as_slice(), [(None, _)]));
    rig.begin(7, dir.path(), WavFormat::Pcm24, 256)?;
    rig.render(4_352);
    // No callback runs from here on.
    let (_, stopped) = rig.updates.recv_timeout(TIMEOUT)?;
    assert!(matches!(stopped, WavUpdate::Trouble(_)), "{stopped:?}");
    rig.end(48_000)?;
    let (_, result) = rig.finished()?;
    let [(Some(path), _)] = result.incomplete.as_slice() else {
        return Err(format!("{result:?}").into());
    };
    assert_eq!(read(path)?.len(), 4_096);
    // The MIDI clock moved on. A new take needs a running output.
    assert!(
        rig.begin(8, dir.path(), WavFormat::Pcm24, 48_000 * 10)
            .is_err()
    );
    Ok(())
}

fn chain(rate: u32, latency: u32) -> Result<SlotArena, Box<dyn std::error::Error>> {
    let mut arena = SlotArena::new(rate, 10.);
    arena.insert_slot(
        0,
        Box::new(PluginSlot::new(Box::new(Impulse::default()))),
        None,
    )?;
    let mut delay = Delay::new(latency);
    delay.prepare(f64::from(rate), 512)?;
    arena.insert_slot(1, Box::new(PluginSlot::new(Box::new(delay))), None)?;
    Ok(arena)
}

/// Zero-based frames of the notes in a part's file. Each must be one impulse.
fn onsets(path: &Path, length: usize) -> Result<Vec<usize>, Box<dyn std::error::Error>> {
    let audio = read(path)?;
    assert_eq!(audio.len(), length, "{path:?}");
    let notes = impulses(&audio);
    assert!(notes.iter().all(|(_, s)| *s == [0.5, -0.25]), "{notes:?}");
    Ok(notes.into_iter().map(|(at, _)| at).collect())
}

#[test]
fn parts_and_master_share_frames_whatever_their_latency_and_entrance() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut rig = Rig::new(None)?;
    // The shared chain is the slowest, part 2 has a shorter delay, part 3 none.
    rig.handle
        .insert_processor(1, Box::new(Delay::new(703)), None)?;
    let mut keyboards = Vec::new();
    for slot in 0..3 {
        keyboards.push(rig.handle.connect_hardware_midi_at(slot)?);
    }
    let request = |id| WavRequest {
        parts: Some(vec![
            (0, "Unused".into()),
            (1, "Left/hand".into()),
            (2, String::new()),
        ]),
        ..request(id, dir.path(), WavFormat::Float32)
    };
    // Keys arriving between two callbacks sound together at the next one.
    let mut strike = |rig: &mut Rig, slots: &[usize]| -> TestResult {
        for &slot in slots {
            let message = [0x90 | slot as u8, 60, 100];
            let event = stamp_raw_midi_message(&message, us(rig.frame), slot as u16 + 1);
            keyboards[slot](event.ok_or("invalid note")?);
        }
        let next = rig.frame + 1;
        rig.render(next);
        Ok(())
    };

    // One shared chain leaves nothing to separate.
    rig.render(1_024);
    rig.wav.begin(&mut rig.handle, request(1), us(1_024))?;
    rig.render(2_048);
    rig.end(2_048)?;
    rig.render(3_072);
    assert_eq!(rig.saved(1)?.saved, [dir.path().join("rec_1_0.wav")]);

    // A new instrument brings a new chain. A monitor switch keeps them.
    rig.handle.set_part_instrument(1, Some(chain(48_000, 7)?))?;
    rig.handle.set_part_instrument(2, Some(chain(48_000, 0)?))?;
    for (id, split) in [(2, false), (3, true), (4, false)] {
        rig.handle
            .set_part_instrument(1, Some(chain(48_000, 61)?))?;
        rig.handle.set_split_monitor(split, 1.)?;
        let next = rig.frame + 1;
        rig.render(next);
        let start = rig.frame + 100;
        rig.wav.begin(&mut rig.handle, request(id), us(start))?;
        let mut wanted = [vec![], vec![], vec![], vec![]];
        // Part 3 enters late. Parts 1 and 2 also strike together at the end,
        // where only the wait for the slowest chain still catches them.
        for (gap, slots) in [(10, &[0usize][..]), (20, &[1]), (60, &[1, 2]), (5, &[0, 1])] {
            let next = rig.frame + gap * BLOCK;
            rig.render(next);
            let at = (rig.frame - start) as usize;
            for &slot in slots {
                wanted[slot + 1].push(at);
            }
            strike(&mut rig, slots)?;
        }
        let end = rig.frame - 50;
        rig.end(end)?;
        let next = rig.frame + 2_048;
        rig.render(next);
        let result = rig.saved(id)?;
        let file = |suffix: &str| dir.path().join(format!("rec_{id}{suffix}_0.wav"));
        let files = [
            file(""),
            file("_shared"),
            file("_part2_Left-hand"),
            file("_part3"),
        ];
        assert_eq!(result.saved, files);
        let length = (end - start) as usize;
        for (path, wanted) in files.iter().zip(&wanted).skip(1) {
            assert_eq!(&onsets(path, length)?, wanted, "{path:?}");
        }
        // The files add up to the mix, sample for sample.
        let stems = files[1..]
            .iter()
            .map(|path| read(path))
            .collect::<Result<Vec<_>, _>>()?;
        for (i, mix) in read(&files[0])?.into_iter().enumerate() {
            let sum = stems
                .iter()
                .fold([0.; 2], |s, f| [s[0] + f[i][0], s[1] + f[i][1]]);
            assert_eq!(sum, mix, "frame {i}");
        }
        rig.handle.set_split_monitor(false, 1.)?;
        let deadline = Instant::now() + TIMEOUT;
        while rig.handle.monitor_status().pending {
            assert!(Instant::now() < deadline);
            let next = rig.frame + 1;
            rig.render(next);
            thread::sleep(Duration::from_millis(1));
        }
    }
    // A file belongs to the part that plays the instrument now.
    let mut to: [u8; 16] = std::array::from_fn(|i| i as u8);
    to.swap(1, 5);
    rig.handle.move_part_instruments(to)?;
    rig.handle.set_part_instrument(2, None)?;
    let next = rig.frame + 1;
    rig.render(next);
    let start = rig.frame;
    rig.wav.begin(&mut rig.handle, request(5), us(start))?;
    rig.render(start + 1_024);
    rig.end(start + 1_024)?;
    rig.render(start + 4_096);
    let file = |suffix: &str| dir.path().join(format!("rec_5{suffix}_0.wav"));
    let files = [file(""), file("_shared"), file("_part6")];
    assert_eq!(rig.saved(5)?.saved, files);
    assert_eq!(rig.handle.monitor_status().dropped_blocks, 0);
    Ok(())
}

/// Stands in for an equalizer that lowers everything by 6 dB.
struct Eq;

impl RealtimeAudioProcessor for Eq {
    fn name(&self) -> &str {
        "Eq"
    }
    fn category(&self) -> PluginCategory {
        PluginCategory::Effect
    }
    fn prepare(&mut self, _: f64, _: usize) -> Result<(), PluginError> {
        Ok(())
    }
    fn reset(&mut self) {}
    fn process(
        &mut self,
        l: &mut [f32],
        r: &mut [f32],
        _: &[SampleAccurateEvent],
        _: &ProcessTransportContext,
    ) {
        l.iter_mut().chain(r).for_each(|s| *s *= 0.5);
    }
}

#[test]
fn an_eq_before_the_reverb_is_in_the_master_and_part_files() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut rig = Rig::new(None)?;
    let mut keyboards = Vec::new();
    for slot in 0..2 {
        keyboards.push(rig.handle.connect_hardware_midi_at(slot)?);
    }
    rig.handle.set_part_instrument(1, Some(chain(48_000, 0)?))?;
    let order = Some(RoutingPlan::from_order(&[0, 3, 2])?);
    let reverb = || -> TestResult<Box<BuiltInReverbProcessor>> {
        let mut reverb = Box::new(BuiltInReverbProcessor::new());
        reverb.prepare(48_000., 512)?;
        Ok(reverb)
    };
    rig.handle
        .send_command(RackEdit::insert(2, reverb()?, None).into())?;
    rig.handle
        .send_command(RackEdit::insert(3, Box::new(Eq), order).into())?;
    rig.handle
        .edit_part(1, RackEdit::insert(2, reverb()?, None))?;
    rig.handle
        .edit_part(1, RackEdit::insert(3, Box::new(Eq), order))?;
    let names = ["", "_shared", "_part2"];
    for (id, split) in [(1, false), (3, true)] {
        rig.handle.set_split_monitor(split, 1.)?;
        let mut takes = Vec::new();
        for (id, bypassed) in [(id, true), (id + 1, false)] {
            let edit = || RackEdit::Bypass {
                slot_id: 3,
                bypassed,
            };
            rig.handle.send_command(edit().into())?;
            rig.handle.edit_part(1, edit())?;
            // End the fade and the previous tail.
            let next = rig.frame + 4 * BLOCK;
            rig.render(next);
            rig.handle.panic()?;
            let next = rig.frame + 1;
            rig.render(next);
            let start = rig.frame;
            let request = WavRequest {
                parts: Some(vec![(0, String::new()), (1, String::new())]),
                ..request(id, dir.path(), WavFormat::Float32)
            };
            rig.wav.begin(&mut rig.handle, request, us(start))?;
            for (slot, send) in keyboards.iter_mut().enumerate() {
                let message = [0x90 | slot as u8, 60, 100];
                let event = stamp_raw_midi_message(&message, us(start), slot as u16 + 1);
                send(event.ok_or("invalid note")?);
            }
            rig.render(start + 8_192);
            rig.end(start + 8_192)?;
            rig.render(start + 12_288);
            let files = names.map(|name| dir.path().join(format!("rec_{id}{name}_0.wav")));
            assert_eq!(rig.saved(id)?.saved, files);
            takes.push(files.map(|path| read(&path)));
        }
        let eq = takes.pop().ok_or("no take")?;
        let flat = takes.pop().ok_or("no take")?;
        for ((flat, eq), name) in flat.into_iter().zip(eq).zip(names) {
            let (flat, eq) = (flat?, eq?);
            assert_eq!((flat.len(), eq.len()), (8_192, 8_192));
            assert!(flat[0][0] > 0.2, "{name} misses the note");
            assert!(
                flat[2_048..].iter().any(|s| s[0].abs() > 1e-4),
                "{name} misses the reverb"
            );
            for (i, (flat, eq)) in flat.iter().zip(&eq).enumerate() {
                let off = (flat[0] * 0.5 - eq[0])
                    .abs()
                    .max((flat[1] * 0.5 - eq[1]).abs());
                assert!(off < 1e-6, "{name} split {split} frame {i}");
            }
        }
    }
    Ok(())
}

const KILLED: &str = "MSK_WAV_KILLED_IN";
const NOTE_BLOCKS: u64 = 10;

/// Plays and records until the test below kills this process.
fn record_until_killed(dir: &Path) -> TestResult {
    let mut rig = Rig::new(None)?;
    rig.render(BLOCK);
    let start = rig.frame;
    rig.begin(1, dir, WavFormat::Pcm24, start)?;
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        rig.note(rig.frame)?;
        rig.render(rig.frame + NOTE_BLOCKS * BLOCK);
        thread::sleep(Duration::from_millis(5));
    }
    Err("nobody killed the recording".into())
}

#[test]
fn a_killed_process_leaves_a_valid_file_that_the_next_launch_completes() -> TestResult {
    if let Some(dir) = std::env::var_os(KILLED) {
        return record_until_killed(Path::new(&dir));
    }
    let dir = tempfile::tempdir()?;
    let mut child = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "a_killed_process_leaves_a_valid_file_that_the_next_launch_completes",
        ])
        .env(KILLED, dir.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let part = dir.path().join("rec_1.wav.part");
    let promised = || -> Option<u32> {
        let bytes = std::fs::read(&part).ok()?;
        Some(u32::from_le_bytes(bytes.get(112..116)?.try_into().ok()?))
    };
    // Wait for a header written during the take, not at its start or end.
    let deadline = Instant::now() + Duration::from_secs(15);
    while promised().is_none_or(|bytes| bytes == 0) {
        assert!(Instant::now() < deadline, "no checkpoint");
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(unfinished_wavs(dir.path()), std::slice::from_ref(&part));
    let still_recording = recover_wav(&part)?;
    child.kill()?;
    child.wait()?;
    assert_eq!(still_recording, None);

    // Every player can already open what the last checkpoint promised.
    let promised = promised().ok_or("missing header")? as usize;
    assert!(std::fs::metadata(&part)?.len() as usize >= 116 + promised);
    let (path, length) = recover_wav(&part)?.ok_or("nothing recovered")?;
    assert_eq!(path, dir.path().join("rec_1_0.recovered.wav"));
    let audio = read(&path)?;
    assert!(audio.len() * 6 >= promised);
    assert!((length.as_secs_f64() - audio.len() as f64 / 48_000.).abs() < 1e-6);
    let notes = impulses(&audio);
    assert_eq!(notes.len(), audio.len().div_ceil(2_560));
    for (i, (at, _)) in notes.into_iter().enumerate() {
        assert_eq!(at, i * 2_560, "a missing or misplaced block");
    }
    assert!(unfinished_wavs(dir.path()).is_empty());
    Ok(())
}

/// A real full volume, on a disk image of its own. Run with `--ignored`.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "mounts a small disk image"]
fn a_full_disk_keeps_a_playable_incomplete_file() -> TestResult {
    fn hdiutil(args: &[&std::ffi::OsStr]) -> TestResult {
        let output = std::process::Command::new("hdiutil").args(args).output()?;
        if output.status.success() {
            return Ok(());
        }
        Err(String::from_utf8_lossy(&output.stderr).into())
    }
    let dir = tempfile::tempdir()?;
    let image = dir.path().join("small.dmg");
    let disk = dir.path().join("disk");
    let os = std::ffi::OsStr::new;
    hdiutil(&[
        os("create"),
        os("-size"),
        os("6m"),
        os("-fs"),
        os("HFS+"),
        os("-volname"),
        os("msk-full"),
        image.as_os_str(),
    ])?;
    hdiutil(&[
        os("attach"),
        os("-nobrowse"),
        os("-mountpoint"),
        disk.as_os_str(),
        image.as_os_str(),
    ])?;
    let record = || -> TestResult<WavResult> {
        let mut rig = Rig::new(None)?;
        rig.render(BLOCK);
        rig.begin(1, &disk, WavFormat::Pcm24, BLOCK)?;
        // 6 MB hold about 20 s. Stop is never pressed.
        for _ in 0..60 {
            rig.render(rig.frame + 48_000);
            if let Ok((_, WavUpdate::Finished(result))) =
                rig.updates.recv_timeout(Duration::from_millis(30))
            {
                return Ok(result);
            }
        }
        Err("the disk never filled up".into())
    };
    let result = record().and_then(|result| {
        let [(Some(path), reason)] = result.incomplete.as_slice() else {
            return Err(format!("{result:?}").into());
        };
        println!("{reason} · {} bytes", std::fs::metadata(path)?.len());
        assert!(path.ends_with("rec_1_0.incomplete.wav"));
        assert!(read(path)?.len() > 48_000 * 5);
        Ok(())
    });
    hdiutil(&[os("detach"), os("-force"), disk.as_os_str()])?;
    result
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
    wav.begin(&mut handle, request(1, dir.path(), WavFormat::Pcm24), start)?;
    thread::sleep(Duration::from_secs(SECONDS));
    let end = clock.now_us();
    wav.end(&handle, end)?;
    let (_, update) = updates.recv_timeout(TIMEOUT)?;
    let WavUpdate::Finished(result) = update else {
        return Err(format!("{update:?}").into());
    };
    let frames = read(result.saved.first().ok_or("missing file")?)?.len() as f64;
    let error_ms = (frames / f64::from(rate) - (end - start) as f64 / 1e6) * 1e3;
    println!("{rate} Hz, {frames} frames, {error_ms:+.3} ms against the MIDI clock");
    assert!(error_ms.abs() < 5., "{error_ms}");
    assert_eq!(handle.monitor_status().dropped_blocks, 0);
    let _ = wav.close().join();
    drop(handle);
    let _ = stream.stop().join();
    Ok(())
}
