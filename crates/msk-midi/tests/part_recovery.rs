//! Hardware Part identity through live saves and recovery without connected devices.

use async_channel::Receiver;
use msk_core::{TimestampedMidiEvent as Event, part::ensure_keyboard, routing::InputLayout};
use msk_midi::{
    HardwareMidiFanout, LoadedSmf, load_smf_bytes, load_smf_file,
    recording::{RecordingUpdate, RecordingWorker},
    recover_wal_to_smf_960,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn saved(updates: &Receiver<RecordingUpdate>) -> TestResult<LoadedSmf> {
    loop {
        match updates.recv_blocking()? {
            RecordingUpdate::Saved(path) => return Ok(load_smf_file(path)?),
            RecordingUpdate::Recovery(None) => {}
            other => return Err(format!("expected saved recording, got {other:?}").into()),
        }
    }
}

fn check_parts(song: &LoadedSmf) -> TestResult {
    assert_eq!(song.track_names.iter().flatten().count(), 3);
    for (name, input) in [("피아노", "old"), ("弦楽器", "new"), ("Flûte", "stable")] {
        let id = msk_core::part::PartId(format!("keyboard:{input}"));
        assert!(
            song.parts
                .as_slice()
                .iter()
                .any(|p| p.name == name && p.recorded_from(&id))
        );
    }
    let messages = |name: &str| -> TestResult<Vec<(u64, [u8; 3])>> {
        let track = song
            .track_names
            .iter()
            .position(|n| n.as_deref() == Some(name))
            .ok_or_else(|| format!("missing {name} in {:?}", song.track_names))?;
        Ok(song
            .events
            .iter()
            .filter(|e| usize::from(e.track_index) == track)
            .map(|e| {
                let [status, a, b] = e.event.bytes;
                (e.time_us, [status & 0xf0, a, b])
            })
            .collect())
    };
    assert_eq!(
        messages("피아노")?,
        [
            (50_000, [0xb0, 64, 110]),
            (100_000, [0xb0, 88, 33]),
            (100_000, [0x90, 60, 90]),
            (200_000, [0xb0, 64, 0]),
            (200_000, [0x80, 60, 0]),
        ]
    );
    assert_eq!(
        messages("弦楽器")?,
        [
            (200_000, [0xb0, 88, 55]),
            (200_000, [0x90, 60, 100]),
            (300_000, [0x80, 60, 0]),
        ]
    );
    assert_eq!(
        messages("Flûte")?,
        [(0, [0x90, 72, 80]), (400_000, [0x80, 72, 0])]
    );
    Ok(())
}

#[test]
fn reused_channel_at_disconnect_keeps_part_identity_across_saves_and_recovery() -> TestResult {
    let root = tempfile::tempdir()?;
    let wal = root.path().join("wal");
    let out = root.path().join("out");
    let (mut worker, updates) = RecordingWorker::start(Some(wal.clone()), out.clone())?;
    let mut layout = InputLayout::default();
    ensure_keyboard(&mut layout.parts, "old", "피아노");
    ensure_keyboard(&mut layout.parts, "stable", "Flûte");
    worker.set_input_layout(&layout, 0)?;
    let mut stable = layout.router("stable")?;
    let (mut flute, _visual) = HardwareMidiFanout::new(|_| {}, worker.connect_at(1, 2, 0)?, 16);
    stable.route(Event::note_on(100_000, 0, 72, 80, 2, 1), |e| flute.push(e));
    {
        let mut old = layout.router("old")?;
        let (mut piano, _visual) = HardwareMidiFanout::new(|_| {}, worker.connect(1, 0)?, 16);
        for event in [
            Event::control_change(150_000, 0, 64, 110, 1, 1),
            Event::control_change(200_000, 0, 88, 33, 1, 1),
            Event::note_on(200_000, 0, 60, 90, 1, 1),
        ] {
            old.route(event, |e| piano.push(e));
        }
    }

    // Both the synthetic releases and the replacement's attack use channel 1 at T.
    const T: u64 = 300_000;
    worker.disconnect(T)?;
    layout.parts.remove(0);
    ensure_keyboard(&mut layout.parts, "new", "弦楽器");
    layout.parts.swap(0, 1);
    worker.set_input_layout(&layout, T)?;
    let mut new = layout.router("new")?;
    let (mut strings, _visual) = HardwareMidiFanout::new(|_| {}, worker.connect(3, T)?, 16);
    for event in [
        Event::control_change(T, 0, 88, 55, 3, 1),
        Event::note_on(T, 0, 60, 100, 3, 1),
        Event::note_off(400_000, 0, 60, 0, 3, 1),
    ] {
        new.route(event, |e| strings.push(e));
    }
    stable.route(Event::note_off(500_000, 0, 72, 0, 2, 1), |e| flute.push(e));
    worker.save_recent(500_000)?;
    check_parts(&saved(&updates)?)?;
    worker.save_retrospective()?;
    check_parts(&saved(&updates)?)?;

    drop((strings, flute));
    let done = worker.completion();
    drop(worker);
    done.recv_blocking()?;

    let (worker, updates) = RecordingWorker::start(Some(wal), out)?;
    let RecordingUpdate::Recovery(Some(info)) = updates.recv_blocking()? else {
        return Err("missing recovery candidate".into());
    };
    let bytes = recover_wal_to_smf_960(&info.path)?.ok_or("empty recovery")?;
    check_parts(&load_smf_bytes(&bytes)?)?;
    worker.recover(&info)?;
    check_parts(&saved(&updates)?)?;
    worker.shutdown(600_000)?;
    worker.completion().recv_blocking()?;
    Ok(())
}

#[test]
fn abrupt_exit_restores_only_checkpointed_parts_and_closes_unreleased_notes() -> TestResult {
    const CHILD: &str = "MSK_TEST_UNCLEAN_SESSION_DIR";
    if let Some(dir) = std::env::var_os(CHILD) {
        // This branch runs only in this test's subprocess. Exit with the writer
        // still alive so the worker can't drain, finish the take or clean its WAL.
        let root = std::path::PathBuf::from(dir);
        let wal = root.join("wal");
        let (mut worker, _updates) = RecordingWorker::start(Some(wal.clone()), root.join("out"))?;
        let mut layout = InputLayout::default();
        ensure_keyboard(&mut layout.parts, "a", "Piano");
        ensure_keyboard(&mut layout.parts, "b", "Strings");
        worker.set_input_layout(&layout, 0)?;
        worker.set_recording_at(true, 0)?;
        let (mut keys, _visual) = HardwareMidiFanout::new(|_| {}, worker.connect(1, 0)?, 16);
        let (mut strings, _visual_b) =
            HardwareMidiFanout::new(|_| {}, worker.connect_at(1, 2, 0)?, 16);
        keys.push(Event::note_on(100_000, 0, 60, 95, 1, 1));
        keys.push(Event::control_change(200_000, 0, 64, 103, 1, 1));
        strings.push(Event::note_on(300_000, 1, 60, 80, 2, 1));
        strings.push(Event::pitch_bend(400_000, 1, 12000, 2, 1));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if let Ok(mut entries) = std::fs::read_dir(&wal)
                && let Some(Ok(entry)) = entries.next()
                && let Ok(report) = msk_midi::recover_wal_file(entry.path())
                && report.events.len() == 4
            {
                std::process::exit(0);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        return Err("timed out waiting for the checkpoint".into());
    }

    let root = tempfile::tempdir()?;
    let child = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "abrupt_exit_restores_only_checkpointed_parts_and_closes_unreleased_notes",
        ])
        .env(CHILD, root.path())
        .output()?;
    assert!(
        child.status.success(),
        "{} {}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    let wal = root.path().join("wal");
    let path = std::fs::read_dir(&wal)?
        .next()
        .ok_or("missing journal")??
        .path();
    // Simulate an incomplete next frame. Only the four intact events count.
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)?
        .write_all(&[0u8; 7])?;
    let (worker, updates) = RecordingWorker::start(Some(wal), root.path().join("out"))?;
    let RecordingUpdate::Recovery(Some(info)) = updates.recv_blocking()? else {
        return Err("missing recovery candidate".into());
    };
    assert_eq!(info.report.truncated_tail_bytes, 7);
    assert_eq!(info.report.events.len(), 4);
    worker.recover(&info)?;
    worker.shutdown(0)?;
    worker.completion().recv_blocking()?;
    let song = saved(&updates)?;
    assert_eq!(
        song.track_names,
        [None, Some("Piano".into()), Some("Strings".into())]
    );
    assert_eq!(song.notes.len(), 2);
    assert!(song.notes.iter().all(|note| note.end_us > 300_000));
    assert!(
        song.events
            .iter()
            .any(|e| e.track_index == 1 && e.event.bytes == [0xb0, 64, 0])
    );
    assert!(
        song.events
            .iter()
            .any(|e| e.track_index == 2 && e.event.bytes == [0xe1, 0, 64])
    );
    assert!(!path.exists());
    Ok(())
}
