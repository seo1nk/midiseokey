//! Draft keyboard and pedal assignments. The live setup changes only on Apply.
use super::part_name::PartName;
use super::reassign::replace_device;
use super::*;
use crate::controller::unique_port;
use msk_core::{
    part::{PartId, ensure_keyboard},
    routing::{InputLayout, PedalInput},
};
use msk_midi::MidiPortInfo;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Off,
    Keyboard,
    Pedal,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Keys(usize),
    Pedal(usize),
}

pub(super) struct Assignments {
    layout: InputLayout,
    error: Option<String>,
    editing: Option<(usize, usize, String)>,
    renaming: Option<(usize, Entity<PartName>)>,
    _activity: gpui::Task<()>,
    _hold: std::sync::Arc<()>,
}

fn role(layout: &InputLayout, id: &str) -> Role {
    if layout.parts.iter().any(|p| p.input.device_id == id) {
        Role::Keyboard
    } else if layout.pedals.iter().any(|p| p.device_id == id) {
        Role::Pedal
    } else {
        Role::Off
    }
}

fn remove_part(layout: &mut InputLayout, i: usize) {
    let id = layout.parts.remove(i).id;
    for p in &mut layout.parts {
        p.pedal_targets.retain(|t| *t != id);
    }
    for pedal in &mut layout.pedals {
        pedal.targets.retain(|t| *t != id);
    }
}

fn set_role(layout: &mut InputLayout, port: &MidiPortInfo, new: Role) {
    if role(layout, &port.id) == new {
        return;
    }
    for i in (0..layout.parts.len()).rev() {
        if layout.parts[i].input.device_id == port.id {
            remove_part(layout, i);
        }
    }
    layout.pedals.retain(|p| p.device_id != port.id);
    match new {
        Role::Off => {}
        Role::Keyboard => ensure_keyboard(&mut layout.parts, &port.id, &port.name),
        Role::Pedal => layout.pedals.push(PedalInput {
            device_id: port.id.clone(),
            device_name: port.name.clone(),
            channel: None,
            targets: Vec::new(),
        }),
    }
}

fn split(layout: &mut InputLayout, index: usize) {
    let [low, high] = layout.parts[index].input.key_range;
    if low == high || layout.parts.len() >= 16 {
        return;
    }
    let cut = if low < 60 && high >= 60 {
        60
    } else {
        low + (high - low).div_ceil(2)
    };
    if layout.add_layer(index).is_ok() {
        layout.parts[index].input.key_range[1] = cut - 1;
        if let Some(upper) = layout.parts.last_mut() {
            upper.input.key_range[0] = cut;
            upper.name = format!("{} · {}", upper.input.device_name, pitch(cut));
        }
    }
}

fn toggle_target(layout: &mut InputLayout, source: Source, target: usize) {
    let id = layout.parts[target].id.clone();
    // One controlling endpoint per destination. Unplugging a second pedal
    // must never release a sustain held by the first.
    let mut was_selected = false;
    for (i, p) in layout.parts.iter_mut().enumerate() {
        was_selected |= source == Source::Keys(i) && p.pedal_targets.contains(&id);
        p.pedal_targets.retain(|t| *t != id);
    }
    for (i, p) in layout.pedals.iter_mut().enumerate() {
        was_selected |= source == Source::Pedal(i) && p.targets.contains(&id);
        p.targets.retain(|t| *t != id);
    }
    if !was_selected {
        match source {
            Source::Keys(i) => layout.parts[i].pedal_targets.push(id),
            Source::Pedal(i) => layout.pedals[i].targets.push(id),
        }
    }
}

fn step_channel(current: Option<u8>, direction: i16) -> Option<u8> {
    let n = (i16::from(current.unwrap_or(0)) + direction).rem_euclid(17) as u8;
    (n != 0).then_some(n)
}

pub(super) fn pitch(n: u8) -> String {
    let name = [
        "C", "C♯", "D", "D♯", "E", "F", "F♯", "G", "G♯", "A", "A♯", "B",
    ][usize::from(n % 12)];
    format!("{name}{}", i16::from(n / 12) - 1)
}

