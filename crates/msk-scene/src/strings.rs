//! Light strings. All times are on the source timeline, independent of frame rate.
use crate::{ColoringMode, FlowMode, ProjectableNote, ProjectedNoteBar};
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
    }

    /// Retain the value and accumulated pedal time at the left edge of the live window.
    pub(crate) fn prune(&mut self, cutoff: u64) {
        for lane in &mut self.channels {
            while lane.get(1).is_some_and(|p| p.us <= cutoff) {
                lane.pop_front();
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

    fn expression(&self, ch: usize, us: u64) -> f32 {
        if self.has_expression[ch] {
            f32::from(self.at(ch, us).expression) / 127.
        } else {
            1.
        }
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
    /// Song microseconds per real microsecond.
    pub speed: f64,
}

impl Default for StringTiming<'_> {
    fn default() -> Self {
        Self {
            song: None,
            live: None,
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

/// Fixed-size samples from top to bottom of the clipped strand.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StringTrace {
    /// Amplitude samples along the visible segment, in screen order.
    pub levels: [f32; 9],
    /// Index of the last valid sample.
    pub segments: usize,
    /// Time direction, including live notes in falling mode.
    pub rising: bool,
    /// Only draw the onset point if it is actually in view.
    pub strike: bool,
    /// Only draw a release ring at an actual visible physical note-off.
    pub release: bool,
    /// Source channel within the track.
    pub channel: u8,
    /// Distinguish overlapping live and file parts even on the same channel.
    pub live: bool,
    /// Both ends use the same part silhouette.
    pub marker: Marker,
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
                        ((ctrl.at(ch, now).lifted_us - ctrl.at(ch, end).lifted_us)
                            / self.us_per_second) as f32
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

    pub fn trace(
        &self,
        flow: FlowMode,
        coloring: ColoringMode,
        live: bool,
        now: u64,
        span: u64,
        height: f32,
    ) -> StringTrace {
        let rising = flow == FlowMode::Rising;
        let (lo, hi) = if rising {
            (now.saturating_sub(span), now)
        } else {
            (now, now.saturating_add(span))
        };
        let start = self.note.start_us.max(lo);
        let end = self.note.end_us.unwrap_or(hi).min(hi).max(start);
        let mut levels = [0.; 9];
        let segments = ((height / 18.).ceil() as usize).clamp(1, levels.len() - 1);
        for (i, level) in levels.iter_mut().enumerate().take(segments + 1) {
            let step = ((end - start) as f64 * i as f64 / segments as f64).round() as u64;
            *level = self.held(if rising { start + step } else { end - step });
        }
        let index = coloring.palette_index(
            self.note.part_index,
            self.note.track_index,
            self.note.channel,
        );
        let marker = self.note.style.marker_at(index);
        StringTrace {
            marker,
            levels,
            segments,
            rising,
            strike: self.note.start_us >= lo && self.note.start_us <= hi,
            release: self.note.end_us.is_some_and(|e| e >= lo && e <= hi),
            channel: self.note.channel,
            live,
        }
    }
}

/// Partition only connected, overlapping intervals. Consecutive strikes on a
/// single part keep their full lane. Sorting in place keeps dense chords bounded.
pub(crate) fn separate_parts(bars: &mut [ProjectedNoteBar]) {
    fn part(b: &ProjectedNoteBar) -> (bool, u16, u8) {
        b.trace.map_or((false, b.track_index, 0), |t| {
            (t.live, b.track_index, t.channel)
        })
    }
    // Most frames have no competing parts on any one pitch.
    let mut seen = [None; 128];
    if !bars.iter().any(|b| {
        let id = part(b);
        seen[b.pitch as usize]
            .replace(id)
            .is_some_and(|other| other != id)
    }) {
        return;
    }
    bars.sort_unstable_by(|a, b| {
        a.pitch
            .cmp(&b.pitch)
            .then_with(|| a.rect.y.total_cmp(&b.rect.y))
    });
    let mut start = 0;
    while start < bars.len() {
        let mut bottom = bars[start].rect.bottom();
        let mut end = start + 1;
        while end < bars.len()
            && bars[end].pitch == bars[start].pitch
            && bars[end].rect.y < bottom - 0.01
        {
            bottom = bottom.max(bars[end].rect.bottom());
            end += 1;
        }
        if end > start + 1 {
            let group = &mut bars[start..end];
            group.sort_unstable_by_key(part);
            let count = group.chunk_by(|a, b| part(a) == part(b)).count();
            for (lane, notes) in group.chunk_by_mut(|a, b| part(a) == part(b)).enumerate() {
                for note in notes {
                    note.rect.width /= count as f32;
                    note.rect.x += note.rect.width * lane as f32;
                }
            }
        }
        start = end;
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
            part_index: 0,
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
            && r.levels[0] > r.levels[r.segments]));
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
            && t.levels[0] < t.levels[t.segments]));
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
        let notes = [upper, note(60, 1), note(60, 0)];
        let controls = StringControls::default();
        let single = project(cfg.clone(), &notes[..1], 700_000, &controls, 1.)?;
        let split = project(cfg.clone(), &notes, 700_000, &controls, 1.)?;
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
                .all(|b| b.trace.is_none() && b.rect == rect)
        );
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
        let state = tracker.controls().at(0, 500);
        assert_eq!(state.expression, 50);
        assert_eq!(state.lifted_us, 400.);
        tracker.clear();
        assert_eq!(tracker.sustain_cc64(), 0);
        assert_eq!(tracker.controls().at(0, 500).expression, 127);
    }

    #[test]
    fn song_pedal_cannot_hold_live_notes_and_tails_fade_at_the_limit() -> Result<(), SceneError> {
        let mut song = StringControls::default();
        song.push(0, TimestampedMidiEvent::control_change(0, 0, 64, 127, 0, 0));
        let live = StringControls::default();
        let timing = StringTiming {
            song: Some(&song),
            live: Some(&live),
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
