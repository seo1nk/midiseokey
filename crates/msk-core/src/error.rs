//! Error types for `msk-core`.

use thiserror::Error;

/// Domain-level validation and calculation errors in `msk-core`.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum CoreError {
    /// Provided PPQN (pulses per quarter note) was zero.
    #[error("PPQN must be greater than zero")]
    ZeroPpqn,

    /// Provided tempo value (microseconds per quarter note) was zero.
    #[error("tempo microseconds per quarter note must be greater than zero")]
    ZeroTempo,

    /// Provided sample rate was zero.
    #[error("sample rate must be greater than zero")]
    ZeroSampleRate,

    /// Playback speed scale was outside the valid range or non-finite.
    #[error("playback speed {speed} is out of valid range [{min}, {max}]")]
    InvalidPlaybackSpeed {
        /// Requested speed multiplier.
        speed: f64,
        /// Minimum allowed multiplier.
        min: f64,
        /// Maximum allowed multiplier.
        max: f64,
    },

    /// Velocity curve had fewer than two control points.
    #[error("velocity curve requires at least 2 control points, got {count}")]
    TooFewControlPoints {
        /// Number of points supplied.
        count: usize,
    },

    /// Velocity curve control point coordinates were non-finite or out of `[0.0, 1.0]`.
    #[error("control point at index {index} ({x}, {y}) is out of [0.0, 1.0] or non-finite")]
    InvalidControlPoint {
        /// Index of the invalid point.
        index: usize,
        /// Horizontal coordinate.
        x: f32,
        /// Vertical coordinate.
        y: f32,
    },

    /// Velocity curve control points did not have strictly increasing `x` values.
    #[error("control point x values must be strictly increasing at index {index}: {prev_x} >= {curr_x}")]
    NonIncreasingControlPointX {
        /// Index where monotonicity failed.
        index: usize,
        /// Previous x coordinate.
        prev_x: f32,
        /// Current x coordinate.
        curr_x: f32,
    },

    /// Velocity curve control points had decreasing `y` values (violates monotonicity).
    #[error("control point y values must be non-decreasing at index {index}: {prev_y} > {curr_y}")]
    DecreasingControlPointY {
        /// Index where monotonicity failed.
        index: usize,
        /// Previous y coordinate.
        prev_y: f32,
        /// Current y coordinate.
        curr_y: f32,
    },

    /// Smoothing time constant must be strictly positive and finite.
    #[error("smoothing time constant {name} must be positive and finite, got {value}")]
    InvalidTimeConstant {
        /// Parameter name.
        name: &'static str,
        /// Provided value.
        value: f32,
    },

    /// Hex color string was malformed.
    #[error("invalid hex color string: {input}")]
    InvalidHexColor {
        /// Raw input string.
        input: String,
    },
}
