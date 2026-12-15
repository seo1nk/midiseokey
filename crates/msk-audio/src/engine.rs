//! Real-time audio engine (`AudioEngineKernel`), UI handle (`AudioEngineHandle`),
//! and low-latency `cpal` output stream (`CpalAudioStream`).
//!
//! Supports both:
//! - Live low-latency hardware output via `cpal` (+ macOS CoreAudio hardware latency query)
//! - Deterministic headless offline processing via [`AudioEngineKernel::process_stereo`] /
//!   [`AudioEngineKernel::process_interleaved`] for automated testing and `assert_no_alloc` CI checks.

use crate::arena::{DEFAULT_PDC_WARNING_THRESHOLD_MS, PluginSlot, RoutingPlan, SlotArena};
use crate::command::{AudioCommand, AudioGarbage};
use crate::denormal::ScopedDenormalGuard;
use crate::error::AudioError;
use crate::latency::{HardwareLatencyInfo, query_default_output_latency};
use crate::scheduler::{
    PreparedAbLoop, PreparedSeek, PreparedSmfPlayback, SampleAccurateScheduler,
};
use crate::slicer::SubBlockSlicer;
use crate::telemetry::{AudioClockDll, AudioTelemetry, AudioTelemetrySnapshot};
use crate::velocity_bridge::{
    VelocityCurveConsumer, VelocityCurvePublisher, create_velocity_curve_bridge,
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, SampleFormat, Stream, StreamConfig, SupportedBufferSize};
use msk_core::{TimestampedMidiEvent, VelocityCurve, VelocityCurvePreset};
use msk_midi::{AbLoopRange, LoadedSmf, MonotonicClock};
use msk_plugin::{
    BuiltInPianoProcessor, BuiltInReverbProcessor, MAX_PLUGIN_BLOCK_FRAMES,
    ProcessTransportContext, RealtimeAudioProcessor, SampleAccurateEvent,
};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::Arc;

/// Default capacity of the UI -> Audio lock-free command queue.
pub const DEFAULT_COMMAND_QUEUE_CAPACITY: usize = 256;
/// Default capacity of the MIDI -> Audio lock-free live event queue.
pub const DEFAULT_LIVE_MIDI_QUEUE_CAPACITY: usize = 2048;
/// Default capacity of the Audio -> GC lock-free retired-object queue.
pub const DEFAULT_GARBAGE_QUEUE_CAPACITY: usize = 256;
/// Pre-allocated capacity of the per-block merged event buffer on the audio thread.
const BLOCK_EVENT_SCRATCH_CAPACITY: usize = 1024;
/// Pre-allocated stereo callback scratch capacity (supports variable host callbacks up to 8192 frames).
const INTERLEAVED_SCRATCH_CAPACITY: usize = 8192;

/// Configuration parameters for constructing an [`AudioEngineKernel`] / [`AudioEngineHandle`] pair.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioEngineConfig {
    /// Nominal sample rate in Hz (e.g., `48_000`).
    pub sample_rate: u32,
    /// Nominal host buffer size in frames (e.g., `128`).
    pub buffer_frames: u32,
    /// Hard upper bound per plugin sub-block (`1..=MAX_PLUGIN_BLOCK_FRAMES`).
    pub max_block_frames: usize,
    /// High-PDC warning threshold in milliseconds (default `10.0`).
    pub pdc_warning_threshold_ms: f32,
    /// Capacity of the `AudioCommand` SPSC queue.
    pub command_capacity: usize,
    /// Capacity of the live MIDI `TimestampedMidiEvent` SPSC queue.
    pub live_midi_capacity: usize,
    /// Capacity of the `AudioGarbage` SPSC disposal queue.
    pub garbage_capacity: usize,
}

impl Default for AudioEngineConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            buffer_frames: 128,
            max_block_frames: MAX_PLUGIN_BLOCK_FRAMES,
            pdc_warning_threshold_ms: DEFAULT_PDC_WARNING_THRESHOLD_MS,
            command_capacity: DEFAULT_COMMAND_QUEUE_CAPACITY,
            live_midi_capacity: DEFAULT_LIVE_MIDI_QUEUE_CAPACITY,
            garbage_capacity: DEFAULT_GARBAGE_QUEUE_CAPACITY,
        }
    }
}

/// Information about an available `cpal` audio output device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioOutputDeviceInfo {
    /// Device display name.
    pub name: String,
    /// Whether this device is the OS default output device.
    pub is_default: bool,
    /// Default sample rate reported by the device.
    pub default_sample_rate: u32,
    /// Default output channel count reported by the device.
    pub default_channels: u16,
}

