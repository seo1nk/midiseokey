//! Single owner of the retrospective buffer, explicit takes and session journal.
//! The callback publishes only fixed-size events. Control requests carry all
//! producer positions so a delayed worker still cuts takes at the right event.

mod export;
mod tracks;
use crate::session::{self, Candidate, Journal};
use crate::{
    DEFAULT_TAKE_SILENCE_GAP_US, HeldMidi, MidiError, RetrospectiveMidiBuffer, WalRecoveryReport,
    write_smf_960_from_events,
};
use async_channel::{Receiver, Sender};
use export::{Exporter, Take};
use msk_core::{
    CC_HIGH_RES_VELOCITY, DEFAULT_TEMPO_US_PER_QUARTER, ParsedMidiMessage, TimestampedMidiEvent,
};
use rtrb::{Consumer, Producer, RingBuffer};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};
pub(crate) use tracks::recovered_smf;
use tracks::{Assignment, TrackHistory};

/// Prior session offered to the user. Cloning shares the recovered events.
#[derive(Clone, Debug)]
pub struct RecoveryInfo {
    /// Identifies this candidate across asynchronous export/discard requests.
    pub path: PathBuf,
    /// Intact frames salvaged before any torn tail.
    pub report: Arc<WalRecoveryReport>,
}

/// Worker-to-UI notifications, never sent by the MIDI callback.
#[derive(Debug)]
pub enum RecordingUpdate {
    /// Status or error for the user.
    Status(String),
    /// Most recent unresolved prior session.
    Recovery(Option<RecoveryInfo>),
    /// Completed publication of a new MIDI file.
    Saved(PathBuf),
}

#[derive(Default)]
struct Position {
    published: AtomicUsize,
    dropped: AtomicUsize,
}

enum Entry {
    Event(TimestampedMidiEvent),
    Gap(u64),
}

impl Entry {
    fn time(&self) -> u64 {
        match self {
            Self::Event(event) => event.monotonic_us,
            Self::Gap(time) => *time,
        }
    }
}

/// Dedicated SPSC producer owned by the hardware callback.
pub struct RecordingInput {
    tx: Producer<Entry>,
    position: Arc<Position>,
}

impl RecordingInput {
    pub(crate) fn push(&mut self, event: TimestampedMidiEvent) {
        // Reserve the last slot for a timestamped boundary, even when no
        // further callback follows. A full ring already ends in a gap.
        let entry = if self.tx.slots() <= 1 {
            self.position.dropped.fetch_add(1, Ordering::Relaxed);
            Entry::Gap(event.monotonic_us)
        } else {
            Entry::Event(event)
        };
        if self.tx.push(entry).is_ok() {
            self.position.published.fetch_add(1, Ordering::Release);
        }
    }
}

struct Source {
    rx: Consumer<Entry>,
    position: Arc<Position>,
    consumed: usize,
    port: u16,
    held: HeldMidi,
    physical: HeldMidi,
    prefixes: [Option<TimestampedMidiEvent>; 16],
}

enum Command {
    Attach(usize, Option<Box<Source>>, u64),
    Pc(TimestampedMidiEvent),
    Channels(u16, u64, Option<Assignment>),
    /// Origin, and the file stamp shared with other recordings of the take.
    Start(Option<u64>, Option<u64>),
    Stop(Option<u64>),
    Retrospective(Option<u64>),
    Resolve(PathBuf, bool),
    Shutdown(u64),
}

const INPUTS: usize = 16;
type Boundary = [usize; INPUTS];
type Request = (Boundary, Command);

/// Non-blocking control endpoint. Dropping it without shutdown preserves the WAL.
pub struct RecordingWorker {
    requests: mpsc::Sender<Request>,
    positions: [Option<Arc<Position>>; INPUTS],
    pending: Arc<AtomicUsize>,
    count: Arc<AtomicUsize>,
    done: Receiver<()>,
}

impl RecordingWorker {
    /// Starts a dedicated thread. Pass None for the platform application data directory.
    pub fn start(
        recovery: Option<PathBuf>,
        recordings: PathBuf,
    ) -> io::Result<(Self, Receiver<RecordingUpdate>)> {
        let (requests, rx) = mpsc::channel();
        let (updates, events) = async_channel::unbounded();
        let (finish, done) = async_channel::bounded(1);
        let count = Arc::new(AtomicUsize::new(0));
        let exporter = Exporter::start(recordings, updates.clone())?;
        let pending = Arc::new(AtomicUsize::new(0));
        let worker_pending = pending.clone();
        let worker_count = count.clone();
        std::thread::Builder::new()
            .name("msk-recording".into())
            .spawn(move || {
                let dir = recovery
                    .or_else(|| dirs::data_local_dir().map(|p| p.join("midiseokey/recovery")));
                let mut worker = Recorder::new(dir, updates, worker_count, exporter);
                worker.run(rx, &worker_pending);
                drop(worker);
                let _ = finish.try_send(());
            })?;
        Ok((
            Self {
                requests,
                positions: Default::default(),
                pending,
                count,
                done,
            },
            events,
        ))
    }

