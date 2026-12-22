//! Instruments of the shared rack and of single parts. A part keeps its loaded
//! instrument across monitor switches, other parts' changes and reordering.
use super::effects::Chain;
use super::*;
use crate::sound_file::{PluginId, SavedPlugin};
use msk_audio::RackEdit;
use msk_plugin::{PluginCategory, PluginFormat, PluginHandle, PluginState};

/// What the player picked, before it is loaded.
#[derive(Clone)]
pub(crate) enum InstrumentChoice {
    /// The instrument chosen in Sound. Only a part can go back to it.
    Shared,
    BuiltInPiano,
    #[cfg(target_os = "macos")]
    AudioUnit(PluginDescriptor),
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    Vst3(PluginDescriptor),
}

impl InstrumentChoice {
    pub fn is(&self, current: Option<&InstrumentSelection>) -> bool {
        match (self, current) {
            (Self::Shared, None) => true,
            (Self::BuiltInPiano, Some(InstrumentSelection::BuiltInPiano)) => true,
            #[cfg(target_os = "macos")]
            (Self::AudioUnit(desc), Some(InstrumentSelection::AudioUnit { uid, .. })) => {
                desc.uid == *uid
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            (Self::Vst3(desc), Some(InstrumentSelection::Vst3 { uid, .. })) => desc.uid == *uid,
            _ => false,
        }
    }
}

/// The main-thread side of a loaded plug-in. Its window closes with it.
pub(super) struct Plugin {
    handle: PluginHandle,
    /// Runs only while the window is visible.
    poll: Option<Task<()>>,
}

impl Drop for Plugin {
    fn drop(&mut self) {
        self.handle.close();
    }
}

/// A plug-in in use, or the settings of one that did not open. Those stay until
/// the player picks something else, and are saved again.
pub(super) struct Source {
    pub id: PluginId,
    pub live: Result<Plugin, Kept>,
}

pub(super) struct Kept {
    state: PluginState,
    pub problem: String,
}

impl Source {
    /// Whether its window is open, or None if there is none.
    pub fn window_open(&self) -> Option<bool> {
        let plugin = self.live.as_ref().ok()?;
        plugin.handle.has_editor().then_some(plugin.poll.is_some())
    }

    pub fn problem(&self) -> Option<&str> {
        self.live.as_ref().err().map(|kept| kept.problem.as_str())
    }

    pub fn latency_samples(&self) -> u32 {
        self.live
            .as_ref()
            .map_or(0, |plugin| plugin.handle.latency_samples())
    }

    pub fn refresh_latency(&self) -> bool {
        self.live
            .as_ref()
            .is_ok_and(|plugin| plugin.handle.refresh_latency())
    }

    pub fn close_window(&mut self) {
        if let Ok(plugin) = &mut self.live {
            plugin.poll = None;
            plugin.handle.close();
        }
    }

    /// Copies the settings. A plug-in that fails to hand them over is reported
    /// in `problems`.
    pub fn save(&self, problems: &mut Vec<String>) -> SavedPlugin {
        let state = match &self.live {
            Err(kept) => kept.state.clone(),
            Ok(plugin) => plugin.handle.state().unwrap_or_else(|err| {
                problems.push(format!(
                    "{} did not hand over its settings ({err})",
                    self.id.name
                ));
                PluginState::default()
            }),
        };
        SavedPlugin {
            id: self.id.clone(),
            state,
        }
    }
}

/// An instrument and the effects behind it.
pub(super) struct Rack {
    pub selection: InstrumentSelection,
    /// None for the built-in piano.
    pub instrument: Option<Source>,
    /// They stay when the instrument changes.
    pub effects: Chain,
}

impl Rack {
    /// The built-in piano with its reverb.
    pub fn shared() -> Self {
        Self {
            selection: InstrumentSelection::BuiltInPiano,
            instrument: None,
            effects: Chain::shared(),
        }
    }

