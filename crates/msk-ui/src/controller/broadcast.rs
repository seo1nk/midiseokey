//! Master connections remain independent of the settings panel and of MIDI input.
use super::*;
use msk_audio::{OutputBus, OutputLevels};

#[derive(Default)]
pub(super) struct Broadcast {
    connecting: Option<Task<()>>,
    error: Option<(String, String)>,
    health: Health,
}

#[derive(Default)]
struct Health {
    failed: bool,
    losses: [u64; 3],
    warn_until: u64,
}

impl Health {
    fn observe(&mut self, now: u64, levels: OutputLevels, dropped: u64) -> bool {
        let before = (self.failed, self.warn_until);
        let losses = [levels.errors, levels.underruns, dropped];
        if levels.failed {
            self.warn_until = 0;
        } else if losses.iter().zip(self.losses).any(|(&v, last)| v > last) {
            self.warn_until = now.saturating_add(3_000_000);
        } else if now >= self.warn_until {
            self.warn_until = 0;
        }
        self.losses = losses;
        self.failed = levels.failed;
        before != (self.failed, self.warn_until)
    }
}

impl AppController {
    pub(crate) fn master_device(&self) -> Option<&str> {
        self.audio.as_ref()?.1.master_device()
    }

    pub(crate) fn pending_master_device(&self) -> Option<&str> {
        self.audio.as_ref()?.1.pending_master_device()
    }

    pub(crate) fn master_error_device(&self) -> Option<&str> {
        self.broadcast.error.as_ref().map(|e| e.0.as_str())
    }

    pub(crate) fn master_error(&self) -> Option<&str> {
        self.broadcast.error.as_ref().map(|e| e.1.as_str())
    }

    pub(crate) fn master_overloaded(&self) -> bool {
        self.broadcast.health.warn_until != 0
    }

    pub(crate) fn output_levels(&self, bus: OutputBus) -> Option<OutputLevels> {
        Some(self.audio.as_ref()?.1.output_levels(bus))
    }

    pub(super) fn check_master_health(&mut self, cx: &mut Context<Self>) {
        if self.master_device().is_none() {
            return;
        }
        let Some(levels) = self.output_levels(OutputBus::Master) else {
            return;
        };
        let dropped = self.monitor_status().map_or(0, |s| s.dropped_blocks);
        if self
            .broadcast
            .health
            .observe(self.clock.now_us(), levels, dropped)
        {
            if levels.failed {
                self.status_message =
                    "Master disconnected · Check Broadcast → Audio routing".into();
            }
            cx.notify();
        }
    }

    pub(crate) fn update_output(
        &mut self,
        action: OutputAction,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if matches!(action, OutputAction::Route(Some(_))) {
            self.export_locked()?;
        }
        let (_, stream) = self
            .audio
            .as_mut()
            .ok_or("Start audio in Audio output first.")?;
        match action {
            OutputAction::Route(Some(name)) => {
                stream
                    .begin_master_device(&name)
                    .map_err(|e| e.to_string())?;
                self.broadcast.error = None;
                self.broadcast.connecting = Some(cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor()
                            .timer(Duration::from_millis(40))
                            .await;
                        let pending = this.update(cx, |c, cx| {
                            let Some((handle, stream)) = &mut c.audio else {
                                return false;
                            };
                            let Some(result) = stream.poll_master_device() else {
                                return stream.pending_master_device().is_some();
                            };
                            match result {
                                Ok(()) => {
                                    c.broadcast.health = Health {
                                        losses: [0, 0, handle.monitor_status().dropped_blocks],
                                        ..Default::default()
                                    };
                                    c.status_message = format!("Master → {name}");
                                }
                                Err(err) => {
                                    let message = format!("Could not connect to {name}. {err}");
                                    c.status_message.clone_from(&message);
                                    c.broadcast.error = Some((name.clone(), message));
                                }
                            }
                            cx.notify();
                            false
                        });
                        if !matches!(pending, Ok(true)) {
                            break;
                        }
                    }
                }));
            }
            OutputAction::CancelConnection => {
                stream.cancel_master_connection();
                self.broadcast.connecting = None;
                self.broadcast.error = None;
                self.status_message = match stream.master_device() {
                    Some(_) if stream.output_levels(OutputBus::Master).failed => {
                        "Master disconnected · Check Broadcast → Audio routing".into()
                    }
                    Some(name) => format!("Master → {name}"),
                    None => "Master output off".into(),
                };
            }
            OutputAction::Route(None) => {
                stream
                    .set_master_device(None)
                    .map_err(|err| err.to_string())?;
                self.broadcast = Default::default();
                self.status_message = "Master output off".into();
            }
            OutputAction::Gain(bus, value) => stream.set_output_gain(bus, value),
            OutputAction::Mute(bus, muted) => stream.set_output_mute(bus, muted),
            OutputAction::Test(bus) => stream.test_output(bus).map_err(|err| err.to_string())?,
        }
        cx.notify();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warn_for_new_losses_only_and_latch_disconnect() {
        let mut health = Health::default();
        let mut levels = OutputLevels::default();
        assert!(!health.observe(0, levels, 0));
        levels.underruns = 1;
        assert!(health.observe(1, levels, 0));
        assert!(!health.observe(2, levels, 0));
        assert!(health.observe(3_000_001, levels, 0));
        assert_eq!(health.warn_until, 0);
        assert!(health.observe(4_000_000, levels, 1));
        levels.errors = 1;
        assert!(health.observe(5_000_000, levels, 1));
        assert_eq!(health.warn_until, 8_000_000);
        levels.failed = true;
        assert!(health.observe(5_000_001, levels, 1));
        assert_eq!(health.warn_until, 0);
        assert!(!health.observe(15_000_000, levels, 1));
        assert!(health.failed);
    }
}
