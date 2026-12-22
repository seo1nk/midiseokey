//! The open song as numbered pictures. A picture depends only on its number,
//! the song and the display settings: not on a clock, a window or the order in
//! which the pictures are drawn.
use super::*;
use crate::display_preferences::Names;
use crate::offscreen::{Picture, VideoSize};
use crate::visualizer::{WindowProjection, paint_names, paint_scene};
use msk_core::ColorTheme;
use msk_scene::Viewport;

/// Pictures per second.
pub const VIDEO_FPS: u32 = 60;

/// The glow of the pedal counts as gone below this.
const PEDAL_GONE: f32 = 0.005;

/// A song with its Parts and display settings as they were when it was made.
/// Later changes on screen do not reach it.
pub struct Video {
    song: IndexedSong,
    config: VisualizerConfig,
    names: Names,
    sample_rate: u32,
    /// Glow of the pedal in each picture. Following it in order, once, makes
    /// every picture the same however often it is drawn.
    pedals: Vec<f32>,
    notes: Vec<ProjectableNote>,
    projection: Option<WindowProjection>,
    picture: Picture,
}

impl Video {
    /// Reads a MIDI file and shows it with the default settings.
    pub fn open(
        path: &std::path::Path,
        size: VideoSize,
        sample_rate: u32,
    ) -> Result<Self, UiError> {
        let song = IndexedSong::open(path)?;
        Ok(Self::new(
            song,
            VisualizerConfig::default(),
            Names::default(),
            size,
            sample_rate,
        ))
    }

    pub(super) fn new(
        song: IndexedSong,
        mut config: VisualizerConfig,
        names: Names,
        size: VideoSize,
        sample_rate: u32,
    ) -> Self {
        // A video has nothing behind it to show through.
        if config.background_mode == BackgroundMode::Transparent {
            config.background_mode = BackgroundMode::Dark;
        }
        let sample_rate = sample_rate.max(1);
        Self {
            pedals: pedals(&song, &config, sample_rate),
            song,
            config,
            names,
            sample_rate,
            notes: Vec::new(),
            projection: None,
            picture: Picture::new(size),
        }
    }

    /// Pictures until the last note has left the screen and the glow of the
    /// pedal is gone. The sound may ring longer.
    #[must_use]
    pub fn frames(&self) -> u64 {
        self.pedals.len() as u64
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn size(&self) -> VideoSize {
        self.picture.size()
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// First sample of the sound that belongs to picture `frame`.
    #[must_use]
    pub fn sample(&self, frame: u64) -> u64 {
        sample_at(frame, self.sample_rate)
    }

    /// Prepares one picture. Numbers from [`Self::frames`] on show the empty
    /// keyboard, for sound that rings longer than the notes are seen.
    pub fn picture(&mut self, frame: u64) -> Result<&Picture, UiError> {
        let time = time_at(frame, self.sample_rate);
        self.notes.clear();
        timeline::notes_around(&self.song, &self.config, time, 1., &mut self.notes);
        let (width, height) = VideoSize::LAYOUT;
        let view = VisualFrame {
            config: &self.config,
            song_notes: &self.notes,
            song_time: Some(time),
            visible_channels: 0,
            live_styles: &[],
            live_notes: &[],
            live_time: 0,
            pedal: usize::try_from(frame)
                .ok()
                .and_then(|n| self.pedals.get(n))
                .copied()
                .unwrap_or(0.),
            timing: msk_scene::StringTiming {
                song: Some(&self.song.controls),
                live: None,
                computer: None,
                speed: 1.,
            },
        };
        WindowProjection::update(
            &mut self.projection,
            Viewport::new(width, height, DEFAULT_KEYBOARD_HEIGHT_RATIO)?,
            view,
        )?;
        self.picture.clear();
        if let Some(projection) = &mut self.projection {
            paint_scene(
                self.picture.bounds(),
                &projection.scene,
                ColorTheme::from_id(self.config.theme_id).key_border,
                &mut self.picture,
            );
            paint_names(
                self.picture.bounds(),
                &mut projection.scene,
                self.names,
                &mut self.picture,
            );
        }
        Ok(&self.picture)
    }
}

/// Rounding each picture on its own never lets an error add up.
fn sample_at(frame: u64, rate: u32) -> u64 {
    let fps = u64::from(VIDEO_FPS);
    (2 * frame * u64::from(rate) + fps) / (2 * fps)
}

fn time_at(frame: u64, rate: u32) -> u64 {
    let rate = u64::from(rate);
    (sample_at(frame, rate as u32) * 1_000_000 + rate / 2) / rate
}

fn pedals(song: &IndexedSong, config: &VisualizerConfig, rate: u32) -> Vec<f32> {
    let smf = &song.playback.smf;
    let last = smf
        .notes
        .iter()
        .filter(|note| {
            smf.parts
                .part_index(note.track_index, note.channel)
                .is_some_and(|part| song.visible_parts[part])
        })
        .map(|note| note.end_us)
        .max()
        .unwrap_or(0);
    let leaving = match config.flow_mode {
        FlowMode::Rising => timeline::span_us(config),
        FlowMode::Falling => 0,
    };
    let end = smf
        .duration_us
        .max(last.saturating_add(leaving.max(timeline::tail_us(config))));
    let mut smoother = PedalSmoother::default();
    let mut pedals = Vec::new();
    for frame in 0.. {
        let time = time_at(frame, rate);
        // As in playback, the end of the song releases the pedal.
        let cc64 = if time < smf.duration_us {
            song.playback
                .chase_index
                .sustain_for_channels(time, song.visible_channels)
        } else {
            0
        };
        if frame == 0 {
            smoother.snap_to(f32::from(cc64) / 127.);
        } else {
            smoother.update_cc64(cc64, 1. / VIDEO_FPS as f32);
        }
        pedals.push(smoother.value());
        if time >= end && smoother.value() < PEDAL_GONE {
            break;
        }
    }
    pedals
}

#[cfg(test)]
mod tests;
