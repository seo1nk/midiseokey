//! Non-destructive plugin slot arena (`SlotArena`) with O(1) routing updates,
//! high-PDC warning detection, Live Low-Latency FX Bypass, and async slot disposal.
//!
//! Per `docs/architecture.md` §4.2 & §5.2:
//! - Holds up to `MAX_SLOTS = 16` plugin slots (`Slot 0` = primary Instrument, `Slots 1..15` = FX).
//! - Inserting, removing, bypassing, or reordering FX slots NEVER touches or reloads Slot 0.
//! - Retired `Box<PluginSlot>` instances are moved into `garbage_tx` (`rtrb`) for off-RT `Drop`.
//! - When total chain PDC exceeds `pdc_warning_threshold_ms` (default `10.0 ms`), `PdcStatus`
//!   raises a warning; enabling Live Low-Latency FX Bypass temporarily bypasses FX slots with
//!   `latency_samples > 0` while retaining instrument PDC and zero-latency FX (like reverb) keep running.

use crate::error::AudioError;
use msk_plugin::{
    MAX_PLUGIN_BLOCK_FRAMES, PluginCategory, PluginEventKind, ProcessTransportContext,
    RealtimeAudioProcessor, SampleAccurateEvent,
};

/// Maximum number of slots in [`SlotArena`] (Slot 0 = Instrument, Slots 1..15 = FX).
pub const MAX_SLOTS: usize = 16;

/// Default PDC warning threshold in milliseconds (`10.0 ms` per `docs/architecture.md` §5.2).
pub const DEFAULT_PDC_WARNING_THRESHOLD_MS: f32 = 10.0;

/// Single occupied plugin slot inside [`SlotArena`].
pub struct PluginSlot {
    /// Owned real-time audio processor (already `prepare()`d off the audio thread).
    pub processor: Box<dyn RealtimeAudioProcessor>,
    /// Individual user bypass toggle.
    pub bypassed: bool,
    /// Cached algorithmic latency in samples (`processor.latency_samples()`).
    pub latency_samples: u32,
    /// Share of the effect in its output. It fades when the effect joins or
    /// leaves the chain, unless a latency jumps at the same time anyway.
    wet: f32,
}

/// Frames in which an effect without latency fades in or out, about 5 ms.
const FADE_FRAMES: f32 = 256.;

impl PluginSlot {
    /// Wraps a prepared [`RealtimeAudioProcessor`] into a [`PluginSlot`].
    #[must_use]
    pub fn new(processor: Box<dyn RealtimeAudioProcessor>) -> Self {
        let latency_samples = processor.latency_samples();
        Self {
            processor,
            bypassed: false,
            latency_samples,
            wet: 0.,
        }
    }

    /// Refreshes cached `latency_samples` from the underlying processor (e.g., after `kLatencyChanged`).
    #[inline]
    pub fn refresh_latency(&mut self) -> u32 {
        self.latency_samples = self.processor.latency_samples();
        self.latency_samples
    }
}

/// Small, `Copy` O(1) routing execution plan (`docs/architecture.md` §4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutingPlan {
    /// Ordered slot indices (`0..MAX_SLOTS`) executed sequentially during each sub-block.
    pub active_slots: [u8; MAX_SLOTS],
    /// Number of valid entries in `active_slots` (`0..=MAX_SLOTS`).
    pub len: u8,
    /// Effective total PDC samples of the active chain (after bypasses).
    pub total_pdc_samples: u32,
}

impl Default for RoutingPlan {
    fn default() -> Self {
        Self::empty()
    }
}

