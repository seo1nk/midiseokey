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

use crate::error::UiError;
use crate::macos_window::{AppNapGuard, configure_transparent_obs_window};
use crate::view_only::ViewOnlyWindowView;
use async_channel::{Receiver, Sender};
use gpui::{
    App, AppContext as _, Bounds, Context, Entity, Task, WindowBackgroundAppearance, WindowBounds,
    WindowHandle, WindowOptions, point, px, size,
};
use msk_audio::{
    AudioEngineConfig, AudioEngineHandle, AudioTelemetrySnapshot, CpalAudioStream,
    create_default_audio_engine,
};
use msk_core::{
    CC_SUSTAIN, ColorThemeId, DEFAULT_TEMPO_US_PER_QUARTER, EVENT_FLAG_LIVE_INPUT, PedalSmoother,
    TimestampedMidiEvent, VelocityCurve, VelocityCurvePreset,
};
use msk_midi::{
    AbLoopRange, DEFAULT_TAKE_SILENCE_GAP_US, HardwareMidiInput, LoadedSmf, MidiPortInfo,
    MidiStateChaseIndex, MidiWalWriter, MonotonicClock, NoteDensityMinimap,
    RetrospectiveMidiBuffer, compute_note_density_minimap, generate_expressive_piano_demo,
    list_input_ports, load_smf_file, recover_wal_file, write_smf_960_from_events, write_smf_file,
};
use msk_plugin::{
    BuiltInPianoProcessor, DEFAULT_SIMULATED_PDC_SAMPLES, MAX_PLUGIN_BLOCK_FRAMES, PluginCategory,
    PluginDescriptor, RealtimeAudioProcessor, SimulatedHighPdcFxProcessor,
};
use msk_scene::{
    BackgroundMode, ColoringMode, FlowMode, LiveNoteStateTracker, LiveSyncTiming,
    LiveVisualDelayQueue, ProjectableNote, Viewport, VisualizerConfig, VisualizerProjector,
    VisualizerScene, compute_smf_visual_time_us,
};
use rtrb::{Consumer, RingBuffer};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Relative directory where explicit recordings, retrospective takes, and crash recoveries are written.
pub const RECORDINGS_DIR: &str = "recordings";
/// Relative path for the crash-resilient MIDI Write-Ahead Log journal.
pub const WAL_RECOVERY_PATH: &str = "recovery/live_session.wal";
/// Number of horizontal density buckets rendered on the seek-bar minimap.
pub const MINIMAP_BUCKET_COUNT: usize = 128;
/// Default keyboard proportion of viewport height (`20%`).
pub const DEFAULT_KEYBOARD_HEIGHT_RATIO: f32 = 0.20;
/// Supported SMF playback speed presets.
pub const PLAYBACK_SPEED_PRESETS: [f64; 7] = [0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0];

/// Resolution presets for the separated zero-UI OBS [`ViewOnlyWindowView`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ViewOnlyPreset {
    /// 720p (`1280 × 720`).
    #[default]
    Hd720,
    /// Full HD (`1920 × 1080`).
    Fhd1080,
    /// Wide overlay strip (`1920 × 360`).
    Banner1920x360,
}

impl ViewOnlyPreset {
    /// Returns `(width, height)` in logical pixels for this preset.
    #[inline]
    #[must_use]
    pub const fn dimensions_px(self) -> (f32, f32) {
        match self {
            Self::Hd720 => (1280.0, 720.0),
            Self::Fhd1080 => (1920.0, 1080.0),
            Self::Banner1920x360 => (1920.0, 360.0),
        }
    }

    /// Returns a compact human-readable label.
    #[inline]
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Hd720 => "1280×720",
            Self::Fhd1080 => "1920×1080",
            Self::Banner1920x360 => "1920×360",
        }
    }
}

/// Active Instrument selection loaded in Slot 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstrumentSelection {
    /// Built-in zero-allocation physical-modeling grand piano (`BuiltInPianoProcessor`).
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
}

impl InstrumentSelection {
    /// Returns the display label of the currently selected instrument.
    #[must_use]
    pub fn display_name(&self) -> String {
        match self {
            Self::BuiltInPiano => "Built-in Piano".to_owned(),
            Self::AudioUnit { name, vendor, .. } => {
                if vendor.is_empty() {
                    name.clone()
                } else {
                    format!("{vendor}: {name}")
                }
            }
        }
    }
}

/// Information about a prior session WAL detected at startup for 1-click crash recovery.
#[derive(Debug, Clone)]
pub struct CrashRecoveryInfo {
    /// Recovered chronological MIDI events from the prior WAL.
    pub events: Vec<TimestampedMidiEvent>,
    /// Number of valid CRC-verified WAL frames salvaged.
    pub valid_frames: usize,
    /// Truncated trailing bytes safely ignored.
    pub truncated_tail_bytes: usize,
}

/// Maps a lowercase keyboard key label to a 2-octave piano MIDI pitch (`C3=48` .. `C5=72`)
/// for instant hardware-free auditioning on a laptop keyboard.
#[must_use]
pub fn pc_key_to_midi_pitch(key: &str) -> Option<u8> {
    match key {
        // Lower octave: C3 (48) .. B3 (59)
        "z" => Some(48),
        "s" => Some(49),
        "x" => Some(50),
        "d" => Some(51),
        "c" => Some(52),
        "v" => Some(53),
        "g" => Some(54),
        "b" => Some(55),
        "h" => Some(56),
        "n" => Some(57),
        "j" => Some(58),
        "m" => Some(59),
        // Upper octave: C4 (60) .. E5 (76)
        "q" => Some(60),
        "2" => Some(61),
        "w" => Some(62),
        "3" => Some(63),
        "e" => Some(64),
        "r" => Some(65),
        "5" => Some(66),
        "t" => Some(67),
        "6" => Some(68),
        "y" => Some(69),
        "7" => Some(70),
        "u" => Some(71),
        "i" => Some(72),
        "9" => Some(73),
        "o" => Some(74),
        "0" => Some(75),
        "p" => Some(76),
        _ => None,
    }
}

/// Central `gpui` application entity coordinating audio, MIDI, recording, visualization, and windows.
pub struct AppController {
    clock: MonotonicClock,
    audio_handle: AudioEngineHandle,
    _audio_stream: Option<CpalAudioStream>,
    audio_device_name: String,
    sample_rate: u32,
    buffer_frames: u32,

    // Hardware MIDI & PC keyboard test input
    midi_ports: Vec<MidiPortInfo>,
    selected_midi_port: Option<usize>,
    _midi_input: Option<HardwareMidiInput>,
    midi_rx: Option<Consumer<TimestampedMidiEvent>>,
    midi_wake_tx: Sender<()>,
    pc_held_pitches: HashSet<u8>,
    pc_sustain_held: bool,

