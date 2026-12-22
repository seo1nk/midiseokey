//! Joins the exported sound with the pictures of the song in a video file.
//!
//! The sound sets the pace. Each stretch of it brings the pictures that belong
//! to its samples, drawn and encoded on a thread of their own. The sound waits
//! whenever that thread falls behind, so little is ever held in memory.
//!
//! Neither track waits for the other. The file interleaves them, and macOS
//! stops taking pictures until it has the sound to put between them.

mod writer;

use crate::controller::Video;
use crate::error::UiError;
use msk_audio::{ExportWriter, Written};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use writer::MovieWriter;

/// Container and sound of a video file. The picture is H.264 in both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum MovieFormat {
    /// QuickTime with 24-bit PCM sound, for YouTube and for editing.
    #[default]
    Mov,
    /// MP4 with AAC sound, for social media.
    Mp4,
}

impl MovieFormat {
    pub(crate) const fn extension(self) -> &'static str {
        match self {
            Self::Mov => "mov",
            Self::Mp4 => "mp4",
        }
    }
}

/// Stretches of sound that may wait for their pictures, each 1/20 s long.
const WAITING: usize = 10;

/// The same in real time, up to a minute. A slow encoder must not disturb the
/// pace of the instrument, nor the player who listens.
const WAITING_IN_REAL_TIME: usize = 1200;

/// Between two reports of the pictures that are left after the sound.
const REPORT: Duration = Duration::from_millis(100);

/// Between two looks at an encoder that is busy.
const PAUSE: Duration = Duration::from_millis(1);

/// An encoder that takes nothing of what it is offered for this long is not
/// coming back.
const PATIENCE: Duration = Duration::from_secs(30);

enum Sound {
    /// Left and right in turn.
    Samples(Vec<f32>),
    /// Everything has arrived.
    End,
}

/// Where a video goes, and how.
pub(crate) struct MovieFile {
    pub path: PathBuf,
    /// Its name until it is complete.
    pub unfinished: PathBuf,
    pub format: MovieFormat,
    /// The sound arrives no faster than it plays.
    pub real_time: bool,
}

/// Takes the sound of an export and turns it into a video file.
pub(crate) struct Movie {
    sound: Option<SyncSender<Sound>>,
    block: Vec<f32>,
    block_size: usize,
    thread: Option<JoinHandle<Result<Written, UiError>>>,
    cancel: Arc<AtomicBool>,
    /// Share of the pictures that are done, as f32 bits.
    share: Arc<AtomicU32>,
}

impl Movie {
    /// Setting `cancel` ends it early and removes the unfinished file.
    pub fn open(
        video: Video,
        file: MovieFile,
        sample_rate: u32,
        cancel: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let (sound, sounds) = sync_channel(if file.real_time {
            WAITING_IN_REAL_TIME
        } else {
            WAITING
        });
        let share = Arc::<AtomicU32>::default();
        let (cancelled, done) = (cancel.clone(), share.clone());
        let thread = std::thread::Builder::new()
            .name("msk-video".into())
            .spawn(move || record(video, file, &sounds, &cancelled, &done))?;
        Ok(Self {
            sound: Some(sound),
            block: Vec::new(),
            block_size: (sample_rate as usize / 20).max(1) * 2,
            thread: Some(thread),
            cancel,
            share,
        })
    }

    fn send(&mut self, sound: Sound) -> io::Result<()> {
        let sent = self.sound.as_ref().is_some_and(|tx| tx.send(sound).is_ok());
        // The thread only stops listening when something went wrong.
        if sent {
            Ok(())
        } else {
            self.join().map(|_| ())
        }
    }

    fn join(&mut self) -> io::Result<Written> {
        self.sound = None;
        let stopped = || io::Error::other("the video stopped unexpectedly");
        self.thread
            .take()
            .ok_or_else(stopped)?
            .join()
            .map_err(|_| stopped())?
            .map_err(io::Error::other)
    }
}

impl ExportWriter for Movie {
    fn write(&mut self, left: &[f32], right: &[f32]) -> io::Result<()> {
        self.block
            .extend(left.iter().zip(right).flat_map(|(&l, &r)| [l, r]));
        if self.block.len() < self.block_size {
            return Ok(());
        }
        let block = std::mem::take(&mut self.block);
        self.send(Sound::Samples(block))
    }

    fn progress(&self) -> Option<f32> {
        Some(f32::from_bits(self.share.load(Ordering::Relaxed)))
    }

