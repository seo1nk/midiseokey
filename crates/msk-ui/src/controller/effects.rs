//! Effects behind the shared instrument and behind a part's own one. Every edit
//! leaves the instrument and the other effects loaded.
use super::instruments::Editor;
use super::*;
use msk_audio::{MAX_SLOTS, RackEdit, RoutingPlan};
use msk_plugin::BuiltInReverbProcessor;

const REVERB: u8 = 1;
/// Slot of the latency test in Audio settings. It always runs last.
const LATENCY_TEST: u8 = 2;
const FIRST_PLUGIN: u8 = 3;

#[derive(Clone)]
pub(crate) enum EffectChoice {
    Reverb,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    Vst3(PluginDescriptor),
}

pub(super) struct Effect {
    slot: u8,
    name: String,
    on: bool,
    /// Wet level of a part's reverb. The shared one has its fader in Sound.
    mix: u8,
    pub(super) editor: Option<Editor>,
}

/// What the Effects tab shows of one effect.
pub(crate) struct EffectInfo {
    pub slot: u8,
    pub name: String,
    pub on: bool,
    /// Only for the built-in reverb.
    pub mix: Option<u8>,
    pub latency_ms: f32,
    /// The low-latency bypass in Audio settings leaves it out.
    pub skipped: bool,
    /// Whether its window is open, or None if it has none.
    pub editor: Option<bool>,
}

/// Effects in the order in which the sound passes them.
pub(super) struct Chain(Vec<Effect>);

impl Chain {
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// The shared rack always holds the reverb of the Sound tab.
    pub fn shared() -> Self {
        Self(vec![Effect::reverb()])
    }

    /// Whether anything but the built-in reverb is in it.
    pub fn has_plugins(&self) -> bool {
        self.0.iter().any(|e| e.slot != REVERB)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn editors(&mut self) -> impl Iterator<Item = &mut Option<Editor>> {
        self.0.iter_mut().map(|e| &mut e.editor)
    }

    pub fn find(&self, slot: u8) -> Option<&Effect> {
        self.0.iter().find(|e| e.slot == slot)
    }

    pub fn find_mut(&mut self, slot: u8) -> Option<&mut Effect> {
        self.0.iter_mut().find(|e| e.slot == slot)
    }

    fn free_slot(&self) -> Option<u8> {
        (FIRST_PLUGIN..MAX_SLOTS as u8).find(|slot| self.find(*slot).is_none())
    }

    /// A new plug-in goes before the reverb, as an equalizer usually does.
    fn place(&self, slot: u8) -> usize {
        match self.0.last() {
            Some(last) if last.slot == REVERB && slot != REVERB => self.0.len() - 1,
            _ => self.0.len(),
        }
    }

    /// Order of slots if `slots` were the effects.
    fn plan(slots: impl Iterator<Item = u8>) -> Result<RoutingPlan, String> {
        let order: Vec<u8> = [0].into_iter().chain(slots).chain([LATENCY_TEST]).collect();
        RoutingPlan::from_order(&order).map_err(|err| err.to_string())
    }

    fn slots(&self) -> Vec<u8> {
        self.0.iter().map(|e| e.slot).collect()
    }
}

impl Effect {
    fn reverb() -> Self {
        Self {
            slot: REVERB,
            name: "Reverb".into(),
            on: true,
            mix: msk_plugin::reverb::DEFAULT_WET_PERCENT,
            editor: None,
        }
    }

    fn latency_samples(&self) -> u32 {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        return self.editor.as_ref().map_or(0, Editor::latency_samples);
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        0
    }
}

impl AppController {
    pub(super) fn chain(&self, part: Option<&PartId>) -> Option<&Chain> {
        match part {
            Some(id) => self.part_sounds.get(id).map(|sound| &sound.effects),
            None => Some(&self.shared_effects),
        }
    }

    pub(super) fn chain_mut(&mut self, part: Option<&PartId>) -> Option<&mut Chain> {
        match part {
            Some(id) => self.part_sounds.get_mut(id).map(|sound| &mut sound.effects),
            None => Some(&mut self.shared_effects),
        }
    }

