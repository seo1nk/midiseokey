//! Saving and opening the whole sound, and naming effects.
use super::part_name::PartName;
use super::*;
use crate::controller::SaveTarget;
use crate::sound_file;

/// An effect whose name is being typed.
pub(super) struct Renaming {
    pub slot: u8,
    pub field: Entity<PartName>,
}

impl ControlWindowView {
    /// Opens a dropped or picked file, a song or a sound.
    pub(super) fn open_files(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        self.controller.update(cx, |ctrl, cx| match paths {
            [path] if sound_file::is_sound(path) => ctrl.load_sound(path.clone(), cx),
            _ => ctrl.open_midi_selection(midi_selection(paths), cx),
        });
    }

    fn save_sound(&mut self, target: SaveTarget, cx: &mut Context<Self>) {
        let (dir, name) = match target {
            SaveTarget::Write(path) => {
                self.controller
                    .update(cx, |ctrl, cx| ctrl.save_sound(path, cx));
                return;
            }
            SaveTarget::Ask(dir, name) => (dir, name),
        };
        if std::mem::replace(&mut self.picking_file, true) {
            return;
        }
        self.controller.update(cx, AppController::release_pc_keys);
        let prompt = cx.prompt_for_new_path(&dir, Some(&name));
        cx.spawn(async move |this, cx| {
            let chosen = prompt.await;
            let _ = this.update(cx, |view, cx| {
                view.picking_file = false;
                if let Ok(Ok(Some(path))) = chosen {
                    view.controller
                        .update(cx, |ctrl, cx| ctrl.save_sound(path, cx));
                }
            });
        })
        .detach();
    }

    pub(super) fn sound_file_row(&self, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let row = row().w_full().gap_2().h(px(30.));
        if ctrl.sound_loading() {
            return row.child(caption("Loading sound…"));
        }
        if let Some(offer) = ctrl.sound_offer() {
            return row
                .child(div().text_color(rgb(ACCENT_GOLD)).child(offer.to_owned()))
                .child(
                    pill_btn("load-offer", "Load it", true, ACCENT_GOLD).on_click(cx.listener(
                        |v, _, _, cx| v.controller.update(cx, AppController::accept_sound),
                    )),
                )
                .child(
                    pill_btn("keep-sound", "Keep current sound", false, ACCENT_GOLD).on_click(
                        cx.listener(|v, _, _, cx| {
                            v.controller.update(cx, AppController::decline_sound)
                        }),
                    ),
                );
        }
        row.child("Sound file")
            .child(
                caption(ctrl.sound_name().unwrap_or_else(|| "Not saved".into()))
                    .max_w(px(260.))
                    .truncate(),
            )
            .child(
                pill_btn("save-sound", "Save", false, ACCENT_GOLD)
                    .tooltip(hint("Keep instruments, effects and their settings"))
                    .on_click(cx.listener(|v, _, _, cx| {
                        let target = v.controller.read(cx).save_target();
                        v.save_sound(target, cx);
                    })),
            )
            .child(
                pill_btn("save-sound-as", "Save as…", false, ACCENT_GOLD).on_click(cx.listener(
                    |v, _, _, cx| {
                        let target = v.controller.read(cx).new_sound_target(false);
                        v.save_sound(target, cx);
                    },
                )),
            )
            .child(
                pill_btn("open-sound", "Open…", false, ACCENT_GOLD)
                    .on_click(cx.listener(|v, _, _, cx| v.prompt_for_file("Open sound", cx))),
            )
    }

    /// Why saved plug-ins are silent, with a way to try again.
    pub(super) fn problem_row(&self, slots: Vec<u8>, problem: &str, cx: &Context<Self>) -> Div {
        let part = self.instrument_part.clone();
        row()
            .gap_2()
            .child(
                caption(problem.to_owned())
                    .min_w_0()
                    .truncate()
                    .text_color(rgb(ACCENT_AMBER)),
            )
            .child(
                pill_btn(format!("retry-{slots:?}"), "Retry", false, ACCENT_AMBER)
                    .flex_none()
                    .on_click(cx.listener(move |v, _, _, cx| {
                        v.controller
                            .update(cx, |c, cx| c.retry_plugins(part.clone(), slots.clone(), cx))
                    })),
            )
    }

    pub(super) fn start_effect_name(
        &mut self,
        slot: u8,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_effect_name(true, window, cx);
        self.controller.update(cx, AppController::release_pc_keys);
        let field = cx.new(|cx| PartName::new(name, window, cx));
        self.renaming = Some(Renaming { slot, field });
        cx.notify();
    }

    fn finish_effect_name(&mut self, save: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Renaming { slot, field }) = self.renaming.take() else {
            return;
        };
        if save {
            let name = field.read(cx).value().to_owned();
            let part = self.instrument_part.clone();
            self.controller
                .update(cx, |c, cx| c.rename_effect(part.as_ref(), slot, &name, cx));
        }
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// Whether the key belongs to the name being typed.
    pub(super) fn effect_name_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(Renaming { field, .. }) = &self.renaming else {
            return false;
        };
        if !field.read(cx).composing() && matches!(key, "escape" | "enter" | "return") {
            self.finish_effect_name(key != "escape", window, cx);
        }
        true
    }
}
