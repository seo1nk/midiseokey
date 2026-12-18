//! `midiseokey` binary entry point.
//!
//! Supported CLI modes:
//! - `midiseokey [file.mid]` — launch the `gpui` 0.3 studio GUI (optionally loading a `.mid` file)
//! - `midiseokey --scan-plugin <au|vst3|sf2|builtin> [target]` — out-of-process quarantine plugin scanner outputting JSON
//! - `midiseokey --self-test-headless` — end-to-end headless smoke test covering SMF demo, offline
//!   `AudioEngineKernel`, high-PDC + Live Bypass, Falling/Rising projection, and retrospective MIDI export

use anyhow::{Context as _, Result, bail};
use msk_audio::{AudioEngineConfig, create_default_audio_engine};
use msk_core::{
    CC_SUSTAIN, ColorThemeId, EVENT_FLAG_LIVE_INPUT, PedalSmoother, TimestampedMidiEvent,
    VelocityCurve, VelocityCurvePreset,
};
use msk_midi::{
    AbLoopRange, DEFAULT_TAKE_SILENCE_GAP_US, MidiStateChaseIndex, MidiWalWriter,
    RetrospectiveMidiBuffer, compute_note_density_minimap, generate_expressive_piano_demo,
    load_smf_bytes, load_smf_file, recover_wal_file, write_smf_file,
};
use msk_plugin::{
    DEFAULT_SIMULATED_PDC_SAMPLES, MAX_PLUGIN_BLOCK_FRAMES, PluginCategory, PluginDescriptor,
    PluginFormat, RealtimeAudioProcessor, SimulatedHighPdcFxProcessor, SoundFontProcessor,
    path_mtime_unix_secs,
};
use msk_scene::{
    BackgroundMode, BackgroundVisual, ColoringMode, FlowMode, LiveNoteStateTracker, LiveSyncTiming,
    LiveVisualDelayQueue, Viewport, VisualizerConfig, VisualizerProjector,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.is_empty() {
        msk_ui::launch_gui_app(None);
        return Ok(());
    }

    match args[0].as_str() {
        "-h" | "--help" => {
            print_usage();
            Ok(())
        }
        "-V" | "--version" => {
            println!("midiseokey {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "--self-test-headless" => run_self_test_headless(),
        "--scan-plugin" => {
            let format = args.get(1).map(String::as_str).unwrap_or("au");
            let target = args.get(2).map(String::as_str);
            run_scan_plugin(format, target)
        }
        other if other.starts_with('-') => {
            bail!("unknown flag '{other}'. Run `midiseokey --help` for usage.");
        }
        midi_path => {
            let path = PathBuf::from(midi_path);
            msk_ui::launch_gui_app(Some(path));
            Ok(())
        }
    }
}

fn print_usage() {
    println!(
        "midiseokey {} — Studio-Grade MIDI Player, Plugin Host & OBS Piano Visualizer\n\n\
         USAGE:\n\
           midiseokey [FILE.mid]                         Launch desktop GUI (optional .mid file)\n\
           midiseokey --scan-plugin <au|vst3|sf2|builtin> [TARGET]\n\
                                                         Quarantine plugin scan (JSON stdout)\n\
           midiseokey --self-test-headless               Run headless E2E smoke test and exit 0\n\
           midiseokey --help | --version                 Show help or version",
        env!("CARGO_PKG_VERSION")
    );
}

/// Executes the out-of-process quarantine plugin scan subcommand, emitting JSON to stdout.
fn run_scan_plugin(format: &str, target: Option<&str>) -> Result<()> {
    match format.to_ascii_lowercase().as_str() {
        "au" | "audiounit" => {
            #[cfg(target_os = "macos")]
            let list = msk_plugin::scan_installed_audiounits();
            #[cfg(not(target_os = "macos"))]
            let list: Vec<PluginDescriptor> = Vec::new();

            if let Some(uid_or_filter) = target {
                let matched = list
                    .into_iter()
                    .find(|d| d.uid == uid_or_filter || d.name == uid_or_filter)
                    .with_context(|| format!("AudioUnit '{uid_or_filter}' not found"))?;
                println!("{}", serde_json::to_string_pretty(&matched)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&list)?);
            }
            Ok(())
        }
        "vst3" => {
            let path_str = target.context("missing VST3 bundle path for `--scan-plugin vst3`")?;
            let bundle_path = PathBuf::from(path_str);
            if !bundle_path.exists() {
                bail!("VST3 bundle not found: {}", bundle_path.display());
            }
            let name = bundle_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Unknown VST3")
                .to_owned();
            let desc = PluginDescriptor {
                uid: format!("vst3:{name}"),
                name,
                vendor: String::from("VST3 Bundle"),
                format: PluginFormat::Vst3,
                category: PluginCategory::Instrument,
                mtime_unix_secs: path_mtime_unix_secs(&bundle_path),
                bundle_path: Some(bundle_path),
                input_channels: 0,
                output_channels: 2,
                has_custom_ui: true,
                au_component: None,
            };
            println!("{}", serde_json::to_string_pretty(&desc)?);
            Ok(())
        }
        "sf2" | "soundfont" => {
            let path_str = target.context("missing .sf2 path for `--scan-plugin sf2`")?;
            let sf2_path = PathBuf::from(path_str);
            let proc = SoundFontProcessor::from_sf2_file(&sf2_path, 48_000)
                .with_context(|| format!("failed to validate SoundFont {}", sf2_path.display()))?;
            let desc = PluginDescriptor {
                uid: format!("sf2:{}", sf2_path.display()),
                name: proc.name().to_owned(),
                vendor: String::from("SoundFont"),
                format: PluginFormat::SoundFont,
                category: PluginCategory::Instrument,
                mtime_unix_secs: path_mtime_unix_secs(&sf2_path),
                bundle_path: Some(sf2_path),
                input_channels: 0,
                output_channels: 2,
                has_custom_ui: false,
                au_component: None,
            };
            println!("{}", serde_json::to_string_pretty(&desc)?);
            Ok(())
        }
        "builtin" => {
            let builtins = vec![
                PluginDescriptor {
                    uid: String::from("builtin:piano"),
                    name: String::from("Built-in Grand Piano"),
                    vendor: String::from("midiseokey"),
                    format: PluginFormat::BuiltIn,
                    category: PluginCategory::Instrument,
                    bundle_path: None,
                    mtime_unix_secs: 0,
                    input_channels: 0,
                    output_channels: 2,
                    has_custom_ui: false,
                    au_component: None,
                },
                PluginDescriptor {
                    uid: String::from("builtin:reverb"),
                    name: String::from("Built-in Concert Reverb"),
                    vendor: String::from("midiseokey"),
                    format: PluginFormat::BuiltIn,
                    category: PluginCategory::Effect,
                    bundle_path: None,
                    mtime_unix_secs: 0,
                    input_channels: 2,
                    output_channels: 2,
                    has_custom_ui: false,
                    au_component: None,
                },
            ];
            println!("{}", serde_json::to_string_pretty(&builtins)?);
            Ok(())
        }
        other => bail!("unsupported plugin format '{other}' (expected au, vst3, sf2, or builtin)"),
    }
}

/// Runs a complete headless end-to-end smoke test validating:
/// 1. Built-in demo SMF load, minimap, and MIDI State Chase
/// 2. Offline `AudioEngineKernel` rendering (Built-in Piano + Reverb, variable sub-block slicing,
///    Simulated High-PDC FX warning + Live Low-Latency Bypass, Seek, A-B Loop)
/// 3. Unified Falling & Rising `VisualizerProjector` across Dark, Transparent (88px horizon glow),
///    and ChromaKey (spill-suppressed) modes + `LiveVisualDelayQueue` + `PedalSmoother`
/// 4. Always-on `RetrospectiveMidiBuffer` + `MidiWalWriter` crash recovery + 960 PPQN `.mid` export
fn run_self_test_headless() -> Result<()> {
    println!("[self-test] 1/4 Loading built-in expressive piano demo SMF...");
    let demo_smf = Arc::new(generate_expressive_piano_demo()?);
    if demo_smf.notes.len() < 80 || demo_smf.ppqn != 960 {
        bail!(
            "unexpected demo SMF metrics: notes={}, ppqn={}",
            demo_smf.notes.len(),
            demo_smf.ppqn
        );
    }
    let minimap = compute_note_density_minimap(&demo_smf.notes, demo_smf.duration_us, 128)?;
    let chase_index = MidiStateChaseIndex::from_smf(&demo_smf);
    let mid_state = chase_index.state_at(demo_smf.duration_us / 2);
    println!(
        "  -> OK: {} notes, {} tracks, {:.2}s, {} minimap buckets (max {}), mid CC64={}",
        demo_smf.notes.len(),
        demo_smf.track_count,
        demo_smf.duration_us as f64 / 1_000_000.0,
        minimap.buckets.len(),
        minimap.max_bucket_notes,
        mid_state.sustain_cc64[0].unwrap_or(0)
    );

    println!("[self-test] 2/4 Driving AudioEngineKernel offline (Piano + Reverb + High-PDC + Live Bypass)...");
    let config = AudioEngineConfig::default();
    let (mut handle, mut kernel) = create_default_audio_engine(config)?;
    handle.set_velocity_curve(&VelocityCurve::from_preset(VelocityCurvePreset::Soft))?;
    handle.load_smf(Arc::clone(&demo_smf))?;
    handle.set_playing(true)?;

    // Pump variable block sizes (including odd 17 and >512 oversized 768) to verify SubBlockSlicer.
    let block_sizes = [17_usize, 128, 256, 513, 768, 512, 512, 512];
    let mut energy = 0.0_f64;
    let mut wall_us = 0_u64;
    for &n in &block_sizes {
        let mut l = vec![0.0_f32; n];
        let mut r = vec![0.0_f32; n];
        kernel.process_stereo(&mut l, &mut r, wall_us);
        for (&sl, &sr) in l.iter().zip(r.iter()) {
            if !sl.is_finite() || !sr.is_finite() {
                bail!("non-finite audio sample produced during offline smoke test");
            }
            energy += f64::from(sl * sl + sr * sr);
        }
        wall_us += ((n as u64) * 1_000_000) / u64::from(config.sample_rate);
    }
    if energy <= 1e-4 {
        bail!("expected audible piano energy from demo SMF, got {energy}");
    }

    // Insert Simulated High-PDC FX (2048 samples = 42.67 ms > 10 ms) non-destructively into Slot 2.
    let mut high_pdc = Box::new(SimulatedHighPdcFxProcessor::new(DEFAULT_SIMULATED_PDC_SAMPLES));
    high_pdc.prepare(f64::from(config.sample_rate), MAX_PLUGIN_BLOCK_FRAMES)?;
    handle.insert_processor(2, high_pdc, None)?;

    let mut l = vec![0.0_f32; 256];
    let mut r = vec![0.0_f32; 256];
    kernel.process_stereo(&mut l, &mut r, wall_us);
    let snap_warn = handle.telemetry_snapshot();
    if !snap_warn.pdc_warning_active || snap_warn.effective_pdc_samples != DEFAULT_SIMULATED_PDC_SAMPLES
    {
        bail!(
            "expected high-PDC warning active with {} samples, got warn={}, eff={}",
            DEFAULT_SIMULATED_PDC_SAMPLES,
            snap_warn.pdc_warning_active,
            snap_warn.effective_pdc_samples
        );
    }

    // Toggle 1-click Live Low-Latency Bypass -> effective PDC must drop to 0 immediately.
    handle.set_live_bypass_high_pdc(true)?;
    handle.seek_us(demo_smf.duration_us / 3)?;
    handle.set_ab_loop(Some(AbLoopRange::new(
        demo_smf.duration_us / 4,
        demo_smf.duration_us / 2,
        true,
    )?))?;
    kernel.process_stereo(&mut l, &mut r, wall_us + 6_000);
    let snap_bypass = handle.telemetry_snapshot();
    if snap_bypass.effective_pdc_samples != 0 || !snap_bypass.live_bypass_high_pdc {
        bail!(
            "expected effective PDC 0 under Live Bypass, got {}",
            snap_bypass.effective_pdc_samples
        );
    }
    let collected = handle.collect_garbage();
    println!(
        "  -> OK: energy={energy:.3}, raw_pdc={:.1}ms, bypass_eff_pdc={:.1}ms, garbage_dropped={collected}",
        snap_warn.raw_pdc_ms(),
        snap_bypass.effective_pdc_ms()
    );

    println!("[self-test] 3/4 Verifying Falling & Rising projection across Dark / Transparent / ChromaKey...");
    let viewport = Viewport::new(1920.0, 1080.0, 0.20)?;
    let mut smoother = PedalSmoother::default();
    let pedal_val = smoother.update_cc64(127, 0.25);

    let sample_t_us = demo_smf.duration_us / 2;
    let falling_proj = VisualizerProjector::new(
        viewport,
        VisualizerConfig {
            flow_mode: FlowMode::Falling,
            coloring_mode: ColoringMode::Velocity,
            theme_id: ColorThemeId::ObsidianGold,
            background_mode: BackgroundMode::Dark,
            ..VisualizerConfig::default()
        },
    )?;
    let falling_scene = falling_proj.project_smf(&demo_smf.notes, sample_t_us, pedal_val);
    if falling_scene.keys.len() != 88 || falling_scene.note_bars.is_empty() {
        bail!("falling scene missing keys or bars");
    }

    let rising_trans_proj = VisualizerProjector::new(
        viewport,
        VisualizerConfig {
            flow_mode: FlowMode::Rising,
            coloring_mode: ColoringMode::Track,
            theme_id: ColorThemeId::IceCyan,
            background_mode: BackgroundMode::Transparent,
            ..VisualizerConfig::default()
        },
    )?;
    let rising_scene = rising_trans_proj.project_smf(&demo_smf.notes, sample_t_us, pedal_val);
    match rising_scene.background {
        BackgroundVisual::Transparent { horizon_glow, .. }
            if (horizon_glow.rect.height - 88.0).abs() < 1e-3 => {}
        other => bail!("expected Transparent 88px horizon glow, got {other:?}"),
    }

    let chroma_proj = VisualizerProjector::new(
        viewport,
        VisualizerConfig {
            flow_mode: FlowMode::Rising,
            background_mode: BackgroundMode::chroma_green(),
            ..VisualizerConfig::default()
        },
    )?;
    let chroma_scene = chroma_proj.project_smf(&demo_smf.notes, sample_t_us, pedal_val);
    if !chroma_scene.spill_suppressed
        || chroma_scene
            .note_bars
            .iter()
            .any(|b| b.outer_glow_radius_px > 0.0)
    {
        bail!("ChromaKey spill suppression failed to disable outer glow");
    }

    // Verify asymmetric LiveVisualDelayQueue + LiveNoteStateTracker.
    let timing = LiveSyncTiming::new(48_000, 128, 256, 2048, 8_333, 0.0)?;
    let mut delay_q = LiveVisualDelayQueue::default();
    let emit_us = delay_q.push(
        TimestampedMidiEvent::note_on(100_000, 0, 60, 100, 0, EVENT_FLAG_LIVE_INPUT),
        &timing,
    )?;
    let mut ready = Vec::new();
    let drained = delay_q.drain_ready(emit_us, &mut ready);
    let mut tracker = LiveNoteStateTracker::new();
    for ev in ready {
        tracker.apply_event(ev);
    }
    if drained != 1 || tracker.spans().len() != 1 {
        bail!("LiveVisualDelayQueue failed to emit delayed note");
    }
    println!(
        "  -> OK: Falling bars={}, Rising bars={}, ChromaKey spill_suppressed={}, live_emit_us={emit_us}",
        falling_scene.note_bars.len(),
        rising_scene.note_bars.len(),
        chroma_scene.spill_suppressed
    );

    println!("[self-test] 4/4 Verifying Retrospective MIDI capture, WAL recovery & 960 PPQN export...");
    let mut retro = RetrospectiveMidiBuffer::new();
    let live_events = [
        TimestampedMidiEvent::control_change(0, 0, CC_SUSTAIN, 110, 0, EVENT_FLAG_LIVE_INPUT),
        TimestampedMidiEvent::note_on(100_000, 0, 60, 88, 0, EVENT_FLAG_LIVE_INPUT),
        TimestampedMidiEvent::note_on(350_000, 0, 64, 94, 0, EVENT_FLAG_LIVE_INPUT),
        TimestampedMidiEvent::note_off(700_000, 0, 60, 40, 0, EVENT_FLAG_LIVE_INPUT),
        TimestampedMidiEvent::note_off(950_000, 0, 64, 40, 0, EVENT_FLAG_LIVE_INPUT),
        TimestampedMidiEvent::control_change(
            1_050_000,
            0,
            CC_SUSTAIN,
            0,
            0,
            EVENT_FLAG_LIVE_INPUT,
        ),
    ];
    for &ev in &live_events {
        retro.push(ev);
    }

    let exported_bytes = retro
        .export_latest_take_smf_960(DEFAULT_TAKE_SILENCE_GAP_US)?
        .context("retrospective take export unexpectedly returned None")?;
    let reloaded_mem = load_smf_bytes(&exported_bytes)?;
    if reloaded_mem.ppqn != 960 || reloaded_mem.notes.len() != 2 {
        bail!(
            "unexpected retrospective SMF reload: ppqn={}, notes={}",
            reloaded_mem.ppqn,
            reloaded_mem.notes.len()
        );
    }

    // Exercise file write/read + WAL write/recover in temp dir and clean up cleanly.
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp_dir = std::env::temp_dir();
    let tmp_mid = tmp_dir.join(format!("midiseokey_selftest_{stamp}.mid"));
    let tmp_wal = tmp_dir.join(format!("midiseokey_selftest_{stamp}.wal"));

    write_smf_file(&tmp_mid, &exported_bytes)?;
    let reloaded_file = load_smf_file(&tmp_mid)?;
    if reloaded_file.notes.len() != 2 {
        let _ = std::fs::remove_file(&tmp_mid);
        bail!("disk SMF reload mismatch");
    }

    {
        let mut wal = MidiWalWriter::create(&tmp_wal)?;
        wal.append_batch(&live_events)?;
        wal.flush()?;
    }
    let wal_report = recover_wal_file(&tmp_wal)?;
    cleanup_temp(&tmp_mid);
    cleanup_temp(&tmp_wal);

    if wal_report.events.len() != live_events.len() || wal_report.truncated_tail_bytes != 0 {
        bail!(
            "WAL recovery mismatch: recovered={}, expected={}",
            wal_report.events.len(),
            live_events.len()
        );
    }
    println!(
        "  -> OK: Retrospective 960 PPQN SMF ({} bytes, {} notes) + WAL ({} events recovered)",
        exported_bytes.len(),
        reloaded_file.notes.len(),
        wal_report.events.len()
    );
    println!("[self-test] ALL E2E CHECKS PASSED!");
    Ok(())
}

fn cleanup_temp(path: &Path) {
    let _ = std::fs::remove_file(path);
}
