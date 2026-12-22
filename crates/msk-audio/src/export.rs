//! Renders a whole song through the shared instrument and effects into a file
//! (`docs/architecture.md` §9). The Master worker does this in place of
//! live sound, so the player keeps the dry piano and nothing is loaded twice.
use crate::{
    AudioError, PreparedSmfPlayback, RtVelocityCurve, SampleAccurateScheduler, SlotArena,
    engine::BLOCK_EVENT_SCRATCH_CAPACITY,
    monitor::Speaker,
    recording::{
        WavFormat,
        wav::{UNFINISHED, WavFile},
    },
};
use msk_core::VelocityCurve;
use msk_plugin::MAX_PLUGIN_BLOCK_FRAMES;
use std::{
    collections::VecDeque,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

/// Below this the reverb has died away, -70 dBFS.
const SILENCE: f32 = 3.162_278e-4;
/// Something that never dies away is faded out after this many seconds.
const MAX_TAIL_SECONDS: u64 = 15;
/// The sound has died away after this share of a second below [`SILENCE`].
const QUIET: u32 = 4;
const REPORT: Duration = Duration::from_millis(100);

/// What to render, and where to.
pub struct ExportRequest {
    /// The finished file. An existing one is replaced only on success.
    pub path: PathBuf,
    /// Its name until then, from [`unfinished_export`].
    pub unfinished: PathBuf,
    /// What kind of file.
    pub output: ExportOutput,
    /// The song, always rendered in full and at its own tempo.
    pub song: PreparedSmfPlayback,
    /// The player's touch.
    pub velocity: VelocityCurve,
    /// Render no faster than the song lasts. Instruments that stream samples
    /// from a disk may drop notes otherwise.
    pub real_time: bool,
    /// Let the player hear it meanwhile. Needs [`Self::real_time`].
    pub listen: bool,
}

/// A name beside `path` that no other export uses. If the app crashes, files
/// that begin with it are all that is left.
#[must_use]
pub fn unfinished_export(path: &Path) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let kind = path.extension().unwrap_or_default().to_string_lossy();
    let id = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    path.with_file_name(format!("{stem}_{id}.{}.part", kind.to_lowercase()))
}

/// What becomes of the sound.
pub enum ExportOutput {
    /// A WAV file at [`ExportRequest::path`].
    Wav(WavFormat),
    /// Another writer, opened on the worker's thread for this sample rate. It
    /// puts its own file at [`ExportRequest::path`].
    Writer(OpenWriter),
}

/// Makes the writer once the instrument is free, told the sample rate. The flag
/// turns true when the export is cancelled, even while [`ExportWriter::finish`]
/// is at work. An error is not reported as a failure then.
pub type OpenWriter =
    Box<dyn FnOnce(u32, Arc<AtomicBool>) -> io::Result<Box<dyn ExportWriter>> + Send>;

/// Takes the finished sound in order: delay cut, end faded. Dropping one that
/// has not finished must leave no file behind.
pub trait ExportWriter {
    /// The next samples. May wait, since nobody listens to this sound.
    fn write(&mut self, left: &[f32], right: &[f32]) -> io::Result<()>;
    /// Share of the file that is done, 0..1, if it lags behind the sound.
    fn progress(&self) -> Option<f32> {
        None
    }
    /// Completes the file. If that takes a while, tells the share done.
    fn finish(self: Box<Self>, tell: &mut dyn FnMut(f32)) -> io::Result<Written>;
}

/// What a writer did to the sound.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Written {
    /// Samples were limited at full scale.
    pub clipped: bool,
    /// Silent samples that the writer added at the end.
    pub silence: u64,
}

struct WavWriter {
    file: Option<WavFile>,
    path: PathBuf,
}

impl WavWriter {
    fn create(request: &ExportRequest, format: WavFormat, rate: u32) -> io::Result<Self> {
        let part = &request.unfinished;
        let name = part.file_name().and_then(|name| name.to_str());
        let name = name
            .and_then(|name| name.strip_suffix(UNFINISHED))
            .ok_or(io::ErrorKind::InvalidInput)?;
        let dir = part.parent().unwrap_or(Path::new("."));
        Ok(Self {
            file: Some(WavFile::create(dir, name, format, rate)?),
            path: request.path.clone(),
        })
    }
}

