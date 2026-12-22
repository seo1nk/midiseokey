//! One Record button for MIDI and the Master mix. A WAV problem never stops
//! the performance or the MIDI take.
use super::*;
use crate::recording_preferences::{RecordTarget, RecordingSettings};
use async_channel::Sender;
use msk_audio::{MasterRecorder, WavUpdate};
use std::time::SystemTime;

struct Take {
    id: u64,
    midi: bool,
    wav: bool,
}

/// What is being recorded, and the last WAV problem until the next take.
#[derive(Default)]
struct Session {
    take: Option<Take>,
    issue: Option<String>,
    /// Stays visible after the MIDI file has replaced the status line.
    saved: Option<String>,
}

impl Session {
    /// Applies news from the WAV writer and returns the line to show.
    fn update(&mut self, id: u64, update: WavUpdate) -> String {
        let current = self.take.as_mut().filter(|t| t.id == id);
        let midi = current.as_ref().is_some_and(|t| t.midi);
        let go_on = if midi {
            " MIDI is still recording."
        } else {
            ""
        };
        match update {
            WavUpdate::Interrupted(at) => {
                let secs = at.as_secs();
                let at = format!("{}:{:02}", secs / 60, secs % 60);
                let message = format!("WAV audio was interrupted at {at}.{go_on}");
                self.issue = Some(message.clone());
                message
            }
            WavUpdate::Saved {
                path,
                clipped,
                latency_changed,
            } => {
                let mut notes = Vec::new();
                if clipped {
                    notes.push("WAV clipped at 0 dBFS. Lower the level or use 32-bit float.");
                }
                if latency_changed {
                    notes.push(
                        "Plug-in latency changed during the take. WAV may shift against MIDI.",
                    );
                }
                let saved = format!("Saved WAV → {}", path.display());
                self.saved = Some(saved.clone());
                if notes.is_empty() {
                    return saved;
                }
                let notes = notes.join(" ");
                self.issue = Some(notes.clone());
                format!("{saved} · {notes}")
            }
            WavUpdate::Incomplete { path, reason } => {
                if let Some(take) = current {
                    // The writer gave up before Stop was pressed.
                    take.wav = false;
                    if !take.midi {
                        self.take = None;
                    }
                }
                let kept = path.map_or_else(
                    || "nothing was saved".into(),
                    |path| format!("partial file → {}", path.display()),
                );
                let message = format!("WAV incomplete ({reason}) · {kept}.{go_on}");
                self.issue = Some(message.clone());
                message
            }
        }
    }
}

pub(super) struct Recording {
    settings: RecordingSettings,
    session: Session,
    writer: Option<MasterRecorder>,
    updates: Sender<(u64, WavUpdate)>,
}

impl Recording {
    pub fn new() -> (Self, Receiver<(u64, WavUpdate)>) {
        let (updates, rx) = async_channel::unbounded();
        (
            Self {
                settings: RecordingSettings::load(),
                session: Session::default(),
                writer: None,
                updates,
            },
            rx,
        )
    }

    pub fn listen(
        updates: Receiver<(u64, WavUpdate)>,
        cx: &mut Context<AppController>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            while let Ok((id, update)) = updates.recv().await {
                let alive = this.update(cx, |controller, cx| {
                    let message = controller.recording.session.update(id, update);
                    controller.recording_status(message, cx);
                    controller.refresh_app_nap_guard();
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        })
    }

    /// Ends an open take with the audio received so far.
    pub fn close(&mut self) -> Option<std::thread::JoinHandle<()>> {
        self.writer.take().map(MasterRecorder::close)
    }
}

impl AppController {
    /// Whether an explicit take is active.
    #[must_use]
    pub const fn is_recording(&self) -> bool {
        self.recording.session.take.is_some()
    }

    pub(super) fn is_recording_wav(&self) -> bool {
        self.recording.session.take.as_ref().is_some_and(|t| t.wav)
    }

    pub(crate) fn recording_settings(&self) -> RecordingSettings {
        self.recording.settings
    }

    /// The last WAV problem, until the next take starts.
    pub(crate) fn wav_issue(&self) -> Option<&str> {
        self.recording.session.issue.as_deref()
    }

    pub(crate) fn last_saved_wav(&self) -> Option<&str> {
        self.recording.session.saved.as_deref()
    }

    pub(crate) fn set_recording_settings(
        &mut self,
        settings: RecordingSettings,
        cx: &mut Context<Self>,
    ) {
        if self.is_recording() {
            self.status_message = "Stop recording before changing what to record.".into();
        } else if settings != self.recording.settings {
            self.recording.settings = settings;
            if let Err(err) = settings.save() {
                self.status_message = format!("Recording choice not saved for next time ({err})");
            }
        }
        cx.notify();
    }

