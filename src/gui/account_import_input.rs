use crate::account_import::MAX_IMPORT_BYTES;
use gpui::{
    App, Bounds, ClipboardItem, Context, ElementInputHandler, FocusHandle, Focusable,
    HighlightStyle, KeyDownEvent, MouseButton, Pixels, Point, ScrollHandle, SharedString,
    StyledText, TextLayout, UTF16Selection, UnderlineStyle, Window, canvas, div, fill, point,
    prelude::*, px, rgb, size,
};
use std::borrow::Cow;
use std::ops::Range;

const LINE_HEIGHT: f32 = 19.0;

pub(super) struct AccountImportInput {
    text: SharedString,
    anchor: usize,
    caret: usize,
    marked: Option<Range<usize>>,
    focus: FocusHandle,
    scroll: ScrollHandle,
    layout: Option<TextLayout>,
    selecting: bool,
    reveal_caret: bool,
}

impl AccountImportInput {
    pub(super) fn new(cx: &mut Context<Self>) -> Self {
        Self {
            text: "".into(),
            anchor: 0,
            caret: 0,
            marked: None,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            layout: None,
            selecting: false,
            reveal_caret: false,
        }
    }

    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn replace_all(&mut self, text: String, cx: &mut Context<Self>) -> bool {
        self.replace(0..self.text.len(), &clipboard_text(&text), cx)
    }

    fn selection(&self) -> Range<usize> {
        self.anchor.min(self.caret)..self.anchor.max(self.caret)
    }

    fn move_caret(&mut self, offset: usize, select: bool, cx: &mut Context<Self>) {
        self.caret = offset;
        if !select {
            self.anchor = offset;
        }
        self.reveal_caret = true;
        cx.notify();
    }

    fn replace(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) -> bool {
        if (self.text.len() - range.len()).saturating_add(text.len()) > MAX_IMPORT_BYTES {
            return false;
        }
        let offset = range.start + text.len();
        let mut updated = self.text.to_string();
        updated.replace_range(range, text);
        self.text = updated.into();
        self.marked = None;
        self.layout = None;
        self.move_caret(offset, false, cx);
        true
    }

    fn index_at(&self, position: Point<Pixels>) -> Option<usize> {
        let layout = self.layout.as_ref()?;
        let index = layout
            .index_for_position(position)
            .unwrap_or_else(|index| index);
        Some(self.text.floor_char_boundary(index.min(self.text.len())))
    }

    fn previous_char(&self) -> usize {
        self.text[..self.caret]
            .char_indices()
            .next_back()
            .map_or(0, |(offset, _)| offset)
    }

    fn next_char(&self) -> usize {
        self.caret
            + self.text[self.caret..]
                .chars()
                .next()
                .map_or(0, char::len_utf8)
    }

    fn move_vertical(&mut self, lines: f32, select: bool, cx: &mut Context<Self>) {
        let Some(position) = self
            .layout
            .as_ref()
            .and_then(|layout| layout.position_for_index(self.caret))
        else {
            return;
        };
        if let Some(offset) =
            self.index_at(position + point(px(0.0), px(LINE_HEIGHT * (lines + 0.5))))
        {
            self.move_caret(offset, select, cx);
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        let shortcut = if cfg!(target_os = "macos") {
            modifiers.platform
        } else {
            modifiers.control
        };
        let selection = self.selection();
        let select = modifiers.shift;
        match event.keystroke.key.as_str() {
            "a" if shortcut => {
                self.anchor = 0;
                self.move_caret(self.text.len(), true, cx);
            }
            "v" if shortcut => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    self.replace(selection, &clipboard_text(&text), cx);
                }
            }
            key @ ("c" | "x") if shortcut => {
                if !selection.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        self.text[selection.clone()].into(),
                    ));
                    if key == "x" {
                        self.replace(selection, "", cx);
                    }
                }
            }
            "left" => {
                let offset = if !select && !selection.is_empty() {
                    selection.start
                } else {
                    self.previous_char()
                };
                self.move_caret(offset, select, cx);
            }
            "right" => {
                let offset = if !select && !selection.is_empty() {
                    selection.end
                } else {
                    self.next_char()
                };
                self.move_caret(offset, select, cx);
            }
            "up" => self.move_vertical(-1.0, select, cx),
            "down" => self.move_vertical(1.0, select, cx),
            "home" => {
                let offset = if shortcut {
                    0
                } else {
                    self.text[..self.caret]
                        .rfind('\n')
                        .map_or(0, |index| index + 1)
                };
                self.move_caret(offset, select, cx);
            }
            "end" => {
                let offset = if shortcut {
                    self.text.len()
                } else {
                    self.text[self.caret..]
                        .find('\n')
                        .map_or(self.text.len(), |index| self.caret + index)
                };
                self.move_caret(offset, select, cx);
            }
            "backspace" | "delete" => {
                let range = if !selection.is_empty() {
                    selection
                } else if event.keystroke.key == "backspace" {
                    self.previous_char()..self.caret
                } else {
                    self.caret..self.next_char()
                };
                self.replace(range, "", cx);
            }
            "enter" => {
                self.replace(selection, "\n", cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn replacement_range(&self, range: Option<Range<usize>>) -> Range<usize> {
        range
            .map(|range| utf8_range(&self.text, range))
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection())
    }
}

