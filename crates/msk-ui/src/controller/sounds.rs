//! Saves the whole sound and brings it back: with its song, after a restart and
//! when the sample rate changes.
use super::instruments::{Rack, Source};
use super::*;
use crate::sound_file::{self, SavedPart, SavedRack, SoundSetup};
use msk_audio::RackEdit;
use msk_core::part::Part;
use msk_plugin::PluginCategory;

/// Which file the sound belongs to.
#[derive(Default)]
pub(super) struct Sounds {
    /// The song file on the timeline.
    song: Option<PathBuf>,
    /// Where the current sound was loaded from or saved to.
    path: Option<PathBuf>,
    /// A sound that waits for the player's consent.
    offer: Option<(PathBuf, String)>,
    /// Racks of parts that are not assigned now. They are saved again.
    waiting: Vec<SavedPart>,
    loading: Option<Task<()>>,
    pub writing: Option<Task<()>>,
}

/// What a click on Save does.
#[derive(Debug, PartialEq)]
pub(crate) enum SaveTarget {
    Write(PathBuf),
    /// Ask where. The dialog confirms replacing a file.
    Ask(PathBuf, String),
}

/// Index of the part that takes each saved rack: the same part, or else one
/// with the same name.
fn places(saved: &[SavedPart], parts: &[Part]) -> Vec<Option<usize>> {
    // A single part passes its channels through and has no rack of its own.
    if parts.len() < 2 {
        return vec![None; saved.len()];
    }
    let mut places: Vec<_> = saved
        .iter()
        .map(|s| parts.iter().position(|p| p.id == s.id))
        .collect();
    for (at, saved) in saved.iter().enumerate() {
        let free = |index: usize| !places.contains(&Some(index));
        if places[at].is_none() {
            let named = |(index, part): (usize, &Part)| {
                (part.name == saved.name && free(index)).then_some(index)
            };
            places[at] = parts.iter().enumerate().find_map(named);
        }
    }
    // A damaged file could name a part twice.
    for at in 1..places.len() {
        if places[..at].contains(&places[at]) {
            places[at] = None;
        }
    }
    places
}

impl AppController {
    pub(super) fn song_file(&self) -> Option<&std::path::Path> {
        self.sounds.song.as_deref()
    }

    /// Name of the file that holds the current sound.
    pub(crate) fn sound_name(&self) -> Option<String> {
        let name = self.sounds.path.as_ref()?.file_stem()?;
        Some(name.to_string_lossy().into_owned())
    }

    pub(crate) fn sound_offer(&self) -> Option<&str> {
        self.sounds.offer.as_ref().map(|(_, text)| text.as_str())
    }

    pub(crate) fn sound_loading(&self) -> bool {
        self.sounds.loading.is_some()
    }

    pub(crate) fn save_target(&self) -> SaveTarget {
        if let Some(path) = &self.sounds.path {
            return SaveTarget::Write(path.clone());
        }
        self.new_sound_target(true)
    }