    fn send(&self, command: Command) -> Result<(), MidiError> {
        // Reserve the boundary before reading the hardware cursor. Otherwise
        // a preemption between load and send can let the worker drain past it.
        self.pending.fetch_add(1, Ordering::SeqCst);
        let boundary = self
            .positions
            .each_ref()
            .map(|p| p.as_ref().map_or(0, |p| p.published.load(Ordering::SeqCst)));
        self.requests
            .send((boundary, command))
            .map_err(|_| MidiError::RecorderOffline)
    }

    /// Installs a fresh hardware input after the previous callback has stopped.
    pub fn connect(&mut self, port: u16, now: u64) -> Result<RecordingInput, MidiError> {
        self.connect_at(0, port, now)
    }

    /// Replaces one stopped hardware callback in slots 0 through 15.
    pub fn connect_at(
        &mut self,
        slot: usize,
        port: u16,
        now: u64,
    ) -> Result<RecordingInput, MidiError> {
        if slot >= INPUTS {
            return Err(MidiError::PortNotFound(format!("recording slot {slot}")));
        }
        let (tx, rx) = RingBuffer::new(16384 + 1);
        let position = Arc::new(Position::default());
        self.send(Command::Attach(
            slot,
            Some(Box::new(Source {
                held: HeldMidi::default(),
                physical: HeldMidi::default(),
                prefixes: [None; 16],
                rx,
                position: position.clone(),
                consumed: 0,
                port,
            })),
            now,
        ))?;
        self.positions[slot] = Some(position.clone());
        Ok(RecordingInput { tx, position })
    }

    /// Drains the stopped input and closes held notes and pedals.
    pub fn disconnect(&mut self, now: u64) -> Result<(), MidiError> {
        self.disconnect_at(0, now)
    }

    /// Drains and releases only the specified hardware slot (0 through 15).
    pub fn disconnect_at(&mut self, slot: usize, now: u64) -> Result<(), MidiError> {
        if slot >= INPUTS {
            return Err(MidiError::PortNotFound(format!("recording slot {slot}")));
        }
        self.send(Command::Attach(slot, None, now))?;
        self.positions[slot] = None;
        Ok(())
    }

    /// Sends a keyboard event in order with control requests.
    pub fn push_pc(&self, event: TimestampedMidiEvent) -> Result<(), MidiError> {
        self.send(Command::Pc(event))
    }

    /// Selects hardware channels (bit zero is channel 1) at the current input
    /// boundary. Disabled channels release their keys and pedals at `now` in µs.
    /// All channels start enabled. PC keyboard events always pass through.
    pub fn set_recorded_channels(&self, mask: u16, now: u64) -> Result<(), MidiError> {
        self.send(Command::Channels(mask, now, None))
    }

    /// Publish names and the recording mask at one input boundary, before
    /// enabling the new routes. Hardware ports must use nonzero port IDs.
    pub fn set_input_layout(
        &self,
        layout: &msk_core::routing::InputLayout,
        now: u64,
    ) -> Result<(), MidiError> {
        layout.validate_saved().map_err(MidiError::SmfWrite)?;
        self.send(Command::Channels(
            layout.recorded_channels(),
            now,
            Some(layout.into()),
        ))
    }

    /// Start or stop on the same monotonic clock used by MIDI callbacks.
    pub fn set_recording_at(&self, enabled: bool, now: u64) -> Result<(), MidiError> {
        self.send(if enabled {
            Command::Start(Some(now), None)
        } else {
            Command::Stop(Some(now))
        })
    }

    /// Starts a take whose file is named after `unix_ms` instead of the time
    /// it is saved, to match audio recorded with it.
    pub fn start_take(&self, now: u64, unix_ms: u64) -> Result<(), MidiError> {
        self.send(Command::Start(Some(now), Some(unix_ms)))
    }

    /// Starts an explicit recording or stops and exports it.
    pub fn set_recording(&self, enabled: bool) -> Result<(), MidiError> {
        self.send(if enabled {
            Command::Start(None, None)
        } else {
            Command::Stop(None)
        })
    }

    /// Exports the latest retrospective take.
    pub fn save_retrospective(&self) -> Result<(), MidiError> {
        self.send(Command::Retrospective(None))
    }

    /// Saves up to two minutes of live input ending at the supplied MIDI clock time.
    /// An explicit recording, if any, continues uninterrupted.
    pub fn save_recent(&self, now_us: u64) -> Result<(), MidiError> {
        self.send(Command::Retrospective(Some(now_us)))
    }

