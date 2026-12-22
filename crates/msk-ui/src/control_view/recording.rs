//! What Record captures, opened from the label beside the Record button.
use super::*;
use crate::recording_preferences::{RecordTarget, RecordingSettings};
use msk_audio::WavFormat;

impl ControlWindowView {
    /// Always shows what Record captures, and any problem with the WAV file.
    pub(super) fn record_target_button(&self, cx: &Context<Self>) -> Stateful<Div> {
        let ctrl = self.controller.read(cx);
        let issue = ctrl.wav_issue();
        let color = if issue.is_some() {
            ACCENT_AMBER
        } else if self.tab == Tab::Recording {
            ACCENT_GOLD
        } else {
            TEXT_MUTED
        };
        action("record-target")
            .text_xs()
            .text_color(rgb(color))
            .tooltip(hint(issue.unwrap_or("Choose what to record").to_owned()))
            .child(format!(
                "{}{}",
                ctrl.recording_settings().target.label(),
                if issue.is_some() { "  !" } else { "" }
            ))
            .on_click(cx.listener(|v, _, _, cx| v.select_tab(Tab::Recording, cx)))
    }

    fn recording_choice(
        &self,
        label: &'static str,
        settings: RecordingSettings,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let active = self.controller.read(cx).recording_settings() == settings;
        pill_btn(label, label, active, ACCENT_GOLD).on_click(cx.listener(move |v, _, _, cx| {
            v.controller
                .update(cx, |c, cx| c.set_recording_settings(settings, cx))
        }))
    }

    pub(super) fn recording_panel(&self, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let now = ctrl.recording_settings();
        let mut targets = row().gap_1();
        for target in RecordTarget::ALL {
            let settings = RecordingSettings { target, ..now };
            targets = targets.child(self.recording_choice(target.label(), settings, cx));
        }
        let mut formats = row().gap_1();
        for (label, format) in [
            ("24-bit PCM", WavFormat::Pcm24),
            ("32-bit float", WavFormat::Float32),
        ] {
            let settings = RecordingSettings { format, ..now };
            formats = formats.child(self.recording_choice(label, settings, cx));
        }
        let mut files = row().gap_1();
        for (label, parts) in [("Master", false), ("Master + parts", true)] {
            let settings = RecordingSettings { parts, ..now };
            files = files.child(self.recording_choice(label, settings, cx));
        }
        let separate = ctrl.part_sound_count();
        let note = if let Some(issue) = ctrl.wav_issue() {
            caption(issue.to_owned()).text_color(rgb(ACCENT_AMBER))
        } else if ctrl.is_recording() {
            caption("Stop recording to change these choices.")
        } else if now.target.wav() && now.parts && separate > 0 {
            caption(format!(
                "Saves Master, {separate} part{} with their own instrument, and one file for \
                 everything else. All start and end together.",
                if separate == 1 { "" } else { "s" }
            ))
        } else if now.target.wav() && now.parts {
            caption(
                "Only Master can be saved now. To separate a part, give it its own instrument \
                 in Parts.",
            )
            .text_color(rgb(ACCENT_AMBER))
        } else {
            caption(
                "WAV holds the Master mix after effects, including a playing song. \
                 Output faders and the Low latency piano are left out.",
            )
        };
        column()
            .w_full()
            .gap_3()
            .child(
                row()
                    .gap_6()
                    .child(row().gap_3().child(caption("Record")).child(targets))
                    .child(divider())
                    .child(
                        row()
                            .gap_3()
                            .when(!now.target.wav(), |d| d.opacity(0.5))
                            .child(caption("WAV quality"))
                            .child(formats)
                            .child(divider())
                            .child(caption("Files"))
                            .child(files),
                    ),
            )
            .child(note)
            .child(caption(
                ctrl.last_saved_wav().map_or_else(
                    || {
                        let folder = crate::controller::recordings_dir();
                        format!("Files are saved to {}", folder.display())
                    },
                    str::to_owned,
                ),
            ))
    }
}
