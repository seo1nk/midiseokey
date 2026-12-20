//! Keep saved assignments separate from open ports and in-progress edits.
use super::*;
use crate::input_preferences;
use msk_core::part::ensure_keyboard;
use std::io;

pub(super) struct InputWriter {
    queue: async_channel::Sender<InputLayout>,
    task: Task<()>,
}

impl InputWriter {
    fn start(path: PathBuf, cx: &mut Context<AppController>) -> Self {
        // A drag can publish hundreds of values. Keep only the most recent
        // snapshot and serialize disk writes, including during shutdown.
        let (queue, rx) = async_channel::bounded::<InputLayout>(1);
        let (updates, results) = async_channel::bounded(1);
        let executor = cx.background_executor().clone();
        let task = cx.background_spawn(async move {
            while let Ok(mut latest) = rx.recv().await {
                // Stay well inside GPUI's 200 ms shutdown window.
                if !rx.is_closed() {
                    executor.timer(Duration::from_millis(70)).await;
                    if let Ok(next) = rx.try_recv() {
                        latest = next;
                    }
                }
                let warning = input_preferences::save(&path, &latest)
                    .err()
                    .map(|e| format!("MIDI settings not saved ({e}). Apply to retry."));
                if let Some(message) = &warning {
                    eprintln!("{message}");
                }
                let _ = updates.force_send(warning);
            }
        });
        cx.spawn(async move |this, cx| {
            while let Ok(warning) = results.recv().await {
                if this
                    .update(cx, |controller, cx| {
                        if controller.input_warning != warning {
                            controller.input_warning = warning;
                            controller.status_message = controller
                                .input_warning
                                .clone()
                                .unwrap_or_else(|| "MIDI settings saved".into());
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        Self { queue, task }
    }

    pub(super) fn finish(self) -> Task<()> {
        self.queue.close();
        self.task
    }
}

// A deliberately empty setup is different from a first launch. Never bind a
// missing saved keyboard to whichever port happens to be first today.
fn initial_layout(saved: Option<InputLayout>, ports: &[MidiPortInfo]) -> InputLayout {
    if let Some(layout) = saved {
        return layout;
    }
    let mut layout = InputLayout::default();
    if let Some(port) = ports
        .iter()
        .find(|p| inputs::unique_port(ports, &p.id).is_some())
    {
        ensure_keyboard(&mut layout.parts, &port.id, &port.name);
    }
    layout
}

impl AppController {
    pub(super) fn restore_inputs(&mut self, cx: &mut Context<Self>) {
        let read = || -> io::Result<_> {
            let path = input_preferences::path()?;
            let layout = input_preferences::load(&path)?;
            Ok((path, layout))
        };
        let (path, saved) = match read() {
            Ok(data) => data,
            Err(error) => {
                // Leave unreadable or newer files intact. A session can still
                // be set up manually without silently replacing those files.
                let warning =
                    format!("Cannot load midi-inputs.json ({error}). Changes are temporary.");
                self.status_message.clone_from(&warning);
                self.input_warning = Some(warning);
                return;
            }
        };
        self.input_writer = Some(InputWriter::start(path, cx));
        let layout = initial_layout(saved, &self.midi_ports);
        if !layout.parts.is_empty()
            && let Err(err) = self.reconnect_inputs(layout, cx)
        {
            self.status_message = err;
        }
    }

    pub(super) fn save_inputs(&mut self) {
        if let Some(writer) = &self.input_writer
            && writer.queue.force_send(self.input_layout.clone()).is_err()
        {
            self.input_warning = Some("MIDI settings writer is unavailable.".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn port(i: usize, id: &str) -> MidiPortInfo {
        MidiPortInfo {
            index: i,
            id: id.into(),
            name: "Studio".into(),
        }
    }

    #[test]
    fn only_first_launch_chooses_an_available_keyboard() {
        let ports = [port(0, "a"), port(1, "b")];
        let layout = initial_layout(None, &ports);
        assert_eq!(layout.parts[0].input.device_id, "a");
        assert!(
            initial_layout(Some(InputLayout::default()), &ports)
                .parts
                .is_empty()
        );
        assert!(initial_layout(None, &[]).parts.is_empty());
    }

    #[test]
    fn identical_names_do_not_replace_missing_or_ambiguous_endpoints() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("midi-inputs.json");
        let mut layout = initial_layout(None, &[port(0, "a")]);
        ensure_keyboard(&mut layout.parts, "b", "Studio");
        layout.parts[0].record_midi = false;
        layout.parts[1].muted = true;
        input_preferences::save(&path, &layout)?;
        let reordered = [port(0, "b"), port(1, "a")];
        let loaded = initial_layout(input_preferences::load(&path)?, &reordered);
        assert_eq!(loaded, layout);
        assert_eq!(
            inputs::unique_port(&reordered, &loaded.parts[0].input.device_id),
            Some(&reordered[1])
        );
        assert_eq!(inputs::unique_port(&reordered[..1], "a"), None);
        assert_eq!(
            inputs::unique_port(&[port(0, "a"), port(1, "a")], "a"),
            None
        );
        let offline = initial_layout(input_preferences::load(&path)?, &[]);
        assert_eq!(offline, layout);
        assert_eq!(offline.recorded_channels(), 2);
        assert_eq!(offline.hardware_mix()[1], [0.; 2]);
        Ok(())
    }
}
