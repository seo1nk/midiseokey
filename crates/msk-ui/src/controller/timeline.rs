//! One physical MIDI history. Each display samples it at its own presentation
//! time, so a repaint can neither consume an event nor move the other display.
use super::*;
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DisplayTarget {
    Local,
    ViewOnly,
}

/// Delay of one display's sound, split where a change takes effect. Sound that
/// already left the engine keeps its old plug-in delay but not its old route.
#[derive(Clone, Copy)]
pub(super) struct Timing {
    lead_us: u64,
    route_us: u64,
    pdc_us: u64,
    offset_us: i64,
}

impl Timing {
    fn new(route_us: u64, pdc_us: u64, interval: Option<Duration>, offset_ms: f32) -> Self {
        let lead_us = interval
            .filter(|d| !d.is_zero())
            .map_or(8_333, |d| d.as_micros() as u64);
        Self {
            lead_us,
            route_us,
            pdc_us,
            offset_us: (f64::from(offset_ms) * 1_000.).round() as i64,
        }
    }

    pub fn local(t: &AudioTelemetrySnapshot, interval: Option<Duration>) -> Self {
        let pdc_us = (f64::from(t.effective_pdc_samples) * 1e6 / f64::from(t.sample_rate.max(1)))
            .round() as u64;
        let route_us = t.total_output_latency_us().saturating_sub(pdc_us);
        Self::new(route_us, pdc_us, interval, 0.)
    }

    pub fn capture(
        t: &AudioTelemetrySnapshot,
        master_us: Option<u64>,
        monitor: Option<msk_audio::MonitorStatus>,
        interval: Option<Duration>,
        offset_ms: f32,
    ) -> Self {
        // When there is no separate output the sound available to capture
        // is the local device. Never add its buffer/driver to a Master send.
        let local = Self::local(t, None);
        let (route_us, pdc_us) = master_us.map_or((local.route_us, local.pdc_us), |route| {
            let pdc = monitor.map_or(local.pdc_us, |s| {
                (f64::from(s.master_effective_ms) * 1_000.).round() as u64
            });
            (route, pdc)
        });
        Self::new(route_us, pdc_us, interval, offset_ms)
    }

    /// Engine time of the sound due when this frame is presented. None before
    /// the clock's origin.
    fn output_time(self, now: u64) -> Option<u64> {
        let time = i128::from(now) + i128::from(self.lead_us)
            - i128::from(self.route_us)
            - i128::from(self.offset_us);
        u64::try_from(time).ok()
    }
}

/// Plug-in delay by engine time. A change reaches the ears one route later.
#[derive(Default)]
struct PdcHistory(VecDeque<(u64, u64)>);

impl PdcHistory {
    fn record(&mut self, now: u64, pdc_us: u64) {
        if self.0.back().is_none_or(|&(_, last)| last != pdc_us) {
            self.0.push_back((now, pdc_us));
        }
        let keep = now.saturating_sub(READBACK_US);
        while self.0.get(1).is_some_and(|&(from, _)| from <= keep) {
            self.0.pop_front();
        }
    }

    fn at(&self, time: u64) -> u64 {
        let n = self.0.partition_point(|&(from, _)| from <= time);
        self.0
            .get(n.saturating_sub(1))
            .map_or(0, |&(_, pdc_us)| pdc_us)
    }
}

/// A stretch of unbroken playback or silence between two transport changes.
#[derive(Clone, Copy, Debug)]
struct Segment {
    revision: u64,
    begin_us: u64,
    anchor_us: u64,
    song_us: u64,
    speed: f64,
    playing: bool,
    loop_range: Option<(u64, u64)>,
}

impl Segment {
    fn song_at(&self, time: u64) -> Option<u64> {
        if !self.playing {
            return None;
        }
        let elapsed = i128::from(time) - i128::from(self.anchor_us);
        let position = (self.song_us as f64 + elapsed as f64 * self.speed).max(0.);
        // Only a display that looks ahead of the newest block passes B here.
        // Earlier laps are segments of their own.
        let position = match self.loop_range {
            Some((a, b)) if position >= b as f64 => {
                a as f64 + (position - b as f64) % (b - a) as f64
            }
            _ => position,
        };
        Some(position.round() as u64)
    }
}

