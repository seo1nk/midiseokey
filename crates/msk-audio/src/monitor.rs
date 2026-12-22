//! A single clock and scheduler feed both outputs. In split mode the callback
//! owns only a dry piano. The worker exclusively owns the loaded instruments,
//! effects and PCM producer until it returns them at a block boundary.
//! In direct mode the callback renders them, and the player hears each one.
mod crew;
mod listen;
mod parts;

pub(crate) use listen::Speaker;
pub use parts::NewPart;
use parts::{Parts, Slice};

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
/// Split, with the worker busy rendering a file.
const EXPORTING: u8 = 4;
const BLOCKS: usize = 32;
// The PCM reader writes files, so it needs seconds of slack rather than blocks.
// 5.4 s at 48 kHz or 1.3 s at 192 kHz, whatever the device buffer size.
const TAP_FRAMES: usize = 1 << 18;
const TAP_BLOCKS: usize = 1 << 13;

#[derive(Default)]
struct State {
    feed: Arc<crate::broadcast::Feed>,
    mode: AtomicU8,
    peaks: [AtomicU32; 2],
    raw_ms: AtomicU32,
    effective_ms: AtomicU32,
    warning: AtomicBool,
    limited: AtomicBool,
    parts: AtomicBool,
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

    fn set_parts(&self, any: bool) {
        self.parts.store(any, Ordering::Release);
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
pub struct MasterOutput {
    switch: TapSwitch,
    heads: Consumer<TapHead>,
    pcm: Consumer<f32>,
    _open: Option<TapGuard>,
}

impl MasterOutput {
    /// Returns the oldest available sub-block without waiting.
    pub fn try_read(&mut self) -> Option<MasterBlock> {
        let head = self.heads.pop().ok()?;
        let mut block = MasterBlock {
            start_frame: head.start_frame,
            frames: head.frames,
            left: [0.; MAX_PLUGIN_BLOCK_FRAMES],
            right: [0.; MAX_PLUGIN_BLOCK_FRAMES],
        };
        for channel in [&mut block.left, &mut block.right] {
            self.pcm
                .pop_entire_slice(&mut channel[..head.frames])
                .ok()?;
        }
        Some(block)
    }

    pub(crate) fn switch(&self) -> TapSwitch {
        self.switch.clone()
    }

    pub(crate) fn is_abandoned(&self) -> bool {
        self.heads.is_abandoned()
    }
}

/// Counts the takes that need PCM, so that one can start while another ends.
/// Nothing is copied while the count is zero.
#[derive(Clone, Default)]
pub(crate) struct TapSwitch(Arc<AtomicUsize>);

impl TapSwitch {
    pub fn open(&self) -> TapGuard {
        self.0.fetch_add(1, Ordering::Release);
        TapGuard(self.0.clone())
    }

    fn is_open(&self) -> bool {
        self.0.load(Ordering::Acquire) != 0
    }
}

pub(crate) struct TapGuard(Arc<AtomicUsize>);

impl Drop for TapGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// One post-effects chain, aligned with the full mix.
pub(crate) struct Stem {
    /// [`SHARED_STEM`], or new for every Part instrument.
    pub id: u64,
    pub output: MasterOutput,
}

pub(crate) const SHARED_STEM: u64 = 1;

struct TapHead {
    start_frame: u64,
    frames: usize,
}

struct Tap {
    switch: TapSwitch,
    heads: Producer<TapHead>,
    pcm: Producer<f32>,
}

impl Tap {
    fn new(switch: TapSwitch) -> (Self, MasterOutput) {
        let (heads, head_rx) = RingBuffer::new(TAP_BLOCKS);
        let (mut pcm, mut pcm_rx) = RingBuffer::new(TAP_FRAMES * 2);
        // Touch every page now. The callback must not be the first to do so.
        let mut page = [0f32; 4096];
        for _ in 0..TAP_FRAMES * 2 / page.len() {
            let _ = pcm.push_entire_slice(&page);
            let _ = pcm_rx.pop_entire_slice(&mut page);
        }
        (
            Self {
                switch: switch.clone(),
                heads,
                pcm,
            },
            MasterOutput {
                switch,
                heads: head_rx,
                pcm: pcm_rx,
                _open: None,
            },
        )
    }

    fn push(&mut self, state: &State, start_frame: u64, left: &[f32], right: &[f32]) {
        if !self.switch.is_open() || self.heads.is_abandoned() {
            return;
        }
        if self.heads.slots() == 0 || self.pcm.slots() < left.len() + right.len() {
            state.drops.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // Publish the header last so a reader never sees a partial block.
        let _ = self.pcm.push_entire_slice(left);
        let _ = self.pcm.push_entire_slice(right);
        let _ = self.heads.push(TapHead {
            start_frame,
            frames: left.len(),
        });
    }
}

pub(crate) struct Control {
    state: Arc<State>,
    output: Option<MasterOutput>,
    stems: Vec<Stem>,
    stem_switch: TapSwitch,
    /// Latest given out. The shared chain gets its own with the first Part.
    last_stem: u64,
    /// Whose instrument plays each routed channel, or zero.
    owners: [u64; 16],
    commands: Option<Producer<AudioCommand>>,
}

pub(crate) struct Monitor {
    local: crate::broadcast::Stage,
    state: Arc<State>,
    output: Option<Tap>,
    parts: Parts,
    split: Option<Box<Split>>,
}

pub(crate) fn pair() -> (Control, Monitor) {
    let state = Arc::<State>::default();
    let (tap, output) = Tap::new(TapSwitch::default());
    (
        Control {
            state: state.clone(),
            output: Some(output),
            stems: Vec::new(),
            stem_switch: TapSwitch::default(),
            last_stem: 0,
            owners: [0; 16],
            commands: None,
        },
        Monitor {
            local: Default::default(),
            state,
            output: Some(tap),
            parts: Parts::default(),
            split: None,
        },
    )
}

impl Control {
    pub fn take_output(&mut self) -> Option<MasterOutput> {
        let mut output = self.output.take()?;
        output._open = Some(output.switch.open());
        Some(output)
    }

    /// The same single reader, idle until its switch is opened.
    pub fn take_idle_output(&mut self) -> Option<MasterOutput> {
        self.output.take()
    }

    /// Readers of chains added since the last call.
    pub fn take_stems(&mut self) -> Vec<Stem> {
        std::mem::take(&mut self.stems)
    }

    pub fn status(&self, direct: &crate::AudioTelemetrySnapshot) -> MonitorStatus {
        let mode = self.state.mode.load(Ordering::Acquire);
        let split = matches!(mode, SPLIT | STOPPING | EXPORTING);
        // With several chains only their owner knows the slowest.
        let chains = split || self.state.parts.load(Ordering::Acquire);
        MonitorStatus {
            split,
            pending: matches!(mode, STARTING | STOPPING),
            master_peaks: {
                self.state
                    .peaks
                    .each_ref()
                    .map(|p| f32::from_bits(p.load(Ordering::Relaxed)))
            },
            master_alignment_limited: chains && self.state.limited.load(Ordering::Acquire),
            master_warning: if chains {
                self.state.warning.load(Ordering::Acquire)
            } else {
                direct.pdc_warning_active
            },
            master_raw_ms: if chains {
                f32::from_bits(self.state.raw_ms.load(Ordering::Relaxed))
            } else {
                direct.raw_pdc_ms()
            },
            master_effective_ms: if chains {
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
    ) -> Result<Option<Box<Split>>, AudioError> {
        match (self.state.mode.load(Ordering::Acquire), enable) {
            (DIRECT, false) | (SPLIT, true) => Ok(None),
            (SPLIT, false) => {
                self.state.mode.store(STOPPING, Ordering::Release);
                Ok(None)
            }
            (DIRECT, true) => {
                let (split, commands) = Split::new(rate, volume, self.state.clone())?;
                self.commands = Some(commands);
                self.state.mode.store(STARTING, Ordering::Release);
                Ok(Some(split))
            }
            _ => Err(AudioError::Stream("Monitor switch in progress".into())),
        }
    }

    /// The callback stops feeding the worker at once, so nothing overflows.
    pub fn export(&mut self, job: Box<crate::export::ExportJob>) -> Result<(), AudioError> {
        if self.state.mode.load(Ordering::Acquire) != SPLIT {
            return Err(AudioError::Stream(
                "The instruments are not free for an export".into(),
            ));
        }
        self.state.mode.store(EXPORTING, Ordering::Release);
        self.send_to_worker(AudioCommand::Export(job))
            .inspect_err(|_| self.state.mode.store(SPLIT, Ordering::Release))
    }

    pub fn cancel_start(&mut self) {
        self.state.mode.store(DIRECT, Ordering::Release);
        self.commands = None;
    }

    pub fn prepare_part(
        &self,
        rate: u32,
        channel: u8,
        arena: Option<SlotArena>,
    ) -> Result<(Box<NewPart>, Vec<Stem>), AudioError> {
        NewPart::prepare(rate, channel, arena, self.last_stem, &self.stem_switch)
    }

    pub fn part_accepted(&mut self, channel: u8, stems: Vec<Stem>) {
        let owner = stems.last().map_or(0, |stem| stem.id);
        self.last_stem = self.last_stem.max(owner);
        self.owners[usize::from(channel & 15)] = owner;
        self.stems.retain(|stem| !stem.output.is_abandoned());
        self.stems.extend(stems);
    }

    pub fn parts_moved(&mut self, to: &[u8; 16]) {
        let from = self.owners;
        for (owner, to) in from.into_iter().zip(to) {
            self.owners[usize::from(to & 15)] = owner;
        }
    }

    pub fn owners(&self) -> [u64; 16] {
        self.owners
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
    output: &mut Option<Tap>,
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
    if let Some(tap) = output {
        tap.push(state, start_frame, left, right);
    }
}

struct Rack {
    arena: SlotArena,
    parts: Parts,
    output: Option<Tap>,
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
    ear: listen::Ear,
}

impl Split {
    fn new(
        rate: u32,
        volume: f64,
        state: Arc<State>,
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
        let (speaker, ear) = listen::pair(rate);
        let worker = Worker {
            state,
            handoff: handoff.clone(),
            blocks: rx,
            events: event_rx,
            commands: command_rx,
            speaker,
        };
        thread::Builder::new()
            .name("msk-master".into())
            .spawn(move || worker.run())
            .map_err(|e| AudioError::Stream(e.to_string()))?;
        Ok((
            Box::new(Self {
                staging: Some(Box::new(Rack {
                    arena,
                    parts: Parts::default(),
                    output: None,
                })),
                handoff,
                blocks,
                events,
                ear,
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
            std::mem::swap(&mut self.parts, &mut rack.parts);
            rack.output = self.output.take();
            for p in &self.state.peaks {
                p.store(0, Ordering::Relaxed);
            }
            rack.parts.update(&mut rack.arena, &self.state);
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
            std::mem::swap(&mut self.parts, &mut rack.parts);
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
        self.parts.reset();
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

    /// Applies a change to the rack the callback owns.
    pub fn command(&mut self, arena: &mut SlotArena, cmd: AudioCommand) -> Option<AudioGarbage> {
        self.parts.command(arena, cmd, &self.state)
    }

    /// Off the callback only. Part instruments were prepared for one rate.
    pub fn drop_parts(&mut self, arena: &mut SlotArena) {
        self.parts.clear();
        self.parts.update(arena, &self.state);
    }

    /// Plug-in delay of what the player hears first.
    pub fn local_pdc(&self, arena: &SlotArena) -> crate::PdcStatus {
        self.parts.fastest(arena)
    }

    /// Renders one slice for the player and passes it on to Master.
    pub fn process(
        &mut self,
        arena: &mut SlotArena,
        l: &mut [f32],
        r: &mut [f32],
        events: &[SampleAccurateEvent],
        t: ProcessTransportContext,
        gains: &[[f32; 2]; 16],
    ) {
        if let Some(split) = &mut self.split {
            arena.process_subblock(l, r, events, &t);
            split.ear.mix(l, r);
            self.route(l.len(), events, t, gains);
            return;
        }
        let start = t.continuous_time_samples as u64;
        let epoch = self.state.feed.epoch();
        if !self.parts.any() {
            self.parts.track(events);
            arena.process_subblock(l, r, events, &t);
            publish(&self.state, &mut self.output, start, epoch, l, r);
            return;
        }
        self.parts.update(arena, &self.state);
        let mut left = [0.; MAX_PLUGIN_BLOCK_FRAMES];
        let mut right = [0.; MAX_PLUGIN_BLOCK_FRAMES];
        let frames = l.len();
        let (left, right) = (&mut left[..frames], &mut right[..frames]);
        let slice = Slice {
            events,
            transport: &t,
            gains: *gains,
        };
        self.parts
            .render(None, arena, &slice, Some([l, r]), left, right);
        publish(&self.state, &mut self.output, start, epoch, left, right);
        self.parts.publish(&self.state, start, Ok(frames));
    }

    fn route(
        &mut self,
        frames: usize,
        events: &[SampleAccurateEvent],
        t: ProcessTransportContext,
        gains: &[[f32; 2]; 16],
    ) {
        let Some(split) = &mut self.split else { return };
        if self.state.mode.load(Ordering::Acquire) != SPLIT {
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
            frames,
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
    state: Arc<State>,
    handoff: Arc<Handoff>,
    blocks: Consumer<Header>,
    events: Consumer<SampleAccurateEvent>,
    commands: Consumer<AudioCommand>,
    speaker: Speaker,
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
        self.render(&mut rack);
        if !self.blocks.is_abandoned() {
            rack.arena.reset_all();
            rack.parts.reset();
            self.handoff.returned.store(Some(rack));
        } else {
            drop(rack);
        }
    }

    fn export(&mut self, job: crate::export::ExportJob, rack: &mut Rack) {
        let ending = job.run(&mut rack.arena, &mut self.speaker, || {
            !self.blocks.is_abandoned()
        });
        // Keys may have been released meanwhile, so nothing may still be held.
        rack.parts.reset();
        while let Ok(block) = self.blocks.pop() {
            if let Ok(events) = self.events.read_chunk(block.events) {
                events.commit_all();
            }
        }
        self.state.mode.store(SPLIT, Ordering::Release);
        ending.tell();
    }

    fn stale(&self, block: &Header, rack: &mut Rack) -> bool {
        if block.generation == self.handoff.generation.load(Ordering::Acquire) {
            return false;
        }
        if block.generation >= self.handoff.panic_boundary.load(Ordering::Relaxed) {
            self.state.drops.fetch_add(1, Ordering::Relaxed);
        } else {
            // All notes off cancels pending sound deliberately. A recording
            // keeps that silence instead of reporting lost audio.
            let silence = &[0.; MAX_PLUGIN_BLOCK_FRAMES][..block.frames];
            let start = block.transport.continuous_time_samples as u64;
            if let Some(tap) = &mut rack.output {
                tap.push(&self.state, start, silence, silence);
            }
            rack.parts.publish(&self.state, start, Err(silence));
        }
        true
    }

    fn render(&mut self, rack: &mut Rack) {
        let mut left = [0.; MAX_PLUGIN_BLOCK_FRAMES];
        let mut right = [0.; MAX_PLUGIN_BLOCK_FRAMES];
        let mut scratch = [SampleAccurateEvent::note_on(0, 0, 0, 0.);
            crate::engine::BLOCK_EVENT_SCRATCH_CAPACITY];
        let mut generation = 0;
        let mut crew = None;
        while !self.blocks.is_abandoned() {
            let stopping = self.state.mode.load(Ordering::Acquire) == STOPPING;
            for _ in 0..self.commands.slots() {
                if let Ok(cmd) = self.commands.pop() {
                    if let AudioCommand::Export(job) = cmd {
                        self.export(*job, rack);
                        continue;
                    }
                    drop(rack.parts.command(&mut rack.arena, cmd, &self.state));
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
            if self.stale(&block, rack) {
                continue;
            }
            if block.generation != generation {
                rack.arena.reset_all();
                rack.parts.reset();
                generation = block.generation;
            }
            let l = &mut left[..block.frames];
            let r = &mut right[..block.frames];
            // The mixer sets what the player hears. Only a shared built-in piano
            // still follows it, as it does in Direct.
            let gains = if rack.parts.any() {
                [[1.; 2]; 16]
            } else {
                block.gains
            };
            rack.arena.set_hardware_mix(&gains);
            let slice = Slice {
                events,
                transport: &block.transport,
                gains,
            };
            if crew.is_none() && rack.parts.any() {
                crew = Some(crew::Crew::new());
            }
            rack.parts
                .render(crew.as_ref(), &mut rack.arena, &slice, None, l, r);
            if self.stale(&block, rack) {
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
            let start = block.transport.continuous_time_samples as u64;
            rack.parts.publish(&self.state, start, Ok(block.frames));
        }
    }
}
