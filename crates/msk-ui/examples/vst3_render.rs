//! Scan an installed instrument in a child process, then render to memory
//! on a dedicated audio thread. No hardware MIDI or audio device required.

#[cfg(not(any(target_os = "macos", windows)))]
fn main() {
    eprintln!("VST3 hosting is available on macOS and Windows");
}

#[cfg(any(target_os = "macos", windows))]
fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use msk_plugin::{
        PluginFormat, QuarantineScanOutcome, QuarantineScanner, RealtimeAudioProcessor,
        Vst3Instrument, service_vst3_instances, write_vst3_scan_result,
    };
    use std::path::PathBuf;
    let mut args = std::env::args_os().skip(1);
    let path = args.next().ok_or("expected a VST3 bundle path")?;
    if path == "--scan-plugin" {
        let path = PathBuf::from(args.nth(1).ok_or("missing VST3 bundle")?);
        return Ok(write_vst3_scan_result(&path, None)?);
    }
    let scan = QuarantineScanner::default()
        .scan_bundle_with_self(PluginFormat::Vst3, &PathBuf::from(path))?;
    let QuarantineScanOutcome::Scanned(desc) = scan else {
        return Err(format!("Scan failed: {scan:?}").into());
    };
    #[cfg(target_os = "macos")]
    let _app = objc2_app_kit::NSApplication::sharedApplication(
        objc2::MainThreadMarker::new().ok_or("expected the main thread")?,
    );
    let mut silent = false;
    for live in [true, false] {
        let instrument = Vst3Instrument::open(&desc, 48_000, 512)?;
        println!(
            "Opened {} · {} samples latency",
            instrument.name(),
            instrument.latency_samples()
        );
        let result = std::thread::spawn(move || render(instrument, live)).join();
        service_vst3_instances();
        let (baseline, peak) = result.map_err(|_| "render thread failed")??;
        let source = if live { "Live MIDI" } else { "SMF" };
        println!("{source} · baseline {baseline:.6} · peak {peak:.6}");
        silent |= peak < 1e-6 || peak <= baseline;
    }
    if silent {
        return Err("no measurable response from the default preset on one or both passes".into());
    }
    Ok(())
}

#[cfg(any(target_os = "macos", windows))]
fn render(
    instrument: msk_plugin::Vst3Instrument,
    live: bool,
) -> Result<(f32, f32), Box<dyn std::error::Error + Send + Sync>> {
    use msk_audio::{AudioEngineConfig, create_default_audio_engine};
    use msk_core::{EVENT_FLAG_LIVE_INPUT, TimestampedMidiEvent};
    use msk_plugin::{BuiltInPianoProcessor, RealtimeAudioProcessor};
    let (mut handle, mut kernel) = create_default_audio_engine(AudioEngineConfig::default())?;
    let latency = instrument.latency_samples();
    handle.insert_processor(0, Box::new(instrument), None)?;
    if !live {
        handle.load_smf(std::sync::Arc::new(
            msk_midi::generate_expressive_piano_demo()?,
        ))?;
    }
    let mut peak = [0.0_f32; 2];
    let mut left = [0.; 256];
    let mut right = [0.; 256];
    for block in 0..320 {
        let us = block * 256_000_000 / 48_000;
        match (live, block) {
            (true, 32) => handle.push_live_midi(TimestampedMidiEvent::note_on(
                us,
                0,
                60,
                100,
                0,
                EVENT_FLAG_LIVE_INPUT,
            ))?,
            (true, 160) => handle.push_live_midi(TimestampedMidiEvent::note_off(
                us,
                0,
                60,
                64,
                0,
                EVENT_FLAG_LIVE_INPUT,
            ))?,
            (false, 32) => handle.set_playing(true)?,
            _ => {}
        }
        kernel.process_stereo(&mut left, &mut right, us);
        if block == 0
            && (handle.telemetry_snapshot().raw_pdc_samples != latency
                || !kernel.arena().is_slot_occupied(1))
        {
            return Err("unexpected chain latency or missing reverb".into());
        }
        let index = usize::from(block >= 32);
        for &sample in left.iter().chain(&right) {
            if !sample.is_finite() {
                return Err("non-finite VST3 output".into());
            }
            peak[index] = peak[index].max(sample.abs());
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    handle.panic()?;
    kernel.process_stereo(&mut left, &mut right, 1_710_000);
    let mut piano = Box::new(BuiltInPianoProcessor::new());
    piano.prepare(48_000., 512)?;
    handle.insert_processor(0, piano, None)?;
    kernel.process_stereo(&mut left, &mut right, 1_715_333);
    if handle.telemetry_snapshot().raw_pdc_samples != 0 || !kernel.arena().is_slot_occupied(1) {
        return Err("failed to restore piano and reverb".into());
    }
    handle.collect_garbage();
    Ok((peak[0], peak[1]))
}