    pub fn set_instrument(&mut self, source: Option<Source>) {
        self.selection = source
            .as_ref()
            .map_or(InstrumentSelection::BuiltInPiano, |s| (&s.id).into());
        self.instrument = source;
    }

    pub fn has_plugins(&self) -> bool {
        self.instrument.is_some() || self.effects.has_plugins()
    }

    pub fn sources(&self) -> impl Iterator<Item = &Source> {
        self.instrument.iter().chain(self.effects.sources())
    }

    fn source_mut(&mut self, slot: u8) -> Option<&mut Source> {
        if slot > 0 {
            return self.effects.find_mut(slot)?.source.as_mut();
        }
        self.instrument.as_mut()
    }
}

impl From<&PluginId> for InstrumentSelection {
    fn from(id: &PluginId) -> Self {
        let (uid, name, vendor) = (id.uid.clone(), id.name.clone(), id.vendor.clone());
        match id.format {
            PluginFormat::AudioUnit => Self::AudioUnit { uid, name, vendor },
            _ => Self::Vst3 { uid, name, vendor },
        }
    }
}

/// Whether the player's own sound breaks up, judged once per second.
#[derive(Default)]
pub(super) struct Strain {
    late: u64,
    seconds: u8,
}

impl Strain {
    /// Takes the running count of late callbacks. A single one, as when the
    /// output opens, is not worth a warning.
    fn update(&mut self, late: u64) -> bool {
        let new = late.saturating_sub(std::mem::replace(&mut self.late, late));
        self.seconds = if new >= 3 {
            5
        } else {
            self.seconds.saturating_sub(1)
        };
        self.seconds > 0
    }
}

/// Where instruments go when parts change places. Every channel needs a target,
/// so the unused ones fill the gaps. None if nothing moves.
fn moves(
    old: &InputLayout,
    new: &InputLayout,
    owned: impl Fn(&PartId) -> bool,
) -> Option<[u8; 16]> {
    let mut to = [None; 16];
    let mut taken = [false; 16];
    for (from, part) in old.parts.iter().enumerate().take(16) {
        let target = new.parts.iter().position(|p| p.id == part.id);
        if let Some(target) = target.filter(|t| *t < 16 && owned(&part.id)) {
            to[from] = Some(target as u8);
            taken[target] = true;
        }
    }
    // Leave the rest in place where possible.
    for from in 0..16 {
        if to[from].is_none() && !taken[from] {
            to[from] = Some(from as u8);
            taken[from] = true;
        }
    }
    for slot in to.iter_mut().filter(|slot| slot.is_none()) {
        if let Some(free) = taken.iter().position(|used| !used) {
            *slot = Some(free as u8);
            taken[free] = true;
        }
    }
    let to: [u8; 16] = std::array::from_fn(|i| to[i].unwrap_or(i as u8));
    (to != std::array::from_fn(|i| i as u8)).then_some(to)
}

impl AppController {
    /// The instrument of its own that a part plays, if any.
    pub(crate) fn part_sound(&self, id: &PartId) -> Option<&InstrumentSelection> {
        self.part_sounds.get(id).map(|sound| &sound.selection)
    }

    pub(crate) fn part_sound_count(&self) -> usize {
        self.part_sounds.len()
    }

    /// Live state of the engine's outputs, whatever plays.
    pub(super) fn engine_monitor(&self) -> Option<msk_audio::MonitorStatus> {
        self.audio
            .as_ref()
            .map(|(handle, _)| handle.monitor_status())
    }

    pub(super) fn rack(&self, part: Option<&PartId>) -> Option<&Rack> {
        match part {
            Some(id) => self.part_sounds.get(id),
            None => Some(&self.shared),
        }
    }

    pub(super) fn rack_mut(&mut self, part: Option<&PartId>) -> Option<&mut Rack> {
        match part {
            Some(id) => self.part_sounds.get_mut(id),
            None => Some(&mut self.shared),
        }
    }

    pub(super) fn racks(&self) -> impl Iterator<Item = &Rack> {
        [&self.shared].into_iter().chain(self.part_sounds.values())
    }