/// The song as the engine rendered it. Seeks, loops, speed changes, pauses and
/// the natural end stay dated, so each display crosses them with its own sound.
#[derive(Default)]
struct Transport {
    segments: VecDeque<Segment>,
    /// Ignore the previous song until the engine confirms the replacement.
    replacing: bool,
}

impl Transport {
    fn record(&mut self, t: &AudioTelemetrySnapshot, applied: bool) {
        if self.replacing && !applied {
            return;
        }
        self.replacing = false;
        let mut next = Segment {
            revision: t.transport_revision,
            begin_us: t.transport_start_us,
            anchor_us: t.callback_anchor_us,
            song_us: t.anchor_song_us,
            speed: t.playback_speed,
            playing: t.transport_playing,
            loop_range: t.loop_range_us,
        };
        match self.segments.back_mut() {
            // Keep following the device's real rate within a segment.
            Some(last) if last.revision == next.revision => {
                next.begin_us = last.begin_us;
                *last = next;
            }
            last => {
                next.begin_us = next.begin_us.max(last.map_or(0, |s| s.begin_us));
                self.segments.push_back(next);
            }
        }
    }

    fn at(&self, time: u64) -> Option<&Segment> {
        let n = self.segments.partition_point(|s| s.begin_us <= time);
        self.segments.get(n.checked_sub(1)?)
    }

    fn prune(&mut self, before: u64) {
        while self.segments.get(1).is_some_and(|s| s.begin_us <= before) {
            self.segments.pop_front();
        }
    }

    fn replace(&mut self) {
        self.segments.clear();
        self.replacing = true;
    }
}

/// Evens out when a window gets to draw. The screen shows pictures at a steady
/// rate, but the call to draw each one comes a little early or late.
#[derive(Default)]
struct Pace(Option<f64>);

impl Pace {
    fn frame(&mut self, now: u64, interval: Option<Duration>) -> u64 {
        let now = now as f64;
        let even = self.0.zip(interval).and_then(|(last, interval)| {
            let step = interval.as_secs_f64() * 1e6;
            let steps = ((now - last) / step).round();
            // After a pause there is no rhythm to keep.
            (step > 0. && (0.0..8.).contains(&steps)).then(|| {
                let expected = last + steps * step;
                expected + (now - expected) * 0.1
            })
        });
        let even = even.unwrap_or(now);
        self.0 = Some(even);
        even.round() as u64
    }
}

/// Some devices ask for a different amount of sound each time, and their
/// reported delay swings with it. Notes must not swing along.
#[derive(Default)]
struct Route(Option<f64>);

impl Route {
    fn settle(&mut self, route_us: u64) -> u64 {
        let new = route_us as f64;
        let old = self.0.filter(|old| (new - old).abs() < 25_000.);
        let settled = old.map_or(new, |old| old + (new - old) * 0.02);
        self.0 = Some(settled);
        settled.round() as u64
    }
}

pub(super) struct Display {
    pace: Pace,
    route: Route,
    live_time: Option<u64>,
    pub song_time: Option<u64>,
    speed: f64,
    /// Transport changes that this display's sound has not reached yet.
    behind: bool,
    pub notes: Vec<ProjectableNote>,
    pedal: PedalSmoother,
    target: f32,
    last_tick: Option<u64>,
}

impl Default for Display {
    fn default() -> Self {
        Self {
            pace: Pace::default(),
            route: Route::default(),
            live_time: None,
            song_time: None,
            speed: 1.,
            behind: false,
            notes: Vec::new(),
            pedal: PedalSmoother::default(),
            target: 0.,
            last_tick: None,
        }
    }
}

pub(super) struct Tick<'a> {
    pub now: u64,
    pub config: &'a VisualizerConfig,
    pub channels: u16,
    pub song: Option<&'a IndexedSong>,
    pub manual_ms: f32,
}

/// What every display reads. Reading never changes it.
struct Performance<'a> {
    history: &'a LiveNoteStateTracker,
    transport: &'a Transport,
    /// The previous tick expected this one. A long gap was a stall, not rest.
    awake: bool,
}

impl Display {
    fn pending(&self, latest: Option<u64>) -> bool {
        latest > self.live_time || self.behind || (self.pedal.value() - self.target).abs() > 0.002
    }

