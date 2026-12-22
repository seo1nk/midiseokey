//! Error types for the `msk-ui` crate.

use msk_audio::AudioError;
use msk_core::CoreError;
use msk_midi::MidiError;
use msk_plugin::PluginError;
use msk_scene::SceneError;
use thiserror::Error;

/// Errors returned by `msk-ui` operations.
#[derive(Debug, Error)]
pub enum UiError {
    /// Core domain error.
    #[error(transparent)]
    Core(#[from] CoreError),
    /// MIDI subsystem error.
    #[error(transparent)]
    Midi(#[from] MidiError),
    /// Plugin subsystem error.
    #[error(transparent)]
    Plugin(#[from] PluginError),
    /// Audio engine error.
    #[error(transparent)]
    Audio(#[from] AudioError),
    /// Visualizer scene error.
    #[error(transparent)]
    Scene(#[from] SceneError),
    /// Filesystem I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Window creation or UI state error.
    #[error("UI error: {0}")]
    Window(String),
    /// Drawing a video failed.
    #[error("Video error: {0}")]
    Video(String),
}
