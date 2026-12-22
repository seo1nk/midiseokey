//! Zero-allocation real-time audio thread verification (`assert_no_alloc`).
//!
//! Per `docs/architecture.md` §4.3 & §11.2, verifies via a counting `GlobalAlloc` hook that
//! `AudioEngineKernel::process_stereo` and `process_interleaved` perform **0 allocations** and
//! **0 deallocations** on the audio thread across live MIDI input, SMF playback, irregular buffer
//! sizes (`17`, `513`, `2048`), A-B loop wrap-around, Seek, VelocityCurve updates, and
//! non-destructive FX routing / Live Bypass / slot removal!

// Rationale: `GlobalAlloc` is an unsafe trait in Rust std; strictly scoped to this CI test binary.
#![allow(unsafe_code)]

use msk_audio::{
    AudioEngineConfig, AudioError, RackEdit, RoutingPlan, create_default_audio_engine,
};
use msk_core::{TimestampedMidiEvent, VelocityCurve, VelocityCurvePreset};
use msk_midi::{AbLoopRange, generate_expressive_piano_demo};
use msk_plugin::{RealtimeAudioProcessor, SimulatedHighPdcFxProcessor};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;

#[path = "rt_no_alloc/live_load.rs"]
mod live_load;

struct CountingAlloc;

thread_local! {
    static RT_GUARD_DEPTH: Cell<u32> = const { Cell::new(0) };
    static RT_ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
    static RT_DEALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: Delegates directly to `std::alloc::System` while incrementing thread-local counters
// when inside `assert_no_rt_alloc` scope.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        RT_GUARD_DEPTH.with(|d| {
            if d.get() > 0 {
                RT_ALLOC_COUNT.with(|c| c.set(c.get() + 1));
            }
        });
        // SAFETY: Forwards exact layout to `System::alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        RT_GUARD_DEPTH.with(|d| {
            if d.get() > 0 {
                RT_DEALLOC_COUNT.with(|c| c.set(c.get() + 1));
            }
        });
        // SAFETY: Forwards exact pointer & layout to `System::dealloc`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn assert_no_rt_alloc<F: FnOnce()>(label: &str, f: F) {
    RT_ALLOC_COUNT.with(|c| c.set(0));
    RT_DEALLOC_COUNT.with(|c| c.set(0));
    RT_GUARD_DEPTH.with(|d| d.set(d.get() + 1));
    f();
    RT_GUARD_DEPTH.with(|d| d.set(d.get() - 1));
    let allocs = RT_ALLOC_COUNT.with(Cell::get);
    let deallocs = RT_DEALLOC_COUNT.with(Cell::get);
    assert_eq!(
        allocs, 0,
        "real-time audio path `{label}` performed {allocs} heap allocations"
    );
    assert_eq!(
        deallocs, 0,
        "real-time audio path `{label}` performed {deallocs} heap deallocations (drops must go to garbage_tx)"
    );
}