    /// Whether anything is loaded that did not come with the app.
    pub(crate) fn uses_plugins(&self) -> bool {
        self.racks().any(Rack::has_plugins)
    }

    /// Present if there is a choice between hearing the instruments and the dry
    /// built-in piano.
    pub(crate) fn monitor_status(&self) -> Option<msk_audio::MonitorStatus> {
        let choice = self.uses_plugins();
        self.engine_monitor()
            .filter(|status| choice || status.split || status.pending)
    }

    pub(crate) fn set_split_monitor(&mut self, split: bool, cx: &mut Context<Self>) {
        let Some(status) = self.monitor_status() else {
            return;
        };
        if status.pending || status.split == split || self.export_refuses(cx) {
            return;
        }
        if self.is_recording_wav() {
            // Both the latency and the source of the mix would change mid-file.
            self.status_message = "Stop recording before switching the monitor.".into();
            cx.notify();
            return;
        }
        let volume = f64::from(self.monitor_volume.unwrap_or(self.piano_volume)) / 100.0;
        if self.send_audio(cx, |handle| handle.set_split_monitor(split, volume)) {
            self.wake_timeline(cx);
            cx.notify();
        }
    }

    /// The instruments need more time than the audio buffer lasts.
    pub(crate) fn sound_strained(&self) -> bool {
        self.strain.seconds > 0
    }

    pub(super) fn check_strain(&mut self, cx: &mut Context<Self>) {
        let before = self.sound_strained();
        let now = self.strain.update(self.telemetry().deadline_miss_count);
        if now == before {
            return;
        }
        if now {
            let relief = match self.monitor_status() {
                Some(status) if !status.split => "Choose Low latency in Sound.",
                _ => "Choose a longer buffer in Audio settings.",
            };
            self.status_message = format!("Your sound is breaking up. {relief}");
        }
        cx.notify();
    }

    fn instrument_problem(&self, part: Option<&PartId>) -> Option<&'static str> {
        let monitor = self.engine_monitor();
        if self.export_progress().is_some() {
            return Some("Wait for the export to finish before changing instruments.");
        }
        if monitor.is_some_and(|s| s.pending) {
            return Some("Wait for the monitor switch before changing instruments.");
        }
        if part.is_none() && monitor.is_some_and(|s| s.split) {
            return Some("Choose Direct before changing the shared instrument.");
        }
        if part.is_some() && self.is_recording_wav() {
            return Some("Stop recording before changing a part’s instrument.");
        }
        None
    }

    /// Loads an instrument for one part, or for everything without its own.
    pub(crate) fn choose_instrument(
        &mut self,
        part: Option<&PartId>,
        choice: &InstrumentChoice,
        cx: &mut Context<Self>,
    ) {
        let current = self.rack(part);
        let failed = self.instrument_problem_text(part).is_some();
        // A double click must not create two copies of a large sample library.
        if choice.is(current.map(|rack| &rack.selection)) && !failed {
            return;
        }
        let result = match self.instrument_problem(part) {
            Some(problem) => Err(problem.into()),
            None => match part {
                Some(id) => self.set_part_sound(id, choice),
                None => self.set_shared_sound(choice),
            },
        };
        self.status_message = result.unwrap_or_else(|problem| problem);
        self.wake_timeline(cx);
        cx.notify();
    }

    fn set_shared_sound(&mut self, choice: &InstrumentChoice) -> Result<String, String> {
        let (mut processor, source) = self.load(choice)?;
        if source.is_none() {
            processor.set_parameter(
                msk_plugin::piano::PIANO_PARAM_VOLUME,
                f64::from(self.piano_volume) / 100.0,
            );
        }
        self.edit_rack(None, RackEdit::insert(0, processor, None))
            .map_err(|err| format!("Instrument switch failed. {err}"))?;
        self.shared.set_instrument(source);
        Ok(format!(
            "Instrument · {}",
            self.shared.selection.display_name()
        ))
    }

