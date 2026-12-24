//! Resolution-independent Falling & Rising visualizer projection engine.
//!
//! Produces a pure [`VisualizerScene`] snapshot from either SMF [`SmfNoteSpan`] slices or live
//! [`LiveNoteSpan`] slices, strictly honoring:
//! - Physical key press duration only (`CC64` sustain pedal never stretches note bars)
//! - Unified `Falling` (lookahead) and `Rising` (zero-lookahead) flow projection
//! - Three background modes: `Dark` (Oklch ambient shift), `Transparent` (premultiplied alpha
//!   with horizon glow band `[y_key - 88px, y_key]`), and `ChromaKey` (spill-suppressed opaque
//!   bars with outer glow disabled to eliminate OBS green/blue fringing)

use crate::chord::{Chord, Strokes};
use crate::delay_queue::LiveNoteSpan;
use crate::error::SceneError;
use crate::keyboard::{KeyGeometry, KeyboardLayout, Rect};
use crate::strings::{
    EDGE, Envelope, Lane, NoteStyle, PartContact, Response, StringTiming, StringTrace, TAIL_US,
    separate_parts, set_apart,
};
use msk_core::{
    ColorTheme, ColorThemeId, PIANO_KEY_COUNT, PIANO_MAX_PITCH, PIANO_MIN_PITCH, Rgba, SmfNoteSpan,
    VelocityCurvePair,
};
use serde::{Deserialize, Serialize};

/// Default visible time window in seconds (`2.4s`).
pub const DEFAULT_TIME_SPAN_SEC: f32 = 2.4;
/// Default Transparent-mode horizon glow band height in pixels (architecture §7.2).
pub const DEFAULT_HORIZON_GLOW_HEIGHT_PX: f32 = 88.0;

/// Note flow direction mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum FlowMode {
    /// Notes rise upward from the top of the keyboard at `t = now` (no lookahead; matches live ViewOnly).
    #[default]
    Rising,
    /// Future notes fall downward from the top of the viewport and hit the keyboard at `t = now`.
    Falling,
}

/// Note coloring strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ColoringMode {
    /// Continuous Oklch gradient driven by Visual Velocity Curve.
    #[default]
    Velocity,
    /// Per-track palette with velocity-modulated lightness.
    Track,
    /// Per MIDI channel, including format-0 files and live controllers.
    Channel,
    /// Performing track or channel, skipping conductor and control-only tracks.
    Part,
}

impl ColoringMode {
    /// Palette position used by the automatic color and marker, or a velocity gradient.
    #[must_use]
    pub fn palette_index(self, part: u16, track: u16, channel: u8) -> Option<u16> {
        match self {
            Self::Velocity => None,
            Self::Part => Some(part),
            Self::Track => Some(track),
            Self::Channel => Some(u16::from(channel)),
        }
    }
}

/// Background rendering and OBS capture compositing mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum BackgroundMode {
    /// Opaque dark gradient with subtle Oklch ambient pedal shift (`ΔL <= 0.035`).
    #[default]
    Dark,
    /// OBS alpha-transparent overlay (upper region `(0,0,0,0)` + horizon glow behind keyboard).
    Transparent,
    /// Solid chroma-key fallback with spill-suppression (no translucent outer glow bleed).
    ChromaKey {
        /// Solid key background RGB color (e.g., `[0, 255, 0]` for green screen).
        key_rgb: [u8; 3],
    },
}

impl BackgroundMode {
    /// Standard chroma-key green (`#00FF00`).
    #[inline]
    #[must_use]
    pub const fn chroma_green() -> Self {
        Self::ChromaKey {
            key_rgb: [0x00, 0xFF, 0x00],
        }
    }

    /// Standard chroma-key blue (`#0000FF`).
    #[inline]
    #[must_use]
    pub const fn chroma_blue() -> Self {
        Self::ChromaKey {
            key_rgb: [0x00, 0x00, 0xFF],
        }
    }

    /// Standard chroma-key magenta (`#FF00FF`).
    #[inline]
    #[must_use]
    pub const fn chroma_magenta() -> Self {
        Self::ChromaKey {
            key_rgb: [0xFF, 0x00, 0xFF],
        }
    }
}

/// Viewport dimensions and keyboard height proportion.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Viewport {
    /// Total render surface width in pixels (e.g., `1920.0`).
    pub width: f32,
    /// Total render surface height in pixels (e.g., `1080.0` or `360.0`).
    pub height: f32,
    /// Fraction of viewport height occupied by the 88-key keyboard (e.g., `0.18`).
    pub keyboard_height_ratio: f32,
}

impl Viewport {
    /// Creates a validated viewport specification.
    pub fn new(width: f32, height: f32, keyboard_height_ratio: f32) -> Result<Self, SceneError> {
        if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
            return Err(SceneError::InvalidViewport { width, height });
        }
        if !keyboard_height_ratio.is_finite() || !(0.05..=0.80).contains(&keyboard_height_ratio) {
            return Err(SceneError::InvalidKeyboardHeightRatio {
                ratio: keyboard_height_ratio,
            });
        }
        Ok(Self {
            width,
            height,
            keyboard_height_ratio,
        })
    }

    /// Computes keyboard height in pixels.
    #[inline]
    #[must_use]
    pub fn keyboard_height_px(self) -> f32 {
        self.height * self.keyboard_height_ratio
    }

    /// Computes Y coordinate of the keyboard top edge (`playfield_height`).
    #[inline]
    #[must_use]
    pub fn keyboard_top_y(self) -> f32 {
        self.height - self.keyboard_height_px()
    }
}

