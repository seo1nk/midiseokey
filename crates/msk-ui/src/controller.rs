//! Central `gpui` application controller entity (`AppController`).
//!
//! Integrates:
//! - Real-time [`msk_audio::AudioEngineHandle`] + [`msk_audio::CpalAudioStream`]
//!   (initially loaded with [`msk_plugin::BuiltInPianoProcessor`] in Slot 0 and
//!   [`msk_plugin::BuiltInReverbProcessor`] in Slot 1)
//! - Hardware MIDI input via [`msk_midi::HardwareMidiInput`] (`midir`) + PC keyboard piano & sustain input
//! - Always-on [`msk_midi::RetrospectiveMidiBuffer`] + [`msk_midi::MidiWalWriter`] + startup crash recovery
//! - Unified Falling / Rising [`msk_scene::VisualizerProjector`], [`msk_scene::LiveVisualDelayQueue`],
//!   and anti-flicker [`msk_core::PedalSmoother`]
//! - Multi-window OBS [`crate::ViewOnlyWindowView`] management with macOS shadow & App Nap guards.

use crate::capture::{CaptureSettings, CaptureSize};
use crate::error::UiError;
use crate::macos_window::{
    AppNapGuard, configure_borderless_obs_window, configure_transparent_obs_window,
    set_obs_window_position, start_occlusion_fallback,
};
use crate::view_only::ViewOnlyWindowView;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use crate::vst3_catalog::{self, Vst3Catalog};
use async_channel::Receiver;
use gpui::{
    App, AppContext as _, Bounds, Context, Entity, Task, WindowBackgroundAppearance, WindowBounds,
    WindowHandle, WindowOptions, point, px,
};
use msk_audio::{
    AudioEngineHandle, AudioError, AudioTelemetry, AudioTelemetrySnapshot, CpalAudioStream,
    OutputSettings, PluginSlot, PreparedSmfPlayback,
};
mod appearance;
mod broadcast;
mod input_session;
mod inputs;
pub(crate) use appearance::{Appearance, StyleChange, StyleInfo, StyleTarget, marker_name, parse_rgb};
use input_session::InputWriter;
pub(crate) use inputs::{PartChange, unique_port};
use inputs::LiveInput;
use msk_core::part::PartId;
use msk_core::routing::InputLayout;
use msk_core::{
    CC_SUSTAIN, ColorThemeId, EVENT_FLAG_LIVE_INPUT, PedalSmoother,
    TimestampedMidiEvent, VelocityCurve, VelocityCurvePreset,
};
pub use msk_midi::recording::RecoveryInfo as CrashRecoveryInfo;
use msk_midi::{
    AbLoopRange, HardwareMidiFanout, HardwareMidiInput, HeldMidi, LoadedSmf, MidiPortInfo,
    MonotonicClock, NoteDensityMinimap, SmfNoteIndex, VisualMidiReceiver,
    compute_note_density_minimap, generate_expressive_piano_demo, list_input_ports, load_smf_file,
    recording::{RecordingUpdate, RecordingWorker},
};
use msk_plugin::{
    BuiltInPianoProcessor, DEFAULT_SIMULATED_PDC_SAMPLES, MAX_PLUGIN_BLOCK_FRAMES, PluginCategory,
    PluginDescriptor, RealtimeAudioProcessor, SimulatedHighPdcFxProcessor,
};
use msk_scene::{
    BackgroundMode, ColoringMode, FlowMode, LiveNoteStateTracker, LiveSyncTiming,
    LiveVisualDelayQueue, ProjectableNote, VisualizerConfig, compute_smf_visual_time_us,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Relative directory where explicit recordings, retrospective takes, and crash recoveries are written.
pub const RECORDINGS_DIR: &str = "recordings";
/// Number of horizontal density buckets rendered on the seek-bar minimap.
pub const MINIMAP_BUCKET_COUNT: usize = 128;
/// Default keyboard proportion of viewport height (`20%`).
pub const DEFAULT_KEYBOARD_HEIGHT_RATIO: f32 = 0.20;
/// Supported SMF playback speed presets.
pub const PLAYBACK_SPEED_PRESETS: [f64; 7] = [0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0];
/// Minimum manual SMF playback A/V sync offset in milliseconds (`-200 ms`, PRD §4.3.2).
pub const MANUAL_AV_OFFSET_MIN_MS: f32 = -200.0;
/// Maximum manual SMF playback A/V sync offset in milliseconds (`+300 ms`, PRD §4.3.2).
pub const MANUAL_AV_OFFSET_MAX_MS: f32 = 300.0;
/// Minimum live OBS visual pipeline sync offset in milliseconds (`-100 ms`, `docs/architecture.md` §5.2).
pub const OBS_VISUAL_OFFSET_MIN_MS: f32 = -100.0;
/// Maximum live OBS visual pipeline sync offset in milliseconds (`+300 ms`, `docs/architecture.md` §5.2).
pub const OBS_VISUAL_OFFSET_MAX_MS: f32 = 300.0;

/// Clamps a manual SMF playback A/V offset to `[-200.0, +300.0]` ms, mapping `NaN` to `0.0`.
#[inline]
#[must_use]
pub fn clamp_manual_av_offset_ms(offset_ms: f32) -> f32 {
    if offset_ms.is_nan() {
        return 0.0;
    }
    let clamped = offset_ms.clamp(MANUAL_AV_OFFSET_MIN_MS, MANUAL_AV_OFFSET_MAX_MS);
    if clamped == 0.0 { 0.0 } else { clamped }
}

/// Steps a manual SMF playback A/V offset by `delta_ms` within `[-200.0, +300.0]` ms,
/// ignoring non-finite deltas.
#[inline]
#[must_use]
pub fn step_manual_av_offset_ms(current_ms: f32, delta_ms: f32) -> f32 {
    let base = clamp_manual_av_offset_ms(current_ms);
    if !delta_ms.is_finite() {
        base
    } else {
        clamp_manual_av_offset_ms(base + delta_ms)
    }
}

/// Clamps a live OBS visual offset to `[-100.0, +300.0]` ms, mapping `NaN` to `0.0`.
#[inline]
#[must_use]
pub fn clamp_obs_visual_offset_ms(offset_ms: f32) -> f32 {
    if offset_ms.is_nan() {
        return 0.0;
    }
    let clamped = offset_ms.clamp(OBS_VISUAL_OFFSET_MIN_MS, OBS_VISUAL_OFFSET_MAX_MS);
    if clamped == 0.0 { 0.0 } else { clamped }
}

/// Steps a live OBS visual offset by `delta_ms` within `[-100.0, +300.0]` ms,
/// ignoring non-finite deltas.
#[inline]
#[must_use]
pub fn step_obs_visual_offset_ms(current_ms: f32, delta_ms: f32) -> f32 {
    let base = clamp_obs_visual_offset_ms(current_ms);
    if !delta_ms.is_finite() {
        base
    } else {
        clamp_obs_visual_offset_ms(base + delta_ms)
    }
}

/// Formats an A/V or OBS sync offset in milliseconds as a compact signed label (e.g. `"0ms"`, `"+12ms"`, `"-15ms"`).
#[must_use]
pub fn format_offset_ms(offset_ms: f32) -> String {
    let rounded = if offset_ms.is_finite() {
        offset_ms.round() as i32
    } else {
        0
    };
    if rounded == 0 {
        String::from("0ms")
    } else {
        format!("{rounded:+}ms")
    }
}

/// Resolution presets for the separated zero-UI OBS [`ViewOnlyWindowView`].
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Deserialize, serde::Serialize,
)]
pub enum ViewOnlyPreset {
    /// 720p (`1280 × 720`).
    #[default]
    Hd720,
    /// Full HD (`1920 × 1080`).
    Fhd1080,
    /// Wide overlay strip (`1920 × 360`).
    Banner1920x360,
    /// Custom physical pixel width and height.
    Custom(u16, u16),
}

impl ViewOnlyPreset {
    /// Returns `(width, height)` in physical pixels for this preset.
    #[inline]
    #[must_use]
    pub const fn dimensions_px(self) -> (f32, f32) {
        match self {
            Self::Hd720 => (1280.0, 720.0),
            Self::Fhd1080 => (1920.0, 1080.0),
            Self::Banner1920x360 => (1920.0, 360.0),
            Self::Custom(w, h) => (w as f32, h as f32),
        }
    }

    /// Returns a compact human-readable label.
    #[inline]
    #[must_use]
    pub fn label(self) -> gpui::SharedString {
        match self {
            Self::Hd720 => "1280×720".into(),
            Self::Fhd1080 => "1920×1080".into(),
            Self::Banner1920x360 => "1920×360".into(),
            Self::Custom(w, h) => format!("{w}×{h}").into(),
        }
    }
}

/// Active Instrument selection loaded in Slot 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstrumentSelection {
    /// Built-in sampled grand piano (`BuiltInPianoProcessor`).
    BuiltInPiano,
    /// macOS AudioUnit v2 MusicDevice (`aumu`) identified by FourCC UID.
    AudioUnit {
        /// Stable `"type:sub:manu"` FourCC UID.
        uid: String,
        /// Display name.
        name: String,
        /// Vendor name.
        vendor: String,
    },
    /// VST3 instrument verified by the quarantine scanner.
    Vst3 {
        /// Stable VST3 audio class identifier.
        uid: String,
        /// Display name.
        name: String,
        /// Vendor name.
        vendor: String,
    },
}

impl InstrumentSelection {
    /// Returns the display label of the currently selected instrument.
    #[must_use]
    pub fn display_name(&self) -> String {
        match self {
            Self::BuiltInPiano => "Built-in Piano".to_owned(),
            Self::AudioUnit { name, vendor, .. } | Self::Vst3 { name, vendor, .. } => {
                if vendor.is_empty() {
                    name.clone()
                } else {
                    format!("{vendor}: {name}")
                }
            }
        }
    }
}

pub(crate) const DEMO_NAME: &str = "Demo: Nocturne in F";

pub(crate) const PC_KEY_START: u8 = 48;
pub(crate) const PC_KEYS: [&str; 29] = [
    "Z", "S", "X", "D", "C", "V", "G", "B", "H", "N", "J", "M", "Q", "2", "W", "3", "E", "R", "5",
    "T", "6", "Y", "7", "U", "I", "9", "O", "0", "P",
];

/// Maps a computer keyboard key to a MIDI pitch from C3 through E5.
#[must_use]
pub fn pc_key_to_midi_pitch(key: &str) -> Option<u8> {
    PC_KEYS
        .iter()
        .position(|k| k.eq_ignore_ascii_case(key))
        .map(|i| PC_KEY_START + i as u8)
}

pub(crate) enum OutputAction {
    CancelConnection,
    Route(Option<String>),
    Gain(msk_audio::OutputBus, u8),
    Mute(msk_audio::OutputBus, bool),
    Test(msk_audio::OutputBus),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SoundLevel {
    Piano,
    Reverb,
}

impl SoundLevel {
    fn command(self, instrument: &InstrumentSelection, percent: u8) -> Option<msk_audio::AudioCommand> {
        // Parameter zero belongs to the instrument and may mean anything in a plug-in.
        if self == Self::Piano && !matches!(instrument, InstrumentSelection::BuiltInPiano) {
            return None;
        }
        let (slot_id, param_id) = self.target();
        Some(msk_audio::AudioCommand::SetSlotParameter {
            slot_id,
            param_id,
            normalized_value: f64::from(percent) / 100.0,
        })
    }

    fn target(self) -> (usize, u32) {
        match self {
            Self::Piano => (0, msk_plugin::piano::PIANO_PARAM_VOLUME),
            Self::Reverb => (1, msk_plugin::REVERB_PARAM_WET),
        }
    }
}

fn submit_pc_event(
    audio: Option<&mut AudioEngineHandle>,
    held: &mut HeldMidi,
    event: TimestampedMidiEvent,
) -> Result<(), AudioError> {
    if let Some(handle) = audio {
        handle.push_live_midi(event)?;
    }
    held.apply(event);
    Ok(())
}

struct IndexedSong {
    playback: PreparedSmfPlayback,
    notes: SmfNoteIndex,
    minimap: NoteDensityMinimap,
    controls: msk_scene::StringControls,
    visible_parts: Vec<bool>,
    styles: Vec<Appearance>,
    visible_channels: u16,
}

impl IndexedSong {
    fn open(path: &std::path::Path) -> Result<Self, UiError> {
        let smf = load_smf_file(path)?;
        // midly can parse a file truncated just after MThd as a zero-track song.
        if smf.track_count == 0 {
            return Err(msk_midi::MidiError::SmfParse("no MIDI tracks found".into()).into());
        }
        Self::new(smf)
    }