/// Non-RT UI / controller handle communicating lock-free with [`AudioEngineKernel`].
pub struct AudioEngineHandle {
    command_tx: Producer<AudioCommand>,
    live_midi_tx: Producer<TimestampedMidiEvent>,
    garbage_rx: Consumer<AudioGarbage>,
    velocity_pub: VelocityCurvePublisher,
    telemetry: Arc<AudioTelemetry>,
    current_smf: Option<PreparedSmfPlayback>,
}

impl AudioEngineHandle {
    /// Returns a shared handle to atomic [`AudioTelemetry`].
    #[inline]
    #[must_use]
    pub fn telemetry(&self) -> Arc<AudioTelemetry> {
        Arc::clone(&self.telemetry)
    }

    /// Reads an atomic snapshot of current engine telemetry (clock, song time, PDC, peaks).
    #[inline]
    #[must_use]
    pub fn telemetry_snapshot(&self) -> AudioTelemetrySnapshot {
        self.telemetry.snapshot()
    }

    /// Pushes a live hardware MIDI event directly to the audio thread (`sample_offset = 0` immediate play).
    #[inline]
    pub fn push_live_midi(&mut self, event: TimestampedMidiEvent) -> Result<(), AudioError> {
        self.live_midi_tx
            .push(event)
            .map_err(|_| AudioError::LiveMidiQueueFull)
    }

    /// Publishes an updated continuous [`VelocityCurve`] immediately via `TripleBuffer`.
    #[inline]
    pub fn set_velocity_curve(&mut self, curve: &VelocityCurve) {
        self.velocity_pub.publish(curve);
    }

    /// Sends a raw [`AudioCommand`] over the lock-free SPSC command ring.
    pub fn send_command(&mut self, cmd: AudioCommand) -> Result<(), AudioError> {
        self.command_tx
            .push(cmd)
            .map_err(|_| AudioError::CommandQueueFull)
    }

    /// Non-destructively inserts a prepared processor into `slot_id` (`0..MAX_SLOTS`).
    pub fn insert_processor(
        &mut self,
        slot_id: usize,
        processor: Box<dyn RealtimeAudioProcessor>,
        new_routing: Option<RoutingPlan>,
    ) -> Result<(), AudioError> {
        self.send_command(AudioCommand::InsertSlot {
            slot_id,
            slot: Box::new(PluginSlot::new(processor)),
            new_routing,
        })
    }

    /// Removes `slot_id` from the arena; its retired instance will be collected via [`Self::collect_garbage`].
    pub fn remove_slot(
        &mut self,
        slot_id: usize,
        new_routing: Option<RoutingPlan>,
    ) -> Result<(), AudioError> {
        self.send_command(AudioCommand::RemoveSlot {
            slot_id,
            new_routing,
        })
    }

    /// Atomically updates only the O(1) [`RoutingPlan`] without reloading any slot.
    pub fn update_routing(&mut self, plan: RoutingPlan) -> Result<(), AudioError> {
        self.send_command(AudioCommand::UpdateRouting(plan))
    }

    /// Sets individual bypass on `slot_id`.
    pub fn set_slot_bypass(&mut self, slot_id: usize, bypassed: bool) -> Result<(), AudioError> {
        self.send_command(AudioCommand::SetSlotBypass { slot_id, bypassed })
    }

    /// Enables or disables Live Low-Latency FX Bypass.
    pub fn set_live_bypass_high_pdc(&mut self, enabled: bool) -> Result<(), AudioError> {
        self.send_command(AudioCommand::SetLiveBypassHighPdc(enabled))
    }

    /// Updates the high-PDC warning threshold in milliseconds.
    pub fn set_pdc_warning_threshold_ms(&mut self, threshold_ms: f32) -> Result<(), AudioError> {
        self.send_command(AudioCommand::SetPdcWarningThresholdMs(threshold_ms))
    }

    /// Loads an SMF into the scheduler (building [`msk_midi::MidiStateChaseIndex`] off-RT).
    pub fn load_smf(&mut self, smf: Arc<LoadedSmf>) -> Result<(), AudioError> {
        let prepared = PreparedSmfPlayback::from_smf(smf);
        self.current_smf = Some(prepared.clone());
        self.send_command(AudioCommand::LoadSmf(Box::new(prepared)))
    }

    /// Starts or pauses SMF playback.
    pub fn set_playing(&mut self, playing: bool) -> Result<(), AudioError> {
        self.send_command(AudioCommand::SetPlaying(playing))
    }