#[test]
fn audio_engine_kernel_performs_zero_allocs_and_zero_deallocs_in_rt_callback()
-> Result<(), AudioError> {
    let cfg = AudioEngineConfig::default();
    let (mut handle, mut kernel) = create_default_audio_engine(cfg)?;

    // Off-RT setup: load demo SMF, A-B loop, extra High-PDC FX slot, and buffers.
    let demo = Arc::new(generate_expressive_piano_demo()?);
    handle.load_smf(demo)?;
    handle.set_ab_loop(Some(AbLoopRange::new(100_000, 140_000, true)?))?;
    handle.set_playing(true)?;

    let mut high_pdc = Box::new(SimulatedHighPdcFxProcessor::new(2048));
    high_pdc.prepare(48_000.0, 512)?;
    handle.insert_processor(2, high_pdc, None)?;

    // Pre-allocate stereo & interleaved host buffers (simulating cpal-owned buffers).
    let mut left_17 = vec![0.0_f32; 17];
    let mut right_17 = vec![0.0_f32; 17];
    let mut left_513 = vec![0.0_f32; 513];
    let mut right_513 = vec![0.0_f32; 513];
    let mut inter_2048 = vec![0.0_f32; 2048 * 2];

    // Push live MIDI, velocity curve change, routing reorder, live-bypass toggle, and seek off-RT.
    handle.set_velocity_curve(&VelocityCurve::from_preset(VelocityCurvePreset::Soft))?;
    handle.push_live_midi(TimestampedMidiEvent::note_on(1_000, 0, 60, 100, 0, 0))?;
    handle.update_routing(RoutingPlan::from_order(&[0, 2, 1])?)?;
    handle.set_live_bypass_high_pdc(true)?;

    // 1. Irregular 17-frame stereo block + command draining + live note + SMF start: 0 alloc / 0 dealloc!
    assert_no_rt_alloc("process_stereo_17_with_commands_and_live_midi", || {
        kernel.process_stereo(&mut left_17, &mut right_17, 10_000);
    });

    // 2. Irregular 513-frame stereo block (> MAX_PLUGIN_BLOCK_FRAMES=512): 0 alloc / 0 dealloc!
    assert_no_rt_alloc("process_stereo_513", || {
        kernel.process_stereo(&mut left_513, &mut right_513, 20_000);
    });

    // 3. Oversized 2048-frame interleaved block spanning multiple A-B loop wraps (42.67 ms per block):
    //    must silence active voices & replay MidiStateChaseIndex state with 0 alloc / 0 dealloc!
    assert_no_rt_alloc("process_interleaved_2048_across_ab_loop", || {
        for i in 0..4_u64 {
            kernel.process_interleaved(&mut inter_2048, 2, 40_000 + i * 42_667);
        }
    });

    // 4. Seek + RemoveSlot executed on RT thread -> retired Box<PluginSlot> & Box<PreparedSeek>
    //    moved to garbage_tx, so STILL 0 alloc AND 0 dealloc on the audio thread!
    handle.seek_us(120_000)?;
    handle.remove_slot(2, None)?;
    assert_no_rt_alloc("seek_and_remove_slot_no_rt_drop", || {
        kernel.process_stereo(&mut left_513, &mut right_513, 300_000);
    });

    // Now drop the retired objects OFF the audio thread.
    let collected = handle.collect_garbage();
    assert!(
        collected >= 2,
        "expected retired slot + seek payload in garbage_rx, got {collected}"
    );
    Ok(())
}

#[test]
fn full_garbage_queue_defers_seek_and_preserves_fifo_without_rt_drop() -> Result<(), AudioError> {
    let (mut handle, mut kernel) = create_default_audio_engine(AudioEngineConfig {
        garbage_capacity: 16,
        ..Default::default()
    })?;
    handle.load_smf(Arc::new(generate_expressive_piano_demo()?))?;
    for i in 1..=17 {
        handle.seek_us(i * 1_000)?;
    }
    handle.remove_slot(1, None)?;
    assert_no_rt_alloc("17 seeks with only 16 retirement slots", || {
        for _ in 0..3 {
            kernel.process_stereo(&mut [0.0; 32], &mut [0.0; 32], 0);
        }
    });
    assert_eq!(handle.telemetry_snapshot().song_position_us, 16_000);
    assert!(kernel.arena().is_slot_occupied(1));
    assert_eq!(handle.collect_garbage(), 16);
    assert_no_rt_alloc("resume deferred seek and slot removal", || {
        kernel.process_stereo(&mut [0.0; 32], &mut [0.0; 32], 0);
    });
    assert_eq!(handle.telemetry_snapshot().song_position_us, 17_000);
    assert!(!kernel.arena().is_slot_occupied(1));
    assert_eq!(handle.collect_garbage(), 2);
    Ok(())
}

