//! Single-line Part name editor. GPUI uses UTF-16, shaped lines use byte offsets.
use super::{ACCENT_GOLD, BG_APP, TEXT_PRIMARY};
use gpui::{
    Bounds, ClipboardItem, ElementInputHandler, EntityInputHandler, FocusHandle, KeyDownEvent,
    MouseButton, MouseDownEvent, Pixels, Point, ShapedLine, TextRun, UTF16Selection, Window,
    canvas, div, fill, point, prelude::*, px, rgb, rgba, size,
};
use std::ops::Range;

pub(super) struct PartName {
    focus: FocusHandle,
    edit: Edit,
    layout: Option<(ShapedLine, Point<Pixels>)>,
}

#[derive(Default)]
struct Edit {
    text: String,
    selection: Range<usize>,
    reversed: bool,
    marked: Option<Range<usize>>,
}

fn bytes(text: &str, range: Range<usize>) -> Range<usize> {
    let offset = |mut n: usize| {
        for (i, c) in text.char_indices() {
            if n < c.len_utf16() {
                return i;
            }
            n -= c.len_utf16();
        }
        text.len()
    };
    offset(range.start)..offset(range.end.max(range.start))
}

impl Edit {
    fn utf16(&self, r: &Range<usize>) -> Range<usize> {
        self.text[..r.start].encode_utf16().count()..self.text[..r.end].encode_utf16().count()
    }

    fn replace(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        mark: bool,
        selected: Option<Range<usize>>,
    ) {
        let range = range
            .map(|r| bytes(&self.text, r))
            .or_else(|| self.marked.take())
            .unwrap_or_else(|| self.selection.clone());
        let text = text.replace(['\r', '\n', '\t', '\u{2028}', '\u{2029}'], " ");
        let start = range.start;
        let end = start + text.len();
        self.text.replace_range(range, &text);
        self.marked = (mark && !text.is_empty()).then_some(start..end);
        self.selection = selected
            .map(|r| {
                let sub = bytes(&text, r);
                start + sub.start..start + sub.end
            })
            .unwrap_or(end..end);
        self.reversed = false;
    }

    fn cursor(&self) -> usize {
        if self.reversed {
            self.selection.start
        } else {
            self.selection.end
        }
    }

    fn move_to(&mut self, index: usize, extend: bool) {
        let anchor = if !extend {
            index
        } else if self.reversed {
            self.selection.end
        } else {
            self.selection.start
        };
        self.selection = anchor.min(index)..anchor.max(index);
        self.reversed = index < anchor;
    }

    fn step(&mut self, left: bool, extend: bool) {
        let pos = self.cursor();
        let next = if !extend && !self.selection.is_empty() {
            if left {
                self.selection.start
            } else {
                self.selection.end
            }
        } else if left {
            self.text[..pos]
                .char_indices()
                .next_back()
                .map_or(0, |(i, _)| i)
        } else {
            pos + self.text[pos..].chars().next().map_or(0, char::len_utf8)
        };
        self.move_to(next, extend);
    }
}

impl PartName {
    pub(super) fn new(initial: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        Self {
            focus,
            edit: Edit {
                selection: 0..initial.len(),
                text: initial,
                ..Default::default()
            },
            layout: None,
        }
    }

    pub(super) fn value(&self) -> &str {
        &self.edit.text
    }
    pub(super) fn composing(&self) -> bool {
        self.edit.marked.is_some()
    }

    fn changed(&mut self, window: &Window, cx: &mut Context<Self>) {
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.composing() {
            return;
        }
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        let edit = &mut self.edit;
        match (mods.secondary(cx), key) {
            (true, "a") => {
                edit.selection = 0..edit.text.len();
                edit.reversed = false;
            }
            (true, "c" | "x") => {
                if !edit.selection.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        edit.text[edit.selection.clone()].to_owned(),
                    ));
                    if key == "x" {
                        edit.replace(None, "", false, None);
                    }
                }
            }
            (true, "v") => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    edit.replace(None, &text, false, None);
                }
            }
            (_, "backspace" | "delete") => {
                if edit.selection.is_empty() {
                    edit.step(key == "backspace", true);
                }
                edit.replace(None, "", false, None);
            }
            (_, "home") | (true, "left") => edit.move_to(0, mods.shift),
            (_, "end") | (true, "right") => edit.move_to(edit.text.len(), mods.shift),
            (false, "left" | "right") => edit.step(key == "left", mods.shift),
            _ => return,
        }
        cx.stop_propagation();
        window.prevent_default();
        self.changed(window, cx);
    }
}