    // Retrospective buffer, explicit recording, & crash-safe WAL
    retrospective: RetrospectiveMidiBuffer,
    wal_writer: Option<MidiWalWriter>,
    wal_pending: Vec<TimestampedMidiEvent>,
    crash_recovery: Option<CrashRecoveryInfo>,
    is_recording: bool,
    recorded_events: Vec<TimestampedMidiEvent>,

    // SMF playback, minimap, speed & A-B loop
    loaded_smf: Option<Arc<LoadedSmf>>,
    loaded_smf_name: String,
    chase_index: Option<MidiStateChaseIndex>,
    minimap: Option<NoteDensityMinimap>,
    playback_speed: f64,
    ab_loop_a_us: Option<u64>,
    ab_loop_b_us: Option<u64>,
    ab_loop_enabled: bool,
    last_song_us: u64,
    manual_av_offset_ms: f32,
    obs_visual_offset_ms: f32,

    // Visualizer projection, live visual delay queue & pedal smoother
    projector: VisualizerProjector,
    visualizer_config: VisualizerConfig,
    audio_curve_preset: VelocityCurvePreset,
    visual_curve_preset: VelocityCurvePreset,
    delay_queue: LiveVisualDelayQueue,
    live_tracker: LiveNoteStateTracker,
    pedal_smoother: PedalSmoother,
    last_pedal_target: f32,
    ready_visual_scratch: Vec<TimestampedMidiEvent>,
    projectable_scratch: Vec<ProjectableNote>,
    last_frame_us: u64,
    cached_telemetry: AudioTelemetrySnapshot,

    // Instrument & FX rack state
    available_au_instruments: Vec<PluginDescriptor>,
    selected_instrument: InstrumentSelection,
    reverb_enabled: bool,
    high_pdc_fx_added: bool,
    live_bypass_high_pdc: bool,

    // Multi-window OBS ViewOnly & HUD controls
    view_only_preset: ViewOnlyPreset,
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
    pub fn new(initial_midi_path: Option<PathBuf>, cx: &mut Context<Self>) -> Result<Self, UiError> {
        let clock = MonotonicClock::new();
        let config = AudioEngineConfig::default();
        let (mut audio_handle, kernel) = create_default_audio_engine(config)?;

        let (audio_stream, audio_device_name, sample_rate, buffer_frames) =
            match CpalAudioStream::start(kernel, None, Some(config.buffer_frames), clock) {
                Ok(stream) => {
                    let dev = stream.device_name.clone();
                    let sr = stream.sample_rate;
                    let buf = stream.buffer_frames;
                    (Some(stream), dev, sr, buf)
                }
                Err(err) => (
                    None,
                    format!("Offline ({err})"),
                    config.sample_rate,
                    config.buffer_frames,
                ),
            };

        let cached_telemetry = audio_handle.telemetry_snapshot();

        // Check for a prior session WAL before creating a fresh WAL file.
        let wal_path = PathBuf::from(WAL_RECOVERY_PATH);
        let crash_recovery = detect_crash_recovery_wal(&wal_path);
        let wal_writer = MidiWalWriter::create(&wal_path).ok();

        // Enumerate MIDI input ports without failing startup if none exist.
        let midi_ports = list_input_ports().unwrap_or_default();
        let (midi_wake_tx, midi_wake_rx) = async_channel::bounded::<()>(1);

        // Scan macOS AUv2 instruments (fast component metadata query, no DSP instantiation).
        let available_au_instruments = scan_au_instruments_metadata();

        // Default visualizer projector (will dynamically adapt to actual canvas viewport).
        let default_viewport = Viewport::new(1280.0, 720.0, DEFAULT_KEYBOARD_HEIGHT_RATIO)?;
        let visualizer_config = VisualizerConfig::default();
        let projector = VisualizerProjector::new(default_viewport, visualizer_config.clone())?;

        // Publish initial audio curve to audio thread.
        let audio_curve = VelocityCurve::from_preset(VelocityCurvePreset::Linear);
        audio_handle.set_velocity_curve(&audio_curve);

        let now_us = clock.now_us();

        let mut controller = Self {
            clock,
            audio_handle,
            _audio_stream: audio_stream,
            audio_device_name,
            sample_rate,
            buffer_frames,
            midi_ports,
            selected_midi_port: None,
            _midi_input: None,
            midi_rx: None,
            midi_wake_tx,
            pc_held_pitches: HashSet::new(),
            pc_sustain_held: false,
            retrospective: RetrospectiveMidiBuffer::new(),
            wal_writer,
            wal_pending: Vec::with_capacity(256),
            crash_recovery,
            is_recording: false,
            recorded_events: Vec::new(),
            loaded_smf: None,
            loaded_smf_name: String::from("No MIDI Loaded"),
            chase_index: None,
            minimap: None,
            playback_speed: 1.0,
            ab_loop_a_us: None,
            ab_loop_b_us: None,
            ab_loop_enabled: false,
            last_song_us: 0,
            manual_av_offset_ms: 0.0,
            obs_visual_offset_ms: 0.0,
            projector,
            visualizer_config,
            audio_curve_preset: VelocityCurvePreset::Linear,
            visual_curve_preset: VelocityCurvePreset::Linear,
            delay_queue: LiveVisualDelayQueue::default(),
            live_tracker: LiveNoteStateTracker::new(),
            pedal_smoother: PedalSmoother::default(),
            last_pedal_target: 0.0,
            ready_visual_scratch: Vec::with_capacity(256),
            projectable_scratch: Vec::with_capacity(512),
            last_frame_us: now_us,
            cached_telemetry,
            available_au_instruments,
            selected_instrument: InstrumentSelection::BuiltInPiano,
            reverb_enabled: true,
            high_pdc_fx_added: false,
            live_bypass_high_pdc: false,
            view_only_preset: ViewOnlyPreset::Hd720,
            view_only_window: None,
            hud_hidden: false,
            status_message: String::from("Ready — Built-in Piano + Reverb active"),
            _app_nap_guard: None,
            _background_tasks: Vec::new(),
        };

        // Load CLI-specified .mid file if provided, otherwise pre-load the built-in expressive demo.
        if let Some(path) = initial_midi_path {
            if let Err(err) = controller.load_smf_from_path(&path) {
                controller.status_message = format!("Failed to load {}: {err}", path.display());
                let _ = controller.load_demo_song_internal();
            }
        } else {
            let _ = controller.load_demo_song_internal();
        }

        // Auto-connect first hardware MIDI port if present.
        if !controller.midi_ports.is_empty() {
            let _ = controller.connect_midi_port_internal(0);
        }

        // Spawn event-driven MIDI wake listener (0% CPU/GPU while idle!).
        let midi_task = spawn_midi_wake_task(midi_wake_rx, cx);
        // Spawn 1 Hz maintenance task for WAL flushing & off-RT audio garbage collection.
        let maint_task = spawn_maintenance_task(cx);
        controller._background_tasks.push(midi_task);
        controller._background_tasks.push(maint_task);

        Ok(controller)
    }

