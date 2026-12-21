//! Offline two-keyboard performance with independent monitor and capture settings.
use msk_audio::{AudioEngineConfig, create_default_audio_engine};
use msk_core::{part::ensure_keyboard, routing::InputLayout};
use msk_midi::{
    HardwareMidiFanout, load_smf_file,
    recording::{RecordingUpdate, RecordingWorker},
    stamp_raw_midi_message,
};

#[test]
fn hidden_muted_piano_records_while_visible_piano_only_plays()
-> Result<(), Box<dyn std::error::Error>> {
    let mut layout = InputLayout::default();
    for id in ["capture", "monitor"] {
        ensure_keyboard(&mut layout.parts, id, "Piano");
    }
    layout.parts[0].muted = true;
    layout.parts[0].visible = false;
    layout.parts[0].record_midi = true;
    layout.parts[1].record_midi = false;
    layout.parts[1].pan = 100;
    let visible = layout.visible_channels();
    assert_eq!(visible, 0b10);
    assert_eq!(layout.recorded_channels(), 0b01);

    let root = tempfile::tempdir()?;
    let (mut worker, updates) =
        RecordingWorker::start(Some(root.path().join("wal")), root.path().join("mid"))?;
    let (mut handle, mut audio) = create_default_audio_engine(AudioEngineConfig::default())?;
    handle.set_slot_bypass(1, true)?; // Reverb
    handle.set_hardware_mix(layout.hardware_mix());
    worker.set_input_layout(&layout, 0)?;
    let mut ports = Vec::new();
    for (slot, id) in ["capture", "monitor"].into_iter().enumerate() {
        let (fanout, view) = HardwareMidiFanout::new(
            handle.connect_hardware_midi_at(slot)?,
            worker.connect_at(slot, slot as u16 + 1, 0)?,
            16,
        );
        ports.push((layout.router(id)?, fanout, view));
    }
    worker.set_recording(true)?;
    let mut displayed = Vec::new();
    // Both devices send wire channel one. Only the first pair falls outside
    // the recent window. The last two notes overlap to expose mix leakage.
    for (ms, slot, raw) in [
        (10, 0, [0x90, 48, 90]),
        (210, 0, [0x80, 48, 0]),
        (3000, 0, [0x90, 60, 100]),
        (3100, 1, [0x90, 72, 100]),
        (3200, 0, [0x80, 60, 0]),
        (3300, 1, [0x80, 72, 0]),
    ] {
        let now = ms * 1000;
        let event = stamp_raw_midi_message(&raw, now, slot as u16 + 1).ok_or("invalid MIDI")?;
        let (router, fanout, view) = &mut ports[slot];
        router.route(event, |e| fanout.push(e));
        let mut events = Vec::new();
        assert!(!view.drain(&mut events));
        assert_eq!(events.len(), 1);
        let channel = events[0].channel().ok_or("missing channel")?;
        assert_eq!(usize::from(channel), slot);
        if visible & (1 << channel) != 0 {
            displayed.push(events[0].bytes);
        }
        let mut left = [0.; 256];
        let mut right = [0.; 256];
        audio.process_stereo(&mut left, &mut right, now + 500);
        // Allow the piano's 64-frame gain ramp to settle.
        assert!(left[64..].iter().all(|s| *s == 0.0));
        if ms < 3100 {
            assert!(right[64..].iter().all(|s| *s == 0.0));
        } else if ms == 3100 {
            assert!(right[64..].iter().any(|s| s.abs() > 1e-5));
        }
    }
    assert_eq!(displayed, [[0x91, 72, 100], [0x81, 72, 0]]);
    worker.set_recording(false)?;
    worker.save_recent(122_000_000)?;
    worker.shutdown(123_000_000)?;
    worker.completion().recv_blocking()?;
    let mut takes = Vec::new();
    while let Ok(update) = updates.try_recv() {
        match update {
            RecordingUpdate::Saved(path) => {
                let smf = load_smf_file(path)?;
                assert_eq!(smf.track_names, [Some("Piano".into())]);
                takes.push(smf.events.iter().map(|e| e.event.bytes).collect::<Vec<_>>());
            }
            RecordingUpdate::Status(message) => return Err(message.into()),
            RecordingUpdate::Recovery(_) => {}
        }
    }
    let recent = vec![[0x90, 60, 100], [0x80, 60, 0]];
    let mut full = vec![[0x90, 48, 90], [0x80, 48, 0]];
    full.extend_from_slice(&recent);
    assert_eq!(takes, [full, recent]);
    Ok(())
}
