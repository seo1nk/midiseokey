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
    ready: AtomicBool,
    armed: AtomicBool,
}

impl Bus {
    fn new(gain: u8, muted: bool) -> Self {
        Self {
            gain: AtomicU8::new(gain),
            mute: AtomicBool::new(muted),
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
type Frame = (u64, [f32; 2]);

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
}

impl Default for Feed {
    fn default() -> Self {
        Self {
            local: Bus::new(100, false),
            enabled: AtomicBool::new(false),
            slot: AtomicCell::new(Some(Box::new(None))),
            reset: AtomicU64::new(0),
            source_frames: AtomicU32::new(0),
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

    pub fn reset(&self) {
        self.local.test.store(false, Ordering::Release);
        self.reset.fetch_add(1, Ordering::Release);
    }

    pub fn publish(&self, left: &[f32], right: &[f32]) {
        if !self.enabled.load(Ordering::Acquire) {
            return;
        }
        let Some(mut slot) = self.slot.take() else {
            return;
        };
        if let Some(send) = slot.as_mut()
            && !send.bus.failed.load(Ordering::Acquire)
        {
            match send.tx.write_chunk_uninit(left.len()) {
                Ok(chunk) => {
                    let generation = self.reset.load(Ordering::Acquire);
                    chunk.fill_from_iter(
                        left.iter().zip(right).map(|(&l, &r)| (generation, [l, r])),
                    );
                }
                Err(_) => {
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
            stage: Stage::default(),
        },
    )
}

impl Reader {
    fn discard(&mut self, count: usize) {
        if let Ok(chunk) = self.rx.read_chunk(count) {
            chunk.commit_all();
        }
    }

    fn fill(&mut self, left: &mut [f32], right: &mut [f32], rate: u32) {
        left.fill(0.);
        right.fill(0.);
        let generation = self.feed.reset.load(Ordering::Acquire);
        if generation != self.generation {
            // Keep notes already submitted after All notes off.
            if let Ok(chunk) = self.rx.read_chunk(self.rx.slots()) {
                let (a, b) = chunk.as_slices();
                let stale = a
                    .iter()
                    .chain(b)
                    .take_while(|(g, _)| *g != generation)
                    .count();
                chunk.commit(stale);
            }
            self.generation = generation;
            self.primed = false;
            self.stage = Stage::default();
            self.bus.test.store(false, Ordering::Release);
        }
        // Allow for unrelated callback phases and different buffer lengths.
        let frames = left.len();
        let source = self.feed.source_frames.load(Ordering::Relaxed) as usize;
        let target = (frames * 2)
            .max(source + frames)
            .max(rate as usize / 100)
            .min(CAPACITY / 2);
        let mut available = self.rx.slots();
        if available > (target * 3).min(CAPACITY - 1) {
            self.discard(available - target);
            self.bus.errors.fetch_add(1, Ordering::Relaxed);
            available = target;
        }
        if available >= target {
            self.primed = true;
        }
        if self.primed {
            let take = frames.min(available);
            if let Ok(chunk) = self.rx.read_chunk(take) {
                let (a, b) = chunk.as_slices();
                for (i, &(_, [l, r])) in a.iter().chain(b).enumerate() {
                    left[i] = l;
                    right[i] = r;
                }
                chunk.commit_all();
            }
            if take < frames {
                self.primed = false;
                self.bus.underruns.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.stage.process(&self.bus, rate, left, right);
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
                move |out: &mut [T], _| {
                    out.fill(T::from_sample(0.));
                    self.bus.ready.store(true, Ordering::Release);
                    if !self.bus.armed.load(Ordering::Acquire)
                        || self.bus.failed.load(Ordering::Acquire)
                    {
                        return;
                    }
                    for chunk in out.chunks_mut(channels * l.len()) {
                        let n = chunk.len() / channels;
                        self.fill(&mut l[..n], &mut r[..n], rate);
                        for (i, frame) in chunk.chunks_exact_mut(channels).enumerate() {
                            if channels == 1 {
                                frame[0] = T::from_sample(0.5 * (l[i] + r[i]));
                            } else {
                                frame[0] = T::from_sample(l[i]);
                                frame[1] = T::from_sample(r[i]);
                            }
                        }
                    }
                },
                move |_| {
                    err.errors.fetch_add(1, Ordering::Relaxed);
                    err.failed.store(true, Ordering::Release);
                },
                None,
            )
            .map_err(|e| AudioError::Stream(e.to_string()))
    }
}

pub(crate) struct Device {
    _stream: cpal::Stream,
    name: String,
    bus: Arc<Bus>,
}

impl CpalAudioStream {
    /// Active destination for Master PCM. Off at startup.
    pub fn master_device(&self) -> Option<&str> {
        self.master.as_ref().map(|d| d.name.as_str())
    }

    /// Use a named independent output at the engine rate, or stop sending.
    /// The OS default is never substituted for a missing destination.
    pub fn set_master_device(&mut self, name: Option<&str>) -> Result<(), AudioError> {
        let Some(name) = name else {
            self.feed.replace(None)?;
            self.master = None;
            return Ok(());
        };
        if name == self.device_name {
            return Err(AudioError::Stream(
                "Choose a different device for Master.".into(),
            ));
        }
        let settings = OutputSettings {
            device_name: name.to_owned(),
            sample_rate: self.sample_rate,
            buffer_frames: 0,
        };
        let (device, format) = crate::output::resolve(&settings)?;
        self.open_master(settings.device_name, device, format)
    }

    fn open_master(
        &mut self,
        name: String,
        device: cpal::Device,
        format: cpal::SupportedStreamConfig,
    ) -> Result<(), AudioError> {
        let config = format.config();
        let previous = self.output_levels(OutputBus::Master);
        let bus = Arc::new(Bus::new(previous.gain_percent, previous.muted));
        let (send, reader) = channel(self.feed.clone(), bus.clone());
        let stream = match format.sample_format() {
            cpal::SampleFormat::F32 => reader.open::<f32>(&device, &config),
            cpal::SampleFormat::I16 => reader.open::<i16>(&device, &config),
            cpal::SampleFormat::U16 => reader.open::<u16>(&device, &config),
            _ => {
                return Err(AudioError::Stream(
                    "Unsupported Master output format.".into(),
                ));
            }
        }?;
        stream
            .play()
            .map_err(|e| AudioError::Stream(e.to_string()))?;
        let start = Instant::now();
        while !bus.ready.load(Ordering::Acquire)
            && !bus.failed.load(Ordering::Acquire)
            && start.elapsed() < Duration::from_millis(500)
        {
            thread::sleep(Duration::from_millis(1));
        }
        if !bus.ready.load(Ordering::Acquire) || bus.failed.load(Ordering::Acquire) {
            return Err(AudioError::Stream("Master output did not start.".into()));
        }
        self.feed.replace(Some(send))?;
        self.master = Some(Device {
            _stream: stream,
            name,
            bus,
        });
        Ok(())
    }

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