    /// Sets SMF playback speed (`0.25..=2.0`).
    pub fn set_playback_speed(&mut self, speed: f64) -> Result<(), AudioError> {
        self.send_command(AudioCommand::SetPlaybackSpeed(speed))
    }

    /// Performs a click-free Seek to `target_us` using `MidiStateChaseIndex` prepared off-RT.
    pub fn seek_us(&mut self, target_us: u64) -> Result<(), AudioError> {
        let Some(ref pb) = self.current_smf else {
            return Ok(());
        };
        let prepared = PreparedSeek::compute(pb, target_us);
        self.send_command(AudioCommand::Seek(Box::new(prepared)))
    }

    /// Configures or clears an A-B loop with pre-computed `MidiStateChaseIndex` loop-start state.
    pub fn set_ab_loop(&mut self, range: Option<AbLoopRange>) -> Result<(), AudioError> {
        let payload = match (range, self.current_smf.as_ref()) {
            (Some(r), Some(pb)) => Some(Box::new(PreparedAbLoop::compute(pb, r))),
            _ => None,
        };
        self.send_command(AudioCommand::SetAbLoop(payload))
    }

    /// Triggers emergency Panic (hard `reset()` on every plugin slot).
    pub fn panic(&mut self) -> Result<(), AudioError> {
        self.send_command(AudioCommand::Panic)
    }

    /// Drains and drops all retired objects sent back from the audio thread (`garbage_rx`).
    ///
    /// Call periodically on the UI or background I/O thread so retired slots are freed off-RT.
    pub fn collect_garbage(&mut self) -> usize {
        let mut dropped = 0_usize;
        while let Ok(item) = self.garbage_rx.pop() {
            drop(item);
            dropped += 1;
        }
        dropped
    }
}

/// Real-time audio thread processing kernel.
///
/// Strictly lock-free and zero-allocation inside [`Self::process_stereo`] and
/// [`Self::process_interleaved`] once constructed.
pub struct AudioEngineKernel {
    sample_rate: u32,
    arena: SlotArena,
    slicer: SubBlockSlicer,
    scheduler: SampleAccurateScheduler,
    command_rx: Consumer<AudioCommand>,
    live_midi_rx: Consumer<TimestampedMidiEvent>,
    garbage_tx: Producer<AudioGarbage>,
    velocity_cons: VelocityCurveConsumer,
    telemetry: Arc<AudioTelemetry>,
    clock_dll: AudioClockDll,
    total_frames_processed: u64,
    /// Pre-allocated per-block event buffer (never resized on RT thread).
    event_scratch: Vec<SampleAccurateEvent>,
    /// Pre-allocated deinterleaved stereo scratch for `cpal` interleaved callbacks.
    interleaved_left: Vec<f32>,
    interleaved_right: Vec<f32>,
}

impl AudioEngineKernel {
    /// Returns a shared handle to the engine's atomic [`AudioTelemetry`].
    #[inline]
    #[must_use]
    pub fn telemetry(&self) -> Arc<AudioTelemetry> {
        Arc::clone(&self.telemetry)
    }

    /// Returns the active sample rate in Hz.
    #[inline]
    #[must_use]
    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Returns a direct reference to the internal [`SlotArena`] (for offline inspection/tests).
    #[inline]
    #[must_use]
    pub const fn arena(&self) -> &SlotArena {
        &self.arena
    }