    /// Starts or stops explicit recording. Workers export completed takes.
    pub fn toggle_recording(&mut self, cx: &mut Context<Self>) {
        // One instant on the input clock cuts both files.
        let now = self.clock.now_us();
        let result = if let Some(take) = self.recording.session.take.take() {
            self.stop_take(&take, now)
        } else {
            self.start_take(now)
        };
        self.status_message = result.unwrap_or_else(|err| err);
        self.refresh_app_nap_guard();
        cx.notify();
    }

    fn start_take(&mut self, now: u64) -> Result<String, String> {
        let RecordingSettings { target, .. } = self.recording.settings;
        let id = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        self.recording.session.issue = None;
        self.recording.session.saved = None;
        if target.midi() {
            self.recorder
                .start_take(now, id)
                .map_err(|e| e.to_string())?;
        }
        let failed = target
            .wav()
            .then(|| self.start_wav(now, id).err())
            .flatten();
        let message = match (&failed, target) {
            (Some(err), RecordTarget::Both) => {
                let message = format!("Recording MIDI only. WAV could not start ({err}).");
                self.recording.session.issue = Some(message.clone());
                message
            }
            (Some(err), _) => return Err(format!("WAV could not start ({err}).")),
            (None, RecordTarget::Midi) => "Recording live MIDI…".into(),
            (None, RecordTarget::Wav) => "Recording Master audio…".into(),
            (None, RecordTarget::Both) => "Recording live MIDI and Master audio…".into(),
        };
        self.recording.session.take = Some(Take {
            id,
            midi: target.midi(),
            wav: target.wav() && failed.is_none(),
        });
        Ok(message)
    }

    fn start_wav(&mut self, now: u64, id: u64) -> Result<(), AudioError> {
        let (handle, _) = self.audio.as_mut().ok_or(AudioError::Offline)?;
        let writer = match &mut self.recording.writer {
            Some(writer) => writer,
            empty => {
                let updates = self.recording.updates.clone();
                empty.insert(MasterRecorder::start(handle, move |id, update| {
                    let _ = updates.try_send((id, update));
                })?)
            }
        };
        let format = self.recording.settings.format;
        writer.begin(handle, id, RECORDINGS_DIR.into(), format, now)
    }

    fn stop_take(&mut self, take: &Take, now: u64) -> Result<String, String> {
        // Attempt both, so that neither failure keeps the other file open.
        let midi = if take.midi {
            self.recorder.set_recording_at(false, now)
        } else {
            Ok(())
        };
        let wav = match (&self.recording.writer, &self.audio) {
            (Some(writer), Some((handle, _))) if take.wav => writer.end(handle, now),
            _ => Ok(()),
        };
        midi.map_err(|e| e.to_string())?;
        wav.map_err(|e| e.to_string())?;
        Ok("Saving recording…".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(midi: bool) -> Session {
        Session {
            take: Some(Take {
                id: 2,
                midi,
                wav: true,
            }),
            ..Default::default()
        }
    }

    fn incomplete() -> WavUpdate {
        WavUpdate::Incomplete {
            path: None,
            reason: "disk full".into(),
        }
    }

    #[test]
    fn a_failed_wav_leaves_midi_recording_and_ends_a_take_without_midi() {
        let mut both = session(true);
        let message = both.update(2, incomplete());
        assert!(message.contains("disk full") && message.contains("MIDI is still recording"));
        assert!(both.take.as_ref().is_some_and(|t| t.midi && !t.wav));
        assert_eq!(both.issue, Some(message));

        let mut wav = session(false);
        assert!(!wav.update(2, incomplete()).contains("MIDI"));
        assert!(wav.take.is_none());
    }

    #[test]
    fn news_of_the_previous_take_does_not_touch_the_current_one() {
        let mut s = session(false);
        s.update(1, incomplete());
        assert!(s.take.as_ref().is_some_and(|t| t.wav));
        let mut s = session(true);
        s.update(2, WavUpdate::Interrupted(Duration::from_secs(72)));
        assert!(s.take.as_ref().is_some_and(|t| t.wav));
        assert!(s.issue.as_ref().is_some_and(|m| m.contains("1:12")));
    }

    #[test]
    fn a_clean_save_raises_no_issue_and_a_clipped_one_does() {
        for clipped in [false, true] {
            let mut s = Session::default();
            let message = s.update(
                1,
                WavUpdate::Saved {
                    path: "a.wav".into(),
                    clipped,
                    latency_changed: false,
                },
            );
            assert!(message.starts_with("Saved WAV → a.wav"));
            assert_eq!(s.issue.is_some(), clipped);
            assert_eq!(s.saved.as_deref(), Some("Saved WAV → a.wav"));
        }
    }
}
