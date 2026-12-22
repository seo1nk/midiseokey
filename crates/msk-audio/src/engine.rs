//! Real-time audio engine (`AudioEngineKernel`), UI handle (`AudioEngineHandle`),
//! and low-latency `cpal` output stream (`CpalAudioStream`).
//!
//! Supports both:
//! - Live low-latency hardware output via `cpal` (+ macOS CoreAudio hardware latency query)
//! - Deterministic headless offline processing via [`AudioEngineKernel::process_stereo`] /
//!   [`AudioEngineKernel::process_interleaved`] for automated testing and `assert_no_alloc` CI checks.

use crate::OutputSettings;
use crate::arena::{
    DEFAULT_PDC_WARNING_THRESHOLD_MS, MAX_SLOTS, PluginSlot, RoutingPlan, SlotArena,
};
use crate::command::{AudioCommand, AudioGarbage, RackEdit};
use crate::denormal::ScopedDenormalGuard;
use crate::error::AudioError;
use crate::latency::{HardwareLatencyInfo, OutputDeviceLatency, query_output_device_latency};
pub use crate::output::{AudioOutputDeviceInfo, list_output_devices};
use crate::scheduler::{
    PreparedAbLoop, PreparedSeek, PreparedSmfPlayback, SampleAccurateScheduler,
};
use crate::slicer::{SubBlockSlicer, is_release_cc};
use crate::telemetry::{
    AudioClockDll, AudioTelemetry, AudioTelemetrySnapshot, BlockTelemetry, Transport,
};
use crate::velocity_bridge::{
    VelocityCurveConsumer, VelocityCurvePublisher, create_velocity_curve_bridge,
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, SampleFormat, Stream, StreamConfig, SupportedBufferSize};
use crossbeam_utils::atomic::AtomicCell;
use msk_core::{
    Cc88StateMachine, ParsedMidiMessage, TimestampedMidiEvent, VelocityCurve, VelocityCurvePreset,
};
use msk_midi::{AbLoopRange, HeldMidi, LoadedSmf, MonotonicClock};
use msk_plugin::{
    BuiltInPianoProcessor, BuiltInReverbProcessor, MAX_PLUGIN_BLOCK_FRAMES, PluginCategory,
    RealtimeAudioProcessor, SampleAccurateEvent,
};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

/// Default capacity of the UI -> Audio lock-free command queue.
pub const DEFAULT_COMMAND_QUEUE_CAPACITY: usize = 256;
/// Default capacity of the MIDI -> Audio lock-free live event queue.
pub const DEFAULT_LIVE_MIDI_QUEUE_CAPACITY: usize = 2048;
/// Default capacity of the Audio -> GC lock-free retired-object queue.
pub const DEFAULT_GARBAGE_QUEUE_CAPACITY: usize = 256;
/// Pre-allocated capacity of the per-block merged event buffer on the audio thread.
pub(crate) const BLOCK_EVENT_SCRATCH_CAPACITY: usize = 1024;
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

/// Non-RT UI / controller handle communicating lock-free with [`AudioEngineKernel`].
pub struct AudioEngineHandle {
    monitor: crate::monitor::Control,
    submitted_commands: u64,
    command_tx: Producer<(u64, AudioCommand)>,
    hardware_capacity: usize,
    ui_midi_tx: Producer<(u64, TimestampedMidiEvent)>,
    garbage_rx: Option<Consumer<AudioGarbage>>,
    ui_release_mask: Arc<AtomicU16>,
    panic_generation: Arc<AtomicU64>,
    velocity_pub: VelocityCurvePublisher,
    mix_pub: triple_buffer::Input<[[f32; 2]; 16]>,
    telemetry: Arc<AudioTelemetry>,
    current_smf: Option<PreparedSmfPlayback>,
}

