//! One callback per physical endpoint. Compile filters and prepare new endpoints
//! before detaching old routes. Unchanged keyboards keep their queues and keys.
use super::*;
use crossbeam_utils::atomic::AtomicCell;
use msk_core::ParsedMidiMessage;
use msk_core::routing::InputRouter;
use std::sync::atomic::{AtomicU16, AtomicU64};

type AudioPush = Box<dyn FnMut(TimestampedMidiEvent) + Send>;

struct Sink {
    router: InputRouter,
    fanout: HardwareMidiFanout<AudioPush>,
    port: u16,
    strikes: Strikes,
    /// Notes struck before the part existed sound, show and record from here.
    since: u64,
    /// Events that arrived while no sink was installed.
    inbox: Option<Inbox>,
}

type Inbox = rtrb::Consumer<TimestampedMidiEvent>;

impl Sink {
    /// Runs on the MIDI callback, or on the UI thread before the callback can
    /// see this sink. Neither allocates nor waits.
    fn pass(&mut self, mut event: TimestampedMidiEvent) {
        if let Some(pitch) = struck_key(event) {
            self.strikes[usize::from(pitch)].store(event.monotonic_us, Ordering::Release);
        }
        event.port_id = self.port;
        event.monotonic_us = event.monotonic_us.max(self.since);
        let Self { router, fanout, .. } = self;
        router.route(event, |routed| fanout.push(routed));
    }

    fn catch_up(&mut self) {
        while let Some(event) = self.inbox.as_mut().and_then(|inbox| inbox.pop().ok()) {
            self.pass(event);
        }
    }
}

const fn port_id(slot: usize) -> u16 {
    slot as u16 + 1
}

type Dispatch = Arc<AtomicCell<Option<Box<Sink>>>>;

/// When each key was last struck on an assigned device.
pub(super) type Strikes = Arc<[AtomicU64; 128]>;

pub(super) fn strikes() -> Strikes {
    Arc::new(std::array::from_fn(|_| AtomicU64::new(0)))
}

/// One press can reach the computer through two ports of a keyboard. The same
/// pitch this close together counts as one press.
const ECHO_US: u64 = 10_000;

/// A new table for a device that keeps its queues and held notes.
#[derive(Default)]
struct Reroute {
    next: AtomicCell<Option<InputRouter>>,
    /// The table it replaced, left for the UI thread to free.
    spent: AtomicCell<Option<InputRouter>>,
}

/// One open port. Without a sink its events wait in the inbox.
struct Endpoint {
    device: HardwareMidiInput,
    dispatch: Dispatch,
    reroute: Arc<Reroute>,
    activity: Arc<AtomicU64>,
    /// Source channels seen since the port was opened.
    channels: Arc<AtomicU16>,
    inbox: Option<Inbox>,
    /// The callback found no sink and used the inbox.
    late: Arc<AtomicBool>,
    /// Taken from the inbox while deciding whether to add this device.
    recent: Vec<TimestampedMidiEvent>,
}

impl Endpoint {
    fn open(port: &MidiPortInfo, clock: MonotonicClock) -> Result<Self, UiError> {
        let dispatch: Dispatch = Arc::default();
        let output = dispatch.clone();
        let reroute: Arc<Reroute> = Arc::default();
        let tables = reroute.clone();
        let channels = Arc::new(AtomicU16::new(0));
        let seen = channels.clone();
        let activity = Arc::new(AtomicU64::new(0));
        let last = activity.clone();
        let late = Arc::new(AtomicBool::new(false));
        let missed = late.clone();
        let (mut waiting, inbox) = rtrb::RingBuffer::new(256);
        // A pointer-sized exchange lets an already-open device accept a new
        // routing table without a second OS connection or a callback lock.
        let device = HardwareMidiInput::connect_endpoint(port, 0, clock, move |event| {
            let Some(channel) = event.channel() else {
                return;
            };
            seen.fetch_or(1 << channel, Ordering::Relaxed);
            last.store(event.monotonic_us, Ordering::Relaxed);
            if let Some(mut sink) = output.take() {
                if let Some(next) = tables.next.take() {
                    let spent = std::mem::replace(&mut sink.router, next);
                    tables.spent.store(Some(spent));
                }
                sink.catch_up();
                sink.pass(event);
                output.store(Some(sink));
            } else {
                let _ = waiting.push(event);
                missed.store(true, Ordering::Release);
                // A sink installed just now has not seen this event.
                if let Some(mut sink) = output.take() {
                    sink.catch_up();
                    output.store(Some(sink));
                }
            }
        })?;
        Ok(Self {
            device,
            dispatch,
            reroute,
            activity,
            channels,
            inbox: Some(inbox),
            late,
            recent: Vec::new(),
        })
    }

