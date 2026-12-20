//! Pure domain models for `midiseokey`.
//!
//! This crate has no OS, audio driver, or UI framework dependencies and provides:
//! - [`TimestampedMidiEvent`]: 16-byte `#[repr(C)]` `Copy` live MIDI event
//! - [`SmfNoteSpan`]: physical key-press note span preserving `track_index`
//! - [`Cc88StateMachine`]: MIDI CA-031 14-bit high-resolution velocity prefix state machine
//! - [`TempoMap`]: variable-tempo `tick <-> us <-> sample` conversions with playback speed scaling
//! - [`VelocityCurve`] & [`VelocityCurvePair`]: continuous Fritsch-Carlson monotone cubic Hermite splines
//! - [`PedalSmoother`]: asymmetric exponential smoothing (`0.18s` attack / `0.52s` release)
//! - [`Oklch`] & [`ColorTheme`]: perceptually uniform color interpolation and 4 preset themes

pub mod cc88;
pub mod color;
pub mod error;
pub mod midi;
pub mod part;
pub mod pedal;
pub mod piano_envelope;
pub mod routing;
pub mod tempo;
pub mod velocity;

pub use cc88::{
    Cc88StateMachine, MAX_VELOCITY_14BIT, ResolvedMidiEvent, combine_velocity_14bit,
    normalize_velocity_14bit,
};
pub use color::{ColorTheme, ColorThemeId, MAX_PEDAL_LIGHTNESS_DELTA, Oklch, Rgba};
pub use error::CoreError;
pub use midi::{
    CC_ALL_NOTES_OFF, CC_ALL_SOUND_OFF, CC_HIGH_RES_VELOCITY, CC_RESET_CONTROLLERS, CC_SOFT,
    CC_SOSTENUTO, CC_SUSTAIN, EVENT_FLAG_LIVE_INPUT, EVENT_FLAG_SMF_PLAYBACK, EVENT_FLAG_SYNTHETIC,
    PIANO_KEY_COUNT, PIANO_MAX_PITCH, PIANO_MIN_PITCH, ParsedMidiMessage, SmfNoteSpan,
    TimestampedMidiEvent,
};
pub use pedal::{DEFAULT_ATTACK_TAU_SEC, DEFAULT_RELEASE_TAU_SEC, PedalSmoother};
pub use tempo::{
    DEFAULT_TEMPO_US_PER_QUARTER, MAX_PLAYBACK_SPEED, MIN_PLAYBACK_SPEED, TempoChange, TempoMap,
};
pub use velocity::{ControlPoint, VelocityCurve, VelocityCurvePair, VelocityCurvePreset};
