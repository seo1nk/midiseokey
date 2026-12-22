//! Checks an installed VST3 effect without an audio device. Records Grand
//! Piano → effect → reverb, and a part with a click → effect, to WAV files.
//! Prints what the effect changed in each file, its delay and its load.
//!
//! Settings are parameter titles with a value in 0..1, for example
//! `cargo run --release -p msk-ui --example vst3_effect -- Effect.vst3 "Band 1 Gain=0"`.
//! Without settings, all titles are listed.

#[cfg(not(any(target_os = "macos", windows)))]
fn main() {
    eprintln!("VST3 hosting is available on macOS and Windows");
}

#[cfg(any(target_os = "macos", windows))]
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[cfg(any(target_os = "macos", windows))]
const RATE: u32 = 48_000;

/// One full-scale sample per key, so its spectrum is flat.
#[cfg(any(target_os = "macos", windows))]
struct Click;

#[cfg(any(target_os = "macos", windows))]
impl msk_plugin::RealtimeAudioProcessor for Click {
    fn name(&self) -> &str {
        "Click"
    }
    fn category(&self) -> msk_plugin::PluginCategory {
        msk_plugin::PluginCategory::Instrument
    }
    fn prepare(&mut self, _: f64, _: usize) -> std::result::Result<(), msk_plugin::PluginError> {
        Ok(())
    }
    fn reset(&mut self) {}
    fn process(
        &mut self,
        l: &mut [f32],
        r: &mut [f32],
        events: &[msk_plugin::SampleAccurateEvent],
        _: &msk_plugin::ProcessTransportContext,
    ) {
        l.fill(0.);
        r.fill(0.);
        for event in events {
            if let msk_plugin::PluginEventKind::NoteOn { .. } = event.kind {
                l[event.sample_offset as usize] = 0.5;
                r[event.sample_offset as usize] = 0.5;
            }
        }
    }
}

/// Level of one frequency in the left channel of a 32-bit float file.
#[cfg(any(target_os = "macos", windows))]
fn level(wav: &[u8], hz: f64) -> f64 {
    let step = std::f64::consts::TAU * hz / f64::from(RATE);
    let mut sum = [0f64; 2];
    for (i, frame) in wav[116..].chunks_exact(8).enumerate() {
        let sample = f64::from(f32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]));
        let (sin, cos) = (step * i as f64).sin_cos();
        sum = [sum[0] + sample * cos, sum[1] + sample * sin];
    }
    sum[0].hypot(sum[1])
}

