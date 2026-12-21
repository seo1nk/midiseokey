//! OUT-01 offline monitor and master routing.
use msk_audio::{AudioEngineConfig, create_audio_engine};
use msk_midi::{load_smf_bytes, stamp_raw_midi_message};
use msk_plugin::{
    PluginCategory, PluginError, PluginEventKind, PluginFormat, ProcessTransportContext,
    RealtimeAudioProcessor, SampleAccurateEvent,
};
use std::{
    sync::mpsc::{self, Receiver, Sender},
    thread::{self, ThreadId},
    time::{Duration, Instant},
};

type TestResult = Result<(), Box<dyn std::error::Error>>;
const TIMEOUT: Duration = Duration::from_secs(5);

struct Call {
    thread: ThreadId,
    transport: ProcessTransportContext,
    notes: Vec<u32>,
}

struct Probe {
    calls: Sender<Call>,
    gate: Option<Receiver<()>>,
}

impl RealtimeAudioProcessor for Probe {
    fn name(&self) -> &str {
        "Probe"
    }
    fn category(&self) -> PluginCategory {
        PluginCategory::Instrument
    }
    fn format(&self) -> PluginFormat {
        PluginFormat::Vst3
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
        let _ = self.calls.send(Call {
            thread: thread::current().id(),
            transport: *ctx,
            notes: events
                .iter()
                .filter_map(|e| {
                    matches!(e.kind, PluginEventKind::NoteOn { .. }).then_some(e.sample_offset)
                })
                .collect(),
        });
        if let Some(gate) = self.gate.take() {
            let _ = gate.recv_timeout(TIMEOUT);
        }
        l.fill(0.125);
        r.fill(-0.25);
    }
}

struct Double;
impl RealtimeAudioProcessor for Double {
    fn name(&self) -> &str {
        "Double"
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
        for sample in l.iter_mut().chain(r) {
            *sample *= 2.;
        }
    }
}

