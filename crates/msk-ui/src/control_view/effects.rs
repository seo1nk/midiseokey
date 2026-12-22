//! The effects behind the shared instrument or behind a part's own one.
use super::*;
use crate::controller::{EffectChoice, EffectInfo};
use msk_core::part::PartId;

/// How long a moved effect stays marked. Two of the same name look alike.
const MARK: std::time::Duration = std::time::Duration::from_millis(1500);

/// An effect on its way to another place in the same chain.
#[derive(Clone)]
struct EffectDrag {
    part: Option<PartId>,
    slot: u8,
    index: usize,
    name: String,
}

/// What follows the pointer.
struct DragLabel {
    name: String,
    grabbed_at: gpui::Pixels,
}

impl Render for DragLabel {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        // GPUI puts the origin where the card was, however far right it was grabbed.
        div().pl(self.grabbed_at).child(
            row()
                .gap_1()
                .h(px(32.))
                .px_2()
                .rounded_md()
                .bg(rgb(BG_BTN_HOVER))
                .border_1()
                .border_color(rgb(ACCENT_GOLD))
                .text_xs()
                .text_color(rgb(TEXT_PRIMARY))
                .child(icons::icon(icons::GRIP, 12.))
                .child(self.name.clone()),
        )
    }
}

impl ControlWindowView {
    pub(super) fn effects_panel(&self, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let part = self.instrument_part.clone();
        let back = if part.is_some() {
            Tab::Mixer
        } else {
            Tab::Sound
        };
        let mut header = row().gap_3().child(
            action("back")
                .flex_none()
                .child(if part.is_some() {
                    "‹  Parts"
                } else {
                    "‹  Sound"
                })
                .on_click(cx.listener(move |v, _, _, cx| v.select_tab(back, cx))),
        );
        if let Some(name) = self.rack_part_name(cx) {
            header = header.child(
                div()
                    .max_w(px(180.))
                    .truncate()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(name),
            );
        }
        header = header.child(
            pill_btn("to-instrument", "Instrument", false, ACCENT_GOLD)
                .flex_none()
                .on_click(cx.listener(|v, _, _, cx| v.select_tab(Tab::Instruments, cx))),
        );
        let Some(effects) = ctrl.effects(part.as_ref()) else {
            return column().w_full().gap_2().child(header).child(caption(
                "This part shares the instrument and effects in Sound. Choose its own instrument to add effects.",
            ));
        };
        let split = ctrl.monitor_status().is_some_and(|s| s.split);
        header = header.child(
            caption(if split {
                "In Low latency, only Master and WAV have these effects."
            } else {
                "You hear these effects. Master and WAV have them too."
            })
            .min_w_0()
            .truncate(),
        );
        let instrument = self
            .current_instrument(cx)
            .map_or(String::new(), |i| match i {
                InstrumentSelection::BuiltInPiano => "Grand Piano".into(),
                InstrumentSelection::AudioUnit { name, .. }
                | InstrumentSelection::Vst3 { name, .. } => name.clone(),
            });
        let mut chain = row().gap_2().flex_wrap().child(
            div()
                .text_xs()
                .text_color(rgb(ACCENT_GOLD))
                .child(instrument),
        );
        let count = effects.len();
        let reverb = effects.iter().any(|e| e.mix.is_some());
        // The same plug-in missing twice is one problem.
        let mut problems: Vec<(String, Vec<u8>)> = Vec::new();
        for effect in &effects {
            let Some(problem) = &effect.problem else {
                continue;
            };
            match problems.iter_mut().find(|(known, _)| known == problem) {
                Some((_, slots)) => slots.push(effect.slot),
                None => problems.push((problem.clone(), vec![effect.slot])),
            }
        }
        let mut before: Option<(u8, String)> = None;
        for (index, effect) in effects.into_iter().enumerate() {
            let this = (effect.slot, effect.name.clone());
            // The link belongs to the card after it, so both wrap together.
            let link = match before.replace(this) {
                Some((slot, name)) => self
                    .swap_button(slot, index, &name, &effect.name, cx)
                    .into_any_element(),
                None => caption("→").into_any_element(),
            };
            chain = chain.child(
                row()
                    .flex_none()
                    .gap_2()
                    .child(link)
                    .child(self.effect_card(effect, index, count, cx)),
            );
        }
        let order = (count > 1).then(|| {
            caption("The sound passes through in this order. Drag a card to move it, or swap two neighbors with the button between them.")
        });
        column()
            .w_full()
            .gap_2()
            .child(header)
            .child(chain)
            .children(order)
            .children(
                problems
                    .into_iter()
                    .map(|(problem, slots)| self.problem_row(slots, &problem, cx)),
            )
            .child(self.effect_picker(!reverb, cx))
    }

