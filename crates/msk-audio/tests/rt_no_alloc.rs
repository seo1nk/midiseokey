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
    AudioEngineConfig, AudioError, RoutingPlan, create_default_audio_engine,
};
use msk_core::{TimestampedMidiEvent, VelocityCurve, VelocityCurvePreset};
use msk_midi::{AbLoopRange, generate_expressive_piano_demo};
use msk_plugin::{RealtimeAudioProcessor, SimulatedHighPdcFxProcessor};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;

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
    handle.set_velocity_curve(&VelocityCurve::from_preset(VelocityCurvePreset::Soft));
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