    fn finish(mut self: Box<Self>, tell: &mut dyn FnMut(f32)) -> io::Result<Written> {
        let rest = std::mem::take(&mut self.block);
        self.send(Sound::Samples(rest))?;
        self.send(Sound::End)?;
        let mut told = Instant::now();
        while self.thread.as_ref().is_some_and(|t| !t.is_finished()) {
            if told.elapsed() >= REPORT {
                told = Instant::now();
                tell(f32::from_bits(self.share.load(Ordering::Relaxed)));
            }
            std::thread::sleep(PAUSE);
        }
        self.join()
    }
}

impl Drop for Movie {
    fn drop(&mut self) {
        // Waits until the unfinished file is gone.
        if self.thread.is_some() {
            self.cancel.store(true, Ordering::Release);
            let _ = self.join();
        }
    }
}

/// Written under a temporary name and removed unless it is completed.
struct Unfinished(PathBuf);

impl Drop for Unfinished {
    fn drop(&mut self) {
        // While it moves the index to the front, macOS keeps a second file
        // that begins with the same name.
        let (Some(dir), Some(name)) = (self.0.parent(), self.0.file_name()) else {
            return;
        };
        let name = name.as_encoded_bytes();
        for file in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if file.file_name().as_encoded_bytes().starts_with(name) {
                let _ = std::fs::remove_file(file.path());
            }
        }
    }
}

fn record(
    mut video: Video,
    file: MovieFile,
    sounds: &Receiver<Sound>,
    cancel: &AtomicBool,
    share: &AtomicU32,
) -> Result<Written, UiError> {
    let part = Unfinished(file.unfinished);
    let mut writer = MovieWriter::create(&part.0, file.format, video.size(), video.sample_rate())?;
    // Dropped first when something fails. Closing the encoder takes longer than
    // a closing app waits, so the file has to be gone by then.
    let part = part;
    let block = video.sample(3);
    let mut clipped = false;
    let mut silence = 0;
    // Sound that has arrived, counted in samples, and the part of it that the
    // encoder has not taken yet.
    let mut heard = 0;
    let mut waiting: Option<Vec<f32>> = None;
    // Pictures done, and all there will be once the sound has ended.
    let mut frame = 0;
    let mut frames = None;
    // Silence that still has to follow the sound.
    let mut quiet = 0;
    let mut sound_ended = false;
    let mut last = Instant::now();
    while frames.is_none_or(|frames| frame < frames) || !sound_ended {
        if cancel.load(Ordering::Acquire) {
            return Err(stopped());
        }
        let mut moved = false;
        if let Some(samples) = waiting.take_if(|_| writer.takes_sound()) {
            writer.sound(&samples)?;
            moved = true;
        }
        if frames.is_none_or(|frames| frame < frames)
            && video.sample(frame + 1) <= heard
            && writer.takes_pictures()
        {
            writer.picture(video.picture(frame)?)?;
            frame += 1;
            let all = frames.unwrap_or(video.frames()).max(1);
            share.store((frame as f32 / all as f32).to_bits(), Ordering::Relaxed);
            moved = true;
        }
        if waiting.is_none() && frames.is_none() {
            // Nothing else to do means that the encoder waits for this.
            match sounds.recv_timeout(if moved { Duration::ZERO } else { PAUSE }) {
                Ok(Sound::Samples(samples)) => {
                    clipped |= samples.iter().any(|s| s.abs() > 1.);
                    heard += samples.len() as u64 / 2;
                    waiting = Some(samples);
                }
                Ok(Sound::End) => {
                    // Sound and pictures end together: after the last sound,
                    // and not before the last note has left the screen.
                    let mut all = video.frames().max(frame);
                    while video.sample(all) < heard {
                        all += 1;
                    }
                    frames = Some(all);
                    silence = video.sample(all) - heard;
                    quiet = silence;
                }
                // An encoder cannot be blamed for sound that does not come.
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(stopped()),
            }
            last = Instant::now();
        } else if waiting.is_none() && !sound_ended {
            let next = quiet.min(block);
            if next == 0 {
                writer.end_sound();
                sound_ended = true;
            } else {
                waiting = Some(vec![0.; next as usize * 2]);
                heard += next;
                quiet -= next;
            }
            moved = true;
        } else if !moved {
            writer.check()?;
            if last.elapsed() > PATIENCE {
                eprintln!("The video encoder stopped after {frame} pictures.");
                return Err(UiError::Video("the video encoder does not respond".into()));
            }
            std::thread::sleep(PAUSE);
        }
        if moved {
            last = Instant::now();
        }
    }
    if !writer.finish(cancel)? {
        return Err(stopped());
    }
    std::fs::rename(&part.0, &file.path)?;
    Ok(Written { clipped, silence })
}

fn stopped() -> UiError {
    UiError::Video("the export was stopped".into())
}

#[cfg(test)]
mod tests;
