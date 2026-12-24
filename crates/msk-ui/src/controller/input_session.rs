//! Keep saved assignments separate from open ports and in-progress edits.
use super::*;
use crate::input_preferences;
use msk_core::part::ensure_keyboard;
use std::io;

/// How often to try a port that another app holds.
const RETRY: Duration = Duration::from_secs(5);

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
    let usable = || {
        ports
            .iter()
            .filter(|p| inputs::unique_port(ports, &p.id).is_some())
    };
    if let Some(port) = usable()
        .find(|p| !inputs::side_port(&p.name))
        .or_else(|| usable().next())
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
        self.auto_inputs = saved.is_none();
        let layout = initial_layout(saved, &self.midi_ports);
        if !layout.parts.is_empty()
            && let Err(err) = self.reconnect_inputs(layout, cx)
        {
            self.status_message = err;
        }
        self.listen_for_keyboards(cx);
    }

    /// Runs once a second. Connects what has become available since: the first
    /// keyboard, or an assigned one that another app has let go.
    pub(super) fn settle_inputs(&mut self, cx: &mut Context<Self>) {
        if !self.is_recording() {
            // A guess can be improved until someone plays or edits it.
            let side = |p: &msk_core::part::Part| inputs::side_port(&p.input.device_name);
            let poor = self.inputs.is_empty() || self.input_layout.parts.iter().all(side);
            let layout = if self.only_guessed() && poor && !self.arranging() {
                initial_layout(None, &self.midi_ports)
            } else {
                self.input_layout.clone()
            };
            if !self.can_open_more(&layout) {
                self.input_retry = None;
            } else if self.input_retry.is_none_or(|at| Instant::now() >= at) {
                let message = self.status_message.clone();
                let result = self.reconnect_inputs(layout.clone(), cx);
                if let Err(error) = result {
                    self.status_message = error;
                }
                if self.can_open_more(&layout) {
                    // Say why once, then keep trying without a word.
                    if self.input_retry.is_some() {
                        self.status_message = message;
                    }
                    self.input_retry = Some(Instant::now() + RETRY);
                }
            }
        }
        self.listen_for_keyboards(cx);
    }

    pub(super) fn save_inputs(&mut self) {
        self.auto_inputs = false;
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
    fn first_launch_prefers_the_port_with_the_keys() {
        let named = |i, name: &str| MidiPortInfo {
            name: name.into(),
            ..port(i, &format!("usb-{i}"))
        };
        let ports = [
            named(0, "Studio 49 DINTHRU"),
            named(1, "Studio 49 MCU/HUI"),
            named(2, "MIDIIN2 (Studio 49)"),
            named(3, "Studio 49 MIDI"),
        ];
        let first = |ports: &[MidiPortInfo]| {
            let layout = initial_layout(None, ports);
            layout.parts.first().map(|p| p.input.device_name.clone())
        };
        assert_eq!(first(&ports).as_deref(), Some("Studio 49 MIDI"));
        assert_eq!(first(&ports[..1]).as_deref(), Some("Studio 49 DINTHRU"));
        for keys in ["MIDIIN", "Digital Piano", "M2", "Control 61"] {
            assert!(!inputs::side_port(keys), "{keys}");
        }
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