#[test]
fn master_follows_the_instrument_and_fx_across_both_switches() -> TestResult {
    let (mut handle, mut audio) = create_audio_engine(AudioEngineConfig::default())?;
    let mut master = handle.take_master_output().ok_or("missing master")?;
    let (calls, rx) = mpsc::channel();
    handle.insert_processor(0, Box::new(Probe { calls, gate: None }), None)?;
    handle.insert_processor(1, Box::new(Double), None)?;
    let callback = thread::current().id();
    let mut l = [0.; 256];
    let mut r = [0.; 256];
    audio.process_stereo(&mut l, &mut r, 0);
    assert_eq!(rx.recv_timeout(TIMEOUT)?.thread, callback);
    assert!(rx.try_recv().is_err());
    assert_eq!(l, [0.25; 256]);
    assert_eq!(r, [-0.5; 256]);
    let direct = master.try_read().ok_or("missing direct block")?;
    assert_eq!(direct.start_frame, 0);
    assert_eq!(direct.left(), l);
    assert_eq!(direct.right(), r);

    // 500 PPQN at 120 BPM. Tick 12 falls at frame 576, offset 64 in slice two.
    let song = load_smf_bytes(
        b"MThd\0\0\0\x06\0\0\0\x01\x01\xf4\
        MTrk\0\0\0\x0c\x0c\x90\x3c\x64\x64\x80\x3c\0\0\xff\x2f\0",
    )?;
    handle.load_smf(song.into())?;
    handle.set_playing(true)?;
    handle.set_split_monitor(true, 1.)?;
    let mut piano = [0.; 1024];
    audio.process_stereo(&mut piano, &mut [0.; 1024], 5333);
    assert!(piano[..576].iter().all(|s| *s == 0.));
    assert!(piano[576..].iter().any(|s| s.abs() > 1e-5));
    for i in 0..2 {
        let call = rx.recv_timeout(TIMEOUT)?;
        assert_ne!(call.thread, callback);
        assert!(call.transport.is_playing);
        assert_eq!(call.transport.continuous_time_samples, 256 + 512 * i);
        assert_eq!(call.transport.project_time_samples, 512 * i);
        assert_eq!(call.notes, if i == 0 { vec![] } else { vec![64] });
        let deadline = Instant::now() + TIMEOUT;
        let block = loop {
            if let Some(b) = master.try_read() {
                break b;
            }
            assert!(Instant::now() < deadline);
            thread::yield_now();
        };
        assert_eq!(block.start_frame, 256 + 512 * i as u64);
        assert_eq!(block.left(), [0.25; 512]);
        assert_eq!(block.right(), [-0.5; 512]);
    }
    assert_eq!(handle.monitor_status().master_peaks, [0.25, 0.5]);
    assert!(handle.monitor_status().split);
    handle.set_monitor_volume(0.)?;
    audio.process_stereo(&mut l, &mut r, 26667);
    assert!(l[192..].iter().all(|s| *s == 0.));
    assert_ne!(rx.recv_timeout(TIMEOUT)?.thread, callback);
    handle.set_split_monitor(false, 1.)?;
    let deadline = Instant::now() + TIMEOUT;
    let mut now = 32000;
    loop {
        audio.process_stereo(&mut l, &mut r, now);
        now += 5333;
        let status = handle.monitor_status();
        if !status.pending && !status.split {
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    while rx.try_recv().is_ok() {}
    audio.process_stereo(&mut l, &mut r, now);
    assert_eq!(rx.recv_timeout(TIMEOUT)?.thread, callback);
    assert!(rx.try_recv().is_err());
    assert_eq!(l, [0.25; 256]);
    assert_eq!(r, [-0.5; 256]);
    Ok(())
}

#[test]
fn stalled_worker_drops_blocks_without_stalling_piano_and_resumes() -> TestResult {
    let (mut handle, mut audio) = create_audio_engine(AudioEngineConfig::default())?;
    let (calls, rx) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    handle.insert_processor(
        0,
        Box::new(Probe {
            calls,
            gate: Some(gate),
        }),
        None,
    )?;
    handle.set_split_monitor(true, 1.)?;
    let mut l = [0.; 256];
    let mut r = [0.; 256];
    audio.process_stereo(&mut l, &mut r, 0);
    let worker = rx.recv_timeout(TIMEOUT)?.thread;
    assert_ne!(worker, thread::current().id());
    let mut frame = 256;
    while handle.monitor_status().dropped_blocks == 0 {
        assert!(frame < 256 * 4096);
        audio.process_stereo(&mut l, &mut r, frame * 1000 / 48);
        frame += 256;
    }
    handle.push_live_midi(
        stamp_raw_midi_message(&[0x90, 60, 100], frame * 1000 / 48, 1).ok_or("invalid note")?,
    )?;
    audio.process_stereo(&mut l, &mut r, frame * 1000 / 48);
    assert!(l.iter().any(|s| s.abs() > 1e-5));
    release.send(())?;
    let deadline = Instant::now() + TIMEOUT;
    let dropped_frame = frame;
    loop {
        frame += 256;
        audio.process_stereo(&mut l, &mut r, frame * 1000 / 48);
        if rx.try_iter().any(|call| {
            call.thread == worker && call.transport.continuous_time_samples > dropped_frame as i64
        }) {
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

#[test]
fn rejected_switch_leaves_direct_available_and_master_pdc_never_delays_monitor() -> TestResult {
    use msk_plugin::SimulatedHighPdcFxProcessor;
    let config = AudioEngineConfig {
        command_capacity: 16,
        ..Default::default()
    };
    let (mut handle, mut audio) = create_audio_engine(config)?;
    let mut fx = Box::new(SimulatedHighPdcFxProcessor::new(4096));
    fx.prepare(48_000., 512)?;
    handle.insert_processor(1, fx, None)?;
    for _ in 1..16 {
        handle.set_slot_bypass(1, false)?;
    }
    assert!(matches!(
        handle.set_split_monitor(true, 0.7),
        Err(msk_audio::AudioError::CommandQueueFull)
    ));
    assert!(!handle.monitor_status().pending && !handle.monitor_status().split);
    audio.process_stereo(&mut [0.; 128], &mut [0.; 128], 0);
    assert_eq!(handle.telemetry_snapshot().effective_pdc_samples, 4096);
    handle.set_split_monitor(true, 0.7)?;
    assert!(handle.monitor_status().pending);
    audio.process_stereo(&mut [0.; 128], &mut [0.; 128], 2667);
    assert_eq!(handle.telemetry_snapshot().effective_pdc_samples, 0);
    let status = handle.monitor_status();
    assert!(status.master_warning && status.master_effective_ms > 85.);
    handle.set_live_bypass_high_pdc(true)?;
    let deadline = Instant::now() + TIMEOUT;
    while handle.monitor_status().master_effective_ms != 0. {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert!(handle.monitor_status().master_raw_ms > 85.);
    Ok(())
}

#[test]
fn panic_discards_in_flight_master_audio_without_silencing_the_next_note() -> TestResult {
    let (mut handle, mut audio) = create_audio_engine(AudioEngineConfig::default())?;
    let (calls, rx) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let mut output = handle.take_master_output().ok_or("missing tap")?;
    handle.insert_processor(
        0,
        Box::new(Probe {
            calls,
            gate: Some(gate),
        }),
        None,
    )?;
    handle.set_split_monitor(true, 1.)?;
    audio.process_stereo(&mut [0.; 128], &mut [0.; 128], 0);
    rx.recv_timeout(TIMEOUT)?;
    handle.panic()?;
    handle
        .push_live_midi(stamp_raw_midi_message(&[0x90, 64, 110], 2667, 1).ok_or("invalid note")?)?;
    let mut l = [0.; 128];
    audio.process_stereo(&mut l, &mut [0.; 128], 2667);
    assert!(l.iter().any(|s| s.abs() > 1e-5));
    release.send(())?;
    assert_eq!(rx.recv_timeout(TIMEOUT)?.notes, [0]);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(block) = output.try_read() {
            assert_eq!(block.start_frame, 128);
            assert_eq!(handle.monitor_status().dropped_blocks, 0);
            break;
        }
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    Ok(())
}