fn enqueue_live(
    tx: &mut Producer<(u64, TimestampedMidiEvent)>,
    generation: &AtomicU64,
    ui_release_mask: &AtomicU16,
    telemetry: &AudioTelemetry,
    event: TimestampedMidiEvent,
) -> Result<(), AudioError> {
    tx.push((generation.load(Ordering::Relaxed), event))
        .map_err(|_| {
            telemetry.record_event_drops(1);
            // A lost release at the input FIFO would never reach block admission.
            let release = match event.parse() {
                ParsedMidiMessage::NoteOff { .. }
                | ParsedMidiMessage::NoteOn { velocity: 0, .. } => true,
                ParsedMidiMessage::ControlChange {
                    controller, value, ..
                } => is_release_cc(controller, value),
                _ => false,
            };
            if release && let Some(channel) = event.channel() {
                ui_release_mask.fetch_or(1 << channel, Ordering::Release);
            }
            AudioError::LiveMidiQueueFull
        })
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

    /// Pushes a PC keyboard or other UI-generated MIDI event directly to the audio thread (`sample_offset = 0` immediate play).
    #[inline]
    pub fn push_live_midi(&mut self, event: TimestampedMidiEvent) -> Result<(), AudioError> {
        self.ensure_connected()?;
        enqueue_live(
            &mut self.ui_midi_tx,
            &self.panic_generation,
            &self.ui_release_mask,
            &self.telemetry,
            event,
        )
    }

    /// Checks whether the command queue can accept a batch of input replacements.
    pub fn check_hardware_capacity(&self, count: usize) -> Result<(), AudioError> {
        self.ensure_connected()?;
        if self.command_tx.slots() < count {
            return Err(AudioError::CommandQueueFull);
        }
        Ok(())
    }

    /// Publishes the latest stereo gains without consuming command queue capacity.
    pub fn set_hardware_mix(&mut self, gains: [[f32; 2]; 16]) {
        self.mix_pub.write(gains);
    }

    /// Installs a fresh hardware ring and returns its sole producer for midir.
    /// Dropping the producer releases its notes even if the command FIFO is full.
    pub fn connect_hardware_midi(
        &mut self,
    ) -> Result<impl FnMut(TimestampedMidiEvent) + Send + use<>, AudioError> {
        self.connect_hardware_midi_at(0)
    }

    /// Replaces one of 16 independent hardware inputs at the next block boundary.
    /// Dropping the producer drains pending events before releasing its keys and pedals.
    /// On overflow only this connection discards queued events, releases its state
    /// and resumes accepting input once the audio thread acknowledges the loss.
    pub fn connect_hardware_midi_at(
        &mut self,
        slot: usize,
    ) -> Result<impl FnMut(TimestampedMidiEvent) + Send + use<>, AudioError> {
        validate_input(slot)?;
        let (mut tx, rx) = RingBuffer::new(self.hardware_capacity);
        let overflow = Arc::new(AtomicBool::new(false));
        self.send_command(AudioCommand::ManagedHardwareMidi(
            slot,
            rx,
            overflow.clone(),
        ))?;
        let generation = self.panic_generation.clone();
        let telemetry = self.telemetry.clone();
        Ok(move |event| {
            // Once full, keep this FIFO closed until the consumer discards the stale
            // batch. Never reassert a flag that the consumer just acknowledged.
            if overflow.load(Ordering::Acquire) {
                telemetry.record_event_drops(1);
            } else if tx
                .push((generation.load(Ordering::Relaxed), event))
                .is_err()
            {
                telemetry.record_event_drops(1);
                overflow.store(true, Ordering::Release);
            }
        })
    }

    /// Publishes an updated continuous [`VelocityCurve`] immediately via `TripleBuffer`.
    #[inline]
    pub fn set_velocity_curve(&mut self, curve: &VelocityCurve) -> Result<(), AudioError> {
        self.ensure_connected()?;
        self.velocity_pub.publish(curve);
        Ok(())
    }

    /// Switch between the selected instrument and an independent dry piano
    /// monitor. The selected instrument and its FX always feed Master.
    pub fn set_split_monitor(&mut self, enabled: bool, piano_volume: f64) -> Result<(), AudioError> {
        self.ensure_connected()?;
        let rate = self.telemetry_snapshot().sample_rate;
        if let Some(split) = self
            .monitor
            .prepare(enabled, rate, piano_volume.clamp(0., 1.))?
            && let Err(err) = self.send_command(AudioCommand::StartMonitor(split))
        {
            self.monitor.cancel_start();
            return Err(err);
        }
        Ok(())
    }

    /// Give the Part on a zero-based routed hardware channel its own prepared
    /// instrument and effects, or `None` to return it to the shared rack. Other
    /// Parts keep playing. Computer keys and SMF always use the shared rack.
    pub fn set_part_instrument(
        &mut self,
        channel: u8,
        rack: Option<SlotArena>,
    ) -> Result<(), AudioError> {
        self.ensure_connected()?;
        let rate = self.telemetry_snapshot().sample_rate;
        let (part, stems) = self.monitor.prepare_part(rate, channel, rack)?;
        self.send_command(AudioCommand::SetPart(part))?;
        self.monitor.part_accepted(channel, stems);
        Ok(())
    }

    /// Change the instrument or the effects of a Part that has its own, without
    /// reloading the rest of its rack. Slot 0 holds the instrument.
    pub fn edit_part(&mut self, channel: u8, edit: RackEdit) -> Result<(), AudioError> {
        if self.monitor.owners().get(usize::from(channel)).is_none_or(|id| *id == 0) {
            return Err(AudioError::InvalidRoutingPlan(
                "This Part has no instrument of its own".into(),
            ));
        }
        let fits = match &edit {
            RackEdit::Insert { slot_id, slot, .. } => {
                let instrument = slot.processor.category() == PluginCategory::Instrument;
                *slot_id < MAX_SLOTS && (*slot_id == 0) == instrument
            }
            RackEdit::Remove { slot_id } => (1..MAX_SLOTS).contains(slot_id),
            _ => true,
        };
        if !fits {
            return Err(AudioError::InvalidRoutingPlan(
                "A Part keeps its instrument in slot 0 and effects in the others".into(),
            ));
        }
        self.send_command(AudioCommand::EditPart(channel, edit))
    }

    /// Let Part instruments follow their Parts to new routed channels without
    /// reloading. `to` holds the new channel for each old one.
    pub fn move_part_instruments(&mut self, to: [u8; 16]) -> Result<(), AudioError> {
        let mut sorted = to;
        sorted.sort_unstable();
        if !sorted.iter().copied().eq(0..16) {
            return Err(AudioError::InvalidRoutingPlan(
                "Each Part needs its own routed channel in 0..16".into(),
            ));
        }
        self.send_command(AudioCommand::MoveParts(to))?;
        self.monitor.parts_moved(&to);
        Ok(())
    }

    /// Set only the split piano level, normalized to 0..1.
    pub fn set_monitor_volume(&mut self, normalized: f64) -> Result<(), AudioError> {
        self.send_command(AudioCommand::MonitorVolume(normalized.clamp(0., 1.)))
    }

    /// Current output routing and post-FX activity.
    #[must_use]
    pub fn monitor_status(&self) -> crate::MonitorStatus {
        self.monitor.status(&self.telemetry_snapshot())
    }

    /// Render a song through the shared rack into a WAV file. The Low latency
    /// monitor must be active. Until the ending is reported, Master is silent
    /// and the monitor cannot be switched. The player keeps the dry piano.
    pub fn export_wav(
        &mut self,
        request: crate::ExportRequest,
        report: impl FnMut(crate::ExportUpdate) + Send + 'static,
    ) -> Result<crate::Export, AudioError> {
        self.ensure_connected()?;
        let (job, export) = crate::export::ExportJob::new(request, report)?;
        self.monitor.export(job)?;
        Ok(export)
    }

    /// Enable and claim the engine's only bounded Master PCM reader.
    pub fn take_master_output(&mut self) -> Option<crate::MasterOutput> {
        self.monitor.take_output()
    }

    /// Claim that same reader for a recorder that only sometimes needs PCM.
    pub(crate) fn take_idle_master_output(&mut self) -> Option<crate::MasterOutput> {
        self.monitor.take_idle_output()
    }

    /// Reader of the instrument on each routed channel, or zero.
    pub(crate) fn part_stems(&self) -> [u64; 16] {
        self.monitor.owners()
    }

    pub(crate) fn take_stems(&mut self) -> Vec<crate::monitor::Stem> {
        self.monitor.take_stems()
    }

    /// Sends a raw [`AudioCommand`] over the lock-free SPSC command ring.
    pub fn send_command(&mut self, cmd: AudioCommand) -> Result<(), AudioError> {
        self.ensure_connected()?;
        if let AudioCommand::HardwareMidiAt(slot, _) | AudioCommand::ManagedHardwareMidi(slot, ..) =
            &cmd
        {
            validate_input(*slot)?;
        }
        if matches!(cmd, AudioCommand::Panic) {
            // The generation is also the pending request. It cannot be blocked by either FIFO.
            self.panic_generation.fetch_add(1, Ordering::Release);
            return Ok(());
        }
        if let AudioCommand::InsertSlot { slot_id, .. } | AudioCommand::RemoveSlot { slot_id, .. } =
            &cmd
            && *slot_id >= MAX_SLOTS
        {
            return Err(AudioError::SlotOutOfRange {
                slot_id: *slot_id,
                max_slots: MAX_SLOTS,
            });
        }
        if cmd.is_rack_command() && self.monitor.uses_worker()? {
            return self.monitor.send_to_worker(cmd);
        }
        self.command_tx
            .push((self.panic_generation.load(Ordering::Relaxed), cmd))
            .map_err(|_| AudioError::CommandQueueFull)?;
        self.submitted_commands = self.submitted_commands.wrapping_add(1);
        Ok(())
    }

    /// Whether the audio block that produced this snapshot has consumed all
    /// submitted callback commands, including the out-of-band panic generation.
    /// Independent Master FX edits do not hold up transport or visualization.
    #[must_use]
    pub fn commands_applied(&self, snapshot: &AudioTelemetrySnapshot) -> bool {
        self.submitted_commands == snapshot.processed_commands
            && self.panic_generation.load(Ordering::Acquire) == snapshot.panic_generation
    }

    fn ensure_connected(&self) -> Result<(), AudioError> {
        if self.command_tx.is_abandoned() {
            return Err(AudioError::Offline);
        }
        Ok(())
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
        self.load_prepared_smf(PreparedSmfPlayback::from_smf(smf))
    }

    /// Queues a song indexed on a background thread, sharing the chase table with the UI.
    pub fn load_prepared_smf(&mut self, prepared: PreparedSmfPlayback) -> Result<(), AudioError> {
        self.send_command(AudioCommand::LoadSmf(Box::new(prepared.clone())))?;
        self.current_smf = Some(prepared);
        Ok(())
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
        self.ensure_connected()?;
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

    /// Queue both transport changes together or leave playback untouched.
    pub fn rewind_and_set_playing(&mut self, playing: bool) -> Result<(), AudioError> {
        self.ensure_connected()?;
        if self.current_smf.is_some() && self.command_tx.slots() < 2 {
            return Err(AudioError::CommandQueueFull);
        }
        if playing {
            self.seek_us(0)?;
            self.set_playing(true)
        } else {
            self.set_playing(false)?;
            self.seek_us(0)
        }
    }

    /// Requests emergency silence independently of command and garbage queue capacity.
    pub fn panic(&mut self) -> Result<(), AudioError> {
        self.send_command(AudioCommand::Panic)
    }

    /// Drains retired objects off-RT in headless mode. Hardware streams collect automatically.
    pub fn collect_garbage(&mut self) -> usize {
        self.garbage_rx.as_mut().map_or(0, drain_garbage)
    }

    fn start_collector(&mut self) -> Result<thread::JoinHandle<()>, AudioError> {
        let mut rx = self
            .garbage_rx
            .take()
            .ok_or_else(|| AudioError::Stream("audio collector already started".into()))?;
        let wait_for_master = self.monitor.shutdown_waiter();
        // Poll off-RT so the audio callback never needs to wake a sleeping thread.
        // The producer lives in the stream kernel. Its destruction ends this worker.
        thread::Builder::new()
            .name("msk-audio-gc".into())
            .spawn(move || {
                while !rx.is_abandoned() {
                    drain_garbage(&mut rx);
                    thread::sleep(Duration::from_millis(10));
                }
                drain_garbage(&mut rx);
                wait_for_master();
            })
            .map_err(|err| AudioError::Stream(err.to_string()))
    }
}

fn drain_garbage(rx: &mut Consumer<AudioGarbage>) -> usize {
    let mut count = 0;
    while let Ok(item) = rx.pop() {
        drop(item);
        count += 1;
    }
    count
}

const HARDWARE_INPUTS: usize = 16;

fn validate_input(slot: usize) -> Result<(), AudioError> {
    if slot >= HARDWARE_INPUTS {
        return Err(AudioError::SlotOutOfRange {
            slot_id: slot,
            max_slots: HARDWARE_INPUTS,
        });
    }
    Ok(())
}

#[derive(Default)]
struct HardwareInput {
    rx: Option<Consumer<(u64, TimestampedMidiEvent)>>,
    overflow: Option<Arc<AtomicBool>>,
    cc88: Cc88StateMachine,
    held: HeldMidi,
    port: Option<u16>,
    switched: bool,
}

impl HardwareInput {
    fn reset(&mut self) {
        self.cc88.reset();
        self.held = HeldMidi::default();
        self.port = None;
    }

    fn replace(
        &mut self,
        rx: Consumer<(u64, TimestampedMidiEvent)>,
        overflow: Option<Arc<AtomicBool>>,
    ) -> Option<AudioGarbage> {
        self.switched = true;
        let old = std::mem::replace(&mut self.overflow, overflow);
        self.rx.replace(rx).map(|rx| match old {
            Some(flag) => AudioGarbage::ManagedHardwareMidi(rx, flag),
            None => AudioGarbage::HardwareMidi(rx),
        })
    }

    fn release(
        &mut self,
        now: u64,
        emit: &mut impl FnMut(TimestampedMidiEvent, &mut Cc88StateMachine),
    ) {
        self.cc88.reset();
        if let Some(port) = self.port.take() {
            self.held
                .release(now, port, |event| emit(event, &mut self.cc88));
        }
    }

    fn pop_current(
        &mut self,
        generation: u64,
        remaining: &mut usize,
    ) -> Option<TimestampedMidiEvent> {
        let rx = self.rx.as_mut()?;
        while *remaining > 0 {
            if rx.peek().ok()?.0 > generation {
                // Defer both the event and disconnect until its panic generation applies.
                return None;
            }
            let (epoch, event) = rx.pop().ok()?;
            *remaining -= 1;
            if epoch == generation {
                self.port = Some(event.port_id);
                self.held.apply(event);
                return Some(event);
            }
        }
        None
    }
}

fn drain_hardware(
    inputs: &mut [HardwareInput; HARDWARE_INPUTS],
    now: u64,
    generation: u64,
    telemetry: &AudioTelemetry,
    mut emit: impl FnMut(TimestampedMidiEvent, &mut Cc88StateMachine),
) {
    // Finish old routes before a new input can play the same channel and key.
    for input in &mut *inputs {
        if let (Some(flag), Some(rx)) = (&input.overflow, &mut input.rx)
            && flag.load(Ordering::Acquire)
        {
            let stale = rx.slots();
            for _ in 0..stale {
                let _ = rx.pop();
            }
            telemetry.record_event_drops(stale as u64);
            input.switched = true;
            flag.store(false, Ordering::Release);
        }
        if std::mem::take(&mut input.switched) {
            input.release(now, &mut emit);
        }
    }

    // Cache only nonempty FIFO heads. Each producer contributes at most its
    // initial queue depth, even if it continues writing during the merge.
    let mut heads = [(0, TimestampedMidiEvent::default(), 0); HARDWARE_INPUTS];
    let mut count = 0;
    for (slot, input) in inputs.iter_mut().enumerate() {
        let Some(rx) = &input.rx else { continue };
        let closed = rx.is_abandoned();
        let mut remaining = rx.slots();
        if closed {
            while let Some(event) = input.pop_current(generation, &mut remaining) {
                emit(event, &mut input.cc88);
            }
            // Retire the allocation via the GC queue on replacement.
            if remaining == 0 {
                input.release(now, &mut emit);
            }
        } else if let Some(event) = input.pop_current(generation, &mut remaining) {
            heads[count] = (slot, event, remaining);
            count += 1;
        }
    }
    while count > 0 {
        let mut next = 0;
        for i in 1..count {
            if (heads[i].1.monotonic_us, heads[i].0) < (heads[next].1.monotonic_us, heads[next].0) {
                next = i;
            }
        }
        let (slot, event, remaining) = &mut heads[next];
        emit(*event, &mut inputs[*slot].cc88);
        if let Some(head) = inputs[*slot].pop_current(generation, remaining) {
            *event = head;
        } else {
            count -= 1;
            heads[next] = heads[count];
        }
    }
}

/// Dates each change of the song's course so that displays with different
/// delays can cross it when they hear it, however late they look.
#[derive(Default)]
struct TransportClock {
    current: Transport,
    source: Option<u64>,
    song_us: f64,
}

impl TransportClock {
    fn at_block(
        &mut self,
        source: u64,
        playing: bool,
        loop_range_us: Option<(u64, u64)>,
        song_us: f64,
        speed: f64,
        anchor_us: u64,
    ) -> Transport {
        let changed = self.source.replace(source) != Some(source);
        let previous = std::mem::replace(&mut self.song_us, song_us);
        // Steady playback only moves backwards where B returns to A.
        let since_wrap = loop_range_us
            .filter(|_| playing && song_us < previous)
            .map(|(a, _)| ((song_us - a as f64).max(0.) / speed).round() as u64);
        if changed || since_wrap.is_some() {
            self.current.revision = self.current.revision.wrapping_add(1);
            self.current.start_us = if changed {
                anchor_us
            } else {
                anchor_us.saturating_sub(since_wrap.unwrap_or(0))
            };
        }
        self.current.playing = playing;
        self.current.loop_range_us = loop_range_us;
        self.current
    }
}

/// Real-time audio thread processing kernel.
///
/// Strictly lock-free and zero-allocation inside [`Self::process_stereo`] and
/// [`Self::process_interleaved`] once constructed.
pub struct AudioEngineKernel {
    pub(crate) monitor: crate::monitor::Monitor,
    sample_rate: u32,
    arena: SlotArena,
    slicer: SubBlockSlicer,
    scheduler: SampleAccurateScheduler,
    processed_commands: u64,
    command_rx: Consumer<(u64, AudioCommand)>,
    hardware: [HardwareInput; HARDWARE_INPUTS],
    ui_midi_rx: Consumer<(u64, TimestampedMidiEvent)>,
    garbage_tx: Producer<AudioGarbage>,
    ui_release_mask: Arc<AtomicU16>,
    panic_generation: Arc<AtomicU64>,
    applied_generation: u64,
    velocity_cons: VelocityCurveConsumer,
    mix_cons: triple_buffer::Output<[[f32; 2]; 16]>,
    telemetry: Arc<AudioTelemetry>,
    clock_dll: AudioClockDll,
    total_frames_processed: u64,
    transport: TransportClock,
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
        let frames = left.len().min(right.len());
        self.process_stereo_block(left, right, callback_monotonic_us, frames);
    }

    fn process_stereo_block(&mut self, left: &mut [f32], right: &mut [f32], callback_monotonic_us: u64, buffer_frames: usize) {
        let _denormal_guard = ScopedDenormalGuard::new();

        let total_frames = left.len().min(right.len());
        if total_frames == 0 {
            return;
        }
        self.event_scratch.clear();
        self.monitor.begin_block(buffer_frames);
        self.monitor.poll_return(&mut self.arena, &mut self.garbage_tx);

        // Snapshot both FIFO tails *before* acquiring the generation. Newer messages stay
        // queued for the next block, so a concurrent panic cannot discard post-panic notes.
        let commands = self.command_rx.slots();
        let ui_release_mask = if self.ui_release_mask.load(Ordering::Relaxed) == 0 {
            0
        } else {
            self.ui_release_mask.swap(0, Ordering::Acquire)
        };
        let live_events = self.ui_midi_rx.slots();
        let generation = self.panic_generation.load(Ordering::Acquire);
        if generation != self.applied_generation {
            for input in &mut self.hardware {
                input.reset();
            }
            self.scheduler.reset_panic();
            self.arena.reset_all();
            self.monitor.reset();
            self.applied_generation = generation;
        }
        self.drain_commands(commands);

        let gains = *self.mix_cons.read();
        self.arena.set_hardware_mix(&gains);
        let velocity_curve = *self.velocity_cons.latest();
        drain_hardware(
            &mut self.hardware,
            callback_monotonic_us,
            generation,
            &self.telemetry,
            |event, cc88| {
                self.scheduler.push_hardware_event(
                    event,
                    cc88,
                    &velocity_curve,
                    &mut self.event_scratch,
                );
            },
        );
        for _ in 0..live_events {
            if let Ok((epoch, event)) = self.ui_midi_rx.pop()
                && epoch == generation
            {
                self.scheduler
                    .push_live_event(event, &velocity_curve, &mut self.event_scratch);
            }
        }

        if ui_release_mask != 0 {
            self.scheduler
                .release_ui_channels(ui_release_mask, &mut self.event_scratch);
        }

        // 4. Advance sample-accurate SMF timeline across the entire host block.
        let (song_start, transport_base) = self.scheduler.transport_start(
            self.sample_rate, self.total_frames_processed,
        );
        // Read before advancing. The song may end or loop inside this block.
        let source = self.scheduler.revision();
        let playing = self.scheduler.is_playing();
        let loop_range = self
            .scheduler
            .loop_range()
            .map(|r| (r.start_us, r.end_us));
        self.scheduler.advance_smf_block(
            total_frames,
            self.sample_rate,
            &velocity_curve,
            &mut self.event_scratch,
        );

        // 5. Slice arbitrary host buffer length into <= MAX_PLUGIN_BLOCK_FRAMES sub-blocks.
        let arena = &mut self.arena;
        let slice_drops = self.slicer.slice_process(
            &mut left[..total_frames],
            &mut right[..total_frames],
            &self.event_scratch,
            |sub_start, sub_l, sub_r, sub_events| {
                let sub_transport = self.scheduler.transport_at(song_start, transport_base, sub_start);
                self.monitor.process(arena, sub_l, sub_r, sub_events, sub_transport, &gains);
            },
        );

        self.telemetry
            .record_event_drops(self.scheduler.take_event_drops() + slice_drops);

        // The local fader and test tone are downstream of both Master sends.
        let peaks = self.monitor.local(
            self.sample_rate,
            &mut left[..total_frames],
            &mut right[..total_frames],
        );

        self.total_frames_processed = self
            .total_frames_processed
            .saturating_add(total_frames as u64);
        let anchor_us =
            self.clock_dll
                .update(callback_monotonic_us, total_frames, self.sample_rate);
        self.monitor
            .set_clock(anchor_us, transport_base.continuous_time_samples, self.sample_rate);
        let transport = self.transport.at_block(
            source,
            playing,
            loop_range,
            song_start,
            self.scheduler.playback_speed(),
            anchor_us,
        );
        self.telemetry.publish_block(BlockTelemetry {
            processed_commands: self.processed_commands,
            panic_generation: self.applied_generation,
            total_frames: self.total_frames_processed,
            anchor_frame: transport_base.continuous_time_samples as u64,
            anchor_song_us: song_start.round() as u64,
            playback_speed: self.scheduler.playback_speed(),
            transport,
            song_position_us: self.scheduler.song_position_us(),
            callback_anchor_us: anchor_us,
            buffer_frames: buffer_frames as u32,
            is_playing: self.scheduler.is_playing(),
            peaks,
            pdc: self.monitor.local_pdc(&self.arena),
        });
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
                total_frames,
                callback_monotonic_us.saturating_add(self.frame_offset_us(frame_offset)),
            );
            frame_offset += chunk_frames;
        }
    }

    fn frame_offset_us(&self, frames: usize) -> u64 {
        (frames as f64 * 1_000_000.0 / f64::from(self.sample_rate)).round() as u64
    }

    fn process_interleaved_chunk(
        &mut self,
        chunk_out: &mut [f32],
        channels: usize,
        buffer_frames: usize,
        callback_monotonic_us: u64,
    ) {
        let chunk_frames = chunk_out.len() / channels;
        // Temporarily take scratch Vecs (zero allocation: moves 24-byte Vec header only)
        // so `process_stereo` can borrow `&mut self` cleanly.
        let mut left = core::mem::take(&mut self.interleaved_left);
        let mut right = core::mem::take(&mut self.interleaved_right);

        self.process_stereo_block(
            &mut left[..chunk_frames],
            &mut right[..chunk_frames],
            callback_monotonic_us,
            buffer_frames,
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

    fn drain_commands(&mut self, pending: usize) {
        for _ in 0..pending {
            let Ok((_, next)) = self.command_rx.peek() else {
                break;
            };
            let required = match next {
                AudioCommand::HardwareMidi(_) => usize::from(self.hardware[0].rx.is_some()),
                AudioCommand::HardwareMidiAt(slot, _)
                | AudioCommand::ManagedHardwareMidi(slot, ..) => {
                    usize::from(self.hardware[*slot].rx.is_some())
                }
                AudioCommand::LoadSmf(_) => self.scheduler.load_retirements(),
                AudioCommand::SetAbLoop(_) => self.scheduler.loop_retirements(),
                AudioCommand::Seek(_)
                | AudioCommand::SetPart(_)
                | AudioCommand::EditPart(_, RackEdit::Insert { .. } | RackEdit::Remove { .. }) => 1,
                AudioCommand::InsertSlot { slot_id, .. }
                | AudioCommand::RemoveSlot { slot_id, .. } => {
                    usize::from(*slot_id >= MAX_SLOTS || self.arena.is_slot_occupied(*slot_id))
                }
                _ => 0,
            };
            // Reserve the entire retirement batch before consuming the FIFO head. Only
            // this producer can reduce free space. The GC consumer can only increase it.
            if self.garbage_tx.slots() < required {
                break;
            }
            let Ok(reservation) = self.garbage_tx.write_chunk_uninit(required) else {
                break;
            };
            let Ok((generation, cmd)) = self.command_rx.pop() else {
                break;
            };
            self.processed_commands = self.processed_commands.wrapping_add(1);
            let mut retired = [None, None];
            match cmd {
                AudioCommand::HardwareMidi(rx) => {
                    retired[0] = self.hardware[0].replace(rx, None);
                }
                AudioCommand::HardwareMidiAt(slot, rx) => {
                    retired[0] = self.hardware[slot].replace(rx, None);
                }
                AudioCommand::ManagedHardwareMidi(slot, rx, flag) => {
                    retired[0] = self.hardware[slot].replace(rx, Some(flag));
                }
                AudioCommand::StartMonitor(split) => self.monitor.start(split, &mut self.arena),
                AudioCommand::MonitorVolume(volume) => {
                    if self.monitor.active() {
                        self.arena.set_slot_parameter(0, msk_plugin::piano::PIANO_PARAM_VOLUME, volume);
                    }
                }
                AudioCommand::LoadSmf(smf) => {
                    let (old_smf, old_ab) = self.scheduler.load_smf(smf, &mut self.event_scratch);
                    retired = [
                        old_smf.map(AudioGarbage::Smf),
                        old_ab.map(AudioGarbage::AbLoop),
                    ];
                }
                AudioCommand::SetPlaying(playing) => {
                    if generation == self.applied_generation {
                        self.scheduler.set_playing(playing, &mut self.event_scratch);
                    }
                }
                AudioCommand::SetPlaybackSpeed(speed) => {
                    let _ = self.scheduler.set_playback_speed(speed);
                }
                AudioCommand::Seek(seek) => {
                    self.scheduler
                        .apply_prepared_seek(&seek, &mut self.event_scratch);
                    retired[0] = Some(AudioGarbage::Seek(seek));
                }
                AudioCommand::SetAbLoop(ab) => {
                    retired[0] = self.scheduler.set_ab_loop(ab).map(AudioGarbage::AbLoop);
                }
                // Intercepted by send_command before enqueue.
                AudioCommand::Panic => {}
                rack => retired[0] = self.monitor.command(&mut self.arena, rack),
            }
            reservation.fill_from_iter(retired.into_iter().flatten());
        }
    }
}

/// Constructs an empty headless engine. Call [`AudioEngineHandle::collect_garbage`]
/// off the audio thread between blocks. Hardware output uses [`CpalAudioStream::start`].
pub fn create_audio_engine(
    config: AudioEngineConfig,
) -> Result<(AudioEngineHandle, AudioEngineKernel), AudioError> {
    if config.sample_rate == 0 {
        return Err(AudioError::InvalidSampleRate {
            sample_rate: config.sample_rate,
        });
    }
    // Even if every event lands in the same slice, no second admission decision
    // may invalidate the scheduler's accepted voice state.
    let slicer =
        SubBlockSlicer::with_event_capacity(config.max_block_frames, BLOCK_EVENT_SCRATCH_CAPACITY)?;
    let (command_tx, command_rx) = RingBuffer::new(config.command_capacity.max(16));
    let (ui_midi_tx, ui_midi_rx) = RingBuffer::new(config.live_midi_capacity.max(64));
    let (garbage_tx, garbage_rx) = RingBuffer::new(config.garbage_capacity.max(16));
    let (mix_pub, mix_cons) = triple_buffer::TripleBuffer::new(&[[1.0; 2]; 16]).split();
    let (velocity_pub, velocity_cons) =
        create_velocity_curve_bridge(&VelocityCurve::from_preset(VelocityCurvePreset::Linear));
    let telemetry = Arc::new(AudioTelemetry::new(
        config.sample_rate,
        config.buffer_frames,
    ));

    let ui_release_mask = Arc::new(AtomicU16::new(0));
    let panic_generation = Arc::new(AtomicU64::new(0));
    let (monitor_control, monitor) = crate::monitor::pair();
    let handle = AudioEngineHandle {
        monitor: monitor_control,
        submitted_commands: 0,
        command_tx,
        ui_midi_tx,
        ui_release_mask: Arc::clone(&ui_release_mask),
        hardware_capacity: config.live_midi_capacity.max(64),
        garbage_rx: Some(garbage_rx),
        panic_generation: Arc::clone(&panic_generation),
        velocity_pub,
        mix_pub,
        telemetry: Arc::clone(&telemetry),
        current_smf: None,
    };

    let kernel = AudioEngineKernel {
        monitor,
        sample_rate: config.sample_rate,
        arena: SlotArena::new(config.sample_rate, config.pdc_warning_threshold_ms),
        slicer,
        scheduler: SampleAccurateScheduler::new(),
        processed_commands: 0,
        command_rx,
        ui_midi_rx,
        ui_release_mask,
        hardware: std::array::from_fn(|_| HardwareInput::default()),
        garbage_tx,
        panic_generation,
        applied_generation: 0,
        velocity_cons,
        mix_cons,
        telemetry,
        clock_dll: AudioClockDll::default(),
        total_frames_processed: 0,
        transport: TransportClock::default(),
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

    kernel.arena = default_slot_arena(config)?;
    Ok((handle, kernel))
}

fn default_slot_arena(config: AudioEngineConfig) -> Result<SlotArena, AudioError> {
    let mut arena = SlotArena::new(config.sample_rate, config.pdc_warning_threshold_ms);
    let mut piano = Box::new(BuiltInPianoProcessor::new());
    piano.prepare(f64::from(config.sample_rate), config.max_block_frames)?;
    arena.insert_slot(0, Box::new(PluginSlot::new(piano)), None)?;
    let mut reverb = Box::new(BuiltInReverbProcessor::new());
    reverb.prepare(f64::from(config.sample_rate), config.max_block_frames)?;
    arena.insert_slot(1, Box::new(PluginSlot::new(reverb)), None)?;
    Ok(arena)
}

// Each stream callback takes exclusive ownership for one block. A new stream
// starts silent. Only after the driver accepts it do we move the live kernel,
// including its MIDI queues, transport, and plug-in instances, between blocks.
#[derive(Default)]
struct CallbackSlot {
    kernel: AtomicCell<Option<Box<AudioEngineKernel>>>,
    ready: AtomicBool,
    /// Largest silent callback so far, to see which buffer the device granted.
    frames: AtomicUsize,
}

const _: () = assert!(AtomicCell::<Option<Box<AudioEngineKernel>>>::is_lock_free());

impl CallbackSlot {
    // Only wait on the control thread. Drivers can accept play() before
    // delivering audio, or fail asynchronously without ever calling back.
    fn wait_ready(&self) -> Result<(), AudioError> {
        let start = std::time::Instant::now();
        while !self.ready.load(Ordering::Acquire) {
            if start.elapsed() > Duration::from_millis(350) {
                return Err(AudioError::Stream("New output did not start".into()));
            }
            thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    fn take_kernel(&self) -> Result<Box<AudioEngineKernel>, AudioError> {
        let start = std::time::Instant::now();
        loop {
            if let Some(kernel) = self.kernel.take() {
                return Ok(kernel);
            }
            if start.elapsed() >= Duration::from_millis(50) {
                return Err(AudioError::Stream("Audio engine busy. Try again.".into()));
            }
            thread::yield_now();
        }
    }

    /// Whether this silent stream soon runs with at least `frames` per callback.
    fn grants(&self, frames: u32) -> bool {
        let start = std::time::Instant::now();
        while self.frames.load(Ordering::Acquire) < frames as usize {
            if start.elapsed() > Duration::from_millis(60) {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
        true
    }

    fn transfer_to(
        &self,
        next: &Self,
        config: AudioEngineConfig,
        replacement: Option<SlotArena>,
        latency: u32,
    ) -> Result<(), AudioError> {
        let mut kernel = self.take_kernel()?;
        if let Some(arena) = replacement {
            if kernel.monitor.active() {
                self.kernel.store(Some(kernel));
                return Err(AudioError::Stream("Switch to Direct before changing the sample rate.".into()));
            }
            // Never apply pending processors prepared for a previous rate.
            if kernel.command_rx.slots() != 0 {
                self.kernel.store(Some(kernel));
                return Err(AudioError::Stream(
                    "Pending audio changes. Try again.".into(),
                ));
            }
            kernel.arena = arena;
            kernel.monitor.drop_parts(&mut kernel.arena);
            kernel.sample_rate = config.sample_rate;
            kernel.scheduler.reset_panic();
            for input in &mut kernel.hardware {
                input.reset();
            }
            kernel.total_frames_processed = 0;
        }
        kernel.clock_dll.reset();
        // The song stood still between the two devices.
        kernel.transport.source = None;
        kernel.telemetry.switch_output(
            config.sample_rate,
            config.buffer_frames,
            latency,
            kernel.arena.pdc_status(),
        );
        next.kernel.store(Some(kernel));
        Ok(())
    }
}

/// Active low-latency `cpal` hardware audio output stream owning the real-time [`AudioEngineKernel`].
pub struct CpalAudioStream {
    pub(crate) feed: Arc<crate::broadcast::Feed>,
    pub(crate) master: Option<crate::broadcast::Device>,
    pub(crate) master_pending: Option<crate::broadcast::Pending>,
    stream: Stream,
    slot: Arc<CallbackSlot>,
    config: AudioEngineConfig,
    pub(crate) clock: MonotonicClock,
    telemetry: Arc<AudioTelemetry>,
    collector: thread::JoinHandle<()>,
    /// Actual device name opened.
    pub device_name: String,
    /// Client stream sample rate used by DSP and the transport clock.
    pub sample_rate: u32,
    /// Actual output channel count.
    pub channels: u16,
    /// Configured buffer size in frames (`0` if OS default).
    pub buffer_frames: u32,
    /// OS hardware / driver output latency expressed in client stream frames.
    pub hardware_latency: HardwareLatencyInfo,
    /// Platform device ID the latency was queried from (`AudioDeviceID` on macOS, `0` if unknown).
    pub hardware_latency_device_id: u32,
    /// Why the latency query failed, if it did (latency then defaults to `0` frames).
    pub hardware_latency_error: Option<String>,
}

impl CpalAudioStream {
    /// Stops device callbacks. Wait for the returned worker off the UI thread
    /// before releasing native plug-ins that require main-thread teardown.
    pub fn stop(self) -> thread::JoinHandle<()> {
        drop(self.stream);
        self.collector
    }

    /// Negotiates the device format before preparing the piano, reverb and slot arena.
    /// Returns a usable handle only after the collector and stream have both started.
    pub fn start(
        config: AudioEngineConfig,
        device_name_filter: Option<&str>,
        clock: MonotonicClock,
    ) -> Result<(AudioEngineHandle, Self), AudioError> {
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

        Self::start_device(
            config,
            device,
            device_name,
            default_cfg,
            device_name_filter.is_none(),
            clock,
        )
    }

    /// Opens a specific mode, rejecting stale requests without silently changing rates.
    pub fn start_selected(
        settings: &OutputSettings,
        clock: MonotonicClock,
    ) -> Result<(AudioEngineHandle, Self), AudioError> {
        let (device, format) = crate::output::resolve(settings)?;
        let config = AudioEngineConfig {
            buffer_frames: settings.buffer_frames,
            ..Default::default()
        };
        Self::start_device(
            config,
            device,
            settings.device_name.clone(),
            format,
            false,
            clock,
        )
    }

    fn start_device(
        config: AudioEngineConfig,
        device: cpal::Device,
        device_name: String,
        format: cpal::SupportedStreamConfig,
        default: bool,
        clock: MonotonicClock,
    ) -> Result<(AudioEngineHandle, Self), AudioError> {
        let (stream_cfg, config) = negotiate_output(&format, config)?;
        let (mut handle, kernel) = create_default_audio_engine(config)?;
        let telemetry = kernel.telemetry();
        let slot = Arc::new(CallbackSlot::default());
        let collector = handle.start_collector()?;
        let stream = open_stream(
            &device,
            format.sample_format(),
            &stream_cfg,
            &slot,
            &telemetry,
            clock,
        )?;
        if !default {
            slot.wait_ready()?;
        }
        let latency = resolve_device_latency(&device, &device_name, default, config.sample_rate);
        let output = Self {
            feed: kernel.monitor.feed(),
            master: None,
            master_pending: None,
            stream,
            slot,
            config,
            clock,
            telemetry,
            collector,
            device_name,
            sample_rate: config.sample_rate,
            channels: stream_cfg.channels,
            buffer_frames: config.buffer_frames,
            hardware_latency: latency.as_ref().map(|d| d.info).unwrap_or_default(),
            hardware_latency_device_id: latency.as_ref().map_or(0, |d| d.device_id),
            hardware_latency_error: latency.err().map(|e| e.to_string()),
        };
        output
            .telemetry
            .set_driver_out_latency_frames(output.hardware_latency.total_driver_out_frames);
        output.slot.kernel.store(Some(Box::new(kernel)));
        Ok((handle, output))
    }

    /// Current request, including automatic buffering independently of callback measurements.
    pub fn settings(&self) -> OutputSettings {
        OutputSettings {
            device_name: self.device_name.clone(),
            sample_rate: self.sample_rate,
            buffer_frames: self.buffer_frames,
        }
    }

    /// Starts a silent candidate and transfers the running engine on success.
    /// A rate change pauses playback and replaces rate-dependent DSP with the
    /// built-in rack. The caller can configure its effects before committing.
    pub fn switch_output(
        &mut self,
        settings: &OutputSettings,
        clock: MonotonicClock,
        configure: impl FnOnce(&mut SlotArena) -> Result<(), AudioError>,
    ) -> Result<(), AudioError> {
        if let Some(master) = self.master_device() {
            if settings.device_name == master {
                return Err(AudioError::Stream("Monitor and Master need different devices.".into()));
            }
            if settings.sample_rate != self.sample_rate {
                return Err(AudioError::Stream("Turn off Master before changing sample rate.".into()));
            }
        }
        let (device, format) = crate::output::resolve(settings)?;
        let (stream_cfg, config) = negotiate_output(
            &format,
            AudioEngineConfig {
                buffer_frames: settings.buffer_frames,
                ..self.config
            },
        )?;
        let replacement = if config.sample_rate != self.sample_rate {
            let mut arena = default_slot_arena(config)?;
            configure(&mut arena)?;
            Some(arena)
        } else {
            None
        };
        let open = || {
            let next = Arc::new(CallbackSlot::default());
            open_stream(
                &device,
                format.sample_format(),
                &stream_cfg,
                &next,
                &self.telemetry,
                clock,
            )
            .map(|stream| (stream, next))
        };
        let (mut stream, mut next) = open()?;
        next.wait_ready()?;
        if config.buffer_frames > self.config.buffer_frames && !next.grants(config.buffer_frames) {
            // CoreAudio keeps the old buffer while the callback cannot meet it.
            // That is just when a longer one is needed. Rest the overloaded
            // engine, whose sound is broken anyway, and ask again.
            let kernel = self.slot.take_kernel()?;
            drop(stream);
            thread::sleep(Duration::from_millis(20));
            let retry = open().and_then(|(stream, next)| {
                next.wait_ready()?;
                next.grants(config.buffer_frames);
                Ok((stream, next))
            });
            self.slot.kernel.store(Some(kernel));
            (stream, next) = retry?;
        }
        let latency =
            resolve_device_latency(&device, &settings.device_name, false, config.sample_rate);
        let info = latency.as_ref().map(|d| d.info).unwrap_or_default();
        self.slot
            .transfer_to(&next, config, replacement, info.total_driver_out_frames)?;
        self.stream = stream;
        self.slot = next;
        self.device_name.clone_from(&settings.device_name);
        self.config = config;
        self.channels = stream_cfg.channels;
        self.buffer_frames = config.buffer_frames;
        self.sample_rate = config.sample_rate;
        self.hardware_latency = info;
        self.hardware_latency_device_id = latency.as_ref().map_or(0, |d| d.device_id);
        self.hardware_latency_error = latency.err().map(|e| e.to_string());
        Ok(())
    }
}

fn open_stream(
    device: &cpal::Device,
    format: SampleFormat,
    config: &StreamConfig,
    slot: &Arc<CallbackSlot>,
    telemetry: &Arc<AudioTelemetry>,
    clock: MonotonicClock,
) -> Result<Stream, AudioError> {
    let slot = Arc::clone(slot);
    let telemetry = Arc::clone(telemetry);
    let stream = match format {
        SampleFormat::F32 => build_stream_for_format::<f32>(device, config, slot, telemetry, clock),
        SampleFormat::I16 => build_stream_for_format::<i16>(device, config, slot, telemetry, clock),
        SampleFormat::U16 => build_stream_for_format::<u16>(device, config, slot, telemetry, clock),
        other => {
            return Err(AudioError::Stream(format!(
                "unsupported output sample format: {other:?}"
            )));
        }
    }?;
    stream
        .play()
        .map_err(|e| AudioError::Stream(e.to_string()))?;
    Ok(stream)
}

// Query the device cpal really opened. Only when the system default was requested may an
// unresolvable name fall back to the default device, which is then the same physical device.
fn resolve_device_latency(
    device: &cpal::Device,
    opened_name: &str,
    opened_default: bool,
    stream_rate: u32,
) -> Result<OutputDeviceLatency, AudioError> {
    let mut latency = match query_output_device_latency(Some(opened_name)) {
        Err(AudioError::OutputDeviceNotFound { .. }) if opened_default => {
            query_output_device_latency(None)
        }
        other => other,
    }?;
    // CoreAudio may convert the client stream without changing the device clock.
    let native = device
        .default_output_config()
        .map_err(|err| AudioError::HardwareLatencyQuery(err.to_string()))?;
    latency.info = latency_in_stream_frames(latency.info, native.sample_rate().0, stream_rate);
    Ok(latency)
}

fn latency_in_stream_frames(
    info: HardwareLatencyInfo,
    native: u32,
    rate: u32,
) -> HardwareLatencyInfo {
    if native == 0 || rate == native {
        return info;
    }
    let scale = |n: u32| (f64::from(n) * f64::from(rate) / f64::from(native)).round() as u32;
    HardwareLatencyInfo::from_parts(
        scale(info.device_latency_frames),
        scale(info.safety_offset_frames),
        scale(info.stream_latency_frames),
    )
}

// Use one device snapshot for both CPAL and DSP preparation. An unknown buffer
// length stays zero until the device reports its actual callback size.
fn negotiate_output(
    supported: &cpal::SupportedStreamConfig,
    mut config: AudioEngineConfig,
) -> Result<(StreamConfig, AudioEngineConfig), AudioError> {
    let mut stream = supported.config();
    if stream.channels == 0 {
        return Err(AudioError::Stream("no output channels".into()));
    }
    config.sample_rate = stream.sample_rate.0;
    if config.buffer_frames == 0 {
        return Ok((stream, config));
    }
    config.buffer_frames = match *supported.buffer_size() {
        SupportedBufferSize::Range { min, max } if min <= max && max > 0 => {
            let frames = config.buffer_frames.clamp(min.max(1), max);
            stream.buffer_size = BufferSize::Fixed(frames);
            frames
        }
        SupportedBufferSize::Range { .. } => {
            return Err(AudioError::Stream("invalid buffer size range".into()));
        }
        SupportedBufferSize::Unknown => 0,
    };
    Ok((stream, config))
}

fn build_stream_for_format<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    slot: Arc<CallbackSlot>,
    telemetry_err: Arc<AudioTelemetry>,
    clock: MonotonicClock,
) -> Result<Stream, AudioError>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    let channels = usize::from(config.channels);
    // Pre-allocate an f32 conversion buffer so the audio callback performs zero heap allocations.
    let mut f32_scratch = vec![0.0_f32; INTERLEAVED_SCRATCH_CAPACITY * channels.max(2)];

    let err_fn = move |_err: cpal::StreamError| {
        telemetry_err.record_overflow(1);
    };

    device
        .build_output_stream(
            config,
            move |data: &mut [T], _info: &cpal::OutputCallbackInfo| {
                let started = std::time::Instant::now();
                let Some(mut kernel) = slot.kernel.take() else {
                    data.fill(T::from_sample(0.0_f32));
                    slot.frames.fetch_max(data.len() / channels, Ordering::Release);
                    slot.ready.store(true, Ordering::Release);
                    return;
                };
                let now_us = clock.now_us();
                let n = data.len();
                let chunk_cap = INTERLEAVED_SCRATCH_CAPACITY * channels;
                let mut offset = 0_usize;
                while offset < n {
                    let take = (n - offset).min(chunk_cap);
                    let aligned = (take / channels) * channels;
                    if aligned == 0 {
                        break;
                    }
                    let chunk_us = now_us.saturating_add(kernel.frame_offset_us(offset / channels));
                    kernel.process_interleaved_chunk(
                        &mut f32_scratch[..aligned],
                        channels,
                        n / channels,
                        chunk_us,
                    );
                    for i in 0..aligned {
                        data[offset + i] = T::from_sample(f32_scratch[i]);
                    }
                    offset += aligned;
                }
                kernel
                    .telemetry
                    .finish_callback(n / channels, started.elapsed());
                slot.kernel.store(Some(kernel));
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
    use msk_plugin::{PluginCategory, PluginError, ProcessTransportContext, SimulatedHighPdcFxProcessor};

    struct TransportProbe(Producer<ProcessTransportContext>);

    impl RealtimeAudioProcessor for TransportProbe {
        fn name(&self) -> &str { "Transport probe" }
        fn category(&self) -> PluginCategory { PluginCategory::Instrument }
        fn prepare(&mut self, _: f64, _: usize) -> Result<(), PluginError> { Ok(()) }
        fn reset(&mut self) {}
        fn latency_samples(&self) -> u32 { 96 }
        fn process(&mut self, _: &mut [f32], _: &mut [f32], _: &[SampleAccurateEvent], ctx: &ProcessTransportContext) {
            let _ = self.0.push(*ctx);
        }
    }

    #[test]
    fn transport_follows_subblock_start_speed_and_tempo_map() -> Result<(), AudioError> {
        for speed in [0.25, 1.0, 2.0] {
            let (mut handle, mut kernel) = create_audio_engine(AudioEngineConfig::default())?;
            let (tx, mut rx) = RingBuffer::new(4);
            handle.insert_processor(0, Box::new(TransportProbe(tx)), None)?;
            let mut song = generate_expressive_piano_demo()?;
            song.tempo_map = msk_core::TempoMap::new(960, [
                msk_core::TempoChange { tick: 0, us_per_quarter: 500_000 },
                msk_core::TempoChange { tick: 30, us_per_quarter: 1_000_000 },
            ])?;
            handle.load_smf(Arc::new(song))?;
            handle.set_playback_speed(speed)?;
            handle.set_playing(true)?;
            kernel.process_stereo(&mut [0.0; 1056], &mut [0.0; 1056], 0);
            for frame in [0, 512, 1024] {
                let ctx = rx.pop().map_err(|_| AudioError::Offline)?;
                let project = frame as f64 * speed;
                assert!(ctx.is_playing);
                assert_eq!(ctx.continuous_time_samples, frame);
                assert_eq!(ctx.project_time_samples, project as i64);
                assert_eq!(ctx.tempo_bpm, if project < 750.0 { 120.0 } else { 60.0 } * speed);
                let beats = project.min(750.0) / 24_000.0 + (project - 750.0).max(0.0) / 48_000.0;
                assert!((ctx.project_time_beats() - beats).abs() < 1e-10);
            }
            assert!(rx.pop().is_err());
        }
        Ok(())
    }

    #[test]
    fn live_bypass_preserves_instrument_pdc_in_telemetry() -> Result<(), AudioError> {
        let (mut handle, mut kernel) = create_audio_engine(AudioEngineConfig::default())?;
        let (tx, _rx) = RingBuffer::new(1);
        handle.insert_processor(0, Box::new(TransportProbe(tx)), None)?;
        handle.insert_processor(1, Box::new(SimulatedHighPdcFxProcessor::new(2048)), None)?;
        handle.set_live_bypass_high_pdc(true)?;
        kernel.process_stereo(&mut [0.0; 17], &mut [0.0; 17], 0);
        let snap = handle.telemetry_snapshot();
        assert_eq!(snap.instrument_pdc_samples, 96);
        assert_eq!(snap.raw_pdc_samples, 2144);
        assert_eq!(snap.effective_pdc_samples, 96);
        assert_eq!(snap.effective_pdc_ms(), 2.0);
        Ok(())
    }

    #[test]
    fn hardware_mix_follows_held_notes_and_leaves_ui_on_same_key_audible() -> Result<(), AudioError> {
        let (mut handle, mut kernel) = create_default_audio_engine(AudioEngineConfig::default())?;
        kernel.arena.set_slot_bypass(1, true);
        let mut keys = handle.connect_hardware_midi()?;
        let mut gains = [[1.0; 2]; 16];
        gains[4] = [0.0; 2];
        handle.set_hardware_mix(gains);
        let strike = TimestampedMidiEvent::note_on(1, 4, 60, 100, 1, 0);
        keys(strike);
        let mut left = [0.; 256];
        let mut right = [0.; 256];
        kernel.process_stereo(&mut left, &mut right, 2);
        assert!(left.iter().chain(&right).all(|v| *v == 0.0));
        assert!(kernel.scheduler.live_active_voices().is_active(4, 60));

        gains[4] = [0.0, 1.0];
        handle.set_hardware_mix(gains);
        kernel.process_stereo(&mut left, &mut right, 3);
        assert!(left.iter().all(|v| *v == 0.0));
        assert!(right[64..].iter().any(|v| v.abs() > 1e-5));

        gains[4] = [0.0; 2];
        handle.set_hardware_mix(gains);
        kernel.process_stereo(&mut left, &mut right, 4);
        assert!(right[..63].iter().any(|v| v.abs() > 1e-5));
        assert!(right[64..].iter().all(|v| *v == 0.0));
        handle.push_live_midi(strike)?;
        kernel.process_stereo(&mut left, &mut right, 5);
        assert!(left.iter().any(|v| v.abs() > 1e-5));
        assert!(right.iter().any(|v| v.abs() > 1e-5));
        Ok(())
    }

    fn hardware_cc(channel: u8, cc: u8, value: u8) -> SampleAccurateEvent {
        SampleAccurateEvent {
            hardware_input: true,
            ..SampleAccurateEvent::control_change(0, channel, cc, value)
        }
    }

    #[test]
    fn hardware_overflow_releases_only_the_failed_connection() -> Result<(), AudioError> {
        let (mut handle, mut kernel) = create_audio_engine(AudioEngineConfig {
            live_midi_capacity: 64,
            ..AudioEngineConfig::default()
        })?;
        handle.load_smf(Arc::new(generate_expressive_piano_demo()?))?;
        handle.set_playing(true)?;
        let mut first = handle.connect_hardware_midi()?;
        let mut other = handle.connect_hardware_midi_at(1)?;
        first(TimestampedMidiEvent::note_on(1, 0, 60, 100, 1, 0));
        for cc in [64, 66, 67] {
            first(TimestampedMidiEvent::control_change(1, 0, cc, 31, 1, 0));
        }
        first(TimestampedMidiEvent::pitch_bend(1, 0, 9000, 1, 0));
        first(TimestampedMidiEvent::control_change(1, 0, 88, 17, 1, 0));
        other(TimestampedMidiEvent::note_on(1, 1, 62, 100, 2, 0));
        handle.push_live_midi(TimestampedMidiEvent::note_on(1, 2, 64, 100, 0, 0))?;
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 2);
        let playing = kernel.scheduler.smf_active_voices().active_count();
        assert!(playing > 0);
        for _ in 0..64 {
            first(TimestampedMidiEvent::note_on(3, 0, 70, 100, 1, 0));
        }
        first(TimestampedMidiEvent::note_off(3, 0, 60, 0, 1, 0));
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 4);
        assert_eq!(handle.telemetry_snapshot().event_drop_count, 65);
        assert_eq!(kernel.scheduler.smf_active_voices().active_count(), playing);
        assert!(handle.telemetry_snapshot().is_playing);
        assert_eq!(kernel.hardware[0].cc88.pending_lsb(0), None);
        let active = kernel.scheduler.live_active_voices();
        assert!(active.is_active(1, 62) && active.is_active(2, 64));
        assert_eq!(active.active_count(), 2);
        for cc in [64, 66, 67] {
            assert!(kernel.event_scratch.contains(&hardware_cc(0, cc, 0)));
        }
        assert!(kernel.event_scratch.contains(&SampleAccurateEvent {
            hardware_input: true,
            ..SampleAccurateEvent::pitch_bend(0, 0, 8192)
        }));
        first(TimestampedMidiEvent::note_on(5, 0, 61, 100, 1, 0));
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 6);
        assert!(kernel.scheduler.live_active_voices().is_active(0, 61));
        let mut replacement = handle.connect_hardware_midi()?;
        replacement(TimestampedMidiEvent::note_on(7, 0, 63, 100, 1, 0));
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 8);
        for _ in 0..65 {
            first(TimestampedMidiEvent::note_off(9, 0, 63, 0, 1, 0));
        }
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 10);
        assert!(kernel.scheduler.live_active_voices().is_active(0, 63));
        Ok(())
    }

    #[test]
    fn shared_block_overflow_preserves_other_parts_and_the_pc_keyboard() -> Result<(), AudioError> {
        let (mut handle, mut kernel) = create_audio_engine(AudioEngineConfig::default())?;
        let mut burst = handle.connect_hardware_midi_at(0)?;
        let mut other = handle.connect_hardware_midi_at(1)?;
        handle.push_live_midi(TimestampedMidiEvent::note_on(0, 0, 60, 90, 0, 0))?;
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 1);
        other(TimestampedMidiEvent::note_on(2, 1, 60, 90, 2, 0));
        for _ in 1..BLOCK_EVENT_SCRATCH_CAPACITY {
            burst(TimestampedMidiEvent::note_on(3, 0, 60, 90, 1, 0));
        }
        other(TimestampedMidiEvent::note_on(4, 1, 61, 90, 2, 0));
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 5);
        let active = kernel.scheduler.live_active_voices();
        assert_eq!(active.active_count(), 3);
        assert!(active.is_active(0, 60));
        assert!(active.is_active(1, 60) && active.is_active(1, 61));
        assert!(kernel.event_scratch.contains(&hardware_cc(0, 120, 0)));
        assert!(!kernel.event_scratch.contains(&hardware_cc(1, 120, 0)));
        assert_eq!(
            handle.telemetry_snapshot().event_drop_count,
            BLOCK_EVENT_SCRATCH_CAPACITY as u64 - 1
        );
        Ok(())
    }

    #[test]
    fn hardware_prefix_is_local_to_one_connection() -> Result<(), AudioError> {
        let (mut handle, mut kernel) = create_audio_engine(AudioEngineConfig::default())?;
        let mut first = handle.connect_hardware_midi()?;
        let mut other = handle.connect_hardware_midi_at(1)?;
        let prefix = TimestampedMidiEvent::control_change(1, 0, 88, 17, 1, 0);
        first(prefix);
        other(TimestampedMidiEvent::note_on(2, 0, 62, 100, 2, 0));
        handle.push_live_midi(TimestampedMidiEvent::note_on(2, 0, 64, 100, 0, 0))?;
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 3);
        assert_eq!(kernel.hardware[0].cc88.pending_lsb(0), Some(17));
        let mut replacement = handle.connect_hardware_midi()?;
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 4);
        assert_eq!(kernel.hardware[0].cc88.pending_lsb(0), None);
        replacement(prefix);
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 5);
        handle.panic()?;
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 6);
        assert_eq!(kernel.hardware[0].cc88.pending_lsb(0), None);
        replacement(prefix);
        drop(replacement);
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 7);
        assert_eq!(kernel.hardware[0].cc88.pending_lsb(0), None);
        Ok(())
    }

    #[test]
    fn hardware_merges_pedal_and_keys_by_time_then_slot_then_fifo() -> Result<(), AudioError> {
        let (mut handle, mut kernel) = create_audio_engine(AudioEngineConfig::default())?;
        let mut keys = handle.connect_hardware_midi_at(1)?;
        let mut pedal = handle.connect_hardware_midi_at(15)?;
        keys(TimestampedMidiEvent::note_on(2, 0, 60, 100, 1, 0));
        keys(TimestampedMidiEvent::note_on(2, 0, 62, 100, 1, 0));
        pedal(TimestampedMidiEvent::control_change(1, 0, 66, 127, 2, 0));
        pedal(TimestampedMidiEvent::control_change(2, 0, 66, 0, 2, 0));
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 3);
        let events = &kernel.event_scratch;
        assert_eq!(events.len(), 4);
        assert_eq!(events[0], hardware_cc(0, 66, 127));
        assert!(matches!(
            events[1].kind,
            msk_plugin::PluginEventKind::NoteOn { pitch: 60, .. }
        ));
        assert!(matches!(
            events[2].kind,
            msk_plugin::PluginEventKind::NoteOn { pitch: 62, .. }
        ));
        assert_eq!(events[3], hardware_cc(0, 66, 0));
        Ok(())
    }

    #[test]
    fn hardware_slots_release_independently_and_drain_on_disconnect() -> Result<(), AudioError> {
        let (mut handle, mut kernel) = create_audio_engine(AudioEngineConfig::default())?;
        assert!(matches!(
            handle.connect_hardware_midi_at(16),
            Err(AudioError::SlotOutOfRange { .. })
        ));
        let mut first = handle.connect_hardware_midi()?;
        let mut other = handle.connect_hardware_midi_at(15)?;
        let mut pedal = handle.connect_hardware_midi_at(2)?;
        first(TimestampedMidiEvent::note_on(1, 0, 60, 100, 1, 0));
        other(TimestampedMidiEvent::note_on(1, 1, 60, 100, 2, 0));
        pedal(TimestampedMidiEvent::control_change(1, 1, 64, 127, 3, 0));
        drop(pedal);
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 2);
        assert_eq!(kernel.scheduler.live_active_voices().active_count(), 2);
        assert!(
            kernel
                .event_scratch
                .windows(2)
                .any(|pair| pair == [hardware_cc(1, 64, 127), hardware_cc(1, 64, 0),])
        );
        let _replacement = handle.connect_hardware_midi_at(15)?;
        first(TimestampedMidiEvent::note_on(3, 1, 60, 100, 1, 0));
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 3);
        let active = kernel.scheduler.live_active_voices();
        assert!(active.is_active(0, 60));
        assert!(active.is_active(1, 60));
        assert_eq!(active.active_count(), 2);
        assert_eq!(handle.collect_garbage(), 1);
        Ok(())
    }

    #[test]
    fn port_switch_releases_hardware_and_keeps_ui_and_new_generation() -> Result<(), AudioError> {
        let (mut handle, mut kernel) = create_audio_engine(AudioEngineConfig::default())?;
        let mut first = handle.connect_hardware_midi()?;
        first(TimestampedMidiEvent::note_on(1, 4, 60, 100, 1, 0));
        first(TimestampedMidiEvent::control_change(2, 4, 64, 127, 1, 0));
        handle.push_live_midi(TimestampedMidiEvent::note_on(2, 0, 48, 100, 0, 0))?;
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 3);
        assert_eq!(kernel.scheduler.live_active_voices().active_count(), 2);

        first(TimestampedMidiEvent::note_on(4, 4, 61, 100, 1, 0));
        let mut second = handle.connect_hardware_midi()?;
        second(TimestampedMidiEvent::note_on(5, 3, 70, 100, 2, 0));
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 6);
        let active = kernel.scheduler.live_active_voices();
        assert!(active.is_active(0, 48) && active.is_active(3, 70));
        assert_eq!(active.active_count(), 2);
        assert!(kernel.event_scratch.contains(&hardware_cc(4, 64, 0)));
        assert!(kernel.event_scratch.contains(&SampleAccurateEvent {
            hardware_input: true,
            ..SampleAccurateEvent::note_off(0, 4, 60, 0.0)
        }));
        assert_eq!(handle.collect_garbage(), 1);

        second(TimestampedMidiEvent::note_on(7, 3, 71, 100, 2, 0));
        handle.panic()?;
        second(TimestampedMidiEvent::note_on(8, 3, 72, 100, 2, 0));
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 9);
        assert_eq!(kernel.scheduler.live_active_voices().active_count(), 1);
        assert!(kernel.scheduler.live_active_voices().is_active(3, 72));
        drop(second);
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 10);
        assert!(kernel.scheduler.live_active_voices().is_empty());
        Ok(())
    }

    #[test]
    fn transport_acknowledges_only_processed_commands_and_panic() -> Result<(), AudioError> {
        let (mut handle, mut kernel) = create_audio_engine(AudioEngineConfig::default())?;
        let stale = handle.telemetry_snapshot();
        handle.set_playing(true)?;
        handle.set_playing(false)?;
        assert!(!handle.commands_applied(&stale));
        kernel.process_stereo(&mut [0.0; 128], &mut [0.0; 128], 0);
        let paused = handle.telemetry_snapshot();
        assert!(handle.commands_applied(&paused));
        assert!(!paused.is_playing);
        handle.panic()?;
        assert!(!handle.commands_applied(&paused));
        kernel.process_stereo(&mut [0.0; 128], &mut [0.0; 128], 2667);
        assert!(handle.commands_applied(&handle.telemetry_snapshot()));
        Ok(())
    }

    #[test]
    fn full_command_queue_rejects_entire_transport_change_and_port_install()
    -> Result<(), AudioError> {
        let (mut handle, mut kernel) = create_audio_engine(AudioEngineConfig {
            command_capacity: 16,
            ..Default::default()
        })?;
        handle.load_smf(Arc::new(generate_expressive_piano_demo()?))?;
        handle.set_playing(true)?;
        for _ in 0..13 {
            handle.set_playback_speed(1.0)?;
        }
        assert!(matches!(
            handle.rewind_and_set_playing(false),
            Err(AudioError::CommandQueueFull)
        ));
        handle.set_playback_speed(1.0)?;
        assert!(matches!(
            handle.connect_hardware_midi(),
            Err(AudioError::CommandQueueFull)
        ));
        kernel.process_stereo(&mut [0.; 64], &mut [0.; 64], 0);
        assert!(kernel.scheduler.is_playing());
        assert!(kernel.hardware[0].rx.is_none());
        Ok(())
    }

    #[test]
    fn background_collector_unblocks_retirements_without_ui_polling() -> Result<(), AudioError> {
        let (mut handle, mut kernel) = create_audio_engine(AudioEngineConfig {
            garbage_capacity: 16,
            ..Default::default()
        })?;
        handle.load_smf(Arc::new(generate_expressive_piano_demo()?))?;
        for i in 1..=17 {
            handle.seek_us(i * 1_000)?;
        }
        kernel.process_stereo(&mut [0.0; 32], &mut [0.0; 32], 0);
        assert_eq!(kernel.garbage_tx.slots(), 0);
        let collector = handle.start_collector()?;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while kernel.garbage_tx.slots() == 0 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        kernel.process_stereo(&mut [0.0; 32], &mut [0.0; 32], 1_000);
        assert_eq!(handle.telemetry_snapshot().song_position_us, 17_000);
        drop(kernel);
        assert!(collector.join().is_ok());
        Ok(())
    }

    #[test]
    fn rejected_ui_release_does_not_silence_hardware_on_the_same_channel() -> Result<(), AudioError>
    {
        let (mut handle, mut kernel) = create_default_audio_engine(AudioEngineConfig {
            live_midi_capacity: 64,
            ..Default::default()
        })?;
        handle.set_slot_bypass(1, true)?;
        handle.set_hardware_mix([[0., 1.]; 16]);
        let mut other = handle.connect_hardware_midi()?;
        other(TimestampedMidiEvent::note_on(0, 0, 60, 100, 1, 0));
        handle.push_live_midi(TimestampedMidiEvent::note_on(0, 0, 60, 100, 0, 0))?;
        kernel.process_stereo(&mut [0.0; 128], &mut [0.0; 128], 0);
        for _ in 0..64 {
            handle.push_live_midi(TimestampedMidiEvent::control_change(0, 0, 1, 32, 0, 0))?;
        }
        let off = TimestampedMidiEvent::note_off(0, 0, 60, 0, 0, 0);
        assert!(matches!(
            handle.push_live_midi(off),
            Err(AudioError::LiveMidiQueueFull)
        ));
        kernel.process_stereo(&mut [0.0; 128], &mut [0.0; 128], 1_000);
        assert!(handle.telemetry_snapshot().peak_right > 0.0);
        assert_eq!(kernel.scheduler.live_active_voices().active_count(), 1);
        assert_eq!(handle.telemetry_snapshot().peak_left, 0.0);
        assert_eq!(handle.telemetry_snapshot().event_drop_count, 1);
        Ok(())
    }

    #[test]
    fn note_off_after_511_controllers_reaches_the_piano() -> Result<(), AudioError> {
        let (mut handle, mut kernel) = create_default_audio_engine(AudioEngineConfig::default())?;
        handle.set_slot_bypass(1, true)?;
        handle.push_live_midi(TimestampedMidiEvent::note_on(0, 0, 60, 100, 0, 0))?;
        for _ in 0..511 {
            handle.push_live_midi(TimestampedMidiEvent::control_change(0, 0, 1, 32, 0, 0))?;
        }
        handle.push_live_midi(TimestampedMidiEvent::note_off(0, 0, 60, 0, 0, 0))?;
        let mut left = [0.0; 512];
        let mut right = [0.0; 512];
        kernel.process_stereo(&mut left, &mut right, 0);
        assert!(handle.telemetry_snapshot().peak_left > 0.01);
        assert!(kernel.scheduler.live_active_voices().is_empty());
        assert_eq!(handle.telemetry_snapshot().event_drop_count, 0);
        // After two seconds a released piano voice has retired. A held key is still audible.
        for i in 1..=192 {
            kernel.process_stereo(&mut left, &mut right, i * 10_667);
        }
        assert_eq!(handle.telemetry_snapshot().peak_left, 0.0);
        Ok(())
    }

    #[test]
    fn block_overflow_keeps_releases_and_does_not_track_rejected_notes() -> Result<(), AudioError> {
        let (mut handle, mut kernel) = create_audio_engine(AudioEngineConfig::default())?;
        handle.push_live_midi(TimestampedMidiEvent::note_on(0, 0, 60, 100, 0, 0))?;
        for _ in 1..BLOCK_EVENT_SCRATCH_CAPACITY {
            handle.push_live_midi(TimestampedMidiEvent::control_change(0, 0, 1, 1, 0, 0))?;
        }
        handle.push_live_midi(TimestampedMidiEvent::note_on(0, 1, 61, 100, 0, 0))?;
        handle.push_live_midi(TimestampedMidiEvent::note_off(0, 0, 60, 0, 0, 0))?;
        for (cc, value) in [(64, 10), (120, 0), (123, 0)] {
            handle.push_live_midi(TimestampedMidiEvent::control_change(0, 0, cc, value, 0, 0))?;
        }
        kernel.process_stereo(&mut [0.0; 16], &mut [0.0; 16], 0);
        assert!(kernel.scheduler.live_active_voices().is_empty());
        assert!(kernel.event_scratch.ends_with(&[
            SampleAccurateEvent::note_off(0, 0, 60, 0.0),
            SampleAccurateEvent::control_change(0, 0, 64, 10),
            SampleAccurateEvent::control_change(0, 0, 120, 0),
            SampleAccurateEvent::control_change(0, 0, 123, 0),
        ]));
        assert_eq!(handle.telemetry_snapshot().event_drop_count, 5);
        assert_eq!(handle.telemetry_snapshot().overflow_count, 0);
        Ok(())
    }

    #[test]
    fn panic_bypasses_full_command_queue_and_discards_only_older_midi() -> Result<(), AudioError> {
        let (mut handle, mut kernel) = create_default_audio_engine(AudioEngineConfig {
            command_capacity: 16,
            ..Default::default()
        })?;
        for _ in 0..16 {
            handle.set_playing(true)?;
        }
        assert!(matches!(
            handle.set_playing(true),
            Err(AudioError::CommandQueueFull)
        ));
        let note = TimestampedMidiEvent::note_on(0, 0, 60, 100, 0, 0);
        handle.push_live_midi(note)?;
        handle.panic()?;
        kernel.process_stereo(&mut [0.0; 128], &mut [0.0; 128], 0);
        assert_eq!(handle.telemetry_snapshot().peak_left, 0.0);
        assert!(!handle.telemetry_snapshot().is_playing);
        assert!(kernel.scheduler.live_active_voices().is_empty());

        handle.push_live_midi(note)?;
        handle.send_command(AudioCommand::Panic)?;
        handle.push_live_midi(TimestampedMidiEvent::note_on(0, 0, 72, 100, 0, 0))?;
        kernel.process_stereo(&mut [0.0; 128], &mut [0.0; 128], 1_000);
        let voices = kernel.scheduler.live_active_voices();
        assert_eq!(voices.active_count(), 1);
        assert!(voices.is_active(0, 72));
        assert!(handle.telemetry_snapshot().peak_left > 0.01);
        Ok(())
    }

    #[test]
    fn zero_frames_leave_live_note_queued() -> Result<(), AudioError> {
        let (mut handle, mut kernel) = create_default_audio_engine(AudioEngineConfig::default())?;
        handle.push_live_midi(TimestampedMidiEvent::note_on(0, 0, 60, 100, 0, 0))?;
        kernel.process_stereo(&mut [], &mut [], 0);
        assert!(kernel.scheduler.live_active_voices().is_empty());
        kernel.process_stereo(&mut [0.0; 128], &mut [0.0; 128], 1_000);
        assert!(handle.telemetry_snapshot().peak_left > 0.01);
        Ok(())
    }

    #[test]
    fn output_transfer_preserves_midi_and_transport_and_stops_only_on_rate_change()
    -> Result<(), AudioError> {
        let config = AudioEngineConfig::default();
        let (mut handle, mut kernel) = create_default_audio_engine(config)?;
        let mut midi = handle.connect_hardware_midi()?;
        handle.load_smf(Arc::new(generate_expressive_piano_demo()?))?;
        handle.set_playback_speed(1.5)?;
        handle.set_playing(true)?;
        kernel.process_stereo(&mut [0.; 128], &mut [0.; 128], 100);
        let position = handle.telemetry_snapshot().song_position_us;
        let old = CallbackSlot::default();
        old.kernel.store(Some(Box::new(kernel)));
        let second = CallbackSlot::default();
        old.transfer_to(
            &second,
            AudioEngineConfig {
                buffer_frames: 256,
                ..config
            },
            None,
            123,
        )?;
        assert!(old.kernel.take().is_none());
        assert!(!handle.telemetry_snapshot().has_measured_buffer);
        let mut kernel = second.kernel.take().ok_or(AudioError::Offline)?;
        kernel.process_stereo(&mut [0.; 256], &mut [0.; 256], 5000);
        let playing = handle.telemetry_snapshot();
        assert!(playing.is_playing && playing.song_position_us > position);
        assert!(playing.has_measured_buffer);
        assert_eq!(playing.driver_out_latency_frames, 123);
        second.kernel.store(Some(kernel));
        let third = CallbackSlot::default();
        let changed = AudioEngineConfig {
            sample_rate: 96_000,
            ..config
        };
        second.transfer_to(&third, changed, Some(default_slot_arena(changed)?), 36)?;
        let paused = handle.telemetry_snapshot();
        assert!(!paused.is_playing);
        assert_eq!(paused.sample_rate, 96_000);
        assert_eq!(paused.song_position_us, playing.song_position_us);
        assert_eq!(paused.playback_speed, 1.5);
        midi(TimestampedMidiEvent::note_on(0, 0, 67, 100, 0, 0));
        let mut kernel = third.kernel.take().ok_or(AudioError::Offline)?;
        kernel.process_stereo(&mut [0.; 128], &mut [0.; 128], 12000);
        assert!(!kernel.scheduler.live_active_voices().is_empty());
        assert_eq!(handle.telemetry_snapshot().driver_out_latency_frames, 36);
        Ok(())
    }

    #[test]
    fn pending_dsp_commands_leave_original_output_usable_on_rate_change() -> Result<(), AudioError>
    {
        let config = AudioEngineConfig::default();
        let (mut handle, kernel) = create_default_audio_engine(config)?;
        handle.set_slot_bypass(1, true)?;
        let old = CallbackSlot::default();
        old.kernel.store(Some(Box::new(kernel)));
        let next = CallbackSlot::default();
        let changed = AudioEngineConfig {
            sample_rate: 44_100,
            ..config
        };
        assert!(
            old.transfer_to(&next, changed, Some(default_slot_arena(changed)?), 33)
                .is_err()
        );
        assert!(next.kernel.take().is_none());
        let mut kernel = old.kernel.take().ok_or(AudioError::Offline)?;
        kernel.process_stereo(&mut [0.; 128], &mut [0.; 128], 100);
        assert!(handle.commands_applied(&handle.telemetry_snapshot()));
        assert_eq!(handle.telemetry_snapshot().sample_rate, 48_000);
        Ok(())
    }

    #[test]
    fn automatic_buffer_keeps_driver_default_and_latency_uses_stream_clock()
    -> Result<(), AudioError> {
        let format = cpal::SupportedStreamConfig::new(
            2,
            cpal::SampleRate(48_000),
            SupportedBufferSize::Range { min: 32, max: 512 },
            SampleFormat::F32,
        );
        let (stream, config) = negotiate_output(
            &format,
            AudioEngineConfig {
                buffer_frames: 0,
                ..Default::default()
            },
        )?;
        assert_eq!(stream.buffer_size, BufferSize::Default);
        assert_eq!(config.buffer_frames, 0);
        assert_eq!(
            latency_in_stream_frames(HardwareLatencyInfo::from_parts(441, 0, 0), 44_100, 48_000)
                .total_driver_out_frames,
            480
        );
        Ok(())
    }

    #[test]
    fn negotiated_rate_drives_dsp_arena_and_telemetry() -> Result<(), AudioError> {
        for rate in [44_100, 96_000] {
            let supported = cpal::SupportedStreamConfig::new(
                2,
                cpal::SampleRate(rate),
                SupportedBufferSize::Range {
                    min: 256,
                    max: 1024,
                },
                SampleFormat::F32,
            );
            let (stream, config) = negotiate_output(&supported, AudioEngineConfig::default())?;
            assert_eq!(stream.sample_rate.0, rate);
            assert_eq!(stream.buffer_size, BufferSize::Fixed(256));
            let (mut handle, mut kernel) = create_default_audio_engine(config)?;
            assert_eq!(kernel.sample_rate(), rate);
            assert_eq!(handle.telemetry_snapshot().sample_rate, rate);
            assert_eq!(handle.telemetry_snapshot().buffer_frames, 256);
            // Compare the entire chain to independently prepared DSP at the hardware rate.
            let mut piano = BuiltInPianoProcessor::new();
            let mut reverb = BuiltInReverbProcessor::new();
            piano.prepare(f64::from(rate), 512)?;
            reverb.prepare(f64::from(rate), 512)?;
            let ctx = ProcessTransportContext::new(f64::from(rate));
            handle.push_live_midi(TimestampedMidiEvent::note_on(0, 0, 69, 100, 0, 0))?;
            for i in 0..20 {
                let mut l = [0.0; 256];
                let mut r = [0.0; 256];
                kernel.process_stereo(&mut l, &mut r, i * 5_000);
                let mut expected_l = [0.0; 256];
                let mut expected_r = [0.0; 256];
                piano.process(
                    &mut expected_l,
                    &mut expected_r,
                    &kernel.event_scratch,
                    &ctx,
                );
                reverb.process(&mut expected_l, &mut expected_r, &[], &ctx);
                assert_eq!(l, expected_l);
                assert_eq!(r, expected_r);
            }
            let mut fx = Box::new(SimulatedHighPdcFxProcessor::new(480));
            fx.prepare(f64::from(rate), 512)?;
            handle.insert_processor(2, fx, None)?;
            kernel.process_stereo(&mut [0.0; 32], &mut [0.0; 32], 110_000);
            assert_eq!(kernel.arena().pdc_status().warning_active, rate == 44_100);
            assert_eq!(
                kernel.arena().pdc_status().raw_pdc_ms,
                handle.telemetry_snapshot().raw_pdc_ms()
            );
        }
        Ok(())
    }

    #[test]
    fn disconnected_engine_rejects_commands_and_live_events() -> Result<(), AudioError> {
        let (mut handle, kernel) = create_audio_engine(AudioEngineConfig::default())?;
        drop(kernel);
        assert!(matches!(handle.set_playing(true), Err(AudioError::Offline)));
        assert!(matches!(handle.seek_us(0), Err(AudioError::Offline)));
        assert!(matches!(handle.panic(), Err(AudioError::Offline)));
        assert!(matches!(
            handle.set_velocity_curve(&VelocityCurve::from_preset(VelocityCurvePreset::Soft)),
            Err(AudioError::Offline)
        ));
        let note = TimestampedMidiEvent::note_on(0, 0, 60, 100, 0, 0);
        assert!(matches!(
            handle.push_live_midi(note),
            Err(AudioError::Offline)
        ));
        Ok(())
    }

    #[test]
    fn headless_engine_plays_live_notes_smf_demo_and_switches_velocity_curves_and_live_pdc_bypass()
    -> Result<(), AudioError> {
        let cfg = AudioEngineConfig::default();
        let (mut handle, mut kernel) = create_default_audio_engine(cfg)?;

        // 1. Live note on soft vs hard curve via TripleBuffer.
        handle.set_velocity_curve(&VelocityCurve::from_preset(VelocityCurvePreset::Hard))?;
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

        handle.set_velocity_curve(&VelocityCurve::from_preset(VelocityCurvePreset::Soft))?;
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

    #[test]
    fn transport_changes_are_dated_even_inside_a_block() -> Result<(), AudioError> {
        use msk_midi::{load_smf_bytes, write_smf_960_from_events};
        let (mut handle, mut kernel) = create_audio_engine(AudioEngineConfig::default())?;
        let events = [
            TimestampedMidiEvent::note_on(0, 0, 60, 100, 0, 0),
            TimestampedMidiEvent::note_off(100_000, 0, 60, 0, 0, 0),
        ];
        let smf = load_smf_bytes(&write_smf_960_from_events(&events, 960)?)?;
        let duration = smf.duration_us;
        handle.load_smf(Arc::new(smf))?;
        let mut l = [0.; 480];
        let mut r = [0.; 480];
        let mut block = 0;
        let mut run = |handle: &AudioEngineHandle| {
            kernel.process_stereo(&mut l, &mut r, 1_000_000 + block * 10_000);
            block += 1;
            handle.telemetry_snapshot()
        };
        let idle = run(&handle);
        handle.set_playing(true)?;
        let started = run(&handle);
        assert!(started.transport_playing);
        assert_ne!(started.transport_revision, idle.transport_revision);
        assert_eq!(started.transport_start_us, 1_010_000);
        assert_eq!(run(&handle).transport_revision, started.transport_revision);
        // Repeating the present state is not a change.
        handle.set_playing(true)?;
        handle.set_playback_speed(1.)?;
        assert_eq!(run(&handle).transport_revision, started.transport_revision);
        // Now at 30 ms. B at 34.5 ms falls inside this block, seen in the next.
        handle.set_ab_loop(Some(AbLoopRange::new(10_000, 34_500, true)?))?;
        let looped = run(&handle);
        assert_eq!(looped.transport_start_us, 1_040_000);
        assert_eq!(looped.loop_range_us, Some((10_000, 34_500)));
        let wrapped = run(&handle);
        assert_eq!(wrapped.transport_revision, looped.transport_revision + 1);
        assert_eq!(wrapped.anchor_song_us, 15_500);
        assert_eq!(wrapped.transport_start_us, 1_044_500);
        handle.set_ab_loop(None)?;
        handle.seek_us(duration - 5_000)?;
        let ending = run(&handle);
        assert!(ending.transport_playing && !ending.is_playing);
        let ended = run(&handle);
        assert!(!ended.transport_playing);
        assert_eq!(ended.transport_revision, ending.transport_revision + 1);
        assert_eq!(run(&handle).transport_revision, ended.transport_revision);
        Ok(())
    }
}