impl EntityInputHandler for PartName {
    fn text_for_range(
        &mut self,
        r: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let r = bytes(self.value(), r);
        *actual = Some(self.edit.utf16(&r));
        Some(self.value()[r].to_owned())
    }
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.edit.utf16(&self.edit.selection),
            reversed: self.edit.reversed,
        })
    }
    fn set_selected_text_range(
        &mut self,
        r: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit.selection = bytes(self.value(), r);
        self.edit.reversed = false;
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }
    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.value().encode_utf16().count())
    }
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.edit.marked.as_ref().map(|r| self.edit.utf16(r))
    }
    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.edit.marked = None;
        self.changed(window, cx);
    }
    fn replace_text_in_range(
        &mut self,
        r: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit.replace(r, text, false, None);
        self.changed(window, cx);
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        r: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit.replace(r, text, true, selected);
        self.changed(window, cx);
    }
    fn bounds_for_range(
        &mut self,
        r: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let (line, origin) = self.layout.as_ref()?;
        let r = bytes(self.value(), r);
        Some(Bounds::from_corners(
            point(origin.x + line.x_for_index(r.start), bounds.top()),
            point(origin.x + line.x_for_index(r.end), bounds.bottom()),
        ))
    }
    fn character_index_for_point(
        &mut self,
        p: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let (line, origin) = self.layout.as_ref()?;
        if line.text.as_ref() != self.value() {
            return None;
        }
        let i = line.closest_index_for_x(p.x - origin.x);
        Some(self.edit.utf16(&(0..i)).end)
    }
}

impl Render for PartName {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let input = cx.entity();
        div()
            .track_focus(&self.focus)
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .px_1()
            .border_1()
            .border_color(rgb(ACCENT_GOLD))
            .bg(rgb(BG_APP))
            .text_color(rgb(TEXT_PRIMARY))
            .text_sm()
            .cursor_text()
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.focus.focus(window, cx);
                    if !this.composing()
                        && let Some(i) = this.character_index_for_point(event.position, window, cx)
                    {
                        this.edit
                            .move_to(bytes(this.value(), 0..i).end, event.modifiers.shift);
                        window.notify_text_selection_changed(&this.focus);
                        cx.notify();
                    }
                    cx.stop_propagation();
                }),
            )
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, cx| {
                        let field = input.read(cx);
                        let style = window.text_style();
                        let run = TextRun {
                            len: field.value().len(),
                            font: style.font(),
                            color: style.color,
                            background_color: None,
                            underline: None,
                            strikethrough: None,
                        };
                        let line = window.text_system().shape_line(
                            field.value().to_owned().into(),
                            style.font_size.to_pixels(window.rem_size()),
                            &[run],
                            None,
                        );
                        let cursor = line.x_for_index(field.edit.cursor());
                        let origin = point(
                            bounds.left() - (cursor + px(2.) - bounds.size.width).max(px(0.)),
                            bounds.top(),
                        );
                        window.handle_input(
                            &field.focus,
                            ElementInputHandler::new(bounds, input.clone()),
                            cx,
                        );
                        let range = &field.edit.selection;
                        if range.is_empty() {
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(origin.x + cursor, origin.y),
                                    size(px(1.), bounds.size.height),
                                ),
                                rgb(ACCENT_GOLD),
                            ));
                        } else {
                            window.paint_quad(fill(
                                Bounds::from_corners(
                                    point(origin.x + line.x_for_index(range.start), origin.y),
                                    point(origin.x + line.x_for_index(range.end), bounds.bottom()),
                                ),
                                rgba(0xefbe6855),
                            ));
                        }
                        if let Some(mark) = &field.edit.marked {
                            window.paint_quad(fill(
                                Bounds::from_corners(
                                    point(
                                        origin.x + line.x_for_index(mark.start),
                                        bounds.bottom() - px(1.),
                                    ),
                                    point(origin.x + line.x_for_index(mark.end), bounds.bottom()),
                                ),
                                rgb(ACCENT_GOLD),
                            ));
                        }
                        let _ = line.paint(
                            origin,
                            bounds.size.height,
                            gpui::TextAlign::Left,
                            None,
                            window,
                            cx,
                        );
                        input.update(cx, |field, _| field.layout = Some((line, origin)));
                    },
                )
                .w_full()
                .h(px(22.)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn composition_replaces_marked_text_after_surrogate_pair() {
        let mut edit = Edit::default();
        edit.replace(None, "🎹音", false, None);
        edit.replace(Some(2..3), "ぴあの", true, Some(1..3));
        assert_eq!(edit.utf16(&edit.selection), 3..5);
        edit.replace(None, "ピアノ", false, None);
        assert_eq!(edit.text, "🎹ピアノ");
        assert!(edit.marked.is_none());
    }
    #[test]
    fn shift_left_and_paste_keep_one_line() {
        let mut edit = Edit::default();
        edit.replace(None, "弦🎹", false, None);
        edit.step(true, true);
        edit.replace(None, "楽\n器", false, None);
        assert_eq!(edit.text, "弦楽 器");
    }
}
