//! Instruments of the shared rack and of single parts. A part keeps its loaded
//! instrument across monitor switches, other parts' changes and reordering.
use super::effects::Chain;
use super::*;

/// What the player picked, before it is loaded.
#[derive(Clone)]
pub(crate) enum InstrumentChoice {
    /// The instrument chosen in Sound. Only a part can go back to it.
    Shared,
    BuiltInPiano,
    AudioUnit(PluginDescriptor),
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    Vst3(PluginDescriptor),
}

impl InstrumentChoice {
    pub fn is(&self, current: Option<&InstrumentSelection>) -> bool {
        match (self, current) {
            (Self::Shared, None) => true,
            (Self::BuiltInPiano, Some(InstrumentSelection::BuiltInPiano)) => true,
            (Self::AudioUnit(desc), Some(InstrumentSelection::AudioUnit { uid, .. })) => {
                desc.uid == *uid
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            (Self::Vst3(desc), Some(InstrumentSelection::Vst3 { uid, .. })) => desc.uid == *uid,
            _ => false,
        }
    }
}

/// A native plug-in window. It closes with its instrument.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(super) struct Editor {
    handle: msk_plugin::Vst3EditorHandle,
    /// Runs only while the window is visible.
    poll: Option<Task<()>>,
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
impl Drop for Editor {
    fn drop(&mut self) {
        self.handle.close();
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
impl Editor {
    pub fn is_open(&self) -> bool {
        self.poll.is_some()
    }

    pub fn latency_samples(&self) -> u32 {
        self.handle.latency_samples()
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub(super) struct Editor;

pub(super) struct PartSound {
    selection: InstrumentSelection,
    #[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]
    editor: Option<Editor>,
    /// They stay when the part changes its instrument.
    pub(super) effects: Chain,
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

struct Loaded {
    processor: Box<dyn RealtimeAudioProcessor>,
    sound: PartSound,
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

    /// Whether anything sounds that did not come with the app.
    pub(crate) fn uses_plugins(&self) -> bool {
        let plugin = |s: &InstrumentSelection| *s != InstrumentSelection::BuiltInPiano;
        plugin(&self.selected_instrument)
            || self.shared_effects.has_plugins()
            || self
                .part_sounds
                .values()
                .any(|s| plugin(&s.selection) || s.effects.has_plugins())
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
        if status.pending || status.split == split {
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
        let current = match part {
            Some(id) => self.part_sound(id),
            None => Some(&self.selected_instrument),
        };
        // A double click must not create two copies of a large sample library.
        if choice.is(current) {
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
        let Loaded {
            mut processor,
            sound,
        } = self.load(choice)?;
        if sound.selection == InstrumentSelection::BuiltInPiano {
            processor.set_parameter(
                msk_plugin::piano::PIANO_PARAM_VOLUME,
                f64::from(self.piano_volume) / 100.0,
            );
        }
        let (handle, _) = self.audio.as_mut().ok_or(AudioError::Offline.to_string())?;
        handle
            .insert_processor(0, processor, None)
            .map_err(|err| format!("Instrument switch failed. {err}"))?;
        self.shared_editor = sound.editor;
        self.selected_instrument = sound.selection;
        Ok(format!(
            "Instrument · {}",
            self.selected_instrument.display_name()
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
        if self.part_sounds.contains_key(id) && !matches!(choice, InstrumentChoice::Shared) {
            let Loaded { processor, sound } = self.load(choice)?;
            self.edit_rack(Some(id), msk_audio::RackEdit::insert(0, processor, None))?;
            let title = sound.selection.display_name();
            if let Some(current) = self.part_sounds.get_mut(id) {
                current.selection = sound.selection;
                current.editor = sound.editor;
            }
            return Ok(format!("{name} · {title}"));
        }
        let loaded = match choice {
            InstrumentChoice::Shared => None,
            choice => Some(self.load(choice)?),
        };
        let mut sound = None;
        let mut rack = None;
        if let Some(loaded) = loaded {
            let mut arena = msk_audio::SlotArena::new(
                self.sample_rate,
                msk_audio::DEFAULT_PDC_WARNING_THRESHOLD_MS,
            );
            arena
                .insert_slot(0, Box::new(PluginSlot::new(loaded.processor)), None)
                .map_err(|err| err.to_string())?;
            sound = Some(loaded.sound);
            rack = Some(arena);
        }
        let (handle, _) = self.audio.as_mut().ok_or(AudioError::Offline.to_string())?;
        handle
            .set_part_instrument(index as u8, rack)
            .map_err(|err| format!("Instrument switch failed. {err}"))?;
        let title = sound
            .as_ref()
            .map_or("same as Sound".into(), |s| s.selection.display_name());
        let previous = match sound {
            Some(sound) => self.part_sounds.insert(id.clone(), sound),
            None => self.part_sounds.remove(id),
        };
        let lost = previous.is_some_and(|sound| !sound.effects.is_empty());
        let note = if lost {
            ". Its effects were removed."
        } else {
            ""
        };
        Ok(format!("{name} · {title}{note}"))
    }

    fn load(&self, choice: &InstrumentChoice) -> Result<Loaded, String> {
        if self.audio.is_none() {
            return Err(AudioError::Offline.to_string());
        }
        let rate = f64::from(self.sample_rate);
        match choice {
            InstrumentChoice::Shared => Err("Choose an instrument.".into()),
            InstrumentChoice::BuiltInPiano => {
                let mut piano = Box::new(BuiltInPianoProcessor::new());
                piano
                    .prepare(rate, MAX_PLUGIN_BLOCK_FRAMES)
                    .map_err(|err| format!("Built-in Piano prepare failed. {err}"))?;
                Ok(Loaded {
                    processor: piano,
                    sound: PartSound {
                        selection: InstrumentSelection::BuiltInPiano,
                        editor: None,
                        effects: Chain::new(),
                    },
                })
            }
            #[cfg(target_os = "macos")]
            InstrumentChoice::AudioUnit(desc) => {
                let mut au = msk_plugin::AudioUnitProcessor::open_uid(&desc.uid)
                    .map_err(|err| format!("AU open failed ({}). {err}", desc.name))?;
                au.prepare(rate, MAX_PLUGIN_BLOCK_FRAMES)
                    .map_err(|err| format!("AU prepare failed ({}). {err}", desc.name))?;
                Ok(Loaded {
                    processor: Box::new(au),
                    sound: PartSound {
                        selection: InstrumentSelection::AudioUnit {
                            uid: desc.uid.clone(),
                            name: desc.name.clone(),
                            vendor: desc.vendor.clone(),
                        },
                        editor: None,
                        effects: Chain::new(),
                    },
                })
            }
            #[cfg(not(target_os = "macos"))]
            InstrumentChoice::AudioUnit(desc) => {
                Err(format!("AUv2 unavailable on this OS ({})", desc.name))
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            InstrumentChoice::Vst3(desc) => {
                let (instrument, editor) = self.open_vst3(desc)?;
                Ok(Loaded {
                    processor: Box::new(instrument),
                    sound: PartSound {
                        selection: InstrumentSelection::Vst3 {
                            uid: desc.uid.clone(),
                            name: desc.name.clone(),
                            vendor: desc.vendor.clone(),
                        },
                        editor,
                        effects: Chain::new(),
                    },
                })
            }
        }
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub(super) fn open_vst3(
        &self,
        desc: &PluginDescriptor,
    ) -> Result<(msk_plugin::Vst3Plugin, Option<Editor>), String> {
        let catalog = &self.vst3_catalog;
        let known = catalog.instruments.contains(desc) || catalog.effects.contains(desc);
        if catalog.scanning || !known || !vst3_catalog::remains_verified(desc) {
            return Err("VST3 verification changed. Scan VST3 again.".into());
        }
        let plugin = msk_plugin::Vst3Plugin::open(desc, self.sample_rate, MAX_PLUGIN_BLOCK_FRAMES)
            .map_err(|err| format!("VST3 open failed ({}). {err}", desc.name))?;
        let editor = plugin
            .editor_handle()
            .map(|handle| Editor { handle, poll: None });
        Ok((plugin, editor))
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

    /// The engine dropped every instrument prepared for the previous rate.
    /// Built-in pianos come back. Returns whether a plug-in was lost.
    pub(super) fn restore_part_sounds(&mut self) -> bool {
        let mut lost = false;
        for (id, sound) in std::mem::take(&mut self.part_sounds) {
            let plugin = sound.selection != InstrumentSelection::BuiltInPiano;
            lost |= plugin || !sound.effects.is_empty();
            lost |= plugin
                || self
                    .set_part_sound(&id, &InstrumentChoice::BuiltInPiano)
                    .is_err();
        }
        lost
    }

    pub(super) fn close_editors(&mut self) {
        self.shared_editor = None;
        let parts = self.part_sounds.values_mut().map(|sound| {
            sound.editor = None;
            &mut sound.effects
        });
        for chain in parts.chain([&mut self.shared_effects]) {
            chain.editors().for_each(|editor| *editor = None);
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
impl AppController {
    /// The window of a plug-in in the part's rack. Slot 0 is the instrument.
    fn editor_mut(&mut self, part: Option<&PartId>, slot: u8) -> Option<&mut Editor> {
        if slot > 0 {
            return self.chain_mut(part)?.find_mut(slot)?.editor.as_mut();
        }
        match part {
            Some(id) => self.part_sounds.get_mut(id)?.editor.as_mut(),
            None => self.shared_editor.as_mut(),
        }
    }

    /// Whether the instrument's window is open, or None if there is none to open.
    pub(crate) fn editor_open(&self, part: Option<&PartId>) -> Option<bool> {
        let editor = match part {
            Some(id) => self.part_sounds.get(id)?.editor.as_ref(),
            None => self.shared_editor.as_ref(),
        };
        editor.map(Editor::is_open)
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
