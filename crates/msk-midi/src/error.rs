//! Error types for `msk-midi`.

use msk_core::CoreError;
use thiserror::Error;

/// Errors returned by SMF I/O, retrospective capture, WAL recovery, and hardware MIDI operations.
#[derive(Debug, Error)]
pub enum MidiError {
    /// Propagated domain validation error from `msk-core`.
    #[error(transparent)]
    Core(#[from] CoreError),

    /// Underlying filesystem I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// `midly` failed to parse a Standard MIDI File.
    #[error("failed to parse SMF: {0}")]
    SmfParse(String),

    /// `midly` failed to encode a Standard MIDI File.
    #[error("failed to encode SMF: {0}")]
    SmfWrite(String),

    /// SMF Format 2 (Sequential) is unsupported; only Format 0 and Format 1 are accepted.
    #[error("unsupported SMF format: Format 2 (Sequential) is not supported")]
    UnsupportedSmfFormat,

    /// SMPTE timecode SMF timing is unsupported; metrical PPQN timing is required.
    #[error("unsupported SMF timing: SMPTE timecode is not supported (metrical PPQN required)")]
    UnsupportedTimecodeTiming,

    /// Invalid A-B loop bounds.
    #[error("invalid A-B loop range: start_us ({start_us}) must be less than end_us ({end_us})")]
    InvalidLoopRange {
        /// Loop start time in microseconds.
        start_us: u64,
        /// Loop end time in microseconds.
        end_us: u64,
    },

    /// Requested zero minimap buckets.
    #[error("minimap bucket count must be greater than zero")]
    ZeroBucketCount,

    /// Invalid or unrecognized WAL file header.
    #[error("invalid WAL header: {reason}")]
    InvalidWalHeader {
        /// Description of the header validation failure.
        reason: &'static str,
    },

    /// The recording thread exited before a request could be queued.
    #[error("recording worker unavailable")]
    RecorderOffline,

    /// Failed to initialize `midir` MIDI input backend.
    #[error("failed to initialize MIDI input subsystem: {0}")]
    MidiInit(String),

    /// Requested MIDI input port index or name was not found.
    #[error("MIDI input port not found: {0}")]
    PortNotFound(String),

    /// Failed to connect to a hardware MIDI input port.
    #[error("failed to connect to MIDI input port: {0}")]
    MidiConnect(String),
}