impl ExportWriter for WavWriter {
    fn write(&mut self, left: &[f32], right: &[f32]) -> io::Result<()> {
        self.file
            .as_mut()
            .map_or(Ok(()), |file| file.write(left, right))
    }

    fn finish(mut self: Box<Self>, _: &mut dyn FnMut(f32)) -> io::Result<Written> {
        let Some(file) = self.file.take() else {
            return Ok(Written::default());
        };
        let clipped = file.clipped();
        file.publish(&self.path)?;
        Ok(Written {
            clipped,
            silence: 0,
        })
    }
}

impl Drop for WavWriter {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            file.discard();
        }
    }
}

/// News from a running export. Exactly one of the others follows the progress.
#[derive(Debug, Clone, PartialEq)]
pub enum ExportUpdate {
    /// Share that is done, 0..1. At 1 the last sound may still ring.
    Progress(f32),
    /// The file is complete.
    Finished(ExportResult),
    /// Stopped on request. No file was written.
    Cancelled,
    /// The reason why there is no file.
    Failed(String),
}

/// A complete file and what the player should know about it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExportResult {
    /// Where the file is.
    pub path: PathBuf,
    /// Length of the file.
    pub length: Duration,
    /// How much of it follows the end of the song.
    pub tail: Duration,
    /// Plug-in delay that was cut from the start.
    pub latency: Duration,
    /// Samples were limited at full scale.
    pub clipped: bool,
    /// A plug-in changed its delay, so the start may be off.
    pub latency_changed: bool,
    /// Events lost to the limit of one block.
    pub lost_events: u64,
}

/// A running export. Dropping it cancels.
pub struct Export {
    cancel: Arc<AtomicBool>,
    listen: Arc<AtomicBool>,
}

impl Export {
    /// Stops soon and removes the unfinished file.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    /// Starts or stops letting the player hear it. See [`ExportRequest::listen`].
    pub fn listen(&self, on: bool) {
        self.listen.store(on, Ordering::Release);
    }
}

impl Drop for Export {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Tells the ending once, even if the worker quits before it sees the job.
struct Report {
    tell: Box<dyn FnMut(ExportUpdate) + Send>,
    ended: bool,
}

impl Report {
    fn end(mut self, ending: ExportUpdate) {
        self.ended = true;
        (self.tell)(ending);
    }
}

impl Drop for Report {
    fn drop(&mut self) {
        if !self.ended {
            (self.tell)(ExportUpdate::Cancelled);
        }
    }
}

/// Prepared on the control thread and run by the Master worker.
#[doc(hidden)]
pub struct ExportJob {
    request: ExportRequest,
    cancel: Arc<AtomicBool>,
    listen: Arc<AtomicBool>,
    report: Report,
}

/// How an export ended, told only after the instrument is free again.
pub(crate) struct Ending(Report, ExportUpdate);

impl Ending {
    pub fn tell(self) {
        self.0.end(self.1);
    }
}

impl ExportJob {
    pub(crate) fn new(
        request: ExportRequest,
        report: impl FnMut(ExportUpdate) + Send + 'static,
    ) -> Result<(Box<Self>, Export), AudioError> {
        if request.path.file_name().is_none() {
            return Err(AudioError::Stream("The file has no name".into()));
        }
        let cancel = Arc::<AtomicBool>::default();
        let listen = Arc::new(AtomicBool::new(request.listen));
        let job = Self {
            request,
            cancel: cancel.clone(),
            listen: listen.clone(),
            report: Report {
                tell: Box::new(report),
                ended: false,
            },
        };
        Ok((Box::new(job), Export { cancel, listen }))
    }

