//! Master takes and their separate parts, written by a thread that neither the
//! callback nor the MIDI recorder ever waits for (`docs/architecture.md` §8.2).
pub(crate) mod wav;

use crate::{
    AudioEngineHandle, AudioError, AudioTelemetrySnapshot, MasterBlock, MasterOutput,
    monitor::{SHARED_STEM, Stem, TapGuard, TapSwitch},
};
use std::{
    io,
    path::PathBuf,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use wav::WavFile;
pub use wav::{WavFormat, open_exclusive, pcm24, recover_wav, unfinished_wavs};

const POLL: Duration = Duration::from_millis(4);
// Lets a block that was being copied when the last take ended arrive and go.
const SETTLE: Duration = Duration::from_millis(200);
const STALL: Duration = Duration::from_secs(2);
/// How much of a take a crash or power cut can cost.
const CHECKPOINT: Duration = Duration::from_secs(2);
// A slow drive gets proportionally fewer, so that it can keep up with audio.
const CHECKPOINT_SHARE: u32 = 20;

/// What to write for one take.
#[derive(Debug, Clone)]
pub struct WavRequest {
    /// Identifies the take in updates and names its files.
    pub id: u64,
    /// Destination folder.
    pub dir: PathBuf,
    /// Encoding of every file.
    pub format: WavFormat,
    /// Also write the sound of each part with its own instrument to its own
    /// file, and everything else to one more. The names belong to zero-based
    /// routed channels.
    pub parts: Option<Vec<(u8, String)>>,
}

/// Progress of one take. `Finished` is always the last message about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WavUpdate {
    /// The first problem, while the take goes on. The affected file will be
    /// marked incomplete.
    Trouble(String),
    /// Every file has been closed.
    Finished(WavResult),
}

/// Files of a finished take. All of them share one start and length.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WavResult {
    /// Complete files. The Master mix comes first.
    pub saved: Vec<PathBuf>,
    /// What could be kept of the others, if anything, and why.
    pub incomplete: Vec<(Option<PathBuf>, String)>,
    /// 24-bit samples had to be limited to 0 dBFS.
    pub clipped: bool,
    /// Plug-in latency differed between the start and the end, so part of the
    /// take is shifted against MIDI recorded with it.
    pub latency_changed: bool,
}

struct Begin {
    request: WavRequest,
    rate: u32,
    start: u64,
    expected: u64,
    stems: Vec<Stem>,
    owners: [u64; 16],
    taps: Vec<TapGuard>,
}

enum Command {
    Begin(Box<Begin>),
    End { frame: u64, latency_changed: bool },
    Close,
}

/// Records the post-effects Master mix. The local piano monitor, listening
/// levels and test tones are not part of it.
pub struct MasterRecorder {
    commands: Sender<Command>,
    master: TapSwitch,
    /// Shared by the separate chains.
    chains: Option<TapSwitch>,
    thread: JoinHandle<()>,
    pdc: u64,
}

impl MasterRecorder {
    /// Claims the engine's only Master PCM reader. `report` runs on the writer
    /// thread and receives the identifier given to [`Self::begin`].
    pub fn start(
        handle: &mut AudioEngineHandle,
        report: impl FnMut(u64, WavUpdate) + Send + 'static,
    ) -> Result<Self, AudioError> {
        let output = handle
            .take_idle_master_output()
            .ok_or_else(|| AudioError::Stream("the Master mix is already being read".into()))?;
        let master = output.switch();
        let (commands, rx) = mpsc::channel();
        let worker = Worker {
            sources: vec![Source::new(MASTER, output)],
            commands: rx,
            report,
            takes: Vec::new(),
            closing: false,
        };
        let thread = thread::Builder::new()
            .name("msk-wav".into())
            .spawn(move || worker.run())
            .map_err(|err| AudioError::Stream(err.to_string()))?;
        Ok(Self {
            commands,
            master,
            chains: None,
            thread,
            pdc: 0,
        })
    }

