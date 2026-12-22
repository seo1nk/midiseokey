//! Scan an installed instrument in a child process, then render to memory
//! on a dedicated audio thread. No hardware MIDI or audio device required.
//! Append --split after the bundle path to check the piano monitor and VST3 master.
//! Also checks that a reset stops keys that were never released.
//! --parts also routes a second keyboard to a dry piano and delays VST3 by 4096 frames.

#[cfg(not(any(target_os = "macos", windows)))]
fn main() {
    eprintln!("VST3 hosting is available on macOS and Windows");
}

#[cfg(any(target_os = "macos", windows))]
fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use msk_plugin::{
        PluginFormat, QuarantineScanOutcome, QuarantineScanner, RealtimeAudioProcessor, Vst3Plugin,
        service_vst3_instances, write_vst3_scan_result,
    };
    use std::path::PathBuf;
    let mut args = std::env::args_os().skip(1);
    let path = args.next().ok_or("expected a VST3 bundle path")?;
    if path == "--scan-plugin" {
        let path = PathBuf::from(args.nth(1).ok_or("missing VST3 bundle")?);
        return Ok(write_vst3_scan_result(&path, None)?);
    }
    let mode = args.next();
    let parts = mode.as_deref() == Some("--parts".as_ref());
    let split = parts || mode.as_deref() == Some("--split".as_ref());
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
        let instrument = Vst3Plugin::open(&desc, None, 48_000, 512)?;
        println!(
            "Opened {} · {} samples latency",
            instrument.name(),
            instrument.latency_samples()
        );
        let result = std::thread::spawn(move || render(instrument, live, split, parts)).join();
        service_vst3_instances();
        let (baseline, peak) = result.map_err(|_| "render thread failed")??;
        let source = if live { "Live MIDI" } else { "SMF" };
        if !split {
            println!("{source} · baseline {baseline:.6} · peak {peak:.6}");
        }
        silent |= peak < 1e-6 || peak <= baseline;
    }
    let mut instrument = Vst3Plugin::open(&desc, None, 48_000, 512)?;
    let result = std::thread::spawn(move || after_reset(&mut instrument)).join();
    service_vst3_instances();
    let (held, left) = result.map_err(|_| "render thread failed")?;
    println!("Reset · held {held:.6} · five seconds later {left:.6}");
    if left > 1e-3 && left > held / 100. {
        return Err("keys go on sounding after a reset".into());
    }
    if silent {
        return Err("no measurable response from the default preset on one or both passes".into());
    }
    Ok(())
}

/// Peak while keys and pedal are down, and long after a reset without releases.
#[cfg(any(target_os = "macos", windows))]
fn after_reset(instrument: &mut msk_plugin::Vst3Plugin) -> (f32, f32) {
    use msk_plugin::{ProcessTransportContext, RealtimeAudioProcessor, SampleAccurateEvent};
    let transport = ProcessTransportContext::new(48_000.);
    let second = |instrument: &mut msk_plugin::Vst3Plugin, events: &[SampleAccurateEvent]| {
        (0..188).fold(0f32, |peak, block| {
            let (mut left, mut right) = ([0.; 256], [0.; 256]);
            let events = if block == 0 { events } else { &[] };
            instrument.process(&mut left, &mut right, events, &transport);
            left.iter().chain(&right).fold(peak, |p, s| p.max(s.abs()))
        })
    };
    second(instrument, &[]);
    let held = second(
        instrument,
        &[
            SampleAccurateEvent::control_change(0, 0, 64, 127),
            SampleAccurateEvent::note_on(0, 0, 40, 0.8),
            SampleAccurateEvent::note_on(0, 0, 60, 0.8),
        ],
    );
    instrument.reset();
    let left = (0..6).fold(0., |_, _| second(instrument, &[]));
    (held, left)
}