    fn advance(
        &mut self,
        timing: Timing,
        pdc: &PdcHistory,
        tick: &Tick<'_>,
        shared: &Performance<'_>,
    ) {
        let heard = timing
            .output_time(tick.now)
            .and_then(|time| time.checked_sub(pdc.at(time)));
        // A negative offset can cancel a delay but cannot predict a future strike.
        self.live_time = heard.map(|time| time.min(tick.now));
        let mut cc64 = self.live_time.map_or(0, |time| {
            shared.history.visible_sustain_at(tick.channels, time)
        });
        self.notes.clear();
        self.song_time = None;
        let manual_us = (f64::from(tick.manual_ms) * 1_000.).round() as i64;
        let time = heard.and_then(|time| time.checked_add_signed(-manual_us));
        let newest = shared.transport.segments.back();
        self.behind = newest.is_some_and(|s| time.is_none_or(|time| time < s.begin_us));
        if let Some(song) = tick.song
            && let Some(segment) = time.and_then(|time| shared.transport.at(time))
        {
            self.speed = segment.speed;
            self.song_time = time
                .and_then(|time| segment.song_at(time))
                .filter(|&position| position < song.playback.smf.duration_us);
            if let Some(time) = self.song_time {
                notes_around(song, tick.config, time, segment.speed, &mut self.notes);
                cc64 = cc64.max(
                    song.playback
                        .chase_index
                        .sustain_for_channels(time, song.visible_channels),
                );
            }
        }
        self.target = f32::from(cc64) / 127.;
        let last = self.last_tick;
        self.last_tick = last.max(Some(tick.now));
        if let Some(last) = last {
            let elapsed = tick.now.saturating_sub(last) as f32 * 1e-6;
            // After rest the pedal has only just moved. After a stall, such as
            // the computer sleeping, the glow must catch up at once.
            let dt = if shared.awake {
                elapsed
            } else {
                elapsed.min(0.1)
            };
            self.pedal.update_cc64(cc64, dt);
        } else {
            self.pedal.snap_to(self.target);
        }
    }
}

/// Notes in view at `time`, those whose light is still fading, and those that
/// decide the name of the chord, which the pedal can keep for long.
pub(super) fn notes_around(
    song: &IndexedSong,
    config: &VisualizerConfig,
    time: u64,
    speed: f64,
    out: &mut Vec<ProjectableNote>,
) {
    let span = span_us(config);
    let (lo, hi) = match config.flow_mode {
        FlowMode::Rising => (time.saturating_sub(span), time),
        FlowMode::Falling => (time, time.saturating_add(span)),
    };
    let ago = |us: u64| time.saturating_sub((us as f64 * speed) as u64);
    let ahead = time.saturating_add((msk_scene::CHORD_FUTURE_US as f64 * speed) as u64);
    song.project_notes(
        lo.min(ago(msk_scene::CHORD_RING_US + msk_scene::CHORD_PAST_US)),
        hi.max(ahead),
        out,
    );
}

pub(super) fn span_us(config: &VisualizerConfig) -> u64 {
    (f64::from(config.time_span_sec) * 1_000_000.) as u64
}

pub(super) fn tail_us(config: &VisualizerConfig) -> u64 {
    if config.note_style == msk_scene::NoteStyle::LightStrings {
        msk_scene::TAIL_US
    } else {
        0
    }
}

/// Kept beyond the slowest open view. ViewOnly can open later, or move back, by
/// the whole OBS offset plus the Master's plug-in delay and queue.
const READBACK_US: u64 = 1_000_000;

#[derive(Default)]
pub(super) struct Timeline {
    history: LiveNoteStateTracker,
    transport: Transport,
    local_pdc: PdcHistory,
    capture_pdc: PdcHistory,
    latest: Option<u64>,
    dirty: bool,
    awake: bool,
    pub local: Display,
    pub capture: Option<Display>,
}

impl Timeline {
    pub fn ingest(&mut self, event: TimestampedMidiEvent) {
        self.latest = self.latest.max(Some(event.monotonic_us));
        self.dirty = true;
        self.history.apply_event(event);
    }

    pub fn reset_cc88(&mut self, port: u16) {
        self.history.reset_cc88(port);
    }

    pub fn discard_port(&mut self, port: u16, now: u64) {
        self.latest = self.latest.max(Some(now));
        self.dirty = true;
        self.history.discard_port(port, now);
    }