    /// Returns whether any visual animation is currently active.
    ///
    /// When this returns `false`, `PianoVisualizerElement` does NOT request further animation
    /// frames, keeping GPU usage at **0% idle** until user input or incoming MIDI wakes the view.
    #[must_use]
    pub fn needs_animation(&self) -> bool {
        let snap = self.audio_handle.telemetry_snapshot();
        if snap.is_playing {
            return true;
        }
        if !self.delay_queue.is_empty() {
            return true;
        }
        if !self.live_tracker.spans().is_empty() {
            return true;
        }
        if (self.pedal_smoother.value() - self.last_pedal_target).abs() > 0.002 {
            return true;
        }
        false
    }

    /// Advances visual timing, drains delayed live MIDI events, updates the anti-flicker
    /// [`PedalSmoother`], and projects a fresh [`VisualizerScene`] for `viewport`.
    pub fn advance_and_project(&mut self, viewport: Viewport, out: &mut VisualizerScene) {
        self.drain_hardware_midi_ring();

        let now_us = self.clock.now_us();
        let dt_sec = ((now_us.saturating_sub(self.last_frame_us)) as f32 * 1e-6).clamp(0.0, 0.1);
        self.last_frame_us = now_us;

        let telemetry = self.audio_handle.telemetry_snapshot();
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
        let prune_cutoff = now_us.saturating_sub(span_us.saturating_add(50_000));
        self.live_tracker.prune_before(prune_cutoff);

        // Compute current SMF visual timestamp (compensated for audio latency + manual offset).
        let smf_visual_us = if telemetry.is_playing {
            let manual_offset_us = (f64::from(self.manual_av_offset_ms) * 1_000.0).round() as i64;
            let computed = compute_smf_visual_time_us(
                telemetry.song_position_us,
                telemetry.callback_anchor_us,
                now_us,
                self.playback_speed,
                telemetry.total_output_latency_us(),
                manual_offset_us,
            );
            self.last_song_us = computed;
            computed
        } else {
            self.last_song_us = telemetry.song_position_us;
            telemetry.song_position_us
        };

        // Determine raw CC64 sustain target from both live input and SMF chase timeline.
        let mut raw_cc64 = self.live_tracker.sustain_cc64();
        if let Some(ref chase) = self.chase_index
            && (telemetry.is_playing || self.last_song_us > 0)
        {
            let chased = chase.state_at(smf_visual_us);
            let smf_cc64 = chased.sustain_cc64.iter().copied().max().unwrap_or(0);
            raw_cc64 = raw_cc64.max(smf_cc64);
        }
        self.last_pedal_target = f32::from(raw_cc64.min(127)) / 127.0;
        let pedal_smoothed = self.pedal_smoother.update_cc64(raw_cc64, dt_sec);

        // Update projector viewport if window size changed.
        if (self.projector.layout().viewport_width() - viewport.width).abs() > 0.5
            || (self.projector.layout().keyboard_top_y() - viewport.keyboard_top_y()).abs() > 0.5
        {
            let _ = self.projector.set_viewport(viewport);
        }

        // Merge SMF notes (when loaded) and live notes onto a unified reference timeline `t_ref`.
        // Shifting live note spans by `(t_ref - now_us)` preserves exact bar lengths and hit times
        // even when playing live over an SMF track!
        let use_smf_timeline = self.loaded_smf.is_some()
            && (telemetry.is_playing
                || self.visualizer_config.flow_mode == FlowMode::Falling
                || self.live_tracker.spans().is_empty());

        let t_ref = if use_smf_timeline {
            smf_visual_us
        } else {
            now_us
        };

        self.projectable_scratch.clear();
        if use_smf_timeline
            && let Some(ref smf) = self.loaded_smf
        {
            let win_lo = t_ref.saturating_sub(span_us.saturating_add(100_000));
            let win_hi = t_ref.saturating_add(span_us.saturating_add(100_000));
            for &note in &smf.notes {
                if note.end_us >= win_lo && note.start_us <= win_hi {
                    self.projectable_scratch.push(ProjectableNote::from(note));
                }
            }
        }

        for &live in self.live_tracker.spans() {
            let age_start = now_us.saturating_sub(live.start_us);
            let mapped_start = t_ref.saturating_sub(age_start);
            let mapped_end = live.end_us.map(|e| {
                let age_end = now_us.saturating_sub(e);
                t_ref.saturating_sub(age_end).max(mapped_start)
            });
            self.projectable_scratch.push(ProjectableNote {
                start_us: mapped_start,
                end_us: mapped_end,
                track_index: 0,
                channel: live.channel,
                pitch: live.pitch,
                velocity_norm: live.velocity_norm,
            });
        }

        self.projector.project_iter_into(
            self.projectable_scratch.iter().copied(),
            t_ref,
            pedal_smoothed,
            out,
        );
    }

    /// Periodic 1-second maintenance: flushes crash-recovery WAL and drops retired audio garbage.
    pub fn run_maintenance(&mut self) {
        let _ = self.audio_handle.collect_garbage();
        if !self.wal_pending.is_empty()
            && let Some(ref mut writer) = self.wal_writer
        {
            if writer.append_batch(&self.wal_pending).is_ok() {
                let _ = writer.flush();
            }
            self.wal_pending.clear();
        }
        // Keep telemetry snapshot fresh when playback ends naturally.
        self.cached_telemetry = self.audio_handle.telemetry_snapshot();
        self.refresh_app_nap_guard();
    }

    /// Drains any pending events pushed from the hardware `midir` callback ring.
    pub fn drain_hardware_midi_ring(&mut self) -> bool {
        let mut drained_any = false;
        let mut batch = Vec::new();
        if let Some(ref mut rx) = self.midi_rx {
            while let Ok(ev) = rx.pop() {
                batch.push(ev);
                drained_any = true;
            }
        }
        for ev in batch {
            self.ingest_live_midi_event(ev);
        }
        drained_any
    }

    /// Feeds a live MIDI event (from hardware `midir` or PC keyboard) into:
    /// 1. Real-time audio engine (zero artificial delay)
    /// 2. Always-on 30-min `RetrospectiveMidiBuffer` + WAL pending batch
    /// 3. Explicit recording buffer (when recording is ON)
    /// 4. Asymmetric `LiveVisualDelayQueue`
    pub fn ingest_live_midi_event(&mut self, event: TimestampedMidiEvent) {
        let _ = self.audio_handle.push_live_midi(event);
        self.retrospective.push(event);
        self.wal_pending.push(event);
        if self.is_recording {
            self.recorded_events.push(event);
        }

        let snap = self.audio_handle.telemetry_snapshot();
        let sr = if snap.sample_rate > 0 {
            snap.sample_rate
        } else {
            self.sample_rate
        };
        if let Ok(timing) = LiveSyncTiming::new(
            sr,
            snap.buffer_frames,
            snap.driver_out_latency_frames,
            snap.effective_pdc_samples,
            8_333,
            self.obs_visual_offset_ms,
        ) {
            let _ = self.delay_queue.push(event, &timing);
        }
    }