    fn set_part_sound(&mut self, id: &PartId, choice: &InstrumentChoice) -> Result<String, String> {
        let parts = &self.input_layout.parts;
        // A single part passes its channels through and has none of its own.
        let index = parts
            .iter()
            .position(|p| &p.id == id)
            .filter(|_| parts.len() > 1)
            .ok_or("This part is no longer assigned.")?;
        let name = parts[index].name.clone();
        if matches!(choice, InstrumentChoice::Shared) {
            self.set_part_rack(index, None)?;
            let previous = self.part_sounds.remove(id);
            let lost = previous.is_some_and(|rack| !rack.effects.is_empty());
            let note = if lost {
                ". Its effects were removed."
            } else {
                ""
            };
            return Ok(format!("{name} · same as Sound{note}"));
        }
        let (processor, source) = self.load(choice)?;
        if self.part_sounds.contains_key(id) {
            self.edit_rack(Some(id), RackEdit::insert(0, processor, None))?;
        } else {
            let mut arena = self.empty_arena();
            arena
                .insert_slot(0, Box::new(PluginSlot::new(processor)), None)
                .map_err(|err| err.to_string())?;
            self.set_part_rack(index, Some(arena))?;
        }
        let rack = self.part_sounds.entry(id.clone()).or_insert_with(|| Rack {
            effects: Chain::new(),
            ..Rack::shared()
        });
        rack.set_instrument(source);
        Ok(format!("{name} · {}", rack.selection.display_name()))
    }

    pub(super) fn empty_arena(&self) -> msk_audio::SlotArena {
        msk_audio::SlotArena::new(
            self.sample_rate,
            msk_audio::DEFAULT_PDC_WARNING_THRESHOLD_MS,
        )
    }

    pub(super) fn set_part_rack(
        &mut self,
        index: usize,
        rack: Option<msk_audio::SlotArena>,
    ) -> Result<(), String> {
        let (handle, _) = self.audio.as_mut().ok_or(AudioError::Offline.to_string())?;
        handle
            .set_part_instrument(index as u8, rack)
            .map_err(|err| format!("Instrument switch failed. {err}"))
    }

    /// The piano has no source.
    fn load(
        &self,
        choice: &InstrumentChoice,
    ) -> Result<(Box<dyn RealtimeAudioProcessor>, Option<Source>), String> {
        if self.audio.is_none() {
            return Err(AudioError::Offline.to_string());
        }
        let desc = match choice {
            InstrumentChoice::Shared => return Err("Choose an instrument.".into()),
            InstrumentChoice::BuiltInPiano => return Ok((self.open_piano()?, None)),
            #[cfg(target_os = "macos")]
            InstrumentChoice::AudioUnit(desc) => desc,
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            InstrumentChoice::Vst3(desc) => desc,
        };
        let id = PluginId::from(desc);
        let (processor, plugin) = self.open_plugin(&id, None, PluginCategory::Instrument)?;
        let live = Ok(plugin);
        Ok((processor, Some(Source { id, live })))
    }

    pub(super) fn open_piano(&self) -> Result<Box<dyn RealtimeAudioProcessor>, String> {
        let mut piano = Box::new(BuiltInPianoProcessor::new());
        piano
            .prepare(f64::from(self.sample_rate), MAX_PLUGIN_BLOCK_FRAMES)
            .map_err(|err| format!("Built-in Piano prepare failed. {err}"))?;
        Ok(piano)
    }

