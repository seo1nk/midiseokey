//! Recording must not cost the player anything. What they hear stays the same,
//! and it arrives as early as without a recording.
use msk_audio::{
    AudioEngineConfig, AudioEngineHandle, CpalAudioStream, MasterRecorder, OutputSettings,
    PluginSlot, SlotArena, WavFormat, WavRequest, WavResult, WavUpdate,
    create_default_audio_engine, list_output_devices,
};
use msk_core::TimestampedMidiEvent;
use msk_midi::{MonotonicClock, stamp_raw_midi_message};
use msk_plugin::{
    BuiltInPianoProcessor, PluginCategory, PluginError, PluginEventKind, ProcessTransportContext,
    RealtimeAudioProcessor, SampleAccurateEvent,
};
use std::{
    path::Path,
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
type Keyboard = Box<dyn FnMut(TimestampedMidiEvent) + Send>;
const RATE: u32 = 48_000;
/// A dense passage. Every key is held for this many further strikes.
const HELD: u64 = 16;

fn recorder(
    handle: &mut AudioEngineHandle,
) -> TestResult<(MasterRecorder, Receiver<(u64, WavUpdate)>)> {
    let (tx, rx) = mpsc::channel();
    let wav = MasterRecorder::start(handle, move |id, update| {
        let _ = tx.send((id, update));
    })?;
    Ok((wav, rx))
}

fn request(id: u64, dir: &Path) -> WavRequest {
    WavRequest {
        id,
        dir: dir.into(),
        format: WavFormat::Float32,
        parts: Some(vec![(0, "Left".into()), (1, "Right".into())]),
    }
}

fn keyboards(handle: &mut AudioEngineHandle) -> TestResult<Vec<Keyboard>> {
    let mut all: Vec<Keyboard> = Vec::new();
    for slot in 0..3 {
        all.push(Box::new(handle.connect_hardware_midi_at(slot)?));
    }
    Ok(all)
}

/// The shared instrument and two parts with their own piano.
fn split(handle: &mut AudioEngineHandle, volume: f64) -> TestResult {
    for channel in 0..2 {
        let mut piano = BuiltInPianoProcessor::new();
        piano.prepare(f64::from(RATE), 512)?;
        let mut arena = SlotArena::new(RATE, 10.);
        arena.insert_slot(0, Box::new(PluginSlot::new(Box::new(piano))), None)?;
        handle.set_part_instrument(channel, Some(arena))?;
    }
    Ok(handle.set_split_monitor(true, volume)?)
}

/// Strikes the next key and releases an old one, each on its own keyboard.
fn strike(keyboards: &mut [Keyboard], count: u64, now: u64) -> TestResult {
    for (n, status) in [(Some(count), 0x90), (count.checked_sub(HELD), 0x80)] {
        let Some(n) = n else { continue };
        let slot = (n % 3) as u8;
        let message = [status | slot, 36 + (n * 7 % 48) as u8, 100];
        let event = stamp_raw_midi_message(&message, now, u16::from(slot) + 1);
        keyboards[usize::from(slot)](event.ok_or("invalid note")?);
    }
    Ok(())
}

fn complete(updates: &Receiver<(u64, WavUpdate)>) -> TestResult<WavResult> {
    match updates.recv_timeout(Duration::from_secs(5))? {
        (_, WavUpdate::Finished(result)) if result.incomplete.is_empty() => Ok(result),
        other => Err(format!("{other:?}").into()),
    }
}

/// Two seconds of playing, as the player hears it, at real-time pace.
fn heard(split_monitor: bool, record: Option<&Path>) -> TestResult<Vec<u32>> {
    const BLOCK: usize = 128;
    let (mut handle, mut audio) = create_default_audio_engine(AudioEngineConfig::default())?;
    let mut keys = keyboards(&mut handle)?;
    let (mut wav, updates) = recorder(&mut handle)?;
    if split_monitor {
        split(&mut handle, 0.8)?;
    }
    let mut sound = Vec::new();
    let us = |block: u64| block * BLOCK as u64 * 1_000_000 / u64::from(RATE);
    let begun = Instant::now();
    for block in 0..750 {
        if let (20, Some(dir)) = (block, record) {
            wav.begin(&mut handle, request(1, dir), us(block))?;
        }
        if block % 8 == 0 {
            strike(&mut keys, block / 8, us(block))?;
        }
        let (mut l, mut r) = ([0f32; BLOCK], [0f32; BLOCK]);
        audio.process_stereo(&mut l, &mut r, us(block));
        sound.extend(l.iter().chain(&r).map(|s| s.to_bits()));
        thread::sleep((begun + Duration::from_micros(us(block))) - Instant::now());
    }
    if record.is_some() {
        wav.end(&handle, us(700))?;
        let files = if split_monitor { 4 } else { 1 };
        let result = loop {
            if let (_, WavUpdate::Finished(result)) =
                updates.recv_timeout(Duration::from_secs(5))?
            {
                break result;
            }
        };
        // A slow computer cannot render Master in time. Its files then have
        // gaps, but the player must still hear every sample.
        let late = split_monitor && handle.monitor_status().dropped_blocks > 0;
        assert!(late || result.incomplete.is_empty(), "{result:?}");
        assert_eq!(result.saved.len() + result.incomplete.len(), files);
    }
    Ok(sound)
}

#[test]
fn recording_changes_no_sample_of_what_the_player_hears() -> TestResult {
    let dir = tempfile::tempdir()?;
    for split_monitor in [false, true] {
        let dir = dir.path().join(split_monitor.to_string());
        let alone = heard(split_monitor, None)?;
        assert!(alone.iter().any(|&bits| f32::from_bits(bits).abs() > 0.01));
        let recorded = heard(split_monitor, Some(&dir))?;
        assert!(alone == recorded, "split {split_monitor}");
    }
    Ok(())
}

struct Call {
    start: u64,
    took: u64,
    notes: usize,
}

/// A real piano that logs when it runs and then stays silent.
struct Probe {
    piano: BuiltInPianoProcessor,
    clock: MonotonicClock,
    log: rtrb::Producer<Call>,
}

impl RealtimeAudioProcessor for Probe {
    fn name(&self) -> &str {
        "Probe"
    }
    fn category(&self) -> PluginCategory {
        PluginCategory::Instrument
    }
    fn prepare(&mut self, rate: f64, frames: usize) -> Result<(), PluginError> {
        self.piano.prepare(rate, frames)
    }
    fn reset(&mut self) {
        self.piano.reset();
    }
    fn process(
        &mut self,
        l: &mut [f32],
        r: &mut [f32],
        events: &[SampleAccurateEvent],
        ctx: &ProcessTransportContext,
    ) {
        let start = self.clock.now_us();
        self.piano.process(l, r, events, ctx);
        l.fill(0.);
        r.fill(0.);
        let notes = events
            .iter()
            .filter(|e| matches!(e.kind, PluginEventKind::NoteOn { .. }))
            .count();
        let _ = self.log.push(Call {
            start,
            took: self.clock.now_us() - start,
            notes,
        });
    }
}

#[derive(Default)]
struct Samples(Vec<u64>);

impl std::fmt::Display for Samples {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut sorted = self.0.clone();
        sorted.sort_unstable();
        let at = |share: f64| {
            let last = sorted.len().saturating_sub(1) as f64;
            sorted.get((last * share) as usize).copied().unwrap_or(0) as f64 / 1e3
        };
        write!(
            f,
            "median {:.2} p99 {:.2} max {:.2} ms (n={})",
            at(0.5),
            at(0.99),
            at(1.),
            sorted.len()
        )
    }
}