    /// None if the part plays the shared instrument and its effects.
    pub(crate) fn effects(&self, part: Option<&PartId>) -> Option<Vec<EffectInfo>> {
        let rate = self.sample_rate.max(1) as f32;
        let chain = self.chain(part)?;
        let info = |effect: &Effect| {
            let shared_reverb = part.is_none() && effect.slot == REVERB;
            EffectInfo {
                slot: effect.slot,
                name: effect.name.clone(),
                on: if shared_reverb {
                    self.reverb_enabled
                } else {
                    effect.on
                },
                mix: (effect.slot == REVERB).then_some(if shared_reverb {
                    self.reverb_mix
                } else {
                    effect.mix
                }),
                skipped: self.live_bypass_high_pdc && effect.latency_samples() > 0,
                latency_ms: effect.latency_samples() as f32 * 1_000. / rate,
                editor: self.window_open(effect),
            }
        };
        Some(chain.0.iter().map(info).collect())
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn window_open(&self, effect: &Effect) -> Option<bool> {
        effect.editor.as_ref().map(Editor::is_open)
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    fn window_open(&self, _: &Effect) -> Option<bool> {
        None
    }

    /// Sends a change to the rack of the part, or to the shared one.
    pub(super) fn edit_rack(
        &mut self,
        part: Option<&PartId>,
        edit: RackEdit,
    ) -> Result<(), String> {
        let channel = match part {
            None => None,
            Some(id) => Some(
                self.input_layout
                    .parts
                    .iter()
                    .position(|p| &p.id == id)
                    .ok_or("This part is no longer assigned.")? as u8,
            ),
        };
        let (handle, _) = self.audio.as_mut().ok_or(AudioError::Offline.to_string())?;
        match channel {
            Some(channel) => handle.edit_part(channel, edit),
            None => handle.send_command(edit.into()),
        }
        .map_err(|err| err.to_string())
    }

    fn report(&mut self, result: Result<String, String>, cx: &mut Context<Self>) {
        self.status_message = result.unwrap_or_else(|problem| problem);
        self.wake_timeline(cx);
        cx.notify();
    }

    /// A delay that changes within a take would shift the rest of the file.
    fn effects_locked(&self) -> Result<(), String> {
        if self.is_recording_wav() {
            return Err("Stop recording before changing the effects.".into());
        }
        Ok(())
    }

    pub(crate) fn add_effect(
        &mut self,
        part: Option<&PartId>,
        choice: &EffectChoice,
        cx: &mut Context<Self>,
    ) {
        let result = self.insert_effect(part, choice);
        self.report(result, cx);
    }

    fn insert_effect(
        &mut self,
        part: Option<&PartId>,
        choice: &EffectChoice,
    ) -> Result<String, String> {
        self.effects_locked()?;
        if self.audio.is_none() {
            return Err(AudioError::Offline.to_string());
        }
        let chain = self
            .chain(part)
            .ok_or("Give this part its own instrument first.")?;
        let slot = match choice {
            EffectChoice::Reverb if chain.find(REVERB).is_some() => {
                return Err("The reverb is already in use.".into());
            }
            EffectChoice::Reverb => REVERB,
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            EffectChoice::Vst3(_) => chain.free_slot().ok_or("All effect slots are in use.")?,
        };
        let place = chain.place(slot);
        let mut slots = chain.slots();
        slots.insert(place, slot);
        let plan = Chain::plan(slots.into_iter())?;
        let (processor, effect): (Box<dyn RealtimeAudioProcessor>, _) = match choice {
            EffectChoice::Reverb => {
                let mut reverb = Box::new(BuiltInReverbProcessor::new());
                reverb
                    .prepare(f64::from(self.sample_rate), MAX_PLUGIN_BLOCK_FRAMES)
                    .map_err(|err| format!("Reverb prepare failed. {err}"))?;
                (reverb, Effect::reverb())
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            EffectChoice::Vst3(desc) => {
                let (plugin, editor) = self.open_vst3(desc)?;
                let effect = Effect {
                    slot,
                    name: desc.name.clone(),
                    editor,
                    ..Effect::reverb()
                };
                (Box::new(plugin), effect)
            }
        };
        let name = effect.name.clone();
        self.edit_rack(
            part,
            RackEdit::insert(usize::from(slot), processor, Some(plan)),
        )?;
        if let Some(chain) = self.chain_mut(part) {
            chain.0.insert(place, effect);
        }
        Ok(format!("Added {name}"))
    }

    /// Moves an effect one place towards the end, or towards the instrument.
    pub(crate) fn move_effect(
        &mut self,
        part: Option<&PartId>,
        slot: u8,
        later: bool,
        cx: &mut Context<Self>,
    ) {
        let result = self.reorder_effect(part, slot, later);
        self.report(result, cx);
    }

    fn reorder_effect(
        &mut self,
        part: Option<&PartId>,
        slot: u8,
        later: bool,
    ) -> Result<String, String> {
        self.effects_locked()?;
        let mut slots = self.chain(part).map(Chain::slots).unwrap_or_default();
        let from = slots.iter().position(|s| *s == slot);
        let to = from.and_then(|at| at.checked_add_signed(if later { 1 } else { -1 }));
        let (Some(from), Some(to)) = (from, to.filter(|to| *to < slots.len())) else {
            return Err("The effect cannot move further.".into());
        };
        slots.swap(from, to);
        let plan = Chain::plan(slots.into_iter())?;
        self.edit_rack(part, RackEdit::Reorder(plan))?;
        let chain = self
            .chain_mut(part)
            .ok_or("This part is no longer assigned.")?;
        chain.0.swap(from, to);
        let names: Vec<_> = chain.0.iter().map(|e| e.name.as_str()).collect();
        Ok(names.join(" → "))
    }

    /// Skips the effect or brings it back, with its settings kept.
    pub(crate) fn toggle_effect(
        &mut self,
        part: Option<&PartId>,
        slot: u8,
        cx: &mut Context<Self>,
    ) {
        if part.is_none() && slot == REVERB {
            self.toggle_reverb(cx);
            return;
        }
        let result = self.switch_effect(part, slot);
        self.report(result, cx);
    }

    fn switch_effect(&mut self, part: Option<&PartId>, slot: u8) -> Result<String, String> {
        let effect = self
            .chain(part)
            .and_then(|chain| chain.find(slot))
            .ok_or("This effect was removed.")?;
        if effect.latency_samples() > 0 {
            self.effects_locked()?;
        }
        let on = !effect.on;
        self.edit_rack(
            part,
            RackEdit::Bypass {
                slot_id: usize::from(slot),
                bypassed: !on,
            },
        )?;
        let effect = self
            .chain_mut(part)
            .and_then(|chain| chain.find_mut(slot))
            .ok_or("This effect was removed.")?;
        effect.on = on;
        Ok(format!("{} {}", effect.name, if on { "on" } else { "off" }))
    }

    pub(crate) fn remove_effect(
        &mut self,
        part: Option<&PartId>,
        slot: u8,
        cx: &mut Context<Self>,
    ) {
        let result = self.take_effect(part, slot);
        self.report(result, cx);
    }

    fn take_effect(&mut self, part: Option<&PartId>, slot: u8) -> Result<String, String> {
        self.effects_locked()?;
        if part.is_none() && slot == REVERB {
            return Err("Switch the reverb off instead.".into());
        }
        self.edit_rack(
            part,
            RackEdit::Remove {
                slot_id: usize::from(slot),
            },
        )?;
        let chain = self.chain_mut(part).ok_or("This effect was removed.")?;
        let at = chain.0.iter().position(|e| e.slot == slot);
        // Dropping it closes its window.
        let effect = at
            .map(|at| chain.0.remove(at))
            .ok_or("This effect was removed.")?;
        Ok(format!("Removed {}", effect.name))
    }

    /// Wet level of the built-in reverb, in percent.
    pub(crate) fn set_effect_mix(
        &mut self,
        part: Option<&PartId>,
        percent: u8,
        cx: &mut Context<Self>,
    ) {
        let percent = percent.min(100);
        if part.is_none() {
            self.set_sound_level(SoundLevel::Reverb, percent, cx);
            return;
        }
        let edit = RackEdit::Parameter {
            slot_id: usize::from(REVERB),
            param_id: msk_plugin::REVERB_PARAM_WET,
            value: f64::from(percent) / 100.,
        };
        match self.edit_rack(part, edit) {
            Ok(()) => {
                if let Some(effect) = self.chain_mut(part).and_then(|c| c.find_mut(REVERB)) {
                    effect.mix = percent;
                }
            }
            Err(problem) => self.status_message = problem,
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin(slot: u8) -> Effect {
        Effect {
            slot,
            ..Effect::reverb()
        }
    }

    #[test]
    fn a_new_plugin_goes_before_a_closing_reverb_and_reuses_free_slots() -> Result<(), String> {
        let mut chain = Chain::shared();
        assert!(!chain.has_plugins());
        for wanted in [3, 4, 5] {
            let slot = chain.free_slot().ok_or("full")?;
            assert_eq!(slot, wanted);
            chain.0.insert(chain.place(slot), plugin(slot));
        }
        assert_eq!(chain.slots(), [3, 4, 5, REVERB]);
        assert!(chain.has_plugins());
        chain.0.remove(1);
        assert_eq!(chain.free_slot(), Some(4));
        // A reverb in the middle was put there on purpose.
        chain.0.swap(1, 2);
        assert_eq!((chain.slots(), chain.place(4)), (vec![3, REVERB, 5], 3));
        // The instrument leads and the latency test closes, used or not.
        let plan = Chain::plan(chain.slots().into_iter())?;
        assert_eq!(plan.slots(), [0, 3, REVERB, 5, LATENCY_TEST]);

        let mut full = Chain::new();
        full.0.extend((FIRST_PLUGIN..MAX_SLOTS as u8).map(plugin));
        assert_eq!(full.free_slot(), None);
        assert_eq!(full.place(REVERB), full.0.len());
        full.0.push(Effect::reverb());
        assert!(Chain::plan(full.slots().into_iter()).is_ok());
        Ok(())
    }
}