    /// Starts a take at `at_us` on the MIDI clock. File errors arrive as an
    /// update. Only a missing output fails here.
    pub fn begin(
        &mut self,
        handle: &mut AudioEngineHandle,
        request: WavRequest,
        at_us: u64,
    ) -> Result<(), AudioError> {
        let stems = handle.take_stems();
        if let Some(stem) = stems.first() {
            self.chains = Some(stem.output.switch());
        }
        let mut taps = vec![self.master.open()];
        if request.parts.is_some() {
            taps.extend(self.chains.as_ref().map(TapSwitch::open));
        }
        // Read after opening. Everything later than this block is captured.
        let now = handle.telemetry_snapshot();
        let ready = now.has_measured_buffer
            && at_us.saturating_sub(now.callback_anchor_us) < STALL.as_micros() as u64;
        self.pdc = master_pdc(handle, &now);
        // Even a refused take must hand over the chains. They are given once.
        self.send(Command::Begin(Box::new(Begin {
            request,
            rate: if ready { now.sample_rate } else { 0 },
            start: frame_at(&now, at_us) + self.pdc,
            expected: now.total_frames_processed + 2 * u64::from(now.buffer_frames),
            stems,
            owners: handle.part_stems(),
            taps,
        })))?;
        if ready {
            Ok(())
        } else {
            Err(AudioError::Offline)
        }
    }

    /// Ends the take at `at_us`. The writer still collects the sound that is
    /// inside the plug-in chain at that moment.
    pub fn end(&self, handle: &AudioEngineHandle, at_us: u64) -> Result<(), AudioError> {
        let now = handle.telemetry_snapshot();
        let pdc = master_pdc(handle, &now);
        self.send(Command::End {
            frame: frame_at(&now, at_us) + pdc,
            latency_changed: pdc != self.pdc,
        })
    }

    /// Finishes any open take with the audio received so far. Join the
    /// returned thread away from the UI.
    pub fn close(self) -> JoinHandle<()> {
        let _ = self.commands.send(Command::Close);
        self.thread
    }

    fn send(&self, command: Command) -> Result<(), AudioError> {
        self.commands.send(command).map_err(|_| AudioError::Offline)
    }
}

/// Engine frame that starts sounding at a time on the MIDI clock.
fn frame_at(now: &AudioTelemetrySnapshot, at_us: u64) -> u64 {
    let us = at_us as f64 - now.callback_anchor_us as f64;
    let frames = (us * f64::from(now.sample_rate) / 1e6).round() as i64;
    now.anchor_frame.saturating_add_signed(frames)
}

