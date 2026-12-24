//! Light strings. All times are on the source timeline, independent of frame rate.
use crate::{ColoringMode, FlowMode, ProjectableNote, ProjectedNoteBar};
mod lanes;
pub use lanes::PartContact;
pub(crate) use lanes::{Lane, separate_parts};
use msk_core::{CC_SUSTAIN, ParsedMidiMessage, TimestampedMidiEvent, piano_envelope};
use std::collections::VecDeque;

/// Maximum lifetime of the separate release light in real microseconds.
pub const TAIL_US: u64 = 3_000_000;

/// Shape of the projected physical key press.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NoteStyle {
    /// A tapered strand with distinct strike and release endpoints.
    #[default]
    LightStrings,
    /// Original key-width rounded rectangles.
    Bars,
}

/// Visual amplitude model per MIDI channel. Does not change the selected instrument.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Response {
    /// Register-dependent decay and CC64 damper.
    #[default]
    Piano,
    /// Level held until release.
    Organ,
    /// Gradual bow attack.
    Strings,
    /// Short, plucked decay.
    Bass,
}

#[derive(Debug, Default, Clone, Copy)]
struct ControlPoint {
    us: u64,
    lifted_us: f64,
    pedal: u8,
    expression: u8,
}

impl ControlPoint {
    fn advance(self, us: u64) -> Self {
        let fraction = piano_envelope::damper_lift(f32::from(self.pedal) / 127.);
        Self {
            us,
            lifted_us: self.lifted_us + us.saturating_sub(self.us) as f64 * f64::from(fraction),
            ..self
        }
    }
}

/// Per-channel CC64 integral and CC11 history. Random access gives the same
/// decay after a seek as continuous playback, including pedal changes after release.
#[derive(Debug, Clone, Default)]
pub struct StringControls {
    channels: [VecDeque<ControlPoint>; 16],
    has_expression: [bool; 16],
    holds: [VecDeque<Hold>; 16],
}

/// CC64 from here on keeps released notes, as MIDI defines it.
const PEDAL_DOWN: u8 = 64;

/// From pressing the pedal to lifting it, `u64::MAX` while it is down.
#[derive(Debug, Clone, Copy)]
struct Hold {
    from: u64,
    to: u64,
}

impl StringControls {
    /// Append a MIDI event at its song time or delayed live presentation time.
    pub fn push(&mut self, us: u64, event: TimestampedMidiEvent) {
        let ParsedMidiMessage::ControlChange {
            channel,
            controller: cc @ (CC_SUSTAIN | 11 | 121),
            value,
        } = event.parse()
        else {
            return;
        };
        let lane = &mut self.channels[channel as usize];
        let prev = lane.back().copied().unwrap_or(ControlPoint {
            expression: 127,
            ..Default::default()
        });
        let mut point = prev.advance(us.max(prev.us));
        match cc {
            CC_SUSTAIN => point.pedal = value,
            11 => {
                point.expression = value;
                self.has_expression[channel as usize] = true;
            }
            _ => {
                point.pedal = 0;
                point.expression = 127;
            }
        }
        if point.pedal != prev.pedal || point.expression != prev.expression {
            lane.push_back(point);
        }
        let holds = &mut self.holds[channel as usize];
        match (prev.pedal >= PEDAL_DOWN, point.pedal >= PEDAL_DOWN) {
            (false, true) => holds.push_back(Hold {
                from: point.us,
                to: u64::MAX,
            }),
            (true, false) => {
                if let Some(hold) = holds.back_mut() {
                    hold.to = point.us;
                }
            }
            _ => {}
        }
    }

    /// When the pedal lets go of a key released at `us`, `u64::MAX` while it
    /// is still down. Pressing the pedal later no longer catches the note.
    pub(crate) fn rings_until(&self, channel: u8, us: u64) -> u64 {
        let holds = &self.holds[usize::from(channel & 15)];
        let next = holds.partition_point(|hold| hold.to <= us);
        holds
            .get(next)
            .filter(|hold| hold.from <= us)
            .map_or(us, |hold| hold.to)
    }

    /// Retain the value and accumulated pedal time at the left edge of the live window.
    pub(crate) fn prune(&mut self, cutoff: u64) {
        for lane in &mut self.channels {
            while lane.get(1).is_some_and(|p| p.us <= cutoff) {
                lane.pop_front();
            }
        }
        for holds in &mut self.holds {
            while holds.front().is_some_and(|hold| hold.to < cutoff) {
                holds.pop_front();
            }
        }
    }

    pub(crate) fn max_pedal(&self) -> u8 {
        self.channels
            .iter()
            .filter_map(|lane| lane.back().map(|p| p.pedal))
            .max()
            .unwrap_or(0)
    }

    pub(crate) fn max_pedal_at(&self, channels: u16, us: u64) -> u8 {
        (0..16)
            .filter(|ch| channels & (1 << ch) != 0)
            .map(|ch| self.at(ch, us).pedal)
            .max()
            .unwrap_or(0)
    }

    fn expression(&self, ch: usize, us: u64) -> f32 {
        if self.has_expression[ch] {
            f32::from(self.at(ch, us).expression) / 127.
        } else {
            1.
        }
    }

