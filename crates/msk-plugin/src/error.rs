//! Error types for `msk-plugin`.

use std::path::PathBuf;
use thiserror::Error;

/// Errors returned by plugin loading, scanning, state persistence, or host FFI operations.
#[derive(Debug, Error)]
pub enum PluginError {
    /// Sample rate must be strictly positive and finite.
    #[error("invalid sample rate: {sample_rate}")]
    InvalidSampleRate {
        /// The rejected sample rate in Hz.
        sample_rate: f64,
    },

    /// Maximum block size must be in `1..=MAX_PLUGIN_BLOCK_FRAMES`.
    #[error("invalid max block frames: {frames} (allowed: 1..={max_allowed})")]
    InvalidBlockSize {
        /// Requested block size.
        frames: usize,
        /// Hard upper bound.
        max_allowed: usize,
    },

    /// SoundFont `.sf2` failed to load or parse.
    #[error("failed to load SoundFont: {0}")]
    SoundFontLoad(String),

    /// Plugin state payload could not be serialized or deserialized.
    #[error("invalid plugin state data: {0}")]
    InvalidState(String),

    /// Cache or plugin file I/O failure.
    #[error("plugin I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Cache JSON serialization / deserialization failure.
    #[error("plugin cache JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Failed to spawn or wait on the out-of-process quarantine scanner.
    #[error("failed to execute quarantine scanner `{program}`: {source}")]
    ScannerSpawn {
        /// Executable path attempted.
        program: PathBuf,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },

    /// Failed to initialize a scanned VST3 instrument.
    #[error("VST3 host: {0}")]
    Vst3Host(String),

    /// VST3 bundle or class could not be verified.
    #[error("VST3 validation failed: {0}")]
    Vst3Scan(String),

    /// Requested AudioUnit component was not found on the system.
    #[error("AudioUnit component not found: {uid}")]
    AudioUnitNotFound {
        /// Requested component identifier (`type:sub:manu`).
        uid: String,
    },

    /// macOS AudioToolbox returned a non-zero `OSStatus` error code.
    #[error("AudioToolbox `{operation}` failed with OSStatus {status}")]
    AudioUnitOsStatus {
        /// C API call name or operation description.
        operation: &'static str,
        /// Signed 32-bit Apple `OSStatus` code.
        status: i32,
    },

    /// An AudioUnit's window could not be shown.
    #[error("AudioUnit window: {0}")]
    AudioUnitEditor(String),

    /// Four-character code (FourCC) string was not exactly 4 ASCII bytes.
    #[error("invalid FourCC `{value}` (expected 4 ASCII bytes)")]
    InvalidFourCc {
        /// The malformed FourCC input.
        value: String,
    },

    /// Platform-specific plugin format is not supported on this OS.
    #[error("plugin format `{format}` is not supported on this platform")]
    UnsupportedPlatform {
        /// Human-readable format name.
        format: &'static str,
    },
}