    fn new(smf: LoadedSmf) -> Result<Self, UiError> {
        let mut controls = msk_scene::StringControls::default();
        for event in &smf.events {
            controls.push(event.time_us, event.event);
        }
        Ok(Self {
            controls,
            visible_parts: vec![true; smf.parts.as_slice().len()],
            styles: vec![Appearance::default(); smf.parts.as_slice().len()],
            visible_channels: smf
                .parts
                .as_slice()
                .iter()
                .fold(0, |mask, p| mask | p.channels),
            notes: smf.build_note_index(),
            minimap: compute_note_density_minimap(
                &smf.notes,
                smf.duration_us,
                MINIMAP_BUCKET_COUNT,
            )?,
            playback: PreparedSmfPlayback::from_smf(Arc::new(smf)),
        })
    }

    fn set_visibility(&mut self, index: Option<usize>) {
        match index {
            Some(i) => {
                let Some(visible) = self.visible_parts.get_mut(i) else {
                    return;
                };
                *visible = !*visible;
            }
            None => self.visible_parts.fill(true),
        }
        self.visible_channels = self
            .playback
            .smf
            .parts
            .as_slice()
            .iter()
            .zip(&self.visible_parts)
            .filter(|(_, shown)| **shown)
            .fold(0, |mask, (part, _)| mask | part.channels);
    }

    fn project_notes(&self, lo: u64, hi: u64, out: &mut Vec<ProjectableNote>) {
        let map = &self.playback.smf.parts;
        self.notes.for_each_overlapping(lo, hi, |note| {
            if let Some(index) = map.part_index(note.track_index, note.channel)
                && self.visible_parts[index]
            {
                out.push(ProjectableNote {
                    part_index: index as u16,
                    style: self.styles[index].style,
                    ..note.into()
                });
            }
        });
    }
}

/// Borrowed for one paint. Neither window owns the clock or consumes MIDI.
pub(crate) struct VisualFrame<'a> {
    pub config: &'a VisualizerConfig,
    pub song_notes: &'a [ProjectableNote],
    pub song_time: Option<u64>,
    pub visible_channels: u16,
    pub live_styles: &'a [Appearance],
    pub live_notes: &'a [msk_scene::LiveNoteSpan],
    pub live_time: u64,
    pub pedal: f32,
    pub timing: msk_scene::StringTiming<'a>,
}

/// Central `gpui` application entity coordinating audio, MIDI, recording, visualization, and windows.
pub struct AppController {
    clock: MonotonicClock,
    audio: Option<(AudioEngineHandle, CpalAudioStream)>,
    audio_device_name: String,
    broadcast: broadcast::Broadcast,
    pub(crate) audio_warning: Option<String>,
    sample_rate: u32,

    // Hardware MIDI & PC keyboard test input
    pub(crate) input_layout: InputLayout,
    master_pianos: std::collections::HashSet<PartId>,
    live_styles: Vec<Appearance>,
    input_writer: Option<InputWriter>,
    pub(crate) input_warning: Option<String>,
    midi_ports: Vec<MidiPortInfo>,
    inputs: Vec<LiveInput>,
    input_revision: u64,
    midi_wake_task: Option<Task<()>>,
    pc_held: HeldMidi,

    // Retrospective buffer, explicit recording, & crash-safe WAL
    recorder: RecordingWorker,
    crash_recovery: Option<CrashRecoveryInfo>,
    is_recording: bool,
    recording_notice: Option<(String, Task<()>)>,

    // SMF playback, minimap, speed & A-B loop
    song: Option<IndexedSong>,
    song_generation: u64,
    loaded_smf_name: String,
    smf_load: Option<Task<()>>,
    smf_open_error: Option<String>,
    requested_playing: Option<bool>,
    playback_speed: f64,
    ab_loop_a_us: Option<u64>,
    ab_loop_b_us: Option<u64>,
    ab_loop_enabled: bool,
    last_song_us: u64,
    manual_av_offset_ms: f32,
    obs_visual_offset_ms: f32,

    // Visualizer projection, live visual delay queue & pedal smoother
    timeline_running: bool,
    control_interval: Option<Duration>,
    capture_interval: Option<Duration>,
    control_scale: f32,
    visualizer_config: VisualizerConfig,
    audio_curve_preset: VelocityCurvePreset,
    visual_curve_preset: VelocityCurvePreset,
    delay_queue: LiveVisualDelayQueue,
    live_tracker: LiveNoteStateTracker,
    pedal_smoother: PedalSmoother,
    last_pedal_target: f32,
    hardware_scratch: Vec<TimestampedMidiEvent>,
    ready_visual_scratch: Vec<msk_scene::ScheduledVisualEvent>,
    visible_notes: Vec<ProjectableNote>,
    last_frame_us: u64,
    cached_telemetry: AudioTelemetrySnapshot,

    // Instrument & FX rack state
    available_au_instruments: Arc<[PluginDescriptor]>,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    vst3_catalog: Vst3Catalog,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    vst3_editor: Option<msk_plugin::Vst3EditorHandle>,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    editor_poll: Option<Task<()>>,
    selected_instrument: InstrumentSelection,
    piano_volume: u8,
    monitor_volume: Option<u8>,
    reverb_mix: u8,
    reverb_enabled: bool,
    high_pdc_fx_added: bool,
    live_bypass_high_pdc: bool,

    // Multi-window OBS ViewOnly & HUD controls
    capture: CaptureSettings,
    capture_writer: Option<async_channel::Sender<CaptureSettings>>,
    capture_size: Option<CaptureSize>,
    shadow_disabled: bool,
    opening_view_only: bool,
    view_only_window: Option<WindowHandle<ViewOnlyWindowView>>,
    hud_hidden: bool,
    status_message: String,
    _app_nap_guard: Option<AppNapGuard>,
    _background_tasks: Vec<Task<()>>,
}

impl AppController {
    /// Creates and initializes a fully wired [`AppController`] entity inside `gpui`.
    ///
    /// Automatically starts the audio engine (with Built-in Piano + Built-in Reverb),
    /// checks for a previous crash-recovery WAL, scans macOS AUv2 instruments,
    /// enumerates hardware MIDI ports, and loads `initial_midi_path` (or the built-in demo song).
    pub fn new(initial_midi_path: Option<PathBuf>, cx: &mut App) -> Result<Entity<Self>, UiError> {
        let clock = MonotonicClock::new();
        let (start, audio_warning) = crate::audio_preferences::start(clock);
        let (audio, audio_device_name, cached_telemetry) = match start {
            Ok((handle, stream)) => {
                let name = stream.device_name.clone();
                let telemetry = handle.telemetry_snapshot();
                (Some((handle, stream)), name, telemetry)
            }
            Err(err) => (
                None,
                format!("Offline ({err})"),
                AudioTelemetry::new(0, 0).snapshot(),
            ),
        };
        let online = audio.is_some();

        // Enumerate MIDI input ports without failing startup if none exist.
        let midi_ports = list_input_ports().unwrap_or_default();
        let (recorder, updates) = RecordingWorker::start(None, RECORDINGS_DIR.into())?;

        let (capture, capture_writer) = CaptureSettings::load(cx);
        let now_us = clock.now_us();
        // Name computer-keyboard takes even when no hardware layout is restored.
        let input_layout = InputLayout::default();
        recorder.set_input_layout(&input_layout, now_us)?;

        let mut controller = Self {
            clock,
            audio,
            audio_device_name,
            broadcast: Default::default(),
            audio_warning,
            sample_rate: cached_telemetry.sample_rate,
            input_layout,
            master_pianos: Default::default(),
            live_styles: Vec::new(),
            input_writer: None,
            input_warning: None,
            midi_ports,
            inputs: Vec::new(),
            input_revision: 0,
            midi_wake_task: None,
            pc_held: HeldMidi::default(),
            recorder,
            crash_recovery: None,
            is_recording: false,
            recording_notice: None,
            song: None,
            song_generation: 0,
            loaded_smf_name: String::from("No MIDI Loaded"),
            smf_load: None,
            smf_open_error: None,
            requested_playing: None,
            playback_speed: 1.0,
            ab_loop_a_us: None,
            ab_loop_b_us: None,
            ab_loop_enabled: false,
            last_song_us: 0,
            manual_av_offset_ms: 0.0,
            obs_visual_offset_ms: 0.0,
            timeline_running: false,
            control_interval: None,
            capture_interval: None,
            control_scale: 1.0,
            visualizer_config: VisualizerConfig::default(),
            audio_curve_preset: VelocityCurvePreset::Linear,
            visual_curve_preset: VelocityCurvePreset::Linear,
            delay_queue: LiveVisualDelayQueue::default(),
            live_tracker: LiveNoteStateTracker::new(),
            pedal_smoother: PedalSmoother::default(),
            last_pedal_target: 0.0,
            hardware_scratch: Vec::with_capacity(256),
            ready_visual_scratch: Vec::with_capacity(256),
            visible_notes: Vec::with_capacity(512),
            last_frame_us: now_us,
            cached_telemetry,
            available_au_instruments: Arc::from([]),
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            vst3_catalog: Vst3Catalog::default(),
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            vst3_editor: None,
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            editor_poll: None,
            selected_instrument: InstrumentSelection::BuiltInPiano,
            piano_volume: msk_plugin::piano::DEFAULT_VOLUME_PERCENT,
            monitor_volume: None,
            reverb_mix: msk_plugin::reverb::DEFAULT_WET_PERCENT,
            reverb_enabled: online,
            high_pdc_fx_added: false,
            live_bypass_high_pdc: false,
            capture,
            capture_writer,
            capture_size: None,
            shadow_disabled: false,
            opening_view_only: false,
            view_only_window: None,
            hud_hidden: false,
            status_message: String::new(),
            _app_nap_guard: None,
            _background_tasks: Vec::new(),
        };

        if initial_midi_path.is_none() {
            controller.load_demo_song_internal()?;
        }
        controller.status_message = if let Some(warning) = &controller.audio_warning {
            warning.clone()
        } else if online {
            String::from("Ready to play")
        } else {
            controller.audio_device_name.clone()
        };
        let entity = cx.new(move |cx| {
            cx.observe_self(Self::wake_timeline).detach();
            controller
                ._background_tasks
                .push(spawn_recording_task(updates, cx));
            controller
                ._background_tasks
                .push(spawn_maintenance_task(cx));
            if let Some(path) = initial_midi_path {
                controller.load_smf_from_path(path, cx);
            }
            controller.restore_inputs(cx);
            cx.notify();
            controller
        });

        // Keep the controller alive until the last window closes. GPUI awaits
        // completion asynchronously; the main thread never joins the disk worker.
        let owner = entity.clone();
        cx.on_app_quit(move |cx| {
            let (done, collector, settings) = owner.update(cx, |controller, cx| {
                controller.inputs.clear();
                controller.release_pc_keys(cx);
                #[cfg(any(target_os = "macos", target_os = "windows"))]
                controller.clear_vst3_editor();
                let collector = controller.audio.take().map(|(handle, stream)| {
                    drop(handle);
                    let worker = stream.stop();
                    cx.background_spawn(async move {
                        let _ = worker.join();
                    })
                });
                if let Err(err) = controller.recorder.shutdown(controller.clock.now_us()) {
                    controller.status_message = err.to_string();
                }
                let settings = controller.input_writer.take().map(InputWriter::finish);
                (controller.recorder.completion(), collector, settings)
            });
            async move {
                if let Some(worker) = collector {
                    worker.await;
                }
                #[cfg(any(target_os = "macos", target_os = "windows"))]
                msk_plugin::service_vst3_instances();
                let _ = done.recv().await;
                if let Some(writer) = settings {
                    writer.await;
                }
            }
        })
        .detach();
        Ok(entity)
    }

    // Only commit UI state after the audio command has been accepted.
    fn send_audio(
        &mut self,
        cx: &mut Context<Self>,
        send: impl FnOnce(&mut AudioEngineHandle) -> Result<(), AudioError>,
    ) -> bool {
        let result = self
            .audio
            .as_mut()
            .ok_or(AudioError::Offline)
            .and_then(|(handle, _)| send(handle));
        if let Err(err) = result {
            self.status_message = err.to_string();
            cx.notify();
            return false;
        }
        true
    }

    pub(crate) fn observe_control_display(&mut self, window: &gpui::Window, cx: &App) {
        self.control_interval = window.refresh_interval(cx);
        self.control_scale = window.scale_factor();
    }

