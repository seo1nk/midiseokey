//! Track identity for display and wire channels for playback.
use msk_audio::{
    PreparedAbLoop, PreparedSeek, PreparedSmfPlayback, RtVelocityCurve, SampleAccurateScheduler,
};
use msk_midi::{AbLoopRange, load_smf_bytes};
use msk_plugin::{PluginEventKind, SampleAccurateEvent};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn pedals(events: &[SampleAccurateEvent]) -> Vec<(u32, u8, u8)> {
    events
        .iter()
        .filter_map(|event| match event.kind {
            PluginEventKind::ControlChange {
                channel,
                controller: 64,
                value,
            } => Some((event.sample_offset, channel, value)),
            _ => None,
        })
        .collect()
}

#[test]
fn shared_channel_keeps_track_spans_and_chases_one_pedal() -> TestResult {
    // 500 PPQN at 120 BPM gives 1 ms per tick. B releases before A.
    let song = load_smf_bytes(
        b"MThd\0\0\0\x06\0\x01\0\x03\x01\xf4\
        MTrk\0\0\0\x0b\0\xff\x51\x03\x07\xa1\x20\0\xff\x2f\0\
        MTrk\0\0\0\x19\0\xff\x03\x01A\
        \x0a\x95\x3c\x64\x05\xb5\x40\x7f\x23\xb5\x40\0\x1e\x85\x3c\0\0\xff\x2f\0\
        MTrk\0\0\0\x11\0\xff\x03\x01B\
        \x14\x95\x3c\x50\x14\x85\x3c\0\0\xff\x2f\0",
    )?;
    assert_eq!(song.track_names, [None, Some("A".into()), Some("B".into())]);
    assert_eq!(song.parts.as_slice().len(), 2);
    let a = song.parts.part_index(1, 5).ok_or("missing A")?;
    let b = song.parts.part_index(2, 5).ok_or("missing B")?;
    assert_ne!(a, b);
    let mut spans: Vec<_> = song
        .notes
        .iter()
        .map(|n| (n.track_index, n.start_us, n.end_us))
        .collect();
    spans.sort_unstable();
    assert_eq!(spans, [(1, 10_000, 80_000), (2, 20_000, 40_000)]);

    let playback = PreparedSmfPlayback::from_smf(song.into());
    let range = AbLoopRange::new(25_000, 65_000, true)?;
    let ab = PreparedAbLoop::compute(&playback, range);
    let seek = PreparedSeek::compute(&playback, 25_000);
    let mut scheduler = SampleAccurateScheduler::new();
    let mut out = Vec::with_capacity(128);
    let _ = scheduler.load_smf(Box::new(playback), &mut out);
    let _ = scheduler.set_ab_loop(Some(Box::new(ab)));
    scheduler.set_playing(true, &mut out);
    let curve = RtVelocityCurve::default();
    scheduler.advance_smf_block(1440, 48_000, &curve, &mut out);
    assert_eq!(pedals(&out), [(720, 5, 127)]);
    let channels: Vec<_> = out
        .iter()
        .filter_map(|e| match e.kind {
            PluginEventKind::NoteOn { channel, .. } => Some(channel),
            _ => None,
        })
        .collect();
    assert_eq!(channels, [5, 5]);

    out.clear();
    scheduler.apply_prepared_seek(&seek, &mut out);
    assert_eq!(pedals(&out), [(0, 5, 127)]);
    out.clear();
    // From A, pedal up after 25 ms and wrap after 40 ms.
    scheduler.advance_smf_block(2160, 48_000, &curve, &mut out);
    assert_eq!(pedals(&out), [(1200, 5, 0), (1920, 5, 127)]);
    assert_eq!(scheduler.song_position_us(), 30_000);
    Ok(())
}

#[test]
fn format_zero_distinguishes_channels_on_one_track() -> TestResult {
    let song = load_smf_bytes(
        b"MThd\0\0\0\x06\0\0\0\x01\x01\xf4\
        MTrk\0\0\0\x14\0\x95\x3c\x64\0\x99\x3c\x50\
        \x14\x89\x3c\0\x14\x85\x3c\0\0\xff\x2f\0",
    )?;
    assert_eq!(song.parts.as_slice().len(), 2);
    let a = song.parts.part_index(0, 5).ok_or("missing channel 5")?;
    let b = song.parts.part_index(0, 9).ok_or("missing channel 9")?;
    assert_ne!(a, b);
    Ok(())
}