/// Configuration driving [`VisualizerProjector`].
#[derive(Debug, Clone, PartialEq)]
pub struct VisualizerConfig {
    /// `Falling` or `Rising` note flow mode.
    pub flow_mode: FlowMode,
    /// Light strings or original full-width bars.
    pub note_style: NoteStyle,
    /// Visual response for each of the 16 MIDI channels.
    pub responses: [Response; 16],
    /// Visible vertical time span in seconds (default `2.4s`).
    pub time_span_sec: f32,
    /// Color by velocity, track or MIDI channel.
    pub coloring_mode: ColoringMode,
    /// Active preset color theme.
    pub theme_id: ColorThemeId,
    /// Background & compositing mode (`Dark`, `Transparent`, or `ChromaKey`).
    pub background_mode: BackgroundMode,
    /// Audio/Visual velocity curves (visual curve shapes color & glow response).
    pub velocity_curves: VelocityCurvePair,
    /// Height in pixels of the Transparent-mode horizon glow strip behind the keyboard.
    pub horizon_glow_height_px: f32,
}

impl Default for VisualizerConfig {
    fn default() -> Self {
        Self {
            flow_mode: FlowMode::Rising,
            note_style: NoteStyle::default(),
            responses: [Response::Piano; 16],
            time_span_sec: DEFAULT_TIME_SPAN_SEC,
            coloring_mode: ColoringMode::Velocity,
            theme_id: ColorThemeId::ObsidianGold,
            background_mode: BackgroundMode::Dark,
            velocity_curves: VelocityCurvePair::default(),
            horizon_glow_height_px: DEFAULT_HORIZON_GLOW_HEIGHT_PX,
        }
    }
}

/// Independent overrides for one display part.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct PartStyle {
    /// Base color before velocity modulation.
    pub color: Option<msk_core::Oklch>,
    /// Strike shape for light strings.
    pub marker: Option<crate::strings::Marker>,
}

impl PartStyle {
    /// Resolve the manual color or the current automatic display mode.
    #[must_use]
    pub fn color_at(
        self,
        theme: &ColorTheme,
        index: Option<u16>,
        velocity: f32,
    ) -> msk_core::Oklch {
        match (self.color, index) {
            (Some(mut color), _) => {
                // Leave headroom for both soft and loud strikes, even for black or white.
                color.l = color.l.clamp(0.46, 0.82);
                color.for_note_velocity(velocity)
            }
            (None, Some(i)) => theme.note_oklch_for_track(i, velocity),
            (None, None) => theme.note_oklch_for_velocity(velocity),
        }
    }

    /// Resolve the manual marker independently of the color.
    #[must_use]
    pub fn marker_at(self, index: Option<u16>) -> crate::strings::Marker {
        self.marker
            .unwrap_or_else(|| crate::strings::Marker::for_part(index.unwrap_or(0)))
    }
}

/// Unified note span accepted by [`VisualizerProjector`] (either SMF or live input).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProjectableNote {
    /// Physical Note On timestamp in microseconds.
    pub start_us: u64,
    /// Physical Note Off timestamp (`None` only for an actively held live key).
    pub end_us: Option<u64>,
    /// SMF track index (`0` for live input).
    pub track_index: u16,
    /// Display part in this song, independent of the original track number.
    pub part_index: u16,
    /// Computer keyboard, independent of routed live MIDI even on channel one.
    pub computer: bool,
    /// Display overrides for this part.
    pub style: PartStyle,
    /// MIDI channel (`0..=15`).
    pub channel: u8,
    /// MIDI pitch (`0..=127`).
    pub pitch: u8,
    /// Normalized 14-bit velocity (`0.0..=1.0`).
    pub velocity_norm: f32,
}

impl From<SmfNoteSpan> for ProjectableNote {
    #[inline]
    fn from(s: SmfNoteSpan) -> Self {
        Self {
            start_us: s.start_us,
            end_us: Some(s.end_us),
            track_index: s.track_index,
            style: PartStyle::default(),
            part_index: s.track_index,
            computer: false,
            channel: s.channel,
            pitch: s.pitch,
            velocity_norm: s.velocity_norm,
        }
    }
}

impl From<LiveNoteSpan> for ProjectableNote {
    #[inline]
    fn from(s: LiveNoteSpan) -> Self {
        Self {
            start_us: s.start_us,
            end_us: s.end_us,
            track_index: 0,
            style: PartStyle::default(),
            part_index: u16::from(s.channel),
            computer: s.port_id == 0,
            channel: s.channel,
            pitch: s.pitch,
            velocity_norm: s.velocity_norm,
        }
    }
}

/// Ambient glow strip rendered behind the keyboard horizon in Transparent mode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HorizonGlowBand {
    /// Bounding rectangle `[0, y_key - height] .. [width, y_key]`.
    pub rect: Rect,
    /// Premultiplied RGBA color at the bottom edge (`y = y_key`, alpha `0.26 * pedal_smoothed`).
    pub bottom_rgba_premul: Rgba,
    /// Premultiplied RGBA color at the top edge (`y = y_key - height`, always transparent `(0,0,0,0)`).
    pub top_rgba_premul: Rgba,
}

/// Projected background visual instructions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BackgroundVisual {
    /// Opaque vertical dark gradient shifted in Oklch space by smoothed sustain pedal.
    DarkGradient {
        /// Top edge sRGB color.
        top_rgba: Rgba,
        /// Bottom edge sRGB color.
        bottom_rgba: Rgba,
    },
    /// OBS alpha-transparent canvas (`clear = (0,0,0,0)`) with localized horizon pedal glow.
    Transparent {
        /// Always `(0, 0, 0, 0)` so upper playfield stays 100% transparent.
        upper_clear_rgba: Rgba,
        /// Localized ambient glow strip directly above the keyboard horizon.
        horizon_glow: HorizonGlowBand,
    },
    /// Solid chroma-key backdrop with spill-suppression enabled on all foreground bars/keys.
    ChromaKeySolid {
        /// Exact opaque chroma-key fill color.
        key_rgba: Rgba,
        /// Always `true`: signals renderer to suppress semi-transparent edge blending.
        spill_suppressed: bool,
    },
}