fn set_key(layout: &mut InputLayout, part: usize, edge: usize, key: u8) {
    let range = &mut layout.parts[part].input.key_range;
    range[edge] = if edge == 0 {
        key.min(range[1])
    } else {
        key.max(range[0]).min(127)
    };
}

impl ControlWindowView {
    pub(super) fn open_assignments(&mut self, cx: &mut Context<Self>) {
        self.capture_edit = None;
        let error = self.controller.update(cx, |ctrl, cx| {
            ctrl.release_pc_keys(cx);
            ctrl.refresh_inputs(cx).err().map(|e| e.to_string())
        });
        let hold = self.controller.update(cx, |ctrl, _| ctrl.hold_inputs());
        let layout = self.controller.read(cx).input_layout.clone();
        let activity = cx.spawn(async move |this, cx| {
            let mut last = Vec::new();
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(120))
                    .await;
                if this
                    .update(cx, |view, cx| {
                        let ctrl = view.controller.read(cx);
                        let now: Vec<_> = ctrl
                            .midi_ports()
                            .iter()
                            .map(|p| ctrl.input_activity(&p.id))
                            .collect();
                        if now != last {
                            last = now;
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        self.assignments = Some(Assignments {
            layout,
            error,
            editing: None,
            renaming: None,
            _activity: activity,
            _hold: hold,
        });
        cx.notify();
    }

    fn edit_assignment(&mut self, cx: &mut Context<Self>, edit: impl FnOnce(&mut InputLayout)) {
        if let Some(panel) = &mut self.assignments {
            if panel.renaming.is_some() {
                panel.error = Some("Finish editing the part name first.".into());
                cx.notify();
                return;
            }
            panel.editing = None;
            let mut next = panel.layout.clone();
            edit(&mut next);
            panel.error = next.validate().err();
            if panel.error.is_none() {
                panel.layout = next;
            }
            cx.notify();
        }
    }

    fn start_name(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.finish_name(true, window, cx)
            && let Some(panel) = &mut self.assignments
        {
            panel.editing = None;
            panel.error = None;
            let name = panel.layout.parts[i].name.clone();
            let field = cx.new(|cx| PartName::new(name, window, cx));
            panel.renaming = Some((i, field));
            cx.notify();
        }
    }

    fn finish_name(&mut self, save: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(panel) = &mut self.assignments else {
            return false;
        };
        let Some((i, field)) = &panel.renaming else {
            return true;
        };
        if save {
            let name = field.read(cx).value().trim();
            if name.is_empty() {
                panel.error = Some("Enter a part name or press Esc to cancel.".into());
                cx.notify();
                return false;
            }
            panel.layout.parts[*i].name = name.to_owned();
        }
        panel.renaming = None;
        panel.error = None;
        window.focus(&self.focus_handle, cx);
        cx.notify();
        true
    }

    pub(super) fn assignment_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = &mut self.assignments else {
            return;
        };
        if let Some((_, field)) = &panel.renaming {
            if !field.read(cx).composing() && matches!(key, "escape" | "enter" | "return") {
                self.finish_name(key != "escape", window, cx);
            }
            return;
        }
        if let Some((i, edge, text)) = &mut panel.editing {
            match key {
                "escape" => {
                    panel.editing = None;
                    panel.error = None;
                }
                "backspace" => {
                    text.pop();
                }
                "enter" | "return" => {
                    if let Ok(value @ 0..=127) = text.parse::<u8>() {
                        let [low, high] = panel.layout.parts[*i].input.key_range;
                        if (*edge == 0 && value > high) || (*edge == 1 && value < low) {
                            panel.error = Some("Low must be less than or equal to High.".into());
                        } else {
                            set_key(&mut panel.layout, *i, *edge, value);
                            panel.editing = None;
                            panel.error = None;
                        }
                    } else {
                        panel.error = Some("Enter a MIDI note from 0 to 127.".into());
                    }
                }
                k if k.len() == 1 && k.as_bytes()[0].is_ascii_digit() && text.len() < 3 => {
                    text.push_str(k)
                }
                _ => return,
            }
        } else if key == "escape" {
            self.assignments = None;
        }
        cx.notify();
    }

    fn apply_assignments(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.assignments else {
            return;
        };
        if panel.editing.is_some() {
            panel.error = Some("Press Enter to set the note or Esc to cancel.".into());
        } else if panel.layout.pedals.iter().any(|p| p.targets.is_empty()) {
            panel.error = Some("Choose a destination for each separate pedal.".into());
        } else {
            let layout = panel.layout.clone();
            match self
                .controller
                .update(cx, |ctrl, cx| ctrl.apply_inputs(layout, cx))
            {
                Ok(()) => self.assignments = None,
                Err(err) => panel.error = Some(err),
            }
        }
        cx.notify();
    }

    fn channel_buttons(&self, source: Source, channel: Option<u8>, cx: &Context<Self>) -> Div {
        let mut line = row().gap_1().child(caption("Channel"));
        for dir in [-1, 1] {
            if dir == 1 {
                line = line.child(
                    div()
                        .w(px(32.))
                        .text_center()
                        .child(channel.map_or("All".into(), |c| c.to_string())),
                );
            }
            let key = match source {
                Source::Keys(i) => i,
                Source::Pedal(i) => 16 + i,
            };
            line = line.child(
                pill_btn(
                    format!("channel-{key}-{dir}"),
                    if dir < 0 { "−" } else { "+" },
                    false,
                    ACCENT_CYAN,
                )
                .on_click(cx.listener(move |v, _, _, cx| {
                    v.edit_assignment(cx, |layout| {
                        let field = match source {
                            Source::Keys(i) => &mut layout.parts[i].input.channel,
                            Source::Pedal(i) => &mut layout.pedals[i].channel,
                        };
                        *field = step_channel(*field, dir);
                    })
                })),
            );
        }
        line
    }

    fn range_buttons(&self, panel: &Assignments, i: usize, edge: usize, cx: &Context<Self>) -> Div {
        let value = panel.layout.parts[i].input.key_range[edge];
        let edit = panel
            .editing
            .as_ref()
            .filter(|(p, e, _)| (*p, *e) == (i, edge));
        let label = edit.map_or_else(
            || format!("{} · {value}", pitch(value)),
            |(_, _, t)| format!("{t}▏"),
        );
        let mut line = row()
            .gap_1()
            .child(caption(if edge == 0 { "Low" } else { "High" }));
        for dir in [-1, 1] {
            if dir == 1 {
                line = line.child(
                    pill_btn(
                        format!("edit-{i}-{edge}"),
                        label.clone(),
                        edit.is_some(),
                        ACCENT_GOLD,
                    )
                    .w(px(80.))
                    .text_center()
                    .tooltip(hint("Enter a MIDI note number (0–127), then press Enter."))
                    .on_click(cx.listener(move |v, _, _, cx| {
                        if let Some(panel) = &mut v.assignments
                            && panel.renaming.is_none()
                        {
                            panel.editing = Some((i, edge, String::new()));
                            cx.notify();
                        }
                    })),
                );
            }
            line = line.child(
                pill_btn(
                    format!("step-{i}-{edge}-{dir}"),
                    if dir < 0 { "−" } else { "+" },
                    false,
                    ACCENT_CYAN,
                )
                .on_click(cx.listener(move |v, _, _, cx| {
                    v.edit_assignment(cx, |layout| {
                        set_key(layout, i, edge, value.saturating_add_signed(dir));
                    })
                })),
            );
        }
        line
    }

    fn pedal_targets(
        &self,
        layout: &InputLayout,
        source: Source,
        targets: &[PartId],
        cx: &Context<Self>,
    ) -> Div {
        let mut line = row().flex_wrap().gap_2().child(caption("Pedal to"));
        let key = match source {
            Source::Keys(i) => i,
            Source::Pedal(i) => 16 + i,
        };
        for (i, part) in layout.parts.iter().enumerate() {
            line = line.child(
                pill_btn(
                    format!("target-{key}-{i}"),
                    format!("Part {}", i + 1),
                    targets.contains(&part.id),
                    ACCENT_CYAN,
                )
                .tooltip(hint(part.name.clone()))
                .on_click(cx.listener(move |v, _, _, cx| {
                    v.edit_assignment(cx, |layout| toggle_target(layout, source, i))
                })),
            );
        }
        line
    }

    pub(super) fn render_assignments(&self, panel: &Assignments, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let layout = &panel.layout;
        let mut ports: Vec<_> = ctrl
            .midi_ports()
            .iter()
            .filter(|p| unique_port(ctrl.midi_ports(), &p.id).is_some())
            .cloned()
            .collect();
        let available = ports.len();
        for (id, name) in layout
            .parts
            .iter()
            .map(|p| (&p.input.device_id, &p.input.device_name))
            .chain(layout.pedals.iter().map(|p| (&p.device_id, &p.device_name)))
        {
            if !ports.iter().any(|p| p.id == *id) {
                ports.push(MidiPortInfo {
                    index: usize::MAX,
                    id: id.clone(),
                    name: name.clone(),
                });
            }
        }
        let port_name = |id: &str| {
            ports
                .iter()
                .enumerate()
                .find(|(_, p)| p.id == id)
                .map(|(i, p)| format!("{}  ·  {}", i + 1, p.name))
                .unwrap_or_default()
        };
        let mut header = column().gap_2().child(
            row()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .text_lg()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child("MIDI inputs"),
                )
                .child(
                    pill_btn("cancel-inputs", "Cancel  ·  Esc", false, ACCENT_CYAN).on_click(
                        cx.listener(|v, _, window, cx| {
                            v.assignments = None;
                            window.focus(&v.focus_handle, cx);
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    pill_btn("apply-inputs", "Apply", true, ACCENT_GOLD)
                        .px_4()
                        .bg(rgb(ACCENT_GOLD))
                        .text_color(rgb(BG_APP))
                        .hover(|s| s.bg(rgb(0xF7CD87)))
                        .on_click(cx.listener(|v, _, window, cx| {
                            if v.finish_name(true, window, cx) {
                                v.apply_assignments(cx);
                            }
                        })),
                ),
        );
        if let Some(error) = &panel.error {
            header = header.child(
                div()
                    .text_sm()
                    .text_color(rgb(ACCENT_AMBER))
                    .child(error.clone()),
            );
        } else if let Some(warning) = &ctrl.input_warning {
            header = header.child(caption(warning.clone()).text_color(rgb(ACCENT_AMBER)));
        } else if ctrl.is_recording() {
            header = header.child(caption("Stop recording before changing assignments."));
        } else {
            header = header.child(caption(
                "Apply saves assignments for next time. Changes in Parts are saved automatically.",
            ));
        }
        let heading =
            |label: &'static str| div().font_weight(gpui::FontWeight::SEMIBOLD).child(label);
        let mut devices = column().gap_2().child(
            row()
                .h(px(32.))
                .justify_between()
                .child(heading("Devices"))
                .child(
                    pill_btn("refresh-inputs", "Refresh", false, ACCENT_CYAN).on_click(
                        cx.listener(|v, _, _, cx| {
                            let result = v.controller.update(cx, AppController::refresh_inputs);
                            if let Some(panel) = &mut v.assignments {
                                panel.error = result.err().map(|e| e.to_string());
                            }
                            cx.notify();
                        }),
                    ),
                ),
        );
        if available != ctrl.midi_ports().len() {
            devices = devices.child(
                caption("Some ports have no unique ID. Reconnect them and refresh.")
                    .text_color(rgb(ACCENT_AMBER)),
            );
        }
        if ports.is_empty() {
            devices = devices.child(caption(
                "Connect a MIDI keyboard or pedal. It appears here within a second.",
            ));
        }
        for (i, port) in ports.iter().enumerate().take(available) {
            let active = role(layout, &port.id);
            let (status, color) = match ctrl.input_activity(&port.id) {
                Some(true) => ("Playing", ACCENT_GOLD),
                Some(false) => ("Connected", ACCENT_GREEN),
                None => ("Available", TEXT_MUTED),
            };
            let info = row()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .id(("input-port", i))
                        .tooltip(hint(format!("{}  ·  {}", port.name, port.id)))
                        .child(port_name(&port.id)),
                )
                .child(caption(status).text_color(rgb(color)));
            let mut line = row().gap_1();
            for (mode, label) in [
                (Role::Off, "Off"),
                (Role::Keyboard, "Keyboard"),
                (Role::Pedal, "Pedal only"),
            ] {
                let selected = port.clone();
                line = line.child(
                    pill_btn(
                        format!("role-{i}-{label}"),
                        label,
                        mode == active,
                        ACCENT_GOLD,
                    )
                    .on_click(cx.listener(move |v, _, _, cx| {
                        v.edit_assignment(cx, |layout| set_role(layout, &selected, mode))
                    })),
                );
            }
            devices = devices.child(
                column()
                    .gap_2()
                    .p_3()
                    .rounded_lg()
                    .bg(rgb(BG_CARD))
                    .child(info)
                    .child(line),
            );
        }
        if ports.len() > available {
            devices = devices
                .child(heading("Offline devices").pt_2())
                .child(caption(
                    "Reconnect to resume, or move all assignments to an unused input.",
                ));
            for (i, port) in ports.iter().enumerate().skip(available) {
                let original = port.clone();
                let detail = if role(layout, &port.id) == Role::Pedal {
                    "Separate pedal".to_string()
                } else {
                    let parts = layout
                        .parts
                        .iter()
                        .enumerate()
                        .filter(|(_, p)| p.input.device_id == port.id)
                        .map(|(n, _)| (n + 1).to_string())
                        .collect::<Vec<_>>();
                    format!(
                        "{} {}",
                        if parts.len() == 1 { "Part" } else { "Parts" },
                        parts.join(", ")
                    )
                };
                let mut card = column()
                    .gap_2()
                    .p_3()
                    .rounded_lg()
                    .bg(rgb(BG_CARD))
                    .child(
                        row()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .id(("missing-port", i))
                                    .tooltip(hint(format!("{}  ·  {}", port.name, port.id)))
                                    .child(port_name(&port.id)),
                            )
                            .child(caption("Offline").text_color(rgb(ACCENT_AMBER))),
                    )
                    .child(
                        row()
                            .justify_between()
                            .gap_2()
                            .child(caption(detail).flex_1().min_w_0().truncate())
                            .child(
                                pill_btn(("forget", i), "Remove", false, ACCENT_AMBER)
                                    .tooltip(hint(
                                        "Remove this device and its assignments after Apply",
                                    ))
                                    .on_click(cx.listener(move |v, _, _, cx| {
                                        v.edit_assignment(cx, |l| set_role(l, &original, Role::Off))
                                    })),
                            ),
                    );
                for (n, candidate) in ports[..available]
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| role(layout, &p.id) == Role::Off)
                {
                    let old = port.id.clone();
                    let new = candidate.clone();
                    card = card.child(
                        pill_btn(
                            format!("move-{i}-{n}"),
                            format!("Move to {}  ·  {}", n + 1, candidate.name),
                            true,
                            ACCENT_CYAN,
                        )
                        .truncate()
                        .tooltip(hint(format!("{}  ·  {}", candidate.name, candidate.id)))
                        .on_click(cx.listener(move |v, _, _, cx| {
                            if let Some(panel) = &mut v.assignments {
                                if panel.renaming.is_some() {
                                    panel.error =
                                        Some("Finish editing the part name first.".into());
                                } else {
                                    panel.editing = None;
                                    panel.error =
                                        replace_device(&mut panel.layout, &old, &new).err();
                                }
                                cx.notify();
                            }
                        })),
                    );
                }
                devices = devices.child(card);
            }
        }
        let mut body = column().gap_2().child(
            row()
                .h(px(32.))
                .gap_3()
                .child(heading("Keyboard parts"))
                .child(caption(
                    "Split divides a range. A layer plays the same keys.",
                )),
        );
        if layout.parts.is_empty() {
            body = body.child(
                column()
                    .gap_2()
                    .p_4()
                    .rounded_lg()
                    .bg(rgb(BG_CARD))
                    .child("Choose Keyboard for a device to create a part.")
                    .child(caption(
                        "After applying, open Parts to adjust sound, display and MIDI recording.",
                    )),
            );
        }
        for (i, part) in layout.parts.iter().enumerate() {
            let source = Source::Keys(i);
            let mut title = row().gap_2().child(
                div()
                    .text_color(rgb(ACCENT_GOLD))
                    .child(format!("Part {}", i + 1)),
            );
            if let Some((_, field)) = panel.renaming.as_ref().filter(|(n, _)| *n == i) {
                title =
                    title
                        .child(div().min_w_0().flex_1().child(field.clone()))
                        .child(pill_btn(("done", i), "Done", true, ACCENT_GOLD).on_click(
                            cx.listener(|v, _, window, cx| {
                                v.finish_name(true, window, cx);
                            }),
                        ))
                        .child(
                            pill_btn(("undo", i), "Cancel", false, ACCENT_GOLD).on_click(
                                cx.listener(|v, _, window, cx| {
                                    v.finish_name(false, window, cx);
                                }),
                            ),
                        );
            } else {
                title = title
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(part.name.clone()),
                    )
                    .child(
                        pill_btn(("rename", i), "Rename", false, ACCENT_GOLD).on_click(
                            cx.listener(move |v, _, window, cx| {
                                v.start_name(i, window, cx);
                            }),
                        ),
                    );
                if layout.parts.len() < 16 {
                    title = title.child(
                        pill_btn(("layer", i), "Add layer", false, ACCENT_GOLD).on_click(
                            cx.listener(move |v, _, _, cx| {
                                if let Some(panel) = &mut v.assignments
                                    && panel.renaming.is_none()
                                {
                                    panel.editing = None;
                                    panel.error = panel.layout.add_layer(i).err();
                                    cx.notify();
                                }
                            }),
                        ),
                    );
                    if part.input.key_range[0] < part.input.key_range[1] {
                        title = title.child(
                            pill_btn(("split", i), "Split", false, ACCENT_GOLD)
                                .tooltip(hint("Start the upper range at C4 when possible."))
                                .on_click(cx.listener(move |v, _, _, cx| {
                                    v.edit_assignment(cx, |l| split(l, i))
                                })),
                        );
                    }
                }
                title = title.child(
                    pill_btn(("remove", i), "Remove", false, ACCENT_AMBER).on_click(
                        cx.listener(move |v, _, _, cx| {
                            v.edit_assignment(cx, |l| remove_part(l, i))
                        }),
                    ),
                );
            }
            let mut card = column()
                .p_3()
                .gap_3()
                .bg(rgb(BG_CARD))
                .rounded_lg()
                .child(title);
            {
                let mut choices = row().flex_wrap().gap_2().child(caption("Keyboard"));
                for (n, port) in ports
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| role(layout, &p.id) != Role::Pedal && p.index != usize::MAX)
                {
                    let device = port.clone();
                    choices = choices.child(
                        pill_btn(
                            format!("assign-{i}-{n}"),
                            format!("{}", n + 1),
                            device.id == part.input.device_id,
                            ACCENT_GOLD,
                        )
                        .tooltip(hint(device.name.clone()))
                        .on_click(cx.listener(move |v, _, _, cx| {
                            v.edit_assignment(cx, |l| {
                                let input = &mut l.parts[i].input;
                                input.device_id.clone_from(&device.id);
                                input.device_name.clone_from(&device.name);
                            })
                        })),
                    );
                }
                let offline = !ports[..available]
                    .iter()
                    .any(|p| p.id == part.input.device_id);
                let source = if offline {
                    caption(format!("{}  ·  Offline", port_name(&part.input.device_id)))
                        .text_color(rgb(ACCENT_AMBER))
                } else {
                    caption(part.input.device_name.clone())
                };
                card = card.child(choices.child(source.truncate()));
            }
            card = card
                .child(
                    row()
                        .gap_5()
                        .flex_wrap()
                        .child(self.channel_buttons(source, part.input.channel, cx))
                        .child(self.range_buttons(panel, i, 0, cx))
                        .child(self.range_buttons(panel, i, 1, cx)),
                )
                .child(self.pedal_targets(layout, source, &part.pedal_targets, cx));
            body = body.child(card);
        }
        if !layout.pedals.is_empty() {
            body = body.child(heading("Separate pedals").pt_2());
        }
        for (i, pedal) in layout.pedals.iter().enumerate() {
            let source = Source::Pedal(i);
            body = body.child(
                column()
                    .gap_3()
                    .p_3()
                    .rounded_lg()
                    .bg(rgb(BG_CARD))
                    .child(
                        row()
                            .gap_2()
                            .child(div().flex_1().truncate().child(port_name(&pedal.device_id)))
                            .child(self.channel_buttons(source, pedal.channel, cx)),
                    )
                    .child(self.pedal_targets(layout, source, &pedal.targets, cx)),
            );
        }
        if !layout.parts.is_empty() || !layout.pedals.is_empty() {
            body=body.child(caption("Each part accepts one pedal source. Selecting a new source moves sustain, sostenuto and soft pedal together."));
        }
        if layout.parts.len() > 1 || !layout.pedals.is_empty() {
            body=body.child(caption("Sound, display and MIDI recording use the part number as the output channel. All parts share the current instrument."));
        }
        let frame = || {
            div()
                .flex()
                .max_w(px(1160.))
                .w_full()
                .px_5()
                .py_4()
                .text_sm()
        };
        column()
            .size_full()
            .child(
                div()
                    .flex()
                    .justify_center()
                    .bg(rgb(BG_BAR))
                    .child(frame().child(header.w_full())),
            )
            .child(
                div().flex().justify_center().flex_1().min_h_0().child(
                    frame()
                        .gap_5()
                        .child(
                            div()
                                .id("devices-scroll")
                                .w(px(260.))
                                .flex_none()
                                .overflow_y_scroll()
                                .child(devices),
                        )
                        .child(
                            div()
                                .id("inputs-scroll")
                                .flex_1()
                                .min_w_0()
                                .overflow_y_scroll()
                                .child(body),
                        ),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(id: &str) -> MidiPortInfo {
        MidiPortInfo {
            index: 0,
            id: id.into(),
            name: "Keyboard".into(),
        }
    }

    #[test]
    fn three_keyboards_and_external_pedal_keep_distinct_assignments() -> Result<(), String> {
        let mut layout = InputLayout::default();
        for id in ["a", "b", "c"] {
            set_role(&mut layout, &port(id), Role::Keyboard);
        }
        let bass = layout.parts[2].id.clone();
        set_role(&mut layout, &port("pedal"), Role::Pedal);
        toggle_target(&mut layout, Source::Pedal(0), 2);
        assert!(layout.parts[2].pedal_targets.is_empty());
        assert_eq!(layout.pedals[0].targets, std::slice::from_ref(&bass));
        set_role(&mut layout, &port("b"), Role::Off);
        assert_eq!(layout.parts[1].id, bass);
        remove_part(&mut layout, 1);
        assert!(layout.pedals[0].targets.is_empty());
        layout.validate()
    }

    #[test]
    fn splits_cover_keyboard_and_keep_the_pedal_assignment() -> Result<(), String> {
        let mut l = InputLayout::default();
        set_role(&mut l, &port("a"), Role::Keyboard);
        split(&mut l, 0);
        assert_eq!(l.parts[0].input.key_range, [0, 59]);
        assert_eq!(l.parts[1].input.key_range, [60, 127]);
        for part in &l.parts {
            assert_eq!(part.pedal_targets, std::slice::from_ref(&part.id));
        }
        set_key(&mut l, 1, 0, 100);
        set_key(&mut l, 1, 1, 80);
        assert_eq!(l.parts[1].input.key_range, [100, 100]);
        assert_eq!(step_channel(None, -1), Some(16));
        assert_eq!(step_channel(Some(16), 1), None);
        l.validate()
    }
}