    /// Processes a stereo non-interleaved audio block `(left, right)` of **any** length
    /// (including odd or oversized host buffers such as `17`, `513`, `2048` frames).
    ///
    /// Guarantees:
    /// - Enters [`ScopedDenormalGuard`] (FTZ/DAZ / FPCR.FZ) for the full callback duration.
    /// - Drains pending commands & live MIDI events lock-free with zero heap allocation.
    /// - Slices into sub-blocks `<= MAX_PLUGIN_BLOCK_FRAMES (512)` with exact `sample_offset` remapping.
    /// - Updates atomic [`AudioTelemetry`] (cumulative frames, song time, DLL anchor, PDC, peaks).
    pub fn process_stereo(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        callback_monotonic_us: u64,
    ) {
        let _denormal_guard = ScopedDenormalGuard::new();

        let total_frames = left.len().min(right.len());
        self.event_scratch.clear();

        // 1. Drain lock-free control commands (zero-alloc; retired items move to garbage_tx).
        self.drain_commands();

        // 2. Pull latest continuous VelocityCurve snapshot from TripleBuffer (wait-free).
        let velocity_curve = *self.velocity_cons.latest();

        // 3. Drain live MIDI events immediately at sample_offset = 0 (zero artificial delay!).
        while let Ok(live_ev) = self.live_midi_rx.pop() {
            self.scheduler
                .push_live_event(live_ev, &velocity_curve, &mut self.event_scratch);
        }

        if total_frames == 0 {
            return;
        }

        // 4. Advance sample-accurate SMF timeline across the entire host block.
        self.scheduler.advance_smf_block(
            total_frames,
            self.sample_rate,
            &velocity_curve,
            &mut self.event_scratch,
        );

        let base_continuous = self.total_frames_processed as i64;
        let base_project_samples = (((self.scheduler.song_position_us() as f64)
            * f64::from(self.sample_rate))
            / 1_000_000.0)
            .round() as i64;
        let transport_base = ProcessTransportContext {
            sample_rate: f64::from(self.sample_rate),
            tempo_bpm: self.scheduler.current_tempo_bpm(),
            is_playing: self.scheduler.is_playing(),
            project_time_samples: base_project_samples,
            continuous_time_samples: base_continuous,
            time_sig_numerator: 4,
            time_sig_denominator: 4,
        };

        // 5. Slice arbitrary host buffer length into <= MAX_PLUGIN_BLOCK_FRAMES sub-blocks.
        let arena = &mut self.arena;
        self.slicer.slice_process(
            &mut left[..total_frames],
            &mut right[..total_frames],
            &self.event_scratch,
            |sub_start, sub_l, sub_r, sub_events| {
                let sub_transport = transport_base.advanced(sub_start);
                arena.process_subblock(sub_l, sub_r, sub_events, &sub_transport);
            },
        );

        // 6. Compute stereo peak levels and publish atomic telemetry.
        let mut peak_l = 0.0_f32;
        let mut peak_r = 0.0_f32;
        for (&sl, &sr) in left[..total_frames]
            .iter()
            .zip(right[..total_frames].iter())
        {
            let al = sl.abs();
            let ar = sr.abs();
            if al > peak_l {
                peak_l = al;
            }
            if ar > peak_r {
                peak_r = ar;
            }
        }

        self.total_frames_processed = self
            .total_frames_processed
            .saturating_add(total_frames as u64);
        let anchor_us =
            self.clock_dll
                .update(callback_monotonic_us, total_frames, self.sample_rate);
        self.telemetry.publish_block(
            self.total_frames_processed,
            self.scheduler.song_position_us(),
            anchor_us,
            self.scheduler.is_playing(),
            peak_l,
            peak_r,
        );
    }

    /// Processes an interleaved host audio output buffer (`channels >= 1`, e.g. stereo `2`)
    /// directly inside a `cpal` callback with zero heap allocation.
    pub fn process_interleaved(
        &mut self,
        output: &mut [f32],
        channels: usize,
        callback_monotonic_us: u64,
    ) {
        if channels == 0 || output.is_empty() {
            return;
        }
        let total_frames = output.len() / channels;
        if total_frames == 0 {
            return;
        }

        // Process in chunks bounded by our pre-allocated stereo scratch so even huge host
        // callbacks (> 8192 frames) NEVER allocate on the audio thread!
        let max_chunk = self
            .interleaved_left
            .len()
            .min(self.interleaved_right.len());
        let mut frame_offset = 0_usize;

        while frame_offset < total_frames {
            let chunk_frames = (total_frames - frame_offset).min(max_chunk);
            // Borrow scratch safely by splitting through an internal helper.
            self.process_interleaved_chunk(
                &mut output[(frame_offset * channels)..((frame_offset + chunk_frames) * channels)],
                channels,
                chunk_frames,
                callback_monotonic_us,
            );
            frame_offset += chunk_frames;
        }
    }

    fn process_interleaved_chunk(
        &mut self,
        chunk_out: &mut [f32],
        channels: usize,
        chunk_frames: usize,
        callback_monotonic_us: u64,
    ) {
        // Temporarily take scratch Vecs (zero allocation: moves 24-byte Vec header only)
        // so `process_stereo` can borrow `&mut self` cleanly.
        let mut left = core::mem::take(&mut self.interleaved_left);
        let mut right = core::mem::take(&mut self.interleaved_right);

        self.process_stereo(
            &mut left[..chunk_frames],
            &mut right[..chunk_frames],
            callback_monotonic_us,
        );

        for f in 0..chunk_frames {
            let base = f * channels;
            let sl = left[f];
            let sr = right[f];
            if channels == 1 {
                chunk_out[base] = 0.5 * (sl + sr);
            } else {
                chunk_out[base] = sl;
                chunk_out[base + 1] = sr;
                for extra in 2..channels {
                    chunk_out[base + extra] = 0.0;
                }
            }
        }

        self.interleaved_left = left;
        self.interleaved_right = right;
    }