    /// How long the dampers were lifted for a key released at `end`. A pedal
    /// that comes all the way up ends the note, as in the built-in piano.
    fn lifted(&self, ch: usize, end: u64, now: u64) -> f64 {
        let lane = &self.channels[ch];
        let up = lane
            .range(lane.partition_point(|point| point.us <= end)..)
            .take_while(|point| point.us <= now)
            .find(|point| piano_envelope::damper_lift(f32::from(point.pedal) / 127.) <= 0.);
        let until = up.map_or_else(|| self.at(ch, now).lifted_us, |point| point.lifted_us);
        until - self.at(ch, end).lifted_us
    }

    fn at(&self, ch: usize, us: u64) -> ControlPoint {
        let lane = &self.channels[ch];
        let n = lane.partition_point(|point| point.us <= us);
        if n == 0 {
            ControlPoint {
                us,
                expression: 127,
                ..Default::default()
            }
        } else {
            lane[n - 1].advance(us)
        }
    }
}

/// Independent song and live control histories for one projection.
#[derive(Clone, Copy)]
pub struct StringTiming<'a> {
    /// SMF control history, indexed when loading the file.
    pub song: Option<&'a StringControls>,
    /// Live control history, indexed at visual presentation time.
    pub live: Option<&'a StringControls>,
    /// Computer keyboard pedals and expression are independent of hardware.
    pub computer: Option<&'a StringControls>,
    /// Song microseconds per real microsecond.
    pub speed: f64,
}

impl Default for StringTiming<'_> {
    fn default() -> Self {
        Self {
            song: None,
            live: None,
            computer: None,
            speed: 1.,
        }
    }
}

/// Endpoint silhouette for a part, independent of brightness and velocity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Marker {
    /// Default or first part.
    Round,
    /// Second part.
    Square,
    /// Third part.
    Diamond,
}

impl Marker {
    /// Default silhouette shared by the note endpoints and the part list.
    #[must_use]
    pub const fn for_part(index: u16) -> Self {
        match index % 3 {
            0 => Self::Round,
            1 => Self::Square,
            _ => Self::Diamond,
        }
    }
}

/// Most slices of one strand on the screen.
const SLICES: usize = 32;
/// Shortest slice in points.
const SLICE: f32 = 24.;
/// Way beyond the far edge where a marker can still reach into view.
pub(crate) const EDGE: f32 = 16.;
/// Free space between a strand and the next strike on the same key.
const GAP: f32 = 5.;

/// One strand, measured in points from its strike. Nothing here depends on how
/// far it has moved, so that it keeps its exact shape on the way.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StringTrace {
    /// Vertical place of the strike, also when it is out of view.
    pub start: f32,
    /// From the strike to the end of the strand. Infinite for a held live key.
    pub length: f32,
    /// Length of a slice.
    pub step: f32,
    /// Slices between the strike and the first visible one.
    pub first: usize,
    /// Visible slices.
    pub slices: usize,
    /// Amplitudes where the slices begin and end, in playing order.
    pub levels: [f32; SLICES + 1],
    /// Radius of the strike marker.
    pub radius: f32,
    /// Width that the strand and its markers are drawn for. White keys use
    /// that of a black key, so that equal strikes look equal on both.
    pub gauge: f32,
    /// The same key was struck shortly before.
    pub repeated: bool,
    /// Time direction, including live notes in falling mode.
    pub rising: bool,
    /// Only draw the onset point if it is actually in view.
    pub strike: bool,
    /// Only draw a release ring at an actual visible physical note-off, and
    /// only where no strike covers it.
    pub release: bool,
    /// Source channel within the track.
    pub channel: u8,
    /// Distinguish overlapping live and file parts even on the same channel.
    pub live: bool,
    /// Part within the playback or live source.
    pub part_index: u16,
    /// True for computer keyboard notes.
    pub computer: bool,
    /// Both ends use the same part silhouette.
    pub marker: Marker,
}

impl StringTrace {
    /// Radius of the ring at the release.
    #[must_use]
    pub fn release_radius(&self) -> f32 {
        (self.radius * 0.78).clamp(1., 5.5)
    }
}

/// Lets every strike stand out from the one before it on the same key. Takes
/// the bars key by key, in the order in which they are struck.
pub(crate) fn set_apart(bars: &mut [ProjectedNoteBar]) {
    for n in 0..bars.len() {
        let (before, rest) = bars.split_at_mut(n);
        let bar = &mut rest[0];
        let Some(trace) = &mut bar.trace else {
            continue;
        };
        let width = bar.rect.width;
        trace.radius = (trace.gauge * (0.15 + 0.21 * bar.visual_velocity))
            .clamp(1., 9.)
            .min(trace.gauge * 0.43);
        if trace.length < trace.radius + trace.release_radius() + GAP {
            trace.release = false;
        }
        let same_lane = |old: &ProjectedNoteBar| {
            old.trace.is_some_and(|last| {
                let way = (trace.start - last.start).abs();
                // A string beside another one that still sounds stays whole.
                last.live == trace.live
                    && ((old.rect.x, old.rect.width) == (bar.rect.x, width)
                        || (last.length <= way + 0.5
                            && old.rect.x + 0.01 < bar.rect.right()
                            && bar.rect.x + 0.01 < old.rect.right()))
            })
        };
        let Some(last) = before
            .iter_mut()
            .rev()
            .take_while(|old| old.pitch == bar.pitch)
            .find(|old| same_lane(old))
            .and_then(|old| old.trace.as_mut())
        else {
            continue;
        };
        let room = (trace.start - last.start).abs() - trace.radius - GAP;
        let ring = if last.release {
            last.release_radius()
        } else {
            0.
        };
        if last.length + ring > room {
            last.length = last.length.min(room.max(0.));
            last.release = false;
            trace.repeated = true;
        }
    }
}