impl RoutingPlan {
    /// Creates an empty routing plan.
    #[inline]
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            active_slots: [0; MAX_SLOTS],
            len: 0,
            total_pdc_samples: 0,
        }
    }

    /// Creates a validated [`RoutingPlan`] from an ordered slice of unique slot IDs (`0..MAX_SLOTS`).
    pub fn from_order(order: &[u8]) -> Result<Self, AudioError> {
        if order.len() > MAX_SLOTS {
            return Err(AudioError::InvalidRoutingPlan(format!(
                "order length {} exceeds MAX_SLOTS ({MAX_SLOTS})",
                order.len()
            )));
        }
        let mut seen_mask = 0_u16;
        let mut active_slots = [0_u8; MAX_SLOTS];
        for (i, &slot_id) in order.iter().enumerate() {
            if usize::from(slot_id) >= MAX_SLOTS {
                return Err(AudioError::SlotOutOfRange {
                    slot_id: usize::from(slot_id),
                    max_slots: MAX_SLOTS,
                });
            }
            let bit = 1_u16 << slot_id;
            if (seen_mask & bit) != 0 {
                return Err(AudioError::InvalidRoutingPlan(format!(
                    "duplicate slot_id {slot_id} in routing order"
                )));
            }
            seen_mask |= bit;
            active_slots[i] = slot_id;
        }
        Ok(Self {
            active_slots,
            len: order.len() as u8,
            total_pdc_samples: 0,
        })
    }

    /// Returns the active ordered slice of slot indices.
    #[inline]
    #[must_use]
    pub fn slots(&self) -> &[u8] {
        &self.active_slots[..usize::from(self.len).min(MAX_SLOTS)]
    }
}

/// Summary of chain Plugin Delay Compensation (PDC), high-PDC warning, and Live Bypass state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PdcStatus {
    /// Instrument contribution to both raw and effective PDC.
    pub instrument_pdc_samples: u32,
    /// Sum of PDC samples across all non-user-bypassed slots in the routing plan (ignoring Live Bypass).
    pub raw_total_pdc_samples: u32,
    /// Actual active PDC samples after applying Live Low-Latency FX Bypass.
    pub effective_pdc_samples: u32,
    /// Raw chain PDC in milliseconds.
    pub raw_pdc_ms: f32,
    /// Effective active PDC in milliseconds.
    pub effective_pdc_ms: f32,
    /// `true` when `raw_pdc_ms > pdc_warning_threshold_ms`.
    pub warning_active: bool,
    /// `true` when Live Low-Latency FX Bypass is enabled.
    pub live_bypass_active: bool,
}

/// Fixed-capacity non-destructive plugin slot arena running on the real-time audio thread.
pub struct SlotArena {
    slots: [Option<Box<PluginSlot>>; MAX_SLOTS],
    routing: RoutingPlan,
    sample_rate: u32,
    pdc_warning_threshold_ms: f32,
    live_bypass_high_pdc: bool,
    pdc_status: PdcStatus,
    active_effects: u16,
    /// Pre-allocated stereo work buffers (`MAX_PLUGIN_BLOCK_FRAMES`) for zero-alloc processing.
    work_left: [f32; MAX_PLUGIN_BLOCK_FRAMES],
    work_right: [f32; MAX_PLUGIN_BLOCK_FRAMES],
    dry: [[f32; MAX_PLUGIN_BLOCK_FRAMES]; 2],
    /// Nothing has sounded before the first block, so nothing needs a fade.
    started: bool,
}

impl SlotArena {
    /// Creates an empty [`SlotArena`] configured for `sample_rate` Hz.
    #[must_use]
    pub fn new(sample_rate: u32, pdc_warning_threshold_ms: f32) -> Self {
        Self {
            slots: [const { None }; MAX_SLOTS],
            routing: RoutingPlan::empty(),
            sample_rate: sample_rate.max(1),
            pdc_warning_threshold_ms: pdc_warning_threshold_ms.max(0.0),
            live_bypass_high_pdc: false,
            active_effects: 0,
            pdc_status: PdcStatus {
                instrument_pdc_samples: 0,
                raw_total_pdc_samples: 0,
                effective_pdc_samples: 0,
                raw_pdc_ms: 0.0,
                effective_pdc_ms: 0.0,
                warning_active: false,
                live_bypass_active: false,
            },
            work_left: [0.0; MAX_PLUGIN_BLOCK_FRAMES],
            work_right: [0.0; MAX_PLUGIN_BLOCK_FRAMES],
            dry: [[0.; MAX_PLUGIN_BLOCK_FRAMES]; 2],
            started: false,
        }
    }

    /// Inserts or replaces `slot_id` without disturbing any other slot in the arena.
    ///
    /// Returns any displaced `Box<PluginSlot>` so the caller can forward it to `garbage_tx`
    /// instead of dropping it on the audio thread!
    pub fn insert_slot(
        &mut self,
        slot_id: usize,
        slot: Box<PluginSlot>,
        new_routing: Option<RoutingPlan>,
    ) -> Result<Option<Box<PluginSlot>>, AudioError> {
        if slot_id >= MAX_SLOTS {
            return Err(AudioError::SlotOutOfRange {
                slot_id,
                max_slots: MAX_SLOTS,
            });
        }
        Ok(self.insert_slot_rt(slot_id, slot, new_routing))
    }

