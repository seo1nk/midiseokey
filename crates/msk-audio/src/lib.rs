//! Real-time lock-free audio engine for `midiseokey`.
//!
//! Provides:
//! - [`ScopedDenormalGuard`]: RAII CPU denormal flush-to-zero (`aarch64` `FPCR.FZ` / `x86_64` `FTZ+DAZ`)
//! - [`SubBlockSlicer`]: variable host buffer slicing (`<= MAX_PLUGIN_BLOCK_FRAMES = 512`) with exact `sample_offset` rebasing
//! - [`SlotArena`]: non-destructive 16-slot plugin arena with O(1) [`RoutingPlan`] updates, high-PDC warning, Live Low-Latency FX Bypass, and async `garbage_tx` disposal
//! - [`VelocityCurvePublisher`] / [`VelocityCurveConsumer`]: wait-free `TripleBuffer` continuous [`msk_core::VelocityCurve`] bridge
//! - [`SampleAccurateScheduler`]: zero-delay live input (`sample_offset = 0`) + sample-accurate SMF playback with `MidiStateChaseIndex` and `ActiveVoiceBitset`
//! - [`AudioTelemetry`]: atomic master sample clock, song time, DLL-filtered anchor, PDC, and stereo peak levels
//! - [`CpalAudioStream`] & [`query_output_device_latency`]: low-latency `cpal` output + macOS CoreAudio
//!   latency query of the actually opened device (resolved by name to its `AudioDeviceID`) + headless offline path

pub mod arena;
mod broadcast;
pub mod command;
pub mod denormal;
pub mod engine;
pub mod error;
mod export;
pub mod latency;
mod monitor;
mod output;
mod recording;
pub mod scheduler;
pub mod slicer;
pub mod telemetry;
pub mod velocity_bridge;

pub use arena::{
    DEFAULT_PDC_WARNING_THRESHOLD_MS, MAX_SLOTS, PdcStatus, PluginSlot, RoutingPlan, SlotArena,
};
pub use broadcast::{OutputBus, OutputLevels};
pub use command::{AudioCommand, AudioGarbage, RackEdit};
pub use denormal::ScopedDenormalGuard;
pub use engine::{
    AudioEngineConfig, AudioEngineHandle, AudioEngineKernel,
    CpalAudioStream, DEFAULT_COMMAND_QUEUE_CAPACITY, DEFAULT_GARBAGE_QUEUE_CAPACITY,
    DEFAULT_LIVE_MIDI_QUEUE_CAPACITY, create_audio_engine, create_default_audio_engine,
};
pub use error::AudioError;
pub use export::{
    Export, ExportOutput, ExportRequest, ExportResult, ExportUpdate, ExportWriter, OpenWriter,
    Written, unfinished_export,
};
pub use latency::{
    HardwareLatencyInfo, OutputDeviceCandidate, OutputDeviceLatency, query_default_output_latency,
    query_output_device_latency, select_output_device,
};
pub use monitor::{MasterBlock, MasterOutput, MonitorStatus};
pub use output::{AudioOutputDeviceInfo, OutputMode, OutputSettings, list_output_devices};
pub use recording::{
    MasterRecorder, WavFormat, WavRequest, WavResult, WavUpdate, open_exclusive, pcm24, recover_wav,
    unfinished_wavs,
};
pub use scheduler::{
    PreparedAbLoop, PreparedSeek, PreparedSmfPlayback, SampleAccurateScheduler,
};
pub use slicer::{DEFAULT_SUBBLOCK_EVENT_CAPACITY, SubBlockSlicer};
pub use telemetry::{AudioClockDll, AudioTelemetry, AudioTelemetrySnapshot};
pub use velocity_bridge::{
    MAX_RT_VELOCITY_POINTS, RtVelocityCurve, VelocityCurveConsumer, VelocityCurvePublisher,
    create_velocity_curve_bridge,
};