    /// Exports the indicated candidate. A failed save leaves it available.
    pub fn recover(&self, info: &RecoveryInfo) -> Result<(), MidiError> {
        self.send(Command::Resolve(info.path.clone(), true))
    }

    /// Explicitly discards only the indicated candidate.
    pub fn discard(&self, info: &RecoveryInfo) -> Result<(), MidiError> {
        self.send(Command::Resolve(info.path.clone(), false))
    }

    /// Latest number of events retained by the retrospective ring.
    pub fn event_count(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }

    /// Requests final drain, sync and clean removal without waiting for I/O.
    pub fn shutdown(&self, now: u64) -> Result<(), MidiError> {
        self.send(Command::Shutdown(now))
    }

    /// Completion notification for async application shutdown.
    pub fn completion(&self) -> Receiver<()> {
        self.done.clone()
    }
}

struct Recorder {
    recovery: Option<PathBuf>,
    recovering: Option<mpsc::Receiver<Result<RecordingUpdate, MidiError>>>,
    updates: Sender<RecordingUpdate>,
    count: Arc<AtomicUsize>,
    channels: u16,
    tracks: TrackHistory,
    sources: [Option<Box<Source>>; INPUTS],
    retrospective: RetrospectiveMidiBuffer,
    explicit: Option<Take>,
    exporter: Option<Exporter>,
    journal: Journal,
    candidates: Vec<Candidate>,
    scanned: bool,
}

impl Recorder {
    fn new(
        recovery: Option<PathBuf>,
        updates: Sender<RecordingUpdate>,
        count: Arc<AtomicUsize>,
        exporter: Exporter,
    ) -> Self {
        Self {
            recovery,
            recovering: None,
            updates,
            count,
            channels: u16::MAX,
            tracks: TrackHistory::default(),
            sources: Default::default(),
            retrospective: RetrospectiveMidiBuffer::new(),
            explicit: None,
            journal: Journal::default(),
            candidates: Vec::new(),
            scanned: false,
            exporter: Some(exporter),
        }
    }

    fn notify(&self, update: RecordingUpdate) {
        let _ = self.updates.try_send(update);
    }

    fn status(&self, message: impl Into<String>) {
        self.notify(RecordingUpdate::Status(message.into()));
    }

    fn announce_candidate(&self) {
        self.notify(RecordingUpdate::Recovery(self.candidates.last().map(|c| {
            RecoveryInfo {
                path: c.path.clone(),
                report: c.report.clone(),
            }
        })));
    }

    fn checkpoint(&mut self) -> Result<(), MidiError> {
        let dir = self
            .recovery
            .as_deref()
            .ok_or_else(|| io::Error::other("no application data directory"))?;
        if !self.scanned {
            self.candidates =
                session::discover(dir, |err| self.status(format!("WAL read failed: {err}")))?;
            self.scanned = true;
            self.announce_candidate();
        }
        self.journal.checkpoint(dir)
    }