    fn push_garbage(&mut self, item: AudioGarbage) {
        if self.garbage_tx.push(item).is_err() {
            self.telemetry.record_overflow(1);
        }
    }

    fn publish_arena_pdc(&self) {
        let pdc = self.arena.pdc_status();
        self.telemetry.publish_pdc(
            pdc.raw_total_pdc_samples,
            pdc.effective_pdc_samples,
            pdc.warning_active,
            pdc.live_bypass_active,
        );
    }

    fn drain_commands(&mut self) {
        let mut pdc_dirty = false;
        while let Ok(cmd) = self.command_rx.pop() {
            match cmd {
                AudioCommand::InsertSlot {
                    slot_id,
                    slot,
                    new_routing,
                } => {
                    if let Ok(Some(retired)) = self.arena.insert_slot(slot_id, slot, new_routing) {
                        self.push_garbage(AudioGarbage::Slot(retired));
                    }
                    pdc_dirty = true;
                }
                AudioCommand::RemoveSlot {
                    slot_id,
                    new_routing,
                } => {
                    if let Ok(Some(retired)) = self.arena.remove_slot(slot_id, new_routing) {
                        self.push_garbage(AudioGarbage::Slot(retired));
                    }
                    pdc_dirty = true;
                }
                AudioCommand::UpdateRouting(plan) => {
                    self.arena.update_routing(plan);
                    pdc_dirty = true;
                }
                AudioCommand::SetSlotBypass { slot_id, bypassed } => {
                    self.arena.set_slot_bypass(slot_id, bypassed);
                    pdc_dirty = true;
                }
                AudioCommand::SetLiveBypassHighPdc(enabled) => {
                    self.arena.set_live_bypass_high_pdc(enabled);
                    pdc_dirty = true;
                }
                AudioCommand::SetPdcWarningThresholdMs(threshold_ms) => {
                    self.arena.set_pdc_warning_threshold_ms(threshold_ms);
                    pdc_dirty = true;
                }
                AudioCommand::RefreshSlotLatency { slot_id } => {
                    self.arena.refresh_slot_latency(slot_id);
                    pdc_dirty = true;
                }
                AudioCommand::SetSlotParameter {
                    slot_id,
                    param_id,
                    normalized_value,
                } => {
                    self.arena
                        .set_slot_parameter(slot_id, param_id, normalized_value);
                }
                AudioCommand::LoadSmf(smf) => {
                    let (old_smf, old_ab) = self.scheduler.load_smf(smf);
                    if let Some(s) = old_smf {
                        self.push_garbage(AudioGarbage::Smf(s));
                    }
                    if let Some(ab) = old_ab {
                        self.push_garbage(AudioGarbage::AbLoop(ab));
                    }
                }
                AudioCommand::SetPlaying(playing) => {
                    self.scheduler
                        .set_playing(playing, &mut self.event_scratch);
                }
                AudioCommand::SetPlaybackSpeed(speed) => {
                    let _ = self.scheduler.set_playback_speed(speed);
                }
                AudioCommand::Seek(seek) => {
                    self.scheduler
                        .apply_prepared_seek(&seek, &mut self.event_scratch);
                    self.push_garbage(AudioGarbage::Seek(seek));
                }
                AudioCommand::SetAbLoop(ab) => {
                    if let Some(old_ab) = self.scheduler.set_ab_loop(ab) {
                        self.push_garbage(AudioGarbage::AbLoop(old_ab));
                    }
                }
                AudioCommand::Panic => {
                    self.scheduler.reset_panic();
                    self.arena.reset_all();
                }
            }
        }
        if pdc_dirty {
            self.publish_arena_pdc();
        }
    }
}

