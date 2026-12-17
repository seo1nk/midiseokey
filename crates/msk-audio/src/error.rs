//! Error types for `msk-audio`.

use msk_core::CoreError;
use msk_midi::MidiError;
use msk_plugin::PluginError;
use thiserror::Error;

/// Errors returned by audio engine configuration, slot routing, hardware stream setup, or CoreAudio queries.
#[derive(Debug, Error)]
pub enum AudioError {
    /// Sample rate must be strictly positive.
    #[error("invalid audio sample rate: {sample_rate}")]
    InvalidSampleRate {
        /// Rejected sample rate in Hz.
        sample_rate: u32,
    },

    /// Max sub-block size must be within `1..=MAX_PLUGIN_BLOCK_FRAMES`.
    #[error("invalid max block frames: {frames} (allowed: 1..={max_allowed})")]
    InvalidBlockSize {
        /// Requested block size.
        frames: usize,
        /// Maximum supported block size.
        max_allowed: usize,
    },

    /// Slot index exceeded `0..MAX_SLOTS`.
    #[error("slot index {slot_id} out of range (max: {max_slots})")]
    SlotOutOfRange {
        /// Out-of-range slot index.
        slot_id: usize,
        /// Arena capacity (`MAX_SLOTS`).
        max_slots: usize,
    },

    /// Routing order exceeded `MAX_SLOTS` or contained an invalid/duplicate slot ID.
    #[error("invalid routing plan: {0}")]
    InvalidRoutingPlan(String),

    /// No audio callback is available to receive commands.
    #[error("audio output is offline")]
    Offline,

    /// Lock-free command ring buffer is full.
    #[error("audio command queue is full")]
    CommandQueueFull,

    /// Lock-free live MIDI ring buffer is full.
    #[error("live MIDI input queue is full")]
    LiveMidiQueueFull,

    /// Underlying `msk-core` error.
    #[error("core error: {0}")]
    Core(#[from] CoreError),

    /// Underlying `msk-midi` error.
    #[error("MIDI error: {0}")]
    Midi(#[from] MidiError),

    /// Underlying `msk-plugin` error.
    #[error("plugin error: {0}")]
    Plugin(#[from] PluginError),

    /// No audio output device was found on the system.
    #[error("no audio output device available")]
    NoOutputDevice,

    /// Requested audio output device name was not found.
    #[error("audio output device not found: {name}")]
    OutputDeviceNotFound {
        /// Requested device name.
        name: String,
    },

    /// `cpal` device enumeration, stream configuration, or playback error.
    #[error("audio stream error: {0}")]
    Stream(String),

    /// Platform hardware latency query failed.
    #[error("hardware latency query failed: {0}")]
    HardwareLatencyQuery(String),
}