    fn run(&mut self, rx: mpsc::Receiver<Request>, pending: &AtomicUsize) {
        let mut next = Instant::now();
        loop {
            if Instant::now() >= next {
                if let Err(err) = self.checkpoint() {
                    self.status(format!("WAL checkpoint failed, retrying: {err}"));
                }
                next = Instant::now() + Duration::from_secs(1);
            }
            let mut wait = next.saturating_duration_since(Instant::now());
            if self.recovering.is_some() {
                self.poll_recovery();
                wait = wait.min(Duration::from_millis(4));
            }
            if self.sources.iter().any(Option::is_some) {
                let published = self.boundary();
                if pending.load(Ordering::SeqCst) == 0 {
                    self.drain(published);
                }
                wait = wait.min(Duration::from_millis(4));
            }
            let request = match rx.recv_timeout(wait) {
                Ok(request) => request,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    // Unclean exit: retain the journal for the next launch.
                    self.drain(self.boundary());
                    if let Err(err) = self.checkpoint() {
                        self.status(format!("Last WAL checkpoint failed: {err}"));
                    }
                    self.finish_exports();
                    break;
                }
            };
            pending.fetch_sub(1, Ordering::SeqCst);
            self.drain(request.0);
            if let Command::Shutdown(now) = request.1 {
                for slot in 0..INPUTS {
                    self.release(slot, now);
                }
                if let Err(err) = self.finish(now) {
                    self.status(format!("Recording shutdown failed: {err}"));
                }
                break;
            }
            if let Err(err) = self.handle(request.1) {
                self.status(format!("Recording operation failed: {err}"));
            }
        }
    }

    fn boundary(&self) -> Boundary {
        self.sources.each_ref().map(|s| {
            s.as_ref()
                .map_or(0, |s| s.position.published.load(Ordering::SeqCst))
        })
    }

    fn drain(&mut self, boundary: Boundary) {
        // Each producer is chronological. Break ties by slot, preserving FIFO order.
        while let Some(slot) = self
            .sources
            .iter()
            .enumerate()
            .filter_map(|(slot, source)| {
                let source = source.as_ref()?;
                if source.consumed == boundary[slot] {
                    return None;
                }
                Some((source.rx.peek().ok()?.time(), slot))
            })
            .min()
            .map(|(_, slot)| slot)
        {
            let Some(source) = &mut self.sources[slot] else {
                break;
            };
            let Ok(entry) = source.rx.pop() else { break };
            source.consumed = source.consumed.wrapping_add(1);
            let event = match entry {
                Entry::Event(event) => event,
                Entry::Gap(now) => {
                    source.prefixes.fill(None);
                    source.physical = HeldMidi::default();
                    if let Some(mut source) = self.sources[slot].take() {
                        source
                            .held
                            .release(now, source.port, |event| self.capture(event));
                        self.sources[slot] = Some(source);
                    }
                    continue;
                }
            };
            // InputRouter emits CC88 immediately before its note, with the
            // same timestamp. Commit both at the note's capture boundary.
            let prefix = match event.parse() {
                ParsedMidiMessage::ControlChange {
                    channel,
                    controller: CC_HIGH_RES_VELOCITY,
                    ..
                } => {
                    source.prefixes[usize::from(channel)] = Some(event);
                    continue;
                }
                ParsedMidiMessage::NoteOn { channel, .. }
                | ParsedMidiMessage::NoteOff { channel, .. } => source.prefixes
                    [usize::from(channel)]
                .take()
                .filter(|cc| cc.monotonic_us == event.monotonic_us),
                _ => None,
            };
            // Keep tracking physical keys while excluded so their eventual
            // releases cannot cut another input's note after re-enabling.
            let excluded_release =
                source.physical.holds_release(event) && !source.held.holds_release(event);
            source.physical.apply(event);
            if excluded_release
                || event
                    .channel()
                    .is_some_and(|ch| self.channels & (1 << ch) == 0)
            {
                continue;
            }
            source.held.apply(event);
            if let Some(cc) = prefix {
                self.capture(cc);
            }
            self.capture(event);
        }
        for source in self.sources.iter().flatten() {
            let lost = source.position.dropped.swap(0, Ordering::Relaxed);
            if lost != 0 {
                self.status(format!(
                    "MIDI input {} lost {lost} recording events",
                    source.port
                ));
            }
        }
    }

    fn release(&mut self, slot: usize, now: u64) {
        if let Some(mut source) = self.sources[slot].take() {
            source
                .held
                .release(now, source.port, |event| self.capture(event));
        }
    }

    fn capture(&mut self, event: TimestampedMidiEvent) {
        self.retrospective.push(event);
        self.journal.push(event);
        if let Some(take) = &mut self.explicit {
            take.push(event);
        }
        self.count
            .store(self.retrospective.len(), Ordering::Release);
    }

    fn handle(&mut self, command: Command) -> Result<(), MidiError> {
        match command {
            Command::Attach(slot, source, now) => {
                self.release(slot, now);
                self.sources[slot] = source;
            }
            Command::Pc(event) => self.capture(event),
            Command::Channels(mask, now, assignment) => {
                let disabled = (self.channels & !mask)
                    | assignment
                        .as_ref()
                        .map_or(0, |next| self.tracks.changed_channels(next));
                self.channels = mask;
                if disabled != 0 {
                    for slot in 0..INPUTS {
                        if let Some(mut source) = self.sources[slot].take() {
                            source
                                .held
                                .release_channels(disabled, now, source.port, |event| {
                                    self.capture(event)
                                });
                            self.sources[slot] = Some(source);
                        }
                    }
                }
                if let Some(assignment) = assignment {
                    self.journal.set_assignment(assignment.parts.clone());
                    self.tracks.apply(assignment, &self.retrospective);
                }
            }
            Command::Start(origin, stamp) => {
                self.explicit
                    .get_or_insert_with(|| Take::new(self.tracks.current(), origin, stamp));
            }
            Command::Stop(now) => self.stop(now)?,
            Command::Retrospective(now) => self
                .exporter
                .as_ref()
                .ok_or(MidiError::RecorderOffline)?
                .snapshot(&self.retrospective, now, &self.tracks)?,
            Command::Resolve(path, export) => self.resolve(&path, export)?,
            Command::Shutdown(_) => {}
        }
        Ok(())
    }

    fn stop(&mut self, now: Option<u64>) -> Result<(), MidiError> {
        if let Some(take) = self.explicit.take() {
            if take.is_empty() {
                self.status("Recording stopped (no events)");
            } else {
                self.exporter
                    .as_ref()
                    .ok_or(MidiError::RecorderOffline)?
                    .explicit(take, now)?;
            }
        }
        Ok(())
    }

    fn resolve(&mut self, path: &Path, export: bool) -> Result<(), MidiError> {
        // A queued double click must never resolve the following candidate.
        let Some(candidate) = self.candidates.last().filter(|c| c.path == path) else {
            return Ok(());
        };
        if self.recovering.is_some() {
            return Ok(());
        }
        if export {
            self.recovering = Some(
                self.exporter
                    .as_ref()
                    .ok_or(MidiError::RecorderOffline)?
                    .recover(candidate.report.clone())?,
            );
        } else {
            self.remove_candidate()?;
            self.status("Recovery discarded");
        }
        Ok(())
    }

    fn remove_candidate(&mut self) -> Result<(), MidiError> {
        if let Some(candidate) = self.candidates.last() {
            fs::remove_file(&candidate.path)?;
            self.candidates.pop();
            self.announce_candidate();
        }
        Ok(())
    }

    fn poll_recovery(&mut self) {
        let Some(rx) = &self.recovering else { return };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(MidiError::RecorderOffline),
        };
        self.recovering = None;
        match result {
            Ok(saved) => {
                self.notify(saved);
                if let Err(err) = self.remove_candidate() {
                    self.status(format!(
                        "Recovered MIDI saved, could not remove WAL ({err})"
                    ));
                }
            }
            Err(err) => self.status(format!("MIDI recovery failed ({err})")),
        }
    }

    fn finish_exports(&mut self) -> bool {
        let saved = self.exporter.take().is_some_and(Exporter::finish);
        self.poll_recovery();
        saved
    }

    fn finish(&mut self, now: u64) -> Result<(), MidiError> {
        let checkpoint = self.checkpoint();
        // A broken recovery directory must not prevent exporting a live take.
        let stop = self.stop(Some(now));
        let saved = self.finish_exports();
        stop?;
        checkpoint?;
        if saved {
            std::mem::take(&mut self.journal).clean()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MidiWalWriter, load_smf_file, recover_wal_file};

    type TestResult = Result<(), Box<dyn std::error::Error>>;
    const ON: TimestampedMidiEvent = TimestampedMidiEvent::note_on(10, 3, 62, 100, 5, 1);
    const OFF: TimestampedMidiEvent = TimestampedMidiEvent::note_off(200_000, 3, 62, 0, 5, 1);

    #[test]
    fn channel_changes_cut_hardware_only_in_both_exports_and_journal() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("wal");
        let (mut worker, updates) =
            RecordingWorker::start(Some(dir.clone()), root.path().join("mid"))?;
        let mut input = worker.connect(5, 0)?;
        worker.set_recording(true)?;
        input.push(ON);
        input.push(TimestampedMidiEvent::control_change(20, 3, 64, 127, 5, 1));
        input.push(TimestampedMidiEvent::note_on(30, 15, 65, 90, 5, 1));
        worker.set_recorded_channels(1 << 15, 100_000)?;
        input.push(TimestampedMidiEvent::note_on(110_000, 3, 66, 90, 5, 1));
        input.push(TimestampedMidiEvent::control_change(
            120_000, 3, 1, 75, 5, 1,
        ));
        worker.push_pc(TimestampedMidiEvent::note_on(130_000, 3, 70, 80, 0, 1))?;
        worker.push_pc(TimestampedMidiEvent::note_off(140_000, 3, 70, 0, 0, 1))?;
        worker.set_recorded_channels(u16::MAX, 150_000)?;
        input.push(TimestampedMidiEvent::control_change(
            200_000, 3, 88, 98, 5, 1,
        ));
        input.push(OFF);
        input.push(TimestampedMidiEvent::note_on(210_000, 3, 66, 0, 5, 1));
        input.push(TimestampedMidiEvent::control_change(
            220_000, 3, 64, 0, 5, 1,
        ));
        input.push(TimestampedMidiEvent::note_off(230_000, 15, 65, 0, 5, 1));
        input.push(TimestampedMidiEvent::control_change(
            240_000, 3, 88, 12, 5, 1,
        ));
        input.push(TimestampedMidiEvent::note_on(240_000, 3, 62, 80, 5, 1));
        input.push(TimestampedMidiEvent::note_off(250_000, 3, 62, 0, 5, 1));
        worker.set_recording(false)?;
        worker.save_recent(260_000)?;
        let done = worker.completion();
        drop(worker);
        done.recv_blocking()?;
        let wal = recover_wal_file(fs::read_dir(dir)?.next().ok_or("missing WAL")??.path())?;
        assert_eq!(wal.events.len(), 11);
        assert_eq!(wal.events[3].monotonic_us, 100_000);
        assert_eq!(wal.events[4].monotonic_us, 100_000);
        let expected: Vec<_> = wal.events.iter().map(|e| e.bytes).collect();
        assert_eq!(
            expected,
            [
                ON.bytes,
                [0xb3, 64, 127],
                [0x9f, 65, 90],
                [0xb3, 64, 0],
                OFF.bytes,
                [0x93, 70, 80],
                [0x83, 70, 0],
                [0x8f, 65, 0],
                [0xb3, 88, 12],
                [0x93, 62, 80],
                OFF.bytes
            ]
        );
        let mut saved = 0;
        while let Ok(update) = updates.try_recv() {
            if let RecordingUpdate::Saved(path) = update {
                let take = load_smf_file(path)?;
                let bytes: Vec<_> = take.events.iter().map(|e| e.event.bytes).collect();
                assert_eq!(bytes, expected);
                saved += 1;
            }
        }
        assert_eq!(saved, 2);
        Ok(())
    }

    #[test]
    fn overflow_releases_only_the_failed_input_at_the_gap() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("wal");
        let (mut worker, updates) =
            RecordingWorker::start(Some(dir.clone()), root.path().join("mid"))?;
        // Suppress idle draining. Commands still drain to their original cursors.
        worker.pending.fetch_add(1, Ordering::SeqCst);
        let mut input = worker.connect(5, 0)?;
        let mut other = worker.connect_at(1, 6, 0)?;
        worker.set_recording(true)?;
        input.push(ON);
        other.push(TimestampedMidiEvent::note_on(20, 4, 63, 90, 6, 1));
        input.push(TimestampedMidiEvent::control_change(30, 3, 64, 127, 5, 1));
        input.push(TimestampedMidiEvent::pitch_bend(40, 3, 9000, 5, 1));
        while input.tx.slots() > 1 {
            input.push(TimestampedMidiEvent::control_change(
                200_000, 3, 88, 1, 5, 1,
            ));
        }
        input.push(OFF);
        input.push(OFF);
        worker.set_recorded_channels(u16::MAX, 200_000)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while input.tx.slots() < 3 {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        input.push(TimestampedMidiEvent::note_on(200_000, 3, 65, 90, 5, 1));
        other.push(TimestampedMidiEvent::note_off(250_000, 4, 63, 0, 6, 1));
        worker.disconnect(300_000)?;
        worker.set_recording(false)?;
        worker.save_recent(310_000)?;
        let done = worker.completion();
        drop(worker);
        done.recv_blocking()?;
        let wal = recover_wal_file(fs::read_dir(dir)?.next().ok_or("missing WAL")??.path())?;
        let bytes: Vec<_> = wal.events.iter().map(|e| e.bytes).collect();
        assert_eq!(bytes.len(), 10);
        assert!(wal.events[4..7].iter().all(|e| e.monotonic_us == 200_000));
        for release in [OFF.bytes, [0xb3, 64, 0], [0xe3, 0, 64]] {
            assert!(bytes[4..7].contains(&release));
        }
        assert_eq!(bytes[7..], [[0x93, 65, 90], [0x84, 63, 0], [0x83, 65, 0]]);
        let mut saved = 0;
        let mut warned = false;
        while let Ok(update) = updates.try_recv() {
            if let RecordingUpdate::Status(message) = &update {
                warned |= message == "MIDI input 5 lost 2 recording events";
            }
            if let RecordingUpdate::Saved(path) = update {
                let take = load_smf_file(path)?;
                assert_eq!(
                    take.events
                        .iter()
                        .map(|e| e.event.bytes)
                        .collect::<Vec<_>>(),
                    bytes
                );
                saved += 1;
            }
        }
        assert!(warned);
        assert_eq!(saved, 2);
        Ok(())
    }

    #[test]
    fn reconnect_releases_only_its_slot_and_shutdown_closes_the_rest() -> TestResult {
        let root = tempfile::tempdir()?;
        let (mut worker, updates) =
            RecordingWorker::start(Some(root.path().join("wal")), root.path().join("mid"))?;
        assert!(worker.connect_at(16, 5, 0).is_err());
        assert!(worker.disconnect_at(16, 0).is_err());
        let mut a = worker.connect(5, 0)?;
        let mut b = worker.connect_at(1, 6, 0)?;
        let mut pedal = worker.connect_at(15, 7, 0)?;
        worker.set_recording(true)?;
        a.push(ON);
        b.push(TimestampedMidiEvent::note_on(50_000, 4, 62, 90, 6, 1));
        pedal.push(TimestampedMidiEvent::control_change(
            100_000, 4, 64, 127, 7, 1,
        ));
        drop(a);
        let mut replacement = worker.connect_at(0, 8, 200_000)?;
        replacement.push(TimestampedMidiEvent::note_on(300_000, 3, 67, 80, 8, 1));
        drop(pedal);
        worker.disconnect_at(15, 400_000)?;
        worker.shutdown(500_000)?;
        worker.completion().recv_blocking()?;
        assert_eq!(worker.event_count(), 8);
        while let Ok(update) = updates.try_recv() {
            if let RecordingUpdate::Saved(path) = update {
                let take = load_smf_file(path)?;
                let bytes: Vec<_> = take.events.iter().map(|e| e.event.bytes).collect();
                assert_eq!(
                    bytes,
                    [
                        ON.bytes,
                        [0x94, 62, 90],
                        [0xb4, 64, 127],
                        OFF.bytes,
                        [0x93, 67, 80],
                        [0xb4, 64, 0],
                        [0x83, 67, 0],
                        [0x84, 62, 0]
                    ]
                );
                return Ok(());
            }
        }
        Err("missing explicit recording".into())
    }

    fn prior_session(dir: &Path) -> Result<PathBuf, MidiError> {
        let path = dir.join("session_1000_42.wal");
        let mut writer = MidiWalWriter::create(&path)?;
        writer.append_batch(&[ON, OFF])?;
        writer.flush()?;
        Ok(path)
    }

    fn candidate(updates: &Receiver<RecordingUpdate>) -> io::Result<RecoveryInfo> {
        match updates.recv_blocking() {
            Ok(RecordingUpdate::Recovery(Some(info))) => Ok(info),
            other => Err(io::Error::other(format!(
                "expected recovery, got {other:?}"
            ))),
        }
    }

    #[test]
    fn another_crash_during_startup_keeps_both_generations_recoverable() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("recovery");
        let out = root.path().join("out");
        let old = prior_session(&dir)?;
        let original = fs::read(&old)?;
        let (worker, updates) = RecordingWorker::start(Some(dir.clone()), out.clone())?;
        assert_eq!(candidate(&updates)?.path, old);
        worker.push_pc(ON)?;
        let done = worker.completion();
        // Abandon the second session before resolving the old candidate.
        drop(worker);
        done.recv_blocking()?;
        assert_eq!(fs::read(&old)?, original);
        assert_eq!(fs::read_dir(&dir)?.count(), 2);

        let (worker, updates) = RecordingWorker::start(Some(dir.clone()), out)?;
        let newest = candidate(&updates)?;
        assert_ne!(newest.path, old);
        assert_eq!(newest.report.events, [ON]);
        worker.discard(&newest)?;
        worker.discard(&newest)?;
        let first = candidate(&updates)?;
        assert_eq!(first.path, old);
        assert_eq!(first.report.events, [ON, OFF]);
        worker.shutdown(300_000)?;
        worker.completion().recv_blocking()?;
        assert_eq!(fs::read(&old)?, original);
        assert_eq!(fs::read_dir(dir)?.count(), 1);
        Ok(())
    }

    #[test]
    fn failed_export_keeps_wal_and_in_memory_candidate_for_retry() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("recovery");
        let out = root.path().join("out");
        fs::write(&out, b"not a directory")?;
        let old = prior_session(&dir)?;
        let (worker, updates) = RecordingWorker::start(Some(dir.clone()), out.clone())?;
        let info = candidate(&updates)?;
        worker.recover(&info)?;
        assert!(
            matches!(updates.recv_blocking()?, RecordingUpdate::Status(s) if s.contains("failed"))
        );
        assert_eq!(recover_wal_file(&old)?.events, [ON, OFF]);
        fs::remove_file(out)?;
        // No new scan or new worker. Retry the same in-memory candidate.
        worker.recover(&info)?;
        let RecordingUpdate::Saved(path) = updates.recv_blocking()? else {
            return Err("retry failed".into());
        };
        assert_eq!(load_smf_file(path)?.notes.len(), 1);
        assert!(matches!(
            updates.recv_blocking()?,
            RecordingUpdate::Recovery(None)
        ));
        assert!(!old.exists());
        worker.shutdown(300_000)?;
        worker.completion().recv_blocking()?;
        assert_eq!(fs::read_dir(dir)?.count(), 0);
        Ok(())
    }

    #[test]
    fn explicit_boundaries_and_disconnect_releases_are_independent_of_worker_lag() -> TestResult {
        let root = tempfile::tempdir()?;
        let (mut worker, updates) =
            RecordingWorker::start(Some(root.path().join("wal")), root.path().join("mid"))?;
        let mut input = worker.connect(5, 0)?;
        input.push(TimestampedMidiEvent::control_change(1, 3, 1, 75, 5, 1));
        worker.set_recording(true)?;
        input.push(ON);
        input.push(TimestampedMidiEvent::control_change(20, 3, 64, 127, 5, 1));
        drop(input);
        worker.disconnect(200_000)?;
        worker.set_recording(false)?;
        worker.push_pc(TimestampedMidiEvent::note_on(300_000, 0, 42, 100, 0, 1))?;
        worker.save_retrospective()?;
        worker.shutdown(400_000)?;
        worker.completion().recv_blocking()?;
        assert_eq!(worker.event_count(), 6);
        let mut saved = Vec::new();
        while let Ok(update) = updates.try_recv() {
            if let RecordingUpdate::Saved(path) = update {
                saved.push(path);
            }
        }
        assert_eq!(saved.len(), 2);
        let explicit = load_smf_file(&saved[0])?;
        let bytes: Vec<_> = explicit.events.iter().map(|e| e.event.bytes).collect();
        assert_eq!(&bytes[..2], &[ON.bytes, [0xb3, 64, 127]]);
        assert_eq!(bytes.len(), 4);
        assert!(bytes[2..].contains(&OFF.bytes));
        assert!(bytes[2..].contains(&[0xb3, 64, 0]));
        assert!(load_smf_file(&saved[1])?.notes.len() >= 2);
        Ok(())
    }

    #[test]
    fn recent_save_during_long_recording_is_a_separate_file_and_capture_continues() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("wal");
        let (mut worker, updates) =
            RecordingWorker::start(Some(dir.clone()), root.path().join("mid"))?;
        let mut input = worker.connect(5, 0)?;
        worker.set_recording(true)?;
        input.push(ON);
        input.push(OFF);
        // More than two minutes of earlier input and several recording chunks.
        for i in 1..=12_000 {
            input.push(TimestampedMidiEvent::control_change(
                i * 20_000 + 200_000,
                3,
                11,
                70,
                5,
                1,
            ));
        }
        input.push(TimestampedMidiEvent::note_on(250_000_000, 3, 65, 90, 5, 1));
        input.push(TimestampedMidiEvent::note_off(251_000_000, 3, 65, 0, 5, 1));
        worker.push_pc(TimestampedMidiEvent::note_on(359_000_000, 0, 71, 80, 0, 1))?;
        worker.save_recent(360_000_000)?;
        worker.push_pc(TimestampedMidiEvent::note_off(361_000_000, 0, 71, 0, 0, 1))?;
        input.push(TimestampedMidiEvent::note_on(362_000_000, 3, 76, 75, 5, 1));
        input.push(TimestampedMidiEvent::note_off(363_000_000, 3, 76, 0, 5, 1));
        worker.set_recording(false)?;
        worker.shutdown(364_000_000)?;
        worker.completion().recv_blocking()?;
        let mut saved = Vec::new();
        while let Ok(update) = updates.try_recv() {
            match update {
                RecordingUpdate::Saved(path) => saved.push(path),
                RecordingUpdate::Status(message) => return Err(message.into()),
                _ => {}
            }
        }
        assert_eq!(saved.len(), 2);
        assert!(
            saved[0]
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("last_2min_"))
        );
        let clip = load_smf_file(&saved[0])?;
        let full = load_smf_file(&saved[1])?;
        assert_eq!(
            clip.notes.iter().map(|n| n.pitch).collect::<Vec<_>>(),
            [65, 71]
        );
        assert_eq!(clip.notes[1].end_us - clip.notes[1].start_us, 1_000_000);
        assert_eq!(
            full.notes.iter().map(|n| n.pitch).collect::<Vec<_>>(),
            [62, 65, 71, 76]
        );
        assert_eq!(full.notes[2].end_us - full.notes[2].start_us, 2_000_000);
        assert_eq!(full.events.len(), 12_008);
        assert_eq!(fs::read_dir(dir)?.count(), 0);
        Ok(())
    }

    #[test]
    fn failed_background_save_retains_session_after_clean_quit() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("wal");
        let out = root.path().join("out");
        fs::write(&out, b"not a directory")?;
        let (worker, updates) = RecordingWorker::start(Some(dir.clone()), out)?;
        worker.set_recording(true)?;
        worker.push_pc(ON)?;
        worker.push_pc(OFF)?;
        worker.save_recent(250_000)?;
        worker.shutdown(300_000)?;
        worker.completion().recv_blocking()?;
        let mut failures = 0;
        while let Ok(update) = updates.try_recv() {
            if matches!(update,RecordingUpdate::Status(s) if s.contains("failed")) {
                failures += 1;
            }
        }
        assert_eq!(failures, 2);
        let path = fs::read_dir(dir)?.next().ok_or("missing WAL")??.path();
        assert_eq!(recover_wal_file(path)?.events, [ON, OFF]);
        Ok(())
    }
}