    // Never consume ownership on rejection: the RT caller must retire even an invalid slot.
    pub(crate) fn insert_slot_rt(
        &mut self,
        slot_id: usize,
        slot: Box<PluginSlot>,
        new_routing: Option<RoutingPlan>,
    ) -> Option<Box<PluginSlot>> {
        let Some(target) = self.slots.get_mut(slot_id) else {
            return Some(slot);
        };
        let retired = target.replace(slot);
        if let Some(plan) = new_routing {
            self.routing = plan;
        } else if !self.routing.slots().contains(&(slot_id as u8))
            && usize::from(self.routing.len) < MAX_SLOTS
        {
            let idx = usize::from(self.routing.len);
            self.routing.active_slots[idx] = slot_id as u8;
            self.routing.len += 1;
        }
        self.recompute_pdc();
        retired
    }

    /// Removes `slot_id` from the arena and returns it so the caller can dispose of it off-RT.
    pub fn remove_slot(
        &mut self,
        slot_id: usize,
        new_routing: Option<RoutingPlan>,
    ) -> Result<Option<Box<PluginSlot>>, AudioError> {
        if slot_id >= MAX_SLOTS {
            return Err(AudioError::SlotOutOfRange {
                slot_id,
                max_slots: MAX_SLOTS,
            });
        }
        let retired = self.slots[slot_id].take();
        if let Some(plan) = new_routing {
            self.routing = plan;
        } else {
            // Compact slot_id out of the current routing plan in O(MAX_SLOTS).
            let mut next = RoutingPlan::empty();
            for &id in self.routing.slots() {
                if usize::from(id) != slot_id {
                    next.active_slots[usize::from(next.len)] = id;
                    next.len += 1;
                }
            }
            self.routing = next;
        }
        self.recompute_pdc();
        Ok(retired)
    }

    /// Atomically replaces only the execution order (`RoutingPlan`) in O(1) without touching plugins.
    #[inline]
    pub fn update_routing(&mut self, plan: RoutingPlan) {
        self.routing = plan;
        self.recompute_pdc();
    }

    /// Sets an individual slot's bypass state without dropping or resetting other slots.
    #[inline]
    pub fn set_slot_bypass(&mut self, slot_id: usize, bypassed: bool) {
        if let Some(Some(slot)) = self.slots.get_mut(slot_id) {
            slot.bypassed = bypassed;
            self.recompute_pdc();
        }
    }

    /// Enables or disables Live Low-Latency FX Bypass (`docs/architecture.md` §5.2).
    ///
    /// When enabled, every `PluginCategory::Effect` slot reporting `latency_samples > 0` is
    /// bypassed in real time while zero-latency effects
    /// (such as `BuiltInReverbProcessor`) and Slot 0 instruments continue playing seamlessly.
    #[inline]
    pub fn set_live_bypass_high_pdc(&mut self, enabled: bool) {
        self.live_bypass_high_pdc = enabled;
        self.recompute_pdc();
    }

    /// Updates the high-PDC warning threshold in milliseconds.
    #[inline]
    pub fn set_pdc_warning_threshold_ms(&mut self, threshold_ms: f32) {
        self.pdc_warning_threshold_ms = threshold_ms.max(0.0);
        self.recompute_pdc();
    }

    /// Refreshes every cached `latency_samples` (e.g., after VST3 `kLatencyChanged`).
    pub fn refresh_latencies(&mut self) {
        for slot in self.slots.iter_mut().flatten() {
            slot.refresh_latency();
        }
        self.recompute_pdc();
    }

    /// Directly sends a normalized parameter edit to a specific slot (zero allocation).
    #[inline]
    pub fn set_slot_parameter(&mut self, slot_id: usize, param_id: u32, normalized_value: f64) {
        if let Some(Some(slot)) = self.slots.get_mut(slot_id) {
            slot.processor.set_parameter(param_id, normalized_value);
        }
    }

    pub(crate) fn has_instrument(&self) -> bool {
        self.routing.slots().contains(&0)
            && self.slots[0]
                .as_ref()
                .is_some_and(|s| s.processor.category() == PluginCategory::Instrument)
    }

