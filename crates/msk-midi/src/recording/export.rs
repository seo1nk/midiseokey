//! Serialize live saves in request order, independently of input and WAL checkpoints.
use super::*;
use std::sync::atomic::AtomicBool;
use std::thread::{Builder, JoinHandle};

/// Grow by 64 KiB at a time. Stopping moves only the chunk list to the writer.
#[derive(Default)]
pub(super) struct Take {
    tracks: TrackHistory,
    origin: Option<u64>,
    stamp: Option<u64>,
    chunks: Vec<Vec<TimestampedMidiEvent>>,
    len: usize,
}

impl Take {
    pub(super) fn new(tracks: TrackHistory, origin: Option<u64>, stamp: Option<u64>) -> Self {
        Self {
            tracks,
            origin,
            stamp,
            ..Default::default()
        }
    }

    fn write(mut self, stop: Option<u64>) -> Result<Vec<u8>, MidiError> {
        // Complete only the exported take. Stop must not release the monitor,
        // mutate the always-on buffer or interrupt an ongoing performance.
        if let Some(now) = stop {
            let mut held = [HeldMidi::default(), HeldMidi::default()];
            for &event in self.chunks.iter().flatten() {
                held[usize::from(event.port_id != 0)].apply(event);
            }
            for (port, source) in held.iter_mut().enumerate() {
                source.release(now, port as u16, |e| self.push(e));
            }
        }
        self.tracks.compile()?.write_take(
            self.chunks.iter().flatten().copied(),
            self.len,
            self.origin,
            stop,
        )
    }

    pub(super) fn push(&mut self, event: TimestampedMidiEvent) {
        if self.chunks.last().is_none_or(|c| c.len() == c.capacity()) {
            self.chunks.push(Vec::with_capacity(4096));
        }
        if let Some(chunk) = self.chunks.last_mut() {
            chunk.push(event);
            self.len += 1;
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }
}

type ExportResult = Result<RecordingUpdate, MidiError>;

enum Job {
    Recovery(Arc<WalRecoveryReport>, mpsc::Sender<ExportResult>),
    Explicit(Take, Option<u64>),
    Retrospective(RetrospectiveMidiBuffer, Option<u64>, TrackHistory),
}

impl Job {
    fn save(self, dir: &Path) -> Result<RecordingUpdate, MidiError> {
        let mut stamp = None;
        let (prefix, bytes, truncated) = match self {
            Self::Recovery(report, _) => ("recovered", recovered_smf(&report)?, false),
            Self::Explicit(take, stop) => {
                stamp = take.stamp;
                ("rec", take.write(stop)?, false)
            }
            Self::Retrospective(mut snapshot, Some(now), tracks) => {
                let tracks = tracks.compile()?;
                tracks.prepare(&mut snapshot);
                let (events, truncated) = snapshot.recent(now);
                let Some(events) = events else {
                    return Ok(RecordingUpdate::Status(if truncated {
                        "Buffer full · no live notes left in the retained portion".into()
                    } else {
                        "No live notes in the last 2 minutes".into()
                    }));
                };
                let bytes = tracks.write_clip(&events)?;
                ("last_2min", bytes, truncated)
            }
            Self::Retrospective(mut snapshot, None, tracks) => {
                let tracks = tracks.compile()?;
                tracks.prepare(&mut snapshot);
                let Some(take) = snapshot.extract_latest_take(DEFAULT_TAKE_SILENCE_GAP_US) else {
                    return Ok(RecordingUpdate::Status(
                        "No retrospective MIDI events captured".into(),
                    ));
                };
                let bytes = tracks.write_clip(&take.events)?;
                ("retro_take", bytes, false)
            }
        };
        let path = session::save(dir, prefix, &bytes, stamp)?;
        Ok(if truncated {
            RecordingUpdate::Status(format!(
                "Buffer full · saved partial MIDI → {}",
                path.display()
            ))
        } else {
            RecordingUpdate::Saved(path)
        })
    }
}

pub(super) struct Exporter {
    tx: mpsc::Sender<Job>,
    thread: JoinHandle<bool>,
    pending: Arc<AtomicBool>,
}

impl Exporter {
    pub(super) fn start(dir: PathBuf, updates: Sender<RecordingUpdate>) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel::<Job>();
        let pending = Arc::new(AtomicBool::new(false));
        let busy = pending.clone();
        let thread = Builder::new()
            .name("msk-midi-export".into())
            .spawn(move || {
                let mut success = true;
                for job in rx {
                    let retrospective = matches!(job, Job::Retrospective(..));
                    if let Job::Recovery(_, ref done) = job {
                        // Keep the old WAL locked until the recorder processes
                        // the result. A failed recovery never taints a live take.
                        let done = done.clone();
                        let _ = done.send(job.save(&dir));
                        continue;
                    }
                    let result = job.save(&dir);
                    if retrospective {
                        busy.store(false, Ordering::Release);
                    }
                    let update = result.unwrap_or_else(|err| {
                        success = false;
                        RecordingUpdate::Status(format!("MIDI save failed: {err}"))
                    });
                    let _ = updates.try_send(update);
                }
                success
            })?;
        Ok(Self {
            tx,
            thread,
            pending,
        })
    }