fn clipboard_text(text: &str) -> Cow<'_, str> {
    if text.contains("\r\n") {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

fn utf8_range(text: &str, range: Range<usize>) -> Range<usize> {
    let offset = |target| {
        let mut utf16 = 0;
        for (byte, character) in text.char_indices() {
            if utf16 >= target {
                return byte;
            }
            utf16 += character.len_utf16();
        }
        text.len()
    };
    let (start, end) = (range.start.min(range.end), range.start.max(range.end));
    offset(start)..offset(end)
}

fn utf16_range(text: &str, range: Range<usize>) -> Range<usize> {
    let start = text[..range.start].encode_utf16().count();
    start..start + text[range].encode_utf16().count()
}

impl Focusable for AccountImportInput {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl gpui::EntityInputHandler for AccountImportInput {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = utf8_range(&self.text, range);
        *adjusted_range = Some(utf16_range(&self.text, range.clone()));
        self.text.get(range).map(str::to_owned)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: utf16_range(&self.text, self.selection()),
            reversed: self.caret < self.anchor,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked
            .clone()
            .map(|range| utf16_range(&self.text, range))
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.marked = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace(self.replacement_range(range), text, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        new_selection: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.replacement_range(range);
        let start = range.start;
        if self.replace(range, text, cx) && !text.is_empty() {
            self.marked = Some(start..start + text.len());
            if let Some(selection) = new_selection {
                let selection = utf8_range(text, selection);
                self.anchor = start + selection.start;
                self.caret = start + selection.end;
            }
        }
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = utf8_range(&self.text, range);
        let layout = self.layout.as_ref()?;
        let start = layout.position_for_index(range.start)?;
        let end = layout.position_for_index(range.end)?;
        let width = if start.y == end.y {
            (end.x - start.x).abs().max(px(2.0))
        } else {
            px(2.0)
        };
        Some(Bounds::new(start, size(width, px(LINE_HEIGHT))))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let index = self.index_at(point)?;
        Some(self.text[..index].encode_utf16().count())
    }
}

impl Render for AccountImportInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus.is_focused(window);
        let (text, highlight) = if self.text.is_empty() {
            let placeholder = "在此粘贴 JSON 或 JSONL";
            (
                placeholder.into(),
                Some((
                    0..placeholder.len(),
                    HighlightStyle {
                        fade_out: Some(0.55),
                        ..Default::default()
                    },
                )),
            )
        } else {
            let range = self.selection();
            let highlight = if let Some(marked) = self.marked.clone() {
                Some((
                    marked,
                    HighlightStyle {
                        underline: Some(UnderlineStyle {
                            color: None,
                            thickness: px(1.0),
                            wavy: false,
                        }),
                        ..Default::default()
                    },
                ))
            } else if focused && !range.is_empty() {
                Some((
                    range,
                    HighlightStyle {
                        background_color: Some(gpui::rgba(0x3a86ff55).into()),
                        ..Default::default()
                    },
                ))
            } else {
                None
            };
            (self.text.clone(), highlight)
        };
        let text = StyledText::new(text).with_highlights(highlight);
        let layout = text.layout().clone();
        let entity = cx.entity();
        let focus = self.focus.clone();
        let is_caret = self.selection().is_empty();
        let caret = self.caret;
        div()
            .id("account-import-input")
            .track_focus(&self.focus)
            .tab_stop(true)
            .size_full()
            .cursor(gpui::CursorStyle::IBeam)
            .line_height(px(LINE_HEIGHT))
            .whitespace_normal()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseDownEvent, window, cx| {
                    window.focus(&this.focus);
                    window.prevent_default();
                    this.selecting = true;
                    if let Some(offset) = this.index_at(event.position) {
                        this.move_caret(offset, event.modifiers.shift, cx);
                    }
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                if this.selecting
                    && let Some(offset) = this.index_at(event.position)
                {
                    this.move_caret(offset, true, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.selecting = false),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.selecting = false),
            )
            .child(
                div()
                    .relative()
                    .w_full()
                    .min_w(px(0.0))
                    .p(px(8.0))
                    .child(text)
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |bounds, (), window, cx| {
                                window.handle_input(
                                    &focus,
                                    ElementInputHandler::new(bounds, entity.clone()),
                                    cx,
                                );
                                let position = layout.position_for_index(caret);
                                let scrolled = entity.update(cx, |this, _| {
                                    this.layout = Some(layout);
                                    if std::mem::take(&mut this.reveal_caret)
                                        && let Some(position) = position
                                    {
                                        let viewport = this.scroll.bounds();
                                        let offset = this.scroll.offset();
                                        let bottom = position.y + px(LINE_HEIGHT);
                                        let delta = if position.y < viewport.top() {
                                            viewport.top() - position.y
                                        } else if bottom > viewport.bottom() {
                                            viewport.bottom() - bottom
                                        } else {
                                            return false;
                                        };
                                        this.scroll.set_offset(point(offset.x, offset.y + delta));
                                        return true;
                                    }
                                    false
                                });
                                if scrolled {
                                    window.defer(cx, |window, _| window.refresh());
                                }
                                if focused
                                    && is_caret
                                    && let Some(position) = position
                                {
                                    window.paint_quad(fill(
                                        Bounds::new(position, size(px(1.0), px(LINE_HEIGHT))),
                                        rgb(0x629cff),
                                    ));
                                }
                            },
                        )
                        .absolute()
                        .inset_0(),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_retains_line_breaks_and_maps_native_utf16_selection() {
        let text = clipboard_text("a\r\n中🐦\r\n");
        assert_eq!(text, "a\n中🐦\n");
        let selected = utf8_range(&text, 2..5);
        assert_eq!(&text[selected.clone()], "中🐦");
        assert_eq!(utf16_range(&text, selected), 2..5);
    }
}
