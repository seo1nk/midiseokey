//! A single clock and scheduler feed both outputs. In split mode the callback
//! owns only a dry piano. The worker exclusively owns the loaded instrument,
//! effects and PCM producer until it returns them at a block boundary.
mod parts;

use crate::{AudioCommand, AudioError, AudioGarbage, PluginSlot, ScopedDenormalGuard, SlotArena};
use crossbeam_utils::atomic::AtomicCell;
use msk_plugin::{
    BuiltInPianoProcessor, MAX_PLUGIN_BLOCK_FRAMES, ProcessTransportContext,
    RealtimeAudioProcessor, SampleAccurateEvent, piano::PIANO_PARAM_VOLUME,
};
use rtrb::{Consumer, Producer, RingBuffer};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

const DIRECT: u8 = 0;
const STARTING: u8 = 1;
const SPLIT: u8 = 2;
const STOPPING: u8 = 3;
const BLOCKS: usize = 32;

#[derive(Default)]
struct State {
    feed: Arc<crate::broadcast::Feed>,
    mode: AtomicU8,
    tapped: AtomicBool,
    peaks: [AtomicU32; 2],
    raw_ms: AtomicU32,
    effective_ms: AtomicU32,
    warning: AtomicBool,
    limited: AtomicBool,
    drops: AtomicU64,
    workers: AtomicUsize,
}

impl State {
    fn update_pdc(&self, raw_ms: f32, effective_ms: f32, warning: bool, limited: bool) {
        self.raw_ms.store(raw_ms.to_bits(), Ordering::Relaxed);
        self.effective_ms
            .store(effective_ms.to_bits(), Ordering::Relaxed);
        self.limited.store(limited, Ordering::Release);
        self.warning.store(warning || limited, Ordering::Release);
    }
}

/// Output state at the latest render boundary.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MonitorStatus {
    /// The local output currently renders the dry piano.
    pub split: bool,
    /// A handoff has been requested and has not finished.
    pub pending: bool,
    /// Last completed post-effects block, linear left/right amplitudes.
    pub master_peaks: [f32; 2],
    /// Largest reported Master chain latency before live FX bypass.
    pub master_raw_ms: f32,
    /// Largest active Master chain latency after bypass.
    pub master_effective_ms: f32,
    /// Whether the full Master chain exceeds the warning threshold.
    pub master_warning: bool,
    /// Master is silent because the delay spread exceeds the prepared capacity.
    pub master_alignment_limited: bool,
    /// Master sub-blocks lost to worker overload or a full output queue.
    pub dropped_blocks: u64,
}

/// One post-effects stereo sub-block, including its location on the audio clock.
pub struct MasterBlock {
    /// First frame relative to the current engine sample rate epoch.
    pub start_frame: u64,
    frames: usize,
    left: [f32; MAX_PLUGIN_BLOCK_FRAMES],
    right: [f32; MAX_PLUGIN_BLOCK_FRAMES],
}

impl MasterBlock {
    /// Valid left samples.
    pub fn left(&self) -> &[f32] {
        &self.left[..self.frames]
    }
    /// Valid right samples.
    pub fn right(&self) -> &[f32] {
        &self.right[..self.frames]
    }
}

/// Single non-blocking PCM reader. Frame gaps identify dropped output.
pub struct MasterOutput(Consumer<MasterBlock>);

impl MasterOutput {
    /// Returns the oldest available sub-block without waiting.
    pub fn try_read(&mut self) -> Option<MasterBlock> {
        self.0.pop().ok()
    }
}

pub(crate) struct Control {
    state: Arc<State>,
    output: Option<MasterOutput>,
    commands: Option<Producer<AudioCommand>>,
}

pub(crate) struct Monitor {
    local: crate::broadcast::Stage,
    state: Arc<State>,
    output: Option<Producer<MasterBlock>>,
    split: Option<Box<Split>>,
}

pub(crate) fn pair() -> (Control, Monitor) {
    let state = Arc::<State>::default();
    let (tx, rx) = RingBuffer::new(BLOCKS);
    (
        Control {
            state: state.clone(),
            output: Some(MasterOutput(rx)),
            commands: None,
        },
        Monitor {
            local: Default::default(),
            state,
            output: Some(tx),
            split: None,
        },
    )
}

impl Control {
    pub fn take_output(&mut self) -> Option<MasterOutput> {
        let output = self.output.take()?;
        self.state.tapped.store(true, Ordering::Release);
        Some(output)
    }

