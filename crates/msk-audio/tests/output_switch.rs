//! Opt-in check using a real output device. No notes or test tones are sent.

use msk_audio::{AudioEngineConfig, AudioError, CpalAudioStream, OutputSettings};
use msk_midi::MonotonicClock;
use std::time::{Duration, Instant};

fn wait_until(ready: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while !ready() {
        if start.elapsed() > Duration::from_secs(3) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

#[test]
#[ignore = "requires access to an audio device supporting simultaneous output streams"]
fn named_output_reopens_survives_a_stale_request_and_shuts_down() -> Result<(), AudioError> {
    let clock = MonotonicClock::new();
    let config = AudioEngineConfig {
        buffer_frames: 0,
        ..Default::default()
    };
    let (handle, mut output) = CpalAudioStream::start(config, None, clock)?;
    let saved = output.settings();
    output.switch_output(&saved, clock, |_| Ok(()))?;
    let missing = OutputSettings {
        device_name: String::new(),
        ..saved.clone()
    };
    assert!(output.switch_output(&missing, clock, |_| Ok(())).is_err());
    assert_eq!(output.settings(), saved);
    let frames = handle.telemetry_snapshot().total_frames_processed;
    assert!(wait_until(|| handle
        .telemetry_snapshot()
        .total_frames_processed
        > frames));
    drop(handle);
    let collector = output.stop();
    assert!(
        wait_until(|| collector.is_finished()),
        "named stream retained the audio kernel"
    );
    assert!(collector.join().is_ok());

    // Exercise the startup path used by saved audio preferences.
    let (handle, restored) = CpalAudioStream::start_selected(&saved, clock)?;
    assert_eq!(restored.settings(), saved);
    assert!(wait_until(|| handle
        .telemetry_snapshot()
        .total_frames_processed
        > 0));
    drop(handle);
    let collector = restored.stop();
    assert!(wait_until(|| collector.is_finished()));
    assert!(collector.join().is_ok());
    Ok(())
}
