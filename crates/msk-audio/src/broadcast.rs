//! Independent physical outputs. Only Master PCM crosses into the second
//! device's callback. The two devices never wait on each other's clocks.
use crate::{AudioError, CpalAudioStream, OutputSettings};
use cpal::traits::{DeviceTrait, StreamTrait};
use crossbeam_utils::atomic::AtomicCell;
use rtrb::{Consumer, Producer, RingBuffer};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// Final hardware sends. These controls do not change the instrument or FX.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputBus {
    /// Local headphones or speakers.
    Monitor,
    /// Independent device for a loopback or virtual audio cable.
    Master,
}

/// Meter and health of one device, after mute, output level and test tone.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct OutputLevels {
    /// Linear output gain, 0 to 100 percent.
    pub gain_percent: u8,
    /// Silence this device only.
    pub muted: bool,
    /// Left and right peak amplitudes with a short meter release.
    pub peaks: [f32; 2],
    /// Device errors or discarded input blocks.
    pub errors: u64,
    /// Callbacks that ran out of Master samples after priming.
    pub underruns: u64,
    /// The independent output driver reported a stream failure.
    pub failed: bool,
}

#[derive(Default)]
struct Bus {
    gain: AtomicU8,
    mute: AtomicBool,
    test: AtomicBool,
    peaks: [AtomicU32; 2],
    errors: AtomicU64,
    underruns: AtomicU64,
    failed: AtomicBool,
    clock: msk_midi::MonotonicClock,
    callback_us: AtomicU64,
    ready: AtomicBool,
    armed: AtomicBool,
    latency_us: AtomicU32,
}

const CALLBACK_TIMEOUT_US: u64 = 2_000_000;
/// Longer delays mean that the two clocks no longer describe the same stream.
const MAX_LATENCY_US: f64 = 2_000_000.;
/// Follow a skipped or restarted queue at once instead of gliding to it.
const LATENCY_JUMP_US: f64 = 20_000.;