    // -------------------------------------------------------------------------
    // PC Keyboard Test Input
    // -------------------------------------------------------------------------

    /// Handles a PC keyboard piano note-on (deduplicated against OS key repeat).
    pub fn pc_key_note_on(&mut self, pitch: u8, cx: &mut Context<Self>) {
        if !self.pc_held_pitches.insert(pitch) {
            return;
        }
        let now_us = self.clock.now_us();
        let ev = TimestampedMidiEvent::note_on(now_us, 0, pitch, 96, 0, EVENT_FLAG_LIVE_INPUT);
        self.ingest_live_midi_event(ev);
        cx.notify();
    }

    /// Handles a PC keyboard piano note-off.
    pub fn pc_key_note_off(&mut self, pitch: u8, cx: &mut Context<Self>) {
        if !self.pc_held_pitches.remove(&pitch) {
            return;
        }
        let now_us = self.clock.now_us();
        let ev = TimestampedMidiEvent::note_off(now_us, 0, pitch, 48, 0, EVENT_FLAG_LIVE_INPUT);
        self.ingest_live_midi_event(ev);
        cx.notify();
    }

    /// Sets PC keyboard sustain test pedal (`CC64 = 127` when `down`, `0` when released).
    pub fn pc_set_sustain(&mut self, down: bool, cx: &mut Context<Self>) {
        if self.pc_sustain_held == down {
            return;
        }
        self.pc_sustain_held = down;
        let now_us = self.clock.now_us();
        let val = if down { 127 } else { 0 };
        let ev =
            TimestampedMidiEvent::control_change(now_us, 0, CC_SUSTAIN, val, 0, EVENT_FLAG_LIVE_INPUT);
        self.ingest_live_midi_event(ev);
        cx.notify();
    }

    // -------------------------------------------------------------------------
    // Transport, SMF, Seek, Speed & A-B Loop
    // -------------------------------------------------------------------------

    /// Loads the built-in expressive polyphonic piano demo SMF.
    pub fn load_demo_song(&mut self, cx: &mut Context<Self>) {
        match self.load_demo_song_internal() {
            Ok(()) => {
                self.status_message = String::from("Loaded built-in demo: Nocturne in F (960 PPQN)");
            }
            Err(err) => {
                self.status_message = format!("Demo load error: {err}");
            }
        }
        cx.notify();
    }

    fn load_demo_song_internal(&mut self) -> Result<(), UiError> {
        let smf = generate_expressive_piano_demo()?;
        self.install_loaded_smf(smf, "Demo: Nocturne in F".to_owned())
    }

    /// Loads a Standard MIDI File (`.mid`) from disk.
    pub fn load_smf_from_path(&mut self, path: &Path) -> Result<(), UiError> {
        let smf = load_smf_file(path)?;
        let label = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("External SMF")
            .to_owned();
        self.install_loaded_smf(smf, label)?;
        self.status_message = format!("Loaded SMF: {}", path.display());
        Ok(())
    }

    fn install_loaded_smf(&mut self, smf: LoadedSmf, name: String) -> Result<(), UiError> {
        let arc_smf = Arc::new(smf);
        let chase = MidiStateChaseIndex::from_smf(&arc_smf);
        let minimap = compute_note_density_minimap(
            &arc_smf.notes,
            arc_smf.duration_us,
            MINIMAP_BUCKET_COUNT,
        )?;
        self.audio_handle.load_smf(Arc::clone(&arc_smf))?;
        self.loaded_smf = Some(arc_smf);
        self.loaded_smf_name = name;
        self.chase_index = Some(chase);
        self.minimap = Some(minimap);
        self.ab_loop_a_us = None;
        self.ab_loop_b_us = None;
        self.ab_loop_enabled = false;
        self.last_song_us = 0;
        self.pedal_smoother.reset();
        Ok(())
    }

    /// Toggles SMF Play / Pause.
    pub fn toggle_play_pause(&mut self, cx: &mut Context<Self>) {
        let currently_playing = self.audio_handle.telemetry_snapshot().is_playing;
        let next = !currently_playing;
        if next
            && let Some(ref smf) = self.loaded_smf
            && self.last_song_us >= smf.duration_us.saturating_sub(50_000)
        {
            let _ = self.audio_handle.seek_us(0);
            self.last_song_us = 0;
        }
        let _ = self.audio_handle.set_playing(next);
        self.cached_telemetry.is_playing = next;
        self.refresh_app_nap_guard();
        self.status_message = if next {
            format!("Playing {} ({:.2}x)", self.loaded_smf_name, self.playback_speed)
        } else {
            String::from("Paused (0% GPU idle when settled)")
        };
        cx.notify();
    }

    /// Stops playback and returns playhead to `0:00` with MIDI State Chase.
    pub fn stop_playback(&mut self, cx: &mut Context<Self>) {
        let _ = self.audio_handle.set_playing(false);
        let _ = self.audio_handle.seek_us(0);
        self.cached_telemetry.is_playing = false;
        self.last_song_us = 0;
        self.pedal_smoother.reset();
        self.refresh_app_nap_guard();
        self.status_message = String::from("Stopped — Playhead reset to 0:00");
        cx.notify();
    }

    /// Emergency all-sound-off Panic (resets every plugin slot and active note).
    pub fn panic(&mut self, cx: &mut Context<Self>) {
        let _ = self.audio_handle.panic();
        self.live_tracker.clear();
        self.delay_queue.clear();
        self.pc_held_pitches.clear();
        self.pc_sustain_held = false;
        self.pedal_smoother.reset();
        self.cached_telemetry.is_playing = false;
        self.refresh_app_nap_guard();
        self.status_message = String::from("PANIC — All voices & plugin buffers reset");
        cx.notify();
    }

    /// Seeks to normalized song position `ratio` in `[0.0, 1.0]` with click-free MIDI State Chase.
    pub fn seek_to_ratio(&mut self, ratio: f32, cx: &mut Context<Self>) {
        let Some(ref smf) = self.loaded_smf else {
            return;
        };
        let clamped = ratio.clamp(0.0, 1.0);
        let target_us = ((smf.duration_us as f64) * f64::from(clamped)).round() as u64;
        self.seek_to_us(target_us, cx);
    }