    pub(crate) fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Returns the active [`RoutingPlan`].
    #[inline]
    #[must_use]
    pub const fn routing(&self) -> RoutingPlan {
        self.routing
    }

    /// Returns the current [`PdcStatus`] (raw PDC, effective PDC, warning flag, live bypass flag).
    #[inline]
    #[must_use]
    pub const fn pdc_status(&self) -> PdcStatus {
        self.pdc_status
    }

    /// Returns `true` if `slot_id` currently holds a loaded plugin.
    #[inline]
    #[must_use]
    pub fn is_slot_occupied(&self, slot_id: usize) -> bool {
        self.slots.get(slot_id).is_some_and(Option::is_some)
    }

    pub(crate) fn set_hardware_mix(&mut self, gains: &[[f32; 2]; 16]) {
        if let Some(slot) = &mut self.slots[0] {
            slot.processor.set_hardware_mix(gains);
        }
    }

    /// Resets all occupied slots immediately (used for emergency Panic or Phase 2 Export handoff).
    pub fn reset_all(&mut self) {
        for slot in self.slots.iter_mut().flatten() {
            slot.processor.reset();
        }
    }

    /// Processes a single sub-block (`left.len() == right.len() <= MAX_PLUGIN_BLOCK_FRAMES`) through
    /// the active [`RoutingPlan`] with zero heap allocation.
    pub fn process_subblock(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        events: &[SampleAccurateEvent],
        transport: &ProcessTransportContext,
    ) {
        let frames = left.len().min(right.len()).min(MAX_PLUGIN_BLOCK_FRAMES);
        if frames == 0 {
            return;
        }

        let wl = &mut self.work_left[..frames];
        let wr = &mut self.work_right[..frames];
        wl.fill(0.0);
        wr.fill(0.0);

        let order_len = usize::from(self.routing.len).min(MAX_SLOTS);
        let live_bypass = self.live_bypass_high_pdc;

        for idx in 0..order_len {
            let slot_id = usize::from(self.routing.active_slots[idx]);
            let Some(slot) = self.slots.get_mut(slot_id).and_then(Option::as_mut) else {
                continue;
            };
            let category = slot.processor.category();
            let effect = category == PluginCategory::Effect;
            // High-PDC FX may be bypassed for ultra-low-latency live performance.
            let on = !slot.bypassed && !(live_bypass && effect && slot.latency_samples > 0);
            let target = if on { 1. } else { 0. };
            let fading = self.started && effect && slot.latency_samples == 0 && slot.wet != target;
            if !fading {
                slot.wet = target;
                if !on {
                    continue;
                }
            }

            // Instruments receive full MIDI + parameter events; effects receive empty slice unless
            // events contain parameter changes (handled cleanly by passing events or empty slice).
            let slot_events: &[SampleAccurateEvent] = match category {
                PluginCategory::Instrument => events,
                PluginCategory::Effect => {
                    if events
                        .iter()
                        .any(|e| matches!(e.kind, PluginEventKind::ParameterChange { .. }))
                    {
                        events
                    } else {
                        &[]
                    }
                }
            };

            if fading {
                self.dry[0][..frames].copy_from_slice(wl);
                self.dry[1][..frames].copy_from_slice(wr);
            }
            slot.processor.process(wl, wr, slot_events, transport);
            if fading {
                let step = (target - slot.wet).signum() / FADE_FRAMES;
                let from = slot.wet;
                for (dry, sound) in self.dry.iter().zip([&mut *wl, &mut *wr]) {
                    slot.wet = from;
                    for (dry, sample) in dry.iter().zip(sound) {
                        slot.wet = (slot.wet + step).clamp(0., 1.);
                        *sample = dry + (*sample - dry) * slot.wet;
                    }
                }
                if slot.wet == 0. {
                    // Nothing old may sound when the effect returns.
                    slot.processor.reset();
                }
            }
        }

        self.started = true;
        left[..frames].copy_from_slice(wl);
        right[..frames].copy_from_slice(wr);
    }

