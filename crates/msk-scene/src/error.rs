//! Error types for `msk-scene`.

use msk_core::CoreError;
use thiserror::Error;

/// Errors returned by scene geometry, delay queue, and projection configuration.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum SceneError {
    /// Propagated error from `msk-core`.
    #[error(transparent)]
    Core(#[from] CoreError),

    /// Viewport dimensions were zero, negative, or non-finite.
    #[error("viewport dimensions ({width}x{height}) must be positive and finite")]
    InvalidViewport {
        /// Viewport width in pixels.
        width: f32,
        /// Viewport height in pixels.
        height: f32,
    },

    /// Keyboard height ratio was out of `(0.0, 1.0)`.
    #[error("keyboard height ratio {ratio} must be in (0.0, 1.0)")]
    InvalidKeyboardHeightRatio {
        /// Requested ratio.
        ratio: f32,
    },

    /// Visible time span was non-positive or non-finite.
    #[error("visible time span {seconds}s must be positive and finite")]
    InvalidTimeSpan {
        /// Requested span in seconds.
        seconds: f32,
    },

    /// Live sync sample rate was zero.
    #[error("audio sample rate must be greater than zero")]
    ZeroSampleRate,

    /// Live visual delay queue reached capacity.
    #[error("live visual delay queue is full (capacity {capacity})")]
    DelayQueueFull {
        /// Fixed capacity of the delay queue.
        capacity: usize,
    },
}
