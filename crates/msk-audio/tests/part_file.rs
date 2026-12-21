//! Named Part files from live input through offline playback.
use msk_audio::{
    AudioEngineConfig, PreparedSmfPlayback, RtVelocityCurve, SampleAccurateScheduler,
    create_default_audio_engine,
};
use msk_core::{
    part::ensure_keyboard,
    routing::{InputLayout, PedalInput},
};
use msk_midi::{
    HardwareMidiFanout, LoadedSmf, SmfFormat, load_smf_file,
    recording::{RecordingUpdate, RecordingWorker},
    stamp_raw_midi_message,
};
use msk_plugin::PluginEventKind;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn record(
    layout: &InputLayout,
    devices: &[&str],
    messages: &[(u64, usize, [u8; 3])],
) -> TestResult<[LoadedSmf; 2]> {
    let root = tempfile::tempdir()?;
    let (mut worker, updates) =
        RecordingWorker::start(Some(root.path().join("wal")), root.path().join("mid"))?;
    worker.set_input_layout(layout, 0)?;
    let (mut handle, _audio) = create_default_audio_engine(AudioEngineConfig::default())?;
    let mut ports = Vec::new();
    for (slot, id) in devices.iter().enumerate() {
        let (fanout, view) = HardwareMidiFanout::new(
            handle.connect_hardware_midi_at(slot)?,
            worker.connect_at(slot, slot as u16 + 1, 0)?,
            16,
        );
        ports.push((layout.router(id)?, fanout, view));
    }
    worker.set_recording_at(true, 1_000_000)?;
    for &(ms, slot, bytes) in messages {
        let event =
            stamp_raw_midi_message(&bytes, ms * 1000, slot as u16 + 1).ok_or("bad input")?;
        let (router, fanout, _) = &mut ports[slot];
        router.route(event, |e| fanout.push(e));
    }
    worker.set_recording_at(false, 2_000_000)?;
    worker.save_recent(2_000_000)?;
    worker.shutdown(2_100_000)?;
    worker.completion().recv_blocking()?;
    let mut takes = Vec::new();
    while let Ok(update) = updates.try_recv() {
        match update {
            RecordingUpdate::Saved(path) => {
                let smf = load_smf_file(&path)?;
                if smf.format == SmfFormat::Format1 {
                    // LoadedSmf merges tempo events, so inspect the first chunk
                    // after the 14-byte header for just 120 BPM and EndOfTrack.
                    let bytes = std::fs::read(path)?;
                    assert_eq!(
                        &bytes[14..33],
                        b"MTrk\0\0\0\x0b\0\xff\x51\x03\x07\xa1\x20\0\xff\x2f\0"
                    );
                }
                takes.push(smf);
            }
            RecordingUpdate::Status(message) => return Err(message.into()),
            RecordingUpdate::Recovery(_) => {}
        }
    }
    takes
        .try_into()
        .map_err(|_| "expected explicit and recent saves".into())
}