fn master_pdc(handle: &AudioEngineHandle, now: &AudioTelemetrySnapshot) -> u64 {
    let ms = f64::from(handle.monitor_status().master_effective_ms);
    (ms * f64::from(now.sample_rate) / 1e3).round() as u64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Chain {
    Master,
    /// Every part without its own instrument, the computer keys and the song.
    Shared,
    Part(u8),
}

impl Chain {
    /// Name in messages, and the ending that sets its files apart.
    fn names(self, parts: &[(u8, String)]) -> (String, String) {
        match self {
            Self::Master => ("Master".into(), String::new()),
            Self::Shared => ("Shared sound".into(), "_shared".into()),
            Self::Part(channel) => {
                let number = channel + 1;
                let name = parts
                    .iter()
                    .find(|(ch, _)| *ch == channel)
                    .map_or("", |(_, name)| name.trim());
                let file = file_name(name);
                if name.is_empty() {
                    (format!("Part {number}"), format!("_part{number}"))
                } else if file.is_empty() {
                    (name.into(), format!("_part{number}"))
                } else {
                    (name.into(), format!("_part{number}_{file}"))
                }
            }
        }
    }
}

/// Part names are free text. Keep what every file system accepts.
fn file_name(name: &str) -> String {
    let safe = |c: char| !c.is_control() && !r#"/\:*?"<>|"#.contains(c);
    let kept: String = name
        .chars()
        .map(|c| if safe(c) { c } else { '-' })
        .take(40)
        .collect();
    kept.trim_matches([' ', '.', '-']).into()
}

/// One file of a take.
struct Track {
    source: u64,
    /// Position among the files of the take.
    order: usize,
    label: String,
    file: WavFile,
    next: u64,
    lost: u64,
    interrupted: Option<Duration>,
    checkpoint: Instant,
}

/// All files of a take. They are cut at the same frames.
struct Take {
    id: u64,
    rate: u32,
    start: u64,
    /// The recording was not open for frames before this one.
    expected: u64,
    end: Option<u64>,
    tracks: Vec<Track>,
    troubled: bool,
    /// With their sources. Files of one take can finish in any order.
    saved: Vec<(usize, PathBuf)>,
    result: WavResult,
    _taps: Vec<TapGuard>,
}

impl Take {
    fn at(&self, frame: u64) -> Duration {
        Duration::from_secs_f64((frame - self.start) as f64 / f64::from(self.rate))
    }

    fn write(&self, track: &mut Track, block: &MasterBlock) -> io::Result<()> {
        let end = self.end.unwrap_or(u64::MAX);
        let from = block.start_frame.min(end);
        if from > track.next {
            let lost = from.saturating_sub(track.next.max(self.expected));
            if lost > 0 {
                track.lost += lost;
                track.interrupted.get_or_insert(self.at(track.next));
            }
            track.file.silence(from - track.next)?;
            track.next = from;
        }
        let to = (block.start_frame + block.left().len() as u64).min(end);
        if to > track.next {
            let range =
                (track.next - block.start_frame) as usize..(to - block.start_frame) as usize;
            track
                .file
                .write(&block.left()[range.clone()], &block.right()[range])?;
            track.next = to;
        }
        Ok(())
    }

    /// `closing` accepts the last received audio as the end of the take.
    fn finish(&mut self, mut track: Track, closing: bool) {
        let done = self.end.is_some_and(|end| track.next >= end);
        let reached = track.next.min(self.end.unwrap_or(track.next));
        let frames = reached.saturating_sub(self.start);
        let reason = if let Some(at) = track.interrupted {
            let at = clock(at);
            if track.lost > 0 {
                let ms = track.lost * 1000 / u64::from(self.rate);
                Some(format!("{} ms of audio missing, first at {at}", ms.max(1)))
            } else {
                Some(format!("audio stopped at {at}"))
            }
        } else if !closing && !done {
            Some(format!("audio stopped at {}", clock(self.at(track.next))))
        } else {
            None
        };
        if let Some(reason) = reason {
            let path = track.file.abandon(frames);
            self.incomplete(path, &track.label, &reason);
        } else if frames == 0 {
            track.file.discard();
            self.incomplete(None, &track.label, "the take was too short");
        } else {
            match track.file.finish(frames, !closing) {
                Ok(path) => {
                    self.result.clipped |= track.file.clipped();
                    self.saved.push((track.order, path));
                }
                Err(err) => {
                    let path = track.file.abandon(frames);
                    self.incomplete(path, &track.label, &err.to_string());
                }
            }
        }
    }

    /// Keeps what was written before a file error. Other files go on.
    fn fail(&mut self, track: Track, err: &io::Error) -> String {
        let reason = err.to_string();
        let path = track.file.abandon(u64::MAX);
        self.incomplete(path, &track.label, &reason);
        format!("{}: {reason}", track.label)
    }

    fn incomplete(&mut self, path: Option<PathBuf>, label: &str, reason: &str) {
        self.result
            .incomplete
            .push((path, format!("{label}: {reason}")));
    }
}

fn clock(at: Duration) -> String {
    let tenths = at.as_millis() / 100;
    format!("{}:{:02}.{}", tenths / 600, tenths / 10 % 60, tenths % 10)
}

const MASTER: u64 = 0;

struct Source {
    /// [`MASTER`] or the identifier of its [`Stem`].
    id: u64,
    output: MasterOutput,
    /// End of the latest block, to notice a restarted frame count.
    position: u64,
    heard: Instant,
}

impl Source {
    fn new(id: u64, output: MasterOutput) -> Self {
        Self {
            id,
            output,
            position: 0,
            heard: Instant::now(),
        }
    }
}

struct Worker<F> {
    sources: Vec<Source>,
    commands: Receiver<Command>,
    report: F,
    takes: Vec<Take>,
    closing: bool,
}

impl<F: FnMut(u64, WavUpdate)> Worker<F> {
    fn run(mut self) {
        let mut settle = false;
        while !self.closing {
            let command = if self.takes.is_empty() && !settle {
                self.commands
                    .recv()
                    .map_err(|_| RecvTimeoutError::Disconnected)
            } else if self.takes.is_empty() {
                settle = false;
                self.commands.recv_timeout(SETTLE)
            } else {
                settle = true;
                self.commands.recv_timeout(POLL)
            };
            match command {
                Ok(command) => self.command(command),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => self.closing = true,
            }
            self.drain();
            self.settle_takes();
        }
        for mut take in std::mem::take(&mut self.takes) {
            for track in std::mem::take(&mut take.tracks) {
                take.finish(track, true);
            }
            self.keep_or_report(take);
        }
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Begin(begin) => self.begin(*begin),
            Command::End {
                frame,
                latency_changed,
            } => {
                for take in self.takes.iter_mut().filter(|t| t.end.is_none()) {
                    take.end = Some(frame.max(take.start));
                    take.result.latency_changed = latency_changed;
                }
            }
            Command::Close => self.closing = true,
        }
    }

    fn begin(&mut self, begin: Begin) {
        // Chains of a replaced instrument end with it.
        let takes = &self.takes;
        self.sources.retain(|source| {
            source.id == MASTER
                || !source.output.is_abandoned()
                || takes
                    .iter()
                    .any(|take| take.tracks.iter().any(|t| t.source == source.id))
        });
        for stem in begin.stems {
            self.sources.push(Source::new(stem.id, stem.output));
        }
        if begin.rate == 0 {
            return;
        }
        let WavRequest {
            id,
            dir,
            format,
            parts,
        } = begin.request;
        let mut take = Take {
            id,
            rate: begin.rate,
            start: begin.start,
            expected: begin.expected,
            end: None,
            tracks: Vec::new(),
            troubled: false,
            saved: Vec::new(),
            result: WavResult::default(),
            _taps: begin.taps,
        };
        for source in &mut self.sources {
            if self.takes.is_empty() {
                source.position = 0;
            }
            source.heard = Instant::now();
        }
        let mut chains = vec![(MASTER, Chain::Master)];
        if parts.is_some() {
            let live = |id: u64| {
                let mut sources = self.sources.iter();
                id != 0 && sources.any(|s| s.id == id && !s.output.is_abandoned())
            };
            let own = (0u8..).zip(begin.owners).filter(|(_, id)| live(*id));
            chains.extend(own.map(|(channel, id)| (id, Chain::Part(channel))));
            // Alone, the shared chain is the Master mix again.
            if chains.len() > 1 {
                chains.insert(1, (SHARED_STEM, Chain::Shared));
            }
        }
        for (order, (source, chain)) in chains.into_iter().enumerate() {
            let (label, suffix) = chain.names(parts.as_deref().unwrap_or_default());
            let name = format!("rec_{id}{suffix}");
            match WavFile::create(&dir, &name, format, begin.rate) {
                Ok(file) => take.tracks.push(Track {
                    source,
                    order,
                    label,
                    file,
                    next: begin.start,
                    lost: 0,
                    interrupted: None,
                    checkpoint: Instant::now() + CHECKPOINT,
                }),
                Err(err) => take.incomplete(None, &label, &err.to_string()),
            }
        }
        if let Some((_, reason)) = take.result.incomplete.first()
            && !take.tracks.is_empty()
        {
            take.troubled = true;
            (self.report)(id, WavUpdate::Trouble(reason.clone()));
        }
        self.keep_or_report(take);
    }

    fn drain(&mut self) {
        // One block per chain and round, so that none of them falls behind.
        loop {
            let mut idle = true;
            for index in 0..self.sources.len() {
                // A command below may retire sources, so look it up again.
                let Some(source) = self.sources.get_mut(index) else {
                    break;
                };
                let Some(block) = source.output.try_read() else {
                    continue;
                };
                idle = false;
                source.heard = Instant::now();
                // A new sample rate restarts the frame count. No take spans it.
                let restarted = block.start_frame < source.position;
                source.position = block.start_frame + block.left().len() as u64;
                let id = source.id;
                // After a slow disk write the queue can reach into a take whose
                // start is still waiting. That command was sent before its audio.
                while let Ok(command) = self.commands.try_recv() {
                    self.command(command);
                }
                self.write(id, &block, restarted);
            }
            if idle {
                return;
            }
        }
    }

    fn write(&mut self, source: u64, block: &MasterBlock, restarted: bool) {
        for mut take in std::mem::take(&mut self.takes) {
            let Some(index) = take.tracks.iter().position(|t| t.source == source) else {
                self.takes.push(take);
                continue;
            };
            let mut track = take.tracks.remove(index);
            if restarted {
                take.finish(track, false);
                self.keep_or_report(take);
                continue;
            }
            let trouble = match take.write(&mut track, block) {
                Err(err) => Some(take.fail(track, &err)),
                Ok(()) => {
                    let trouble = track
                        .interrupted
                        .map(|at| format!("{}: audio interrupted at {}", track.label, clock(at)));
                    if take.end.is_some_and(|end| track.next >= end) {
                        take.finish(track, false);
                    } else {
                        take.tracks.insert(index, track);
                    }
                    trouble
                }
            };
            self.warn(&mut take, trouble);
            self.keep_or_report(take);
        }
    }

    /// Ends that need no further block, and outputs that stopped delivering.
    fn settle_takes(&mut self) {
        let mut checkpoint = true;
        for mut take in std::mem::take(&mut self.takes) {
            let mut trouble = None;
            for mut track in std::mem::take(&mut take.tracks) {
                let stalled = self
                    .sources
                    .iter()
                    .find(|s| s.id == track.source)
                    .is_none_or(|s| s.heard.elapsed() >= STALL);
                if take.end.is_some_and(|end| stalled || track.next >= end) {
                    take.finish(track, false);
                    continue;
                }
                if stalled && track.interrupted.is_none() {
                    let at = take.at(track.next);
                    track.interrupted = Some(at);
                    let text = format!("{}: audio stopped at {}", track.label, clock(at));
                    trouble.get_or_insert(text);
                }
                // One file at a time, so that the queues are read in between.
                if checkpoint && Instant::now() >= track.checkpoint {
                    checkpoint = false;
                    let begun = Instant::now();
                    if let Err(err) = track.file.checkpoint() {
                        let text = take.fail(track, &err);
                        trouble.get_or_insert(text);
                        continue;
                    }
                    let pause = CHECKPOINT.max(begun.elapsed() * CHECKPOINT_SHARE);
                    track.checkpoint = Instant::now() + pause;
                }
                take.tracks.push(track);
            }
            self.warn(&mut take, trouble);
            self.keep_or_report(take);
        }
    }

    /// The first problem is enough. Details follow when the files are closed.
    fn warn(&mut self, take: &mut Take, trouble: Option<String>) {
        if let Some(text) = trouble
            && !take.tracks.is_empty()
            && !std::mem::replace(&mut take.troubled, true)
        {
            (self.report)(take.id, WavUpdate::Trouble(text));
        }
    }

    fn keep_or_report(&mut self, mut take: Take) {
        if take.tracks.is_empty() {
            take.saved.sort_unstable();
            take.result.saved = take.saved.into_iter().map(|(_, path)| path).collect();
            (self.report)(take.id, WavUpdate::Finished(take.result));
        } else {
            self.takes.push(take);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_names_make_safe_and_distinct_file_names() {
        let parts = [
            (0, "Left / <hand>".into()),
            (1, " ../".into()),
            (2, "右手".into()),
        ];
        let name = |channel| Chain::Part(channel).names(&parts);
        assert_eq!(name(0).1, "_part1_Left - -hand");
        assert_eq!(name(1), ("../".into(), "_part2".into()));
        assert_eq!(name(2), ("右手".into(), "_part3_右手".into()));
        assert_eq!(name(3), ("Part 4".into(), "_part4".into()));
        assert_eq!(file_name(&"長".repeat(300)).chars().count(), 40);
    }

    #[test]
    fn times_on_the_midi_clock_become_frames_around_the_anchor() {
        let mut now = crate::AudioTelemetry::new(44_100, 256).snapshot();
        now.anchor_frame = 1_000;
        now.callback_anchor_us = 5_000_000;
        assert_eq!(frame_at(&now, 5_000_000), 1_000);
        assert_eq!(frame_at(&now, 6_000_000), 45_100);
        assert_eq!(frame_at(&now, 4_990_000), 559);
        assert_eq!(frame_at(&now, 0), 0);
        assert_eq!(clock(Duration::from_millis(72_390)), "1:12.3");
    }
}
