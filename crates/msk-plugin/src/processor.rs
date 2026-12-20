//! Core real-time plugin processor trait, sample-accurate events, and transport context.

use crate::error::PluginError;
use serde::{Deserialize, Serialize};

/// Hard upper bound on audio frames passed to any [`RealtimeAudioProcessor::process`] call.
///
/// Matches `docs/architecture.md` §4.3: host audio callbacks exceeding this size MUST be
/// sliced into sub-blocks `<= MAX_PLUGIN_BLOCK_FRAMES` to prevent third-party plugin buffer
/// overruns and keep scratch buffers bounded on the audio thread.
pub const MAX_PLUGIN_BLOCK_FRAMES: usize = 512;

/// Plugin binary / host format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PluginFormat {
    /// Zero-dependency native Rust DSP built into `midiseokey`.
    BuiltIn,
    /// SoundFont 2 (`.sf2`) powered by `rustysynth`.
    SoundFont,
    /// Steinberg VST3 plugin (macOS / Windows).
    Vst3,
    /// Apple AudioUnit v2 plugin (macOS `aumu` / `aufx`).
    AudioUnit,
}

/// Functional category of a plugin slot in the audio chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PluginCategory {
    /// MIDI-driven sound generator (Slot 0 by default).
    Instrument,
    /// Stereo audio effect processor (Slots 1..15).
    Effect,
}

/// Typed sample-accurate event payload delivered to [`RealtimeAudioProcessor::process`].
///
/// Preserves full 14-bit (`CA-031` `CC88`) / floating-point velocity without quantizing down
/// to 7-bit MIDI before reaching floating-point instruments (such as VST3 or the built-in piano).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PluginEventKind {
    /// Note On with continuous normalized velocity (`0.0..=1.0`) and 14-bit velocity (`1..=16383`).
    NoteOn {
        /// MIDI channel (`0..=15`).
        channel: u8,
        /// MIDI note number (`0..=127`).
        pitch: u8,
        /// Continuous velocity in `[0.0, 1.0]` (after audio `VelocityCurve` evaluation).
        velocity_norm: f32,
        /// 14-bit CA-031 velocity (`1..=16383`) corresponding to `velocity_norm`.
        velocity_14bit: u16,
    },
    /// Note Off with normalized release velocity (`0.0..=1.0`).
    NoteOff {
        /// MIDI channel (`0..=15`).
        channel: u8,
        /// MIDI note number (`0..=127`).
        pitch: u8,
        /// Normalized release velocity in `[0.0, 1.0]`.
        release_velocity_norm: f32,
    },
    /// MIDI Control Change (`CC64`, `CC66`, `CC67`, `CC120`, `CC123`, etc.).
    ControlChange {
        /// MIDI channel (`0..=15`).
        channel: u8,
        /// Controller number (`0..=127`).
        controller: u8,
        /// 7-bit controller value (`0..=127`).
        value: u8,
    },
    /// 14-bit Pitch Bend (`0..=16383`, center = `8192`).
    PitchBend {
        /// MIDI channel (`0..=15`).
        channel: u8,
        /// Raw 14-bit unsigned pitch bend value.
        value: u16,
    },
    /// MIDI Program Change (`0..=127`).
    ProgramChange {
        /// MIDI channel (`0..=15`).
        channel: u8,
        /// Program number (`0..=127`).
        program: u8,
    },
    /// Polyphonic Key Pressure / Aftertouch (`0..=127`).
    PolyPressure {
        /// MIDI channel (`0..=15`).
        channel: u8,
        /// MIDI note number (`0..=127`).
        pitch: u8,
        /// Pressure value (`0..=127`).
        pressure: u8,
    },
    /// Channel Pressure / Aftertouch (`0..=127`).
    ChannelPressure {
        /// MIDI channel (`0..=15`).
        channel: u8,
        /// Pressure value (`0..=127`).
        pressure: u8,
    },
    /// Normalized plugin parameter automation / GUI edit (`0.0..=1.0`).
    ParameterChange {
        /// Plugin-defined parameter identifier.
        param_id: u32,
        /// Normalized parameter value in `[0.0, 1.0]`.
        normalized_value: f64,
    },
}

/// A single event stamped with its exact sample frame offset inside the current audio block.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SampleAccurateEvent {
    /// Frame offset from the start of the current processing block (`0..frames`).
    pub sample_offset: u32,
    /// Hardware input for separate built-in piano voices and controllers. External hosts ignore this flag.
    pub hardware_input: bool,
    /// Event payload.
    pub kind: PluginEventKind,
}

impl SampleAccurateEvent {
    /// Creates a new [`SampleAccurateEvent`] with the given `sample_offset` and `kind`.
    #[inline]
    #[must_use]
    pub const fn new(sample_offset: u32, kind: PluginEventKind) -> Self {
        Self {
            sample_offset,
            hardware_input: false,
            kind,
        }
    }

