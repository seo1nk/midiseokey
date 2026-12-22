//! Turns the open song into a sound or video file. The instrument moves to the Master
//! worker for that time, as in Low latency, so the player keeps a piano.
use super::*;
use crate::VideoSize;
use msk_audio::{Export, ExportOutput, ExportRequest, ExportResult, ExportUpdate, WavFormat};
use std::path::Path;
use std::time::Instant;

/// A callback that never comes must not leave the export waiting forever.
const HANDOFF: Duration = Duration::from_secs(5);

/// Kinds of file. Video needs an encoder that only macOS has so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ExportKind {
    #[default]
    Wav,
    #[cfg(target_os = "macos")]
    Movie(crate::movie::MovieFormat),
}

impl ExportKind {
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Wav => "wav",
            #[cfg(target_os = "macos")]
            Self::Movie(format) => format.extension(),
        }
    }

    pub fn is_video(self) -> bool {
        self != Self::Wav
    }

    fn names(self, path: &Path) -> bool {
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case(self.extension()))
    }
}

#[derive(Default)]
pub(super) struct Exports {
    kind: ExportKind,
    video_size: VideoSize,
    running: Option<Running>,
    outcome: Option<Outcome>,
    /// Chosen by the player. Without a choice plug-ins get real time.
    real_time: Option<bool>,
}

struct Running {
    progress: f32,
    /// Dropping it cancels. None until the instrument has moved.
    export: Option<Export>,
    /// The player heard the instrument before and will again.
    direct: bool,
    _task: Task<()>,
}

/// How the last export ended.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Outcome {
    /// The finished file.
    pub path: Option<PathBuf>,
    pub text: String,
    pub warning: bool,
}

fn seconds(time: Duration) -> String {
    format!("{:.1} s", time.as_secs_f64())
}

fn outcome(update: ExportUpdate) -> Outcome {
    let failed = |text: String| Outcome {
        path: None,
        text,
        warning: true,
    };
    let result = match update {
        ExportUpdate::Finished(result) => result,
        ExportUpdate::Failed(reason) => return failed(format!("No file was exported. {reason}")),
        ExportUpdate::Cancelled | ExportUpdate::Progress(_) => {
            return Outcome {
                warning: false,
                ..failed("Export cancelled. No file was written.".into())
            };
        }
    };
    let ExportResult {
        path,
        length,
        tail,
        latency,
        clipped,
        latency_changed,
        lost_events,
    } = result;
    let mut text = format!(
        "Exported {} · {} · {} after the song ends",
        path.file_name().unwrap_or_default().to_string_lossy(),
        format_time_us(length.as_micros() as u64),
        seconds(tail)
    );
    if !latency.is_zero() {
        let ms = latency.as_secs_f64() * 1e3;
        text.push_str(&format!(" · {ms:.1} ms plug-in delay removed"));
    }
    let mut problems = Vec::new();
    if clipped {
        problems.push(if ExportKind::Wav.names(&path) {
            "It clips at 0 dBFS. Lower the level or use 32-bit float.".to_owned()
        } else {
            "It clips at 0 dBFS. Lower the level.".to_owned()
        });
    }
    if latency_changed {
        problems.push("A plug-in changed its delay, so the start may be off.".into());
    }
    if lost_events > 0 {
        problems.push(format!("{lost_events} MIDI events were too dense to play."));
    }
    let warning = !problems.is_empty();
    if warning {
        text = format!("{text}. {}", problems.join(" "));
    }
    Outcome {
        path: Some(path),
        text,
        warning,
    }
}

impl AppController {
    /// Share of the running export that is done.
    pub(crate) fn export_progress(&self) -> Option<f32> {
        self.exports.running.as_ref().map(|r| r.progress)
    }

    pub(crate) fn export_outcome(&self) -> Option<&Outcome> {
        self.exports.outcome.as_ref()
    }

    pub(crate) fn export_kind(&self) -> ExportKind {
        self.exports.kind
    }

    pub(crate) fn set_export_kind(&mut self, kind: ExportKind, cx: &mut Context<Self>) {
        self.exports.kind = kind;
        cx.notify();
    }

    pub(crate) fn export_video_size(&self) -> VideoSize {
        self.exports.video_size
    }

    pub(crate) fn set_export_video_size(&mut self, size: VideoSize, cx: &mut Context<Self>) {
        self.exports.video_size = size;
        cx.notify();
    }

    pub(crate) fn export_in_real_time(&self) -> bool {
        self.exports
            .real_time
            .unwrap_or_else(|| self.shared.has_plugins())
    }

    pub(crate) fn set_export_real_time(&mut self, on: bool, cx: &mut Context<Self>) {
        self.exports.real_time = Some(on);
        cx.notify();
    }