    pub fn status(&self, direct: &crate::AudioTelemetrySnapshot) -> MonitorStatus {
        let mode = self.state.mode.load(Ordering::Acquire);
        let split = matches!(mode, SPLIT | STOPPING);
        MonitorStatus {
            split,
            pending: matches!(mode, STARTING | STOPPING),
            master_peaks: {
                self.state
                    .peaks
                    .each_ref()
                    .map(|p| f32::from_bits(p.load(Ordering::Relaxed)))
            },
            master_alignment_limited: split && self.state.limited.load(Ordering::Acquire),
            master_warning: if split {
                self.state.warning.load(Ordering::Acquire)
            } else {
                direct.pdc_warning_active
            },
            master_raw_ms: if split {
                f32::from_bits(self.state.raw_ms.load(Ordering::Relaxed))
            } else {
                direct.raw_pdc_ms()
            },
            master_effective_ms: if split {
                f32::from_bits(self.state.effective_ms.load(Ordering::Relaxed))
            } else {
                direct.effective_pdc_ms()
            },
            dropped_blocks: self.state.drops.load(Ordering::Relaxed),
        }
    }

    pub fn prepare(
        &mut self,
        enable: bool,
        rate: u32,
        volume: f64,
        parts: Vec<(u8, SlotArena)>,
    ) -> Result<Option<Box<Split>>, AudioError> {
        match (self.state.mode.load(Ordering::Acquire), enable) {
            (SPLIT, true) if !parts.is_empty() => Err(AudioError::InvalidRoutingPlan(
                "Return to Direct before changing Master parts".into(),
            )),
            (DIRECT, false) | (SPLIT, true) => Ok(None),
            (SPLIT, false) => {
                self.state.mode.store(STOPPING, Ordering::Release);
                Ok(None)
            }
            (DIRECT, true) => {
                let (split, commands) = Split::new(
                    rate,
                    volume,
                    self.state.clone(),
                    parts::Parts::new(rate, parts)?,
                )?;
                self.commands = Some(commands);
                self.state.mode.store(STARTING, Ordering::Release);
                Ok(Some(split))
            }
            _ => Err(AudioError::Stream("Monitor switch in progress".into())),
        }
    }

    pub fn cancel_start(&mut self) {
        self.state.mode.store(DIRECT, Ordering::Release);
        self.commands = None;
    }

    pub fn uses_worker(&self) -> Result<bool, AudioError> {
        // Only the control thread can request a handoff. Once STOPPING is
        // excluded the destination remains stable through the following push.
        match self.state.mode.load(Ordering::Acquire) {
            STOPPING => Err(AudioError::Stream("Monitor switch in progress".into())),
            DIRECT => Ok(false),
            _ => Ok(true),
        }
    }

    pub fn send_to_worker(&mut self, cmd: AudioCommand) -> Result<(), AudioError> {
        let tx = self.commands.as_mut().ok_or(AudioError::Offline)?;
        if tx.is_abandoned() {
            return Err(AudioError::Offline);
        }
        tx.push(cmd).map_err(|_| AudioError::CommandQueueFull)
    }