    /// `alive` tells whether anyone still waits for the instrument, and is
    /// called for every block.
    pub(crate) fn run(
        mut self,
        arena: &mut SlotArena,
        speaker: &mut Speaker,
        alive: impl FnMut() -> bool,
    ) -> Ending {
        // The shortcut for playing live has no place in a finished file.
        let bypass = arena.pdc_status().live_bypass_active;
        arena.set_live_bypass_high_pdc(false);
        arena.refresh_latencies();
        arena.reset_all();
        let ending = match self.render(arena, speaker, alive) {
            Ok(Some(result)) => ExportUpdate::Finished(result),
            Ok(None) => ExportUpdate::Cancelled,
            Err(_) if self.cancel.load(Ordering::Acquire) => ExportUpdate::Cancelled,
            Err(err) => ExportUpdate::Failed(err.to_string()),
        };
        arena.reset_all();
        arena.set_live_bypass_high_pdc(bypass);
        Ending(self.report, ending)
    }

    fn render(
        &mut self,
        arena: &mut SlotArena,
        speaker: &mut Speaker,
        alive: impl FnMut() -> bool,
    ) -> io::Result<Option<ExportResult>> {
        let rate = arena.sample_rate();
        let output = std::mem::replace(
            &mut self.request.output,
            ExportOutput::Wav(WavFormat::default()),
        );
        let mut writer: Box<dyn ExportWriter> = match output {
            ExportOutput::Wav(format) => Box::new(WavWriter::create(&self.request, format, rate)?),
            ExportOutput::Writer(open) => open(rate, self.cancel.clone())?,
        };
        let rendered = self.render_into(&mut *writer, arena, speaker, alive);
        speaker.stop();
        let Some(mut result) = rendered? else {
            return Ok(None);
        };
        let written = writer.finish(&mut |share| {
            (self.report.tell)(ExportUpdate::Progress(share.clamp(0., 1.)));
        })?;
        let silence = Duration::from_secs_f64(written.silence as f64 / f64::from(rate));
        result.clipped = written.clipped;
        result.length += silence;
        result.tail += silence;
        Ok(Some(result))
    }