/// Single projected note bar ready for GPU batch rendering (`gpui` / Metal / D3D11).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProjectedNoteBar {
    /// Clipped bar rectangle within `[0, viewport_width] × [0, keyboard_top_y]`.
    pub rect: Rect,
    /// Rounded corner radius in pixels.
    pub corner_radius_px: f32,
    /// MIDI pitch (`21..=108`).
    pub pitch: u8,
    /// Whether this note belongs to a black key.
    pub is_black_key: bool,
    /// Source track index.
    pub track_index: u16,
    /// Mapped visual velocity intensity in `[0.0, 1.0]`.
    pub visual_velocity: f32,
    /// Primary opaque bar fill color.
    pub fill_rgba: Rgba,
    /// Subtle inner highlight color (replaces outer glow in ChromaKey spill-suppression mode).
    pub inner_highlight_rgba: Rgba,
    /// Analytical outer glow color (`alpha == 0.0` in ChromaKey mode to avoid spill).
    pub outer_glow_rgba: Rgba,
    /// Analytical outer glow blur radius in pixels (`0.0` in ChromaKey mode).
    pub outer_glow_radius_px: f32,
    /// `true` if this note is actively depressed at `visual_time_us`.
    pub is_active_hit: bool,
    /// Time of the strike on the clock of its source.
    pub start_us: u64,
    /// Moves away from the keyboard instead of toward it.
    pub rising: bool,
    /// Place of the strike on the endless roll, in display points.
    pub place: f64,
    /// How far the roll has moved, in display points.
    pub scroll: f64,
    /// Envelope and endpoint markers, absent for classic bars.
    pub trace: Option<StringTrace>,
}

/// Left edge and width of the lane above a key.
fn lane_on(key: &KeyGeometry) -> (f32, f32) {
    let inset = if key.is_black {
        (key.rect.width * 0.04).min(1.0)
    } else {
        (key.rect.width * 0.06).min(1.5)
    };
    (key.rect.x + inset, (key.rect.width - 2.0 * inset).max(1.0))
}

impl ProjectedNoteBar {
    /// Pixel row of the strike, for a keyboard edge at `keyboard` and pixels of
    /// `pixel` points. The roll moves by whole pixels, so that all notes step
    /// together and never shift against each other.
    #[must_use]
    pub fn strike_row(&self, keyboard: f32, pixel: f32) -> f32 {
        let rows = |points: f64| (points / f64::from(pixel)).round();
        (rows(f64::from(keyboard)) + rows(self.place) - rows(self.scroll)) as f32
    }
}

/// Single projected piano key state for rendering.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProjectedKey {
    /// Static geometry of this key.
    pub geometry: KeyGeometry,
    /// `true` while physically pressed at `visual_time_us`.
    pub pressed: bool,
    /// Peak visual velocity among notes currently pressing this key (`0.0` when idle).
    pub visual_velocity: f32,
    /// Final key fill color (idle color when unpressed, highlighted color when pressed).
    pub fill_rgba: Rgba,
    /// Outer key hit glow color (`alpha == 0.0` when unpressed or in ChromaKey spill-suppression mode).
    pub glow_rgba: Rgba,
    /// Current string or tail at the keyboard horizon, independent of physical key state.
    pub resonance: Rgba,
}

/// Complete resolution-independent frame scene ready for `gpui` or Phase 2 offscreen rendering.
#[derive(Debug, Clone, PartialEq)]
pub struct VisualizerScene {
    /// Target viewport dimensions.
    pub viewport: Viewport,
    /// Song or live visual timestamp rendered in this frame (microseconds).
    pub visual_time_us: u64,
    /// Smoothed sustain pedal intensity (`0.0..=1.0`).
    pub pedal_smoothed: f32,
    /// Background and ambient pedal rendering instructions.
    pub background: BackgroundVisual,
    /// Visible clipped note bars sorted with white-key bars before black-key bars.
    pub note_bars: Vec<ProjectedNoteBar>,
    /// Individual active strings and release lights at the keyboard edge.
    pub contacts: Vec<PartContact>,
    lanes: Vec<Lane>,
    strokes: Strokes,
    /// All 88 projected piano keys (`A0`..=`C8`).
    pub keys: Vec<ProjectedKey>,
    /// Whether ChromaKey spill suppression was active for this frame.
    pub spill_suppressed: bool,
}

impl VisualizerScene {
    /// Creates an empty reusable scene buffer to avoid per-frame allocations in 120–240fps loops.
    #[must_use]
    pub fn with_capacity(viewport: Viewport, bar_capacity: usize) -> Self {
        Self {
            viewport,
            visual_time_us: 0,
            pedal_smoothed: 0.0,
            background: BackgroundVisual::DarkGradient {
                top_rgba: Rgba::TRANSPARENT,
                bottom_rgba: Rgba::TRANSPARENT,
            },
            note_bars: Vec::with_capacity(bar_capacity),
            contacts: Vec::with_capacity(PIANO_KEY_COUNT),
            lanes: Vec::with_capacity(bar_capacity),
            strokes: Strokes::default(),
            keys: Vec::with_capacity(PIANO_KEY_COUNT),
            spill_suppressed: false,
        }
    }

    /// The chord that the visible parts play. Only read when it is shown.
    pub fn chord(&mut self) -> Option<Chord> {
        self.strokes.chord()
    }
}

/// General MIDI plays drums on channel 10. Their numbers are no pitches.
const DRUMS: u8 = 9;

/// Computes the exact SMF playback visual timestamp `t_vis` per `docs/architecture.md` §5.3:
///
/// `t_vis = t_generated + speed * ((t_present - t_callback_anchor) - (audio_latency + manual_offset))`
#[must_use]
pub fn compute_smf_visual_time_us(
    generated_timeline_us: u64,
    callback_anchor_us: u64,
    present_us: u64,
    playback_speed: f64,
    audio_latency_us: u64,
    manual_offset_us: i64,
) -> u64 {
    let elapsed_since_anchor = (present_us as i128) - (callback_anchor_us as i128);
    let total_latency = (audio_latency_us as i128) + i128::from(manual_offset_us);
    let delta_wall_us = (elapsed_since_anchor - total_latency) as f64;
    let adjusted = (generated_timeline_us as f64) + playback_speed * delta_wall_us;
    if adjusted <= 0.0 || !adjusted.is_finite() {
        0
    } else {
        adjusted.round() as u64
    }
}