    /// Opens a plug-in with its own defaults or with saved settings.
    pub(super) fn open_plugin(
        &self,
        id: &PluginId,
        state: Option<&PluginState>,
        category: PluginCategory,
    ) -> Result<(Box<dyn RealtimeAudioProcessor>, Plugin), String> {
        let failed = |err: msk_plugin::PluginError| format!("{} did not open ({err})", id.name);
        let (processor, handle): (Box<dyn RealtimeAudioProcessor>, _) = match id.format {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            PluginFormat::Vst3 => {
                let catalog = &self.vst3_catalog;
                let list = match category {
                    PluginCategory::Instrument => &catalog.instruments,
                    PluginCategory::Effect => &catalog.effects,
                };
                let desc = list
                    .iter()
                    .find(|desc| desc.uid.eq_ignore_ascii_case(&id.uid))
                    .filter(|desc| !catalog.scanning && vst3_catalog::remains_verified(desc))
                    .ok_or_else(|| format!("{} was not found", id.name))?;
                let plugin = msk_plugin::Vst3Plugin::open(
                    desc,
                    state,
                    self.sample_rate,
                    MAX_PLUGIN_BLOCK_FRAMES,
                )
                .map_err(failed)?;
                let handle = PluginHandle::Vst3(plugin.handle());
                (Box::new(plugin), handle)
            }
            #[cfg(target_os = "macos")]
            PluginFormat::AudioUnit => {
                let mut unit = msk_plugin::AudioUnitProcessor::open_uid(&id.uid).map_err(failed)?;
                if let Some(state) = state {
                    unit.restore(state).map_err(failed)?;
                }
                unit.prepare(f64::from(self.sample_rate), MAX_PLUGIN_BLOCK_FRAMES)
                    .map_err(failed)?;
                let handle = PluginHandle::AudioUnit(unit.handle());
                (Box::new(unit), handle)
            }
            _ => return Err(format!("{} does not run on this system", id.name)),
        };
        if processor.category() != category {
            return Err(format!("{} does not fit here", id.name));
        }
        Ok((processor, Plugin { handle, poll: None }))
    }

    /// Opens a saved plug-in, or keeps its settings if that fails.
    pub(super) fn open_saved(
        &self,
        saved: &SavedPlugin,
        category: PluginCategory,
    ) -> (Option<Box<dyn RealtimeAudioProcessor>>, Source) {
        let opened = self.open_plugin(&saved.id, Some(&saved.state), category);
        let (processor, live) = match opened {
            Ok((processor, plugin)) => (Some(processor), Ok(plugin)),
            Err(problem) => {
                let state = saved.state.clone();
                (None, Err(Kept { state, problem }))
            }
        };
        let id = saved.id.clone();
        (processor, Source { id, live })
    }

    /// Installs a saved instrument that opened after all.
    pub(super) fn revive_instrument(&mut self, part: Option<&PartId>) -> Result<String, String> {
        if let Some(problem) = self.instrument_problem(part) {
            return Err(problem.into());
        }
        let rack = self
            .rack(part)
            .ok_or("This part has no instrument of its own.")?;
        let source = rack.instrument.as_ref().ok_or("Nothing to open.")?;
        let saved = source.save(&mut Vec::new());
        let (processor, source) = self.open_saved(&saved, PluginCategory::Instrument);
        let Some(processor) = processor else {
            return Err(source.problem().unwrap_or_default().to_owned());
        };
        self.edit_rack(part, RackEdit::insert(0, processor, None))?;
        if let Some(rack) = self.rack_mut(part) {
            rack.set_instrument(Some(source));
        }
        Ok(format!("{} is back", saved.id.name))
    }

    /// Why the saved instrument is not playing.
    pub(crate) fn instrument_problem_text(&self, part: Option<&PartId>) -> Option<&str> {
        self.rack(part)?.instrument.as_ref()?.problem()
    }

    /// Lets instruments follow their parts into `layout` without reloading.
    /// Call this before the inputs switch to the new channels.
    pub(super) fn move_part_sounds(&mut self, layout: &InputLayout) -> Result<(), AudioError> {
        let keeps =
            |id: &PartId| layout.parts.len() > 1 && layout.parts.iter().any(|p| &p.id == id);
        let old = &self.input_layout;
        if let Some((handle, _)) = &mut self.audio {
            for (channel, part) in old.parts.iter().enumerate() {
                if self.part_sounds.contains_key(&part.id) && !keeps(&part.id) {
                    handle.set_part_instrument(channel as u8, None)?;
                }
            }
            let owned = |id: &PartId| self.part_sounds.contains_key(id) && keeps(id);
            if let Some(to) = moves(old, layout, owned) {
                handle.move_part_instruments(to)?;
            }
        }
        self.part_sounds.retain(|id, _| keeps(id));
        Ok(())
    }