    // Both windows read the same MIDI/CC64 state. Prioritize the capture
    // display's expected presentation time while broadcasting.
    fn presentation_lead_us(&self) -> u64 {
        self.capture_interval
            .or(self.control_interval)
            .filter(|interval| !interval.is_zero())
            .map_or(8_333, |interval| interval.as_micros() as u64)
    }

    /// Requested state for the transport controls until the audio engine acknowledges it.
    #[must_use]
    pub fn playing_requested(&self) -> bool {
        self.requested_playing
            .unwrap_or(self.cached_telemetry.is_playing)
    }

    /// Pending commands keep the timeline awake even before the first playing block.
    #[must_use]
    pub fn needs_animation(&self) -> bool {
        self.requested_playing.is_some()
            || self.monitor_status().is_some_and(|s| s.pending)
            || self.cached_telemetry.is_playing
            || !self.delay_queue.is_empty()
            || !self.live_tracker.spans().is_empty()
            || (self.pedal_smoother.value() - self.last_pedal_target).abs() > 0.002
    }

    // The two display links may run at different refresh rates or stop independently.
    // Sample one timeline at up to 240 Hz and let GPUI coalesce dirty views at VSync.
    fn wake_timeline(&mut self, cx: &mut Context<Self>) {
        if self.timeline_running || !self.needs_animation() {
            return;
        }
        self.advance_timeline();
        self.timeline_running = self.needs_animation();
        if !self.timeline_running {
            return;
        }
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_micros(4_167))
                    .await;
                let active = this.update(cx, |controller, cx| {
                    controller.advance_timeline();
                    controller.timeline_running = controller.needs_animation();
                    cx.notify();
                    controller.timeline_running
                });
                if !matches!(active, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn advance_timeline(&mut self) {
        let now_us = self.clock.now_us();
        let dt_sec = ((now_us.saturating_sub(self.last_frame_us)) as f32 * 1e-6).clamp(0.0, 0.1);
        self.last_frame_us = now_us;

        let telemetry = self.telemetry();
        if let Some((handle, _)) = &self.audio
            && handle.commands_applied(&telemetry)
        {
            self.requested_playing = None;
        }
        self.cached_telemetry = telemetry;
        self.refresh_app_nap_guard();

        // Drain live visual delay queue aligned with (buffer + driver + effective PDC - GPU + OBS).
        self.ready_visual_scratch.clear();
        self.delay_queue
            .drain_ready(now_us, &mut self.ready_visual_scratch);
        for ev in self.ready_visual_scratch.drain(..) {
            self.live_tracker.apply_event(ev);
        }

        let span_us = (f64::from(self.visualizer_config.time_span_sec) * 1_000_000.0) as u64;
        let tail_us = if self.visualizer_config.note_style == msk_scene::NoteStyle::LightStrings {
            msk_scene::TAIL_US
        } else {
            0
        };
        let prune_cutoff = now_us.saturating_sub(span_us.max(tail_us).saturating_add(50_000));
        self.live_tracker.prune_before(prune_cutoff);

        let mut cc64 = self.live_tracker.visible_sustain(self.input_layout.visible_channels());
        self.visible_notes.clear();
        if self.requested_playing.is_none() {
            self.last_song_us = telemetry.song_position_us;
            if telemetry.is_playing
                && let Some(song) = &self.song
            {
                self.last_song_us = compute_smf_visual_time_us(
                    telemetry.anchor_song_us,
                    telemetry.callback_anchor_us,
                    now_us.saturating_add(self.presentation_lead_us()),
                    telemetry.playback_speed,
                    telemetry.total_output_latency_us(),
                    (f64::from(self.manual_av_offset_ms) * 1_000.0).round() as i64,
                );
                let t = self.last_song_us;
                let (lo, hi) = match self.visualizer_config.flow_mode {
                    FlowMode::Rising => (t.saturating_sub(span_us), t),
                    FlowMode::Falling => (t, t.saturating_add(span_us)),
                };
                // The horizon light outlives the physical bar, including in falling mode.
                let release_lo =
                    t.saturating_sub((tail_us as f64 * telemetry.playback_speed) as u64);
                song.project_notes(lo.min(release_lo), hi, &mut self.visible_notes);
                cc64 = cc64.max(
                    song.playback
                        .chase_index
                        .sustain_for_channels(t, song.visible_channels),
                );
            }
        }
        self.last_pedal_target = f32::from(cc64) / 127.0;
        self.pedal_smoother.update_cc64(cc64, dt_sec);
    }

    pub(crate) fn visual_frame(&self) -> VisualFrame<'_> {
        VisualFrame {
            config: &self.visualizer_config,
            song_notes: &self.visible_notes,
            song_time: (self.requested_playing.is_none() && self.cached_telemetry.is_playing)
                .then_some(self.last_song_us),
            visible_channels: self.input_layout.visible_channels(),
            live_styles: &self.live_styles,
            live_notes: self.live_tracker.spans(),
            live_time: self.last_frame_us,
            pedal: self.pedal_smoother.value(),
            timing: msk_scene::StringTiming {
                song: self.song.as_ref().map(|song| &song.controls),
                live: Some(self.live_tracker.controls()),
                computer: Some(self.live_tracker.computer_controls()),
                speed: self.cached_telemetry.playback_speed,
            },
        }
    }

    /// Refreshes transport telemetry while the visual clock is asleep.
    pub fn run_maintenance(&mut self) {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if msk_plugin::service_vst3_instances()
            && let Some((handle, _)) = &mut self.audio
            && let Err(err) =
                handle.send_command(msk_audio::AudioCommand::RefreshSlotLatency { slot_id: 0 })
        {
            self.status_message = format!("Could not refresh VST3 latency. {err}");
        }
        if !self.timeline_running {
            self.cached_telemetry = self.telemetry();
            self.refresh_app_nap_guard();
        }
    }

    /// Sends PC keyboard input through its separate audio and recording endpoints.
    fn ingest_live_midi_event(&mut self, event: TimestampedMidiEvent) {
        let audio = self.audio.as_mut().map(|(handle, _)| handle);
        if let Err(err) = submit_pc_event(audio, &mut self.pc_held, event) {
            self.status_message = err.to_string();
            return;
        }
        if let Err(err) = self.recorder.push_pc(event) {
            self.status_message = err.to_string();
        }
        self.draw_live_event(event);
    }

    fn draw_live_event(&mut self, event: TimestampedMidiEvent) {
        let snap = self.telemetry();
        // With no audio stream all latency terms are zero. Keep visual input and recording live.
        let sr = snap.sample_rate.max(1);
        if let Ok(timing) = LiveSyncTiming::new(
            sr,
            snap.buffer_frames,
            snap.driver_out_latency_frames,
            snap.effective_pdc_samples,
            self.presentation_lead_us(),
            self.obs_visual_offset_ms,
        ) {
            if self.delay_queue.push(event, &timing).is_err() {
                let port = self.delay_queue.busiest_port().unwrap_or(event.port_id);
                self.delay_queue
                    .discard_port(port, self.clock.now_us(), &mut self.live_tracker);
                if port != event.port_id {
                    let _ = self.delay_queue.push(event, &timing);
                }
                self.status_message = format!("Live visual queue overflow on input {port}");
            }
        }
    }

    // -------------------------------------------------------------------------
    // PC Keyboard Test Input
    // -------------------------------------------------------------------------

    /// Handles a PC keyboard piano note-on (deduplicated against OS key repeat).
    pub fn pc_key_note_on(&mut self, pitch: u8, cx: &mut Context<Self>) {
        if self.pc_held.key_down(0, pitch) {
            return;
        }
        let now_us = self.clock.now_us();
        let ev = TimestampedMidiEvent::note_on(now_us, 0, pitch, 96, 0, EVENT_FLAG_LIVE_INPUT);
        self.ingest_live_midi_event(ev);
        cx.notify();
    }

    /// Handles a PC keyboard piano note-off.
    pub fn pc_key_note_off(&mut self, pitch: u8, cx: &mut Context<Self>) {
        if !self.pc_held.key_down(0, pitch) {
            return;
        }
        let now_us = self.clock.now_us();
        let ev = TimestampedMidiEvent::note_off(now_us, 0, pitch, 48, 0, EVENT_FLAG_LIVE_INPUT);
        self.ingest_live_midi_event(ev);
        cx.notify();
    }

    /// Sets PC keyboard sustain test pedal (`CC64 = 127` when `down`, `0` when released).
    pub fn pc_set_sustain(&mut self, down: bool, cx: &mut Context<Self>) {
        if self.pc_held.sustain_down(0) == down {
            return;
        }
        let now_us = self.clock.now_us();
        let val = if down { 127 } else { 0 };
        let ev = TimestampedMidiEvent::control_change(
            now_us,
            0,
            CC_SUSTAIN,
            val,
            0,
            EVENT_FLAG_LIVE_INPUT,
        );
        self.ingest_live_midi_event(ev);
        cx.notify();
    }

    /// Releases PC input when the control window loses keyboard focus.
    pub fn release_pc_keys(&mut self, cx: &mut Context<Self>) {
        // Apply each release to the real state only when audio accepts it.
        let now = self.clock.now_us();
        self.pc_held
            .clone()
            .release(now, 0, |ev| self.ingest_live_midi_event(ev));
        cx.notify();
    }

    // -------------------------------------------------------------------------
    // Transport, SMF, Seek, Speed & A-B Loop
    // -------------------------------------------------------------------------

    /// Loads the built-in expressive polyphonic piano demo SMF.
    pub fn load_demo_song(&mut self, cx: &mut Context<Self>) {
        self.smf_load = None;
        self.smf_open_error = None;
        match self.load_demo_song_internal() {
            Ok(()) => {
                self.status_message = String::from("Demo song loaded");
            }
            Err(err) => {
                self.status_message = format!("Demo load error: {err}");
            }
        }
        cx.notify();
    }

    fn load_demo_song_internal(&mut self) -> Result<(), UiError> {
        let smf = generate_expressive_piano_demo()?;
        self.install_loaded_smf(IndexedSong::new(smf)?, DEMO_NAME.to_owned())
    }

    pub(crate) fn smf_loading(&self) -> bool {
        self.smf_load.is_some()
    }

    pub(crate) fn smf_open_error(&self) -> Option<&str> {
        self.smf_open_error.as_deref()
    }

    pub(crate) fn dismiss_smf_error(&mut self, cx: &mut Context<Self>) {
        self.smf_open_error = None;
        cx.notify();
    }

    pub(crate) fn open_midi_selection(
        &mut self,
        selection: Result<PathBuf, String>,
        cx: &mut Context<Self>,
    ) {
        match selection {
            Ok(path) => self.load_smf_from_path(path, cx),
            Err(message) => {
                self.smf_load = None;
                self.smf_open_error = Some(message);
                cx.notify();
            }
        }
    }