#[test]
fn replacing_smf_with_loop_needs_two_retirement_slots_before_pop() -> Result<(), AudioError> {
    let (mut handle, mut kernel) = create_default_audio_engine(AudioEngineConfig {
        garbage_capacity: 16,
        ..Default::default()
    })?;
    let demo = Arc::new(generate_expressive_piano_demo()?);
    handle.load_smf(Arc::clone(&demo))?;
    handle.set_ab_loop(Some(AbLoopRange::new(1_000, 50_000, true)?))?;
    for _ in 0..15 {
        handle.seek_us(25_000)?;
    }
    handle.load_smf(demo)?;
    assert_no_rt_alloc("defer two retirements with one free slot", || {
        kernel.process_stereo(&mut [0.0; 32], &mut [0.0; 32], 0);
    });
    assert_eq!(handle.telemetry_snapshot().song_position_us, 25_000);
    assert_eq!(handle.collect_garbage(), 15);
    assert_no_rt_alloc("retire old song and loop across ring wrap", || {
        kernel.process_stereo(&mut [0.0; 32], &mut [0.0; 32], 0);
    });
    assert_eq!(handle.telemetry_snapshot().song_position_us, 0);
    assert_eq!(handle.collect_garbage(), 2);
    Ok(())
}

#[test]
fn hardware_plays_and_checkpoints_while_visual_consumer_is_stalled()
-> Result<(), Box<dyn std::error::Error>> {
    use msk_midi::{
        HardwareMidiFanout, recording::RecordingWorker, recover_wal_file, stamp_raw_midi_message,
    };
    use std::time::{Duration, Instant};

    let root = tempfile::tempdir()?;
    let dir = root.path().join("wal");
    let (mut worker, _updates) =
        RecordingWorker::start(Some(dir.clone()), root.path().join("mid"))?;
    let (mut handle, mut kernel) = create_default_audio_engine(AudioEngineConfig::default())?;
    let audio = handle.connect_hardware_midi()?;
    let recording = worker.connect(3, 0)?;
    // Leave the one-element drawing ring full. No GPUI or wake handler exists here.
    let (mut callback, _visual) = HardwareMidiFanout::new(audio, recording, 1);
    let pedal = stamp_raw_midi_message(&[0xb2, 64, 127], 1, 3).ok_or("pedal")?;
    let note = stamp_raw_midi_message(&[0x92, 60, 110], 2, 3).ok_or("note")?;
    assert_no_rt_alloc("hardware fanout and full drawing queue", || {
        callback.push(pedal);
        callback.push(note);
    });
    assert_no_rt_alloc("install and consume hardware MIDI", || {
        kernel.process_stereo(&mut [0.; 512], &mut [0.; 512], 10);
    });
    assert!(handle.telemetry_snapshot().peak_left > 0.01);

    // Assert persistence before any UI command, disconnect or shutdown.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(mut files) = std::fs::read_dir(&dir)
            && let Some(Ok(file)) = files.next()
            && let Ok(report) = recover_wal_file(file.path())
            && !report.events.is_empty()
        {
            assert_eq!(report.events, [pedal, note]);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "worker did not checkpoint hardware events"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(worker.event_count(), 2);
    drop(callback);
    worker.disconnect(20)?;
    let mut next = handle.connect_hardware_midi()?;
    assert_no_rt_alloc("release notes and retire old hardware ring", || {
        next(TimestampedMidiEvent::note_on(30, 1, 65, 80, 4, 0));
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 40);
    });
    assert_eq!(handle.collect_garbage(), 1);
    worker.shutdown(50)?;
    worker.completion().recv_blocking()?;
    assert_eq!(worker.event_count(), 4);
    assert_eq!(std::fs::read_dir(dir)?.count(), 0);
    Ok(())
}

#[test]
fn all_hardware_inputs_drain_and_retire_without_rt_allocations() -> Result<(), AudioError> {
    let (mut handle, mut kernel) = create_default_audio_engine(AudioEngineConfig {
        command_capacity: 16,
        ..AudioEngineConfig::default()
    })?;
    handle.check_hardware_capacity(16)?;
    let mut inputs = Vec::new();
    for channel in 0_u8..16 {
        let mut send = handle.connect_hardware_midi_at(usize::from(channel))?;
        send(TimestampedMidiEvent::note_on(1, channel, 60, 100, 1, 0));
        inputs.push(send);
    }
    assert!(matches!(
        handle.check_hardware_capacity(1),
        Err(AudioError::CommandQueueFull)
    ));
    assert_no_rt_alloc("16 hardware receivers", || {
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 2);
    });
    assert_no_rt_alloc("mix 16 held hardware notes", || {
        handle.set_hardware_mix([[0.25, 0.0]; 16]);
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 3);
    });
    drop(inputs);
    let _replacement = handle.connect_hardware_midi_at(15)?;
    assert_no_rt_alloc("hardware disconnect and replacement", || {
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 4);
    });
    Ok(())
}