pub(crate) struct Envelope<'a> {
    note: ProjectableNote,
    response: Response,
    controls: Option<&'a StringControls>,
    us_per_second: f64,
    default_lift: f32,
    gain: f32,
    free: f32,
    damped: f32,
}

impl<'a> Envelope<'a> {
    pub fn new(
        note: ProjectableNote,
        response: Response,
        controls: Option<&'a StringControls>,
        speed: f64,
        pedal: f32,
        velocity: f32,
    ) -> Self {
        let (free, damped) = piano_envelope::decay_times(note.pitch);
        Self {
            note,
            response,
            controls,
            us_per_second: 1e6 * speed.max(0.01),
            default_lift: piano_envelope::damper_lift(pedal),
            gain: piano_envelope::strike_gain(velocity),
            free,
            damped,
        }
    }

    fn seconds(&self, us: u64) -> f32 {
        (us as f64 / self.us_per_second) as f32
    }

    fn held(&self, us: u64) -> f32 {
        let age = self.seconds(us.saturating_sub(self.note.start_us));
        let expression = self.controls.map_or(1., |c| {
            c.expression(usize::from(self.note.channel & 15), us)
        });
        let shape = match self.response {
            Response::Piano => (-age / self.free).exp(),
            Response::Organ => 1.,
            Response::Strings => {
                let t = (age / 1.36).min(1.);
                0.2 + 0.8 * t * t * (3. - 2. * t)
            }
            Response::Bass => (-age / 0.85).exp(),
        };
        self.gain * expression * shape
    }

    pub fn light(&self, now: u64) -> f32 {
        let elapsed = self.seconds(now.saturating_sub(self.note.start_us));
        if now < self.note.start_us {
            return 0.;
        }
        let Some(end) = self.note.end_us.filter(|&end| end <= now) else {
            return (self.held(now) + self.gain * (-elapsed / 0.085).exp()).min(1.);
        };
        let age = self.seconds(now - end);
        let fade = ((TAIL_US as f32 * 1e-6 - age) / 0.35).clamp(0., 1.);
        if fade <= 0. {
            return 0.;
        }
        let rate = match self.response {
            Response::Piano => {
                let lifted = self
                    .controls
                    .map_or(age * self.default_lift, |ctrl| {
                        let ch = usize::from(self.note.channel & 15);
                        (ctrl.lifted(ch, end, now) / self.us_per_second) as f32
                    })
                    .clamp(0., age);
                lifted / self.free + (age - lifted) / self.damped
            }
            Response::Strings => age / 0.46,
            Response::Organ => age / 0.065,
            Response::Bass => age / 0.10,
        };
        self.held(end) * (-rate).exp() * fade
    }

