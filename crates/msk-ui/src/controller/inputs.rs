//! One callback per physical endpoint. Compile filters and prepare new endpoints
//! before detaching old routes. Unchanged keyboards keep their queues and keys.
use super::*;
use crossbeam_utils::atomic::AtomicCell;
use msk_core::routing::InputRouter;
use std::sync::atomic::AtomicU64;

type AudioPush = Box<dyn FnMut(TimestampedMidiEvent) + Send>;

struct Sink {
    router: InputRouter,
    fanout: HardwareMidiFanout<AudioPush>,
}

type Dispatch = Arc<AtomicCell<Option<Box<Sink>>>>;

struct Endpoint {
    device: HardwareMidiInput,
    dispatch: Dispatch,
    activity: Arc<AtomicU64>,
}

impl Endpoint {
    fn open(port: &MidiPortInfo, slot: usize, clock: MonotonicClock) -> Result<Self, UiError> {
        let dispatch: Dispatch = Arc::default();
        let output = dispatch.clone();
        let activity = Arc::new(AtomicU64::new(0));
        let last = activity.clone();
        // A pointer-sized exchange lets an already-open device accept a new
        // routing table without a second OS connection or a callback lock.
        let device =
            HardwareMidiInput::connect_endpoint(port, slot as u16 + 1, clock, move |event| {
                if event.channel().is_none() {
                    return;
                }
                last.store(event.monotonic_us, Ordering::Relaxed);
                if let Some(mut sink) = output.take() {
                    let Sink { router, fanout } = sink.as_mut();
                    router.route(event, |routed| fanout.push(routed));
                    output.store(Some(sink));
                }
            })?;
        Ok(Self {
            device,
            dispatch,
            activity,
        })
    }
}

pub(super) struct LiveInput {
    endpoint: Endpoint,
    slot: usize,
    visual: VisualMidiReceiver,
    pub(super) held: HeldMidi,
    has_audio: bool,
}

impl LiveInput {
    fn id(&self) -> &str {
        self.endpoint.device.endpoint_id()
    }
}

