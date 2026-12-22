//! Lock-free command and async garbage disposal message types for the audio engine.
//!
//! All heap-owning payloads are boxed so:
//! 1. `AudioCommand` remains compact and cache-friendly inside `rtrb`.
//! 2. Any retired slot, SMF, seek payload, or A-B loop config is pushed into `garbage_tx` as
//!    [`AudioGarbage`] and dropped off the real-time audio thread!

use crate::arena::{PluginSlot, RoutingPlan};
use crate::scheduler::{PreparedAbLoop, PreparedSeek, PreparedSmfPlayback};

/// Control commands sent from UI / worker threads to the real-time audio thread via `rtrb`.
pub enum AudioCommand {
    /// Prepared dry monitor and Master worker for a block-boundary switch.
    #[doc(hidden)]
    StartMonitor(Box<crate::monitor::Split>),
    /// Volume of the dry piano, never forwarded to a selected plug-in.
    #[doc(hidden)]
    MonitorVolume(f64),
    /// Gives one Part its own instrument, or returns it to the shared one.
    #[doc(hidden)]
    SetPart(Box<crate::monitor::NewPart>),
    /// New routed channel of each Part's instrument, indexed by the old one.
    #[doc(hidden)]
    MoveParts([u8; 16]),
    /// Switches to the new hardware input at a block boundary.
    HardwareMidi(rtrb::Consumer<(u64, msk_core::TimestampedMidiEvent)>),
    /// Replaces only the specified hardware input (0..16).
    HardwareMidiAt(usize, rtrb::Consumer<(u64, msk_core::TimestampedMidiEvent)>),
    /// Hardware FIFO with a connection-local overflow handshake.
    ManagedHardwareMidi(
        usize,
        rtrb::Consumer<(u64, msk_core::TimestampedMidiEvent)>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    ),
    /// Non-destructively inserts or replaces a single prepared slot (`0..MAX_SLOTS`).
    InsertSlot {
        /// Target slot index (`0..MAX_SLOTS`).
        slot_id: usize,
        /// Prepared plugin slot ready for real-time execution.
        slot: Box<PluginSlot>,
        /// Optional updated routing plan applied atomically alongside insertion.
        new_routing: Option<RoutingPlan>,
    },
    /// Removes `slot_id` and moves the retired slot into `garbage_tx` for async disposal.
    RemoveSlot {
        /// Slot index to remove (`0..MAX_SLOTS`).
        slot_id: usize,
        /// Optional updated routing plan applied atomically.
        new_routing: Option<RoutingPlan>,
    },
    /// Replaces only the O(1) [`RoutingPlan`] order without touching any plugin instances.
    UpdateRouting(RoutingPlan),
    /// Toggles an individual slot's bypass state.
    SetSlotBypass {
        /// Target slot index.
        slot_id: usize,
        /// `true` to bypass this slot.
        bypassed: bool,
    },
    /// Enables or disables Live Low-Latency FX Bypass (`effective_pdc -> 0` for high-PDC FX).
    SetLiveBypassHighPdc(bool),
    /// Updates the high-PDC warning threshold in milliseconds (default `10.0`).
    SetPdcWarningThresholdMs(f32),
    /// Refreshes a slot's cached `latency_samples` (e.g., after VST3 `kLatencyChanged`).
    RefreshSlotLatency {
        /// Target slot index.
        slot_id: usize,
    },
    /// Sends a normalized parameter value directly to `slot_id`.
    SetSlotParameter {
        /// Target slot index.
        slot_id: usize,
        /// Plugin parameter ID.
        param_id: u32,
        /// Normalized value in `[0.0, 1.0]`.
        normalized_value: f64,
    },
    /// Loads a prepared SMF song + [`msk_midi::MidiStateChaseIndex`] for sample-accurate playback.
    LoadSmf(Box<PreparedSmfPlayback>),
    /// Starts or pauses SMF playback.
    SetPlaying(bool),
    /// Sets SMF playback speed multiplier (`0.25..=2.0`).
    SetPlaybackSpeed(f64),
    /// Performs a click-free Seek using pre-computed `MidiStateChaseIndex` restoration events.
    Seek(Box<PreparedSeek>),
    /// Sets or clears a pre-computed A-B loop range.
    SetAbLoop(Option<Box<PreparedAbLoop>>),
    /// Emergency all-sound-off Panic: calls `reset()` on every slot and clears active voices.
    Panic,
}

/// Retired heap objects sent from the real-time audio thread to a background collector thread
/// via `rtrb` so `Drop` / `free()` NEVER executes on the audio thread.
pub enum AudioGarbage {
    /// Retired dry monitor and queue storage.
    Monitor(Box<crate::monitor::Split>),
    /// A Part's retired instrument and effects.
    Part(Box<crate::monitor::NewPart>),
    /// Retire the overflow flag together with its receiver off the audio thread.
    ManagedHardwareMidi(
        rtrb::Consumer<(u64, msk_core::TimestampedMidiEvent)>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    ),
    /// Old hardware receiver, including any stale queued notes.
    HardwareMidi(rtrb::Consumer<(u64, msk_core::TimestampedMidiEvent)>),
    /// Retired plugin slot (and its underlying VST3 / AU / SoundFont / DSP instance).
    Slot(Box<PluginSlot>),
    /// Retired SMF song and chase index.
    Smf(Box<PreparedSmfPlayback>),
    /// Consumed seek command payload.
    Seek(Box<PreparedSeek>),
    /// Retired A-B loop configuration.
    AbLoop(Box<PreparedAbLoop>),
}

impl AudioCommand {
    pub(crate) fn is_rack_command(&self) -> bool {
        matches!(
            self,
            Self::InsertSlot { .. }
                | Self::RemoveSlot { .. }
                | Self::SetPart(_)
                | Self::MoveParts(_)
                | Self::UpdateRouting(_)
                | Self::SetSlotBypass { .. }
                | Self::SetLiveBypassHighPdc(_)
                | Self::SetPdcWarningThresholdMs(_)
                | Self::RefreshSlotLatency { .. }
                | Self::SetSlotParameter { .. }
        )
    }
}

impl crate::SlotArena {
    /// Apply to the single owner of the selected instrument and effects.
    /// The callback must retire the displaced processor via its GC queue.
    pub(crate) fn apply_command(&mut self, cmd: AudioCommand) -> Option<Box<PluginSlot>> {
        match cmd {
            AudioCommand::InsertSlot {
                slot_id,
                slot,
                new_routing,
            } => {
                return self.insert_slot_rt(slot_id, slot, new_routing);
            }
            AudioCommand::RemoveSlot {
                slot_id,
                new_routing,
            } => {
                return self.remove_slot(slot_id, new_routing).ok().flatten();
            }
            AudioCommand::UpdateRouting(plan) => self.update_routing(plan),
            AudioCommand::SetSlotBypass { slot_id, bypassed } => {
                self.set_slot_bypass(slot_id, bypassed)
            }
            AudioCommand::SetLiveBypassHighPdc(enabled) => self.set_live_bypass_high_pdc(enabled),
            AudioCommand::SetPdcWarningThresholdMs(ms) => self.set_pdc_warning_threshold_ms(ms),
            AudioCommand::RefreshSlotLatency { slot_id } => self.refresh_slot_latency(slot_id),
            AudioCommand::SetSlotParameter {
                slot_id,
                param_id,
                normalized_value,
            } => {
                self.set_slot_parameter(slot_id, param_id, normalized_value);
            }
            _ => debug_assert!(false, "only rack commands may reach SlotArena"),
        }
        None
    }
}
