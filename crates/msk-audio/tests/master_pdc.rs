//! OUT-04 offline master compensation with two keyboards and a dry monitor.
use msk_audio::{
    AudioEngineConfig, PluginSlot, SlotArena, create_audio_engine, create_default_audio_engine,
};
use msk_core::{part::ensure_keyboard, routing::InputLayout};
use msk_midi::{load_smf_bytes, stamp_raw_midi_message};
use msk_plugin::{
    PluginCategory, PluginError, PluginEventKind, ProcessTransportContext, RealtimeAudioProcessor,
    SampleAccurateEvent, SimulatedHighPdcFxProcessor as Delay,
};
use std::time::{Duration, Instant};

struct Impulse {
    right: bool,
    delay: Delay,
}

impl RealtimeAudioProcessor for Impulse {
    fn name(&self) -> &str {
        "Impulse"
    }
    fn category(&self) -> PluginCategory {
        PluginCategory::Instrument
    }
    fn prepare(&mut self, rate: f64, frames: usize) -> Result<(), PluginError> {
        self.delay.prepare(rate, frames)
    }
    fn latency_samples(&self) -> u32 {
        self.delay.latency_samples()
    }
    fn reset(&mut self) {
        self.delay.reset();
    }
    fn process(
        &mut self,
        l: &mut [f32],
        r: &mut [f32],
        events: &[SampleAccurateEvent],
        ctx: &ProcessTransportContext,
    ) {
        l.fill(0.);
        r.fill(0.);
        for event in events {
            if let PluginEventKind::NoteOn { pitch, .. } = event.kind {
                // Encode the key and accumulate to expose swapped or duplicated events.
                let amplitude = f32::from(pitch) / 256.;
                if self.right {
                    r[event.sample_offset as usize] += amplitude;
                } else {
                    l[event.sample_offset as usize] += amplitude;
                }
            }
        }
        self.delay.process(l, r, events, ctx);
    }
}