fn devices(layout: &InputLayout) -> Vec<&str> {
    let mut ids = Vec::new();
    for id in layout
        .parts
        .iter()
        .map(|p| p.input.device_id.as_str())
        .chain(layout.pedals.iter().map(|p| p.device_id.as_str()))
    {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

/// Only one exact endpoint may resume a route. CoreMIDI reports zero
/// when it cannot supply a unique ID.
pub(crate) fn unique_port<'a>(ports: &'a [MidiPortInfo], id: &str) -> Option<&'a MidiPortInfo> {
    if id.trim().is_empty() || (cfg!(target_os = "macos") && id == "0") {
        return None;
    }
    let mut matches = ports.iter().filter(|port| port.id == id);
    let port = matches.next()?;
    matches.next().is_none().then_some(port)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Activation {
    Restore,
    Apply,
}

#[derive(Clone, Copy)]
pub(crate) enum PartChange {
    Volume(u8),
    Pan(i8),
    Mute,
    Solo,
    Visible,
    Record,
}

impl AppController {
    // Keep performance controls independent of the input connection lifecycle.
    pub(crate) fn change_part(&mut self, index: usize, change: PartChange, cx: &mut Context<Self>) {
        let Some(part) = self.input_layout.parts.get_mut(index) else {
            return;
        };
        match change {
            PartChange::Volume(n) if part.volume != n => part.volume = n.min(100),
            PartChange::Pan(n) if part.pan != n => part.pan = n.clamp(-100, 100),
            PartChange::Volume(_) | PartChange::Pan(_) => return,
            PartChange::Mute => part.muted = !part.muted,
            PartChange::Solo => part.solo = !part.solo,
            PartChange::Visible => {
                part.visible = !part.visible;
                self.save_inputs();
                self.advance_timeline();
                cx.notify();
                return;
            }
            PartChange::Record => {
                part.record_midi = !part.record_midi;
                let mask = self.input_layout.recorded_channels();
                if let Err(err) = self
                    .recorder
                    .set_recorded_channels(mask, self.clock.now_us())
                {
                    let part = &mut self.input_layout.parts[index];
                    part.record_midi = !part.record_midi;
                    self.status_message = err.to_string();
                } else {
                    self.save_inputs();
                }
                cx.notify();
                return;
            }
        }
        if let Some((handle, _)) = &mut self.audio {
            handle.set_hardware_mix(self.input_layout.hardware_mix());
        }
        self.save_inputs();
        cx.notify();
    }

    /// Returns the active MIDI port display name or connection status.
    pub fn active_midi_port_label(&self) -> String {
        match self.inputs.as_slice() {
            [] if self.midi_ports.is_empty() => "No device found".into(),
            [] => "Disconnected".into(),
            [only] => only.endpoint.device.port_name().to_owned(),
            inputs => format!("{} MIDI inputs", inputs.len()),
        }
    }

    pub(crate) fn input_activity(&self, id: &str) -> Option<bool> {
        self.inputs.iter().find(|i| i.id() == id).map(|input| {
            let last = input.endpoint.activity.load(Ordering::Relaxed);
            last != 0 && self.clock.now_us().saturating_sub(last) < 350_000
        })
    }

    fn watch_inputs(&mut self, cx: &mut Context<Self>) {
        self.input_revision = self.input_revision.wrapping_add(1);
        let signals: Vec<Arc<AtomicBool>> = self
            .inputs
            .iter()
            .map(|i| i.visual.notification())
            .collect();
        self.midi_wake_task = (!signals.is_empty()).then(|| {
            cx.spawn(async move |this, cx| {
                // Idle polling stays on the background executor. A single wake
                // drains every ready port, even when many keyboards are enabled.
                let mut signals = signals;
                loop {
                    let executor = cx.background_executor().clone();
                    signals = cx
                        .background_spawn(async move {
                            while !signals.iter().any(|ready| ready.load(Ordering::Acquire)) {
                                executor.timer(Duration::from_millis(4)).await;
                            }
                            signals
                        })
                        .await;
                    if this
                        .update(cx, |ctrl, cx| {
                            if ctrl.drain_hardware_midi_ring() {
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
        });
    }

    /// Merge the drawing branches by input time. Audio and recording never wait for the UI.
    pub fn drain_hardware_midi_ring(&mut self) -> bool {
        let mut batch = std::mem::take(&mut self.hardware_scratch);
        batch.clear();
        let mut lost = false;
        for input in &mut self.inputs {
            let start = batch.len();
            if input.visual.drain(&mut batch) {
                batch.truncate(start);
                lost = true;
                input.held = HeldMidi::default();
                self.delay_queue.discard_port(
                    input.endpoint.device.port_id(),
                    self.clock.now_us(),
                    &mut self.live_tracker,
                );
                self.status_message =
                    format!("Drawing overflow on {}", input.endpoint.device.port_name());
            } else {
                for event in &batch[start..] {
                    input.held.apply(*event);
                }
            }
        }
        let changed = lost || !batch.is_empty();
        if self.inputs.len() > 1 {
            batch.sort_by_key(|event| event.monotonic_us);
        }
        for event in batch.drain(..) {
            self.draw_live_event(event);
        }
        self.hardware_scratch = batch;
        changed
    }

    pub(super) fn update_ports(
        &mut self,
        ports: Vec<MidiPortInfo>,
        cx: &mut Context<Self>,
    ) -> Result<(), UiError> {
        let returned = devices(&self.input_layout).into_iter().any(|id| {
            unique_port(&self.midi_ports, id).is_none() && unique_port(&ports, id).is_some()
        });
        self.midi_ports = ports;
        let mut changed = false;
        for i in (0..self.inputs.len()).rev() {
            if unique_port(&self.midi_ports, self.inputs[i].id()).is_none() {
                let mut input = self.inputs.remove(i);
                self.status_message = format!("Disconnected {}", input.endpoint.device.port_name());
                let port = input.endpoint.device.port_id();
                drop(input.endpoint);
                self.release_input(input.slot, port, input.visual, &mut input.held)?;
                changed = true;
            }
        }
        if changed {
            self.watch_inputs(cx);
        }
        if returned && let Err(error) = self.reconnect_inputs(self.input_layout.clone(), cx) {
            self.status_message = error;
        }
        Ok(())
    }

    pub(crate) fn refresh_inputs(&mut self, cx: &mut Context<Self>) -> Result<(), UiError> {
        self.update_ports(list_input_ports()?, cx)?;
        self.input_revision = self.input_revision.wrapping_add(1);
        cx.notify();
        Ok(())
    }

    fn release_input(
        &mut self,
        slot: usize,
        port: u16,
        mut visual: VisualMidiReceiver,
        held: &mut HeldMidi,
    ) -> Result<(), UiError> {
        let mut batch = Vec::new();
        let now = self.clock.now_us();
        if visual.drain(&mut batch) {
            self.delay_queue
                .discard_port(port, now, &mut self.live_tracker);
        } else {
            for event in batch {
                held.apply(event);
                self.draw_live_event(event);
            }
            self.delay_queue.reset_cc88(port, &mut self.live_tracker);
            held.release(now, port, |event| self.draw_live_event(event));
        }
        self.recorder.disconnect_at(slot, now)?;
        Ok(())
    }

    pub(crate) fn apply_inputs(
        &mut self,
        layout: InputLayout,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.activate_inputs(layout, Activation::Apply, cx)?;
        self.save_inputs();
        Ok(())
    }

    pub(super) fn reconnect_inputs(
        &mut self,
        layout: InputLayout,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.activate_inputs(layout, Activation::Restore, cx)
    }

    fn activate_inputs(
        &mut self,
        layout: InputLayout,
        mode: Activation,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.is_recording && layout != self.input_layout {
            return Err("Stop recording before changing MIDI assignments.".into());
        }
        layout.validate_saved()?;
        if self.monitor_status().is_some_and(|s| s.pending || s.split)
            && super::piano_routes(&layout, &self.master_pianos)
                != super::piano_routes(&self.input_layout, &self.master_pianos)
        {
            return Err("Switch to Direct before changing Master piano assignments.".into());
        }
        let wanted = devices(&layout);
        let device_count = wanted.len();
        let mut open_warning = None;
        let previous = devices(&self.input_layout);
        let mut pending = Vec::new();
        let mut unchanged = Vec::new();
        let mut reserved = [false; 16];
        for input in &self.inputs {
            if wanted.contains(&input.id()) {
                reserved[input.slot] = true;
            }
        }
        for id in wanted {
            let router = layout.router(id)?;
            if let Some(old) = self.inputs.iter().find(|i| i.id() == id) {
                if old.has_audio == self.audio.is_some()
                    && self.input_layout.router(id)?.same_routes(&router)
                {
                    unchanged.push(id);
                } else {
                    pending.push((id, old.slot, router, None));
                }
            } else {
                let Some(port) = unique_port(&self.midi_ports, id) else {
                    // An unplugged assignment retains its channel and settings.
                    // It must not block edits or audio recovery on other inputs.
                    if mode == Activation::Restore || previous.contains(&id) {
                        continue;
                    }
                    return Err("An input went offline. Refresh and try again.".into());
                };
                let slot = reserved
                    .iter()
                    .position(|used| !used)
                    .ok_or("Too many inputs")?;
                let endpoint = match Endpoint::open(port, slot, self.clock) {
                    Ok(endpoint) => endpoint,
                    Err(error) if mode == Activation::Restore => {
                        open_warning = Some(format!("Cannot open {} ({error})", port.name));
                        continue;
                    }
                    Err(error) => return Err(error.to_string()),
                };
                reserved[slot] = true;
                pending.push((id, slot, router, Some(endpoint)));
            }
        }
        if let Some((handle, _)) = &self.audio {
            handle
                .check_hardware_capacity(pending.len())
                .map_err(|e| e.to_string())?;
        }

        // A callback may own the pointer for one message. Never wait for it.
        let mut paused: Vec<(Dispatch, Box<Sink>)> = Vec::new();
        for input in &self.inputs {
            if !unchanged.contains(&input.id()) {
                let dispatch = &input.endpoint.dispatch;
                let Some(sink) = dispatch.take() else {
                    for (target, previous) in paused {
                        target.store(Some(previous));
                    }
                    return Err("MIDI input is busy. Try Apply again.".into());
                };
                paused.push((dispatch.clone(), sink));
            }
        }
        drop(paused);
        for i in (0..self.inputs.len()).rev() {
            if unchanged.contains(&self.inputs[i].id()) {
                continue;
            }
            let mut old = self.inputs.remove(i);
            self.release_input(
                old.slot,
                old.endpoint.device.port_id(),
                old.visual,
                &mut old.held,
            )
            .map_err(|e| e.to_string())?;
            if let Some(change) = pending
                .iter_mut()
                .find(|p| p.1 == old.slot && p.0 == old.endpoint.device.endpoint_id())
            {
                change.3 = Some(old.endpoint);
            }
        }

        // Publish selectors before enabling newly opened ports so their first
        // event cannot be captured with the previous take's channel mapping.
        if layout != self.input_layout {
            self.recorder
                .set_input_layout(&layout, self.clock.now_us())
                .map_err(|e| e.to_string())?;
        }
        if let Some((handle, _)) = &mut self.audio {
            handle.set_hardware_mix(layout.hardware_mix());
        }
        for (_, slot, router, endpoint) in pending {
            let endpoint = endpoint.ok_or("MIDI endpoint is unavailable")?;
            let audio: AudioPush = if let Some((handle, _)) = &mut self.audio {
                Box::new(
                    handle
                        .connect_hardware_midi_at(slot)
                        .map_err(|e| e.to_string())?,
                )
            } else {
                Box::new(|_| {})
            };
            let recording = self
                .recorder
                .connect_at(slot, endpoint.device.port_id(), self.clock.now_us())
                .map_err(|e| e.to_string())?;
            let (fanout, visual) = HardwareMidiFanout::new(audio, recording, 2048);
            endpoint
                .dispatch
                .store(Some(Box::new(Sink { router, fanout })));
            self.inputs.push(LiveInput {
                endpoint,
                slot,
                visual,
                held: HeldMidi::default(),
                has_audio: self.audio.is_some(),
            });
        }
        self.inputs.sort_unstable_by_key(|input| input.slot);
        self.master_pianos
            .retain(|id| layout.parts.iter().any(|p| &p.id == id));
        self.input_layout = layout;
        self.refresh_live_styles();
        let offline = device_count.saturating_sub(self.inputs.len());
        self.status_message = open_warning.unwrap_or_else(|| {
            if offline > 0 {
                format!("{offline} offline · Open MIDI inputs to reassign")
            } else {
                self.active_midi_port_label()
            }
        });
        self.watch_inputs(cx);
        cx.notify();
        Ok(())
    }
}
