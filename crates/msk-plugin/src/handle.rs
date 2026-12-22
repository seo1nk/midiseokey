//! Main-thread side of a loaded plug-in, whatever its format.

use crate::{PluginError, PluginState};

/// Reaches the window and settings of one plug-in while its audio side runs
/// elsewhere. Use it on the main thread only.
pub enum PluginHandle {
    /// A VST3 plug-in.
    #[cfg(any(target_os = "macos", windows))]
    Vst3(crate::Vst3Handle),
    /// A macOS AudioUnit.
    #[cfg(target_os = "macos")]
    AudioUnit(crate::AudioUnitHandle),
}

/// Forwards one call to the plug-in's own format. Other systems host none.
macro_rules! each {
    ($handle:expr, $plugin:ident => $call:expr) => {
        match *$handle {
            #[cfg(any(target_os = "macos", windows))]
            Self::Vst3(ref $plugin) => $call,
            #[cfg(target_os = "macos")]
            Self::AudioUnit(ref $plugin) => $call,
        }
    };
}

impl PluginHandle {
    /// Whether there is a window to open.
    #[must_use]
    pub fn has_editor(&self) -> bool {
        each!(self, plugin => plugin.has_editor())
    }

    /// Shows the plug-in's own window.
    pub fn open(&self) -> Result<(), PluginError> {
        each!(self, plugin => plugin.open())
    }

    /// Follows the open window. Returns false once it is closed.
    pub fn poll(&self) -> bool {
        each!(self, plugin => plugin.poll())
    }

    /// Closes the window. The sound goes on.
    pub fn close(&self) {
        each!(self, plugin => plugin.close());
    }

    /// Delay in samples that the plug-in reports.
    #[must_use]
    pub fn latency_samples(&self) -> u32 {
        each!(self, plugin => plugin.latency_samples())
    }

    /// Asks an AudioUnit for its delay again and returns whether it changed.
    /// [`crate::service_vst3_instances`] does this for VST3.
    pub fn refresh_latency(&self) -> bool {
        match *self {
            #[cfg(any(target_os = "macos", windows))]
            Self::Vst3(_) => false,
            #[cfg(target_os = "macos")]
            Self::AudioUnit(ref plugin) => plugin.refresh_latency(),
        }
    }

    /// Copies the current settings, including edits made in its window.
    pub fn state(&self) -> Result<PluginState, PluginError> {
        each!(self, plugin => plugin.state())
    }
}