/// Constructs an empty [`AudioEngineHandle`] + [`AudioEngineKernel`] pair ready for headless
/// execution or `cpal` stream attachment.
pub fn create_audio_engine(
    config: AudioEngineConfig,
) -> Result<(AudioEngineHandle, AudioEngineKernel), AudioError> {
    if config.sample_rate == 0 {
        return Err(AudioError::InvalidSampleRate {
            sample_rate: config.sample_rate,
        });
    }
    let slicer = SubBlockSlicer::new(config.max_block_frames)?;
    let (command_tx, command_rx) = RingBuffer::new(config.command_capacity.max(16));
    let (live_midi_tx, live_midi_rx) = RingBuffer::new(config.live_midi_capacity.max(64));
    let (garbage_tx, garbage_rx) = RingBuffer::new(config.garbage_capacity.max(16));
    let (velocity_pub, velocity_cons) =
        create_velocity_curve_bridge(&VelocityCurve::from_preset(VelocityCurvePreset::Linear));
    let telemetry = Arc::new(AudioTelemetry::new(
        config.sample_rate,
        config.buffer_frames,
    ));

    let handle = AudioEngineHandle {
        command_tx,
        live_midi_tx,
        garbage_rx,
        velocity_pub,
        telemetry: Arc::clone(&telemetry),
        current_smf: None,
    };

    let kernel = AudioEngineKernel {
        sample_rate: config.sample_rate,
        arena: SlotArena::new(config.sample_rate, config.pdc_warning_threshold_ms),
        slicer,
        scheduler: SampleAccurateScheduler::new(),
        command_rx,
        live_midi_rx,
        garbage_tx,
        velocity_cons,
        telemetry,
        clock_dll: AudioClockDll::default(),
        total_frames_processed: 0,
        event_scratch: Vec::with_capacity(BLOCK_EVENT_SCRATCH_CAPACITY),
        interleaved_left: vec![0.0_f32; INTERLEAVED_SCRATCH_CAPACITY],
        interleaved_right: vec![0.0_f32; INTERLEAVED_SCRATCH_CAPACITY],
    };

    Ok((handle, kernel))
}

/// Constructs an [`AudioEngineHandle`] + [`AudioEngineKernel`] pre-loaded with
/// [`BuiltInPianoProcessor`] in Slot 0 and [`BuiltInReverbProcessor`] in Slot 1 for immediate
/// out-of-the-box musical playback.
pub fn create_default_audio_engine(
    config: AudioEngineConfig,
) -> Result<(AudioEngineHandle, AudioEngineKernel), AudioError> {
    let (handle, mut kernel) = create_audio_engine(config)?;

    let mut piano = Box::new(BuiltInPianoProcessor::new());
    piano.prepare(f64::from(config.sample_rate), config.max_block_frames)?;
    let _ = kernel
        .arena
        .insert_slot(0, Box::new(PluginSlot::new(piano)), None)?;

    let mut reverb = Box::new(BuiltInReverbProcessor::new());
    reverb.prepare(f64::from(config.sample_rate), config.max_block_frames)?;
    let _ = kernel
        .arena
        .insert_slot(1, Box::new(PluginSlot::new(reverb)), None)?;

    kernel.publish_arena_pdc();
    Ok((handle, kernel))
}

/// Enumerates available `cpal` audio output devices on the current host.
pub fn list_output_devices() -> Result<Vec<AudioOutputDeviceInfo>, AudioError> {
    let host = cpal::default_host();
    let default_name = host
        .default_output_device()
        .and_then(|d| d.name().ok());
    let devices = host
        .output_devices()
        .map_err(|e| AudioError::Stream(e.to_string()))?;

    let mut out = Vec::new();
    for dev in devices {
        let name = dev.name().unwrap_or_else(|_| "Unknown Audio Device".to_owned());
        let (default_sample_rate, default_channels) = dev
            .default_output_config()
            .map(|c| (c.sample_rate().0, c.channels()))
            .unwrap_or((48_000, 2));
        let is_default = default_name.as_deref() == Some(name.as_str());
        out.push(AudioOutputDeviceInfo {
            name,
            is_default,
            default_sample_rate,
            default_channels,
        });
    }
    Ok(out)
}

/// Active low-latency `cpal` hardware audio output stream owning the real-time [`AudioEngineKernel`].
pub struct CpalAudioStream {
    _stream: Stream,
    /// Actual device name opened.
    pub device_name: String,
    /// Actual sample rate negotiated with the hardware device.
    pub sample_rate: u32,
    /// Actual output channel count.
    pub channels: u16,
    /// Configured buffer size in frames (`0` if OS default).
    pub buffer_frames: u32,
    /// Queried OS hardware / driver output latency (macOS CoreAudio).
    pub hardware_latency: HardwareLatencyInfo,
}

