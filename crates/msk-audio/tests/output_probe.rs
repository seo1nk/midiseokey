//! Run with cargo test --release -p msk-audio --test output_probe -- --ignored --nocapture
//! Silent callback diagnostics only. This does not measure key-to-speaker latency.

use msk_audio::{AudioError, CpalAudioStream, OutputSettings, list_output_devices};
use msk_midi::MonotonicClock;
use std::{sync::mpsc, thread, time::Duration};

const RATE: u32 = 48_000;

fn measure(settings: &OutputSettings) -> Result<(), String> {
    let (handle, stream) = CpalAudioStream::start_selected(settings, MonotonicClock::new())
        .map_err(|err| match err {
            // CallbackSlot::wait_ready currently exposes its timeout as a Stream error.
            AudioError::Stream(ref msg) if msg == "New output did not start" => {
                format!("timeout waiting for first callback ({err})")
            }
            _ => format!("start_failed ({err})"),
        })?;
    thread::sleep(Duration::from_millis(250));
    let warm = handle.telemetry_snapshot();
    thread::sleep(Duration::from_secs(1));
    let end = handle.telemetry_snapshot();
    let driver = match &stream.hardware_latency_error {
        Some(reason) => format!("unknown ({reason})"),
        None => end.driver_out_latency_frames.to_string(),
    };
    drop(handle);
    stream.stop().join().map_err(|_| "collector panicked")?;
    if end.total_frames_processed <= warm.total_frames_processed {
        return Err("timeout waiting for callbacks after warmup".into());
    }
    eprintln!(
        "measured_frames={} driver_latency_frames={driver} event_drop_count={} overflow_count={} deadline_miss_count={}",
        end.buffer_frames, end.event_drop_count, end.overflow_count, end.deadline_miss_count
    );
    if end.buffer_frames != settings.buffer_frames {
        eprintln!("callback size differs from request");
    }
    Ok(())
}

fn probe() -> Result<(), String> {
    let device = list_output_devices()
        .map_err(|err| format!("enumeration_failed ({err})"))?
        .into_iter()
        .find(|device| device.is_default)
        .ok_or("no selectable default output")?;
    eprintln!("default={:?} modes={:?}", device.name, device.modes);
    let mode = device.modes.iter().find(|mode| mode.sample_rate == RATE);
    let mut usable = Vec::new();
    let mut failed = false;
    for frames in [64, 128, 256] {
        eprintln!("rate={RATE} requested_frames={frames}");
        if !mode.is_some_and(|mode| mode.buffers.contains(&frames)) {
            eprintln!("unsupported");
            continue;
        }
        match measure(&OutputSettings {
            device_name: device.name.clone(),
            sample_rate: RATE,
            buffer_frames: frames,
        }) {
            Ok(()) => usable.push(frames),
            Err(reason) => {
                failed = true;
                eprintln!("{reason}");
            }
        }
    }
    eprintln!("rate={RATE} accepted_requests={usable:?}");
    if failed || usable.is_empty() {
        return Err("one or more advertised modes failed or no requested mode available".into());
    }
    Ok(())
}

#[test]
#[ignore = "opens the system default audio device in each advertised 48 kHz mode"]
fn probe_default_output() -> Result<(), String> {
    // Bound enumeration, native open and collector teardown as well as callback waits.
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(probe());
    });
    rx.recv_timeout(Duration::from_secs(20))
        .map_err(|err| match err {
            mpsc::RecvTimeoutError::Timeout => "timeout after 20 s during device probe",
            mpsc::RecvTimeoutError::Disconnected => "probe worker terminated unexpectedly",
        })?
}