#[test]
fn hardware_fifo_and_shared_block_recovery_do_not_allocate() -> Result<(), AudioError> {
    let (mut handle, mut kernel) = create_default_audio_engine(AudioEngineConfig {
        live_midi_capacity: 2048,
        ..AudioEngineConfig::default()
    })?;
    let mut a = handle.connect_hardware_midi_at(0)?;
    let mut b = handle.connect_hardware_midi_at(1)?;
    b(TimestampedMidiEvent::note_on(1, 1, 60, 100, 2, 0));
    for cc in [64, 66, 67, 88] {
        a(TimestampedMidiEvent::control_change(1, 0, cc, 127, 1, 0));
    }
    a(TimestampedMidiEvent::pitch_bend(1, 0, 9000, 1, 0));
    a(TimestampedMidiEvent::note_on(1, 0, 60, 100, 1, 0));
    kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 2);
    for burst in [1025, 2049] {
        let before = handle.telemetry_snapshot().event_drop_count;
        assert_no_rt_alloc("overloaded hardware input", || {
            for _ in 0..burst {
                a(TimestampedMidiEvent::control_change(3, 0, 64, 127, 1, 0));
            }
            kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 4);
        });
        assert!(handle.telemetry_snapshot().event_drop_count > before);
    }
    Ok(())
}

#[test]
fn split_routing_and_velocity_prefix_use_no_heap_on_midi_thread() -> Result<(), String> {
    use msk_core::{part::ensure_keyboard, routing::InputLayout};
    let mut layout = InputLayout::default();
    for port in ["a", "b", "c"] {
        ensure_keyboard(&mut layout.parts, port, "Keyboard");
    }
    layout.parts[1].input.device_id = "a".into();
    layout.parts[0].input.key_range = [0, 59];
    layout.parts[1].input.key_range = [60, 127];
    let mut router = layout.router("a")?;
    let mut sent = 0;
    assert_no_rt_alloc("route split keys and pedals", || {
        for event in [
            TimestampedMidiEvent::control_change(0, 0, 88, 82, 1, 1),
            TimestampedMidiEvent::note_on(1, 0, 60, 100, 1, 1),
            TimestampedMidiEvent::control_change(2, 0, 64, 127, 1, 1),
            TimestampedMidiEvent::note_off(3, 0, 60, 50, 1, 1),
        ] {
            router.route(event, |e| {
                std::hint::black_box(e);
                sent += 1;
            });
        }
    });
    assert_eq!(sent, 5);
    Ok(())
}