    fn recompute_pdc(&mut self) {
        let mut active_effects = 0_u16;
        let mut instrument_pdc = 0_u32;
        let mut raw_pdc = 0_u32;
        let mut effective_pdc = 0_u32;
        let order_len = usize::from(self.routing.len).min(MAX_SLOTS);

        for idx in 0..order_len {
            let slot_id = usize::from(self.routing.active_slots[idx]);
            let Some(slot) = self.slots.get(slot_id).and_then(Option::as_ref) else {
                continue;
            };
            if slot.bypassed {
                continue;
            }
            if slot.processor.category() == PluginCategory::Instrument {
                instrument_pdc = instrument_pdc.saturating_add(slot.latency_samples);
            }
            raw_pdc = raw_pdc.saturating_add(slot.latency_samples);
            let bypassed_by_live = self.live_bypass_high_pdc
                && slot.processor.category() == PluginCategory::Effect
                && slot.latency_samples > 0;
            if !bypassed_by_live {
                effective_pdc = effective_pdc.saturating_add(slot.latency_samples);
                if slot.processor.category() == PluginCategory::Effect {
                    active_effects |= 1 << slot_id;
                }
            }
        }

        // Clear delay lines once when an effect leaves the signal path. This
        // covers manual bypass, live bypass, latency changes and re-routing. An
        // effect that still fades out is cleared after the fade.
        let suspended = self.active_effects & !active_effects;
        for (id, slot) in self.slots.iter_mut().enumerate() {
            if suspended & (1 << id) != 0 && let Some(slot) = slot
                && slot.processor.category() == PluginCategory::Effect
            {
                let routed = self.routing.slots().contains(&(id as u8));
                if slot.latency_samples > 0 || !routed || slot.wet == 0. {
                    slot.wet = 0.;
                    slot.processor.reset();
                }
            }
        }
        self.active_effects = active_effects;
        let sr_f = self.sample_rate as f32;
        let raw_ms = (raw_pdc as f32) * 1000.0 / sr_f;
        let eff_ms = (effective_pdc as f32) * 1000.0 / sr_f;

        self.routing.total_pdc_samples = effective_pdc;
        self.pdc_status = PdcStatus {
            instrument_pdc_samples: instrument_pdc,
            raw_total_pdc_samples: raw_pdc,
            effective_pdc_samples: effective_pdc,
            raw_pdc_ms: raw_ms,
            effective_pdc_ms: eff_ms,
            warning_active: raw_ms > self.pdc_warning_threshold_ms,
            live_bypass_active: self.live_bypass_high_pdc,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use msk_plugin::{
        BuiltInPianoProcessor, BuiltInReverbProcessor, SimulatedHighPdcFxProcessor,
    };

    #[test]
    fn bypass_discards_previously_buffered_fx_audio() -> Result<(), AudioError> {
        for live in [false, true] {
            let mut arena = SlotArena::new(48_000, 10.0);
            let mut piano = Box::new(BuiltInPianoProcessor::new());
            piano.prepare(48_000.0, 512)?;
            arena.insert_slot(0, Box::new(PluginSlot::new(piano)), None)?;
            let delay = Box::new(SimulatedHighPdcFxProcessor::new(256));
            arena.insert_slot(1, Box::new(PluginSlot::new(delay)), None)?;
            let ctx = ProcessTransportContext::new(48_000.0);
            let mut left = [0.0; 256];
            let mut right = [0.0; 256];
            arena.process_subblock(&mut left, &mut right, &[SampleAccurateEvent::note_on(0, 0, 65, 1.0)], &ctx);
            arena.set_slot_bypass(0, true);
            for enabled in [true, false] {
                if live { arena.set_live_bypass_high_pdc(enabled); }
                else { arena.set_slot_bypass(1, enabled); }
            }
            arena.process_subblock(&mut left, &mut right, &[], &ctx);
            assert!(left.iter().chain(&right).all(|&s| s == 0.0));
        }
        Ok(())
    }

    /// A steady sound or an effect that turns it down.
    struct Level(PluginCategory);

    impl RealtimeAudioProcessor for Level {
        fn name(&self) -> &str {
            "Level"
        }
        fn category(&self) -> PluginCategory {
            self.0
        }
        fn prepare(&mut self, _: f64, _: usize) -> Result<(), msk_plugin::PluginError> {
            Ok(())
        }
        fn reset(&mut self) {}
        fn process(
            &mut self,
            l: &mut [f32],
            r: &mut [f32],
            _: &[SampleAccurateEvent],
            _: &ProcessTransportContext,
        ) {
            for sample in l.iter_mut().chain(r) {
                *sample = if self.0 == PluginCategory::Effect { *sample * 0.25 } else { 1. };
            }
        }
    }

    #[test]
    fn an_effect_without_latency_joins_and_leaves_without_a_click() -> Result<(), AudioError> {
        let mut arena = SlotArena::new(48_000, 10.);
        let slot = |category| Box::new(PluginSlot::new(Box::new(Level(category))));
        arena.insert_slot(0, slot(PluginCategory::Instrument), None)?;
        arena.insert_slot(1, slot(PluginCategory::Effect), None)?;
        let ctx = ProcessTransportContext::new(48_000.);
        let mut last = 0.25f32;
        for (bypassed, end) in [(false, 0.25), (true, 1.), (false, 0.25)] {
            arena.set_slot_bypass(1, bypassed);
            for _ in 0..3 {
                let (mut l, mut r) = ([0f32; 100], [0f32; 100]);
                arena.process_subblock(&mut l, &mut r, &[], &ctx);
                assert_eq!(l, r);
                for sample in l {
                    assert!((sample - last).abs() < 0.01, "{last} to {sample}");
                    last = sample;
                }
            }
            assert_eq!(last, end);
        }
        Ok(())
    }

    #[test]
    fn adding_and_reordering_fx_preserves_slot0_instrument_state_and_handles_live_pdc_bypass()
    -> Result<(), AudioError> {
        let mut arena = SlotArena::new(48_000, DEFAULT_PDC_WARNING_THRESHOLD_MS);
        let ctx = ProcessTransportContext::new(48_000.0);

        // Prepare and insert BuiltInPiano in Slot 0.
        let mut piano = Box::new(BuiltInPianoProcessor::new());
        piano.prepare(48_000.0, 512)?;
        assert!(arena.insert_slot(0, Box::new(PluginSlot::new(piano)), None)?.is_none());

        // Strike a sustained note on Slot 0.
        let mut l = vec![0.0_f32; 256];
        let mut r = vec![0.0_f32; 256];
        arena.process_subblock(
            &mut l,
            &mut r,
            &[SampleAccurateEvent::note_on(0, 0, 60, 0.9)],
            &ctx,
        );
        let initial_energy: f32 = l.iter().map(|s| s * s).sum();
        assert!(initial_energy > 1e-3);

        // Insert zero-PDC reverb in Slot 1 and high-PDC (2048 samples = 42.67 ms > 10 ms) FX in Slot 2.
        let mut reverb = Box::new(BuiltInReverbProcessor::new());
        reverb.prepare(48_000.0, 512)?;
        let mut high_pdc = Box::new(SimulatedHighPdcFxProcessor::new(2048));
        high_pdc.prepare(48_000.0, 512)?;

        assert!(arena.insert_slot(1, Box::new(PluginSlot::new(reverb)), None)?.is_none());
        assert!(arena.insert_slot(2, Box::new(PluginSlot::new(high_pdc)), None)?.is_none());

        // High-PDC warning must fire (> 10 ms).
        let pdc = arena.pdc_status();
        assert_eq!(pdc.raw_total_pdc_samples, 2048);
        assert_eq!(pdc.effective_pdc_samples, 2048);
        assert!(pdc.warning_active);
        assert!(!pdc.live_bypass_active);

        // Enable Live Low-Latency FX Bypass -> effective PDC drops immediately to 0!
        arena.set_live_bypass_high_pdc(true);
        let pdc_live = arena.pdc_status();
        assert_eq!(pdc_live.raw_total_pdc_samples, 2048);
        assert_eq!(pdc_live.effective_pdc_samples, 0);
        assert!(pdc_live.warning_active);
        assert!(pdc_live.live_bypass_active);

        // Reorder FX slots O(1) without touching Slot 0 -> Slot 0 note is STILL sounding!
        arena.update_routing(RoutingPlan::from_order(&[0, 2, 1])?);
        arena.process_subblock(&mut l, &mut r, &[], &ctx);
        let continued_energy: f32 = l.iter().map(|s| s * s).sum();
        assert!(
            continued_energy > 1e-4,
            "Slot 0 piano must keep ringing across FX insert & routing swap"
        );

        // Removing Slot 2 returns the retired Box<PluginSlot> for off-RT disposal.
        let retired = arena.remove_slot(2, None)?;
        assert!(retired.is_some());
        assert_eq!(arena.pdc_status().raw_total_pdc_samples, 0);
        assert!(!arena.pdc_status().warning_active);
        Ok(())
    }
}
