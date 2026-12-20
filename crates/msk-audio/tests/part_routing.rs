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