    /// Seeks to exact microsecond position `target_us` with click-free MIDI State Chase.
    pub fn seek_to_us(&mut self, target_us: u64, cx: &mut Context<Self>) {
        let _ = self.audio_handle.seek_us(target_us);
        self.last_song_us = target_us;
        if let Some(ref chase) = self.chase_index {
            let state = chase.state_at(target_us);
            let sustain_norm = state.max_sustain_norm();
            self.pedal_smoother.snap_to(sustain_norm);
            self.last_pedal_target = sustain_norm;
        }
        self.status_message = format!("Seek (MIDI State Chase) → {}", format_time_us(target_us));
        cx.notify();
    }

    /// Sets SMF playback speed multiplier (`0.25..=2.0`).
    pub fn set_playback_speed(&mut self, speed: f64, cx: &mut Context<Self>) {
        let clamped = speed.clamp(0.25, 2.0);
        self.playback_speed = clamped;
        let _ = self.audio_handle.set_playback_speed(clamped);
        self.status_message = format!("Playback speed: {clamped:.2}x");
        cx.notify();
    }

    /// Marks A-B loop start point A at the current playhead.
    pub fn set_loop_a(&mut self, cx: &mut Context<Self>) {
        let pos = self.current_song_us();
        self.ab_loop_a_us = Some(pos);
        if let Some(b) = self.ab_loop_b_us
            && b <= pos
        {
            self.ab_loop_b_us = None;
            self.ab_loop_enabled = false;
        }
        self.sync_ab_loop_to_audio();
        self.status_message = format!("Loop A set at {}", format_time_us(pos));
        cx.notify();
    }