    /// The instrument is away, so it cannot be changed.
    pub(super) fn export_locked(&self) -> Result<(), String> {
        match self.exports.running {
            Some(_) => Err("Wait for the export to finish, or cancel it.".into()),
            None => Ok(()),
        }
    }

    /// The same as [`Self::export_locked`], told in the status line.
    pub(super) fn export_refuses(&mut self, cx: &mut Context<Self>) -> bool {
        let Err(problem) = self.export_locked() else {
            return false;
        };
        self.status_message = problem;
        cx.notify();
        true
    }

    /// Why no export can start now.
    pub(crate) fn export_problem(&self) -> Option<&'static str> {
        if self.audio.is_none() {
            return Some("Start audio in Audio settings first.");
        }
        if self.song.is_none() {
            return Some("Open a MIDI file first.");
        }
        if self.is_recording_wav() {
            return Some("Stop the WAV recording first. It would lose the instrument.");
        }
        if self.master_device().is_some() || self.pending_master_device().is_some() {
            return Some("Disable Master in Broadcast first. Your listeners would hear silence.");
        }
        if self.sound_loading() {
            return Some("Wait until the sound is loaded.");
        }
        if self.engine_monitor().is_some_and(|s| s.pending) {
            return Some("Wait for the monitor switch.");
        }
        None
    }

    pub(crate) fn start_export(&mut self, mut path: PathBuf, cx: &mut Context<Self>) {
        let kind = self.exports.kind;
        let mut problem = self.export_locked().err();
        if problem.is_none() {
            problem = self.export_problem().map(str::to_owned);
        }
        if !kind.names(&path) {
            path.as_mut_os_string().push(".");
            path.as_mut_os_string().push(kind.extension());
            // The save dialog has only asked about the name as it was typed.
            if problem.is_none() && path.exists() {
                problem = Some("A file with this name exists. Choose another name.".into());
            }
        }
        if problem.is_none() {
            problem = self.begin_export(path, cx).err();
        }
        if let Some(problem) = problem {
            self.exports.outcome = Some(Outcome {
                path: None,
                text: problem.clone(),
                warning: true,
            });
            self.status_message = problem;
        }
        self.refresh_app_nap_guard();
        cx.notify();
    }

    fn begin_export(&mut self, path: PathBuf, cx: &mut Context<Self>) -> Result<(), String> {
        let song = self.song.as_ref().ok_or("Open a MIDI file first.")?;
        let kind = self.exports.kind;
        let request = ExportRequest {
            output: self.export_output(song, &path),
            path,
            song: song.playback.clone(),
            velocity: VelocityCurve::from_preset(self.audio_curve_preset),
            real_time: self.export_in_real_time(),
        };
        let playing = self.playing_requested();
        let direct = !self.engine_monitor().is_some_and(|s| s.split);
        let volume = f64::from(self.monitor_volume.unwrap_or(self.piano_volume)) / 100.;
        let (handle, _) = self.audio.as_mut().ok_or(AudioError::Offline.to_string())?;
        if playing {
            handle.set_playing(false).map_err(|err| err.to_string())?;
            self.requested_playing = Some(false);
        }
        if direct {
            handle
                .set_split_monitor(true, volume)
                .map_err(|err| err.to_string())?;
        }
        let task = cx.spawn(async move |this, cx| {
            let (tx, updates) = async_channel::unbounded();
            let ending = match Self::hand_over(&this, request, tx, cx).await {
                Ok(()) => loop {
                    match updates.recv().await {
                        Ok(ExportUpdate::Progress(share)) => {
                            let _ = this.update(cx, |controller, cx| {
                                if let Some(running) = &mut controller.exports.running {
                                    running.progress = share;
                                }
                                cx.notify();
                            });
                        }
                        Ok(ending) => break ending,
                        Err(_) => break ExportUpdate::Cancelled,
                    }
                },
                Err(problem) => ExportUpdate::Failed(problem),
            };
            let _ = this.update(cx, |controller, cx| controller.end_export(ending, cx));
        });
        self.exports.outcome = None;
        self.exports.running = Some(Running {
            progress: 0.,
            export: None,
            direct,
            _task: task,
        });
        self.status_message = format!("Exporting {}…", kind.extension().to_uppercase());
        self.wake_timeline(cx);
        Ok(())
    }

    fn export_output(&self, song: &IndexedSong, path: &Path) -> ExportOutput {
        match self.exports.kind {
            ExportKind::Wav => ExportOutput::Wav(self.recording_settings().format),
            // Later changes to the display do not reach the video.
            #[cfg(target_os = "macos")]
            ExportKind::Movie(format) => {
                let (song, path) = (song.clone(), path.to_owned());
                let config = self.visualizer_config.clone();
                let size = self.exports.video_size;
                ExportOutput::Writer(Box::new(move |rate, cancel| {
                    let video = Video::new(song, config, size, rate);
                    let movie = crate::movie::Movie::open(video, path, format, rate, cancel)?;
                    Ok(Box::new(movie))
                }))
            }
        }
    }

    /// Waits until the worker has the instrument, and starts the export there.
    async fn hand_over(
        this: &gpui::WeakEntity<Self>,
        request: ExportRequest,
        updates: async_channel::Sender<ExportUpdate>,
        cx: &mut gpui::AsyncApp,
    ) -> Result<(), String> {
        let start = Instant::now();
        let gone = || "The app is closing.".to_owned();
        loop {
            let ready = this
                .read_with(cx, |controller, _| {
                    let monitor = controller.engine_monitor();
                    monitor.is_some_and(|s| s.split && !s.pending)
                })
                .map_err(|_| gone())?;
            if ready {
                break;
            }
            if start.elapsed() > HANDOFF {
                return Err("The audio output does not respond.".into());
            }
            cx.background_executor()
                .timer(Duration::from_millis(5))
                .await;
        }
        this.update(cx, |controller, _| {
            let (handle, _) = controller
                .audio
                .as_mut()
                .ok_or(AudioError::Offline.to_string())?;
            let export = handle
                .export(request, move |update| {
                    let _ = updates.try_send(update);
                })
                .map_err(|err| err.to_string())?;
            if let Some(running) = &mut controller.exports.running {
                running.export = Some(export);
            }
            Ok(())
        })
        .map_err(|_| gone())?
    }

    fn end_export(&mut self, ending: ExportUpdate, cx: &mut Context<Self>) {
        let Some(running) = self.exports.running.take() else {
            return;
        };
        let outcome = outcome(ending);
        self.status_message = outcome.text.clone();
        self.exports.outcome = Some(outcome);
        if running.direct {
            // A failure keeps Low latency, and the status line says why.
            let volume = f64::from(self.piano_volume) / 100.;
            self.send_audio(cx, |handle| handle.set_split_monitor(false, volume));
        }
        self.refresh_app_nap_guard();
        self.wake_timeline(cx);
        cx.notify();
    }

    pub(crate) fn cancel_export(&mut self, cx: &mut Context<Self>) {
        if let Some(export) = self
            .exports
            .running
            .as_ref()
            .and_then(|r| r.export.as_ref())
        {
            export.cancel();
            self.status_message = "Cancelling the export…".into();
            cx.notify();
        }
    }

    /// Folder and name to suggest, beside the song if it has a file.
    pub(crate) fn export_target(&self) -> (PathBuf, String) {
        if let Some(song) = self.song_file() {
            let path = song.with_extension(self.exports.kind.extension());
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let dir = path.parent().unwrap_or(Path::new("."));
            return (dir.to_owned(), name.into_owned());
        }
        let dir = dirs::document_dir().or_else(dirs::home_dir);
        let name = self.loaded_smf_name.trim_start_matches("Demo: ");
        (
            dir.unwrap_or_default(),
            format!("{name}.{}", self.exports.kind.extension()),
        )
    }

    pub(crate) fn set_export_format(&mut self, format: WavFormat, cx: &mut Context<Self>) {
        let settings = crate::recording_preferences::RecordingSettings {
            format,
            ..self.recording_settings()
        };
        self.set_recording_settings(settings, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ending_says_what_was_cut_what_was_added_and_what_went_wrong() {
        let result = ExportResult {
            path: "/songs/夜想曲.wav".into(),
            length: Duration::from_millis(151_300),
            tail: Duration::from_millis(3_240),
            latency: Duration::from_millis(192),
            ..Default::default()
        };
        let done = outcome(ExportUpdate::Finished(result.clone()));
        assert_eq!(
            done.text,
            "Exported 夜想曲.wav · 02:31.3 · 3.2 s after the song ends · 192.0 ms plug-in delay \
             removed"
        );
        assert!(!done.warning && done.path.is_some());

        let clipped = outcome(ExportUpdate::Finished(ExportResult {
            clipped: true,
            lost_events: 3,
            latency: Duration::ZERO,
            ..result
        }));
        assert!(clipped.warning && clipped.path.is_some());
        assert!(clipped.text.contains("clips") && clipped.text.contains("3 MIDI events"));
        assert!(!clipped.text.contains("delay"));

        let cancelled = outcome(ExportUpdate::Cancelled);
        assert!(!cancelled.warning && cancelled.path.is_none());
        let failed = outcome(ExportUpdate::Failed("disk full".into()));
        assert!(failed.warning && failed.text.contains("disk full"));
    }
}
