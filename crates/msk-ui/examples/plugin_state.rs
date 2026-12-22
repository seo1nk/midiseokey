//! Checks without an audio device whether a plug-in returns to its saved
//! settings. Changes some parameters, copies the settings, opens a second copy
//! with them and compares both. Fails if a setting did not return. Many
//! instruments never play the same wave twice, so the sound is only reported,
//! beside what one copy differs from itself.
//!
//! `cargo run --release -p msk-ui --example plugin_state -- Plugin.vst3 ["TITLE=VALUE" ...]`
//! On macOS an AudioUnit works too, given as `aumu:dls :appl`.
// VST 3 is the only plug-in format outside macOS, so these patterns always match there.
#![cfg_attr(not(target_os = "macos"), allow(irrefutable_let_patterns))]

#[cfg(not(any(target_os = "macos", windows)))]
fn main() {
    eprintln!("Plug-in hosting is available on macOS and Windows");
}

#[cfg(any(target_os = "macos", windows))]
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[cfg(any(target_os = "macos", windows))]
struct Loaded {
    handle: msk_plugin::PluginHandle,
    sound: Box<dyn msk_plugin::RealtimeAudioProcessor>,
}

#[cfg(any(target_os = "macos", windows))]
impl Loaded {
    /// Plays a chord for `blocks` blocks of 512 frames and returns the output.
    /// An effect gets the same tone each time.
    fn play(&mut self, blocks: usize) -> Vec<f32> {
        use msk_plugin::{ProcessTransportContext, SampleAccurateEvent};
        let mut out = Vec::new();
        for block in 0..blocks {
            let mut events = Vec::new();
            for key in [48, 60, 67] {
                if block == 1 {
                    events.push(SampleAccurateEvent::note_on(0, 0, key, 0.7));
                }
                if block == blocks / 2 {
                    events.push(SampleAccurateEvent::note_off(0, 0, key, 0.5));
                }
            }
            let tone = |i: usize| (((block * 512 + i) as f32) * 0.05).sin() * 0.2;
            let mut left: [f32; 512] = std::array::from_fn(tone);
            let mut right = left;
            let context = ProcessTransportContext::new(48_000.);
            self.sound.process(&mut left, &mut right, &events, &context);
            out.extend(left);
            if block % 90 == 0 {
                msk_plugin::service_vst3_instances();
            }
        }
        out
    }
}

#[cfg(any(target_os = "macos", windows))]
fn main() -> Result {
    use msk_plugin::{
        PluginFormat, PluginHandle, PluginState, QuarantineScanOutcome, QuarantineScanner,
        Vst3Plugin, write_vst3_scan_result,
    };
    use std::{path::PathBuf, time::Instant};

    let mut args = std::env::args().skip(1);
    let plugin = args.next().ok_or("expected a VST3 bundle path")?;
    if plugin == "--scan-plugin" {
        let path = PathBuf::from(args.nth(1).ok_or("missing VST3 bundle")?);
        return Ok(write_vst3_scan_result(&path, None)?);
    }
    #[cfg(target_os = "macos")]
    let _app = objc2_app_kit::NSApplication::sharedApplication(
        objc2::MainThreadMarker::new().ok_or("expected the main thread")?,
    );
    let desc = if plugin.ends_with(".vst3") {
        let scan = QuarantineScanner::default()
            .scan_bundle_with_self(PluginFormat::Vst3, &PathBuf::from(&plugin))?;
        let QuarantineScanOutcome::Scanned(desc) = scan else {
            return Err(format!("Scan failed: {scan:?}").into());
        };
        Some(desc)
    } else {
        None
    };
    let open = |state: Option<&PluginState>| -> Result<Loaded> {
        if let Some(desc) = &desc {
            let vst3 = Vst3Plugin::open(desc, state, 48_000, 512)?;
            return Ok(Loaded {
                handle: PluginHandle::Vst3(vst3.handle()),
                sound: Box::new(vst3),
            });
        }
        #[cfg(target_os = "macos")]
        {
            use msk_plugin::RealtimeAudioProcessor;
            let mut unit = msk_plugin::AudioUnitProcessor::open_uid(&plugin)?;
            if let Some(state) = state {
                unit.restore(state)?;
            }
            unit.prepare(48_000., 512)?;
            Ok(Loaded {
                handle: PluginHandle::AudioUnit(unit.handle()),
                sound: Box::new(unit),
            })
        }
        #[cfg(not(target_os = "macos"))]
        Err("expected a VST3 bundle path".into())
    };

    let start = Instant::now();
    let mut first = open(None)?;
    println!("opened in {:.2} s", start.elapsed().as_secs_f64());
    first.play(100);
    let mut parameters = Vec::new();
    if let PluginHandle::Vst3(handle) = &first.handle {
        parameters = handle.parameters();
        for arg in args {
            let (title, value) = arg.rsplit_once('=').ok_or("expected TITLE=VALUE")?;
            let (id, _) = parameters
                .iter()
                .find(|(_, t)| t == title)
                .ok_or_else(|| format!("no parameter {title}"))?;
            if !handle.set_parameter(*id, value.parse()?) {
                return Err("the parameter queue is full".into());
            }
        }
    }
    first.play(100);
    let start = Instant::now();
    let state = first.handle.state()?;
    println!(
        "copied {} + {} bytes in {:.1} ms · delay {} samples",
        state.component.len(),
        state.controller.len(),
        start.elapsed().as_secs_f64() * 1e3,
        first.handle.latency_samples()
    );
    let start = Instant::now();
    let mut second = open(Some(&state))?;
    println!(
        "opened with them in {:.2} s · delay {} samples",
        start.elapsed().as_secs_f64(),
        second.handle.latency_samples()
    );
    second.play(100);
    let again = second.handle.state()?;
    let same_bytes = again == state;
    println!("the second copy writes the same bytes: {same_bytes}");
    // An AudioUnit has no list to compare here, only its bytes.
    let mut returned = same_bytes;
    if let (PluginHandle::Vst3(a), PluginHandle::Vst3(b)) = (&first.handle, &second.handle) {
        let differs = |id: u32| {
            let (a, b) = (
                a.parameter(id).unwrap_or(-1.),
                b.parameter(id).unwrap_or(-1.),
            );
            (a - b).abs() > 1e-4
        };
        let changed: Vec<_> = parameters.iter().filter(|(id, _)| differs(*id)).collect();
        println!(
            "{} of {} parameters differ {:?}",
            changed.len(),
            parameters.len(),
            &changed[..changed.len().min(5)]
        );
        returned = changed.is_empty();
    }
    let (a, b) = (first.play(200), second.play(200));
    let repeat = first.play(200);
    let energy = |s: &[f32]| s.iter().map(|v| v * v).sum::<f32>().sqrt();
    let difference = |other: &[f32]| {
        let d: Vec<f32> = a.iter().zip(other).map(|(a, b)| a - b).collect();
        energy(&d)
    };
    println!(
        "energy {:.3} and {:.3} · difference {:.3} · one copy played twice {:.3}",
        energy(&a),
        energy(&b),
        difference(&b),
        difference(&repeat)
    );
    let Loaded { sound, .. } = first;
    drop((sound, second));
    msk_plugin::service_vst3_instances();
    if returned {
        Ok(())
    } else {
        Err("some settings did not return".into())
    }
}
