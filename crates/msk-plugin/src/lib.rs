//! Plugin host abstraction, out-of-process quarantine scanner, VST3 parameter bridge,
//! built-in zero-allocation grand piano & reverb, SoundFont (`.sf2`), and macOS AudioUnit v2 host.

#[cfg(target_os = "macos")]
mod au_editor;
#[cfg(target_os = "macos")]
pub mod au_macos;
pub mod error;
pub mod piano;
pub mod processor;
pub mod reverb;
pub mod scan;
pub mod sf2;
pub mod simulated_pdc;
mod state;
pub mod vst3_bridge;
mod vst3_scan;

#[cfg(target_os = "macos")]
pub use au_macos::{
    AU_TYPE_EFFECT, AU_TYPE_MUSIC_DEVICE, AudioUnitHandle, AudioUnitProcessor, scan_installed_audiounits,
};
pub use error::PluginError;
pub use piano::{BuiltInPianoProcessor, PIANO_MAX_VOICES};
pub use processor::{
    MAX_PLUGIN_BLOCK_FRAMES, PluginCategory, PluginEventKind, PluginFormat,
    ProcessTransportContext, RealtimeAudioProcessor, SampleAccurateEvent, validate_prepare_params,
};
pub use reverb::{
    BuiltInReverbProcessor, REVERB_PARAM_DAMPING, REVERB_PARAM_ROOM_SIZE, REVERB_PARAM_WET,
    REVERB_PARAM_WIDTH,
};
pub use scan::{
    AuComponentDesc, CacheLookup, DEFAULT_SCAN_TIMEOUT, PLUGIN_CACHE_SCHEMA_VERSION,
    PluginDescriptor, PluginScanCache, QuarantineScanOutcome, QuarantineScanner, QuarantineStatus,
    fourcc_to_string, parse_fourcc, path_mtime_unix_secs,
};
pub use sf2::SoundFontProcessor;
pub use simulated_pdc::{DEFAULT_SIMULATED_PDC_SAMPLES, SimulatedHighPdcFxProcessor};
pub use state::PluginState;
pub use vst3_bridge::{
    DEFAULT_VST3_PARAM_QUEUE_CAPACITY, RESTART_FLAG_IO_CHANGED, RESTART_FLAG_LATENCY_CHANGED,
    RESTART_FLAG_PARAM_TITLES_CHANGED, RESTART_FLAG_PARAM_VALUES_CHANGED,
    RESTART_FLAG_RELOAD_COMPONENT, Vst3AudioParamEndpoint, Vst3MidiMappingCache, Vst3ParamEdit,
    Vst3UiParamEndpoint, create_vst3_param_bridge,
};

pub use vst3_scan::write_vst3_scan_result;

#[cfg(any(target_os = "macos", windows))]
mod vst3_events;
#[cfg(any(target_os = "macos", windows))]
mod vst3_editor;
#[cfg(any(target_os = "macos", windows))]
mod vst3_stream;
#[cfg(any(target_os = "macos", windows))]
mod vst3_host;
#[cfg(any(target_os = "macos", windows))]
pub use vst3_host::{Vst3Handle, Vst3Plugin, service_vst3_instances};
mod handle;
pub use handle::PluginHandle;