    pub(super) fn close_editors(&mut self) {
        for rack in self.part_sounds.values_mut().chain([&mut self.shared]) {
            let effects = rack.effects.sources_mut();
            rack.instrument
                .iter_mut()
                .chain(effects)
                .for_each(Source::close_window);
        }
    }

    /// The window of a plug-in in the part's rack. Slot 0 is the instrument.
    fn editor_mut(&mut self, part: Option<&PartId>, slot: u8) -> Option<&mut Plugin> {
        self.rack_mut(part)?.source_mut(slot)?.live.as_mut().ok()
    }

    /// Whether the instrument's window is open, or None if there is none to open.
    pub(crate) fn editor_open(&self, part: Option<&PartId>) -> Option<bool> {
        self.rack(part)?.instrument.as_ref()?.window_open()
    }

    pub(crate) fn toggle_editor(&mut self, part: Option<PartId>, slot: u8, cx: &mut Context<Self>) {
        let Some(editor) = self.editor_mut(part.as_ref(), slot) else {
            return;
        };
        if editor.poll.take().is_some() {
            editor.handle.close();
            cx.notify();
            return;
        }
        if let Err(err) = editor.handle.open() {
            self.status_message = err.to_string();
            cx.notify();
            return;
        }
        self.release_pc_keys(cx);
        // The native window receives its own keyboard events and repaint
        // requests, independent of the two GPUI windows.
        let target = part.clone();
        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(33))
                    .await;
                let visible = this.update(cx, |ctrl, cx| {
                    let Some(editor) = ctrl.editor_mut(target.as_ref(), slot) else {
                        return false;
                    };
                    if editor.handle.poll() {
                        return true;
                    }
                    editor.poll = None;
                    cx.notify();
                    false
                });
                if !matches!(visible, Ok(true)) {
                    break;
                }
            }
        });
        if let Some(editor) = self.editor_mut(part.as_ref(), slot) {
            editor.poll = Some(poll);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_repeated_late_audio_counts_as_strain() {
        let mut strain = Strain::default();
        for (late, strained) in [(1, false), (3, false), (6, true), (6, true), (300, true)] {
            assert_eq!(strain.update(late), strained, "{late}");
        }
        let calm = (0..6).map(|_| strain.update(300)).collect::<Vec<_>>();
        assert_eq!(calm, [true, true, true, true, false, false]);
        // A new engine counts from zero again.
        assert!(!strain.update(0));
    }

    #[test]
    fn instruments_follow_their_parts_through_every_layout_change() {
        let mut old = InputLayout::default();
        for id in ["a", "b", "c"] {
            msk_core::part::ensure_keyboard(&mut old.parts, id, id);
        }
        let id = |i: usize| old.parts[i].id.clone();
        let (b, c) = (id(1), id(2));
        let owned = |part: &PartId| *part == b || *part == c;
        assert_eq!(moves(&old, &old, owned), None);

        let mut swapped = old.clone();
        swapped.parts.swap(0, 2);
        let to = moves(&old, &swapped, owned);
        assert!(to.is_some_and(|to| (to[0], to[1], to[2]) == (2, 1, 0)));

        // Part a leaves. The others close up, and the map stays a permutation.
        let mut fewer = old.clone();
        fewer.parts.remove(0);
        let to = moves(&old, &fewer, owned).unwrap_or_default();
        assert_eq!((to[1], to[2]), (0, 1));
        let mut all = to;
        all.sort_unstable();
        assert_eq!(all, std::array::from_fn(|i| i as u8));

        // A part without its own instrument may go anywhere.
        let mut front = old.clone();
        front.parts.swap(0, 1);
        let only_c = |part: &PartId| *part == c;
        assert_eq!(moves(&old, &front, only_c), None);
    }
}