    pub(super) fn recover(
        &self,
        report: Arc<WalRecoveryReport>,
    ) -> Result<mpsc::Receiver<ExportResult>, MidiError> {
        let (tx, rx) = mpsc::channel();
        self.tx
            .send(Job::Recovery(report, tx))
            .map_err(|_| MidiError::RecorderOffline)?;
        Ok(rx)
    }

    pub(super) fn explicit(&self, take: Take, stop: Option<u64>) -> Result<(), MidiError> {
        self.tx
            .send(Job::Explicit(take, stop))
            .map_err(|_| MidiError::RecorderOffline)
    }

    pub(super) fn snapshot(
        &self,
        ring: &RetrospectiveMidiBuffer,
        now: Option<u64>,
        tracks: &TrackHistory,
    ) -> Result<(), MidiError> {
        // Repeated clicks cannot queue copies of the ring behind a slow disk.
        if self.pending.swap(true, Ordering::AcqRel) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "A retrospective save is in progress",
            )
            .into());
        }
        self.tx
            .send(Job::Retrospective(ring.clone(), now, tracks.clone()))
            .map_err(|_| MidiError::RecorderOffline)
    }

    /// Only the recording worker joins the exporter, and only at shutdown.
    pub(super) fn finish(self) -> bool {
        drop(self.tx);
        self.thread.join().unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_recovery_keeps_its_wal_and_allows_a_new_take() -> Result<(), MidiError> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("session_1000_42.wal");
        let mut writer = crate::MidiWalWriter::create(&path)?;
        writer.append_event(TimestampedMidiEvent::note_on(0, 0, 60, 90, 0, 0))?;
        writer.flush()?;
        drop(writer);

        let (tx, rx) = mpsc::channel();
        let exporter = Exporter {
            tx,
            thread: std::thread::spawn(|| true),
            pending: Arc::default(),
        };
        let (updates, _) = async_channel::unbounded();
        let mut recorder = Recorder::new(None, updates, Arc::default(), exporter);
        recorder.candidates = session::discover(root.path(), |_| {})?;
        recorder.resolve(&path, true)?;
        let Ok(Job::Recovery(_, done)) = rx.try_recv() else {
            return Err(MidiError::RecorderOffline);
        };
        // Deliberately withhold the acknowledgement while capturing a new take.
        recorder.resolve(&path, false)?;
        recorder.resolve(&path, true)?;
        recorder.handle(Command::Start(Some(1), None))?;
        recorder.capture(TimestampedMidiEvent::note_on(2, 0, 72, 90, 0, 0));
        recorder.capture(TimestampedMidiEvent::note_off(3, 0, 72, 0, 0, 0));
        recorder.handle(Command::Stop(Some(4)))?;
        assert!(matches!(rx.try_recv(), Ok(Job::Explicit(take, Some(4))) if take.len == 2));
        assert!(path.exists());
        assert!(done.send(Err(MidiError::RecorderOffline)).is_ok());
        recorder.poll_recovery();
        assert!(path.exists());
        recorder.resolve(&path, true)?;
        assert!(matches!(rx.try_recv(), Ok(Job::Recovery(..))));
        assert!(recorder.finish_exports());
        Ok(())
    }

    #[test]
    fn stalled_writer_does_not_block_capture_or_queue_repeated_snapshots() -> Result<(), MidiError>
    {
        // The receiver deliberately does not consume a single job during capture.
        let (tx, rx) = mpsc::channel();
        let exporter = Exporter {
            tx,
            thread: std::thread::spawn(|| true),
            pending: Arc::default(),
        };
        let (updates, _) = async_channel::unbounded();
        let mut recorder = Recorder::new(None, updates, Arc::default(), exporter);
        recorder.handle(Command::Start(None, None))?;
        recorder.capture(TimestampedMidiEvent::note_on(1, 0, 60, 120, 0, 0));
        recorder.handle(Command::Retrospective(Some(2)))?;
        for i in 3..10_003 {
            recorder.capture(TimestampedMidiEvent::control_change(i, 0, 11, 100, 0, 0));
        }
        assert!(
            recorder
                .handle(Command::Retrospective(Some(10_003)))
                .is_err()
        );
        recorder.capture(TimestampedMidiEvent::note_off(10_004, 0, 60, 0, 0, 0));
        recorder.handle(Command::Stop(None))?;
        assert_eq!(recorder.retrospective.len(), 10_002);
        assert!(matches!(rx.try_recv(),Ok(Job::Retrospective(s,Some(2),_)) if s.len()==1));
        assert!(
            matches!(rx.try_recv(),Ok(Job::Explicit(take,_)) if take.len==10_002 && take.chunks.len()==3)
        );
        assert!(rx.try_recv().is_err());
        assert!(recorder.finish_exports());
        Ok(())
    }
}