    /// Marks A-B loop end point B at the current playhead and activates loop when `A < B`.
    pub fn set_loop_b(&mut self, cx: &mut Context<Self>) {
        let pos = self.current_song_us();
        let a = self.ab_loop_a_us.unwrap_or(0);
        if pos > a {
            self.ab_loop_a_us = Some(a);
            self.ab_loop_b_us = Some(pos);
            self.ab_loop_enabled = true;
            self.sync_ab_loop_to_audio();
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
        if self.ab_loop_a_us.is_none() || self.ab_loop_b_us.is_none() {
            if let Some(ref smf) = self.loaded_smf
                && smf.duration_us > 1_000_000
            {
                self.ab_loop_a_us = Some(smf.duration_us / 4);
                self.ab_loop_b_us = Some((smf.duration_us * 3) / 4);
                self.ab_loop_enabled = true;
            }
        } else {
            self.ab_loop_enabled = !self.ab_loop_enabled;
        }
        self.sync_ab_loop_to_audio();
        self.status_message = if self.ab_loop_enabled {
            String::from("A-B Loop enabled")
        } else {
            String::from("A-B Loop disabled")
        };
        cx.notify();
    }

    /// Clears the A-B loop markers.
    pub fn clear_ab_loop(&mut self, cx: &mut Context<Self>) {
        self.ab_loop_a_us = None;
        self.ab_loop_b_us = None;
        self.ab_loop_enabled = false;
        self.sync_ab_loop_to_audio();
        self.status_message = String::from("A-B Loop cleared");
        cx.notify();
    }

    fn sync_ab_loop_to_audio(&mut self) {
        let range = match (self.ab_loop_a_us, self.ab_loop_b_us) {
            (Some(a), Some(b)) if b > a => AbLoopRange::new(a, b, self.ab_loop_enabled).ok(),
            _ => None,
        };
        let _ = self.audio_handle.set_ab_loop(range);
    }

    // -------------------------------------------------------------------------
    // Recording, Retrospective Capture & Crash Recovery
    // -------------------------------------------------------------------------

    /// Starts or stops explicit high-resolution MIDI recording, saving to `./recordings/`.
    pub fn toggle_recording(&mut self, cx: &mut Context<Self>) {
        if !self.is_recording {
            self.recorded_events.clear();
            self.is_recording = true;
            self.refresh_app_nap_guard();
            self.status_message = String::from("Recording live MIDI (960 PPQN)...");
        } else {
            self.is_recording = false;
            self.refresh_app_nap_guard();
            if self.recorded_events.is_empty() {
                self.status_message = String::from("Recording stopped (no MIDI events captured)");
            } else {
                match save_events_to_recordings_dir("rec", &self.recorded_events) {
                    Ok(path) => {
                        self.status_message = format!(
                            "Saved {} events → {}",
                            self.recorded_events.len(),
                            path.display()
                        );
                    }
                    Err(err) => {
                        self.status_message = format!("Recording save failed: {err}");
                    }
                }
            }
        }
        cx.notify();
    }

    /// 1-click Retrospective MIDI Capture: extracts the latest take separated by 5s silence
    /// from the 4.0 MiB ring buffer and writes a 960 PPQN `.mid` file to `./recordings/`.
    pub fn save_retrospective_take(&mut self, cx: &mut Context<Self>) {
        match self
            .retrospective
            .export_latest_take_smf_960(DEFAULT_TAKE_SILENCE_GAP_US)
        {
            Ok(Some(smf_bytes)) => match write_smf_bytes_to_recordings_dir("retro_take", &smf_bytes)
            {
                Ok(path) => {
                    self.status_message = format!("Retrospective take saved → {}", path.display());
                }
                Err(err) => {
                    self.status_message = format!("Retrospective save failed: {err}");
                }
            },
            Ok(None) => {
                self.status_message =
                    String::from("Retrospective buffer empty — play some notes first!");
            }
            Err(err) => {
                self.status_message = format!("Retrospective export error: {err}");
            }
        }
        cx.notify();
    }

    /// Exports salvaged WAL events from a prior crashed session to `./recordings/` and clears the banner.
    pub fn recover_crash_wal(&mut self, cx: &mut Context<Self>) {
        let Some(info) = self.crash_recovery.take() else {
            return;
        };
        match save_events_to_recordings_dir("recovered", &info.events) {
            Ok(path) => {
                self.status_message = format!(
                    "Recovered {} WAL events → {}",
                    info.events.len(),
                    path.display()
                );
            }
            Err(err) => {
                self.status_message = format!("Crash recovery export failed: {err}");
            }
        }
        cx.notify();
    }

    /// Dismisses the startup crash-recovery banner without exporting.
    pub fn dismiss_crash_recovery(&mut self, cx: &mut Context<Self>) {
        self.crash_recovery = None;
        self.status_message = String::from("Crash recovery banner dismissed");
        cx.notify();
    }

    // -------------------------------------------------------------------------
    // Hardware MIDI Selection
    // -------------------------------------------------------------------------

    /// Refreshes available `midir` hardware MIDI input ports.
    pub fn refresh_midi_ports(&mut self, cx: &mut Context<Self>) {
        self.midi_ports = list_input_ports().unwrap_or_default();
        self.status_message = format!("Found {} MIDI input port(s)", self.midi_ports.len());
        cx.notify();
    }

    /// Cycles to the next available hardware MIDI input port (or disconnects after the last port).
    pub fn cycle_midi_port(&mut self, cx: &mut Context<Self>) {
        self.midi_ports = list_input_ports().unwrap_or_default();
        if self.midi_ports.is_empty() {
            self._midi_input = None;
            self.midi_rx = None;
            self.selected_midi_port = None;
            self.status_message = String::from("No hardware MIDI ports detected (use PC keys)");
            cx.notify();
            return;
        }
        let next = match self.selected_midi_port {
            None => Some(0),
            Some(i) if i + 1 < self.midi_ports.len() => Some(i + 1),
            Some(_) => None,
        };
        match next {
            Some(idx) => {
                if let Err(err) = self.connect_midi_port_internal(idx) {
                    self.status_message = format!("MIDI connect error: {err}");
                }
            }
            None => {
                self._midi_input = None;
                self.midi_rx = None;
                self.selected_midi_port = None;
                self.status_message = String::from("Hardware MIDI disconnected");
            }
        }
        cx.notify();
    }

    fn connect_midi_port_internal(&mut self, port_index: usize) -> Result<(), UiError> {
        let (mut tx, rx) = RingBuffer::<TimestampedMidiEvent>::new(2048);
        let wake_tx = self.midi_wake_tx.clone();
        let input = HardwareMidiInput::connect_by_index_with_callback(
            port_index,
            port_index as u16,
            self.clock,
            move |ev| {
                if tx.push(ev).is_ok() {
                    let _ = wake_tx.try_send(());
                }
            },
        )?;
        let port_name = input.port_name().to_owned();
        self._midi_input = Some(input);
        self.midi_rx = Some(rx);
        self.selected_midi_port = Some(port_index);
        self.status_message = format!("MIDI In connected: {port_name}");
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Instrument & FX Rack
    // -------------------------------------------------------------------------

    /// Re-scans installed macOS AudioUnit v2 instruments.
    pub fn scan_au_instruments(&mut self, cx: &mut Context<Self>) {
        self.available_au_instruments = scan_au_instruments_metadata();
        self.status_message = format!(
            "Scanned {} AUv2 instrument(s)",
            self.available_au_instruments.len()
        );
        cx.notify();
    }

    /// Switches Slot 0 to the built-in zero-allocation grand piano.
    pub fn select_builtin_piano(&mut self, cx: &mut Context<Self>) {
        let mut piano = Box::new(BuiltInPianoProcessor::new());
        if let Err(err) = piano.prepare(f64::from(self.sample_rate), MAX_PLUGIN_BLOCK_FRAMES) {
            self.status_message = format!("Built-in Piano prepare failed: {err}");
            cx.notify();
            return;
        }
        if let Err(err) = self.audio_handle.insert_processor(0, piano, None) {
            self.status_message = format!("Instrument switch failed: {err}");
        } else {
            self.selected_instrument = InstrumentSelection::BuiltInPiano;
            self.status_message = String::from("Slot 0: Built-in Grand Piano");
        }
        cx.notify();
    }

    /// Switches Slot 0 to the specified macOS AudioUnit v2 instrument (`aumu`).
    pub fn select_au_instrument(&mut self, desc: &PluginDescriptor, cx: &mut Context<Self>) {
        #[cfg(target_os = "macos")]
        {
            match msk_plugin::AudioUnitProcessor::open_uid(&desc.uid) {
                Ok(mut au) => {
                    if let Err(err) = au.prepare(f64::from(self.sample_rate), MAX_PLUGIN_BLOCK_FRAMES)
                    {
                        self.status_message = format!("AU prepare failed ({}): {err}", desc.name);
                    } else if let Err(err) =
                        self.audio_handle.insert_processor(0, Box::new(au), None)
                    {
                        self.status_message = format!("AU insert failed: {err}");
                    } else {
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
        self.reverb_enabled = !self.reverb_enabled;
        let _ = self.audio_handle.set_slot_bypass(1, !self.reverb_enabled);
        self.status_message = if self.reverb_enabled {
            String::from("FX Slot 1: Built-in Reverb ON")
        } else {
            String::from("FX Slot 1: Built-in Reverb BYPASSED")
        };
        cx.notify();
    }

    /// Adds or removes `SimulatedHighPdcFxProcessor` (`2048` samples ≈ `42.7 ms`) in Slot 2
    /// non-destructively (without touching Slot 0 or Slot 1) to demonstrate high-PDC warnings
    /// and Live Low-Latency FX Bypass.
    pub fn toggle_simulated_high_pdc_fx(&mut self, cx: &mut Context<Self>) {
        if !self.high_pdc_fx_added {
            let mut fx = Box::new(SimulatedHighPdcFxProcessor::new(DEFAULT_SIMULATED_PDC_SAMPLES));
            if let Err(err) = fx.prepare(f64::from(self.sample_rate), MAX_PLUGIN_BLOCK_FRAMES) {
                self.status_message = format!("High-PDC FX prepare failed: {err}");
                cx.notify();
                return;
            }
            if let Err(err) = self.audio_handle.insert_processor(2, fx, None) {
                self.status_message = format!("High-PDC FX insert failed: {err}");
            } else {
                self.high_pdc_fx_added = true;
                self.status_message = format!(
                    "FX Slot 2: Added Simulated High-PDC FX ({DEFAULT_SIMULATED_PDC_SAMPLES} smp ≈ {:.1} ms)",
                    (DEFAULT_SIMULATED_PDC_SAMPLES as f32 * 1000.0) / self.sample_rate as f32
                );
            }
        } else {
            if let Err(err) = self.audio_handle.remove_slot(2, None) {
                self.status_message = format!("High-PDC FX remove failed: {err}");
            } else {
                self.high_pdc_fx_added = false;
                self.status_message = String::from("FX Slot 2: Removed Simulated High-PDC FX");
            }
        }
        cx.notify();
    }

    /// 1-click Live Low-Latency Bypass: bypasses all high-PDC FX slots so effective PDC drops to 0 ms.
    pub fn toggle_live_bypass_high_pdc(&mut self, cx: &mut Context<Self>) {
        self.live_bypass_high_pdc = !self.live_bypass_high_pdc;
        let _ = self
            .audio_handle
            .set_live_bypass_high_pdc(self.live_bypass_high_pdc);
        self.status_message = if self.live_bypass_high_pdc {
            String::from("Live Low-Latency Bypass ON (high-PDC FX bypassed → 0 ms PDC)")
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
        self.audio_curve_preset = preset;
        let curve = VelocityCurve::from_preset(preset);
        self.audio_handle.set_velocity_curve(&curve);
        self.visualizer_config.velocity_curves.audio = curve;
        let _ = self.projector.set_config(self.visualizer_config.clone());
        self.status_message = format!("Audio Velocity Curve: {preset:?}");
        cx.notify();
    }

    /// Switches the Visual Velocity Curve preset.
    pub fn set_visual_curve_preset(&mut self, preset: VelocityCurvePreset, cx: &mut Context<Self>) {
        self.visual_curve_preset = preset;
        self.visualizer_config.velocity_curves.visual = VelocityCurve::from_preset(preset);
        self.visualizer_config.velocity_curves.link_visual_to_audio = false;
        let _ = self.projector.set_config(self.visualizer_config.clone());
        self.status_message = format!("Visual Velocity Curve: {preset:?}");
        cx.notify();
    }

    /// Toggles whether the Visual Velocity Curve mirrors the Audio Velocity Curve.
    pub fn toggle_link_visual_to_audio(&mut self, cx: &mut Context<Self>) {
        let linked = !self.visualizer_config.velocity_curves.link_visual_to_audio;
        self.visualizer_config.velocity_curves.link_visual_to_audio = linked;
        let _ = self.projector.set_config(self.visualizer_config.clone());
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
        let _ = self.projector.set_config(self.visualizer_config.clone());
        self.status_message = format!("Flow Mode: {mode:?}");
        cx.notify();
    }

    /// Switches note coloring mode (`Velocity` / `Track`).
    pub fn set_coloring_mode(&mut self, mode: ColoringMode, cx: &mut Context<Self>) {
        self.visualizer_config.coloring_mode = mode;
        let _ = self.projector.set_config(self.visualizer_config.clone());
        self.status_message = format!("Coloring: {mode:?}");
        cx.notify();
    }

    /// Switches between the 4 Oklch color themes.
    pub fn set_theme(&mut self, theme_id: ColorThemeId, cx: &mut Context<Self>) {
        self.visualizer_config.theme_id = theme_id;
        let _ = self.projector.set_config(self.visualizer_config.clone());
        self.status_message = format!("Theme: {theme_id:?}");
        cx.notify();
    }

    /// Switches background rendering mode (`Dark`, `Transparent`, or `ChromaKey`).
    pub fn set_background_mode(&mut self, mode: BackgroundMode, cx: &mut Context<Self>) {
        self.visualizer_config.background_mode = mode;
        let _ = self.projector.set_config(self.visualizer_config.clone());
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

    /// Selects the ViewOnly window resolution preset and resizes the ViewOnly window if open.
    pub fn set_view_only_preset(&mut self, preset: ViewOnlyPreset, cx: &mut Context<Self>) {
        self.view_only_preset = preset;
        let (w, h) = preset.dimensions_px();
        if let Some(handle) = self.view_only_window {
            let _ = handle.update(cx, |_, window, _| {
                window.resize(size(px(w), px(h)));
            });
        }
        self.status_message = format!("ViewOnly preset: {}", preset.label());
        cx.notify();
    }

    /// Opens or closes the separated zero-UI OBS [`ViewOnlyWindowView`].
    pub fn toggle_view_only_window(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.view_only_window.take() {
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
            self.refresh_app_nap_guard();
            self.status_message = String::from("ViewOnly OBS window closed");
            cx.notify();
            return;
        }

        let (w, h) = self.view_only_preset.dimensions_px();
        let controller_entity = cx.entity();
        let bounds = Bounds::new(point(px(120.0), px(120.0)), size(px(w), px(h)));
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: None,
            focus: false,
            show: true,
            is_movable: true,
            is_resizable: false,
            is_minimizable: false,
            inactive_frame_interval: None,
            low_power_frame_interval: None,
            window_background: WindowBackgroundAppearance::Transparent,
            ..Default::default()
        };

        let opening = cx.open_window(options, move |window, cx| {
            // Apply macOS NSWindow.setHasShadow(false) so OBS ScreenCaptureKit has zero dark halo.
            let _ = configure_transparent_obs_window(window);
            cx.new(|cx| ViewOnlyWindowView::new(controller_entity.clone(), window, cx))
        });

        cx.spawn(async move |this, cx| {
            if let Ok(handle) = opening.await {
                let _ = this.update(cx, |this, cx| {
                    this.view_only_window = Some(handle);
                    this.refresh_app_nap_guard();
                    this.status_message = format!(
                        "ViewOnly OBS window opened ({}, Transparent, No Shadow)",
                        this.view_only_preset.label()
                    );
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Clears the ViewOnly handle if the user closed the ViewOnly window externally.
    pub fn clear_view_only_window_ref(&mut self, cx: &mut Context<Self>) {
        self.view_only_window = None;
        self.refresh_app_nap_guard();
        cx.notify();
    }

    /// Toggles 1-window HUD visibility (immersive visualizer-only mode in the main window).
    pub fn toggle_hud_hidden(&mut self, cx: &mut Context<Self>) {
        self.hud_hidden = !self.hud_hidden;
        cx.notify();
    }

    fn refresh_app_nap_guard(&mut self) {
        let should_guard =
            self.view_only_window.is_some() || self.cached_telemetry.is_playing || self.is_recording;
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
        self.audio_handle.telemetry_snapshot()
    }

    /// Returns the active audio device display name.
    #[must_use]
    pub fn audio_device_name(&self) -> &str {
        &self.audio_device_name
    }

    /// Returns the negotiated audio buffer size in frames.
    #[must_use]
    pub const fn buffer_frames(&self) -> u32 {
        self.buffer_frames
    }

    /// Returns the loaded SMF song display title.
    #[must_use]
    pub fn loaded_smf_name(&self) -> &str {
        &self.loaded_smf_name
    }

    /// Returns the total duration of the loaded SMF in microseconds (`0` if none).
    #[must_use]
    pub fn song_duration_us(&self) -> u64 {
        self.loaded_smf.as_ref().map_or(0, |s| s.duration_us)
    }

    /// Returns the current song playhead position in microseconds.
    #[must_use]
    pub fn current_song_us(&self) -> u64 {
        let snap = self.audio_handle.telemetry_snapshot();
        if snap.is_playing {
            self.last_song_us
        } else {
            snap.song_position_us
        }
    }

    /// Returns the precomputed seek-bar [`NoteDensityMinimap`], if an SMF is loaded.
    #[must_use]
    pub fn minimap(&self) -> Option<&NoteDensityMinimap> {
        self.minimap.as_ref()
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

    /// Returns `true` if explicit MIDI recording is active.
    #[must_use]
    pub const fn is_recording(&self) -> bool {
        self.is_recording
    }

    /// Returns the number of events currently held in the retrospective ring buffer.
    #[must_use]
    pub fn retrospective_event_count(&self) -> usize {
        self.retrospective.len()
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

    /// Returns the active MIDI port display name (or `"PC Keys Only"`).
    #[must_use]
    pub fn active_midi_port_label(&self) -> String {
        if let Some(ref input) = self._midi_input {
            input.port_name().to_owned()
        } else if self.midi_ports.is_empty() {
            String::from("None (PC Keys)")
        } else {
            String::from("Disconnected")
        }
    }

    /// Returns scanned macOS AUv2 instruments.
    #[must_use]
    pub fn available_au_instruments(&self) -> &[PluginDescriptor] {
        &self.available_au_instruments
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
        self.view_only_preset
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
        self.pc_sustain_held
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

fn detect_crash_recovery_wal(wal_path: &Path) -> Option<CrashRecoveryInfo> {
    if !wal_path.exists() {
        return None;
    }
    let report = recover_wal_file(wal_path).ok()?;
    if report.events.is_empty() {
        return None;
    }
    Some(CrashRecoveryInfo {
        events: report.events,
        valid_frames: report.valid_frames,
        truncated_tail_bytes: report.truncated_tail_bytes,
    })
}

fn save_events_to_recordings_dir(
    prefix: &str,
    events: &[TimestampedMidiEvent],
) -> Result<PathBuf, UiError> {
    let smf_bytes = write_smf_960_from_events(events, DEFAULT_TEMPO_US_PER_QUARTER)?;
    write_smf_bytes_to_recordings_dir(prefix, &smf_bytes)
}

fn write_smf_bytes_to_recordings_dir(prefix: &str, smf_bytes: &[u8]) -> Result<PathBuf, UiError> {
    let dir = PathBuf::from(RECORDINGS_DIR);
    std::fs::create_dir_all(&dir)?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let path = dir.join(format!("{prefix}_{ts}.mid"));
    write_smf_file(&path, smf_bytes)?;
    Ok(path)
}

fn spawn_midi_wake_task(
    wake_rx: Receiver<()>,
    cx: &mut Context<AppController>,
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        while wake_rx.recv().await.is_ok() {
            let alive = this.update(cx, |controller, cx| {
                if controller.drain_hardware_midi_ring() {
                    cx.notify();
                }
            });
            if alive.is_err() {
                break;
            }
        }
    })
}

fn spawn_maintenance_task(cx: &mut Context<AppController>) -> Task<()> {
    cx.spawn(async move |this, cx| {
        loop {
            cx.background_executor()
                .timer(Duration::from_secs(1))
                .await;
            let alive = this.update(cx, |controller, cx| {
                let prev_playing = controller.cached_telemetry.is_playing;
                controller.run_maintenance();
                if prev_playing != controller.cached_telemetry.is_playing {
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
    let clock = MonotonicClock::new();
    let config = AudioEngineConfig::default();
    let (mut audio_handle, kernel) = create_default_audio_engine(config)?;

    let (audio_stream, audio_device_name, sample_rate, buffer_frames) =
        match CpalAudioStream::start(kernel, None, Some(config.buffer_frames), clock) {
            Ok(stream) => {
                let dev = stream.device_name.clone();
                let sr = stream.sample_rate;
                let buf = stream.buffer_frames;
                (Some(stream), dev, sr, buf)
            }
            Err(err) => (
                None,
                format!("Offline ({err})"),
                config.sample_rate,
                config.buffer_frames,
            ),
        };

    let cached_telemetry = audio_handle.telemetry_snapshot();
    let wal_path = PathBuf::from(WAL_RECOVERY_PATH);
    let crash_recovery = detect_crash_recovery_wal(&wal_path);
    let wal_writer = MidiWalWriter::create(&wal_path).ok();
    let midi_ports = list_input_ports().unwrap_or_default();
    let (midi_wake_tx, midi_wake_rx) = async_channel::bounded::<()>(1);
    let available_au_instruments = scan_au_instruments_metadata();

    let default_viewport = Viewport::new(1280.0, 720.0, DEFAULT_KEYBOARD_HEIGHT_RATIO)?;
    let visualizer_config = VisualizerConfig::default();
    let projector = VisualizerProjector::new(default_viewport, visualizer_config.clone())?;

    let audio_curve = VelocityCurve::from_preset(VelocityCurvePreset::Linear);
    audio_handle.set_velocity_curve(&audio_curve);
    let now_us = clock.now_us();

    let entity = cx.new(move |cx| {
        let mut controller = AppController {
            clock,
            audio_handle,
            _audio_stream: audio_stream,
            audio_device_name,
            sample_rate,
            buffer_frames,
            midi_ports,
            selected_midi_port: None,
            _midi_input: None,
            midi_rx: None,
            midi_wake_tx,
            pc_held_pitches: HashSet::new(),
            pc_sustain_held: false,
            retrospective: RetrospectiveMidiBuffer::new(),
            wal_writer,
            wal_pending: Vec::with_capacity(256),
            crash_recovery,
            is_recording: false,
            recorded_events: Vec::new(),
            loaded_smf: None,
            loaded_smf_name: String::from("No MIDI Loaded"),
            chase_index: None,
            minimap: None,
            playback_speed: 1.0,
            ab_loop_a_us: None,
            ab_loop_b_us: None,
            ab_loop_enabled: false,
            last_song_us: 0,
            manual_av_offset_ms: 0.0,
            obs_visual_offset_ms: 0.0,
            projector,
            visualizer_config,
            audio_curve_preset: VelocityCurvePreset::Linear,
            visual_curve_preset: VelocityCurvePreset::Linear,
            delay_queue: LiveVisualDelayQueue::default(),
            live_tracker: LiveNoteStateTracker::new(),
            pedal_smoother: PedalSmoother::default(),
            last_pedal_target: 0.0,
            ready_visual_scratch: Vec::with_capacity(256),
            projectable_scratch: Vec::with_capacity(512),
            last_frame_us: now_us,
            cached_telemetry,
            available_au_instruments,
            selected_instrument: InstrumentSelection::BuiltInPiano,
            reverb_enabled: true,
            high_pdc_fx_added: false,
            live_bypass_high_pdc: false,
            view_only_preset: ViewOnlyPreset::Hd720,
            view_only_window: None,
            hud_hidden: false,
            status_message: String::from("Ready — Built-in Piano + Reverb active"),
            _app_nap_guard: None,
            _background_tasks: Vec::new(),
        };

        if let Some(path) = initial_midi_path {
            if let Err(err) = controller.load_smf_from_path(&path) {
                controller.status_message = format!("Failed to load {}: {err}", path.display());
                let _ = controller.load_demo_song_internal();
            }
        } else {
            let _ = controller.load_demo_song_internal();
        }

        if !controller.midi_ports.is_empty() {
            let _ = controller.connect_midi_port_internal(0);
        }

        let midi_task = spawn_midi_wake_task(midi_wake_rx, cx);
        let maint_task = spawn_maintenance_task(cx);
        controller._background_tasks.push(midi_task);
        controller._background_tasks.push(maint_task);
        controller
    });

    Ok(entity)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