/// Resolution-independent Falling & Rising visualizer scene projector.
#[derive(Debug, Clone)]
pub struct VisualizerProjector {
    viewport: Viewport,
    layout: KeyboardLayout,
    config: VisualizerConfig,
}

impl VisualizerProjector {
    /// Creates a new projector for `viewport` and `config`.
    pub fn new(viewport: Viewport, config: VisualizerConfig) -> Result<Self, SceneError> {
        if !config.time_span_sec.is_finite() || config.time_span_sec <= 0.0 {
            return Err(SceneError::InvalidTimeSpan {
                seconds: config.time_span_sec,
            });
        }
        let layout = KeyboardLayout::compute(
            viewport.width,
            viewport.keyboard_top_y(),
            viewport.keyboard_height_px(),
        )?;
        Ok(Self {
            viewport,
            layout,
            config,
        })
    }

    /// Updates the target viewport and recomputes 88-key geometry.
    pub fn set_viewport(&mut self, viewport: Viewport) -> Result<(), SceneError> {
        let layout = KeyboardLayout::compute(
            viewport.width,
            viewport.keyboard_top_y(),
            viewport.keyboard_height_px(),
        )?;
        self.viewport = viewport;
        self.layout = layout;
        Ok(())
    }

    /// Updates the visualizer configuration.
    pub fn set_config(&mut self, config: VisualizerConfig) -> Result<(), SceneError> {
        if !config.time_span_sec.is_finite() || config.time_span_sec <= 0.0 {
            return Err(SceneError::InvalidTimeSpan {
                seconds: config.time_span_sec,
            });
        }
        self.config = config;
        Ok(())
    }

    /// Returns the active [`KeyboardLayout`].
    #[inline]
    #[must_use]
    pub const fn layout(&self) -> &KeyboardLayout {
        &self.layout
    }

    /// Returns the active [`VisualizerConfig`].
    #[inline]
    #[must_use]
    pub const fn config(&self) -> &VisualizerConfig {
        &self.config
    }

    /// Projects SMF notes at `visual_time_us` into a newly allocated [`VisualizerScene`].
    #[must_use]
    pub fn project_smf(
        &self,
        notes: &[SmfNoteSpan],
        visual_time_us: u64,
        pedal_smoothed: f32,
    ) -> VisualizerScene {
        let mut scene = VisualizerScene::with_capacity(self.viewport, 128);
        self.project_smf_into(notes, visual_time_us, pedal_smoothed, &mut scene);
        scene
    }

    /// Projects SMF notes into an existing reusable [`VisualizerScene`].
    pub fn project_smf_into(
        &self,
        notes: &[SmfNoteSpan],
        visual_time_us: u64,
        pedal_smoothed: f32,
        out: &mut VisualizerScene,
    ) {
        self.project_iter_into(
            notes.iter().copied().map(ProjectableNote::from),
            visual_time_us,
            pedal_smoothed,
            out,
        );
    }

    /// Projects live delayed notes at `visual_time_us` into a newly allocated [`VisualizerScene`].
    #[must_use]
    pub fn project_live(
        &self,
        notes: &[LiveNoteSpan],
        visual_time_us: u64,
        pedal_smoothed: f32,
    ) -> VisualizerScene {
        let mut scene = VisualizerScene::with_capacity(self.viewport, 128);
        self.project_live_into(notes, visual_time_us, pedal_smoothed, &mut scene);
        scene
    }

    /// Projects live delayed notes into an existing reusable [`VisualizerScene`].
    pub fn project_live_into(
        &self,
        notes: &[LiveNoteSpan],
        visual_time_us: u64,
        pedal_smoothed: f32,
        out: &mut VisualizerScene,
    ) {
        self.project_layered_into(
            core::iter::empty(),
            None,
            notes.iter().copied().map(ProjectableNote::from),
            visual_time_us,
            pedal_smoothed,
            out,
        );
    }

    /// Core unified Falling / Rising projection over any iterator of [`ProjectableNote`].
    pub fn project_iter_into<I>(
        &self,
        notes: I,
        visual_time_us: u64,
        pedal_smoothed: f32,
        out: &mut VisualizerScene,
    ) where
        I: IntoIterator<Item = ProjectableNote>,
    {
        self.project_layered_into(
            notes,
            Some(visual_time_us),
            core::iter::empty(),
            visual_time_us,
            pedal_smoothed,
            out,
        );
    }

    /// Projects SMF playback and live input using independent clocks. A stopped
    /// transport (no song time) contributes neither bars nor key highlights.
    /// Live notes always rise because their release time isn't known in advance.
    pub fn project_layered_into<ISmf, ILive>(
        &self,
        smf_notes: ISmf,
        smf_visual_time_us: Option<u64>,
        live_notes: ILive,
        live_now_us: u64,
        pedal_smoothed: f32,
        out: &mut VisualizerScene,
    ) where
        ISmf: IntoIterator<Item = ProjectableNote>,
        ILive: IntoIterator<Item = ProjectableNote>,
    {
        self.project_with_controls(
            smf_notes,
            smf_visual_time_us,
            live_notes,
            live_now_us,
            pedal_smoothed,
            StringTiming::default(),
            out,
        );
    }