    /// Creates a `NoteOn` event from normalized velocity (`0.0..=1.0`).
    #[inline]
    #[must_use]
    pub fn note_on(sample_offset: u32, channel: u8, pitch: u8, velocity_norm: f32) -> Self {
        let clamped = velocity_norm.clamp(0.0, 1.0);
        let raw_14 = ((clamped * 16_383.0).round() as u16).clamp(1, 16_383);
        Self {
            sample_offset,
            hardware_input: false,
            kind: PluginEventKind::NoteOn {
                channel: channel & 0x0F,
                pitch: pitch & 0x7F,
                velocity_norm: clamped,
                velocity_14bit: raw_14,
            },
        }
    }

    /// Creates a `NoteOn` event with explicit 14-bit and normalized velocity.
    #[inline]
    #[must_use]
    pub fn note_on_14bit(
        sample_offset: u32,
        channel: u8,
        pitch: u8,
        velocity_norm: f32,
        velocity_14bit: u16,
    ) -> Self {
        Self {
            sample_offset,
            hardware_input: false,
            kind: PluginEventKind::NoteOn {
                channel: channel & 0x0F,
                pitch: pitch & 0x7F,
                velocity_norm: velocity_norm.clamp(0.0, 1.0),
                velocity_14bit: velocity_14bit.clamp(1, 16_383),
            },
        }
    }

    /// Creates a `NoteOff` event.
    #[inline]
    #[must_use]
    pub fn note_off(
        sample_offset: u32,
        channel: u8,
        pitch: u8,
        release_velocity_norm: f32,
    ) -> Self {
        Self {
            sample_offset,
            hardware_input: false,
            kind: PluginEventKind::NoteOff {
                channel: channel & 0x0F,
                pitch: pitch & 0x7F,
                release_velocity_norm: release_velocity_norm.clamp(0.0, 1.0),
            },
        }
    }

    /// Creates a `ControlChange` event.
    #[inline]
    #[must_use]
    pub const fn control_change(
        sample_offset: u32,
        channel: u8,
        controller: u8,
        value: u8,
    ) -> Self {
        Self {
            sample_offset,
            hardware_input: false,
            kind: PluginEventKind::ControlChange {
                channel: channel & 0x0F,
                controller: controller & 0x7F,
                value: value & 0x7F,
            },
        }
    }

    /// Creates a 14-bit `PitchBend` event.
    #[inline]
    #[must_use]
    pub const fn pitch_bend(sample_offset: u32, channel: u8, value: u16) -> Self {
        let clamped = if value > 16_383 { 16_383 } else { value };
        Self {
            sample_offset,
            hardware_input: false,
            kind: PluginEventKind::PitchBend {
                channel: channel & 0x0F,
                value: clamped,
            },
        }
    }

    /// Creates a `ProgramChange` event.
    #[inline]
    #[must_use]
    pub const fn program_change(sample_offset: u32, channel: u8, program: u8) -> Self {
        Self {
            sample_offset,
            hardware_input: false,
            kind: PluginEventKind::ProgramChange {
                channel: channel & 0x0F,
                program: program & 0x7F,
            },
        }
    }

    /// Creates a normalized `ParameterChange` event.
    #[inline]
    #[must_use]
    pub fn parameter_change(sample_offset: u32, param_id: u32, normalized_value: f64) -> Self {
        Self {
            sample_offset,
            hardware_input: false,
            kind: PluginEventKind::ParameterChange {
                param_id,
                normalized_value: normalized_value.clamp(0.0, 1.0),
            },
        }
    }

    /// Returns a copy of this event with a new `sample_offset`.
    #[inline]
    #[must_use]
    pub const fn with_offset(mut self, sample_offset: u32) -> Self {
        self.sample_offset = sample_offset;
        self
    }
}

/// Valid transport & timing context supplied on every audio block (VST3 `ProcessContext` / AU `HostCallbackInfo`).
///
/// Always populated with finite, valid values so tempo-synced effects and spatial processors
/// never encounter null or zeroed transport state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProcessTransportContext {
    /// Current audio sample rate in Hz (e.g., `48_000.0`).
    pub sample_rate: f64,
    /// Active musical tempo in beats per minute (BPM, e.g., `120.0`).
    pub tempo_bpm: f64,
    /// Whether SMF transport is actively playing.
    pub is_playing: bool,
    /// Musical timeline position in samples (at current playback rate).
    pub project_time_samples: i64,
    /// Musical position integrated over the tempo map, when supplied by the host.
    pub song_beats: Option<f64>,
    /// Monotonically increasing continuous audio stream sample counter.
    pub continuous_time_samples: i64,
    /// Time signature numerator (e.g., `4` for 4/4).
    pub time_sig_numerator: u16,
    /// Time signature denominator (e.g., `4` for 4/4).
    pub time_sig_denominator: u16,
}

impl Default for ProcessTransportContext {
    fn default() -> Self {
        Self {
            sample_rate: 48_000.0,
            tempo_bpm: 120.0,
            is_playing: false,
            project_time_samples: 0,
            song_beats: None,
            continuous_time_samples: 0,
            time_sig_numerator: 4,
            time_sig_denominator: 4,
        }
    }
}