#[test]
fn aligned_master_preserves_offsets_and_dry_monitor_across_irregular_blocks()
-> Result<(), Box<dyn std::error::Error>> {
    let (mut handle, mut audio) = create_audio_engine(AudioEngineConfig::default())?;
    let (mut baseline, mut reference) = create_default_audio_engine(AudioEngineConfig::default())?;
    baseline.remove_slot(1, None)?;
    let mut master = handle.take_master_output().ok_or("missing master")?;
    handle.insert_processor(
        0,
        Box::new(Impulse {
            right: false,
            delay: Delay::new(17),
        }),
        None,
    )?;
    handle.insert_processor(1, Box::new(Delay::new(703)), None)?;
    let mut part = SlotArena::new(48_000, 20.);
    part.insert_slot(
        0,
        Box::new(PluginSlot::new(Box::new(Impulse {
            right: true,
            delay: Delay::new(61),
        }))),
        None,
    )?;
    part.insert_slot(1, Box::new(PluginSlot::new(Box::new(Delay::new(83)))), None)?;

    // SMF channel two overlaps the second keyboard's routed channel.
    // At 500 PPQN and 120 BPM, tick one is frame 48.
    let song = load_smf_bytes(
        b"MThd\0\0\0\x06\0\0\0\x01\x01\xf4\
        MTrk\0\0\0\x0c\x01\x91\x40\x64\x64\x81\x40\0\0\xff\x2f\0",
    )?;
    handle.load_smf(song.clone().into())?;
    baseline.load_smf(song.into())?;
    handle.set_playing(true)?;
    baseline.set_playing(true)?;
    handle.set_part_instrument(1, Some(part))?;
    handle.set_split_monitor(
        true,
        f64::from(msk_plugin::piano::DEFAULT_VOLUME_PERCENT) / 100.,
    )?;

    let mut layout = InputLayout::default();
    for id in ["a", "b"] {
        ensure_keyboard(&mut layout.parts, id, "Piano");
    }
    let mut ports = Vec::new();
    for (slot, id) in ["a", "b"].into_iter().enumerate() {
        ports.push((
            layout.router(id)?,
            handle.connect_hardware_midi_at(slot)?,
            baseline.connect_hardware_midi_at(slot)?,
        ));
    }
    let mut read_master = || {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(block) = master.try_read() {
                return block;
            }
            assert!(Instant::now() < deadline, "missing master block");
            std::thread::yield_now();
        }
    };
    let mut frame = 0u64;
    for (latency, key) in [(720, 60u8), (144, 62)] {
        if latency == 144 {
            handle.set_slot_bypass(1, true)?;
            let deadline = Instant::now() + Duration::from_secs(5);
            while (handle.monitor_status().master_effective_ms - 3.).abs() > 0.001 {
                assert!(
                    Instant::now() < deadline,
                    "bypass failed to update master latency"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            // The default instrument has emitted into the compensation delay by
            // frame 97. Panic must clear it before the next pair of attacks.
            let now = frame * 1000 / 48;
            let pc = stamp_raw_midi_message(&[0x90, 55, 100], now, 0).ok_or("invalid PC note")?;
            handle.push_live_midi(pc)?;
            baseline.push_live_midi(pc)?;
            reference.process_stereo(&mut [0.; 97], &mut [0.; 97], now);
            audio.process_stereo(&mut [0.; 97], &mut [0.; 97], now);
            let pending = read_master();
            assert_eq!(pending.start_frame, frame);
            assert_eq!(pending.left(), [0.; 97]);
            frame += 97;
            handle.panic()?;
            baseline.panic()?;
            // A PC note on the claimed channel must still reach the shared rack.
            let pc = stamp_raw_midi_message(&[0x91, 52, 100], frame * 1000 / 48, 0)
                .ok_or("invalid PC note")?;
            handle.push_live_midi(pc)?;
            baseline.push_live_midi(pc)?;
        }
        for (slot, (router, split, direct)) in ports.iter_mut().enumerate() {
            let event = stamp_raw_midi_message(
                &[0x90, key + slot as u8 * 12, 100],
                frame * 1000 / 48,
                slot as u16 + 1,
            )
            .ok_or("invalid MIDI")?;
            router.route(event, |e| {
                split(e);
                direct(e);
            });
        }
        let start = frame;
        for len in [97, 211, 19, 352, 127, 257] {
            let now = frame * 1000 / 48;
            let mut actual = vec![0.; len * 2];
            let mut dry = actual.clone();
            reference.process_interleaved(&mut dry, 2, now);
            audio.process_interleaved(&mut actual, 2, now);
            assert_eq!(actual, dry, "monitor at {frame}");
            if frame == start {
                assert!(actual.iter().any(|s| s.abs() > 1e-5));
            }
            let block = read_master();
            assert_eq!(block.start_frame, frame);
            assert_eq!(block.left().len(), len);
            for i in 0..len {
                let t = frame + i as u64;
                let expected = if t == start + latency {
                    let pc_key = if start == 0 { 0 } else { 52 };
                    [f32::from(key + pc_key) / 256., f32::from(key + 12) / 256.]
                } else if t == 720 + 48 {
                    [0.25, 0.]
                } else {
                    [0., 0.]
                };
                assert_eq!([block.left()[i], block.right()[i]], expected, "frame {t}");
            }
            frame += len as u64;
        }
        assert!((handle.monitor_status().master_effective_ms - latency as f32 / 48.).abs() < 0.001);
        assert_eq!(handle.telemetry_snapshot().effective_pdc_samples, 0);
    }
    Ok(())
}

fn piano(rate: u32) -> Result<SlotArena, msk_audio::AudioError> {
    let mut part = SlotArena::new(rate, 10.);
    let mut instrument = Box::new(msk_plugin::BuiltInPianoProcessor::new());
    instrument.prepare(f64::from(rate), 512)?;
    part.insert_slot(0, Box::new(PluginSlot::new(instrument)), None)?;
    Ok(part)
}

#[test]
fn invalid_part_routes_leave_direct_intact() -> Result<(), Box<dyn std::error::Error>> {
    let (mut handle, mut audio) = create_default_audio_engine(AudioEngineConfig::default())?;
    assert!(matches!(
        handle.move_part_instruments([0; 16]),
        Err(msk_audio::AudioError::InvalidRoutingPlan(_))
    ));
    for (channel, part) in [
        (16, piano(48_000)?),
        (0, piano(44_100)?),
        (0, SlotArena::new(48_000, 10.)),
    ] {
        assert!(matches!(
            handle.set_part_instrument(channel, Some(part)),
            Err(msk_audio::AudioError::InvalidRoutingPlan(_))
        ));
        audio.process_stereo(&mut [0.; 64], &mut [0.; 64], 0);
        let status = handle.monitor_status();
        assert!(!status.split && !status.pending);
    }
    Ok(())
}

#[test]
fn excessive_spread_mutes_only_master_and_recovers_on_bypass()
-> Result<(), Box<dyn std::error::Error>> {
    let (mut handle, mut audio) = create_default_audio_engine(AudioEngineConfig::default())?;
    let mut master = handle.take_master_output().ok_or("missing master")?;
    handle.insert_processor(2, Box::new(Delay::new(131_073)), None)?;
    let mut play = handle.connect_hardware_midi_at(0)?;
    handle.set_part_instrument(1, Some(piano(48_000)?))?;
    handle.set_split_monitor(true, 1.)?;
    let mut render = |now: u64, pitch| -> Result<_, Box<dyn std::error::Error>> {
        play(stamp_raw_midi_message(&[0x91, pitch, 100], now, 1).ok_or("note")?);
        let mut local = [0.; 256];
        audio.process_stereo(&mut local, &mut [0.; 256], now);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(block) = master.try_read() {
                return Ok((local, block));
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    };
    let (local, block) = render(0, 60)?;
    assert!(local.iter().any(|s| s.abs() > 1e-5));
    assert!(handle.monitor_status().master_alignment_limited);
    assert_eq!(block.left(), [0.; 256]);
    assert_eq!(block.right(), [0.; 256]);
    handle.set_live_bypass_high_pdc(true)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while handle.monitor_status().master_alignment_limited {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    // Muting the piano monitor cannot silence a dedicated piano in Master.
    handle.set_hardware_mix([[0.; 2]; 16]);
    handle.set_monitor_volume(0.)?;
    let (local, block) = render(5333, 72)?;
    assert_eq!(&local[128..], &[0.; 128]);
    assert!(block.left().iter().any(|s| s.abs() > 1e-5));
    assert_eq!(handle.monitor_status().master_effective_ms, 0.);
    Ok(())
}