    /// Projects both layers with independent controller histories and playback rate.
    #[allow(clippy::too_many_arguments)]
    pub fn project_with_controls<ISmf, ILive>(
        &self,
        smf_notes: ISmf,
        smf_visual_time_us: Option<u64>,
        live_notes: ILive,
        live_now_us: u64,
        pedal_smoothed: f32,
        timing: StringTiming<'_>,
        out: &mut VisualizerScene,
    ) where
        ISmf: IntoIterator<Item = ProjectableNote>,
        ILive: IntoIterator<Item = ProjectableNote>,
    {
        let strings = self.config.note_style == NoteStyle::LightStrings;
        let mut resonance = [Rgba::TRANSPARENT; PIANO_KEY_COUNT];
        let theme = ColorTheme::from_id(self.config.theme_id);
        let pedal = pedal_smoothed.clamp(0.0, 1.0);
        let y_key = self.layout.keyboard_top_y();
        let time_span_us = (f64::from(self.config.time_span_sec) * 1_000_000.0).max(1.0);
        let px_per_us = f64::from(y_key) / time_span_us;
        // Markers slide over the far edge instead of appearing on it.
        let edge_us = if strings {
            f64::from(EDGE) / px_per_us
        } else {
            0.
        };
        let spill_suppressed = matches!(
            self.config.background_mode,
            BackgroundMode::ChromaKey { .. }
        );
        // The narrowest lane sets the size of every string.
        let gauge = self
            .layout
            .keys()
            .iter()
            .map(|key| lane_on(key).1)
            .fold(f32::INFINITY, f32::min);

        out.viewport = self.viewport;
        out.visual_time_us = smf_visual_time_us.unwrap_or(live_now_us);
        out.pedal_smoothed = pedal;
        out.spill_suppressed = spill_suppressed;
        out.background = self.build_background(&theme, pedal, y_key);
        out.note_bars.clear();
        out.contacts.clear();
        out.lanes.clear();
        out.strokes.clear();

        // Track active physical key presses: (pressed, peak_visual_vel, highlight_color).
        let mut key_states: [(bool, f32, Rgba); PIANO_KEY_COUNT] =
            [(false, 0.0, Rgba::TRANSPARENT); PIANO_KEY_COUNT];

        let song = smf_visual_time_us
            .map(|time| {
                smf_notes
                    .into_iter()
                    .map(move |note| (note, self.config.flow_mode, time, false))
            })
            .into_iter()
            .flatten();
        let live = live_notes
            .into_iter()
            .map(|note| (note, FlowMode::Rising, live_now_us, true));
        for (note, flow_mode, visual_time_us, is_live) in song.chain(live) {
            let t_vis_f = visual_time_us as f64;
            let window_start_f = match flow_mode {
                FlowMode::Falling => t_vis_f,
                FlowMode::Rising => t_vis_f - time_span_us,
            };
            let window_end_f = match flow_mode {
                FlowMode::Falling => t_vis_f + time_span_us,
                FlowMode::Rising => t_vis_f,
            };

            if !(PIANO_MIN_PITCH..=PIANO_MAX_PITCH).contains(&note.pitch) {
                continue;
            }
            let Some(key_geom) = self.layout.key_for_pitch(note.pitch) else {
                continue;
            };

            let speed = if is_live { 1. } else { timing.speed };
            let controls = if !is_live {
                timing.song
            } else if note.computer {
                timing.computer.or(timing.live)
            } else {
                timing.live
            };
            // The channel of live notes is the number of their part.
            if is_live || note.channel != DRUMS {
                let rings = |end| controls.map_or(end, |c| c.rings_until(note.channel, end));
                out.strokes.add(
                    note.pitch,
                    note.start_us,
                    note.end_us.map(|end| (end, rings(end))),
                    visual_time_us,
                    speed,
                    is_live,
                );
            }

            let start_f = note.start_us as f64;
            let effective_end_us = note.end_us.unwrap_or(visual_time_us.max(note.start_us));
            let end_f = effective_end_us.max(note.start_us) as f64;

            // Physical active key hit check (strictly physical Note On .. Note Off, never CC64).
            let is_active_hit = match note.end_us {
                None => visual_time_us >= note.start_us,
                Some(end) => visual_time_us >= note.start_us && visual_time_us < end,
            };

            let source = (
                is_live,
                note.computer,
                note.part_index,
                if self.config.coloring_mode == ColoringMode::Channel {
                    note.channel
                } else {
                    0
                },
            );
            if strings {
                // Also notes out of view, which others may have joined.
                let ago = |time: f64| (t_vis_f - time) / speed.max(0.01);
                out.lanes.push(Lane {
                    pitch: note.pitch,
                    source,
                    struck: ago(start_f),
                    released: note.end_us.map_or(f64::NEG_INFINITY, |_| ago(end_f)),
                    bar: None,
                    contact: None,
                });
            }

            // Rising mode shows zero lookahead (future notes with start_us > visual_time_us are hidden).
            if flow_mode == FlowMode::Rising && note.start_us > visual_time_us {
                continue;
            }

            let overlaps = match flow_mode {
                FlowMode::Falling => start_f < window_end_f + edge_us && end_f > window_start_f,
                FlowMode::Rising => {
                    // Active held notes with start_us == visual_time_us have zero height initially
                    // but still highlight the key immediately.
                    start_f <= window_end_f && (end_f > window_start_f - edge_us || is_active_hit)
                }
            };

            let tail = strings
                && note.end_us.is_some_and(|end| {
                    end <= visual_time_us && visual_time_us - end < (TAIL_US as f64 * speed) as u64
                });
            if !overlaps && !is_active_hit && !tail {
                continue;
            }

            let visual_vel = self
                .config
                .velocity_curves
                .evaluate_visual(note.velocity_norm);
            let envelope = strings.then(|| {
                Envelope::new(
                    note,
                    self.config.responses[usize::from(note.channel & 15)],
                    controls,
                    speed,
                    pedal,
                    visual_vel,
                )
            });
            let light = if is_active_hit || tail {
                envelope.as_ref().map_or(0., |e| e.light(visual_time_us))
            } else {
                0.
            };
            if !overlaps && !is_active_hit && light < 0.01 {
                continue;
            }
            let index = self.config.coloring_mode.palette_index(
                note.part_index,
                note.track_index,
                note.channel,
            );
            let base_oklch = note.style.color_at(&theme, index, visual_vel);
            let fill_rgba = base_oklch.to_rgba(1.0);
            if light >= 0.01 {
                let entry = &mut resonance[(note.pitch - PIANO_MIN_PITCH) as usize];
                if light > entry.a {
                    *entry = fill_rgba.with_alpha(light);
                }
            }

            let inner_highlight_rgba = msk_core::Oklch::new(
                (base_oklch.l + 0.14).min(0.98),
                base_oklch.c * 0.85,
                base_oklch.h,
            )
            .to_rgba(1.0);

            // In ChromaKey mode, completely suppress translucent outer glow to prevent OBS color spill.
            let (outer_glow_rgba, outer_glow_radius_px) = if spill_suppressed {
                (Rgba::TRANSPARENT, 0.0)
            } else {
                let glow_alpha = (0.14 + 0.28 * visual_vel).clamp(0.0, 0.45);
                let glow_color = match self.config.background_mode {
                    BackgroundMode::Transparent => {
                        base_oklch.to_rgba(glow_alpha).to_premultiplied()
                    }
                    BackgroundMode::Dark | BackgroundMode::ChromaKey { .. } => {
                        base_oklch.to_rgba(glow_alpha)
                    }
                };
                let radius = 4.0 + 10.0 * visual_vel;
                (glow_color, radius)
            };

            if is_active_hit {
                let key_idx = (note.pitch - PIANO_MIN_PITCH) as usize;
                let entry = &mut key_states[key_idx];
                if !entry.0 || visual_vel >= entry.1 {
                    *entry = (true, visual_vel, fill_rgba);
                }
            }

            // Project physical duration [start_f, end_f] onto vertical screen coordinates [0.0, y_key].
            let (raw_y_top, raw_y_bottom) = match flow_mode {
                FlowMode::Falling => {
                    let y_bottom = f64::from(y_key) - (start_f - t_vis_f) * px_per_us;
                    let y_top = f64::from(y_key) - (end_f - t_vis_f) * px_per_us;
                    (y_top, y_bottom)
                }
                FlowMode::Rising => {
                    // Onset (start_f) rises upward from y_key; physical release (end_f) detaches from y_key.
                    let y_top = f64::from(y_key) - (t_vis_f - start_f) * px_per_us;
                    let clamped_end_f = end_f.min(t_vis_f);
                    let y_bottom = f64::from(y_key) - (t_vis_f - clamped_end_f) * px_per_us;
                    (y_top, y_bottom)
                }
            };

            let clipped_top = raw_y_top.clamp(0.0, f64::from(y_key)) as f32;
            let clipped_bottom = raw_y_bottom.clamp(0.0, f64::from(y_key)) as f32;
            let bar_height = clipped_bottom - clipped_top;
            let shown = bar_height > 0. || (strings && overlaps && clipped_bottom <= 0.);

            let (bar_x, bar_w) = lane_on(key_geom);
            if strings {
                let contact = (is_active_hit || light >= 0.01).then(|| PartContact {
                    x: bar_x,
                    width: bar_w,
                    gauge,
                    pitch: note.pitch,
                    part_index: note.part_index,
                    live: is_live,
                    computer: note.computer,
                    pressed: is_active_hit,
                    color: fill_rgba,
                    power: light,
                    marker: note.style.marker_at(index),
                    source,
                });
                if let Some(lane) = out.lanes.last_mut() {
                    lane.bar = shown.then_some(out.note_bars.len());
                    lane.contact = contact;
                }
            }
            if !shown {
                continue;
            }
            let rising = flow_mode == FlowMode::Rising;
            let toward = if rising { 1. } else { -1. };
            // Brightness alone hardly tells medium strikes apart. Strings show
            // the strike with their markers and need the full lane.
            let (bar_x, bar_w) = if strings {
                (bar_x, bar_w)
            } else {
                let struck = bar_w * bar_width_ratio(visual_vel);
                (bar_x + (bar_w - struck) * 0.5, struck)
            };
            let corner_radius_px = (bar_w * 0.22).min(bar_height * 0.5).min(5.0);

            out.note_bars.push(ProjectedNoteBar {
                rect: Rect::new(bar_x, clipped_top, bar_w, bar_height),
                corner_radius_px,
                pitch: note.pitch,
                is_black_key: key_geom.is_black,
                track_index: note.track_index,
                visual_velocity: visual_vel,
                fill_rgba,
                inner_highlight_rgba,
                outer_glow_rgba,
                outer_glow_radius_px,
                is_active_hit,
                start_us: note.start_us,
                rising,
                place: toward * start_f * px_per_us,
                scroll: toward * t_vis_f * px_per_us,
                trace: envelope.map(|e| StringTrace {
                    gauge,
                    ..e.trace(
                        flow_mode,
                        self.config.coloring_mode,
                        is_live,
                        visual_time_us,
                        y_key,
                        px_per_us,
                    )
                }),
            });
        }

        if strings {
            separate_parts(&out.lanes, &mut out.note_bars, &mut out.contacts);
            out.lanes.clear();
        }

        // Black keys lie over white ones, and a later strike over earlier ones.
        out.note_bars
            .sort_unstable_by_key(|bar| (bar.is_black_key, bar.pitch, bar.start_us));
        if strings {
            set_apart(&mut out.note_bars);
        }

        // Populate all 88 keyboard keys.
        out.keys.clear();
        for (idx, &geom) in self.layout.keys().iter().enumerate() {
            let (pressed, visual_vel, active_color) = key_states[idx];
            let fill_rgba = if pressed {
                active_color
            } else if geom.is_black {
                theme.black_key_idle
            } else {
                theme.white_key_idle
            };
            let glow_rgba = if !pressed || spill_suppressed {
                Rgba::TRANSPARENT
            } else {
                let alpha = if strings {
                    resonance[idx].a * 0.48
                } else {
                    (0.18 + 0.30 * visual_vel).clamp(0.0, 0.50)
                };
                let raw = active_color.with_alpha(alpha);
                if matches!(self.config.background_mode, BackgroundMode::Transparent) {
                    raw.to_premultiplied()
                } else {
                    raw
                }
            };
            out.keys.push(ProjectedKey {
                geometry: geom,
                pressed,
                visual_velocity: visual_vel,
                fill_rgba,
                glow_rgba,
                resonance: resonance[idx],
            });
        }
    }

