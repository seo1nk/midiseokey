//! Offline LAT-04 regression. The MIDI clock advances between sampled callbacks.
//! This checks sample identity and event delivery, not wall-clock deadlines.

use super::assert_no_rt_alloc;
use msk_audio::{AudioEngineConfig, create_default_audio_engine};
use msk_core::{part::ensure_keyboard, routing::InputLayout};
use msk_midi::{
    HardwareMidiFanout, load_smf_file,
    recording::{RecordingUpdate, RecordingWorker},
    stamp_raw_midi_message,
};

#[test]
fn stalled_drawing_and_recent_save_preserve_live_samples_and_recorded_notes()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let (mut worker, updates) =
        RecordingWorker::start(Some(root.path().join("wal")), root.path().join("mid"))?;
    let (mut baseline, mut reference) = create_default_audio_engine(AudioEngineConfig::default())?;
    let (mut handle, mut loaded) = create_default_audio_engine(AudioEngineConfig::default())?;
    let mut direct = baseline.connect_hardware_midi()?;
    let (mut callback, mut stalled_view) =
        HardwareMidiFanout::new(handle.connect_hardware_midi()?, worker.connect(3, 0)?, 1);
    let mut layout = InputLayout::default();
    ensure_keyboard(&mut layout.parts, "left", "Left");
    layout.add_layer(0)?;
    layout.parts[1].name = "Right".into();
    layout.parts[0].input.key_range = [0, 59];
    layout.parts[1].input.key_range = [60, 127];
    let mut router = layout.router("left")?;
    worker.set_input_layout(&layout, 0)?;
    worker.set_recording_at(true, 0)?;

    // Ten notes per virtual second. Keep playing after cutting the two-minute clip.
    let mut audible = false;
    for block in 0..3200 {
        let now = block * 50_000;
        if now == 150_000_000 {
            worker.save_recent(now)?;
        }
        let pitch = 48 + ((block / 2) % 24) as u8;
        let bytes = if block % 2 == 0 {
            [0x92, pitch, 100]
        } else {
            [0x82, pitch, 0]
        };
        let event = stamp_raw_midi_message(&bytes, now + 1000, 3).ok_or("invalid MIDI")?;
        let mut expected_event = event;
        expected_event.bytes[0] = (bytes[0] & 0xf0) | u8::from(pitch >= 60);
        direct(expected_event);
        assert_no_rt_alloc("MIDI fanout during recording", || {
            router.route(event, |routed| callback.push(routed));
        });
        let mut expected = [0.; 256];
        let mut actual = [0.; 256];
        reference.process_interleaved(&mut expected, 2, now + 1500);
        assert_no_rt_alloc("audio while recording", || {
            loaded.process_interleaved(&mut actual, 2, now + 1500);
        });
        audible |= expected.iter().any(|x| x.abs() > 0.01);
        assert_eq!(actual, expected, "callback {block}");
    }
    assert!(audible);
    assert!(stalled_view.drain(&mut Vec::new()), "drawing must overflow");
    for engine in [&baseline, &handle] {
        let stats = engine.telemetry_snapshot();
        assert_eq!(stats.event_drop_count, 0);
        assert_eq!(stats.overflow_count, 0);
    }
    worker.set_recording_at(false, 160_000_000)?;
    worker.shutdown(160_000_000)?;
    worker.completion().recv_blocking()?;
    assert_eq!(worker.event_count(), 3200);
    let mut counts = Vec::new();
    while let Ok(update) = updates.try_recv() {
        match update {
            RecordingUpdate::Saved(path) => {
                let song = load_smf_file(path)?;
                assert_eq!(
                    song.track_names,
                    [None, Some("Left".into()), Some("Right".into())]
                );
                assert!(
                    song.notes
                        .iter()
                        .all(|note| note.track_index == 1 + u16::from(note.pitch >= 60))
                );
                counts.push(song.notes.len());
            }
            RecordingUpdate::Status(message) => return Err(message.into()),
            RecordingUpdate::Recovery(_) => {}
        }
    }
    counts.sort_unstable();
    assert_eq!(counts, [1200, 1600]);
    Ok(())
}