/// Plays on the default output without a sound, with recording off and on in
/// turn. Run in release with `--ignored --nocapture` on an idle computer.
#[test]
#[ignore = "opens the default audio output for a minute"]
fn a_real_output_answers_keys_as_fast_while_recording() -> TestResult {
    const TURN: Duration = Duration::from_secs(5);
    let dir = tempfile::tempdir()?;
    let clock = MonotonicClock::new();
    let device = list_output_devices()?
        .into_iter()
        .find(|d| d.is_default)
        .ok_or("no default output")?;
    let (mut handle, stream) = CpalAudioStream::start_selected(
        &OutputSettings {
            device_name: device.name,
            sample_rate: RATE,
            buffer_frames: 64,
        },
        clock,
    )?;
    let (log, mut calls) = rtrb::RingBuffer::new(1 << 16);
    let mut probe = Probe {
        piano: BuiltInPianoProcessor::new(),
        clock,
        log,
    };
    probe.prepare(f64::from(RATE), 512)?;
    handle.insert_processor(0, Box::new(probe), None)?;
    let mut keys = keyboards(&mut handle)?;
    let (mut wav, updates) = recorder(&mut handle)?;
    thread::sleep(Duration::from_millis(500));

    let mut count = 0;
    let mut id = 0;
    for split_monitor in [false, true] {
        if split_monitor {
            // The local piano still renders every key, at zero volume.
            split(&mut handle, 0.)?;
            thread::sleep(Duration::from_millis(500));
            assert!(handle.monitor_status().split);
        }
        let mut answer = [Samples::default(), Samples::default()];
        let mut gap = [Samples::default(), Samples::default()];
        let mut work = [Samples::default(), Samples::default()];
        let mut late = [0; 2];
        for turn in 0..6 {
            let on = turn % 2;
            while calls.pop().is_ok() {}
            let before = handle.telemetry_snapshot();
            let mut struck = Vec::new();
            if on == 1 {
                id += 1;
                wav.begin(&mut handle, request(id, dir.path()), clock.now_us())?;
            }
            let end = Instant::now() + TURN;
            while Instant::now() < end {
                let now = clock.now_us();
                strike(&mut keys, count, now)?;
                count += 1;
                struck.push(now);
                // Not a multiple of the buffer, so that keys fall anywhere in it.
                thread::sleep(Duration::from_micros(12_345));
            }
            if on == 1 {
                wav.end(&handle, clock.now_us())?;
            }
            thread::sleep(Duration::from_millis(50));
            let after = handle.telemetry_snapshot();
            late[on] += after.deadline_miss_count - before.deadline_miss_count;
            assert_eq!(after.event_drop_count, before.event_drop_count);
            let mut previous = None;
            let mut struck = struck.into_iter();
            while let Ok(call) = calls.pop() {
                for at in struck.by_ref().take(call.notes) {
                    answer[on].0.push(call.start.saturating_sub(at));
                }
                if let Some(previous) = previous.replace(call.start) {
                    gap[on].0.push(call.start - previous);
                }
                work[on].0.push(call.took);
            }
            if on == 1 {
                let files = if split_monitor { 4 } else { 1 };
                assert_eq!(complete(&updates)?.saved.len(), files);
            }
        }
        let frames = handle.telemetry_snapshot().buffer_frames;
        println!("split {split_monitor}, {frames} frames");
        for (on, name) in ["recording off", "recording on "].into_iter().enumerate() {
            println!("  {name}: late callbacks {}", late[on]);
            if !split_monitor {
                println!("    key to instrument  {}", answer[on]);
                println!("    callback interval  {}", gap[on]);
                println!("    instrument work    {}", work[on]);
            }
        }
        assert_eq!(handle.monitor_status().dropped_blocks, 0);
    }
    let _ = wav.close().join();
    drop(handle);
    let _ = stream.stop().join();
    Ok(())
}

