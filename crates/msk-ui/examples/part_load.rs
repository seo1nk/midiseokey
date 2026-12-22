//! How long the audio callback needs when every part plays its own plug-in.
//! Plays three keyboards on the default output, muted. Pass a VST3 bundle path
//! and run in release on an idle computer. Takes about a minute.

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("This measurement uses a macOS Audio Unit");
}

#[cfg(target_os = "macos")]
fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use msk_audio::{CpalAudioStream, OutputBus, OutputSettings, PluginSlot, SlotArena};
    use msk_midi::{MonotonicClock, stamp_raw_midi_message};
    use msk_plugin::{
        AudioUnitProcessor, BuiltInPianoProcessor, PluginCategory, PluginError, PluginFormat,
        ProcessTransportContext, QuarantineScanOutcome, QuarantineScanner, RealtimeAudioProcessor,
        SampleAccurateEvent, Vst3Instrument, service_vst3_instances, write_vst3_scan_result,
    };
    use std::{
        path::PathBuf,
        time::{Duration, Instant},
    };
    const RATE: u32 = 48_000;

    /// Reports the time spent in one instrument.
    struct Timed {
        inner: Box<dyn RealtimeAudioProcessor>,
        log: rtrb::Producer<u64>,
    }
    impl RealtimeAudioProcessor for Timed {
        fn name(&self) -> &str {
            self.inner.name()
        }
        fn category(&self) -> PluginCategory {
            self.inner.category()
        }
        fn latency_samples(&self) -> u32 {
            self.inner.latency_samples()
        }
        fn prepare(&mut self, rate: f64, frames: usize) -> Result<(), PluginError> {
            self.inner.prepare(rate, frames)
        }
        fn reset(&mut self) {
            self.inner.reset();
        }
        fn process(
            &mut self,
            l: &mut [f32],
            r: &mut [f32],
            events: &[SampleAccurateEvent],
            ctx: &ProcessTransportContext,
        ) {
            let start = Instant::now();
            self.inner.process(l, r, events, ctx);
            let _ = self.log.push(start.elapsed().as_nanos() as u64);
        }
    }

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
    let _app = objc2_app_kit::NSApplication::sharedApplication(
        objc2::MainThreadMarker::new().ok_or("expected the main thread")?,
    );

    let clock = MonotonicClock::new();
    let device = msk_audio::list_output_devices()?
        .into_iter()
        .find(|d| d.is_default)
        .ok_or("no default output")?;
    let settings = |buffer_frames| OutputSettings {
        device_name: device.name.clone(),
        sample_rate: RATE,
        buffer_frames,
    };
    let (mut handle, mut stream) = CpalAudioStream::start_selected(&settings(64), clock)?;
    stream.set_output_mute(OutputBus::Monitor, true);
    let mut keys: Vec<Box<dyn FnMut(msk_core::TimestampedMidiEvent)>> = Vec::new();
    for slot in 0..3 {
        keys.push(Box::new(handle.connect_hardware_midi_at(slot)?));
    }
    let mut logs = Vec::new();
    let mut timed = |inner| -> Box<dyn RealtimeAudioProcessor> {
        let (log, rx) = rtrb::RingBuffer::new(1 << 16);
        logs.push(rx);
        Box::new(Timed { inner, log })
    };
    let vst3 = || Vst3Instrument::open(&desc, RATE, 512);
    let mut piano = BuiltInPianoProcessor::new();
    piano.prepare(f64::from(RATE), 512)?;
    let mut au = AudioUnitProcessor::open_uid("aumu:dls :appl")?;
    au.prepare(f64::from(RATE), 512)?;
    let shared = timed(Box::new(vst3()?));
    let choices = [
        ("1 VST3 shared by three keyboards", None),
        (
            "VST3, Audio Unit and Grand Piano",
            Some([timed(Box::new(au)), timed(Box::new(piano))]),
        ),
        (
            "3 VST3",
            Some([timed(Box::new(vst3()?)), timed(Box::new(vst3()?))]),
        ),
    ];
    handle.insert_processor(0, shared, None)?;

    let mut strikes = 0u64;
    let mut play = |handle: &mut msk_audio::AudioEngineHandle,
                    logs: &mut [rtrb::Consumer<u64>],
                    name: &str|
     -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // Samples may still load after a plug-in opens.
        let warm = Instant::now() + Duration::from_secs(2);
        let end = warm + Duration::from_secs(5);
        let mut before = None;
        while Instant::now() < end {
            if before.is_none() && Instant::now() >= warm {
                for log in logs.iter_mut() {
                    while log.pop().is_ok() {}
                }
                before = Some(handle.telemetry_snapshot());
            }
            for (n, status) in [(Some(strikes), 0x90), (strikes.checked_sub(12), 0x80)] {
                let Some(n) = n else { continue };
                let slot = (n % 3) as u8;
                let message = [status | slot, 40 + (n * 7 % 40) as u8, 90];
                let event = stamp_raw_midi_message(&message, clock.now_us(), u16::from(slot) + 1);
                keys[usize::from(slot)](event.ok_or("message")?);
            }
            strikes += 1;
            service_vst3_instances();
            std::thread::sleep(Duration::from_micros(30_500));
        }
        let after = handle.telemetry_snapshot();
        let before = before.ok_or("no measurement")?;
        let mut sums: Vec<u64> = Vec::new();
        for log in logs.iter_mut() {
            let mut i = 0;
            while let Ok(took) = log.pop() {
                match sums.get_mut(i) {
                    Some(sum) => *sum += took,
                    None => sums.push(took),
                }
                i += 1;
            }
        }
        sums.sort_unstable();
        let at = |share: f64| {
            let last = sums.len().saturating_sub(1) as f64;
            sums.get((last * share) as usize).copied().unwrap_or(0) as f64 / 1e6
        };
        println!(
            "{name}\n  {} frames = {:.2} ms · late callbacks {} · instruments median {:.2} p99 {:.2} max {:.2} ms · Master dropped {}",
            after.buffer_frames,
            f64::from(after.buffer_frames) * 1e3 / f64::from(RATE),
            after.deadline_miss_count - before.deadline_miss_count,
            at(0.5),
            at(0.99),
            at(1.),
            handle.monitor_status().dropped_blocks
        );
        Ok(())
    };
    for (name, parts) in choices {
        if let Some(parts) = parts {
            for (channel, instrument) in (1u8..).zip(parts) {
                let mut rack = SlotArena::new(RATE, 10.);
                rack.insert_slot(0, Box::new(PluginSlot::new(instrument)), None)?;
                handle.set_part_instrument(channel, Some(rack))?;
            }
        }
        play(&mut handle, &mut logs, &format!("Direct · {name}"))?;
    }
    stream.switch_output(&settings(256), clock, |_| Ok(()))?;
    play(&mut handle, &mut logs, "Direct · 3 VST3")?;
    stream.switch_output(&settings(64), clock, |_| Ok(()))?;
    handle.set_split_monitor(true, 0.)?;
    play(&mut handle, &mut logs, "Low latency · 3 VST3")?;
    drop(handle);
    let collector = stream.stop();
    while !collector.is_finished() {
        service_vst3_instances();
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = collector.join();
    service_vst3_instances();
    Ok(())
}