    fn build_background(
        &self,
        theme: &ColorTheme,
        pedal_smoothed: f32,
        y_key: f32,
    ) -> BackgroundVisual {
        match self.config.background_mode {
            BackgroundMode::Dark => {
                let (top_rgba, bottom_rgba) = theme.dark_background_gradient(pedal_smoothed);
                BackgroundVisual::DarkGradient {
                    top_rgba,
                    bottom_rgba,
                }
            }
            BackgroundMode::Transparent => {
                let band_h = self.config.horizon_glow_height_px.clamp(0.0, y_key);
                let bottom_rgba_premul = theme
                    .transparent_horizon_glow_rgba(pedal_smoothed)
                    .to_premultiplied();
                BackgroundVisual::Transparent {
                    upper_clear_rgba: Rgba::TRANSPARENT,
                    horizon_glow: HorizonGlowBand {
                        rect: Rect::new(0.0, y_key - band_h, self.viewport.width, band_h),
                        bottom_rgba_premul,
                        top_rgba_premul: Rgba::TRANSPARENT,
                    },
                }
            }
            BackgroundMode::ChromaKey { key_rgb } => BackgroundVisual::ChromaKeySolid {
                key_rgba: Rgba::from_rgb_u8(key_rgb[0], key_rgb[1], key_rgb[2]),
                spill_suppressed: true,
            },
        }
    }
}