    fn move_effect(&mut self, slot: u8, to: usize, cx: &mut Context<Self>) {
        let part = self.instrument_part.clone();
        let moved = self
            .controller
            .update(cx, |c, cx| c.move_effect(part.as_ref(), slot, to, cx));
        if !moved {
            return;
        }
        let unmark = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(MARK).await;
            let _ = this.update(cx, |view, cx| {
                view.moved_effect = None;
                cx.notify();
            });
        });
        self.moved_effect = Some((slot, unmark));
        cx.notify();
    }

    /// Between two effects. The one before moves to the place after.
    fn swap_button(
        &self,
        slot: u8,
        to: usize,
        before: &str,
        after: &str,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        row()
            .id(format!("swap-{slot}"))
            .flex_none()
            .justify_center()
            .size(px(26.))
            .rounded_md()
            .border_1()
            .border_color(rgb(BORDER_SUBTLE))
            .bg(rgb(BG_BTN))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(BG_BTN_HOVER)).border_color(rgb(ACCENT_GOLD)))
            .tooltip(hint(format!("Swap {to} {before} and {} {after}", to + 1)))
            .child(icons::icon(icons::SWAP, 14.).text_color(rgb(TEXT_PRIMARY)))
            .on_click(cx.listener(move |v, _, _, cx| v.move_effect(slot, to, cx)))
    }

    fn effect_card(
        &self,
        effect: EffectInfo,
        index: usize,
        count: usize,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let slot = effect.slot;
        let shared_reverb = self.instrument_part.is_none() && effect.mix.is_some();
        let small = |what: &'static str, label: &'static str, tip: &'static str| {
            div()
                .id(format!("{what}-{slot}"))
                .px(px(6.))
                .py_1()
                .rounded_md()
                .text_xs()
                .text_color(rgb(TEXT_MUTED))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(BG_BTN_HOVER)).text_color(rgb(TEXT_PRIMARY)))
                .tooltip(hint(tip))
                .child(label)
        };
        let part = self.instrument_part.clone();
        let drag = EffectDrag {
            part: part.clone(),
            slot,
            index,
            name: effect.name.clone(),
        };
        let marked = self.moved_effect.as_ref().is_some_and(|m| m.0 == slot);
        let renaming = self.renaming.as_ref().filter(|r| r.slot == slot);
        let name = if let Some(renaming) = renaming {
            div().id("name").w(px(150.)).child(renaming.field.clone())
        } else {
            let current = effect.name.clone();
            div()
                .id(format!("name-{slot}"))
                .max_w(px(150.))
                .truncate()
                .text_xs()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(rgb(if effect.on && effect.problem.is_none() {
                    TEXT_PRIMARY
                } else {
                    TEXT_MUTED
                }))
                .cursor_pointer()
                .tooltip(hint("Rename"))
                .child(effect.name)
                .on_click(cx.listener(move |v, _, window, cx| {
                    v.start_effect_name(slot, current.clone(), window, cx)
                }))
        };
        let mut card = row()
            .id(format!("effect-{slot}"))
            .flex_none()
            .gap_1()
            .h(px(32.))
            .pl_2()
            .pr_1()
            .rounded_md()
            .bg(rgb(BG_BAR))
            .border_1()
            .border_color(rgb(if marked { ACCENT_GOLD } else { BORDER_SUBTLE }));
        // A click into the name being edited must not pick up the card.
        if count > 1 && renaming.is_none() {
            let here = part.clone();
            card = card
                .cursor_grab()
                .on_drag(drag, |drag, grabbed, _, cx| {
                    let name = drag.name.clone();
                    let grabbed_at = grabbed.x;
                    cx.new(|_| DragLabel { name, grabbed_at })
                })
                // The bar shows on which side of this card the other one lands.
                .drag_over::<EffectDrag>(move |style, drag, _, _| {
                    let style = style.border_color(rgb(ACCENT_GOLD));
                    match drag.index.cmp(&index) {
                        std::cmp::Ordering::Less => style.border_r_4(),
                        std::cmp::Ordering::Equal => style,
                        std::cmp::Ordering::Greater => style.border_l_4(),
                    }
                })
                .on_drop(cx.listener(move |v, drag: &EffectDrag, _, cx| {
                    if drag.part == here && drag.slot != slot {
                        v.move_effect(drag.slot, index, cx);
                    }
                }))
                .child(icons::icon(icons::GRIP, 12.))
                .child(caption((index + 1).to_string()));
        }
        let toggle_part = part.clone();
        card = card
            .child(
                switch(format!("on-{slot}"), effect.on)
                    .mx_1()
                    .tooltip(hint(if effect.on {
                        "On. Click to hear the sound without this effect"
                    } else {
                        "Off. The sound passes through unchanged. Click to switch it on"
                    }))
                    .on_click(cx.listener(move |v, _, _, cx| {
                        v.controller
                            .update(cx, |c, cx| c.toggle_effect(toggle_part.as_ref(), slot, cx))
                    })),
            )
            .child(name);
        if !effect.on {
            card = card.bg(rgb(BG_APP)).border_dashed().child(caption("Off"));
        }
        if effect.latency_ms > 0. {
            let warn = effect.on && (effect.skipped || effect.latency_ms > 10.);
            let delay = if effect.skipped {
                "Skipped by low-latency bypass".into()
            } else {
                format!("+{:.1} ms", effect.latency_ms)
            };
            let color = if warn { ACCENT_AMBER } else { TEXT_MUTED };
            card = card.child(caption(delay).text_color(rgb(color)));
        }
        if let Some(mix) = effect.mix {
            let set = |percent: u8| {
                let part = part.clone();
                cx.listener(move |v: &mut Self, _: &gpui::ClickEvent, _, cx| {
                    v.controller
                        .update(cx, |c, cx| c.set_effect_mix(part.as_ref(), percent, cx))
                })
            };
            card = card
                .child(small("less", "−", "Less reverb").on_click(set(mix.saturating_sub(5))))
                .child(caption(format!("{mix}%")).text_color(rgb(ACCENT_GOLD)))
                .child(small("more", "+", "More reverb").on_click(set((mix + 5).min(100))));
        }
        if let Some(open) = effect.editor {
            let part = part.clone();
            card = card.child(
                pill_btn(
                    format!("edit-{slot}"),
                    if open { "Close" } else { "Edit" },
                    open,
                    ACCENT_GOLD,
                )
                .on_click(cx.listener(move |v, _, _, cx| {
                    v.controller
                        .update(cx, |c, cx| c.toggle_editor(part.clone(), slot, cx))
                })),
            );
        }
        if !shared_reverb {
            card = card.child(small("remove", "×", "Remove").on_click(cx.listener(
                move |v, _, _, cx| {
                    v.controller
                        .update(cx, |c, cx| c.remove_effect(part.as_ref(), slot, cx))
                },
            )));
        }
        card
    }

    fn add_button(
        &self,
        id: impl Into<gpui::ElementId>,
        label: impl Into<SharedString>,
        choice: EffectChoice,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let part = self.instrument_part.clone();
        pill_btn(id, label, false, ACCENT_CYAN).on_click(cx.listener(move |v, _, _, cx| {
            v.controller
                .update(cx, |c, cx| c.add_effect(part.as_ref(), &choice, cx))
        }))
    }

    fn effect_picker(&self, offer_reverb: bool, cx: &Context<Self>) -> Div {
        let mut add = row()
            .gap_1()
            .flex_wrap()
            .child(caption("Add").mr_2())
            .when(offer_reverb, |d| {
                d.child(self.add_button("add-reverb", "Reverb", EffectChoice::Reverb, cx))
            });
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            const PAGE_SIZE: usize = 5;
            let catalog = self.controller.read(cx).vst3_catalog();
            if !catalog.scanning {
                let pages = catalog.effects.len().div_ceil(PAGE_SIZE);
                let page = self.effect_page.min(pages.saturating_sub(1));
                let shown = catalog.effects.iter().enumerate();
                for (index, desc) in shown.skip(page * PAGE_SIZE).take(PAGE_SIZE) {
                    let name: String = desc.name.chars().take(24).collect();
                    let choice = EffectChoice::Vst3(desc.clone());
                    add = add.child(self.add_button(("add-vst3", index), name, choice, cx));
                }
                if pages > 1 {
                    add = add.child(
                        pill_btn(
                            "next-effects",
                            format!("Next {}/{pages}", page + 1),
                            false,
                            TEXT_MUTED,
                        )
                        .on_click(cx.listener(move |v, _, _, cx| {
                            v.effect_page = (page + 1) % pages;
                            cx.notify();
                        })),
                    );
                }
                add = add.children(self.vst3_scan_buttons(cx));
            }
            if let Some(status) = &catalog.status {
                add = add.child(caption(status.clone()).ml_2());
            }
        }
        add
    }
}
