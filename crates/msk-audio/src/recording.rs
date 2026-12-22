//! Master takes, written by a thread that neither the callback nor the MIDI
//! recorder ever waits for (`docs/architecture.md` §8.2).
mod wav;

use crate::{
    AudioEngineHandle, AudioError, AudioTelemetrySnapshot, MasterBlock, MasterOutput,
    monitor::TapSwitch,
};
use std::{
    io,
    path::PathBuf,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use wav::WavFile;
pub use wav::WavFormat;

const POLL: Duration = Duration::from_millis(4);
// Lets a block that was being copied when the last take ended arrive and go.
const SETTLE: Duration = Duration::from_millis(200);
const STALL: Duration = Duration::from_secs(2);

/// Progress of one take. Messages for a take end with `Saved` or `Incomplete`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WavUpdate {
    /// Audio is missing or stopped arriving at this position. Sent once, while
    /// the take goes on. The finished file will be marked incomplete.
    Interrupted(Duration),
    /// The whole take is on disk.
    Saved {
        /// Finished file.
        path: PathBuf,
        /// 24-bit samples had to be limited to 0 dBFS.
        clipped: bool,
        /// Plug-in latency differed between the start and the end, so part of
        /// the take is shifted against MIDI recorded with it.
        latency_changed: bool,
    },
    /// Audio is missing, or the file could not be written to the end.
    Incomplete {
        /// What could be kept, if anything.
        path: Option<PathBuf>,
        /// Reason and position for the player.
        reason: String,
    },
}

enum Command {
    Begin {
        id: u64,
        dir: PathBuf,
        format: WavFormat,
        rate: u32,
        start: u64,
        expected: u64,
    },
    End {
        frame: u64,
        latency_changed: bool,
    },
    Close,
}