/// Share of the key width that a bar takes, from the softest strike to the hardest.
/// The curve spreads medium and loud strikes, where most playing happens.
fn bar_width_ratio(visual_velocity: f32) -> f32 {
    0.25 + 0.75 * visual_velocity.clamp(0.0, 1.0).powf(1.8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harder_strikes_draw_wider_bars_centered_on_the_key() -> Result<(), SceneError> {
        let viewport = Viewport::new(1920.0, 1000.0, 0.2)?;
        for background_mode in [
            BackgroundMode::Dark,
            BackgroundMode::ChromaKey {
                key_rgb: [0, 255, 0],
            },
        ] {
            let config = VisualizerConfig {
                note_style: NoteStyle::Bars,
                background_mode,
                ..VisualizerConfig::default()
            };
            let projector = VisualizerProjector::new(viewport, config)?;
            // A white and a black key.
            for pitch in [60, 61] {
                let bar = |velocity_norm| {
                    let note = SmfNoteSpan {
                        start_us: 0,
                        end_us: 500_000,
                        track_index: 0,
                        channel: 0,
                        pitch,
                        velocity_norm,
                    };
                    projector.project_smf(&[note], 400_000, 0.0).note_bars[0].rect
                };
                let [soft, medium, hard] = [0.1, 0.5, 1.0].map(bar);
                let key = projector.layout().keys()[usize::from(pitch - PIANO_MIN_PITCH)].rect;
                assert!(soft.width < medium.width * 0.7 && medium.width < hard.width * 0.7);
                assert!(hard.width <= key.width && hard.width > key.width * 0.85);
                for rect in [soft, medium, hard] {
                    let center = rect.x + rect.width * 0.5;
                    assert!((center - (key.x + key.width * 0.5)).abs() < 1e-3);
                    assert_eq!((rect.y, rect.height), (hard.y, hard.height));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn falling_and_rising_modes_project_exact_physical_coordinates() -> Result<(), SceneError> {
        // Playfield height = 1000 * (1 - 0.2) = 800 px, time_span = 2.0s => 400 px/sec.
        let viewport = Viewport::new(1920.0, 1000.0, 0.2)?;
        let note = SmfNoteSpan {
            start_us: 1_000_000, // 1.0s
            end_us: 1_500_000,   // 1.5s (0.5s duration -> 200 px tall)
            track_index: 0,
            channel: 0,
            pitch: 60,
            velocity_norm: 0.75,
        };

        // 1. Falling mode at t = 0.5s: note is 0.5s in future -> bottom at y = 800 - 200 = 600, top at 400.
        let falling_cfg = VisualizerConfig {
            flow_mode: FlowMode::Falling,
            time_span_sec: 2.0,
            ..VisualizerConfig::default()
        };
        let falling_proj = VisualizerProjector::new(viewport, falling_cfg)?;
        let scene_f = falling_proj.project_smf(&[note], 500_000, 0.0);
        assert_eq!(scene_f.note_bars.len(), 1);
        let bar_f = scene_f.note_bars[0];
        assert!((bar_f.rect.bottom() - 600.0).abs() < 1e-3);
        assert!((bar_f.rect.y - 400.0).abs() < 1e-3);
        assert!(!bar_f.is_active_hit);
        assert!(!scene_f.keys[(60 - PIANO_MIN_PITCH) as usize].pressed);

        // 2. Rising mode at t = 0.5s: zero lookahead, future note must NOT appear.
        let rising_cfg = VisualizerConfig {
            flow_mode: FlowMode::Rising,
            time_span_sec: 2.0,
            ..VisualizerConfig::default()
        };
        let rising_proj = VisualizerProjector::new(viewport, rising_cfg)?;
        let scene_r_before = rising_proj.project_smf(&[note], 500_000, 0.0);
        assert!(scene_r_before.note_bars.is_empty());

        // 3. Rising mode at t = 1.25s (mid-press): top rose 0.25s = 100px above y_key (y=700), bottom attached at y=800.
        let scene_r_held = rising_proj.project_smf(&[note], 1_250_000, 0.5);
        assert_eq!(scene_r_held.note_bars.len(), 1);
        let bar_held = scene_r_held.note_bars[0];
        assert!((bar_held.rect.y - 700.0).abs() < 1e-3);
        assert!((bar_held.rect.bottom() - 800.0).abs() < 1e-3);
        assert!(bar_held.is_active_hit);
        assert!(scene_r_held.keys[(60 - PIANO_MIN_PITCH) as usize].pressed);

        // 4. Rising mode at t = 2.0s (0.5s after release): detached from keyboard!
        //    start (1.0s) is 1.0s ago -> y_top = 800 - 400 = 400.
        //    end (1.5s) is 0.5s ago -> y_bottom = 800 - 200 = 600.
        let scene_r_after = rising_proj.project_smf(&[note], 2_000_000, 1.0);
        assert_eq!(scene_r_after.note_bars.len(), 1);
        let bar_after = scene_r_after.note_bars[0];
        assert!((bar_after.rect.y - 400.0).abs() < 1e-3);
        assert!((bar_after.rect.bottom() - 600.0).abs() < 1e-3);
        assert!(!bar_after.is_active_hit);
        assert!(!scene_r_after.keys[(60 - PIANO_MIN_PITCH) as usize].pressed);
        Ok(())
    }

    #[test]
    fn transparent_horizon_glow_and_chromakey_spill_suppression_work_correctly()
    -> Result<(), SceneError> {
        let viewport = Viewport::new(1920.0, 1080.0, 0.2)?;
        let note = SmfNoteSpan {
            start_us: 0,
            end_us: 1_000_000,
            track_index: 0,
            channel: 0,
            pitch: 64,
            velocity_norm: 0.9,
        };

        // Transparent mode: upper clear is (0,0,0,0), horizon glow height = 88px, bottom alpha = 0.26 * s.
        let trans_proj = VisualizerProjector::new(
            viewport,
            VisualizerConfig {
                background_mode: BackgroundMode::Transparent,
                ..VisualizerConfig::default()
            },
        )?;
        let scene_t = trans_proj.project_smf(&[note], 500_000, 1.0);
        assert!(!scene_t.spill_suppressed);
        match scene_t.background {
            BackgroundVisual::Transparent {
                upper_clear_rgba,
                horizon_glow,
            } => {
                assert_eq!(upper_clear_rgba, Rgba::TRANSPARENT);
                assert!((horizon_glow.rect.height - 88.0).abs() < 1e-3);
                assert!((horizon_glow.rect.bottom() - viewport.keyboard_top_y()).abs() < 1e-3);
                assert!((horizon_glow.bottom_rgba_premul.a - 0.26).abs() < 1e-4);
                assert_eq!(horizon_glow.top_rgba_premul, Rgba::TRANSPARENT);
            }
            other => {
                assert_eq!(format!("{other:?}"), "BackgroundVisual::Transparent");
            }
        }
        assert!(scene_t.note_bars[0].outer_glow_radius_px > 0.0);

        // ChromaKey mode: spill_suppressed = true, outer_glow_rgba = TRANSPARENT, radius = 0.0.
        let ck_proj = VisualizerProjector::new(
            viewport,
            VisualizerConfig {
                background_mode: BackgroundMode::chroma_green(),
                ..VisualizerConfig::default()
            },
        )?;
        let scene_ck = ck_proj.project_smf(&[note], 500_000, 1.0);
        assert!(scene_ck.spill_suppressed);
        assert_eq!(scene_ck.note_bars[0].outer_glow_rgba, Rgba::TRANSPARENT);
        assert!((scene_ck.note_bars[0].outer_glow_radius_px - 0.0).abs() < 1e-6);
        assert_eq!(
            scene_ck.keys[(64 - PIANO_MIN_PITCH) as usize].glow_rgba,
            Rgba::TRANSPARENT
        );
        Ok(())
    }

    #[test]
    fn smf_visual_time_compensates_audio_latency_and_manual_offset() {
        // Generated = 2_000_000 us, present == anchor, latency = 50_000 us, manual = +10_000 us, speed = 1.0
        let t_vis =
            compute_smf_visual_time_us(2_000_000, 5_000_000, 5_000_000, 1.0, 50_000, 10_000);
        assert_eq!(t_vis, 1_940_000);
    }

    #[test]
    fn layered_projection_hides_stopped_smf_hits_and_renders_live_rising_bars_in_falling_mode()
    -> Result<(), SceneError> {
        let viewport = Viewport::new(1280.0, 720.0, 0.20)?;
        let proj = VisualizerProjector::new(
            viewport,
            VisualizerConfig {
                flow_mode: FlowMode::Falling,
                time_span_sec: 2.0,
                ..VisualizerConfig::default()
            },
        )?;

        let smf_note = ProjectableNote {
            style: PartStyle::default(),
            part_index: 0,
            computer: false,
            start_us: 0,
            end_us: Some(1_000_000),
            track_index: 1,
            channel: 0,
            pitch: 41,
            velocity_norm: 0.7,
        };
        let mut scene = VisualizerScene::with_capacity(viewport, 16);
        proj.project_layered_into(
            [smf_note],
            None,
            core::iter::empty(),
            5_000_000,
            0.0,
            &mut scene,
        );
        assert!(
            !scene.keys[(41 - PIANO_MIN_PITCH) as usize].pressed,
            "stopped SMF at t=0 must not highlight key 41 as pressed"
        );

        assert!(scene.note_bars.is_empty());
        let live_note = ProjectableNote {
            style: PartStyle::default(),
            part_index: 0,
            computer: false,
            start_us: 4_500_000,
            end_us: None,
            track_index: 0,
            channel: 0,
            pitch: 60,
            velocity_norm: 0.8,
        };
        proj.project_layered_into([smf_note], Some(0), [live_note], 5_000_000, 0.0, &mut scene);
        assert!(scene.keys[(41 - PIANO_MIN_PITCH) as usize].pressed);
        assert!(scene.keys[(60 - PIANO_MIN_PITCH) as usize].pressed);
        let live_bar = scene.note_bars.iter().find(|b| b.pitch == 60);
        assert!(
            live_bar.is_some(),
            "live note held 0.5s in Falling mode must produce a Rising bar"
        );
        if let Some(bar) = live_bar {
            assert!(bar.rect.height > 100.0);
            assert!((bar.rect.bottom() - viewport.keyboard_top_y()).abs() < 1.0);
        }
        Ok(())
    }
}
