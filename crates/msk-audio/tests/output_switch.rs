//! Opt-in check using a real output device. No notes or test tones are sent.

use msk_audio::{
    AudioEngineConfig, AudioError, CpalAudioStream, OutputSettings, list_output_devices,
};
use msk_midi::MonotonicClock;
use msk_plugin::{
    PluginCategory, PluginError, ProcessTransportContext, RealtimeAudioProcessor,
    SampleAccurateEvent,
};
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

/// Needs longer than a 64-frame buffer lasts, but not a 256-frame one.
struct Heavy;

impl RealtimeAudioProcessor for Heavy {
    fn name(&self) -> &str {
        "Heavy"
    }
    fn category(&self) -> PluginCategory {
        PluginCategory::Instrument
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
        let start = Instant::now();
        while start.elapsed() < Duration::from_micros(1_750) {
            std::hint::spin_loop();
        }
        l.fill(0.);
        r.fill(0.);
    }
}

#[test]
#[ignore = "opens the default audio output"]
fn a_longer_buffer_relieves_an_overloaded_output() -> Result<(), Box<dyn std::error::Error>> {
    let clock = MonotonicClock::new();
    let device = list_output_devices()?
        .into_iter()
        .find(|d| d.is_default)
        .ok_or("no default output")?;
    let settings = |buffer_frames| OutputSettings {
        device_name: device.name.clone(),
        sample_rate: 48_000,
        buffer_frames,
    };
    let (mut handle, mut output) = CpalAudioStream::start_selected(&settings(64), clock)?;
    handle.insert_processor(0, Box::new(Heavy), None)?;
    let late = || handle.telemetry_snapshot().deadline_miss_count;
    assert!(wait_until(|| late() > 50), "the test load is too light");
    output.switch_output(&settings(256), clock, |_| Ok(()))?;
    assert!(wait_until(|| {
        handle.telemetry_snapshot().buffer_frames >= 250
    }));
    let before = late();
    std::thread::sleep(Duration::from_secs(1));
    assert!(late() - before <= 2, "{} late", late() - before);
    drop(handle);
    let _ = output.stop().join();
    Ok(())
}