/// Records the post-effects Master mix. The local piano monitor, listening
/// levels and test tones are not part of it.
pub struct MasterRecorder {
    commands: Sender<Command>,
    switch: TapSwitch,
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
        let switch = output.switch();
        let (commands, rx) = mpsc::channel();
        let worker = Worker {
            switch: switch.clone(),
            output,
            commands: rx,
            report,
            takes: Vec::new(),
            position: 0,
            heard: Instant::now(),
            closing: false,
        };
        let thread = thread::Builder::new()
            .name("msk-wav".into())
            .spawn(move || worker.run())
            .map_err(|err| AudioError::Stream(err.to_string()))?;
        Ok(Self {
            commands,
            switch,
            thread,
            pdc: 0,
        })
    }

    /// Starts a take at `at_us` on the MIDI clock. `id` names the file too.
    /// File errors arrive as an update. Only a missing output fails here.
    pub fn begin(
        &mut self,
        handle: &AudioEngineHandle,
        id: u64,
        dir: PathBuf,
        format: WavFormat,
        at_us: u64,
    ) -> Result<(), AudioError> {
        self.switch.open();
        // Read after opening. Everything later than this block is captured.
        let now = handle.telemetry_snapshot();
        let sent = if now.has_measured_buffer
            && at_us.saturating_sub(now.callback_anchor_us) < STALL.as_micros() as u64
        {
            self.pdc = master_pdc(handle, &now);
            self.send(Command::Begin {
                id,
                dir,
                format,
                rate: now.sample_rate,
                start: frame_at(&now, at_us) + self.pdc,
                expected: now.total_frames_processed + 2 * u64::from(now.buffer_frames),
            })
        } else {
            Err(AudioError::Offline)
        };
        if sent.is_err() {
            self.switch.close();
        }
        sent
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

struct Take {
    id: u64,
    file: WavFile,
    rate: u32,
    start: u64,
    /// The recording was not open for frames before this one.
    expected: u64,
    end: Option<u64>,
    next: u64,
    lost: u64,
    interrupted: Option<Duration>,
    latency_changed: bool,
}

impl Take {
    fn done(&self) -> bool {
        self.end.is_some_and(|end| self.next >= end)
    }

    fn position(&self) -> Duration {
        Duration::from_secs_f64((self.next - self.start) as f64 / f64::from(self.rate))
    }

    fn write(&mut self, block: &MasterBlock) -> io::Result<()> {
        let end = self.end.unwrap_or(u64::MAX);
        let from = block.start_frame.min(end);
        if from > self.next {
            let lost = from.saturating_sub(self.next.max(self.expected));
            if lost > 0 {
                self.lost += lost;
                self.interrupted.get_or_insert(self.position());
            }
            self.file.silence(from - self.next)?;
            self.next = from;
        }
        let frames = block.left().len() as u64;
        let to = (block.start_frame + frames).min(end);
        if to > self.next {
            let range = (self.next - block.start_frame) as usize..(to - block.start_frame) as usize;
            self.file
                .write(&block.left()[range.clone()], &block.right()[range])?;
            self.next = to;
        }
        Ok(())
    }

    /// `closing` accepts the last received audio as the end of the take.
    fn finish(mut self, closing: bool) -> (u64, WavUpdate) {
        let reached = self.next.min(self.end.unwrap_or(self.next));
        let frames = reached.saturating_sub(self.start);
        let reason = if let Some(at) = self.interrupted {
            let at = clock(at);
            if self.lost > 0 {
                let ms = self.lost * 1000 / u64::from(self.rate);
                Some(format!("{} ms of audio missing, first at {at}", ms.max(1)))
            } else {
                Some(format!("audio stopped at {at}"))
            }
        } else if !closing && !self.done() {
            Some(format!("audio stopped at {}", clock(self.position())))
        } else {
            None
        };
        let update = if let Some(reason) = reason {
            WavUpdate::Incomplete {
                path: self.file.abandon(frames),
                reason,
            }
        } else if frames == 0 {
            self.file.discard();
            WavUpdate::Incomplete {
                path: None,
                reason: "the take was too short".into(),
            }
        } else {
            let clipped = self.file.clipped();
            match self.file.finish(frames, !closing) {
                Ok(path) => WavUpdate::Saved {
                    path,
                    clipped,
                    latency_changed: self.latency_changed,
                },
                Err(err) => WavUpdate::Incomplete {
                    path: self.file.abandon(frames),
                    reason: err.to_string(),
                },
            }
        };
        (self.id, update)
    }
}

fn clock(at: Duration) -> String {
    let tenths = at.as_millis() / 100;
    format!("{}:{:02}.{}", tenths / 600, tenths / 10 % 60, tenths % 10)
}

struct Worker<F> {
    output: MasterOutput,
    commands: Receiver<Command>,
    switch: TapSwitch,
    report: F,
    takes: Vec<Take>,
    /// End of the latest block, to notice a restarted frame count.
    position: u64,
    heard: Instant,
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
        for take in std::mem::take(&mut self.takes) {
            self.finish(take, true);
        }
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Begin { .. } => self.begin(command),
            Command::End {
                frame,
                latency_changed,
            } => {
                for take in self.takes.iter_mut().filter(|t| t.end.is_none()) {
                    take.end = Some(frame.max(take.start));
                    take.latency_changed = latency_changed;
                }
            }
            Command::Close => self.closing = true,
        }
    }

    fn begin(&mut self, command: Command) {
        let Command::Begin {
            id,
            dir,
            format,
            rate,
            start,
            expected,
        } = command
        else {
            return;
        };
        if self.takes.is_empty() {
            self.position = 0;
        }
        self.heard = Instant::now();
        match WavFile::create(&dir, id, format, rate) {
            Ok(file) => self.takes.push(Take {
                id,
                file,
                rate,
                start,
                expected,
                end: None,
                next: start,
                lost: 0,
                interrupted: None,
                latency_changed: false,
            }),
            Err(err) => self.fail(id, None, &err),
        }
    }

    fn drain(&mut self) {
        while let Some(block) = self.output.try_read() {
            self.heard = Instant::now();
            // After a slow disk write the queue can reach into a take whose
            // start is still waiting. That command was sent before its audio.
            while let Ok(command) = self.commands.try_recv() {
                self.command(command);
            }
            // A new sample rate restarts the frame count. No take can span it.
            if block.start_frame < self.position {
                for take in std::mem::take(&mut self.takes) {
                    self.finish(take, false);
                }
            }
            self.position = block.start_frame + block.left().len() as u64;
            for mut take in std::mem::take(&mut self.takes) {
                let intact = take.interrupted.is_none();
                match take.write(&block) {
                    Err(err) => {
                        let id = take.id;
                        let path = take.file.abandon(u64::MAX);
                        self.fail(id, path, &err);
                        continue;
                    }
                    Ok(()) if intact => {
                        if let Some(at) = take.interrupted {
                            (self.report)(take.id, WavUpdate::Interrupted(at));
                        }
                    }
                    Ok(()) => {}
                }
                if take.done() {
                    self.finish(take, false);
                } else {
                    self.takes.push(take);
                }
            }
        }
    }

    /// Ends that need no further block, and outputs that stopped delivering.
    fn settle_takes(&mut self) {
        let stalled = self.heard.elapsed() >= STALL;
        for mut take in std::mem::take(&mut self.takes) {
            if take.done() || (stalled && take.end.is_some()) {
                self.finish(take, false);
                continue;
            }
            if stalled && take.interrupted.is_none() {
                let at = take.position();
                take.interrupted = Some(at);
                (self.report)(take.id, WavUpdate::Interrupted(at));
            }
            self.takes.push(take);
        }
    }

    fn finish(&mut self, take: Take, closing: bool) {
        self.switch.close();
        let (id, update) = take.finish(closing);
        (self.report)(id, update);
    }

    fn fail(&mut self, id: u64, path: Option<PathBuf>, err: &io::Error) {
        self.switch.close();
        let reason = err.to_string();
        (self.report)(id, WavUpdate::Incomplete { path, reason });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
