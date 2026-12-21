//! Offline hardware callback to audio, display and both MIDI exports.
use msk_audio::{AudioEngineConfig, create_default_audio_engine};
use msk_core::{
    part::ensure_keyboard,
    routing::{InputLayout, PedalInput},
};
use msk_midi::{
    HardwareMidiFanout, load_smf_file,
    recording::{RecordingUpdate, RecordingWorker},
    stamp_raw_midi_message,
};

#[test]
fn split_and_external_pedal_survive_fanout_and_both_exports()
-> Result<(), Box<dyn std::error::Error>> {
    let mut layout = InputLayout::default();
    for id in ["a", "b", "upper"] {
        ensure_keyboard(&mut layout.parts, id, "Piano");
    }
    layout.parts[0].input.key_range = [0, 59];
    layout.parts[2].input.device_id = "a".into();
    layout.parts[2].input.key_range = [60, 127];
    layout.parts[1].input.channel = Some(1);
    layout.parts[1].pedal_targets.clear();
    layout.pedals.push(PedalInput {
        device_id: "usb".into(),
        device_name: "Pedal".into(),
        channel: Some(1),
        targets: vec![layout.parts[1].id.clone()],
    });

    let root = tempfile::tempdir()?;
    let (mut worker, updates) =
        RecordingWorker::start(Some(root.path().join("wal")), root.path().join("mid"))?;
    let (mut handle, mut audio) = create_default_audio_engine(AudioEngineConfig::default())?;
    let (mut baseline, mut reference) = create_default_audio_engine(AudioEngineConfig::default())?;
    worker.set_input_layout(&layout, 0)?;
    let mut ports = Vec::new();
    for (slot, id) in ["a", "b", "usb"].into_iter().enumerate() {
        let (fanout, view) = HardwareMidiFanout::new(
            handle.connect_hardware_midi_at(slot)?,
            worker.connect_at(slot, slot as u16 + 1, 0)?,
            16,
        );
        ports.push((
            layout.router(id)?,
            fanout,
            view,
            baseline.connect_hardware_midi_at(slot)?,
        ));
    }
    worker.set_recording(true)?;

    // The first note is outside the two-minute window. Both keyboards then play
    // middle C on wire channel one while the USB pedal holds only keyboard B.
    let mut expected = Vec::new();
    let mut audible = false;
    for (ms, slot, raw, routed) in [
        (1, 0, [0x90, 40, 90], Some([0x90, 40, 90])),
        (200, 0, [0x80, 40, 0], Some([0x80, 40, 0])),
        (3000, 1, [0x91, 60, 90], None),
        (3100, 0, [0x90, 60, 100], Some([0x92, 60, 100])),
        (3200, 1, [0x90, 60, 85], Some([0x91, 60, 85])),
        (3300, 0, [0x90, 59, 70], Some([0x90, 59, 70])),
        (3400, 2, [0xb0, 64, 127], Some([0xb1, 64, 127])),
        (3500, 0, [0x80, 60, 0], Some([0x82, 60, 0])),
        (3600, 1, [0x80, 60, 0], Some([0x81, 60, 0])),
        (3700, 0, [0x80, 59, 0], Some([0x80, 59, 0])),
        (3800, 2, [0xb0, 64, 0], Some([0xb1, 64, 0])),
    ] {
        let now = ms * 1000;
        let event = stamp_raw_midi_message(&raw, now, slot as u16 + 1).ok_or("invalid input")?;
        let (router, fanout, view, direct) = &mut ports[slot];
        router.route(event, |e| fanout.push(e));
        let mut displayed = Vec::new();
        assert!(!view.drain(&mut displayed));
        if let Some(bytes) = routed {
            let mut target = event;
            target.bytes = bytes;
            assert_eq!(displayed, [target]);
            direct(target);
            expected.push(bytes);
        } else {
            assert!(displayed.is_empty());
        }
        let mut actual = [0.; 256];
        let mut samples = [0.; 256];
        audio.process_interleaved(&mut actual, 2, now + 500);
        reference.process_interleaved(&mut samples, 2, now + 500);
        assert_eq!(actual, samples, "at {ms} ms");
        audible |= actual.iter().any(|s| s.abs() > 0.01);
    }
    assert!(audible);
    drop(ports);
    for slot in 0..3 {
        worker.disconnect_at(slot, 4_000_000)?;
    }
    worker.save_recent(122_000_000)?;
    worker.set_recording(false)?;
    worker.shutdown(123_000_000)?;
    worker.completion().recv_blocking()?;
    let mut takes = Vec::new();
    while let Ok(update) = updates.try_recv() {
        match update {
            RecordingUpdate::Saved(path) => {
                let smf = load_smf_file(path)?;
                assert_eq!(smf.format, msk_midi::SmfFormat::Format1);
                takes.push(smf.events.iter().map(|e| e.event.bytes).collect::<Vec<_>>());
            }
            RecordingUpdate::Status(message) => return Err(message.into()),
            RecordingUpdate::Recovery(_) => {}
        }
    }
    takes.sort_by_key(Vec::len);
    assert_eq!(takes, [expected[2..].to_vec(), expected]);
    Ok(())
}