impl ProcessTransportContext {
    /// Creates a valid transport context for `sample_rate` Hz at 120 BPM (4/4).
    #[inline]
    #[must_use]
    pub const fn new(sample_rate: f64) -> Self {
        Self {
            sample_rate,
            tempo_bpm: 120.0,
            is_playing: false,
            project_time_samples: 0,
            song_beats: None,
            continuous_time_samples: 0,
            time_sig_numerator: 4,
            time_sig_denominator: 4,
        }
    }

    /// Returns a copy advanced forward by `frames` samples.
    #[inline]
    #[must_use]
    pub const fn advanced(mut self, frames: usize) -> Self {
        let delta = frames as i64;
        self.continuous_time_samples = self.continuous_time_samples.saturating_add(delta);
        if self.is_playing {
            self.project_time_samples = self.project_time_samples.saturating_add(delta);
            if let Some(beats) = &mut self.song_beats {
                *beats += frames as f64 * self.tempo_bpm / (60.0 * self.sample_rate);
            }
        }
        self
    }

    /// Returns the current musical beat position (quarter notes) from the map or a constant-tempo clock.
    #[inline]
    #[must_use]
    pub fn project_time_beats(&self) -> f64 {
        if let Some(beats) = self.song_beats {
            return beats;
        }
        if self.sample_rate <= 0.0 || self.tempo_bpm <= 0.0 {
            return 0.0;
        }
        let seconds = (self.project_time_samples.max(0) as f64) / self.sample_rate;
        seconds * (self.tempo_bpm / 60.0)
    }
}

/// Validates `sample_rate` and `max_block_frames` for [`RealtimeAudioProcessor::prepare`].
pub fn validate_prepare_params(
    sample_rate: f64,
    max_block_frames: usize,
) -> Result<(), PluginError> {
    if !sample_rate.is_finite() || sample_rate <= 0.0 {
        return Err(PluginError::InvalidSampleRate { sample_rate });
    }
    if max_block_frames == 0 || max_block_frames > MAX_PLUGIN_BLOCK_FRAMES {
        return Err(PluginError::InvalidBlockSize {
            frames: max_block_frames,
            max_allowed: MAX_PLUGIN_BLOCK_FRAMES,
        });
    }
    Ok(())
}

/// Unified real-time audio processor trait implemented by built-in DSP, SoundFont, AUv2, and VST3 hosts.
///
/// # Real-Time Safety Contract
/// Implementations MUST NOT allocate heap memory, acquire blocking locks, perform disk I/O,
/// or panic inside [`Self::process`] or [`Self::reset`]. All heap buffers MUST be pre-allocated
/// in [`Self::prepare`] (off the audio thread).
pub trait RealtimeAudioProcessor: Send {
    /// Updates per-channel stereo gains for hardware notes on supported instruments.
    fn set_hardware_mix(&mut self, _gains: &[[f32; 2]; 16]) {}

    /// Human-readable display name of this processor.
    fn name(&self) -> &str;

    /// Whether this processor acts as a MIDI [`PluginCategory::Instrument`] or audio [`PluginCategory::Effect`].
    fn category(&self) -> PluginCategory;

    /// Underlying plugin host format.
    fn format(&self) -> PluginFormat {
        PluginFormat::BuiltIn
    }

    /// Prepares internal DSP state and pre-allocates buffers for `sample_rate` and `max_block_frames`.
    ///
    /// Called off the real-time audio thread before insertion into `SlotArena`.
    fn prepare(&mut self, sample_rate: f64, max_block_frames: usize) -> Result<(), PluginError>;

    /// Processes a single stereo block in place with sample-accurate events.
    ///
    /// - For [`PluginCategory::Instrument`], implementations write synthesized stereo audio into
    ///   `left` and `right` (replacing or clearing prior contents).
    /// - For [`PluginCategory::Effect`], implementations transform `left` and `right` in place.
    /// - `left.len() == right.len() <= MAX_PLUGIN_BLOCK_FRAMES` is guaranteed by the host.
    /// - `events` are sorted in non-decreasing `sample_offset` order.
    fn process(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        events: &[SampleAccurateEvent],
        transport: &ProcessTransportContext,
    );

    /// Resets voices, delay lines, and filters immediately (used for Panic and Export handoff).
    fn reset(&mut self);

    /// Reports the processor's algorithmic latency (Plugin Delay Compensation) in samples.
    fn latency_samples(&self) -> u32 {
        0
    }

    /// Serializes the processor's preset / state into an opaque byte blob.
    fn save_state(&self) -> Result<Vec<u8>, PluginError> {
        Ok(Vec::new())
    }

    /// Restores processor state previously produced by [`Self::save_state`].
    fn load_state(&mut self, _state: &[u8]) -> Result<(), PluginError> {
        Ok(())
    }

    /// Returns the number of automatable parameters exposed by this processor.
    fn parameter_count(&self) -> usize {
        0
    }

    /// Sets a normalized parameter (`0.0..=1.0`) directly (real-time safe).
    fn set_parameter(&mut self, _param_id: u32, _normalized_value: f64) {}
}