impl CpalAudioStream {
    /// Opens and starts a low-latency `cpal` output stream on the default (or named) device,
    /// querying macOS CoreAudio hardware output latency and publishing it to `AudioTelemetry`.
    pub fn start(
        mut kernel: AudioEngineKernel,
        device_name_filter: Option<&str>,
        preferred_buffer_frames: Option<u32>,
        clock: MonotonicClock,
    ) -> Result<Self, AudioError> {
        let host = cpal::default_host();
        let device = if let Some(target_name) = device_name_filter {
            let mut found = None;
            let devices = host
                .output_devices()
                .map_err(|e| AudioError::Stream(e.to_string()))?;
            for d in devices {
                if d.name().ok().as_deref() == Some(target_name) {
                    found = Some(d);
                    break;
                }
            }
            found.ok_or_else(|| AudioError::OutputDeviceNotFound {
                name: target_name.to_owned(),
            })?
        } else {
            host.default_output_device()
                .ok_or(AudioError::NoOutputDevice)?
        };

        let device_name = device
            .name()
            .unwrap_or_else(|_| "Default Output".to_owned());
        let default_cfg = device
            .default_output_config()
            .map_err(|e| AudioError::Stream(e.to_string()))?;

        let sample_format = default_cfg.sample_format();
        let channels = default_cfg.channels();
        let sample_rate = default_cfg.sample_rate().0;

        let mut stream_cfg: StreamConfig = default_cfg.into();
        let requested_frames = preferred_buffer_frames.unwrap_or(128);
        let negotiated_frames = select_supported_buffer_size(&device, requested_frames);
        stream_cfg.buffer_size = negotiated_frames.map_or(BufferSize::Default, BufferSize::Fixed);
        let effective_buffer_frames = negotiated_frames.unwrap_or(requested_frames);

        // Query platform driver hardware latency (macOS CoreAudio DeviceLatency + SafetyOffset + StreamLatency).
        let hardware_latency = query_default_output_latency().unwrap_or_default();
        kernel.sample_rate = sample_rate;
        kernel.telemetry.set_stream_info(
            sample_rate,
            effective_buffer_frames,
            hardware_latency.total_driver_out_frames,
        );

        let build_result = match sample_format {
            SampleFormat::F32 => build_stream_for_format::<f32>(&device, &stream_cfg, kernel, clock),
            SampleFormat::I16 => build_stream_for_format::<i16>(&device, &stream_cfg, kernel, clock),
            SampleFormat::U16 => build_stream_for_format::<u16>(&device, &stream_cfg, kernel, clock),
            other => {
                return Err(AudioError::Stream(format!(
                    "unsupported output sample format: {other:?}"
                )));
            }
        };

        let stream = build_result?;
        stream
            .play()
            .map_err(|e| AudioError::Stream(e.to_string()))?;

        Ok(Self {
            _stream: stream,
            device_name,
            sample_rate,
            channels,
            buffer_frames: effective_buffer_frames,
            hardware_latency,
        })
    }
}

fn select_supported_buffer_size(device: &cpal::Device, requested: u32) -> Option<u32> {
    let Ok(cfg) = device.default_output_config() else {
        return None;
    };
    match *cfg.buffer_size() {
        SupportedBufferSize::Range { min, max } => Some(requested.clamp(min, max)),
        SupportedBufferSize::Unknown => None,
    }
}