    fn render_into(
        &mut self,
        file: &mut dyn ExportWriter,
        arena: &mut SlotArena,
        speaker: &mut Speaker,
        mut alive: impl FnMut() -> bool,
    ) -> io::Result<Option<ExportResult>> {
        let rate = arena.sample_rate();
        let seconds = |frames: u64| Duration::from_secs_f64(frames as f64 / f64::from(rate));
        let velocity = RtVelocityCurve::from_curve(&self.request.velocity);
        let song = self.request.song.clone();
        let end = (song.smf.duration_us as f64 * f64::from(rate) / 1e6).round() as u64;
        let latency = u64::from(arena.pdc_status().effective_pdc_samples);
        if !self.quieten(arena, &mut alive) {
            return Ok(None);
        }

        let mut events = Vec::with_capacity(BLOCK_EVENT_SCRATCH_CAPACITY);
        let mut scheduler = SampleAccurateScheduler::new();
        scheduler.load_smf(Box::new(song), &mut events);
        scheduler.set_playing(true, &mut events);
        let mut left = [0.; MAX_PLUGIN_BLOCK_FRAMES];
        let mut right = [0.; MAX_PLUGIN_BLOCK_FRAMES];
        let mut ending = Tail::new(rate, end);
        let mut lost_events = 0;
        let mut frame = 0u64;
        let start = Instant::now();
        let mut reported = start;
        if self.request.real_time && self.listen.load(Ordering::Acquire) {
            speaker.begin();
        }
        while !ending.done() {
            if self.cancel.load(Ordering::Acquire) || !alive() {
                return Ok(None);
            }
            events.clear();
            let (at, base) = scheduler.transport_start(rate, frame);
            let transport = scheduler.transport_at(at, base, 0);
            scheduler.advance_smf_block(left.len(), rate, &velocity, &mut events);
            lost_events += scheduler.take_event_drops();
            arena.process_subblock(&mut left, &mut right, &events, &transport);
            // What comes out first is older than the song.
            let skip = latency.saturating_sub(frame).min(left.len() as u64) as usize;
            // Heard exactly as written, faded end included.
            let listen = self.request.real_time && self.listen.load(Ordering::Acquire);
            ending.push(&left[skip..], &right[skip..], |left, right| {
                if listen {
                    speaker.play(left, right);
                } else {
                    speaker.stop();
                }
                file.write(left, right)
            })?;
            frame += left.len() as u64;

            if reported.elapsed() >= REPORT {
                reported = Instant::now();
                let sound = ending.frames as f32 / end.max(1) as f32;
                let share = file.progress().unwrap_or(sound);
                (self.report.tell)(ExportUpdate::Progress(share.clamp(0., 1.)));
            }
            if self.request.real_time {
                thread::sleep(seconds(frame).saturating_sub(start.elapsed()));
            }
        }
        arena.refresh_latencies();
        Ok(Some(ExportResult {
            path: self.request.path.clone(),
            length: seconds(ending.frames),
            tail: seconds(ending.frames - end),
            latency: seconds(latency),
            clipped: false,
            latency_changed: u64::from(arena.pdc_status().effective_pdc_samples) != latency,
            lost_events,
        }))
    }
}

impl ExportJob {
    /// What was played before must not ring into the song. Returns false if
    /// cancelled.
    fn quieten(&self, arena: &mut SlotArena, alive: &mut impl FnMut() -> bool) -> bool {
        let rate = arena.sample_rate();
        let idle = msk_plugin::ProcessTransportContext::new(f64::from(rate));
        // A delaying effect still holds sound while its output is silent.
        let enough = rate / QUIET + arena.pdc_status().effective_pdc_samples;
        let mut quiet = 0;
        let mut frames = 0;
        while quiet < enough && frames < u64::from(rate) * MAX_TAIL_SECONDS {
            if self.cancel.load(Ordering::Acquire) || !alive() {
                return false;
            }
            let mut left = [0.; MAX_PLUGIN_BLOCK_FRAMES];
            let mut right = [0.; MAX_PLUGIN_BLOCK_FRAMES];
            arena.process_subblock(&mut left, &mut right, &[], &idle);
            let silent = left.iter().chain(&right).all(|s| s.abs() < SILENCE);
            quiet = if silent { quiet + left.len() as u32 } else { 0 };
            frames += left.len() as u64;
        }
        true
    }
}

/// Holds back the last half second, so that it can still be faded once the
/// sound has died away.
struct Tail {
    held: VecDeque<[f32; 2]>,
    fade: usize,
    /// First frame after the song.
    end: u64,
    limit: u64,
    frames: u64,
    /// Frames since the last audible one.
    quiet: u64,
    quiet_enough: u64,
    done: bool,
}

impl Tail {
    fn new(rate: u32, end: u64) -> Self {
        let fade = rate as usize / 2;
        Self {
            held: VecDeque::with_capacity(fade + 1),
            fade,
            end,
            limit: end + u64::from(rate) * MAX_TAIL_SECONDS,
            frames: 0,
            quiet: 0,
            quiet_enough: u64::from(rate / QUIET),
            done: false,
        }
    }

    fn done(&self) -> bool {
        self.done
    }

    fn push(
        &mut self,
        left: &[f32],
        right: &[f32],
        mut write: impl FnMut(&[f32], &[f32]) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut out = ([0.; MAX_PLUGIN_BLOCK_FRAMES], [0.; MAX_PLUGIN_BLOCK_FRAMES]);
        let mut ready = 0;
        for (&l, &r) in left.iter().zip(right) {
            self.held.push_back([l, r]);
            if self.held.len() > self.fade
                && let Some([l, r]) = self.held.pop_front()
            {
                (out.0[ready], out.1[ready]) = (l, r);
                ready += 1;
            }
            self.frames += 1;
            self.quiet = if l.abs() < SILENCE && r.abs() < SILENCE {
                self.quiet + 1
            } else {
                0
            };
            // The fade must not reach back into the song itself.
            let faded = self.frames >= self.end + self.fade as u64;
            let silent = self.quiet >= self.quiet_enough;
            if (faded && silent) || self.frames >= self.limit {
                self.done = true;
                break;
            }
        }
        write(&out.0[..ready], &out.1[..ready])?;
        if self.done {
            let length = self.held.len() as f32;
            let (left, right): (Vec<_>, Vec<_>) = std::mem::take(&mut self.held)
                .into_iter()
                .enumerate()
                .map(|(i, [l, r])| {
                    let gain = 0.5 + 0.5 * (std::f32::consts::PI * (i + 1) as f32 / length).cos();
                    (l * gain, r * gain)
                })
                .unzip();
            write(&left, &right)?;
        }
        Ok(())
    }
}