    /// `height` is the way from the far edge to the keyboard in points.
    pub fn trace(
        &self,
        flow: FlowMode,
        coloring: ColoringMode,
        live: bool,
        now: u64,
        height: f32,
        px_per_us: f64,
    ) -> StringTrace {
        let rising = flow == FlowMode::Rising;
        let points = |from: u64, to: u64| ((to as f64 - from as f64) * px_per_us) as f32;
        let past = points(self.note.start_us, now);
        let start = if rising { height - past } else { height + past };
        let end = self.note.end_us.map(|end| end.max(self.note.start_us));
        let length = end.map_or(f32::INFINITY, |end| points(self.note.start_us, end));
        // The part of the strand between both edges, measured from the strike.
        let (from, to) = if rising {
            (-start, past)
        } else {
            (past, start)
        };
        let step = SLICE.max(height / (SLICES - 2) as f32);
        let first = (from.max(0.) / step) as usize;
        let last = (to.min(length).max(0.) / step).ceil() as usize;
        let slices = last.saturating_sub(first).min(SLICES);
        let mut levels = [0.; SLICES + 1];
        for (i, level) in levels.iter_mut().enumerate().take(slices + 1) {
            let after = (first + i) as f64 * f64::from(step) / px_per_us;
            *level = self.held(self.note.start_us + after.round() as u64);
        }
        let in_view = |y: f32| (-EDGE..=height).contains(&y);
        let end_y = if rising {
            start + length
        } else {
            start - length
        };
        let index = coloring.palette_index(
            self.note.part_index,
            self.note.track_index,
            self.note.channel,
        );
        StringTrace {
            start,
            length,
            step,
            first,
            slices,
            levels,
            radius: 0.,
            gauge: 0.,
            repeated: false,
            rising,
            strike: in_view(start),
            release: end.is_some() && in_view(end_y),
            channel: self.note.channel,
            live,
            part_index: self.note.part_index,
            computer: self.note.computer,
            marker: self.note.style.marker_at(index),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        LiveNoteStateTracker, SceneError, Viewport, VisualizerConfig, VisualizerProjector,
        VisualizerScene,
    };
    use msk_core::{PIANO_MIN_PITCH, Rgba};

    fn note(pitch: u8, channel: u8) -> ProjectableNote {
        ProjectableNote {
            style: crate::PartStyle::default(),
            part_index: u16::from(channel),
            computer: false,
            start_us: 100_000,
            end_us: Some(1_100_000),
            channel,
            track_index: 0,
            pitch,
            velocity_norm: 0.8,
        }
    }

    fn project(
        config: VisualizerConfig,
        notes: &[ProjectableNote],
        time: u64,
        controls: &StringControls,
        speed: f64,
    ) -> Result<VisualizerScene, SceneError> {
        let viewport = Viewport::new(1360., 600., 0.2)?;
        let projector = VisualizerProjector::new(viewport, config)?;
        let mut scene = VisualizerScene::with_capacity(viewport, notes.len());
        projector.project_with_controls(
            notes.iter().copied(),
            Some(time),
            [],
            time,
            0.,
            StringTiming {
                song: Some(controls),
                live: None,
                computer: None,
                speed,
            },
            &mut scene,
        );
        Ok(scene)
    }

    #[test]
    fn physical_ends_reverse_in_falling_and_clipping_never_invents_markers()
    -> Result<(), SceneError> {
        let controls = StringControls::default();
        let cfg = VisualizerConfig::default();
        let notes = [note(60, 0)];
        let rising = project(cfg.clone(), &notes, 1_300_000, &controls, 1.)?;
        assert!(rising.note_bars[0].trace.is_some_and(|r| r.rising
            && r.strike
            && r.release
            && r.levels[0] > r.levels[r.slices]));
        let held = project(cfg.clone(), &notes, 800_000, &controls, 1.)?;
        assert!(
            held.note_bars[0]
                .trace
                .is_some_and(|t| t.strike && !t.release)
        );
        let clipped = project(cfg.clone(), &notes, 2_800_000, &controls, 1.)?;
        assert!(
            clipped.note_bars[0]
                .trace
                .is_some_and(|t| !t.strike && t.release)
        );
        let falling = VisualizerConfig {
            flow_mode: FlowMode::Falling,
            ..cfg
        };
        let future = project(falling.clone(), &notes, 0, &controls, 1.)?;
        assert!(future.note_bars[0].trace.is_some_and(|t| !t.rising
            && t.strike
            && t.release
            && t.levels[0] > t.levels[t.slices]));
        assert!(
            future
                .keys
                .iter()
                .all(|k| !k.pressed && k.resonance == Rgba::TRANSPARENT)
        );
        let falling_held = project(falling, &notes, 600_000, &controls, 1.)?;
        assert!(
            falling_held.note_bars[0]
                .trace
                .is_some_and(|t| !t.strike && t.release)
        );
        Ok(())
    }

    #[test]
    fn pedal_integrates_per_channel_across_release_seek_and_repedalling() -> Result<(), SceneError>
    {
        let mut ctrl = StringControls::default();
        for (us, ch, v) in [
            (0, 0, 127),
            (0, 1, 60),
            (1_500_000, 0, 0),
            (2_300_000, 0, 127),
        ] {
            ctrl.push(
                us,
                TimestampedMidiEvent::control_change(us, ch, 64, v, 0, 0),
            );
        }
        let cfg = VisualizerConfig {
            flow_mode: FlowMode::Falling,
            ..Default::default()
        };
        let notes = [note(60, 0), note(61, 1), note(62, 2)];
        let later = project(cfg.clone(), &notes, 2_400_000, &ctrl, 1.)?;
        let c4 = usize::from(60 - PIANO_MIN_PITCH);
        assert_eq!(later.keys[c4].resonance.a, 0.);
        let earlier = project(cfg, &notes, 1_440_000, &ctrl, 1.)?;
        assert!(earlier.note_bars.is_empty());
        assert!(earlier.keys.iter().all(|k| !k.pressed));
        let keys = &earlier.keys[c4..];
        assert!(
            keys[0].resonance.a > keys[1].resonance.a && keys[1].resonance.a > keys[2].resonance.a
        );
        Ok(())
    }

    #[test]
    fn a_pedal_change_within_a_millisecond_ends_the_light() {
        let light = |change: &[(u64, u8)]| {
            let mut ctrl = StringControls::default();
            for &(us, value) in change {
                let event = TimestampedMidiEvent::control_change(us, 0, 64, value, 0, 0);
                ctrl.push(us, event);
            }
            Envelope::new(note(60, 0), Response::Piano, Some(&ctrl), 1., 0., 0.8).light(1_900_000)
        };
        let kept = light(&[(0, 127)]);
        assert!(kept > 0.1);
        let half = light(&[(0, 127), (1_200_000, 40), (1_200_500, 127)]);
        assert!(half > kept * 0.98);
        assert!(light(&[(0, 127), (1_200_000, 0), (1_200_500, 127)]) < 0.01);
    }

    #[test]
    fn quick_strikes_on_one_key_stay_apart_with_the_latest_in_front() -> Result<(), SceneError> {
        // Repeated with almost no gap, touching, overlapping, and after a rest.
        let times = [
            (0, 299_000),
            (300_000, 600_000),
            (600_000, 950_000),
            (900_000, 1_100_000),
            (1_300_000, 1_500_000),
        ];
        let notes = times.map(|(start_us, end_us)| ProjectableNote {
            start_us: start_us + 100_000,
            end_us: Some(end_us + 100_000),
            ..note(60, 0)
        });
        let mut shuffled = notes;
        shuffled.reverse();
        for (flow_mode, time) in [(FlowMode::Falling, 0), (FlowMode::Rising, 1_900_000)] {
            let config = VisualizerConfig {
                flow_mode,
                ..Default::default()
            };
            let scene = project(config, &shuffled, time, &StringControls::default(), 1.)?;
            assert!(
                scene
                    .note_bars
                    .iter()
                    .map(|b| b.start_us)
                    .eq(notes.map(|n| n.start_us))
            );
            let traces: Vec<_> = scene.note_bars.iter().filter_map(|b| b.trace).collect();
            for pair in traces.windows(2) {
                let way = (pair[1].start - pair[0].start).abs();
                assert!(pair[0].length + pair[1].radius + GAP <= way + 0.01);
            }
            let rings: Vec<_> = traces.iter().map(|t| t.release).collect();
            assert_eq!(rings, [false, false, false, true, true]);
            let near: Vec<_> = traces.iter().map(|t| t.repeated).collect();
            assert_eq!(near, [false, true, true, true, false]);
        }
        Ok(())
    }

    #[test]
    fn independent_part_overrides_survive_theme_changes() -> Result<(), SceneError> {
        use msk_core::{ColorTheme, ColorThemeId, Oklch};

        let mut notes = [note(60, 0), note(62, 1), note(64, 2)];
        notes[0].style.color = Some(Oklch::new(0.7, 0.1, 135.));
        notes[1].style.color = notes[0].style.color;
        notes[1].style.marker = Some(Marker::Diamond);
        notes[2].style.marker = Some(Marker::Square);

        let render = |theme_id| {
            project(
                VisualizerConfig {
                    theme_id,
                    ..Default::default()
                },
                &notes,
                700_000,
                &StringControls::default(),
                1.,
            )
        };
        let gold = render(ColorThemeId::ObsidianGold)?;
        let ice = render(ColorThemeId::IceCyan)?;
        for scene in [&gold, &ice] {
            let bars = &scene.note_bars;
            assert_eq!(bars[0].fill_rgba, bars[1].fill_rgba);
            assert!(bars.iter().map(|b| b.trace.map(|t| t.marker)).eq([
                Some(Marker::Round),
                Some(Marker::Diamond),
                Some(Marker::Square)
            ]));
        }
        assert_eq!(gold.note_bars[0].fill_rgba, ice.note_bars[0].fill_rgba);
        assert_ne!(gold.note_bars[2].fill_rgba, ice.note_bars[2].fill_rgba);
        let theme = ColorTheme::ice_cyan();
        let style = notes[0].style;
        assert_ne!(
            style.color_at(&theme, None, 0.),
            style.color_at(&theme, None, 1.)
        );
        assert_eq!(
            notes[2].style.color_at(&theme, Some(2), 0.8),
            theme.note_oklch_for_track(2, 0.8)
        );
        Ok(())
    }

    #[test]
    fn same_pitch_parts_get_separate_lanes_even_for_format_zero() -> Result<(), SceneError> {
        let cfg = VisualizerConfig {
            coloring_mode: ColoringMode::Channel,
            ..Default::default()
        };
        let mut upper = note(60, 2);
        upper.track_index = 3;
        let mut notes = [upper, note(60, 1), note(60, 0)];
        // Raw spans can share a track and part number in channel coloring mode.
        notes[1].part_index = 0;
        let controls = StringControls::default();
        let single = project(cfg.clone(), &notes[..1], 700_000, &controls, 1.)?;
        let mut split = project(cfg.clone(), &notes, 700_000, &controls, 1.)?;
        // Buffer order is for painting white and black keys. Compare the actual lanes.
        split
            .note_bars
            .sort_by(|a, b| a.rect.x.total_cmp(&b.rect.x));
        assert_eq!(split.note_bars.len(), 3);
        assert!(
            split
                .note_bars
                .iter()
                .map(|b| b.trace.map(|t| t.marker))
                .eq([
                    Some(Marker::Round),
                    Some(Marker::Square),
                    Some(Marker::Diamond)
                ])
        );
        assert_ne!(split.note_bars[0].fill_rgba, split.note_bars[1].fill_rgba);
        for pair in split.note_bars.windows(2) {
            assert!((pair[0].rect.right() - pair[1].rect.x).abs() < 0.001);
        }
        let rect = single.note_bars[0].rect;
        assert!((split.note_bars[2].rect.right() - rect.right()).abs() < 0.001);
        let classic = project(
            VisualizerConfig {
                note_style: NoteStyle::Bars,
                ..cfg
            },
            &notes,
            700_000,
            &controls,
            1.,
        )?;
        assert!(
            classic
                .note_bars
                .iter()
                .all(|b| b.trace.is_none() && b.rect == classic.note_bars[0].rect)
        );
        Ok(())
    }

    #[test]
    fn dense_unison_reuses_buffers_and_stays_inside_a_black_key() -> Result<(), SceneError> {
        let viewport = Viewport::new(640., 320., 0.2)?;
        let projector = VisualizerProjector::new(viewport, VisualizerConfig::default())?;
        let mut scene = VisualizerScene::with_capacity(viewport, 16);
        let buffers = (scene.note_bars.as_ptr(), scene.contacts.as_ptr());
        for time in [100_000, 400_000, 700_000] {
            projector.project_iter_into((0..16).rev().map(|ch| note(61, ch)), time, 0., &mut scene);
            assert_eq!(buffers, (scene.note_bars.as_ptr(), scene.contacts.as_ptr()));
            assert_eq!(scene.contacts.len(), 16);
            assert_eq!(scene.note_bars.len(), if time == 100_000 { 0 } else { 16 });
            let key = scene.keys[usize::from(61 - PIANO_MIN_PITCH)];
            for (i, contact) in scene.contacts.iter().enumerate() {
                assert_eq!(contact.part_index, i as u16);
                assert!(contact.pressed && contact.width > 0.);
                assert!(
                    contact.x >= key.geometry.rect.x
                        && contact.x + contact.width <= key.geometry.rect.right()
                );
            }
            assert!(
                scene
                    .contacts
                    .windows(2)
                    .all(|p| p[0].x + p[0].width <= p[1].x + 0.001)
            );
        }
        Ok(())
    }

    #[test]
    fn pedal_tail_keeps_its_lane_without_extending_the_physical_string() -> Result<(), SceneError> {
        let mut released = note(60, 0);
        released.style.marker = Some(Marker::Diamond);
        released.style.color = Some(msk_core::Oklch::new(0.7, 0.12, 225.));
        released.velocity_norm = 0.5;
        let mut held = note(60, 1);
        held.style.color = released.style.color;
        held.style.marker = Some(Marker::Square);
        held.end_us = Some(3_000_000);
        let mut controls = StringControls::default();
        for (us, cc, v) in [(0, 64, 127), (600_000, 11, 40), (1_500_000, 64, 0)] {
            controls.push(us, TimestampedMidiEvent::control_change(us, 0, cc, v, 1, 0));
        }
        for flow_mode in [FlowMode::Rising, FlowMode::Falling] {
            let cfg = VisualizerConfig {
                flow_mode,
                ..Default::default()
            };
            let scene = project(cfg.clone(), &[held, released], 1_400_000, &controls, 1.)?;
            assert_eq!(scene.contacts.len(), 2);
            let (tail, press) = (scene.contacts[0], scene.contacts[1]);
            assert_eq!((tail.pressed, tail.marker), (false, Marker::Diamond));
            assert_eq!((press.pressed, press.marker), (true, Marker::Square));
            assert!(tail.power > 0. && tail.power < press.power);
            assert!((tail.x + tail.width - press.x).abs() < 0.001);
            let key = scene.keys[usize::from(60 - PIANO_MIN_PITCH)];
            assert!(key.pressed);
            for bar in &scene.note_bars {
                let part = if bar.trace.is_some_and(|t| t.part_index == 0) {
                    tail
                } else {
                    press
                };
                assert_eq!((bar.rect.x, bar.rect.width), (part.x, part.width));
                assert_eq!(bar.fill_rgba, part.color);
                assert_eq!(bar.trace.map(|t| t.marker), Some(part.marker));
            }
            if flow_mode == FlowMode::Rising {
                assert_eq!(scene.note_bars.len(), 2);
                assert!(
                    scene
                        .note_bars
                        .iter()
                        .any(|b| b.trace.is_some_and(|t| t.part_index == 0 && t.release)
                            && b.rect.bottom() < scene.viewport.keyboard_top_y())
                );
            } else {
                assert_eq!(scene.note_bars.len(), 1);
                assert_eq!(scene.note_bars[0].trace.map(|t| t.part_index), Some(1));
            }
            let faded = project(cfg, &[released, held], 2_600_000, &controls, 1.)?;
            assert_eq!(faded.contacts.len(), 1);
            assert_eq!(faded.contacts[0].part_index, 1);
        }
        Ok(())
    }

    #[test]
    fn a_string_keeps_its_width_when_the_other_hand_takes_the_key() -> Result<(), SceneError> {
        let hand = |part, start_us, end_us| {
            let mut note = note(67, 0);
            (note.part_index, note.start_us, note.end_us) = (part, start_us, Some(end_us));
            note
        };
        // The pedal carries the first note on while the left hand strikes the
        // key. At the end, both hands hold it for a while.
        let notes = [
            hand(0, 1_000_000, 1_980_000),
            hand(1, 2_030_000, 3_000_000),
            hand(0, 2_700_000, 3_400_000),
        ];
        let mut controls = StringControls::default();
        controls.push(0, TimestampedMidiEvent::control_change(0, 0, 64, 127, 0, 0));
        for flow_mode in [FlowMode::Rising, FlowMode::Falling] {
            let config = VisualizerConfig {
                flow_mode,
                ..Default::default()
            };
            let mut looks = [None; 3];
            for time in (0..8_000_000).step_by(20_000) {
                let scene = project(config.clone(), &notes, time, &controls, 1.)?;
                for bar in &scene.note_bars {
                    let index = notes.iter().position(|n| n.start_us == bar.start_us);
                    let radius = bar.trace.map(|t| t.radius);
                    let look = (bar.rect.x, bar.rect.width, radius);
                    if let Some(first) = index.and_then(|index| looks.get_mut(index)) {
                        assert_eq!(*first.get_or_insert(look), look, "{flow_mode:?} {time}");
                    }
                }
            }
            let widths = looks.map(|look| look.map_or(0., |look| look.1));
            assert_eq!(widths[0], widths[1]);
            assert_eq!(widths[2], widths[0] * 0.5);
        }
        Ok(())
    }

    #[test]
    fn live_playing_never_moves_the_song_and_stands_beside_it() -> Result<(), SceneError> {
        let viewport = Viewport::new(1360., 600., 0.2)?;
        let song = note(60, 0);
        let alone = project(
            VisualizerConfig::default(),
            &[song],
            700_000,
            &StringControls::default(),
            1.,
        )?;
        let full = alone.note_bars[0].rect.width;
        // Struck a little early, late and long after the note of the song.
        for (start_us, share) in [(60_000, 0.5), (150_000, 0.5), (1_150_000, 1.)] {
            let mut live = note(60, 0);
            (live.start_us, live.end_us) = (start_us, Some(start_us + 300_000));
            for flow_mode in [FlowMode::Rising, FlowMode::Falling] {
                let config = VisualizerConfig {
                    flow_mode,
                    ..Default::default()
                };
                let projector = VisualizerProjector::new(viewport, config)?;
                let mut scene = VisualizerScene::with_capacity(viewport, 4);
                for time in (0..3_000_000).step_by(20_000) {
                    let played = (time >= live.start_us).then_some(live);
                    let timing = StringTiming::default();
                    projector.project_with_controls(
                        [song],
                        Some(time),
                        played,
                        time,
                        0.,
                        timing,
                        &mut scene,
                    );
                    for bar in &scene.note_bars {
                        let own = bar.trace.is_some_and(|t| t.live);
                        let expected = if own { full * share } else { full };
                        assert_eq!(bar.rect.width, expected, "{flow_mode:?} {start_us} {time}");
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn repeated_strikes_share_a_contact_and_unrelated_intervals_keep_their_width()
    -> Result<(), SceneError> {
        let controls = StringControls::default();
        let cfg = VisualizerConfig::default();
        let mut repeat = note(60, 0);
        repeat.start_us = 1_110_000;
        repeat.end_us = Some(2_000_000);
        repeat.velocity_norm = 0.05;
        let onset = project(
            cfg.clone(),
            &[repeat, note(60, 0)],
            repeat.start_us,
            &controls,
            1.,
        )?;
        assert_eq!(onset.note_bars.len(), 1);
        assert_eq!(onset.contacts.len(), 1);
        assert!(onset.contacts[0].pressed);
        let mut later = note(60, 1);
        later.start_us = 1_900_000;
        later.end_us = Some(2_500_000);
        let separate = project(cfg, &[later, note(60, 0)], 2_200_000, &controls, 1.)?;
        assert_eq!(separate.note_bars.len(), 2);
        assert_eq!(separate.contacts.len(), 1);
        assert!(
            separate
                .note_bars
                .iter()
                .all(|bar| bar.rect.width == onset.contacts[0].width)
        );
        Ok(())
    }

    #[test]
    fn removing_an_input_resets_only_expression_it_still_owns() {
        let mut tracker = LiveNoteStateTracker::new();
        let mut queue = crate::LiveVisualDelayQueue::with_capacity(16);
        for (port, value) in [(0, 22), (1, 48), (2, 75)] {
            tracker.apply_event(TimestampedMidiEvent::control_change(
                100, 0, 11, value, port, 0,
            ));
        }
        queue.discard_port(1, 200, &mut tracker);
        tracker.prune_before(250);
        assert_eq!(tracker.controls().at(0, 250).expression, 75);
        queue.discard_port(2, 300, &mut tracker);
        assert_eq!(tracker.controls().at(0, 300).expression, 127);
        assert_eq!(tracker.computer_controls().at(0, 300).expression, 22);
        queue.discard_port(0, 400, &mut tracker);
        assert_eq!(tracker.computer_controls().at(0, 400).expression, 127);
    }

    #[test]
    fn live_projection_reads_history_at_each_cursor() -> Result<(), SceneError> {
        let mut tracker = LiveNoteStateTracker::new();
        tracker.apply_event(TimestampedMidiEvent::note_on(100_000, 0, 60, 80, 1, 0));
        for (ch, cc, value, port) in [(0, 64, 120, 1), (0, 11, 55, 1), (7, 64, 44, 0)] {
            tracker.apply_event(TimestampedMidiEvent::control_change(
                200_000, ch, cc, value, port, 0,
            ));
        }
        tracker.apply_event(TimestampedMidiEvent::note_off(900_000, 0, 60, 0, 1, 0));
        tracker.apply_event(TimestampedMidiEvent::control_change(
            950_000, 0, 121, 0, 1, 0,
        ));
        let viewport = Viewport::new(1360., 600., 0.2)?;
        let projector = VisualizerProjector::new(viewport, VisualizerConfig::default())?;
        let mut scene = VisualizerScene::with_capacity(viewport, 1);
        for (time, released, pedal, expression) in
            [(1_000_000, true, 44, 127), (800_000, false, 120, 55)]
        {
            assert_eq!(tracker.visible_sustain_at(1, time), pedal);
            assert_eq!(tracker.visible_sustain_at(0, time), 44);
            assert_eq!(tracker.controls().at(0, time).expression, expression);
            projector.project_with_controls(
                [],
                None,
                tracker.spans().iter().copied().map(ProjectableNote::from),
                time,
                0.,
                StringTiming {
                    song: None,
                    live: Some(tracker.controls()),
                    computer: Some(tracker.computer_controls()),
                    speed: 1.,
                },
                &mut scene,
            );
            assert_eq!(
                scene.keys[usize::from(60 - PIANO_MIN_PITCH)].pressed,
                !released
            );
            assert!(
                scene.note_bars[0]
                    .trace
                    .is_some_and(|trace| trace.release == released)
            );
        }
        Ok(())
    }

    #[test]
    fn live_controller_pruning_keeps_current_values_and_reset_clears_them() {
        let mut tracker = LiveNoteStateTracker::new();
        for (us, ch, cc, v) in [
            (100, 0, 64, 127),
            (200, 1, 64, 60),
            (300, 0, 11, 50),
            (400, 1, 64, 0),
        ] {
            tracker.apply_event(TimestampedMidiEvent::control_change(us, ch, cc, v, 0, 0));
        }
        tracker.prune_before(450);
        assert_eq!(tracker.sustain_cc64(), 127);
        let state = tracker.computer_controls().at(0, 500);
        assert_eq!(state.expression, 50);
        assert_eq!(state.lifted_us, 400.);
        tracker.clear();
        assert_eq!(tracker.sustain_cc64(), 0);
        assert_eq!(tracker.computer_controls().at(0, 500).expression, 127);
    }

    #[test]
    fn song_pedal_cannot_hold_live_notes_and_tails_fade_at_the_limit() -> Result<(), SceneError> {
        let mut song = StringControls::default();
        song.push(0, TimestampedMidiEvent::control_change(0, 0, 64, 127, 0, 0));
        let live = StringControls::default();
        let timing = StringTiming {
            song: Some(&song),
            live: Some(&live),
            computer: None,
            speed: 1.,
        };
        let viewport = Viewport::new(1360., 600., 0.2)?;
        let projector = VisualizerProjector::new(viewport, VisualizerConfig::default())?;
        let mut scene = VisualizerScene::with_capacity(viewport, 4);
        for time in [2_000_000, 4_100_000] {
            projector.project_with_controls(
                [note(60, 0)],
                Some(time),
                [note(62, 0)],
                time,
                1.,
                timing,
                &mut scene,
            );
            let c4 = usize::from(60 - PIANO_MIN_PITCH);
            assert_eq!(scene.keys[c4].resonance.a > 0., time < 4_100_000);
            assert_eq!(scene.keys[c4 + 2].resonance.a, 0.);
            assert!(!scene.keys[c4].pressed);
        }
        Ok(())
    }

    #[test]
    fn dynamics_use_real_elapsed_time_and_expression_is_channel_local() {
        let mut controls = StringControls::default();
        controls.push(
            500_000,
            TimestampedMidiEvent::control_change(500_000, 0, 11, 32, 0, 0),
        );
        let env = |p, ch, response, speed| {
            Envelope::new(note(p, ch), response, Some(&controls), speed, 0., 0.9)
        };
        let piano = env(60, 1, Response::Piano, 1.);
        assert!(piano.held(900_000) > env(84, 1, Response::Piano, 1.).held(900_000));
        assert_eq!(
            piano.held(500_000),
            env(60, 1, Response::Piano, 2.).held(900_000)
        );
        let organ = env(60, 1, Response::Organ, 1.);
        assert_eq!(organ.held(100_000), organ.held(900_000));
        assert!(env(60, 0, Response::Organ, 1.).held(900_000) < organ.held(900_000) * 0.3);
        let strings = env(60, 1, Response::Strings, 1.);
        assert!(strings.held(100_000) < strings.held(900_000));
        assert!(env(60, 1, Response::Bass, 1.).held(900_000) < piano.held(900_000));
    }
}