#[test]
fn named_parts_share_a_clock_through_export_and_playback() -> TestResult {
    let mut layout = InputLayout::default();
    for id in ["a", "silent", "b"] {
        ensure_keyboard(&mut layout.parts, id, "Piano");
    }
    layout.parts[0].name = "連弾 左".into();
    layout.parts[2].name = "연탄 오른쪽".into();
    layout.parts[0].pedal_targets.clear();
    layout.pedals.push(PedalInput {
        device_id: "usb".into(),
        device_name: "Pedal".into(),
        channel: None,
        targets: vec![layout.parts[0].id.clone()],
    });

    // B connects and plays first. A keeps the first musical track.
    let takes = record(
        &layout,
        &["b", "a", "usb"],
        &[
            (1250, 0, [0x90, 60, 85]),
            (1500, 1, [0xb0, 88, 73]),
            (1500, 1, [0x90, 60, 100]),
            (1625, 2, [0xb0, 64, 127]),
            (1750, 1, [0x80, 60, 0]),
            (1800, 0, [0x80, 60, 0]),
            (1875, 2, [0xb0, 64, 0]),
        ],
    )?;
    assert_eq!(takes[0].duration_us, 1_000_000);
    for (smf, lead) in takes.into_iter().zip([250_000, 0]) {
        assert_eq!(smf.format, SmfFormat::Format1);
        assert_eq!(smf.track_count, 3);
        assert_eq!(smf.parts.as_slice().len(), 2);
        assert_eq!(smf.parts.part_index(1, 0), Some(0));
        assert_eq!(smf.parts.part_index(2, 2), Some(1));
        assert_eq!(smf.parts.as_slice()[0].name, "連弾 左");
        assert_eq!(smf.parts.as_slice()[1].name, "연탄 오른쪽");
        assert!(smf.parts.as_slice()[0].recorded_from(&layout.parts[0].id));
        assert!(smf.parts.as_slice()[1].recorded_from(&layout.parts[2].id));
        assert!(!smf.parts.as_slice()[1].recorded_from(&layout.parts[1].id));
        assert_eq!(
            smf.track_names,
            [None, Some("連弾 左".into()), Some("연탄 오른쪽".into())]
        );
        let events: Vec<_> = smf
            .events
            .iter()
            .map(|e| (e.time_us, e.track_index, e.event.bytes))
            .collect();
        assert_eq!(
            events,
            [
                (lead, 2, [0x92, 60, 85]),
                (lead + 250_000, 1, [0xb0, 88, 73]),
                (lead + 250_000, 1, [0x90, 60, 100]),
                (lead + 375_000, 1, [0xb0, 64, 127]),
                (lead + 500_000, 1, [0x80, 60, 0]),
                (lead + 550_000, 2, [0x82, 60, 0]),
                (lead + 625_000, 1, [0xb0, 64, 0]),
            ]
        );
        assert_eq!(smf.notes.len(), 2);
        let a = smf
            .notes
            .iter()
            .find(|n| n.track_index == 1)
            .ok_or("missing A")?;
        assert_eq!((a.start_us, a.end_us), (lead + 250_000, lead + 500_000));
        assert_eq!((a.velocity_norm * 16_383.).round() as u16, 100 * 128 + 73);

        let mut scheduler = SampleAccurateScheduler::new();
        let mut out = Vec::with_capacity(32);
        let playback = PreparedSmfPlayback::from_smf(smf.into());
        let _ = scheduler.load_smf(Box::new(playback), &mut out);
        scheduler.set_playing(true, &mut out);
        scheduler.advance_smf_block(48_000, 48_000, &RtVelocityCurve::default(), &mut out);
        let attacks: Vec<_> = out
            .iter()
            .filter_map(|e| match e.kind {
                PluginEventKind::NoteOn { channel, pitch, .. } => {
                    Some((e.sample_offset, channel, pitch))
                }
                _ => None,
            })
            .collect();
        let first = (lead * 48_000 / 1_000_000) as u32;
        assert_eq!(attacks, [(first, 2, 60), (first + 12_000, 0, 60)]);
    }
    Ok(())
}

#[test]
fn one_named_part_preserves_wire_channels_in_format_zero() -> TestResult {
    let mut layout = InputLayout::default();
    ensure_keyboard(&mut layout.parts, "a", "Piano");
    layout.parts[0].name = "鍵盤".into();
    let messages = [
        (1250, 0, [0x93, 60, 100]),
        (1500, 0, [0x9f, 60, 90]),
        (1625, 0, [0x83, 60, 0]),
        (1750, 0, [0x8f, 60, 0]),
    ];
    for smf in record(&layout, &["a"], &messages)? {
        assert_eq!(smf.format, SmfFormat::Format0);
        assert_eq!(smf.track_names, [Some("鍵盤".into())]);
        assert_eq!(smf.parts.as_slice().len(), 2);
        assert_eq!(smf.parts.as_slice()[0].name, "鍵盤 · Ch.4");
        assert_eq!(smf.parts.as_slice()[1].name, "鍵盤 · Ch.16");
        assert!(
            smf.parts
                .as_slice()
                .iter()
                .all(|p| p.recorded_from(&layout.parts[0].id))
        );
        let bytes: Vec<_> = smf.events.iter().map(|e| e.event.bytes).collect();
        assert_eq!(bytes, messages.map(|(_, _, bytes)| bytes));
    }
    Ok(())
}