    pub fn shutdown_waiter(&self) -> impl FnOnce() + Send + 'static {
        let state = self.state.clone();
        move || {
            while state.workers.load(Ordering::Acquire) != 0 {
                thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

fn publish(
    state: &State,
    output: &mut Option<Producer<MasterBlock>>,
    start_frame: u64,
    output_epoch: u64,
    left: &[f32],
    right: &[f32],
) {
    for (peak, channel) in state.peaks.iter().zip([left, right]) {
        let value = channel.iter().fold(0f32, |v, s| v.max(s.abs()));
        peak.store(value.to_bits(), Ordering::Relaxed);
    }
    state
        .feed
        .publish_for(output_epoch, start_frame, left, right);
    if !state.tapped.load(Ordering::Acquire) {
        return;
    }
    let Some(tx) = output else { return };
    if tx.is_abandoned() {
        return;
    }
    if tx.slots() == 0 {
        state.drops.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let frames = left.len();
    let mut block = MasterBlock {
        start_frame,
        frames,
        left: [0.; MAX_PLUGIN_BLOCK_FRAMES],
        right: [0.; MAX_PLUGIN_BLOCK_FRAMES],
    };
    block.left[..frames].copy_from_slice(left);
    block.right[..frames].copy_from_slice(right);
    let _ = tx.push(block);
}

struct Rack {
    arena: SlotArena,
    output: Option<Producer<MasterBlock>>,
}

#[derive(Default)]
struct Handoff {
    incoming: AtomicCell<Option<Box<Rack>>>,
    returned: AtomicCell<Option<Box<Rack>>>,
    generation: AtomicU64,
    panic_boundary: AtomicU64,
}

const _: () = assert!(AtomicCell::<Option<Box<Rack>>>::is_lock_free());

struct Header {
    transport: ProcessTransportContext,
    frames: usize,
    events: usize,
    generation: u64,
    output_epoch: u64,
    gains: [[f32; 2]; 16],
}

/// Prepared on the control thread. The box and both queues retire via the GC.
pub struct Split {
    staging: Option<Box<Rack>>,
    handoff: Arc<Handoff>,
    blocks: Producer<Header>,
    events: Producer<SampleAccurateEvent>,
}

impl Split {
    fn new(
        rate: u32,
        volume: f64,
        state: Arc<State>,
        parts: parts::Parts,
    ) -> Result<(Box<Self>, Producer<AudioCommand>), AudioError> {
        let mut piano = Box::new(BuiltInPianoProcessor::new());
        piano.prepare(f64::from(rate), MAX_PLUGIN_BLOCK_FRAMES)?;
        piano.set_parameter(PIANO_PARAM_VOLUME, volume);
        let mut arena = SlotArena::new(rate, crate::DEFAULT_PDC_WARNING_THRESHOLD_MS);
        arena.insert_slot(0, Box::new(PluginSlot::new(piano)), None)?;
        let (blocks, rx) = RingBuffer::new(BLOCKS);
        let (events, event_rx) = RingBuffer::new(crate::engine::BLOCK_EVENT_SCRATCH_CAPACITY * 4);
        let (commands, command_rx) = RingBuffer::new(crate::DEFAULT_COMMAND_QUEUE_CAPACITY);
        let handoff = Arc::<Handoff>::default();
        let worker = Worker {
            parts,
            state,
            handoff: handoff.clone(),
            blocks: rx,
            events: event_rx,
            commands: command_rx,
        };
        thread::Builder::new()
            .name("msk-master".into())
            .spawn(move || worker.run())
            .map_err(|e| AudioError::Stream(e.to_string()))?;
        Ok((
            Box::new(Self {
                staging: Some(Box::new(Rack {
                    arena,
                    output: None,
                })),
                handoff,
                blocks,
                events,
            }),
            commands,
        ))
    }
}

impl Monitor {
    pub fn feed(&self) -> Arc<crate::broadcast::Feed> {
        self.state.feed.clone()
    }

    pub fn begin_block(&self, frames: usize) {
        self.state.feed.begin_block(frames);
    }

    /// Engine time of stream frame zero, measured at the current block.
    pub fn set_clock(&self, anchor_us: u64, frame: i64, rate: u32) {
        self.state.feed.set_clock(anchor_us, frame, rate);
    }

    pub fn local(&mut self, rate: u32, left: &mut [f32], right: &mut [f32]) -> [f32; 2] {
        self.state.feed.local(&mut self.local, rate, left, right)
    }

    pub fn active(&self) -> bool {
        self.split.is_some()
    }

    pub fn start(&mut self, mut split: Box<Split>, arena: &mut SlotArena) {
        if let Some(mut rack) = split.staging.take() {
            std::mem::swap(arena, &mut rack.arena);
            rack.output = self.output.take();
            for p in &self.state.peaks {
                p.store(0, Ordering::Relaxed);
            }
            let pdc = rack.arena.pdc_status();
            self.state.update_pdc(
                pdc.raw_pdc_ms,
                pdc.effective_pdc_ms,
                pdc.warning_active,
                false,
            );
            self.state.workers.fetch_add(1, Ordering::Release);
            split.handoff.incoming.store(Some(rack));
            self.split = Some(split);
            self.state.mode.store(SPLIT, Ordering::Release);
        }
    }

    pub fn poll_return(&mut self, arena: &mut SlotArena, garbage: &mut Producer<AudioGarbage>) {
        if self.state.mode.load(Ordering::Acquire) != STOPPING {
            return;
        }
        let Some(split) = &self.split else { return };
        let Ok(slot) = garbage.write_chunk_uninit(1) else {
            return;
        };
        if let Some(mut rack) = split.handoff.returned.take() {
            std::mem::swap(arena, &mut rack.arena);
            self.output = rack.output.take();
            if let Some(mut retired) = self.split.take() {
                retired.staging = Some(rack);
                slot.fill_from_iter([AudioGarbage::Monitor(retired)]);
            }
            self.state.mode.store(DIRECT, Ordering::Release);
        }
    }

    pub fn reset(&mut self) {
        self.local = Default::default();
        self.state.feed.reset();
        if let Some(split) = &self.split {
            let next = split
                .handoff
                .generation
                .load(Ordering::Relaxed)
                .wrapping_add(1);
            split.handoff.panic_boundary.store(next, Ordering::Relaxed);
            split.handoff.generation.store(next, Ordering::Release);
        }
    }

    pub fn route(
        &mut self,
        l: &[f32],
        r: &[f32],
        events: &[SampleAccurateEvent],
        t: ProcessTransportContext,
        gains: &[[f32; 2]; 16],
    ) {
        let Some(split) = &mut self.split else {
            publish(
                &self.state,
                &mut self.output,
                t.continuous_time_samples as u64,
                self.state.feed.epoch(),
                l,
                r,
            );
            return;
        };
        if self.state.mode.load(Ordering::Acquire) == STOPPING {
            return;
        }
        // Only the callback can reduce free space. Commit the header last so the
        // worker never sees a partial slice, even when a burst fills either FIFO.
        if split.blocks.slots() == 0 || split.events.push_entire_slice(events).is_err() {
            split.handoff.generation.fetch_add(1, Ordering::Release);
            self.state.feed.invalidate();
            self.state.drops.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let _ = split.blocks.push(Header {
            transport: t,
            frames: l.len(),
            events: events.len(),
            gains: *gains,
            generation: split.handoff.generation.load(Ordering::Relaxed),
            output_epoch: self.state.feed.epoch(),
        });
    }
}

// A control-thread collector can wait for native plug-in retirement on quit.
// Always release its count, including during a Rust processor unwind.
struct ActiveWorker(Arc<State>);

impl Drop for ActiveWorker {
    fn drop(&mut self) {
        self.0.workers.fetch_sub(1, Ordering::Release);
    }
}

struct Worker {
    parts: parts::Parts,
    state: Arc<State>,
    handoff: Arc<Handoff>,
    blocks: Consumer<Header>,
    events: Consumer<SampleAccurateEvent>,
    commands: Consumer<AudioCommand>,
}

impl Worker {
    fn run(mut self) {
        let _guard = ScopedDenormalGuard::new();
        let mut rack = loop {
            if let Some(rack) = self.handoff.incoming.take() {
                break rack;
            }
            if self.blocks.is_abandoned() {
                // The callback may have handed off just before shutdown.
                let Some(rack) = self.handoff.incoming.take() else {
                    return;
                };
                break rack;
            }
            thread::sleep(Duration::from_micros(250));
        };
        let _active = ActiveWorker(self.state.clone());
        self.parts.begin(&mut rack.arena, &self.state);
        self.render(&mut rack);
        // Finish retiring independent processors before releasing the shutdown waiter.
        drop(self.parts);
        if !self.blocks.is_abandoned() {
            rack.arena.reset_all();
            self.handoff.returned.store(Some(rack));
        } else {
            drop(rack);
        }
    }

    fn stale(&self, block: &Header) -> bool {
        if block.generation == self.handoff.generation.load(Ordering::Acquire) {
            return false;
        }
        // All notes off cancels pending sound deliberately.
        if block.generation >= self.handoff.panic_boundary.load(Ordering::Relaxed) {
            self.state.drops.fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    fn render(&mut self, rack: &mut Rack) {
        let mut left = [0.; MAX_PLUGIN_BLOCK_FRAMES];
        let mut right = [0.; MAX_PLUGIN_BLOCK_FRAMES];
        let mut scratch = [SampleAccurateEvent::note_on(0, 0, 0, 0.);
            crate::engine::BLOCK_EVENT_SCRATCH_CAPACITY];
        let mut generation = 0;
        while !self.blocks.is_abandoned() {
            let stopping = self.state.mode.load(Ordering::Acquire) == STOPPING;
            for _ in 0..self.commands.slots() {
                if let Ok(cmd) = self.commands.pop() {
                    self.parts.command(&mut rack.arena, cmd, &self.state);
                }
            }
            if stopping {
                break;
            }
            let Ok(block) = self.blocks.pop() else {
                thread::sleep(Duration::from_micros(250));
                continue;
            };
            let events = &mut scratch[..block.events];
            if self.events.pop_entire_slice(events).is_err() {
                break;
            }
            if self.stale(&block) {
                continue;
            }
            if block.generation != generation {
                rack.arena.reset_all();
                self.parts.reset();
                generation = block.generation;
            }
            let l = &mut left[..block.frames];
            let r = &mut right[..block.frames];
            self.parts.render(&mut rack.arena, &block, events, l, r);
            if self.stale(&block) {
                continue;
            }
            publish(
                &self.state,
                &mut rack.output,
                block.transport.continuous_time_samples as u64,
                block.output_epoch,
                l,
                r,
            );
        }
    }
}