    /// Reads and indexes a Standard MIDI File while the current song keeps playing.
    pub fn load_smf_from_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let label = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        self.smf_open_error = None;
        let load = cx.background_spawn(async move { IndexedSong::open(&path) });
        // Dropping the previous GPUI task cancels its continuation, even if the
        // underlying disk read has already started. Only the latest choice installs.
        self.smf_load = Some(cx.spawn(async move |this, cx| {
            let result = load.await;
            let _ = this.update(cx, |controller, cx| {
                controller.smf_load = None;
                match result.and_then(|song| controller.install_loaded_smf(song, label.clone())) {
                    Ok(()) => controller.status_message = format!("Loaded MIDI · {label}"),
                    Err(err) => {
                        let mut message = format!("Cannot open {label} — {err}");
                        // Only a failed launch without any song needs a fallback.
                        if controller.song.is_none() {
                            match controller.load_demo_song_internal() {
                                Ok(()) => message.push_str(". Loaded demo"),
                                Err(e) => message.push_str(&format!(". Demo failed: {e}")),
                            }
                        }
                        controller.smf_open_error = Some(message);
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn install_loaded_smf(&mut self, mut song: IndexedSong, name: String) -> Result<(), UiError> {
        song.inherit_styles(&self.input_layout, &self.live_styles);
        if let Some((handle, _)) = &mut self.audio {
            handle.load_prepared_smf(song.playback.clone())?;
            self.requested_playing = Some(false);
        }
        self.song = Some(song);
        self.song_generation = self.song_generation.wrapping_add(1);
        self.visible_notes.clear();
        self.loaded_smf_name = name;
        self.ab_loop_a_us = None;
        self.ab_loop_b_us = None;
        self.ab_loop_enabled = false;
        self.last_song_us = 0;
        Ok(())
    }

    /// Toggles SMF Play / Pause.
    pub fn toggle_play_pause(&mut self, cx: &mut Context<Self>) {
        let next = !self.playing_requested();
        let rewind = next
            && self.song.as_ref().is_some_and(|song| {
                self.last_song_us >= song.playback.smf.duration_us.saturating_sub(50_000)
            });
        if !self.send_audio(cx, |handle| {
            if rewind {
                handle.rewind_and_set_playing(next)
            } else {
                handle.set_playing(next)
            }
        }) {
            return;
        }
        if rewind {
            self.last_song_us = 0;
        }
        self.requested_playing = Some(next);
        self.refresh_app_nap_guard();
        self.status_message = if next {
            format!(
                "Playing {} ({:.2}x)",
                self.loaded_smf_name, self.playback_speed
            )
        } else {
            String::from("Paused")
        };
        cx.notify();
    }

    /// Stops playback and returns playhead to `0:00` with MIDI State Chase.
    pub fn stop_playback(&mut self, cx: &mut Context<Self>) {
        if !self.send_audio(cx, |handle| handle.rewind_and_set_playing(false)) {
            return;
        }
        self.requested_playing = Some(false);
        self.last_song_us = 0;
        self.refresh_app_nap_guard();
        self.status_message = String::from("Stopped at the beginning");
        cx.notify();
    }

    /// Emergency all-sound-off Panic (resets every plugin slot and active note).
    pub fn panic(&mut self, cx: &mut Context<Self>) {
        self.drain_hardware_midi_ring();
        if !self.send_audio(cx, AudioEngineHandle::panic) {
            return;
        }
        for input in &mut self.inputs {
            input.held = HeldMidi::default();
        }
        self.live_tracker.clear();
        self.delay_queue.clear();
        self.pc_held = HeldMidi::default();
        self.pedal_smoother.reset();
        self.last_pedal_target = 0.0;
        self.requested_playing = Some(false);
        self.refresh_app_nap_guard();
        self.status_message = String::from("All notes silenced");
        cx.notify();
    }

    /// Seeks to normalized song position `ratio` in `[0.0, 1.0]` with click-free MIDI State Chase.
    pub fn seek_to_ratio(&mut self, ratio: f32, cx: &mut Context<Self>) {
        let Some(ref song) = self.song else {
            return;
        };
        let clamped = ratio.clamp(0.0, 1.0);
        let target_us =
            ((song.playback.smf.duration_us as f64) * f64::from(clamped)).round() as u64;
        self.seek_to_us(target_us, cx);
    }

    /// Seeks to exact microsecond position `target_us` with click-free MIDI State Chase.
    pub fn seek_to_us(&mut self, target_us: u64, cx: &mut Context<Self>) {
        if !self.send_audio(cx, |handle| handle.seek_us(target_us)) {
            return;
        }
        self.last_song_us = target_us;
        self.requested_playing = Some(self.playing_requested());
        self.status_message = format!("Seek (MIDI State Chase) → {}", format_time_us(target_us));
        cx.notify();
    }

    /// Sets SMF playback speed multiplier (`0.25..=2.0`).
    pub fn set_playback_speed(&mut self, speed: f64, cx: &mut Context<Self>) {
        let clamped = speed.clamp(0.25, 2.0);
        if !self.send_audio(cx, |handle| handle.set_playback_speed(clamped)) {
            return;
        }
        self.playback_speed = clamped;
        self.status_message = format!("Playback speed: {clamped:.2}x");
        cx.notify();
    }

    /// Sets the manual SMF playback A/V sync offset (`-200.0..=+300.0` ms, PRD §4.3.2).
    pub fn set_manual_av_offset_ms(&mut self, offset_ms: f32, cx: &mut Context<Self>) {
        self.manual_av_offset_ms = clamp_manual_av_offset_ms(offset_ms);
        self.status_message = format!(
            "Playback A/V Offset: {}",
            format_offset_ms(self.manual_av_offset_ms)
        );
        cx.notify();
    }

    /// Steps the manual SMF playback A/V sync offset by `delta_ms` (`-200.0..=+300.0` ms).
    pub fn adjust_manual_av_offset_ms(&mut self, delta_ms: f32, cx: &mut Context<Self>) {
        let next = step_manual_av_offset_ms(self.manual_av_offset_ms, delta_ms);
        self.set_manual_av_offset_ms(next, cx);
    }

    /// Resets the manual SMF playback A/V sync offset to `0.0` ms.
    pub fn reset_manual_av_offset_ms(&mut self, cx: &mut Context<Self>) {
        self.set_manual_av_offset_ms(0.0, cx);
    }

    /// Sets the live OBS visual pipeline sync offset (`-100.0..=+300.0` ms, `docs/architecture.md` §5.2).
    pub fn set_obs_visual_offset_ms(&mut self, offset_ms: f32, cx: &mut Context<Self>) {
        self.obs_visual_offset_ms = clamp_obs_visual_offset_ms(offset_ms);
        self.status_message = format!(
            "OBS Visual Offset: {}",
            format_offset_ms(self.obs_visual_offset_ms)
        );
        cx.notify();
    }

    /// Steps the live OBS visual pipeline sync offset by `delta_ms` (`-100.0..=+300.0` ms).
    pub fn adjust_obs_visual_offset_ms(&mut self, delta_ms: f32, cx: &mut Context<Self>) {
        let next = step_obs_visual_offset_ms(self.obs_visual_offset_ms, delta_ms);
        self.set_obs_visual_offset_ms(next, cx);
    }

    /// Resets the live OBS visual pipeline sync offset to `0.0` ms.
    pub fn reset_obs_visual_offset_ms(&mut self, cx: &mut Context<Self>) {
        self.set_obs_visual_offset_ms(0.0, cx);
    }

    /// Marks A-B loop start point A at the current playhead.
    pub fn set_loop_a(&mut self, cx: &mut Context<Self>) {
        let pos = self.current_song_us();
        let end = self.ab_loop_b_us.filter(|&b| b > pos);
        if !self.apply_ab_loop(Some(pos), end, end.is_some() && self.ab_loop_enabled, cx) {
            return;
        }
        self.status_message = format!("Loop A set at {}", format_time_us(pos));
        cx.notify();
    }

    /// Marks A-B loop end point B at the current playhead and activates loop when `A < B`.
    pub fn set_loop_b(&mut self, cx: &mut Context<Self>) {
        let pos = self.current_song_us();
        let a = self.ab_loop_a_us.unwrap_or(0);
        if pos > a {
            if !self.apply_ab_loop(Some(a), Some(pos), true, cx) {
                return;
            }
            self.status_message = format!(
                "A-B Loop ON: {} → {}",
                format_time_us(a),
                format_time_us(pos)
            );
        } else {
            self.status_message = String::from("Loop B must be after Loop A");
        }
        cx.notify();
    }

    /// Toggles the A-B loop ON/OFF (if no points are set, defaults to 25%..75% of song).
    pub fn toggle_ab_loop(&mut self, cx: &mut Context<Self>) {
        let (a, b, enabled) = match self.ab_loop_state() {
            (Some(a), Some(b), enabled) => (a, b, !enabled),
            _ => {
                let duration = self.song_duration_us();
                if duration <= 1_000_000 {
                    return;
                }
                (duration / 4, (duration * 3) / 4, true)
            }
        };
        if !self.apply_ab_loop(Some(a), Some(b), enabled, cx) {
            return;
        }
        self.status_message = if self.ab_loop_enabled {
            String::from("A-B Loop enabled")
        } else {
            String::from("A-B Loop disabled")
        };
        cx.notify();
    }

    /// Clears the A-B loop markers.
    pub fn clear_ab_loop(&mut self, cx: &mut Context<Self>) {
        if !self.apply_ab_loop(None, None, false, cx) {
            return;
        }
        self.status_message = String::from("A-B Loop cleared");
        cx.notify();
    }

    fn apply_ab_loop(
        &mut self,
        start: Option<u64>,
        end: Option<u64>,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let range = start
            .zip(end)
            .and_then(|(a, b)| AbLoopRange::new(a, b, enabled).ok());
        if !self.send_audio(cx, |handle| handle.set_ab_loop(range)) {
            return false;
        }
        self.ab_loop_a_us = start;
        self.ab_loop_b_us = end;
        self.ab_loop_enabled = enabled;
        true
    }

    // -------------------------------------------------------------------------
    // Recording, Retrospective Capture & Crash Recovery
    // -------------------------------------------------------------------------

    /// Starts or stops explicit recording. The worker exports completed takes.
    pub fn toggle_recording(&mut self, cx: &mut Context<Self>) {
        let next = !self.is_recording;
        match self.recorder.set_recording_at(next, self.clock.now_us()) {
            Ok(()) => {
                self.is_recording = next;
                self.refresh_app_nap_guard();
                self.status_message = if next {
                    "Recording live MIDI…"
                } else {
                    "Saving recording..."
                }
                .into();
            }
            Err(err) => self.status_message = err.to_string(),
        }
        cx.notify();
    }

    /// Cut by the live input clock, independent of transport and playback speed.
    pub(crate) fn save_recent(&mut self, cx: &mut Context<Self>) {
        let message = match self.recorder.save_recent(self.clock.now_us()) {
            Ok(()) => "Saving last 2 minutes…".into(),
            Err(err) => err.to_string(),
        };
        self.recording_status(message, cx);
        cx.notify();
    }

    pub(crate) fn recording_notice(&self) -> Option<&str> {
        self.recording_notice.as_ref().map(|(msg, _)| msg.as_str())
    }

    fn recording_status(&mut self, message: String, cx: &mut Context<Self>) {
        self.status_message = message;
        if self.hud_hidden {
            let clear = cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(4)).await;
                let _ = this.update(cx, |ctrl, cx| {
                    ctrl.recording_notice = None;
                    cx.notify();
                });
            });
            self.recording_notice = Some((self.status_message.clone(), clear));
        }
    }

    /// Exports the most recent take without blocking the main thread.
    pub fn save_retrospective_take(&mut self, cx: &mut Context<Self>) {
        if let Err(err) = self.recorder.save_retrospective() {
            self.status_message = err.to_string();
            cx.notify();
        }
    }

    /// Keeps the banner until the worker confirms publication and WAL deletion.
    pub fn recover_crash_wal(&mut self, cx: &mut Context<Self>) {
        if let Some(info) = &self.crash_recovery
            && let Err(err) = self.recorder.recover(info)
        {
            self.status_message = err.to_string();
            cx.notify();
        }
    }

    /// Explicitly discards the indicated recovery file.
    pub fn discard_crash_recovery(&mut self, cx: &mut Context<Self>) {
        if let Some(info) = &self.crash_recovery
            && let Err(err) = self.recorder.discard(info)
        {
            self.status_message = err.to_string();
            cx.notify();
        }
    }

    // -------------------------------------------------------------------------
    // Audio output, instrument & FX rack
    // -------------------------------------------------------------------------

    pub(crate) fn hardware_midi_connected(&self) -> bool {
        !self.inputs.is_empty()
    }

    pub(crate) fn sound_level(&self, level: SoundLevel) -> u8 {
        match level {
            SoundLevel::Piano if matches!(self.selected_instrument, InstrumentSelection::Vst3 { .. }) => {
                self.monitor_volume.unwrap_or(self.piano_volume)
            }
            SoundLevel::Piano => self.piano_volume,
            SoundLevel::Reverb => self.reverb_mix,
        }
    }

    pub(crate) fn set_sound_level(
        &mut self,
        level: SoundLevel,
        percent: u8,
        cx: &mut Context<Self>,
    ) {
        let percent = percent.min(100);
        if percent == self.sound_level(level) {
            return;
        }
        if level == SoundLevel::Piano
            && let Some(status) = self.monitor_status()
        {
            if status.split
                && !status.pending
                && self.send_audio(cx, |handle| {
                    handle.set_monitor_volume(f64::from(percent) / 100.0)
                })
            {
                self.monitor_volume = Some(percent);
                cx.notify();
            }
            return;
        }
        let Some(command) = level.command(&self.selected_instrument, percent) else {
            return;
        };
        if self.send_audio(cx, |handle| handle.send_command(command)) {
            match level {
                SoundLevel::Piano => self.piano_volume = percent,
                SoundLevel::Reverb => self.reverb_mix = percent,
            }
            cx.notify();
        }
    }

    pub(crate) fn monitor_status(&self) -> Option<msk_audio::MonitorStatus> {
        if !matches!(self.selected_instrument, InstrumentSelection::Vst3 { .. }) {
            return None;
        }
        self.audio
            .as_ref()
            .map(|(handle, _)| handle.monitor_status())
    }

    pub(crate) fn master_piano(&self, id: &PartId) -> bool {
        self.master_pianos.contains(id)
    }

    pub(crate) fn toggle_master_piano(&mut self, id: &PartId, cx: &mut Context<Self>) {
        if !self
            .monitor_status()
            .is_some_and(|s| !s.pending && !s.split)
            || self.input_layout.parts.len() < 2
            || !self.input_layout.parts.iter().any(|p| &p.id == id)
        {
            return;
        }
        if !self.master_pianos.remove(id) {
            self.master_pianos.insert(id.clone());
        }
        cx.notify();
    }

    pub(crate) fn master_piano_count(&self) -> usize {
        if self.input_layout.parts.len() < 2 {
            return 0;
        }
        self.input_layout
            .parts
            .iter()
            .filter(|p| self.master_piano(&p.id))
            .count()
    }

    pub(crate) fn set_split_monitor(&mut self, split: bool, cx: &mut Context<Self>) {
        let Some(status) = self.monitor_status() else {
            return;
        };
        if status.pending || status.split == split {
            return;
        }
        let volume = f64::from(self.sound_level(SoundLevel::Piano)) / 100.0;
        let rate = self.sample_rate;
        let routes = piano_routes(&self.input_layout, &self.master_pianos);
        if self.send_audio(cx, |handle| {
            if !split || routes.is_empty() {
                return handle.set_split_monitor(split, volume);
            }
            let mut parts = Vec::with_capacity(routes.len());
            for (channel, _) in routes {
                let mut piano = Box::new(BuiltInPianoProcessor::new());
                piano.prepare(f64::from(rate), MAX_PLUGIN_BLOCK_FRAMES)?;
                let mut arena =
                    msk_audio::SlotArena::new(rate, msk_audio::DEFAULT_PDC_WARNING_THRESHOLD_MS);
                arena.insert_slot(0, Box::new(PluginSlot::new(piano)), None)?;
                parts.push((channel, arena));
            }
            handle.start_split_monitor_with_parts(volume, parts)
        }) {
            self.wake_timeline(cx);
            cx.notify();
        }
    }

    fn instrument_change_blocked(&mut self, cx: &mut Context<Self>) -> bool {
        if self.monitor_status().is_some_and(|s| s.pending || s.split) {
            self.status_message = "Wait for Direct monitoring before changing instruments.".into();
            cx.notify();
            return true;
        }
        false
    }

    pub(crate) fn audio_settings(&self) -> Option<OutputSettings> {
        self.audio.as_ref().map(|(_, stream)| stream.settings())
    }

    pub(crate) fn driver_latency_known(&self) -> bool {
        self.audio
            .as_ref()
            .is_some_and(|(_, output)| output.hardware_latency_error.is_none())
    }

    pub(crate) fn apply_audio_settings(
        &mut self,
        settings: &OutputSettings,
        cx: &mut Context<Self>,
    ) -> Result<(), UiError> {
        let changed_rate = self.sample_rate != settings.sample_rate;
        let mut warning = None;
        if let Some((handle, stream)) = &mut self.audio {
            stream.switch_output(settings, self.clock, |arena| {
                // This callback configures a freshly built default instrument rack.
                for (level, percent) in [
                    (SoundLevel::Piano, self.piano_volume),
                    (SoundLevel::Reverb, self.reverb_mix),
                ] {
                    let (slot, param) = level.target();
                    arena.set_slot_parameter(slot, param, f64::from(percent) / 100.0);
                }
                arena.set_slot_bypass(1, !self.reverb_enabled);
                if self.high_pdc_fx_added {
                    let mut fx = Box::new(SimulatedHighPdcFxProcessor::new(
                        DEFAULT_SIMULATED_PDC_SAMPLES,
                    ));
                    fx.prepare(f64::from(settings.sample_rate), MAX_PLUGIN_BLOCK_FRAMES)?;
                    arena.insert_slot(2, Box::new(PluginSlot::new(fx)), None)?;
                }
                arena.set_live_bypass_high_pdc(self.live_bypass_high_pdc);
                Ok(())
            })?;
            if changed_rate {
                // Restore pedal and controller state at the paused playhead.
                let position = handle.telemetry_snapshot().song_position_us;
                if let Err(err) = handle.seek_us(position) {
                    warning = Some(format!("Output active. Cannot restore controllers ({err})"));
                }
            }
        } else {
            let (mut handle, stream) = CpalAudioStream::start_selected(settings, self.clock)?;
            if let Some(song) = &self.song {
                handle.load_prepared_smf(song.playback.clone())?;
            }
            self.audio = Some((handle, stream));
            self.reverb_enabled = true;
            // An input opened while offline had no audio destination.
            if !self.inputs.is_empty()
                && let Err(err) = self.reconnect_inputs(self.input_layout.clone(), cx)
            {
                warning = Some(format!("Output active. Reconnect MIDI input ({err})"));
            }
        }
        if changed_rate {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            self.clear_vst3_editor();
            self.selected_instrument = InstrumentSelection::BuiltInPiano;
            self.requested_playing = Some(false);
            self.delay_queue.clear();
            self.live_tracker.clear();
            self.pedal_smoother.reset();
            self.last_pedal_target = 0.0;
        }
        self.audio_warning = warning;
        self.audio_device_name.clone_from(&settings.device_name);
        self.sample_rate = settings.sample_rate;
        self.cached_telemetry = self.telemetry();
        self.refresh_app_nap_guard();
        self.status_message = format!(
            "Audio output · {} · {} Hz",
            settings.device_name, settings.sample_rate
        );
        cx.notify();
        Ok(())
    }

    /// Re-scans installed macOS AudioUnit v2 instruments.
    pub fn scan_au_instruments(&mut self, cx: &mut Context<Self>) {
        self.available_au_instruments = scan_au_instruments_metadata().into();
        self.status_message = format!(
            "Scanned {} AUv2 instrument(s)",
            self.available_au_instruments.len()
        );
        cx.notify();
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub(crate) fn scan_vst3_instruments(&mut self, retry_failed: bool, cx: &mut Context<Self>) {
        if self.vst3_catalog.scanning {
            return;
        }
        self.vst3_catalog.scanning = true;
        self.vst3_catalog.status = Some(String::from("Scanning installed VST3 plug-ins…"));
        cx.notify();

        let scan = cx.background_spawn(async move { vst3_catalog::scan_installed(retry_failed) });
        cx.spawn(async move |this, cx| {
            let catalog = scan.await;
            let _ = this.update(cx, |controller, cx| {
                controller.vst3_catalog = catalog;
                cx.notify();
            });
        })
        .detach();
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub(crate) fn select_vst3_instrument(
        &mut self,
        desc: &PluginDescriptor,
        cx: &mut Context<Self>,
    ) {
        if self.instrument_change_blocked(cx) {
            return;
        }
        // A double click must not create two copies of a large sample library.
        if matches!(&self.selected_instrument, InstrumentSelection::Vst3 { uid, .. } if uid == &desc.uid)
        {
            return;
        }
        if self.vst3_catalog.scanning
            || !self.vst3_catalog.instruments.contains(desc)
            || !vst3_catalog::remains_verified(desc)
        {
            self.status_message = String::from("VST3 verification changed. Scan VST3 again.");
            cx.notify();
            return;
        }
        let Some((handle, _)) = &mut self.audio else {
            self.status_message = AudioError::Offline.to_string();
            cx.notify();
            return;
        };
        match msk_plugin::Vst3Instrument::open(desc, self.sample_rate, MAX_PLUGIN_BLOCK_FRAMES) {
            Ok(instrument) => {
                let editor = instrument.editor_handle();
                if let Err(err) = handle.insert_processor(0, Box::new(instrument), None) {
                    self.status_message = format!("VST3 insert failed ({}). {err}", desc.name);
                } else {
                    self.clear_vst3_editor();
                    self.vst3_editor = editor;
                    self.selected_instrument = InstrumentSelection::Vst3 {
                        uid: desc.uid.clone(),
                        name: desc.name.clone(),
                        vendor: desc.vendor.clone(),
                    };
                    self.status_message =
                        format!("Slot 0 · VST3 {}", self.selected_instrument.display_name());
                }
            }
            Err(err) => {
                self.status_message = format!("VST3 open failed ({}). {err}", desc.name);
            }
        }
        cx.notify();
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn clear_vst3_editor(&mut self) {
        self.editor_poll = None;
        if let Some(editor) = self.vst3_editor.take() {
            editor.close();
        }
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub(crate) fn vst3_editor_open(&self) -> Option<bool> {
        self.vst3_editor
            .as_ref()
            .map(|_| self.editor_poll.is_some())
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub(crate) fn toggle_vst3_editor(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.vst3_editor else {
            return;
        };
        if self.editor_poll.take().is_some() {
            editor.close();
            cx.notify();
            return;
        }
        if let Err(err) = editor.open() {
            self.status_message = err.to_string();
            cx.notify();
            return;
        }
        self.release_pc_keys(cx);
        // Only poll while visible. The native window receives its own keyboard
        // events and repaint requests, independent of the two GPUI windows.
        self.editor_poll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(33))
                    .await;
                let visible = this.update(cx, |ctrl, cx| {
                    if ctrl
                        .vst3_editor
                        .as_ref()
                        .is_some_and(msk_plugin::Vst3EditorHandle::poll)
                    {
                        return true;
                    }
                    ctrl.editor_poll = None;
                    cx.notify();
                    false
                });
                if !matches!(visible, Ok(true)) {
                    break;
                }
            }
        }));
        cx.notify();
    }

    /// Switches Slot 0 to the built-in zero-allocation grand piano.
    pub fn select_builtin_piano(&mut self, cx: &mut Context<Self>) {
        if self.instrument_change_blocked(cx) {
            return;
        }
        let Some((handle, _)) = &mut self.audio else {
            self.status_message = AudioError::Offline.to_string();
            cx.notify();
            return;
        };
        let mut piano = Box::new(BuiltInPianoProcessor::new());
        if let Err(err) = piano.prepare(f64::from(self.sample_rate), MAX_PLUGIN_BLOCK_FRAMES) {
            self.status_message = format!("Built-in Piano prepare failed: {err}");
            cx.notify();
            return;
        }
        piano.set_parameter(
            msk_plugin::piano::PIANO_PARAM_VOLUME,
            f64::from(self.piano_volume) / 100.0,
        );
        if let Err(err) = handle.insert_processor(0, piano, None) {
            self.status_message = format!("Instrument switch failed: {err}");
        } else {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            self.clear_vst3_editor();
            self.selected_instrument = InstrumentSelection::BuiltInPiano;
            self.status_message = String::from("Built-in Grand Piano selected");
        }
        cx.notify();
    }

    /// Switches Slot 0 to the specified macOS AudioUnit v2 instrument (`aumu`).
    pub fn select_au_instrument(&mut self, desc: &PluginDescriptor, cx: &mut Context<Self>) {
        if self.instrument_change_blocked(cx) {
            return;
        }
        #[cfg(target_os = "macos")]
        {
            let Some((handle, _)) = &mut self.audio else {
                self.status_message = AudioError::Offline.to_string();
                cx.notify();
                return;
            };
            match msk_plugin::AudioUnitProcessor::open_uid(&desc.uid) {
                Ok(mut au) => {
                    if let Err(err) = au.prepare(f64::from(self.sample_rate), MAX_PLUGIN_BLOCK_FRAMES)
                    {
                        self.status_message = format!("AU prepare failed ({}): {err}", desc.name);
                    } else if let Err(err) = handle.insert_processor(0, Box::new(au), None) {
                        self.status_message = format!("AU insert failed: {err}");
                    } else {
                        self.clear_vst3_editor();
                        self.selected_instrument = InstrumentSelection::AudioUnit {
                            uid: desc.uid.clone(),
                            name: desc.name.clone(),
                            vendor: desc.vendor.clone(),
                        };
                        self.status_message =
                            format!("Slot 0: AUv2 {}: {}", desc.vendor, desc.name);
                    }
                }
                Err(err) => {
                    self.status_message = format!("AU open failed ({}): {err}", desc.name);
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.status_message = format!("AUv2 unavailable on this OS ({})", desc.name);
        }
        cx.notify();
    }

    /// Toggles the Built-in Reverb FX (Slot 1) ON/OFF without disturbing Slot 0.
    pub fn toggle_reverb(&mut self, cx: &mut Context<Self>) {
        let bypass = self.reverb_enabled;
        if !self.send_audio(cx, |handle| handle.set_slot_bypass(1, bypass)) {
            return;
        }
        self.reverb_enabled = !bypass;
        self.status_message = if self.reverb_enabled {
            String::from("Reverb on")
        } else {
            String::from("Reverb off")
        };
        cx.notify();
    }

    /// Adds or removes `SimulatedHighPdcFxProcessor` (`2048` samples ≈ `42.7 ms`) in Slot 2
    /// non-destructively (without touching Slot 0 or Slot 1) to demonstrate high-PDC warnings
    /// and Live Low-Latency FX Bypass.
    pub fn toggle_simulated_high_pdc_fx(&mut self, cx: &mut Context<Self>) {
        let Some((handle, _)) = &mut self.audio else {
            self.status_message = AudioError::Offline.to_string();
            cx.notify();
            return;
        };
        if !self.high_pdc_fx_added {
            let mut fx = Box::new(SimulatedHighPdcFxProcessor::new(DEFAULT_SIMULATED_PDC_SAMPLES));
            if let Err(err) = fx.prepare(f64::from(self.sample_rate), MAX_PLUGIN_BLOCK_FRAMES) {
                self.status_message = format!("High-PDC FX prepare failed: {err}");
                cx.notify();
                return;
            }
            if let Err(err) = handle.insert_processor(2, fx, None) {
                self.status_message = format!("High-PDC FX insert failed: {err}");
            } else {
                self.high_pdc_fx_added = true;
                self.status_message = format!(
                    "FX Slot 2: Added Simulated High-PDC FX ({DEFAULT_SIMULATED_PDC_SAMPLES} smp ≈ {:.1} ms)",
                    (DEFAULT_SIMULATED_PDC_SAMPLES as f32 * 1000.0) / self.sample_rate as f32
                );
            }
        } else {
            if let Err(err) = handle.remove_slot(2, None) {
                self.status_message = format!("High-PDC FX remove failed: {err}");
            } else {
                self.high_pdc_fx_added = false;
                self.status_message = String::from("FX Slot 2: Removed Simulated High-PDC FX");
            }
        }
        cx.notify();
    }

    /// 1-click Live Low-Latency Bypass: bypasses latency-inducing FX while retaining instrument PDC.
    pub fn toggle_live_bypass_high_pdc(&mut self, cx: &mut Context<Self>) {
        let enabled = !self.live_bypass_high_pdc;
        if !self.send_audio(cx, |handle| handle.set_live_bypass_high_pdc(enabled)) {
            return;
        }
        self.live_bypass_high_pdc = enabled;
        self.status_message = if self.live_bypass_high_pdc {
            String::from("Live Bypass ON (instrument latency remains in Eff PDC)")
        } else {
            String::from("Live Low-Latency Bypass OFF (full FX chain active)")
        };
        cx.notify();
    }

    // -------------------------------------------------------------------------
    // Velocity Curves, Flow, Theme, Background & Windows
    // -------------------------------------------------------------------------

    /// Switches the Audio Velocity Curve preset and publishes immediately via `TripleBuffer`.
    pub fn set_audio_curve_preset(&mut self, preset: VelocityCurvePreset, cx: &mut Context<Self>) {
        let curve = VelocityCurve::from_preset(preset);
        if !self.send_audio(cx, |handle| handle.set_velocity_curve(&curve)) {
            return;
        }
        self.audio_curve_preset = preset;
        self.visualizer_config.velocity_curves.audio = curve;
        self.status_message = format!("Touch response · {preset:?}");
        cx.notify();
    }

    /// Switches the Visual Velocity Curve preset.
    pub fn set_visual_curve_preset(&mut self, preset: VelocityCurvePreset, cx: &mut Context<Self>) {
        self.visual_curve_preset = preset;
        self.visualizer_config.velocity_curves.visual = VelocityCurve::from_preset(preset);
        self.visualizer_config.velocity_curves.link_visual_to_audio = false;
        self.status_message = format!("Visual response · {preset:?}");
        cx.notify();
    }

    /// Toggles whether the Visual Velocity Curve mirrors the Audio Velocity Curve.
    pub fn toggle_link_visual_to_audio(&mut self, cx: &mut Context<Self>) {
        let linked = !self.visualizer_config.velocity_curves.link_visual_to_audio;
        self.visualizer_config.velocity_curves.link_visual_to_audio = linked;
        self.status_message = if linked {
            String::from("Visual curve linked to Audio curve")
        } else {
            String::from("Visual curve independent")
        };
        cx.notify();
    }

    /// Switches note flow direction (`Falling` / `Rising`) seamlessly during playback.
    pub fn set_flow_mode(&mut self, mode: FlowMode, cx: &mut Context<Self>) {
        self.visualizer_config.flow_mode = mode;
        self.status_message = format!("Flow Mode: {mode:?}");
        cx.notify();
    }

    pub(crate) fn set_note_style(&mut self, style: msk_scene::NoteStyle, cx: &mut Context<Self>) {
        self.visualizer_config.note_style = style;
        cx.notify();
    }

    pub(crate) fn set_response(
        &mut self,
        channel: Option<usize>,
        response: msk_scene::Response,
        cx: &mut Context<Self>,
    ) {
        let responses = &mut self.visualizer_config.responses;
        if let Some(ch) = channel {
            responses[ch] = response;
        } else {
            responses.fill(response);
        }
        self.status_message = format!("Visual envelope · {response:?}");
        cx.notify();
    }

    /// Switches note coloring mode by velocity, track, or MIDI channel.
    pub fn set_coloring_mode(&mut self, mode: ColoringMode, cx: &mut Context<Self>) {
        self.visualizer_config.coloring_mode = mode;
        self.status_message = format!("Coloring: {mode:?}");
        cx.notify();
    }

    /// Switches between the 4 Oklch color themes.
    pub fn set_theme(&mut self, theme_id: ColorThemeId, cx: &mut Context<Self>) {
        self.visualizer_config.theme_id = theme_id;
        self.status_message = format!("Theme: {theme_id:?}");
        cx.notify();
    }

    /// Switches background rendering mode (`Dark`, `Transparent`, or `ChromaKey`).
    pub fn set_background_mode(&mut self, mode: BackgroundMode, cx: &mut Context<Self>) {
        self.visualizer_config.background_mode = mode;
        self.status_message = match mode {
            BackgroundMode::Dark => String::from("Background: Dark (Oklch pedal ambient)"),
            BackgroundMode::Transparent => {
                String::from("Background: Transparent (OBS Alpha + 88px Horizon Glow)")
            }
            BackgroundMode::ChromaKey { key_rgb } => format!(
                "Background: ChromaKey #{:02X}{:02X}{:02X} (Spill-Suppressed)",
                key_rgb[0], key_rgb[1], key_rgb[2]
            ),
        };
        cx.notify();
    }

    fn save_capture(&self) {
        if let Some(writer) = &self.capture_writer {
            let _ = writer.force_send(self.capture.clone());
        }
    }

    /// Selects a physical output resolution and updates an open capture window.
    pub fn set_view_only_preset(&mut self, preset: ViewOnlyPreset, cx: &mut Context<Self>) {
        if !preset.valid() {
            self.status_message = "Use 1–16384 pixels per side".into();
            cx.notify();
            return;
        }
        self.capture.preset = preset;
        self.save_capture();
        if let Some(handle) = self.view_only_window {
            let _ = handle.update(cx, |view, window, cx| view.apply_size(preset, window, cx));
        }
        self.status_message = format!("ViewOnly target: {} px", preset.label());
        cx.notify();
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn capture_locked(&self) -> bool {
        self.capture.locked
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn toggle_capture_lock(&mut self, cx: &mut Context<Self>) {
        self.capture.locked = !self.capture.locked;
        self.save_capture();
        if let Some(handle) = self.view_only_window {
            crate::macos_window::lock_capture_position(handle, self.capture.locked, cx);
        }
        cx.notify();
    }

    pub(crate) fn capture_origin(&self) -> [f32; 2] {
        self.capture.origin
    }

    pub(crate) fn set_capture_origin(&mut self, origin: [f32; 2], cx: &mut Context<Self>) {
        self.capture.origin = origin;
        self.save_capture();
        if let Some(handle) = self.view_only_window {
            set_obs_window_position(handle, point(px(origin[0]), px(origin[1])), cx);
        }
        cx.notify();
    }

    pub(crate) fn observe_capture(&mut self, window: &gpui::Window, cx: &mut Context<Self>) {
        if self.view_only_window.is_none() {
            return;
        }
        self.capture_interval = window.refresh_interval(cx);
        let moved = self.capture.record_position(window, cx);
        if moved {
            self.save_capture();
        }
        let size = CaptureSize::measure(window);
        if moved || self.capture_size != Some(size) {
            self.capture_size = Some(size);
            cx.notify();
        }
    }

    /// Observed physical content and shadow configuration for the active capture window.
    #[must_use]
    pub fn capture_status(&self) -> Option<String> {
        self.view_only_window?;
        let size = self
            .capture_size
            .map_or_else(|| "Measuring…".into(), |s| s.label(self.capture.preset));
        let mode = match self.visualizer_config.background_mode {
            BackgroundMode::Dark => "Dark",
            BackgroundMode::Transparent => "Transparent",
            BackgroundMode::ChromaKey { .. } => "Chroma",
        };
        let shadow = if self.shadow_disabled {
            "shadow off"
        } else {
            "shadow unverified"
        };
        Some(format!("{mode} · {size} · {shadow}"))
    }

    /// Opens or closes the separated zero-UI OBS [`ViewOnlyWindowView`].
    pub fn toggle_view_only_window(&mut self, cx: &mut Context<Self>) {
        if self.opening_view_only {
            return;
        }
        if let Some(handle) = self.view_only_window.take() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
            self.clear_view_only_window_ref(cx);
            return;
        }

        self.opening_view_only = true;
        let display = self.capture.display.as_deref().and_then(|id| {
            cx.displays()
                .into_iter()
                .find(|d| d.uuid().is_ok_and(|uuid| uuid.to_string() == id))
        });
        let [x, y] = if display.is_none() && self.capture.display.is_some() {
            CaptureSettings::default().origin
        } else {
            self.capture.origin
        };
        let origin = point(px(x), px(y));
        let controller = cx.entity();
        // Use the main window's scale until GPUI creates the actual target window.
        let bounds = Bounds::new(origin, self.capture.preset.logical_size(self.control_scale));
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            display_id: display.map(|d| d.id()),
            titlebar: None,
            focus: false,
            show: true,
            is_movable: !self.capture.locked,
            is_resizable: false,
            is_minimizable: false,
            inactive_frame_interval: None,
            low_power_frame_interval: None,
            window_background: WindowBackgroundAppearance::Transparent,
            ..Default::default()
        };
        let opening = cx.open_window(options, move |window, cx| {
            window.set_window_title("midiseokey — ViewOnly");
            cx.new(|cx| ViewOnlyWindowView::new(controller, window, cx))
        });

        cx.spawn(async move |this, cx| {
            let result = opening.await;
            let _ = this.update(cx, |this, cx| {
                this.opening_view_only = false;
                match result {
                    Ok(handle) => {
                        this.view_only_window = Some(handle);
                        this.refresh_app_nap_guard();
                        configure_borderless_obs_window(handle, cx);
                        let preset = this.capture.preset;
                        this.shadow_disabled = handle
                            .update(cx, |view, window, cx| {
                                view.apply_size(preset, window, cx);
                                this.capture_interval = window.refresh_interval(cx);
                                this.capture_size = Some(CaptureSize::measure(window));
                                configure_transparent_obs_window(window)
                            })
                            .unwrap_or(false);
                        set_obs_window_position(handle, origin, cx);
                        start_occlusion_fallback(handle, cx);
                        this.status_message = "ViewOnly open · verify capture in OBS".into();
                    }
                    Err(err) => this.status_message = format!("ViewOnly open failed: {err}"),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Clears the ViewOnly handle if the user closed the ViewOnly window externally.
    pub fn clear_view_only_window_ref(&mut self, cx: &mut Context<Self>) {
        self.view_only_window = None;
        self.capture_size = None;
        self.capture_interval = None;
        self.refresh_app_nap_guard();
        self.status_message = "ViewOnly closed".into();
        cx.notify();
    }

    /// Toggles 1-window HUD visibility (immersive visualizer-only mode in the main window).
    pub fn toggle_hud_hidden(&mut self, cx: &mut Context<Self>) {
        self.hud_hidden = !self.hud_hidden;
        cx.notify();
    }

    fn refresh_app_nap_guard(&mut self) {
        let should_guard =
            self.view_only_window.is_some() || self.playing_requested() || self.is_recording;
        if should_guard && self._app_nap_guard.is_none() {
            self._app_nap_guard = Some(AppNapGuard::acquire(
                "midiseokey real-time audio and OBS ViewOnly rendering",
            ));
        } else if !should_guard && self._app_nap_guard.is_some() {
            self._app_nap_guard = None;
        }
    }

    // -------------------------------------------------------------------------
    // Read-Only Accessors for Views
    // -------------------------------------------------------------------------

    /// Returns the latest cached [`AudioTelemetrySnapshot`].
    #[must_use]
    pub fn telemetry(&self) -> AudioTelemetrySnapshot {
        self.audio
            .as_ref()
            .map_or(self.cached_telemetry, |(handle, _)| {
                handle.telemetry_snapshot()
            })
    }

    /// Returns the active audio device display name.
    #[must_use]
    pub fn audio_device_name(&self) -> &str {
        &self.audio_device_name
    }

    /// Returns the negotiated audio buffer size in frames.
    #[must_use]
    pub fn buffer_frames(&self) -> u32 {
        self.telemetry().buffer_frames
    }

    /// Returns the loaded SMF song display title.
    #[must_use]
    pub fn loaded_smf_name(&self) -> &str {
        &self.loaded_smf_name
    }

    pub(crate) fn song_parts(&self) -> Option<(&msk_midi::PlaybackParts, &[bool])> {
        self.song
            .as_ref()
            .map(|s| (&s.playback.smf.parts, s.visible_parts.as_slice()))
    }

    pub(crate) fn change_song_visibility(&mut self, index: Option<usize>, cx: &mut Context<Self>) {
        if let Some(song) = &mut self.song {
            song.set_visibility(index);
            cx.notify();
        }
    }

    /// Returns the total duration of the loaded SMF in microseconds (`0` if none).
    #[must_use]
    pub fn song_duration_us(&self) -> u64 {
        self.song.as_ref().map_or(0, |s| s.playback.smf.duration_us)
    }

    /// Returns the current song playhead position in microseconds.
    #[must_use]
    pub fn current_song_us(&self) -> u64 {
        self.last_song_us
    }

    /// Returns the precomputed seek-bar [`NoteDensityMinimap`], if an SMF is loaded.
    #[must_use]
    pub fn minimap(&self) -> Option<&NoteDensityMinimap> {
        self.song.as_ref().map(|song| &song.minimap)
    }

    /// Returns current SMF playback speed multiplier.
    #[must_use]
    pub const fn playback_speed(&self) -> f64 {
        self.playback_speed
    }

    /// Returns A-B loop state `(loop_a_us, loop_b_us, enabled)`.
    #[must_use]
    pub const fn ab_loop_state(&self) -> (Option<u64>, Option<u64>, bool) {
        (self.ab_loop_a_us, self.ab_loop_b_us, self.ab_loop_enabled)
    }

    /// Returns the manual SMF playback A/V sync offset in milliseconds (`-200.0..=+300.0`).
    #[must_use]
    pub const fn manual_av_offset_ms(&self) -> f32 {
        self.manual_av_offset_ms
    }

    /// Returns the live OBS visual pipeline sync offset in milliseconds (`-100.0..=+300.0`).
    #[must_use]
    pub const fn obs_visual_offset_ms(&self) -> f32 {
        self.obs_visual_offset_ms
    }

    /// Returns `true` if explicit MIDI recording is active.
    #[must_use]
    pub const fn is_recording(&self) -> bool {
        self.is_recording
    }

    /// Returns the number of events currently held in the retrospective ring buffer.
    #[must_use]
    pub fn retrospective_event_count(&self) -> usize {
        self.recorder.event_count()
    }

    /// Returns startup crash-recovery WAL info, if recoverable events were detected.
    #[must_use]
    pub fn crash_recovery(&self) -> Option<&CrashRecoveryInfo> {
        self.crash_recovery.as_ref()
    }

    /// Returns the active [`VisualizerConfig`].
    #[must_use]
    pub const fn visualizer_config(&self) -> &VisualizerConfig {
        &self.visualizer_config
    }

    /// Returns the active Audio Velocity Curve preset.
    #[must_use]
    pub const fn audio_curve_preset(&self) -> VelocityCurvePreset {
        self.audio_curve_preset
    }

    /// Returns the active Visual Velocity Curve preset.
    #[must_use]
    pub const fn visual_curve_preset(&self) -> VelocityCurvePreset {
        self.visual_curve_preset
    }

    /// Returns enumerated hardware MIDI ports.
    #[must_use]
    pub fn midi_ports(&self) -> &[MidiPortInfo] {
        &self.midi_ports
    }

    /// Returns scanned macOS AUv2 instruments.
    #[must_use]
    pub fn available_au_instruments(&self) -> &Arc<[PluginDescriptor]> {
        &self.available_au_instruments
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub(crate) const fn vst3_catalog(&self) -> &Vst3Catalog {
        &self.vst3_catalog
    }

    /// Returns the active Slot 0 instrument selection.
    #[must_use]
    pub const fn selected_instrument(&self) -> &InstrumentSelection {
        &self.selected_instrument
    }

    /// Returns whether Built-in Reverb (Slot 1) is enabled.
    #[must_use]
    pub const fn reverb_enabled(&self) -> bool {
        self.reverb_enabled
    }

    /// Returns whether Simulated High-PDC FX (Slot 2) is currently inserted.
    #[must_use]
    pub const fn high_pdc_fx_added(&self) -> bool {
        self.high_pdc_fx_added
    }

    /// Returns whether Live Low-Latency FX Bypass is active.
    #[must_use]
    pub const fn live_bypass_high_pdc(&self) -> bool {
        self.live_bypass_high_pdc
    }

    /// Returns the active ViewOnly resolution preset.
    #[must_use]
    pub const fn view_only_preset(&self) -> ViewOnlyPreset {
        self.capture.preset
    }

    /// Returns `true` if the separated ViewOnly window is currently open.
    #[must_use]
    pub fn is_view_only_open(&self) -> bool {
        self.view_only_window.is_some()
    }

    /// Returns `true` if the single-window HUD chrome is hidden.
    #[must_use]
    pub const fn is_hud_hidden(&self) -> bool {
        self.hud_hidden
    }

    /// Returns the latest user-facing status toast string.
    #[must_use]
    pub fn status_message(&self) -> &str {
        &self.status_message
    }

    /// Returns whether the PC keyboard sustain pedal is currently held.
    #[must_use]
    pub const fn pc_sustain_held(&self) -> bool {
        self.pc_held.sustain_down(0)
    }
}

/// Formats microseconds as `mm:ss.t` (e.g., `01:23.4`).
#[must_use]
pub fn format_time_us(us: u64) -> String {
    let total_tenths = us / 100_000;
    let tenths = total_tenths % 10;
    let total_secs = total_tenths / 10;
    let secs = total_secs % 60;
    let mins = total_secs / 60;
    format!("{mins:02}:{secs:02}.{tenths}")
}

fn scan_au_instruments_metadata() -> Vec<PluginDescriptor> {
    #[cfg(target_os = "macos")]
    {
        msk_plugin::scan_installed_audiounits()
            .into_iter()
            .filter(|d| d.category == PluginCategory::Instrument)
            .collect()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

fn spawn_recording_task(
    updates: Receiver<RecordingUpdate>,
    cx: &mut Context<AppController>,
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        while let Ok(update) = updates.recv().await {
            if this
                .update(cx, |controller, cx| {
                    match update {
                        RecordingUpdate::Status(message) => {
                            controller.recording_status(message, cx)
                        }
                        RecordingUpdate::Recovery(info) => controller.crash_recovery = info,
                        RecordingUpdate::Saved(path) => controller
                            .recording_status(format!("Saved MIDI → {}", path.display()), cx),
                    }
                    cx.notify();
                })
                .is_err()
            {
                break;
            }
        }
    })
}

fn spawn_maintenance_task(cx: &mut Context<AppController>) -> Task<()> {
    cx.spawn(async move |this, cx| {
        let mut last_drops = 0;
        loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let connected = this.update(cx, |controller, _| {
                (!controller.input_layout.parts.is_empty()).then_some(controller.input_revision)
            });
            let ports = if let Ok(Some(revision)) = connected {
                cx.background_spawn(async move { list_input_ports().ok().map(|ports| (revision, ports)) })
                    .await
            } else {
                None
            };
            let alive = this.update(cx, |controller, cx| {
                if let Some((revision, ports)) = ports
                    && controller.input_revision == revision
                    && ports != controller.midi_ports
                {
                    if let Err(err) = controller.update_ports(ports, cx) {
                        controller.status_message = err.to_string();
                    }
                    cx.notify();
                }
                let prev_playing = controller.cached_telemetry.is_playing;
                controller.run_maintenance();
                controller.check_master_health(cx);
                let drops = controller.monitor_status().map_or(0, |s| s.dropped_blocks);
                if prev_playing != controller.cached_telemetry.is_playing || drops != last_drops {
                    last_drops = drops;
                    cx.notify();
                }
            });
            if alive.is_err() {
                break;
            }
        }
    })
}

/// Helper to build a [`Entity<AppController>`] cleanly inside an `App` launch closure.
pub fn init_controller(
    initial_midi_path: Option<PathBuf>,
    cx: &mut App,
) -> Result<Entity<AppController>, UiError> {
    AppController::new(initial_midi_path, cx)
}

// Only multi-Part layouts offer dedicated pianos. Multi-Part routing
// assigns each Part its zero-based layout index.
fn piano_routes(
    layout: &InputLayout,
    selected: &std::collections::HashSet<PartId>,
) -> Vec<(u8, PartId)> {
    if layout.parts.len() < 2 {
        return Vec::new();
    }
    layout
        .parts
        .iter()
        .enumerate()
        .filter(|(_, p)| selected.contains(&p.id))
        .map(|(i, p)| (i as u8, p.id.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use msk_audio::AudioEngineConfig;
    use super::*;

    #[test]
    fn master_pianos_follow_identity_across_layout_changes() {
        let mut layout = InputLayout::default();
        msk_core::part::ensure_keyboard(&mut layout.parts, "a", "A");
        msk_core::part::ensure_keyboard(&mut layout.parts, "b", "B");
        assert!(piano_routes(&layout, &Default::default()).is_empty());
        let id = layout.parts[1].id.clone();
        let selected = std::collections::HashSet::from([id.clone()]);
        let active = piano_routes(&layout, &selected);
        assert_eq!(active, vec![(1, id.clone())]);
        layout.parts[1].input.device_id = "reconnected".into();
        assert_eq!(active, piano_routes(&layout, &selected));
        layout.parts.swap(0, 1);
        assert_eq!(piano_routes(&layout, &selected), vec![(0, id)]);
        layout.parts.pop();
        assert!(piano_routes(&layout, &selected).is_empty());
    }

    #[test]
    fn piano_volume_never_changes_a_plugin_parameter_but_reverb_still_works() {
        let vst = InstrumentSelection::Vst3 {
            uid: "test".into(),
            name: "Test".into(),
            vendor: String::new(),
        };
        assert!(SoundLevel::Piano.command(&vst, 75).is_none());
        assert!(matches!(
            SoundLevel::Piano.command(&InstrumentSelection::BuiltInPiano, 75),
            Some(msk_audio::AudioCommand::SetSlotParameter {
                slot_id: 0,
                param_id: msk_plugin::piano::PIANO_PARAM_VOLUME,
                normalized_value: 0.75,
            })
        ));
        assert!(matches!(
            SoundLevel::Reverb.command(&vst, 25),
            Some(msk_audio::AudioCommand::SetSlotParameter {
                slot_id: 1,
                param_id: msk_plugin::REVERB_PARAM_WET,
                normalized_value: 0.25,
            })
        ));
    }

    #[test]
    fn every_key_guide_label_plays_the_pitch_it_marks() {
        for (index, label) in PC_KEYS.iter().enumerate() {
            let pitch = Some(PC_KEY_START + index as u8);
            assert_eq!(pc_key_to_midi_pitch(label), pitch);
            assert_eq!(pc_key_to_midi_pitch(&label.to_lowercase()), pitch);
        }
    }

    #[test]
    fn song_visibility_filters_notes_and_only_unshared_pedals() -> Result<(), UiError> {
        use msk_midi::{SmfWriteEvent, load_smf_bytes, write_smf_960_multitrack};
        let note = |channel| {
            vec![
                SmfWriteEvent {
                    tick: 0,
                    event: TimestampedMidiEvent::note_on(0, channel, 60, 80, 0, 0),
                },
                SmfWriteEvent {
                    tick: 960,
                    event: TimestampedMidiEvent::note_off(0, channel, 60, 0, 0, 0),
                },
            ]
        };
        let pedal = |channel, value| SmfWriteEvent {
            tick: 0,
            event: TimestampedMidiEvent::control_change(0, channel, 64, value, 0, 0),
        };
        // Conductor and controller tracks don't count as parts.
        let bytes = write_smf_960_multitrack(
            &[
                vec![],
                vec![pedal(5, 90), pedal(8, 120)],
                note(5),
                note(5),
                note(8),
            ],
            &[],
            &[],
        )?;
        let mut song = IndexedSong::new(load_smf_bytes(&bytes)?)?;
        let visible = |s: &IndexedSong| {
            let mut notes = Vec::new();
            s.project_notes(10, 20, &mut notes);
            let mut parts: Vec<_> = notes
                .iter()
                .map(|n| (n.track_index, n.channel, n.part_index))
                .collect();
            parts.sort_unstable();
            (
                parts,
                s.playback
                    .chase_index
                    .sustain_for_channels(10, s.visible_channels),
            )
        };
        let all = visible(&song);
        assert_eq!(all, (vec![(2, 5, 0), (3, 5, 1), (4, 8, 2)], 120));
        song.set_visibility(Some(2));
        song.set_visibility(Some(0));
        assert_eq!(visible(&song), (vec![(3, 5, 1)], 90));
        song.set_visibility(Some(1));
        assert_eq!(visible(&song), (vec![], 0));
        assert_eq!(song.playback.chase_index.sustain_cc64_at(10), 120);
        assert_eq!(song.playback.smf.notes.len(), 3);
        song.set_visibility(None);
        assert_eq!(visible(&song), all);
        Ok(())
    }

    #[test]
    fn recorded_take_reopens_with_matching_timeline_minimap_and_audio() -> Result<(), UiError> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("録音 01.mid");
        let events = [
            TimestampedMidiEvent::note_on(200, 0, 64, 96, 0, 0),
            TimestampedMidiEvent::note_off(500_200, 0, 64, 0, 0, 0),
        ];
        std::fs::write(
            &path,
            msk_midi::write_smf_960_from_events(&events, 500_000)?,
        )?;
        let take = IndexedSong::open(&path)?;
        assert_eq!(take.minimap.duration_us, 500_000);
        assert_eq!(take.minimap.buckets.len(), MINIMAP_BUCKET_COUNT);
        assert_eq!(take.minimap.max_bucket_notes, 1);
        let mut visible = Vec::new();
        take.notes
            .query_overlapping_into(100_000, 200_000, &mut visible);
        assert_eq!(visible, take.playback.smf.notes);

        let (mut handle, mut kernel) =
            msk_audio::create_audio_engine(AudioEngineConfig::default())?;
        handle.load_smf(Arc::new(generate_expressive_piano_demo()?))?;
        handle.set_playing(true)?;
        kernel.process_stereo(&mut [0.0; 128], &mut [0.0; 128], 0);
        assert!(handle.telemetry_snapshot().is_playing);
        handle.load_prepared_smf(take.playback)?;
        kernel.process_stereo(&mut [0.0; 128], &mut [0.0; 128], 3_000);
        let snapshot = handle.telemetry_snapshot();
        assert!(!snapshot.is_playing);
        assert_eq!(snapshot.song_position_us, 0);
        Ok(())
    }

    #[test]
    fn missing_invalid_and_header_only_files_never_become_playable() -> Result<(), UiError> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("broken.mid");
        assert!(IndexedSong::open(&path).is_err());
        std::fs::write(&path, b"not midi")?;
        assert!(IndexedSong::open(&path).is_err());
        std::fs::write(&path, b"MThd\0\0\0\x06\0\0\0\x01\0\x60")?;
        assert!(IndexedSong::open(&path).is_err());
        Ok(())
    }

    #[test]
    fn pc_focus_loss_releases_keys_and_sustain_and_failed_sends_do_not_change_state()
    -> Result<(), AudioError> {
        let (mut handle, kernel) = msk_audio::create_audio_engine(AudioEngineConfig::default())?;
        let mut held = HeldMidi::default();
        let on = TimestampedMidiEvent::note_on(1, 0, 60, 96, 0, EVENT_FLAG_LIVE_INPUT);
        let pedal =
            TimestampedMidiEvent::control_change(2, 0, CC_SUSTAIN, 127, 0, EVENT_FLAG_LIVE_INPUT);
        submit_pc_event(Some(&mut handle), &mut held, on)?;
        submit_pc_event(Some(&mut handle), &mut held, pedal)?;
        let mut releases = Vec::new();
        held.clone().release(3, 0, |e| releases.push(e));
        assert_eq!(releases.len(), 2);
        assert_eq!(releases[0].bytes, [0xb0, CC_SUSTAIN, 0]);
        assert_eq!(releases[1].bytes, [0x80, 60, 0]);
        for event in releases {
            submit_pc_event(Some(&mut handle), &mut held, event)?;
        }
        drop(kernel);
        for event in [on, pedal] {
            assert!(matches!(
                submit_pc_event(Some(&mut handle), &mut held, event),
                Err(AudioError::Offline)
            ));
        }
        assert!(!held.key_down(0, 60));
        assert!(!held.sustain_down(0));
        Ok(())
    }

    #[test]
    fn pc_key_mapping_covers_two_octaves_cleanly() {
        assert_eq!(pc_key_to_midi_pitch("z"), Some(48)); // C3
        assert_eq!(pc_key_to_midi_pitch("q"), Some(60)); // C4 (Middle C)
        assert_eq!(pc_key_to_midi_pitch("i"), Some(72)); // C5
        assert_eq!(pc_key_to_midi_pitch("space"), None);
    }

    #[test]
    fn view_only_presets_match_exact_obs_dimensions() {
        assert_eq!(ViewOnlyPreset::Hd720.dimensions_px(), (1280.0, 720.0));
        assert_eq!(ViewOnlyPreset::Fhd1080.dimensions_px(), (1920.0, 1080.0));
        assert_eq!(
            ViewOnlyPreset::Banner1920x360.dimensions_px(),
            (1920.0, 360.0)
        );
    }

    #[test]
    fn format_time_us_formats_minutes_seconds_and_tenths() {
        assert_eq!(format_time_us(0), "00:00.0");
        assert_eq!(format_time_us(65_400_000), "01:05.4");
    }

    #[test]
    fn manual_av_offset_clamps_to_minus_200_plus_300_ms_and_shifts_smf_visual_time() {
        assert_eq!(MANUAL_AV_OFFSET_MIN_MS, -200.0);
        assert_eq!(MANUAL_AV_OFFSET_MAX_MS, 300.0);

        assert_eq!(clamp_manual_av_offset_ms(0.0), 0.0);
        assert_eq!(clamp_manual_av_offset_ms(-0.0), 0.0);
        assert_eq!(clamp_manual_av_offset_ms(f32::NAN), 0.0);
        assert_eq!(clamp_manual_av_offset_ms(-200.0), -200.0);
        assert_eq!(clamp_manual_av_offset_ms(-200.1), -200.0);
        assert_eq!(clamp_manual_av_offset_ms(f32::NEG_INFINITY), -200.0);
        assert_eq!(clamp_manual_av_offset_ms(300.0), 300.0);
        assert_eq!(clamp_manual_av_offset_ms(300.1), 300.0);
        assert_eq!(clamp_manual_av_offset_ms(f32::INFINITY), 300.0);

        // Verify 1ms and 10ms stepping and boundary clamping.
        let mut cur = 0.0_f32;
        for _ in 0..25 {
            cur = step_manual_av_offset_ms(cur, -10.0);
        }
        assert_eq!(cur, -200.0);
        assert_eq!(step_manual_av_offset_ms(cur, -1.0), -200.0);
        cur = step_manual_av_offset_ms(cur, 1.0);
        assert_eq!(cur, -199.0);
        assert_eq!(step_manual_av_offset_ms(cur, f32::NAN), -199.0);

        for _ in 0..60 {
            cur = step_manual_av_offset_ms(cur, 10.0);
        }
        assert_eq!(cur, 300.0);
        assert_eq!(step_manual_av_offset_ms(cur, 1.0), 300.0);

        assert_eq!(format_offset_ms(0.0), "0ms");
        assert_eq!(format_offset_ms(-200.0), "-200ms");
        assert_eq!(format_offset_ms(300.0), "+300ms");

        // Verify single-generation telemetry SMF visual time compensation at -200ms, 0ms, +300ms.
        // anchor_song_us = 1_000_000, callback_anchor_us = 500_000, now_us = 550_000 (+50_000),
        // audio_latency_us = 20_000, speed = 2.0.
        let at_zero =
            compute_smf_visual_time_us(1_000_000, 500_000, 550_000, 2.0, 20_000, 0);
        assert_eq!(at_zero, 1_060_000);

        let min_us = (f64::from(clamp_manual_av_offset_ms(-999.0)) * 1_000.0).round() as i64;
        assert_eq!(min_us, -200_000);
        let at_min =
            compute_smf_visual_time_us(1_000_000, 500_000, 550_000, 2.0, 20_000, min_us);
        // delta_wall = 50_000 - (20_000 - 200_000) = +230_000 => 1_000_000 + 2.0 * 230_000 = 1_460_000.
        assert_eq!(at_min, 1_460_000);

        let max_us = (f64::from(clamp_manual_av_offset_ms(999.0)) * 1_000.0).round() as i64;
        assert_eq!(max_us, 300_000);
        let at_max =
            compute_smf_visual_time_us(1_000_000, 500_000, 550_000, 2.0, 20_000, max_us);
        // delta_wall = 50_000 - (20_000 + 300_000) = -270_000 => 1_000_000 - 540_000 = 460_000.
        assert_eq!(at_max, 460_000);
    }

    #[test]
    fn obs_visual_offset_clamps_to_minus_100_plus_300_ms_and_shifts_live_delay_queue()
    -> Result<(), msk_scene::SceneError> {
        assert_eq!(OBS_VISUAL_OFFSET_MIN_MS, -100.0);
        assert_eq!(OBS_VISUAL_OFFSET_MAX_MS, 300.0);

        assert_eq!(clamp_obs_visual_offset_ms(0.0), 0.0);
        assert_eq!(clamp_obs_visual_offset_ms(-0.0), 0.0);
        assert_eq!(clamp_obs_visual_offset_ms(f32::NAN), 0.0);
        assert_eq!(clamp_obs_visual_offset_ms(-100.0), -100.0);
        assert_eq!(clamp_obs_visual_offset_ms(-100.5), -100.0);
        assert_eq!(clamp_obs_visual_offset_ms(f32::NEG_INFINITY), -100.0);
        assert_eq!(clamp_obs_visual_offset_ms(300.0), 300.0);
        assert_eq!(clamp_obs_visual_offset_ms(300.5), 300.0);
        assert_eq!(clamp_obs_visual_offset_ms(f32::INFINITY), 300.0);

        let mut cur = 0.0_f32;
        for _ in 0..15 {
            cur = step_obs_visual_offset_ms(cur, -10.0);
        }
        assert_eq!(cur, -100.0);
        assert_eq!(step_obs_visual_offset_ms(cur, -1.0), -100.0);
        cur = step_obs_visual_offset_ms(cur, 1.0);
        assert_eq!(cur, -99.0);
        assert_eq!(step_obs_visual_offset_ms(cur, f32::INFINITY), -99.0);

        for _ in 0..50 {
            cur = step_obs_visual_offset_ms(cur, 10.0);
        }
        assert_eq!(cur, 300.0);
        assert_eq!(step_obs_visual_offset_ms(cur, 1.0), 300.0);

        // Verify LiveSyncTiming + LiveVisualDelayQueue integration at -100ms, 0ms, +300ms.
        // 48kHz, total frames = 2400 (50_000 us), gpu = 10_000 us => base delay = 40_000 us.
        let t_zero = LiveSyncTiming::new(48_000, 128, 224, 2048, 10_000, 0.0)?;
        assert_eq!(t_zero.effective_visual_delay_us(), 40_000);

        let t_min = LiveSyncTiming::new(
            48_000,
            128,
            224,
            2048,
            10_000,
            clamp_obs_visual_offset_ms(-250.0),
        )?;
        // 40_000 - 100_000 = -60_000 -> clamped to 0 us artificial visual delay.
        assert_eq!(t_min.effective_visual_delay_us(), 0);

        let t_max = LiveSyncTiming::new(
            48_000,
            128,
            224,
            2048,
            10_000,
            clamp_obs_visual_offset_ms(999.0),
        )?;
        // 40_000 + 300_000 = 340_000 us.
        assert_eq!(t_max.effective_visual_delay_us(), 340_000);

        let mut queue = LiveVisualDelayQueue::default();
        let emit_us = queue.push(
            TimestampedMidiEvent::note_on(50_000, 0, 60, 100, 0, EVENT_FLAG_LIVE_INPUT),
            &t_max,
        )?;
        assert_eq!(emit_us, 390_000);
        Ok(())
    }
}