    /// Beside the song. Anything already there is only replaced on request.
    pub(crate) fn new_sound_target(&self, quick: bool) -> SaveTarget {
        let beside = self.sounds.song.as_deref().map(sound_file::beside);
        match beside {
            Some(path) if quick && !path.exists() => SaveTarget::Write(path),
            Some(path) => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                let dir = path.parent().unwrap_or(std::path::Path::new("."));
                SaveTarget::Ask(dir.to_owned(), name.into_owned())
            }
            None => SaveTarget::Ask(
                dirs::document_dir()
                    .or_else(dirs::home_dir)
                    .unwrap_or_default(),
                format!("My sound.{}", sound_file::EXTENSION),
            ),
        }
    }

    /// Copies everything that makes the sound, and what could not be copied.
    pub(super) fn capture_sound(&self) -> (SoundSetup, Vec<String>) {
        let mut problems = Vec::new();
        let mut save = |rack: &Rack| SavedRack {
            instrument: rack.instrument.as_ref().map(|s| s.save(&mut problems)),
            effects: rack.effects.save(&mut problems),
        };
        let mut shared = save(&self.shared);
        for effect in &mut shared.effects {
            if effect.plugin.is_none() {
                // The Sound tab owns this one.
                (effect.on, effect.mix) = (self.reverb_enabled, self.reverb_mix);
            }
        }
        let mut parts = Vec::new();
        for part in &self.input_layout.parts {
            if let Some(rack) = self.part_sounds.get(&part.id) {
                parts.push(SavedPart {
                    id: part.id.clone(),
                    name: part.name.clone(),
                    rack: save(rack),
                });
            }
        }
        for waiting in &self.sounds.waiting {
            if !parts.iter().any(|p| p.id == waiting.id) {
                parts.push(waiting.clone());
            }
        }
        let setup = SoundSetup::new(self.piano_volume, self.audio_curve_preset, shared, parts);
        (setup, problems)
    }

    pub(crate) fn save_sound(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        // The save dialog has only asked about the name as it was typed.
        let named = sound_file::is_sound(&path);
        let path = if named {
            path
        } else {
            let mut name = path.into_os_string();
            name.push(".");
            name.push(sound_file::EXTENSION);
            PathBuf::from(name)
        };
        if !named && path.exists() {
            self.status_message = "A sound with this name exists. Choose another name.".into();
            cx.notify();
            return;
        }
        let (setup, problems) = self.capture_sound();
        if !problems.is_empty() {
            // A file that would silently lose a setting must not replace a good one.
            self.status_message = format!("Sound not saved. {}", problems.join(". "));
            cx.notify();
            return;
        }
        let target = path.clone();
        let previous = self.sounds.writing.take();
        let write = cx.background_spawn(async move {
            // Two writes of one file must finish in the order of the clicks.
            if let Some(previous) = previous {
                previous.await;
            }
            sound_file::write(&target, &setup)
        });
        let (done, written) = async_channel::bounded(1);
        self.sounds.writing = Some(cx.background_spawn(async move {
            let _ = done.send(write.await).await;
        }));
        cx.spawn(async move |this, cx| {
            let Ok(result) = written.recv().await else {
                return;
            };
            let _ = this.update(cx, |controller, cx| {
                controller.status_message = match result {
                    Ok(()) => {
                        let name = path.file_stem().unwrap_or_default().to_string_lossy();
                        let message = format!("Sound saved · {name}");
                        controller.sounds.path = Some(path);
                        message
                    }
                    Err(err) => format!("Sound not saved. {err}"),
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// Reads the file and finds its plug-ins without holding up the display.
    pub(crate) fn load_sound(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if let Err(problem) = self.sound_locked() {
            self.status_message = problem;
            cx.notify();
            return;
        }
        self.status_message = "Loading sound…".into();
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        let known: Vec<String> = {
            let catalog = &self.vst3_catalog;
            let all = catalog.instruments.iter().chain(catalog.effects.iter());
            all.map(|d| d.uid.to_ascii_lowercase()).collect()
        };
        let file = path.clone();
        let read = cx.background_spawn(async move {
            let setup = sound_file::read(&file)?;
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            let catalog = setup
                .plugins()
                .any(|id| {
                    id.format == msk_plugin::PluginFormat::Vst3
                        && !known.contains(&id.uid.to_ascii_lowercase())
                })
                .then(|| vst3_catalog::scan_installed(false));
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            let catalog = ();
            std::io::Result::Ok((setup, catalog))
        });
        self.sounds.loading = Some(cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |controller, cx| {
                controller.sounds.loading = None;
                let applied = result
                    .map_err(|err| err.to_string())
                    .and_then(|(setup, catalog)| {
                        #[cfg(any(target_os = "macos", target_os = "windows"))]
                        if let Some(catalog) = catalog {
                            controller.vst3_catalog = catalog;
                        }
                        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
                        let () = catalog;
                        controller.apply_sound(&setup)
                    });
                controller.status_message = match applied {
                    Ok(problems) => {
                        let name = path.file_stem().unwrap_or_default().to_string_lossy();
                        let message = if problems.is_empty() {
                            format!("Sound loaded · {name}")
                        } else {
                            format!("{}. Saved settings are kept.", problems.join(". "))
                        };
                        controller.sounds.offer = None;
                        // The next save must not go to the app's own copy.
                        let own = sound_file::last_session().as_ref() == Some(&path);
                        controller.sounds.path = (!own).then_some(path);
                        message
                    }
                    Err(problem) => format!("Sound not loaded. {problem}"),
                };
                controller.wake_timeline(cx);
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(crate) fn accept_sound(&mut self, cx: &mut Context<Self>) {
        if let Some((path, _)) = self.sounds.offer.clone() {
            self.load_sound(path, cx);
        }
    }

    pub(crate) fn decline_sound(&mut self, cx: &mut Context<Self>) {
        self.sounds.offer = None;
        cx.notify();
    }

    /// A new song is on the timeline. Its own sound follows at once if that
    /// cannot take a loaded plug-in from the player.
    pub(super) fn follow_song(
        &mut self,
        song: Option<PathBuf>,
        has_sound: bool,
        cx: &mut Context<Self>,
    ) {
        self.sounds.path = None;
        // The last session's sound stays on offer beside a song without its own.
        let last = sound_file::last_session();
        self.sounds
            .offer
            .take_if(|(path, _)| has_sound || Some(&*path) != last.as_ref());
        self.sounds.song = song;
        let Some(song) = self.sounds.song.as_ref().filter(|_| has_sound) else {
            return;
        };
        let path = sound_file::beside(song);
        let untouched = !self.uses_plugins()
            && self.part_sounds.is_empty()
            && self.sounds.waiting.is_empty()
            && self.sound_locked().is_ok();
        if untouched {
            self.load_sound(path, cx);
        } else {
            self.sounds.offer = Some((path, "This song has its own sound.".into()));
        }
    }

    /// Offers the sound of the last session. Loading it unasked could hold up
    /// the start, or repeat a crash.
    pub(super) fn offer_last_sound(&mut self) {
        if let Some(path) = sound_file::last_session().filter(|p| p.exists()) {
            self.sounds.offer = Some((path, "Continue with the last session’s sound?".into()));
        }
    }

    /// Keeps the sound for the next start. A plain piano does not replace it.
    pub(super) fn keep_last_sound(&self) {
        if !self.uses_plugins() {
            return;
        }
        let (setup, problems) = self.capture_sound();
        if problems.is_empty()
            && let Some(path) = sound_file::last_session()
            && let Err(err) = sound_file::write(&path, &setup)
        {
            eprintln!("The sound of this session was not kept. {err}");
        }
    }

    fn sound_locked(&self) -> Result<(), String> {
        let monitor = self
            .engine_monitor()
            .ok_or_else(|| AudioError::Offline.to_string())?;
        if self.is_recording_wav() {
            return Err("Stop recording before loading a sound.".into());
        }
        self.export_locked()?;
        if monitor.pending {
            return Err("Wait for the monitor switch before loading a sound.".into());
        }
        if monitor.split {
            return Err("Choose Direct before loading a sound.".into());
        }
        Ok(())
    }

    /// Replaces every instrument and effect. All of them are open before the
    /// first one changes. Returns what could not be opened.
    pub(super) fn apply_sound(&mut self, setup: &SoundSetup) -> Result<Vec<String>, String> {
        self.sound_locked()?;
        let mut problems = Vec::new();
        let mut open = |rack: &SavedRack, shared: bool| {
            let effects = self.build_effects(&rack.effects, shared)?;
            let (instrument, source) = match &rack.instrument {
                None => (None, None),
                Some(saved) => {
                    let (processor, source) = self.open_saved(saved, PluginCategory::Instrument);
                    (processor, Some(source))
                }
            };
            let sources = source.iter().chain(effects.chain.sources());
            problems.extend(sources.filter_map(Source::problem).map(str::to_owned));
            let instrument = match instrument {
                Some(processor) => processor,
                None => self.open_piano()?,
            };
            Ok::<_, String>((instrument, source, effects))
        };
        let (mut instrument, source, effects) = open(&setup.shared, true)?;
        let places = places(&setup.parts, &self.input_layout.parts);
        let mut racks = std::collections::HashMap::new();
        let mut waiting = Vec::new();
        for (saved, place) in setup.parts.iter().zip(places) {
            match place {
                Some(index) => {
                    racks.insert(index, open(&saved.rack, false)?);
                }
                None => waiting.push(saved.clone()),
            }
        }
        // Two of a kind fail for the same reason.
        problems.sort();
        problems.dedup();
        problems.extend(
            waiting
                .iter()
                .map(|part| format!("No part named {} is assigned", part.name)),
        );

        let volume = setup.piano_volume.min(100);
        instrument.set_parameter(
            msk_plugin::piano::PIANO_PARAM_VOLUME,
            f64::from(volume) / 100.,
        );
        self.edit_rack(None, RackEdit::insert(0, instrument, None))?;
        for slot in self.shared_plugin_slots() {
            let slot_id = usize::from(slot);
            self.edit_rack(None, RackEdit::Remove { slot_id })?;
        }
        for (slot, processor) in effects.processors {
            self.edit_rack(None, RackEdit::insert(usize::from(slot), processor, None))?;
        }
        self.edit_rack(None, RackEdit::Reorder(effects.plan))?;
        for (slot, _, on) in effects.chain.switches() {
            let (slot_id, bypassed) = (usize::from(slot), !on);
            self.edit_rack(None, RackEdit::Bypass { slot_id, bypassed })?;
        }
        let mut shared = Rack::shared();
        shared.set_instrument(source);
        shared.effects = effects.chain;
        if let Some((_, mix, on)) = shared.effects.switches().find(|(slot, ..)| *slot == 1) {
            let (slot_id, param) = SoundLevel::Reverb.target();
            self.edit_rack(
                None,
                RackEdit::Parameter {
                    slot_id,
                    param_id: param,
                    value: f64::from(mix) / 100.,
                },
            )?;
            (self.reverb_mix, self.reverb_enabled) = (mix, on);
        }
        self.shared = shared;
        self.piano_volume = volume;

        for (index, part) in self.input_layout.parts.clone().iter().enumerate() {
            let Some((instrument, source, effects)) = racks.remove(&index) else {
                if self.part_sounds.contains_key(&part.id) {
                    self.set_part_rack(index, None)?;
                    self.part_sounds.remove(&part.id);
                }
                continue;
            };
            let mut arena = self.empty_arena();
            let slots = [(0, instrument)].into_iter().chain(effects.processors);
            for (slot, processor) in slots {
                arena
                    .insert_slot(
                        usize::from(slot),
                        Box::new(PluginSlot::new(processor)),
                        None,
                    )
                    .map_err(|err| err.to_string())?;
            }
            arena.update_routing(effects.plan);
            for (slot, _, on) in effects.chain.switches() {
                arena.set_slot_bypass(usize::from(slot), !on);
            }
            self.set_part_rack(index, Some(arena))?;
            let mut rack = Rack::shared();
            rack.set_instrument(source);
            rack.effects = effects.chain;
            self.part_sounds.insert(part.id.clone(), rack);
        }
        self.sounds.waiting = waiting;

        let curve = VelocityCurve::from_preset(setup.touch);
        let (handle, _) = self.audio.as_mut().ok_or(AudioError::Offline.to_string())?;
        handle
            .set_velocity_curve(&curve)
            .map_err(|err| err.to_string())?;
        self.audio_curve_preset = setup.touch;
        self.visualizer_config.velocity_curves.audio = curve;
        Ok(problems)
    }

    /// Looks for a saved plug-in again, after it was installed or authorized.
    pub(crate) fn retry_plugins(
        &mut self,
        part: Option<PartId>,
        slots: Vec<u8>,
        cx: &mut Context<Self>,
    ) {
        self.status_message = "Looking for the plug-in…".into();
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        let scan = cx.background_spawn(async { vst3_catalog::scan_installed(true) });
        self.sounds.loading = Some(cx.spawn(async move |this, cx| {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            let catalog = scan.await;
            let _ = this.update(cx, |controller, cx| {
                controller.sounds.loading = None;
                #[cfg(any(target_os = "macos", target_os = "windows"))]
                {
                    controller.vst3_catalog = catalog;
                }
                let mut failed = None;
                for slot in slots {
                    match if slot == 0 {
                        controller.revive_instrument(part.as_ref())
                    } else {
                        controller.revive_effect(part.as_ref(), slot)
                    } {
                        Ok(done) => controller.status_message = done,
                        Err(problem) => failed = Some(problem),
                    }
                }
                if let Some(problem) = failed {
                    controller.status_message = problem;
                }
                controller.wake_timeline(cx);
                cx.notify();
            });
        }));
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_racks_find_their_part_by_identity_and_then_by_name() {
        let saved = |id: &str, name: &str| SavedPart {
            id: PartId(id.into()),
            name: name.into(),
            rack: SavedRack::default(),
        };
        let mut parts = Vec::new();
        for (device, name) in [("x", "Piano"), ("y", "Synth"), ("z", "Synth")] {
            msk_core::part::ensure_keyboard(&mut parts, device, name);
        }
        let own = |at: usize| parts[at].id.0.clone();
        // The identity wins, even if another part has the saved name now.
        let found = places(&[saved("gone", "Synth"), saved(&own(1), "Piano")], &parts);
        assert_eq!(found, [Some(2), Some(1)]);
        let found = places(&[saved("gone", "Bass"), saved(&own(0), "")], &parts);
        assert_eq!(found, [None, Some(0)]);
        let twice = saved(&own(0), "Piano");
        assert_eq!(places(&[twice.clone(), twice], &parts), [Some(0), None]);
        // One keyboard plays the shared instrument.
        assert_eq!(places(&[saved(&own(0), "Piano")], &parts[..1]), [None]);
    }
}