#[test]
fn monitor_handoffs_and_a_full_master_tap_do_not_allocate_on_callback() -> Result<(), AudioError> {
    let (mut handle, mut kernel) = create_default_audio_engine(AudioEngineConfig::default())?;
    let _unread = handle.take_master_output();
    let mut l = [0.; 513];
    let mut r = [0.; 513];
    // 262,144 frames fit, however long the device buffer is.
    assert_no_rt_alloc("direct PCM tap", || {
        for i in 0..511 {
            kernel.process_stereo(&mut l, &mut r, i * 10_688);
        }
    });
    assert_eq!(handle.monitor_status().dropped_blocks, 0);
    assert_no_rt_alloc("full PCM tap", || {
        kernel.process_stereo(&mut l, &mut r, 511 * 10_688);
    });
    assert_eq!(handle.monitor_status().dropped_blocks, 1);
    let mut part = msk_audio::SlotArena::new(48_000, 10.);
    let mut piano = Box::new(msk_plugin::BuiltInPianoProcessor::new());
    piano.prepare(48_000., 512)?;
    part.insert_slot(0, Box::new(msk_audio::PluginSlot::new(piano)), None)?;
    handle.insert_processor(2, Box::new(SimulatedHighPdcFxProcessor::new(4096)), None)?;
    handle.set_part_instrument(1, Some(part))?;
    assert_no_rt_alloc("add a part in direct", || {
        kernel.process_stereo(&mut l, &mut r, 512 * 10_688);
    });
    let mut reverb = Box::new(msk_plugin::BuiltInReverbProcessor::new());
    reverb.prepare(48_000., 512)?;
    let order = msk_audio::RoutingPlan::from_order(&[0, 1])?;
    handle.edit_part(1, RackEdit::insert(1, reverb, Some(order)))?;
    assert_no_rt_alloc("fade a part's effect in", || {
        kernel.process_stereo(&mut l, &mut r, 512 * 10_688);
    });
    let bypassed = true;
    handle.edit_part(1, RackEdit::Bypass { slot_id: 1, bypassed })?;
    handle.edit_part(1, RackEdit::Reorder(order))?;
    assert_no_rt_alloc("fade a part's effect out", || {
        kernel.process_stereo(&mut l, &mut r, 512 * 10_688);
    });
    handle.edit_part(1, RackEdit::Remove { slot_id: 1 })?;
    assert_no_rt_alloc("remove a part's effect", || {
        kernel.process_stereo(&mut l, &mut r, 512 * 10_688);
    });
    let mut to: [u8; 16] = std::array::from_fn(|i| i as u8);
    to.swap(1, 2);
    handle.move_part_instruments(to)?;
    assert_no_rt_alloc("render a moved part in direct", || {
        kernel.process_stereo(&mut l, &mut r, 512 * 10_688 + 1);
    });
    handle.set_split_monitor(true, 0.9)?;
    handle.push_live_midi(TimestampedMidiEvent::note_on(5_480_000, 0, 60, 100, 0, 0))?;
    assert_no_rt_alloc("enter split and submit variable blocks", || {
        kernel.process_stereo(&mut l, &mut r, 5_480_000);
    });
    assert!(handle.monitor_status().split);
    handle.set_monitor_volume(0.5)?;
    handle.panic()?;
    assert_no_rt_alloc("split volume and panic", || {
        kernel.process_stereo(&mut l, &mut r, 5_491_000);
    });
    handle.set_split_monitor(false, 0.9)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut now = 5_502_000;
    while handle.monitor_status().pending {
        assert_no_rt_alloc("return to direct", || {
            kernel.process_stereo(&mut l, &mut r, now);
        });
        now += 10_688;
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(!handle.monitor_status().split);
    handle.set_part_instrument(2, None)?;
    assert_no_rt_alloc("remove a part in direct", || {
        kernel.process_stereo(&mut l, &mut r, now);
    });
    // Two part changes, a part's effect and the retired monitor.
    assert_eq!(handle.collect_garbage(), 4);
    Ok(())
}

#[test]
fn listening_to_an_export_does_not_allocate_on_callback() -> Result<(), Box<dyn std::error::Error>> {
    use msk_audio::{ExportOutput, ExportRequest, PreparedSmfPlayback, WavFormat};
    use std::time::{Duration, Instant};
    let (mut handle, mut kernel) = create_default_audio_engine(AudioEngineConfig::default())?;
    let (mut l, mut r) = ([0.; 512], [0.; 512]);
    handle.set_split_monitor(true, 0.9)?;
    kernel.process_stereo(&mut l, &mut r, 0);
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("song.wav");
    let export = handle.export(
        ExportRequest {
            unfinished: msk_audio::unfinished_export(&path),
            path,
            output: ExportOutput::Wav(WavFormat::Pcm24),
            song: PreparedSmfPlayback::from_smf(Arc::new(generate_expressive_piano_demo()?)),
            velocity: VelocityCurve::from_preset(VelocityCurvePreset::Linear),
            real_time: true,
            listen: true,
        },
        |_| {},
    )?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut loud = 0;
    let mut quiet = 0;
    while loud == 0 || quiet < 5 {
        assert!(Instant::now() < deadline, "{loud} {quiet}");
        assert_no_rt_alloc("mix the export into the output", || {
            kernel.process_stereo(&mut l, &mut r, 0);
        });
        if l.iter().any(|s| *s != 0.) {
            loud += 1;
            export.listen(false);
        } else if loud > 0 {
            quiet += 1;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(export);
    Ok(())
}