impl Bus {
    fn fail(&self) {
        if !self.failed.swap(true, Ordering::AcqRel) {
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
        self.armed.store(false, Ordering::Release);
        self.test.store(false, Ordering::Release);
    }

    // Some drivers stop calling the stream without delivering an error. Latch
    // the failure even if a callback eventually resumes after a long gap.
    fn check_at(&self, now: u64) {
        let last = self.callback_us.load(Ordering::Acquire);
        if self.ready.load(Ordering::Acquire) && now.saturating_sub(last) > CALLBACK_TIMEOUT_US {
            self.fail();
        }
    }

    fn heartbeat(&self) {
        let now = self.clock.now_us();
        self.check_at(now);
        self.callback_us.store(now, Ordering::Release);
        self.ready.store(true, Ordering::Release);
    }

    fn new(gain: u8, muted: bool, clock: msk_midi::MonotonicClock) -> Self {
        Self {
            gain: AtomicU8::new(gain),
            mute: AtomicBool::new(muted),
            clock,
            ..Self::default()
        }
    }

    fn levels(&self) -> OutputLevels {
        let failed = self.failed.load(Ordering::Acquire);
        OutputLevels {
            gain_percent: self.gain.load(Ordering::Relaxed),
            muted: self.mute.load(Ordering::Relaxed),
            peaks: if failed {
                [0.; 2]
            } else {
                self.peaks
                    .each_ref()
                    .map(|p| f32::from_bits(p.load(Ordering::Relaxed)))
            },
            errors: self.errors.load(Ordering::Relaxed),
            underruns: self.underruns.load(Ordering::Relaxed),
            failed,
        }
    }

    fn test(&self) -> Result<(), AudioError> {
        if self.failed.load(Ordering::Acquire) {
            return Err(AudioError::Offline);
        }
        if self.mute.load(Ordering::Relaxed) || self.gain.load(Ordering::Relaxed) == 0 {
            return Err(AudioError::Stream(
                "Unmute this output and raise its volume to test it.".into(),
            ));
        }
        self.test.store(true, Ordering::Release);
        Ok(())
    }
}

// Tone generation is local to the selected callback. A short fade on both
// edges avoids clicks. It never enters Master PCM, the note scheduler or MIDI.
#[derive(Default)]
pub(crate) struct Stage {
    tone_left: u32,
    peaks: [f32; 2],
}

impl Stage {
    fn process(&mut self, bus: &Bus, rate: u32, left: &mut [f32], right: &mut [f32]) -> [f32; 2] {
        let muted = bus.mute.load(Ordering::Acquire);
        let gain = if muted {
            0.
        } else {
            f32::from(bus.gain.load(Ordering::Relaxed)) * 0.01
        };
        let duration = rate / 4;
        if bus.test.swap(false, Ordering::Acquire) {
            self.tone_left = duration;
        }
        if gain == 0. {
            self.tone_left = 0;
        }
        let mut peak = [0f32; 2];
        for (l, r) in left.iter_mut().zip(right) {
            let tone = if self.tone_left > 0 {
                let n = duration.saturating_sub(self.tone_left);
                let ramp = ((n.min(self.tone_left) as f32 * 100.) / rate as f32).min(1.);
                self.tone_left -= 1;
                0.05 * ramp * (std::f32::consts::TAU * 440. * n as f32 / rate as f32).sin()
            } else {
                0.
            };
            let sample = |x: f32| if x.is_finite() { (x + tone) * gain } else { 0. };
            *l = sample(*l);
            *r = sample(*r);
            peak[0] = peak[0].max(l.abs());
            peak[1] = peak[1].max(r.abs());
            // Beyond full scale, Windows would turn everything down for a moment,
            // new notes included.
            *l = l.clamp(-1., 1.);
            *r = r.clamp(-1., 1.);
        }
        let decay = if gain == 0. {
            0.
        } else {
            (-(left.len() as f32) / (0.22 * rate as f32)).exp()
        };
        for (i, &p) in peak.iter().enumerate() {
            self.peaks[i] = p.max(self.peaks[i] * decay);
            bus.peaks[i].store(self.peaks[i].to_bits(), Ordering::Relaxed);
        }
        peak
    }
}

const CAPACITY: usize = 32_768;

#[derive(Clone, Copy, Default)]
struct Frame {
    generation: u64,
    /// Position on the engine's stream clock.
    index: u64,
    pcm: [f32; 2],
}

struct Sender {
    tx: Producer<Frame>,
    bus: Arc<Bus>,
}

/// None means the slot is briefly owned by a callback or by the control
/// thread. An empty boxed option means the broadcast send is disabled.
type Slot = Option<Box<Option<Sender>>>;
const _: () = assert!(AtomicCell::<Slot>::is_lock_free());

pub(crate) struct Feed {
    local: Bus,
    enabled: AtomicBool,
    slot: AtomicCell<Slot>,
    reset: AtomicU64,
    source_frames: AtomicU32,
    /// Engine time of stream frame zero, as f64 bits. NaN before the first block.
    clock_zero_us: AtomicU64,
}

impl Default for Feed {
    fn default() -> Self {
        Self {
            local: Bus::new(100, false, Default::default()),
            enabled: AtomicBool::new(false),
            slot: AtomicCell::new(Some(Box::new(None))),
            reset: AtomicU64::new(0),
            source_frames: AtomicU32::new(0),
            clock_zero_us: AtomicU64::new(f64::NAN.to_bits()),
        }
    }
}

impl Feed {
    pub fn local(&self, stage: &mut Stage, rate: u32, l: &mut [f32], r: &mut [f32]) -> [f32; 2] {
        stage.process(&self.local, rate, l, r)
    }

    pub fn begin_block(&self, frames: usize) {
        self.source_frames.store(frames as u32, Ordering::Relaxed);
    }

    /// Relate engine frames to monotonic time. Follows the Monitor's real rate.
    pub fn set_clock(&self, anchor_us: u64, frame: i64, rate: u32) {
        let zero = anchor_us as f64 - frame as f64 * 1e6 / f64::from(rate);
        self.clock_zero_us.store(zero.to_bits(), Ordering::Release);
    }

    pub fn reset(&self) {
        self.local.test.store(false, Ordering::Release);
        self.reset.fetch_add(1, Ordering::Release);
    }

    pub fn epoch(&self) -> u64 {
        self.reset.load(Ordering::Acquire)
    }