#[cfg(any(target_os = "macos", windows))]
fn main() -> Result {
    use msk_audio::{
        AudioEngineConfig, MasterRecorder, PluginSlot, RackEdit, RoutingPlan, SlotArena, WavFormat,
        WavRequest, WavUpdate, create_default_audio_engine,
    };
    use msk_midi::stamp_raw_midi_message;
    use msk_plugin::{
        PluginFormat, ProcessTransportContext, QuarantineScanOutcome, QuarantineScanner,
        RealtimeAudioProcessor, Vst3Plugin, service_vst3_instances, write_vst3_scan_result,
    };
    use std::{path::PathBuf, sync::mpsc, time::Duration, time::Instant};

    let mut args = std::env::args_os().skip(1);
    let path = args.next().ok_or("expected a VST3 bundle path")?;
    if path == "--scan-plugin" {
        let path = PathBuf::from(args.nth(1).ok_or("missing VST3 bundle")?);
        return Ok(write_vst3_scan_result(&path, None)?);
    }
    let mut settings = Vec::new();
    for arg in args {
        let arg = arg.into_string().map_err(|_| "settings must be text")?;
        let (title, value) = arg.rsplit_once('=').ok_or("expected TITLE=VALUE")?;
        settings.push((title.to_owned(), value.parse::<f64>()?));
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

    let (mut handle, mut audio) = create_default_audio_engine(AudioEngineConfig::default())?;
    let mut keys = Vec::new();
    for slot in 0..2 {
        keys.push(handle.connect_hardware_midi_at(slot)?);
    }
    let mut part = SlotArena::new(RATE, 10.);
    part.insert_slot(0, Box::new(PluginSlot::new(Box::new(Click))), None)?;
    handle.set_part_instrument(1, Some(part))?;
    let mut effects = Vec::new();
    for _ in 0..2 {
        let effect = Vst3Plugin::open(&desc, RATE, 512)?;
        effects.push((effect.editor_handle().ok_or("no controller")?, effect));
    }
    let mut handles = Vec::new();
    let mut effects = effects.into_iter();
    // Piano, effect and reverb on the shared rack.
    let (control, effect) = effects.next().ok_or("no effect")?;
    let order = Some(RoutingPlan::from_order(&[0, 3, 1])?);
    handle.send_command(RackEdit::insert(3, Box::new(effect), order).into())?;
    handles.push(control);
    let (control, effect) = effects.next().ok_or("no effect")?;
    handle.edit_part(1, RackEdit::insert(3, Box::new(effect), None))?;
    handles.push(control);

    let titles = handles[0].parameters();
    println!("{} · {} parameters", desc.name, titles.len());
    if settings.is_empty() {
        for (_, title) in &titles {
            println!("  {title}");
        }
        return Ok(());
    }

    let (tx, updates) = mpsc::channel();
    let mut recorder = MasterRecorder::start(&mut handle, move |_, update| {
        let _ = tx.send(update);
    })?;
    let dir = tempfile::tempdir()?;
    let mut frame = 0u64;
    let mut render = |blocks: u64| {
        for _ in 0..blocks {
            let (mut l, mut r) = ([0.; 256], [0.; 256]);
            audio.process_stereo(&mut l, &mut r, frame * 1_000_000 / u64::from(RATE));
            frame += 256;
        }
        frame
    };
    render(8);
    println!(
        "  delay {} frames before the settings",
        handles[0].latency_samples()
    );
    for (title, value) in &settings {
        let (id, _) = titles
            .iter()
            .find(|(_, known)| known == title)
            .ok_or_else(|| format!("no parameter {title}"))?;
        for control in &handles {
            if !control.set_parameter(*id, *value) {
                return Err(format!("{title} was refused").into());
            }
        }
    }
    // Let the plug-in smooth its values and report a new delay.
    render(200);
    if service_vst3_instances() {
        handle.send_command(msk_audio::AudioCommand::RefreshLatencies)?;
    }
    render(200);
    println!("  delay {} frames after them", handles[0].latency_samples());

    let names = ["", "_shared", "_part2"];
    let mut takes = Vec::new();
    for (id, bypassed) in [(1, true), (2, false)] {
        let edit = || RackEdit::Bypass {
            slot_id: 3,
            bypassed,
        };
        handle.send_command(edit().into())?;
        handle.edit_part(1, edit())?;
        render(8);
        handle.panic()?;
        let start = render(8);
        let us = |frame: u64| frame * 1_000_000 / u64::from(RATE);
        let request = WavRequest {
            id,
            dir: dir.path().into(),
            format: WavFormat::Float32,
            parts: Some(vec![(0, String::new()), (1, String::new())]),
        };
        recorder.begin(&mut handle, request, us(start))?;
        // Linear phase also sounds before the key. Keep that in the file.
        let strike = render(80);
        for (slot, send) in keys.iter_mut().enumerate() {
            // A chord with many partials for the piano.
            for key in [29, 36, 48, 60, 72, 84] {
                if slot == 0 || key == 60 {
                    let message = [0x90 | slot as u8, key, 100];
                    let event = stamp_raw_midi_message(&message, us(strike), slot as u16 + 1);
                    send(event.ok_or("invalid note")?);
                }
            }
        }
        let end = render(200);
        recorder.end(&handle, us(end))?;
        render(200);
        let result = loop {
            if let WavUpdate::Finished(result) = updates.recv_timeout(Duration::from_secs(10))? {
                break result;
            }
        };
        if !result.incomplete.is_empty() || result.saved.len() != names.len() {
            return Err(format!("incomplete take: {result:?}").into());
        }
        let mut files = Vec::new();
        for name in names {
            files.push(std::fs::read(
                dir.path().join(format!("rec_{id}{name}_0.wav")),
            )?);
        }
        takes.push(files);
    }
    println!("  change in the recorded files, dB");
    let bands = [125., 250., 500., 1_000., 2_000., 4_000., 8_000.];
    println!(
        "    Hz       {}",
        bands.map(|hz| format!("{hz:>7}")).concat()
    );
    for (i, name) in ["Master", "Piano", "Part"].into_iter().enumerate() {
        let change = bands.map(|hz| {
            let ratio = level(&takes[1][i], hz) / level(&takes[0][i], hz);
            format!("{:>7.1}", 20. * ratio.log10())
        });
        println!("    {name:<9}{}", change.concat());
    }

    drop(handles);
    let mut effect = Vst3Plugin::open(&desc, RATE, 512)?;
    let control = effect.editor_handle().ok_or("no controller")?;
    for (title, value) in &settings {
        if let Some((id, _)) = titles.iter().find(|(_, known)| known == title) {
            control.set_parameter(*id, *value);
        }
    }
    let transport = ProcessTransportContext::new(f64::from(RATE));
    let mut times = Vec::new();
    let mut seed = 1u32;
    for _ in 0..20_000 {
        let mut sound = [[0f32; 64]; 2];
        for sample in sound.iter_mut().flatten() {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *sample = (seed >> 16) as f32 / 65_536. - 0.5;
        }
        let [l, r] = &mut sound;
        let start = Instant::now();
        effect.process(l, r, &[], &transport);
        times.push(start.elapsed().as_nanos() as f64 / 1e6);
    }
    times.sort_unstable_by(f64::total_cmp);
    let at = |share: f64| times[((times.len() - 1) as f64 * share) as usize];
    println!(
        "  64 frames (1.33 ms) take median {:.3} p99 {:.3} max {:.3} ms",
        at(0.5),
        at(0.99),
        at(1.)
    );
    drop(effect);
    drop((audio, recorder));
    handle.collect_garbage();
    service_vst3_instances();
    Ok(())
}