    /// Takes effect with the next event. Nothing held is released.
    fn change_routes(&self, router: InputRouter) {
        self.reroute.spent.take();
        self.reroute.next.store(Some(router));
    }

    /// Hands over to the callback without losing or reordering an event.
    fn connect(&mut self, mut sink: Box<Sink>) {
        self.reroute.next.take();
        sink.inbox = self.inbox.take();
        for event in self.recent.drain(..) {
            sink.pass(event);
        }
        loop {
            self.late.store(false, Ordering::Release);
            sink.catch_up();
            self.dispatch.store(Some(sink));
            if !self.late.load(Ordering::Acquire) {
                return;
            }
            // Something arrived in between. If the callback holds the sink, it
            // has seen to that itself.
            match self.dispatch.take() {
                Some(back) => sink = back,
                None => return,
            }
        }
    }

    fn collect(&mut self) {
        if let Some(inbox) = &mut self.inbox {
            while let Ok(event) = inbox.pop() {
                self.recent.push(event);
            }
        }
    }
}

fn struck_key(event: TimestampedMidiEvent) -> Option<u8> {
    match event.parse() {
        ParsedMidiMessage::NoteOn {
            pitch,
            velocity: 1..,
            ..
        } => Some(pitch & 127),
        _ => None,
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

/// Extra ports of a keyboard that carry its buttons, faders or a DIN socket.
/// Buttons arrive as notes there and must not pass for keys. Cables between
/// apps count too: they would repeat what a keyboard already sends.
pub(super) fn side_port(name: &str) -> bool {
    name.split(|c: char| !c.is_alphanumeric()).any(|word| {
        let word = word.to_uppercase();
        let numbered = word
            .strip_prefix("MIDIIN")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        numbered
            || word.starts_with("IAC")
            || ["DINTHRU", "MCU", "HUI", "DAW", "ALV", "CTRL", "LOOPMIDI"].contains(&word.as_str())
    })
}

/// An unassigned port, open to notice that someone plays on it.
pub(super) struct Listener {
    id: String,
    /// Another app may own the port. It counts as tried until it returns.
    endpoint: Option<Endpoint>,
}

/// Leaves out the notes. A pedal that is down still counts for the next one.
fn forget_notes(events: &mut Vec<TimestampedMidiEvent>) {
    let mut pedals: Vec<TimestampedMidiEvent> = Vec::new();
    for event in events.drain(..) {
        if let ParsedMidiMessage::ControlChange {
            controller: 64 | 66 | 67,
            value,
            ..
        } = event.parse()
        {
            pedals.retain(|p| p.bytes[..2] != event.bytes[..2]);
            if value > 0 {
                pedals.push(event);
            }
        }
    }
    *events = pedals;
}

/// The device someone plays that does not echo an assigned one. A strike waits
/// until its echo has had time to arrive.
fn played(
    waiting: &mut [&mut Vec<TimestampedMidiEvent>],
    assigned: &Strikes,
    now: u64,
) -> Option<usize> {
    for (i, events) in waiting.iter_mut().enumerate() {
        let mut due = false;
        events.retain(|event| {
            let Some(pitch) = struck_key(*event) else {
                return true;
            };
            let at = event.monotonic_us;
            let last = assigned[usize::from(pitch)].load(Ordering::Acquire);
            let echo = last.abs_diff(at) < ECHO_US;
            due |= !echo && now.saturating_sub(at) >= ECHO_US;
            !echo
        });
        if due {
            return Some(i);
        }
        if !events.iter().any(|event| struck_key(*event).is_some()) {
            forget_notes(events);
        }
    }
    None
}

/// Playing a device adds it, except after someone turned it off. One that was
/// removed while unplugged is only forgotten.
fn remember_ignored(old: &InputLayout, new: &mut InputLayout, ports: &[MidiPortInfo]) {
    let wanted: Vec<String> = devices(new).into_iter().map(str::to_owned).collect();
    for id in devices(old) {
        if unique_port(ports, id).is_some() && !new.ignored.iter().any(|i| i == id) {
            new.ignored.push(id.to_owned());
        }
    }
    new.ignored.retain(|id| !wanted.contains(id));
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
        let recent = |activity: &AtomicU64| {
            let last = activity.load(Ordering::Relaxed);
            last != 0 && self.clock.now_us().saturating_sub(last) < 350_000
        };
        let assigned = self.inputs.iter().find(|i| i.id() == id);
        assigned
            .map(|input| recent(&input.endpoint.activity))
            .or_else(|| {
                let listener = self.listeners.iter().find(|l| l.id == id)?;
                recent(&listener.endpoint.as_ref()?.activity).then_some(true)
            })
    }

    /// Until the returned value is dropped, playing adds no parts. Someone is
    /// editing the assignments and may press keys to tell devices apart.
    pub(crate) fn hold_inputs(&mut self) -> Arc<()> {
        let hold = Arc::new(());
        self.arranging = Arc::downgrade(&hold);
        hold
    }

    pub(super) fn arranging(&self) -> bool {
        self.arranging.strong_count() > 0
    }

    /// The device was picked by the app and nobody has touched it.
    pub(super) fn only_guessed(&self) -> bool {
        let silent = |i: &LiveInput| i.endpoint.activity.load(Ordering::Relaxed) == 0;
        self.auto_inputs && self.inputs.iter().all(silent)
    }

    /// Whether an assigned device is there but not open.
    pub(super) fn can_open_more(&self, layout: &InputLayout) -> bool {
        devices(layout).into_iter().any(|id| {
            unique_port(&self.midi_ports, id).is_some() && !self.inputs.iter().any(|i| i.id() == id)
        })
    }

    /// Watches the devices without a part, so that playing one adds it. A setup
    /// with every device off stays off.
    pub(super) fn listen_for_keyboards(&mut self, cx: &mut Context<Self>) {
        if !self.auto_inputs && self.input_layout.parts.is_empty() {
            self.stop_listening();
            return;
        }
        let ports = &self.midi_ports;
        let ignored = &self.input_layout.ignored;
        let welcome = |id: &String| unique_port(ports, id).is_some() && !ignored.contains(id);
        self.listeners.retain(|l| welcome(&l.id));
        for port in ports {
            let known = self.listeners.iter().any(|l| l.id == port.id)
                || self.inputs.iter().any(|i| i.id() == port.id);
            if !known && !side_port(&port.name) && welcome(&port.id) {
                self.listeners.push(Listener {
                    id: port.id.clone(),
                    endpoint: Endpoint::open(port, self.clock).ok(),
                });
            }
        }
        if self.listeners.is_empty() {
            self.stop_listening();
        } else if self.listen_task.is_none() {
            self.listen_task = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(8))
                        .await;
                    if this.update(cx, |ctrl, cx| ctrl.adopt_played(cx)).is_err() {
                        break;
                    }
                }
            }));
        }
    }

    fn stop_listening(&mut self) {
        self.listeners.clear();
        self.listen_task = None;
    }

    fn adopt_played(&mut self, cx: &mut Context<Self>) {
        let (arranging, recording) = (self.arranging(), self.is_recording());
        let mut open: Vec<_> = self
            .listeners
            .iter_mut()
            .filter_map(|l| Some((&l.id, l.endpoint.as_mut()?)))
            .collect();
        let mut waiting = Vec::new();
        for (_, endpoint) in &mut open {
            endpoint.collect();
            waiting.push(&mut endpoint.recent);
        }
        let Some(index) = played(&mut waiting, &self.strikes, self.clock.now_us()) else {
            return;
        };
        let found = unique_port(&self.midi_ports, open[index].0).cloned();
        if arranging || recording {
            forget_notes(&mut open[index].1.recent);
        }
        let Some(port) = found.filter(|_| !arranging) else {
            return;
        };
        cx.notify();
        if recording {
            self.status_message = format!("Stop recording, then play {} to add it", port.name);
            return;
        }
        // The port that was only a guess makes way for the keyboard.
        let mut layout = if self.only_guessed() {
            InputLayout::default()
        } else {
            self.input_layout.clone()
        };
        msk_core::part::ensure_keyboard(&mut layout.parts, &port.id, &port.name);
        if let Err(error) = self.reconnect_inputs(layout, cx) {
            for endpoint in self
                .listeners
                .iter_mut()
                .filter_map(|l| l.endpoint.as_mut())
            {
                forget_notes(&mut endpoint.recent);
            }
            self.status_message = format!("Cannot add {} ({error})", port.name);
        } else if self.inputs.iter().any(|i| i.id() == port.id) {
            if self.inputs.len() > 1 {
                self.status_message = format!("Added {}", port.name);
            }
            self.save_inputs();
        }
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
                self.timeline
                    .discard_port(input.endpoint.device.port_id(), self.clock.now_us());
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
                let port = port_id(input.slot);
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
            self.timeline.discard_port(port, now);
        } else {
            for event in batch {
                held.apply(event);
                self.draw_live_event(event);
            }
            self.timeline.reset_cc88(port);
            held.release(now, port, |event| self.draw_live_event(event));
        }
        self.recorder.disconnect_at(slot, now)?;
        Ok(())
    }

    pub(crate) fn apply_inputs(
        &mut self,
        mut layout: InputLayout,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        remember_ignored(&self.input_layout, &mut layout, &self.midi_ports);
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
        if self.is_recording() && layout != self.input_layout {
            return Err("Stop recording before changing MIDI assignments.".into());
        }
        layout.validate_saved()?;
        if self.engine_monitor().is_some_and(|s| s.pending) && layout != self.input_layout {
            return Err("Wait for the monitor switch before changing MIDI assignments.".into());
        }
        if layout != self.input_layout {
            self.export_locked()?;
        }
        let wanted = devices(&layout);
        let device_count = wanted.len();
        let mut open_warning = None;
        let previous = devices(&self.input_layout);
        let mut pending = Vec::new();
        let mut unchanged = Vec::new();
        let mut rerouted = Vec::new();
        let mut reserved = [false; 16];
        for input in &self.inputs {
            if wanted.contains(&input.id()) {
                reserved[input.slot] = true;
            }
        }
        for id in wanted {
            let router = layout.router(id)?;
            if let Some(old) = self.inputs.iter().find(|i| i.id() == id) {
                let current = self.input_layout.router(id)?;
                let used = old.endpoint.channels.load(Ordering::Relaxed);
                if old.has_audio != self.audio.is_some() {
                    pending.push((id, old.slot, router, None));
                } else if current.same_routes(&router) {
                    unchanged.push(id);
                } else if current.same_routes_on(&router, used) {
                    // A second keyboard gives the first one's part a fixed
                    // channel. Notes held on it go on sounding.
                    unchanged.push(id);
                    rerouted.push((old.slot, router));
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
                // Someone may be playing on it already. Keep that connection.
                let listening = self.listeners.iter().position(|l| l.id == id);
                let ready = listening.and_then(|i| self.listeners.remove(i).endpoint);
                let endpoint = match ready.map_or_else(|| Endpoint::open(port, self.clock), Ok) {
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
            self.release_input(old.slot, port_id(old.slot), old.visual, &mut old.held)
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
            self.move_part_sounds(&layout).map_err(|e| e.to_string())?;
        }
        if let Some((handle, _)) = &mut self.audio {
            handle.set_hardware_mix(layout.hardware_mix());
        }
        for (slot, router) in rerouted {
            if let Some(input) = self.inputs.iter().find(|i| i.slot == slot) {
                input.endpoint.change_routes(router);
            }
        }
        for (_, slot, router, endpoint) in pending {
            let mut endpoint = endpoint.ok_or("MIDI endpoint is unavailable")?;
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
                .connect_at(slot, port_id(slot), self.clock.now_us())
                .map_err(|e| e.to_string())?;
            let (fanout, visual) = HardwareMidiFanout::new(audio, recording, 2048);
            endpoint.connect(Box::new(Sink {
                router,
                fanout,
                port: port_id(slot),
                strikes: self.strikes.clone(),
                since: self.clock.now_us(),
                inbox: None,
            }));
            self.inputs.push(LiveInput {
                endpoint,
                slot,
                visual,
                held: HeldMidi::default(),
                has_audio: self.audio.is_some(),
            });
        }
        self.inputs.sort_unstable_by_key(|input| input.slot);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn keyboards(ids: &[&str]) -> InputLayout {
        let mut layout = InputLayout::default();
        for id in ids {
            msk_core::part::ensure_keyboard(&mut layout.parts, id, id);
        }
        layout
    }

    #[test]
    fn a_struck_key_adds_its_device_but_not_an_echo() {
        let on = |at, pitch| TimestampedMidiEvent::note_on(at, 0, pitch, 90, 0, 0);
        let assigned = strikes();
        let mut a = vec![on(50_000, 60)];
        let mut b = vec![on(50_400, 60)];
        let find = |a: &mut _, b: &mut _, now| played(&mut [a, b], &assigned, now);
        // Its echo on an assigned port may still be on the way.
        assert_eq!(find(&mut a, &mut b, 55_000), None);
        assert_eq!(find(&mut a, &mut b, 70_000), Some(0));
        // "a" gets a part, which reports its strikes. "b" repeated the press.
        assigned[60].store(50_000, Ordering::Relaxed);
        a.clear();
        assert_eq!(find(&mut a, &mut b, 70_000), None);
        assert!(b.is_empty());
        // Someone else plays the same key later.
        b.push(on(150_000, 60));
        assert_eq!(find(&mut a, &mut b, 170_000), Some(1));
        assert_eq!(b.len(), 1);
    }

    #[test]
    fn a_pedal_pressed_before_the_first_note_is_kept() {
        let cc =
            |controller, value| TimestampedMidiEvent::new(1, [0xb0, controller, value], 3, 0, 0);
        let off = TimestampedMidiEvent::note_off(1, 0, 60, 0, 0, 0);
        let mut events = vec![
            cc(64, 127),
            cc(1, 9),
            cc(67, 80),
            off,
            cc(64, 90),
            cc(67, 0),
        ];
        assert_eq!(played(&mut [&mut events], &strikes(), 90_000), None);
        assert_eq!(events, [cc(64, 90)]);
    }

    #[test]
    fn events_before_the_part_reach_it_in_order_and_not_in_the_past() -> Result<(), String> {
        let (mut tx, inbox) = rtrb::RingBuffer::new(8);
        let heard = Arc::new(AtomicCell::new(Vec::new()));
        let output = heard.clone();
        let audio: AudioPush = Box::new(move |event| {
            let mut all: Vec<TimestampedMidiEvent> = output.take();
            all.push(event);
            output.store(all);
        });
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let (mut worker, _updates) =
            RecordingWorker::start(None, root.path().to_owned()).map_err(|e| e.to_string())?;
        let recording = worker.connect_at(1, 2, 0).map_err(|e| e.to_string())?;
        let (fanout, _visual) = HardwareMidiFanout::new(audio, recording, 8);
        let struck = strikes();
        let mut sink = Sink {
            router: keyboards(&["a", "b"]).router("b")?,
            fanout,
            port: 2,
            strikes: struck.clone(),
            since: 100,
            inbox: Some(inbox),
        };
        for (at, pitch) in [(80, 60), (140, 62)] {
            let event = TimestampedMidiEvent::note_on(at, 0, pitch, 90, 0, 0);
            tx.push(event).map_err(|e| e.to_string())?;
        }
        sink.catch_up();
        let heard: Vec<_> = heard
            .take()
            .iter()
            .map(|e| (e.monotonic_us, e.bytes, e.port_id))
            .collect();
        // The second part plays on channel 2.
        assert_eq!(heard, [(100, [0x91, 60, 90], 2), (140, [0x91, 62, 90], 2)]);
        assert_eq!(struck[60].load(Ordering::Relaxed), 80);
        Ok(())
    }

    #[test]
    fn only_a_connected_device_that_was_turned_off_is_ignored() {
        let port = |id: &str| MidiPortInfo {
            index: 0,
            id: id.into(),
            name: id.into(),
        };
        let ports = [port("a"), port("b"), port("new")];
        let old = keyboards(&["a", "b", "unplugged"]);
        let mut layout = keyboards(&["a"]);
        remember_ignored(&old, &mut layout, &ports);
        assert_eq!(layout.ignored, ["b"]);
        // Turning it on again forgets that.
        let mut back = keyboards(&["a", "b"]);
        back.ignored.clone_from(&layout.ignored);
        remember_ignored(&layout, &mut back, &ports);
        assert!(back.ignored.is_empty());
    }

    #[test]
    fn a_second_keyboard_leaves_the_first_ones_channel_alone() -> Result<(), String> {
        let (one, two) = (keyboards(&["a"]), keyboards(&["a", "b"]));
        let (old, new) = (one.router("a")?, two.router("a")?);
        assert!(!old.same_routes(&new));
        assert!(old.same_routes_on(&new, 1));
        assert!(!old.same_routes_on(&new, 0b11));
        Ok(())
    }
}