    pub fn invalidate(&self) {
        self.reset.fetch_add(1, Ordering::Release);
    }

    #[cfg(test)]
    fn publish(&self, left: &[f32], right: &[f32]) {
        self.publish_for(self.epoch(), 0, left, right);
    }

    pub fn publish_for(&self, generation: u64, start: u64, left: &[f32], right: &[f32]) {
        if !self.enabled.load(Ordering::Acquire) {
            return;
        }
        let Some(mut slot) = self.slot.take() else {
            return;
        };
        if let Some(send) = slot.as_mut()
            && generation == self.epoch()
            && !send.bus.failed.load(Ordering::Acquire)
        {
            match send.tx.write_chunk_uninit(left.len()) {
                Ok(chunk) => {
                    chunk.fill_from_iter((start..).zip(left.iter().zip(right)).map(
                        |(index, (&l, &r))| Frame {
                            generation,
                            index,
                            pcm: [l, r],
                        },
                    ));
                }
                Err(_) => {
                    // A resumed consumer must never drain seconds-old music.
                    self.invalidate();
                    send.bus.errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        self.slot.store(Some(slot));
    }

    // Only the control thread waits. Candidate callbacks stay silent until
    // startup succeeds, and an unsuccessful switch preserves the old output.
    fn replace(&self, next: Option<Sender>) -> Result<(), AudioError> {
        let start = Instant::now();
        let mut slot = loop {
            if let Some(slot) = self.slot.take() {
                break slot;
            }
            if start.elapsed() > Duration::from_millis(50) {
                return Err(AudioError::Stream("Master busy. Try again.".into()));
            }
            thread::yield_now();
        };
        if let Some(candidate) = &next {
            candidate.bus.check_at(candidate.bus.clock.now_us());
            if candidate.bus.failed.load(Ordering::Acquire) {
                self.slot.store(Some(slot));
                return Err(AudioError::Stream(
                    "Master stopped before startup completed.".into(),
                ));
            }
        }
        self.invalidate();
        if let Some(old) = slot.as_ref() {
            old.bus.armed.store(false, Ordering::Release);
        }
        let old = std::mem::replace(&mut *slot, next);
        if let Some(next) = slot.as_ref() {
            next.bus.armed.store(true, Ordering::Release);
        }
        let enabled = slot.is_some();
        self.slot.store(Some(slot));
        self.enabled.store(enabled, Ordering::Release);
        drop(old);
        Ok(())
    }
}

struct Reader {
    rx: Consumer<Frame>,
    bus: Arc<Bus>,
    feed: Arc<Feed>,
    generation: u64,
    primed: bool,
    /// Smoothed delay from an engine block to its sound. None until measured.
    latency_us: Option<f64>,
    servo: drift::Servo,
    kernel: drift::Kernel,
    /// Input frames per output frame. Exactly one passes PCM through untouched.
    step: f64,
    /// Fraction of a frame already played from the head of the queue.
    phase: f64,
    history: [[f32; 2]; drift::BEFORE],
    stage: Stage,
}

fn channel(feed: Arc<Feed>, bus: Arc<Bus>) -> (Sender, Reader) {
    let (tx, rx) = RingBuffer::new(CAPACITY);
    (
        Sender {
            tx,
            bus: bus.clone(),
        },
        Reader {
            rx,
            bus,
            generation: feed.reset.load(Ordering::Acquire),
            feed,
            primed: false,
            latency_us: None,
            servo: Default::default(),
            kernel: drift::Kernel::new(),
            step: 1.,
            phase: 0.,
            history: Default::default(),
            stage: Stage::default(),
        },
    )
}

impl Reader {
    fn target(&self, frames: usize, rate: u32) -> usize {
        let source = self.feed.source_frames.load(Ordering::Relaxed) as usize;
        (frames * 2)
            .max(source + frames)
            .max(rate as usize / 100)
            .min(CAPACITY / 2)
    }

    /// Forget the learned delay whenever the queue starts over or skips.
    fn restart_clock(&mut self) {
        self.latency_us = None;
        self.servo = Default::default();
        self.step = 1.;
        self.phase = 0.;
        self.history = Default::default();
    }

    /// Date the engine frame at the head of this output buffer. Comparing its
    /// engine time with its playback time covers the worker, the queue and the
    /// driver together, without adding up estimates.
    fn track(
        &mut self,
        head: Option<f64>,
        now_us: u64,
        frames: usize,
        rate: u32,
        delay: Option<Duration>,
    ) {
        let rate_hz = f64::from(rate);
        let driver_us = delay
            .filter(|d| !d.is_zero())
            .map_or(frames as f64 * 1e6 / rate_hz, |d| d.as_secs_f64() * 1e6);
        let zero_us = f64::from_bits(self.feed.clock_zero_us.load(Ordering::Acquire));
        let measured = head
            .map(|index| now_us as f64 + driver_us - zero_us - index * 1e6 / rate_hz)
            .filter(|us| (0. ..MAX_LATENCY_US).contains(us));
        let latency = if let Some(sample) = measured {
            let previous = self
                .latency_us
                .filter(|us| (us - sample).abs() < LATENCY_JUMP_US);
            if previous.is_none() {
                self.servo = Default::default();
            }
            let seconds = frames as f64 / rate_hz;
            self.step = self.servo.update(sample, seconds);
            // Smooth callback scheduling jitter over about 100 ms.
            let latency =
                previous.map_or(sample, |us| us + (10. * seconds).min(1.) * (sample - us));
            self.latency_us = Some(latency);
            latency
        } else {
            self.latency_us = None;
            self.target(frames.min(8192), rate) as f64 * 1e6 / rate_hz + driver_us
        };
        self.bus
            .latency_us
            .store(latency.round() as u32, Ordering::Relaxed);
    }

    fn discard(&mut self, count: usize) {
        if let Ok(chunk) = self.rx.read_chunk(count) {
            chunk.commit_all();
        }
    }

    /// Returns the engine frame at the start of the buffer if it holds Master PCM.
    fn fill(&mut self, left: &mut [f32], right: &mut [f32], rate: u32) -> Option<f64> {
        left.fill(0.);
        right.fill(0.);
        if !self.bus.armed.load(Ordering::Acquire) || self.bus.failed.load(Ordering::Acquire) {
            return None;
        }
        let generation = self.feed.reset.load(Ordering::Acquire);
        if generation != self.generation {
            // Keep notes already submitted after All notes off.
            if let Ok(chunk) = self.rx.read_chunk(self.rx.slots()) {
                let (a, b) = chunk.as_slices();
                let stale = a.partition_point(|f| f.generation < generation)
                    + b.partition_point(|f| f.generation < generation);
                chunk.commit(stale);
            }
            self.generation = generation;
            self.primed = false;
            self.restart_clock();
            self.stage = Stage::default();
        }
        // Allow for unrelated callback phases and different buffer lengths.
        let frames = left.len();
        let target = self.target(frames, rate);
        let mut available = self.rx.slots();
        if available > (target * 3).min(CAPACITY - 1) {
            self.discard(available - target);
            self.restart_clock();
            self.bus.errors.fetch_add(1, Ordering::Relaxed);
            available = target;
        }
        if available >= target {
            self.primed = true;
        }
        let mut head = None;
        if self.primed {
            let last = self.phase + frames.saturating_sub(1) as f64 * self.step;
            let needed = last as usize + drift::AFTER;
            let end = self.phase + frames as f64 * self.step;
            let resample = (self.step != 1. || self.phase != 0.) && available > end as usize;
            let (take, view) = if resample {
                // Near the end of the queue, extend its last frame. Giving up
                // here would stop the correction exactly when it is needed.
                (end as usize, needed.min(available))
            } else {
                self.phase = 0.;
                (frames.min(available), frames.min(available))
            };
            if let Ok(chunk) = self.rx.read_chunk(view) {
                let (a, b) = chunk.as_slices();
                let pcm = |i: usize| {
                    let i = i.min(view - 1);
                    let frame = if i < a.len() { &a[i] } else { &b[i - a.len()] };
                    if frame.generation == generation {
                        frame.pcm
                    } else {
                        [0.; 2]
                    }
                };
                head = a.first().map(|f| f.index as f64 + self.phase);
                let past = self.history;
                if resample {
                    for (i, (l, r)) in left.iter_mut().zip(right.iter_mut()).enumerate() {
                        let position = self.phase + i as f64 * self.step;
                        let base = position as usize;
                        [*l, *r] = self.kernel.at(position - base as f64, |tap| {
                            let i = base + tap;
                            if i < drift::BEFORE {
                                past[i]
                            } else {
                                pcm(i - drift::BEFORE)
                            }
                        });
                    }
                    self.phase = end - take as f64;
                } else {
                    for (i, (l, r)) in left.iter_mut().zip(right.iter_mut()).take(take).enumerate()
                    {
                        [*l, *r] = pcm(i);
                    }
                }
                self.history = std::array::from_fn(|i| {
                    let i = i + take;
                    if i < drift::BEFORE {
                        past[i]
                    } else {
                        pcm(i - drift::BEFORE)
                    }
                });
                chunk.commit(take);
            }
            if !resample && take < frames {
                self.primed = false;
                self.restart_clock();
                self.bus.underruns.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.stage.process(&self.bus, rate, left, right);
        head
    }

    fn open<T: cpal::SizedSample + cpal::FromSample<f32>>(
        mut self,
        device: &cpal::Device,
        config: &cpal::StreamConfig,
    ) -> Result<cpal::Stream, AudioError> {
        let channels = usize::from(config.channels);
        let rate = config.sample_rate.0;
        let err = self.bus.clone();
        let mut l = vec![0.; 8192];
        let mut r = vec![0.; 8192];
        device
            .build_output_stream(
                config,
                move |out: &mut [T], info| {
                    out.fill(T::from_sample(0.));
                    let stamp = info.timestamp();
                    let delay = stamp.playback.duration_since(&stamp.callback);
                    let now_us = self.bus.clock.now_us();
                    let frames = out.len() / channels;
                    self.bus.heartbeat();
                    if !self.bus.armed.load(Ordering::Acquire)
                        || self.bus.failed.load(Ordering::Acquire)
                    {
                        self.track(None, now_us, frames, rate, delay);
                        return;
                    }
                    let mut head = None;
                    for (part, chunk) in out.chunks_mut(channels * l.len()).enumerate() {
                        let n = chunk.len() / channels;
                        let start = self.fill(&mut l[..n], &mut r[..n], rate);
                        if part == 0 {
                            head = start;
                        }
                        for (i, frame) in chunk.chunks_exact_mut(channels).enumerate() {
                            if channels == 1 {
                                frame[0] = T::from_sample(0.5 * (l[i] + r[i]));
                            } else {
                                frame[0] = T::from_sample(l[i]);
                                frame[1] = T::from_sample(r[i]);
                            }
                        }
                    }
                    self.track(head, now_us, frames, rate, delay);
                },
                move |_| err.fail(),
                None,
            )
            .map_err(|e| AudioError::Stream(e.to_string()))
    }
}

mod connection;
mod drift;
pub(crate) use connection::{Device, Pending};

impl CpalAudioStream {
    fn bus(&self, which: OutputBus) -> Option<&Bus> {
        match which {
            OutputBus::Monitor => Some(&self.feed.local),
            OutputBus::Master => self.master.as_ref().map(|d| &*d.bus),
        }
    }

    /// Read the post-fader meter for this device.
    pub fn output_levels(&self, which: OutputBus) -> OutputLevels {
        self.bus(which).map_or(
            OutputLevels {
                gain_percent: 100,
                ..Default::default()
            },
            Bus::levels,
        )
    }

    /// Set one physical output's linear gain without changing the internal mix.
    pub fn set_output_gain(&self, which: OutputBus, percent: u8) {
        if let Some(bus) = self.bus(which) {
            bus.gain.store(percent.min(100), Ordering::Release);
        }
    }

    /// Silence just this device. Queued audio is still consumed.
    pub fn set_output_mute(&self, which: OutputBus, muted: bool) {
        if let Some(bus) = self.bus(which) {
            bus.mute.store(muted, Ordering::Release);
        }
    }

    /// Play a quiet 250 ms test tone exclusively on the chosen device.
    pub fn test_output(&self, which: OutputBus) -> Result<(), AudioError> {
        self.bus(which).ok_or(AudioError::Offline)?.test()
    }
}

#[cfg(test)]
mod tests;