#[cfg(any(target_os = "macos", windows))]
fn render(
    instrument: msk_plugin::Vst3Plugin,
    live: bool,
    split: bool,
    parts: bool,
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
    let mut keyboard = None;
    let mut output = if split {
        let tap = handle.take_master_output().ok_or("missing master tap")?;
        if parts {
            let mut piano = Box::new(BuiltInPianoProcessor::new());
            piano.prepare(48_000., 512)?;
            let mut part = msk_audio::SlotArena::new(48_000, 10.);
            part.insert_slot(0, Box::new(msk_audio::PluginSlot::new(piano)), None)?;
            let fx = Box::new(msk_plugin::SimulatedHighPdcFxProcessor::new(4096));
            handle.insert_processor(2, fx, None)?;
            keyboard = Some(handle.connect_hardware_midi_at(1)?);
            handle.set_part_instrument(1, Some(part))?;
        }
        handle.set_split_monitor(true, 1.)?;
        Some(tap)
    } else {
        None
    };
    let mut monitor = [0.0_f32; 2];
    let mut peak = [0.0_f32; 2];
    let mut left = [0.; 256];
    let mut right = [0.; 256];
    for block in 0..320 {
        let us = block * 256_000_000 / 48_000;
        if let Some(send) = &mut keyboard {
            match block {
                192 => send(TimestampedMidiEvent::note_on(
                    us,
                    1,
                    72,
                    100,
                    2,
                    EVENT_FLAG_LIVE_INPUT,
                )),
                256 => send(TimestampedMidiEvent::note_off(
                    us,
                    1,
                    72,
                    64,
                    2,
                    EVENT_FLAG_LIVE_INPUT,
                )),
                _ => {}
            }
        }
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
        if !split
            && block == 0
            && (handle.telemetry_snapshot().raw_pdc_samples != latency
                || !kernel.arena().is_slot_occupied(1))
        {
            return Err("unexpected chain latency or missing reverb".into());
        }
        let index = usize::from(block >= 32);
        // Wait outside process_stereo so offline rendering cannot outrun the worker.
        let master = if let Some(tap) = &mut output {
            if !handle.monitor_status().split {
                return Err("split monitor did not engage".into());
            }
            for &sample in left.iter().chain(&right) {
                if !sample.is_finite() {
                    return Err("non-finite piano monitor output".into());
                }
                monitor[index] = monitor[index].max(sample.abs());
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let pcm = loop {
                if let Some(pcm) = tap.try_read() {
                    break pcm;
                }
                if std::time::Instant::now() >= deadline {
                    return Err(format!(
                        "master timeout at block {block}: {:?}",
                        handle.monitor_status()
                    )
                    .into());
                }
                std::thread::sleep(std::time::Duration::from_micros(200));
            };
            if pcm.start_frame != block * 256
                || pcm.left().len() != left.len()
                || pcm.right().len() != right.len()
            {
                return Err(format!(
                    "unexpected master block {block}: {:?}",
                    handle.monitor_status()
                )
                .into());
            }
            if parts {
                let status = handle.monitor_status();
                let expected = (latency + 4096) as f32 / 48.;
                if status.master_alignment_limited
                    || (status.master_effective_ms - expected).abs() > 0.001
                    || handle.telemetry_snapshot().effective_pdc_samples != 0
                {
                    return Err(format!("unexpected Master or Monitor latency: {status:?}").into());
                }
            }
            Some(pcm)
        } else {
            None
        };
        let (l, r) = master
            .as_ref()
            .map_or((&left[..], &right[..]), |pcm| (pcm.left(), pcm.right()));
        for &sample in l.iter().chain(r) {
            if !sample.is_finite() {
                return Err("non-finite VST3 output".into());
            }
            peak[index] = peak[index].max(sample.abs());
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let mut now = 1_710_000;
    if split {
        if parts {
            println!(
                "Aligned Master · {:.3} ms · Monitor 0 samples PDC",
                handle.monitor_status().master_effective_ms
            );
            handle.remove_slot(2, None)?;
        }
        handle.set_split_monitor(false, 1.)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            kernel.process_stereo(&mut left, &mut right, now);
            now += 5333;
            let status = handle.monitor_status();
            if !status.pending && !status.split {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err(format!("direct handoff timed out: {status:?}").into());
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let drops = handle.monitor_status().dropped_blocks;
        let source = if live { "Live MIDI" } else { "SMF" };
        println!(
            "{source} · monitor baseline {:.6} · peak {:.6} · master baseline {:.6} · peak {:.6} · dropped blocks {drops}",
            monitor[0], monitor[1], peak[0], peak[1]
        );
        if drops != 0 || monitor[1] < 1e-6 || monitor[1] <= monitor[0] {
            return Err("split render dropped blocks or piano did not respond".into());
        }
        if parts {
            // The dry piano came along, and still answers its keys at once.
            let master = handle.monitor_status().master_effective_ms;
            if handle.telemetry_snapshot().effective_pdc_samples != 0
                || (master - latency as f32 / 48.).abs() > 0.001
            {
                return Err("direct handoff lost the part instrument".into());
            }
            handle.set_part_instrument(1, None)?;
            kernel.process_stereo(&mut left, &mut right, now);
            now += 5333;
        }
        if handle.telemetry_snapshot().raw_pdc_samples != latency
            || !kernel.arena().is_slot_occupied(1)
        {
            return Err("direct handoff lost chain latency or reverb".into());
        }
    }
    handle.panic()?;
    kernel.process_stereo(&mut left, &mut right, now);
    let mut piano = Box::new(BuiltInPianoProcessor::new());
    piano.prepare(48_000., 512)?;
    handle.insert_processor(0, piano, None)?;
    kernel.process_stereo(&mut left, &mut right, now + 5333);
    if handle.telemetry_snapshot().raw_pdc_samples != 0 || !kernel.arena().is_slot_occupied(1) {
        return Err("failed to restore piano and reverb".into());
    }
    handle.collect_garbage();
    Ok((peak[0], peak[1]))
}