#[test]
fn unplug_and_reassign_preserve_the_other_pianos_samples_and_take()
-> Result<(), Box<dyn std::error::Error>> {
    let mut layout = InputLayout::default();
    for id in ["a", "b"] {
        ensure_keyboard(&mut layout.parts, id, "Piano");
    }
    layout.parts[0].pan = -100;
    layout.parts[1].pan = 100;
    let (mut handle, mut audio) = create_default_audio_engine(AudioEngineConfig::default())?;
    let (mut baseline, mut reference) = create_default_audio_engine(AudioEngineConfig::default())?;
    for engine in [&mut handle, &mut baseline] {
        engine.set_slot_bypass(1, true)?;
        engine.set_hardware_mix(layout.hardware_mix());
    }
    let mut direct_b = baseline.connect_hardware_midi_at(1)?;
    let root = tempfile::tempdir()?;
    let (mut worker, updates) =
        RecordingWorker::start(Some(root.path().join("wal")), root.path().join("mid"))?;
    worker.set_input_layout(&layout, 0)?;
    let mut router_b = layout.router("b")?;
    let (mut b, _view_b) = HardwareMidiFanout::new(
        handle.connect_hardware_midi_at(1)?,
        worker.connect_at(1, 2, 0)?,
        16,
    );
    let mut expected_b = Vec::new();
    let mut play_b = |time, raw: [u8; 3]| -> Result<(), &'static str> {
        let event = stamp_raw_midi_message(&raw, time, 2).ok_or("bad B message")?;
        router_b.route(event, |e| {
            expected_b.push(e.bytes);
            direct_b(e);
            b.push(e);
        });
        Ok(())
    };
    let mut compare = |now| {
        let (mut left, mut right, mut solo) = ([0.; 512], [0.; 512], [0.; 512]);
        audio.process_stereo(&mut left, &mut right, now);
        reference.process_stereo(&mut [0.; 512], &mut solo, now);
        assert_eq!(right, solo, "B changed at {now} us");
        assert!(right.iter().any(|s| s.abs() > 0.0001));
        left.iter().any(|s| s.abs() > 0.0001)
    };
    worker.set_recording(true)?;
    play_b(1000, [0xb0, 88, 90])?;
    play_b(1000, [0x90, 60, 95])?;
    play_b(2000, [0xb0, 64, 103])?;
    play_b(3000, [0xe0, 42, 70])?;

    // Same wire channel and key. Drop A mid-note with three pedals, a bend
    // and an unconsumed velocity prefix. Reopen its slot with a new filter.
    for (time, channel) in [(4000, 0), (40_000, 1)] {
        layout.parts[0].input.channel = Some(channel + 1);
        let mut router = layout.router("a")?;
        let (mut a, _view_a) = HardwareMidiFanout::new(
            handle.connect_hardware_midi_at(0)?,
            worker.connect_at(0, 1, time)?,
            16,
        );
        for [status, x, y] in [
            [0x90, 60, 95],
            [0xb0, 64, 85],
            [0xb0, 66, 127],
            [0xb0, 67, 74],
            [0xe0, 17, 50],
            [0xb0, 88, 33],
        ] {
            let event = stamp_raw_midi_message(&[status | channel, x, y], time, 1)
                .ok_or("bad A message")?;
            router.route(event, |e| a.push(e));
        }
        assert!(compare(time + 1000));
        drop(a);
        worker.disconnect_at(0, time + 12_000)?;
        compare(time + 13_000);
        if channel == 0 {
            play_b(30_000, [0x80, 60, 0])?;
            compare(31_000);
        }
    }
    play_b(70_000, [0xb0, 64, 0])?;
    play_b(71_000, [0xe0, 0, 64])?;
    compare(72_000);
    worker.set_recording(false)?;
    worker.save_recent(80_000)?;
    worker.shutdown(90_000)?;
    worker.completion().recv_blocking()?;
    let mut saved = 0;
    while let Ok(update) = updates.try_recv() {
        match update {
            RecordingUpdate::Saved(path) => {
                let smf = load_smf_file(path)?;
                assert_eq!(smf.format, msk_midi::SmfFormat::Format1);
                let (a, b): (Vec<_>, Vec<_>) = smf
                    .events
                    .iter()
                    .map(|e| e.event.bytes)
                    .partition(|bytes| bytes[0] & 15 == 0);
                assert_eq!(b, expected_b);
                assert_eq!(
                    a,
                    [
                        [0x90, 60, 95],
                        [0xb0, 64, 85],
                        [0xb0, 66, 127],
                        [0xb0, 67, 74],
                        [0xe0, 17, 50],
                        [0xb0, 64, 0],
                        [0xb0, 66, 0],
                        [0xb0, 67, 0],
                        [0xe0, 0, 64],
                        [0x80, 60, 0],
                    ]
                    .repeat(2)
                );
                saved += 1;
            }
            RecordingUpdate::Status(message) => return Err(message.into()),
            RecordingUpdate::Recovery(_) => {}
        }
    }
    assert_eq!(saved, 2);
    Ok(())
}