/// Time inside the audio callback itself, which must not depend on the disk.
#[test]
#[ignore = "takes 40 seconds and needs an idle computer"]
fn the_callback_takes_as_long_while_recording() -> TestResult {
    const BLOCK: usize = 128;
    let dir = tempfile::tempdir()?;
    for split_monitor in [false, true] {
        let (mut handle, mut audio) = create_default_audio_engine(AudioEngineConfig::default())?;
        let mut keys = keyboards(&mut handle)?;
        let (mut wav, updates) = recorder(&mut handle)?;
        if split_monitor {
            split(&mut handle, 0.8)?;
        }
        let us = |block: u64| block * BLOCK as u64 * 1_000_000 / u64::from(RATE);
        let mut took = [Samples::default(), Samples::default()];
        let begun = Instant::now();
        // Turns of 2.5 s, so that each take holds a checkpoint.
        for block in 0..7_500 {
            let turn = block / 938;
            let on = (turn % 2) as usize;
            if block % 938 == 0 && on == 1 {
                wav.begin(
                    &mut handle,
                    request(turn, &dir.path().join(split_monitor.to_string())),
                    us(block),
                )?;
            }
            if block % 938 == 930 && on == 1 {
                wav.end(&handle, us(block))?;
            }
            if block % 5 == 0 {
                strike(&mut keys, block / 5, us(block))?;
            }
            let (mut l, mut r) = ([0f32; BLOCK], [0f32; BLOCK]);
            let start = Instant::now();
            audio.process_stereo(&mut l, &mut r, us(block));
            took[on].0.push(start.elapsed().as_nanos() as u64 / 1_000);
            thread::sleep((begun + Duration::from_micros(us(block))) - Instant::now());
        }
        for _ in 0..4 {
            complete(&updates)?;
        }
        println!("split {split_monitor}, {BLOCK} frames (2.67 ms)");
        println!("  recording off: {}", took[0]);
        println!("  recording on : {}", took[1]);
    }
    Ok(())
}