    /// Follow the engine. `applied` means that it has executed every command.
    pub fn follow(&mut self, telemetry: &AudioTelemetrySnapshot, applied: bool) {
        self.transport.record(telemetry, applied);
    }

    /// Position on the control window once it reaches the newest transport
    /// change. The seek bar must not jump back to sound that is still leaving.
    pub fn playhead(&self) -> Option<u64> {
        self.local.song_time.filter(|_| !self.local.behind)
    }

    pub fn clear_song(&mut self) {
        self.transport.replace();
        for display in std::iter::once(&mut self.local).chain(&mut self.capture) {
            display.song_time = None;
            display.behind = false;
            display.notes.clear();
        }
    }

    pub fn clear(&mut self) {
        self.history.clear();
        self.latest = None;
        self.dirty = false;
        self.awake = false;
        self.clear_song();
        for display in std::iter::once(&mut self.local).chain(&mut self.capture) {
            display.pedal.reset();
            display.target = 0.;
        }
    }

    pub fn active(&self) -> bool {
        self.dirty
            || !self.history.spans().is_empty()
            || self.local.pending(self.latest)
            || self
                .capture
                .as_ref()
                .is_some_and(|v| v.pending(self.latest))
    }

    /// Sample both displays. The capture delay is recorded even while closed,
    /// so that a window opened later starts with the right sound.
    pub fn advance(&mut self, tick: &Tick<'_>, local: Timing, capture: Timing, open: bool) {
        self.dirty = false;
        self.local_pdc.record(tick.now, local.pdc_us);
        self.capture_pdc.record(tick.now, capture.pdc_us);
        let shared = Performance {
            history: &self.history,
            transport: &self.transport,
            awake: self.awake,
        };
        self.local.advance(local, &self.local_pdc, tick, &shared);
        let mut oldest = self.local.live_time;
        if open {
            let view = self.capture.get_or_insert_default();
            view.advance(capture, &self.capture_pdc, tick, &shared);
            oldest = oldest.min(view.live_time);
        } else {
            self.capture = None;
        }
        let oldest = oldest.unwrap_or(0).saturating_sub(READBACK_US);
        self.transport.prune(oldest);
        let keep = span_us(tick.config)
            .max(tail_us(tick.config))
            .max(msk_scene::CHORD_PAST_US);
        self.history.prune_before(oldest.saturating_sub(keep));
        self.awake = self.active() || self.local.song_time.is_some();
    }

    /// Moves one display to the picture that its window is about to draw. A
    /// position from the timer would be up to a tick old, by a different amount
    /// each time, and the notes would advance in uneven steps.
    pub fn present(
        &mut self,
        target: DisplayTarget,
        tick: &Tick<'_>,
        mut timing: Timing,
        interval: Option<Duration>,
    ) {
        let (display, pdc) = match (target, &mut self.capture) {
            (DisplayTarget::ViewOnly, Some(view)) => (view, &self.capture_pdc),
            _ => (&mut self.local, &self.local_pdc),
        };
        let shared = Performance {
            history: &self.history,
            transport: &self.transport,
            awake: self.awake,
        };
        timing.route_us = display.route.settle(timing.route_us);
        let now = display.pace.frame(tick.now, interval);
        display.advance(timing, pdc, &Tick { now, ..*tick }, &shared);
    }

    fn display(&self, target: DisplayTarget) -> &Display {
        match target {
            DisplayTarget::Local => &self.local,
            DisplayTarget::ViewOnly => self.capture.as_ref().unwrap_or(&self.local),
        }
    }

    pub fn frame<'a>(
        &'a self,
        target: DisplayTarget,
        config: &'a VisualizerConfig,
        channels: u16,
        styles: &'a [Appearance],
        song: Option<&'a IndexedSong>,
    ) -> VisualFrame<'a> {
        let view = self.display(target);
        VisualFrame {
            config,
            song_notes: &view.notes,
            song_time: view.song_time,
            visible_channels: channels,
            live_styles: styles,
            live_notes: if view.live_time.is_some() {
                self.history.spans()
            } else {
                &[]
            },
            live_time: view.live_time.unwrap_or(0),
            pedal: view.pedal.value(),
            timing: msk_scene::StringTiming {
                song: song.map(|song| &song.controls),
                live: Some(self.history.controls()),
                computer: Some(self.history.computer_controls()),
                speed: view.speed,
            },
        }
    }
}

#[cfg(test)]
mod tests;