fn build_stream_for_format<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut kernel: AudioEngineKernel,
    clock: MonotonicClock,
) -> Result<Stream, AudioError>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    let channels = usize::from(config.channels);
    // Pre-allocate an f32 conversion buffer so the audio callback performs zero heap allocations.
    let mut f32_scratch = vec![0.0_f32; INTERLEAVED_SCRATCH_CAPACITY * channels.max(2)];
    let telemetry_err = kernel.telemetry();

    let err_fn = move |_err: cpal::StreamError| {
        telemetry_err.record_overflow(1);
    };

    device
        .build_output_stream(
            config,
            move |data: &mut [T], _info: &cpal::OutputCallbackInfo| {
                let now_us = clock.now_us();
                let n = data.len();
                let chunk_cap = f32_scratch.len().max(channels);
                let mut offset = 0_usize;
                while offset < n {
                    let take = (n - offset).min(chunk_cap);
                    let aligned = (take / channels) * channels;
                    if aligned == 0 {
                        break;
                    }
                    kernel.process_interleaved(&mut f32_scratch[..aligned], channels, now_us);
                    for i in 0..aligned {
                        data[offset + i] = T::from_sample(f32_scratch[i]);
                    }
                    offset += aligned;
                }
            },
            err_fn,
            None,
        )
        .map_err(|e| AudioError::Stream(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use msk_core::VelocityCurvePreset;
    use msk_midi::generate_expressive_piano_demo;
    use msk_plugin::SimulatedHighPdcFxProcessor;

    #[test]
    fn headless_engine_plays_live_notes_smf_demo_and_switches_velocity_curves_and_live_pdc_bypass()
    -> Result<(), AudioError> {
        let cfg = AudioEngineConfig::default();
        let (mut handle, mut kernel) = create_default_audio_engine(cfg)?;

        // 1. Live note on soft vs hard curve via TripleBuffer.
        handle.set_velocity_curve(&VelocityCurve::from_preset(VelocityCurvePreset::Hard));
        handle.push_live_midi(TimestampedMidiEvent::note_on(1_000, 0, 60, 64, 0, 0))?;
        let mut hard_l = vec![0.0_f32; 513]; // deliberately odd > 512 buffer!
        let mut hard_r = vec![0.0_f32; 513];
        kernel.process_stereo(&mut hard_l, &mut hard_r, 1_000);
        let hard_peak = handle.telemetry_snapshot().peak_left;
        assert!(hard_peak > 0.01);

        // Reset and play same velocity 64 with Soft curve -> must be noticeably louder!
        handle.panic()?;
        let mut z_l = vec![0.0_f32; 64];
        let mut z_r = vec![0.0_f32; 64];
        kernel.process_stereo(&mut z_l, &mut z_r, 2_000);

        handle.set_velocity_curve(&VelocityCurve::from_preset(VelocityCurvePreset::Soft));
        handle.push_live_midi(TimestampedMidiEvent::note_on(3_000, 0, 60, 64, 0, 0))?;
        let mut soft_l = vec![0.0_f32; 513];
        let mut soft_r = vec![0.0_f32; 513];
        kernel.process_stereo(&mut soft_l, &mut soft_r, 3_000);
        let soft_peak = handle.telemetry_snapshot().peak_left;
        assert!(
            soft_peak > hard_peak * 1.4,
            "Soft curve peak ({soft_peak}) should exceed Hard curve peak ({hard_peak})"
        );

        // 2. Insert high-PDC FX (2048 samples) in Slot 2 -> warning active -> Live Bypass -> PDC == 0.
        let mut high_pdc = Box::new(SimulatedHighPdcFxProcessor::new(2048));
        high_pdc.prepare(48_000.0, 512)?;
        handle.insert_processor(2, high_pdc, None)?;
        kernel.process_stereo(&mut z_l, &mut z_r, 4_000);
        let snap_warn = handle.telemetry_snapshot();
        assert!(snap_warn.pdc_warning_active);
        assert_eq!(snap_warn.effective_pdc_samples, 2048);

        handle.set_live_bypass_high_pdc(true)?;
        kernel.process_stereo(&mut z_l, &mut z_r, 5_000);
        let snap_live = handle.telemetry_snapshot();
        assert!(snap_live.pdc_warning_active);
        assert!(snap_live.live_bypass_high_pdc);
        assert_eq!(snap_live.effective_pdc_samples, 0);

        // 3. Remove Slot 2 -> garbage collected cleanly off-RT.
        handle.remove_slot(2, None)?;
        kernel.process_stereo(&mut z_l, &mut z_r, 6_000);
        assert_eq!(handle.collect_garbage(), 1);

        // 4. Load built-in expressive piano demo SMF and render with irregular buffer sizes (17, 513, 2048).
        let demo = Arc::new(generate_expressive_piano_demo()?);
        handle.load_smf(demo)?;
        handle.set_playing(true)?;

        let mut total_energy = 0.0_f32;
        for (step, &frames) in [17_usize, 513, 2048, 256, 1024].iter().enumerate() {
            let mut inter = vec![0.0_f32; frames * 2];
            kernel.process_interleaved(&mut inter, 2, 10_000 + (step as u64) * 20_000);
            assert!(inter.iter().all(|s| s.is_finite()));
            total_energy += inter.iter().map(|s| s * s).sum::<f32>();
        }
        assert!(total_energy > 0.1, "expected audible demo SMF playback");
        assert!(handle.telemetry_snapshot().song_position_us > 50_000);

        // 5. Seek with MidiStateChaseIndex -> garbage collected cleanly.
        handle.seek_us(2_000_000)?;
        kernel.process_stereo(&mut z_l, &mut z_r, 200_000);
        assert!(handle.telemetry_snapshot().song_position_us >= 2_000_000);
        assert!(handle.collect_garbage() >= 1);
        Ok(())
    }
}
