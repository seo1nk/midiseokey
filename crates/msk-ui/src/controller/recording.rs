//! One Record button for MIDI and the Master mix. A WAV problem never stops
//! the performance or the MIDI take.
use super::*;
use crate::recording_preferences::{RecordTarget, RecordingSettings};
use async_channel::Sender;
use msk_audio::{MasterRecorder, WavRequest, WavResult, WavUpdate, recover_wav, unfinished_wavs};
use std::{io, path::Path, time::SystemTime};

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
        let WavResult {
            saved,
            incomplete,
            clipped,
            latency_changed,
        } = match update {
            WavUpdate::Trouble(text) => {
                let message = format!("WAV problem · {text}.{go_on}");
                self.issue = Some(message.clone());
                return message;
            }
            WavUpdate::Finished(result) => result,
        };
        if let Some(take) = current {
            // The writer gave up before Stop was pressed.
            take.wav = false;
            if !take.midi {
                self.take = None;
            }
        }
        let mut notes = Vec::new();
        if let Some((path, reason)) = incomplete.first() {
            let kept = match (path, incomplete.len()) {
                (_, count @ 2..) => format!("{count} files affected"),
                (Some(path), _) => format!("partial file → {}", path.display()),
                (None, _) => "nothing was saved".into(),
            };
            notes.push(format!("WAV incomplete ({reason}) · {kept}.{go_on}"));
        }
        if clipped {
            notes.push("WAV clipped at 0 dBFS. Lower the level or use 32-bit float.".into());
        }
        if latency_changed {
            notes.push(
                "Plug-in latency changed during the take. WAV may shift against MIDI.".into(),
            );
        }
        let notes = notes.join(" ");
        if !notes.is_empty() {
            self.issue = Some(notes.clone());
        }
        // Master comes first and names the take.
        self.saved = saved.first().map(|path| match saved.len() {
            1 => format!("Saved WAV → {}", path.display()),
            count => format!("Saved {count} WAV files → {}", path.display()),
        });
        match &self.saved {
            Some(saved) if notes.is_empty() => saved.clone(),
            Some(saved) => format!("{saved} · {notes}"),
            None => notes,
        }
    }
}

type Recovery = io::Result<Option<(PathBuf, Duration)>>;

/// Tells the player about WAV files that a crash left behind.
fn recovery_message(results: Vec<(PathBuf, Recovery)>) -> Option<String> {
    let mut recovered = Vec::new();
    let mut failed = Vec::new();
    for (part, result) in results {
        match result {
            Ok(Some((path, length))) => {
                let secs = length.as_secs();
                recovered.push(format!(
                    "{} ({}:{:02})",
                    path.display(),
                    secs / 60,
                    secs % 60
                ));
            }
            Ok(None) => {}
            Err(err) => failed.push(format!("{} ({err})", part.display())),
        }
    }
    let list = |title: &str, items: &[String]| match items {
        [] => None,
        [one] => Some(format!("{title} {one}.")),
        [first, rest @ ..] => Some(format!("{title} {first} and {} more.", rest.len())),
    };
    let text = [
        list("Recovered interrupted WAV →", &recovered),
        list("Cannot recover WAV, file kept →", &failed),
    ];
    let text: Vec<_> = text.into_iter().flatten().collect();
    (!text.is_empty()).then(|| text.join(" "))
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

    /// Completes WAV files of a crashed session. A take can start meanwhile.
    pub fn recover(cx: &mut Context<AppController>) -> Task<()> {
        let parts = unfinished_wavs(Path::new(RECORDINGS_DIR));
        cx.spawn(async move |this, cx| {
            if parts.is_empty() {
                return;
            }
            let repair = parts.into_iter().map(|part| {
                let result = recover_wav(&part);
                (part, result)
            });
            let results = cx.background_spawn(async move { repair.collect() }).await;
            let Some(message) = recovery_message(results) else {
                return;
            };
            let _ = this.update(cx, |controller, cx| {
                // Startup messages soon replace the status line. This stays,
                // unless a take has already begun and may have its own news.
                let session = &mut controller.recording.session;
                if session.take.is_none() {
                    session.issue.get_or_insert_with(|| message.clone());
                }
                controller.recording_status(message, cx);
                cx.notify();
            });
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
        let RecordingSettings { format, parts, .. } = self.recording.settings;
        let names = || {
            // A part's place in the layout is its routed channel.
            let parts = self.input_layout.parts.iter().map(|p| p.name.clone());
            (0..).zip(parts).collect()
        };
        let request = WavRequest {
            id,
            dir: RECORDINGS_DIR.into(),
            format,
            parts: parts.then(names),
        };
        writer.begin(handle, request, now)
    }

    /// Parts whose Master sound is separate now, so that a file can hold it.
    pub(crate) fn separate_part_count(&self) -> usize {
        if self.monitor_status().is_some_and(|s| s.split) {
            self.master_piano_count()
        } else {
            0
        }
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
        WavUpdate::Finished(WavResult {
            incomplete: vec![(None, "Master: disk full".into())],
            ..Default::default()
        })
    }

    #[test]
    fn recovery_reports_each_outcome_and_ignores_files_without_audio() {
        let saved = |name: &str| Ok(Some((name.into(), Duration::from_secs(72))));
        assert_eq!(recovery_message(vec![("a".into(), Ok(None))]), None);
        let one = recovery_message(vec![("a".into(), saved("a.wav"))]);
        assert_eq!(
            one.as_deref(),
            Some("Recovered interrupted WAV → a.wav (1:12).")
        );
        let mixed = recovery_message(vec![
            ("a".into(), saved("a.wav")),
            ("b".into(), saved("b.wav")),
            ("c.part".into(), Err(io::Error::other("damaged"))),
        ])
        .unwrap_or_default();
        assert!(mixed.contains("a.wav (1:12) and 1 more."));
        assert!(mixed.ends_with("file kept → c.part (damaged)."));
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
        s.update(2, WavUpdate::Trouble("Left: disk full".into()));
        assert!(s.take.as_ref().is_some_and(|t| t.wav));
        assert!(s.issue.as_ref().is_some_and(|m| m.contains("Left")));
    }

    #[test]
    fn a_clean_save_raises_no_issue_and_a_damaged_part_does() {
        let mut result = WavResult {
            saved: vec!["a.wav".into()],
            ..Default::default()
        };
        let mut s = Session::default();
        let message = s.update(1, WavUpdate::Finished(result.clone()));
        assert_eq!(message, "Saved WAV → a.wav");
        assert_eq!((s.issue.take(), s.saved), (None, Some(message)));

        result.saved.push("b.wav".into());
        result
            .incomplete
            .push((Some("c.incomplete.wav".into()), "Left: disk full".into()));
        result.clipped = true;
        let mut s = Session::default();
        let message = s.update(1, WavUpdate::Finished(result));
        assert!(message.starts_with("Saved 2 WAV files → a.wav · WAV incomplete (Left"));
        assert!(message.contains("c.incomplete.wav") && message.contains("clipped"));
        assert!(s.issue.is_some_and(|m| m.contains("disk full")));
    }
}
