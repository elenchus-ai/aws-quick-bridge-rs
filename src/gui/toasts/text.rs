use super::{Theme, Toast, ToastLayout};
use crate::gui::ui_font;
use gpui::{
    App, Bounds, ClipboardItem, CursorStyle, FocusHandle, Font, FontWeight, Hsla, IntoElement,
    MouseButton, Pixels, Point, ScrollHandle, SharedString, StyledText, TextLayout, TextRun,
    Window, canvas, div, fill, linear_color_stop, linear_gradient, point, prelude::*, px, size,
};
use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;

pub(super) const LINE_HEIGHT: Pixels = px(17.0);
const TITLE_FONT_SIZE: Pixels = px(12.5);
const CONTENT_FONT_SIZE: Pixels = px(11.5);
const TOGGLE_FONT_SIZE: Pixels = px(9.5);
const FADE_HEIGHT: Pixels = px(14.0);

pub(super) fn toggle_label(label: &'static str, window: &Window) -> impl IntoElement {
    let mut run = window.text_style().to_run(label.len());
    run.font = ui_font();
    let width = window
        .text_system()
        .layout_line(label, TOGGLE_FONT_SIZE, std::slice::from_ref(&run), None)
        .width
        .ceil();
    canvas(
        |_, _, _| (),
        move |bounds, (), window, cx| {
            // GPUI resolves the button's hover style after text layout.
            let style = window.text_style();
            run.color = style.color;
            run.underline = style.underline;
            let line =
                window
                    .text_system()
                    .shape_line(label.into(), TOGGLE_FONT_SIZE, &[run], None);
            let _ = line.paint(bounds.origin, bounds.size.height, window, cx);
        },
    )
    .w(width)
    .h(LINE_HEIGHT)
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Selection {
    anchor: usize,
    caret: usize,
    dragging: bool,
}

impl Selection {
    fn range(self) -> Range<usize> {
        self.anchor.min(self.caret)..self.anchor.max(self.caret)
    }
}

#[derive(Clone)]
pub(super) struct ToastTextState {
    focus: FocusHandle,
    scroll: ScrollHandle,
    selection: Rc<Cell<Selection>>,
}

impl ToastTextState {
    pub(super) fn for_toast(id: u64, window: &mut Window, cx: &App) -> Self {
        window.with_global_id(("toast-text-state", id).into(), |id, window| {
            window.with_element_state(id, |state: Option<Self>, _| {
                let state = state.unwrap_or_else(|| Self {
                    focus: cx.focus_handle().tab_stop(true),
                    scroll: ScrollHandle::new(),
                    selection: Rc::default(),
                });
                (state.clone(), state)
            })
        })
    }

    pub(super) fn reset_scroll(&self) {
        self.scroll.set_offset(Point::default());
    }

    fn update_selection(&self, window: &mut Window, update: impl FnOnce(&mut Selection)) {
        let previous = self.selection.get();
        let mut selection = previous;
        update(&mut selection);
        if selection != previous {
            self.selection.set(selection);
            window.refresh();
        }
    }

    pub(super) fn render(
        &self,
        toast: &Toast,
        layout: ToastLayout,
        theme: Theme,
        window: &Window,
    ) -> impl IntoElement {
        let selection = if self.focus.is_focused(window) {
            self.selection.get().range()
        } else {
            0..0
        };
        let highlight = theme.accent.opacity(0.30);
        let mut paragraphs = div().w_full().flex().flex_col().flex_shrink_0();
        let mut hit_layouts = Vec::with_capacity(2);
        for section in text_sections(toast, theme) {
            let text = StyledText::new(section.text.clone())
                .with_runs(section.runs(&selection, highlight));
            hit_layouts.push((section.offset, section.text.clone(), text.layout().clone()));
            paragraphs = paragraphs.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .text_size(section.font_size)
                    .child(text),
            );
        }
        let scrollable = toast.expanded && layout.text_clipped;
        let viewport = div()
            .id(("toast-text", toast.id))
            .w_full()
            .h(layout.text_height)
            .flex()
            .flex_col()
            .overflow_hidden()
            .line_height(LINE_HEIGHT)
            .whitespace_normal()
            .child(paragraphs)
            .when(scrollable, |viewport| {
                viewport
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            })
            .when(toast.closing.is_none(), |viewport| {
                let anchor = self.clone();
                let move_caret = self.clone();
                let end_drag = self.clone();
                let release_outside = self.clone();
                let clear = self.clone();
                let keyboard = self.clone();
                let index_at = move |position: Point<Pixels>| {
                    let (offset, text, layout) = hit_layouts
                        .iter()
                        .rev()
                        .find(|(_, _, layout)| position.y >= layout.bounds().top())
                        .unwrap_or(&hit_layouts[0]);
                    *offset + text_index(text, layout, position)
                };
                let drag_index_at = index_at.clone();
                let copy_toast = toast.clone();
                let text_len =
                    toast.title.len() + toast.content.as_ref().map_or(0, |text| 1 + text.len());
                viewport
                    .cursor(CursorStyle::IBeam)
                    .track_focus(&self.focus)
                    .on_mouse_down(MouseButton::Left, move |event, window, _| {
                        window.focus(&anchor.focus);
                        window.prevent_default();
                        let index = index_at(event.position);
                        anchor.update_selection(window, |selection| {
                            if !event.modifiers.shift {
                                selection.anchor = index;
                            }
                            selection.caret = index;
                            selection.dragging = true;
                        });
                    })
                    .on_mouse_move(move |event, window, _| {
                        if move_caret.selection.get().dragging && event.dragging() {
                            let index = drag_index_at(event.position);
                            move_caret
                                .update_selection(window, |selection| selection.caret = index);
                        }
                    })
                    .on_mouse_up(MouseButton::Left, move |_, window, _| {
                        end_drag.update_selection(window, |selection| selection.dragging = false);
                    })
                    .on_mouse_up_out(MouseButton::Left, move |_, window, _| {
                        release_outside
                            .update_selection(window, |selection| selection.dragging = false);
                    })
                    .on_mouse_down_out(move |_, window, _| {
                        clear.update_selection(window, |selection| {
                            *selection = Selection::default()
                        });
                    })
                    .on_key_down(move |event, window, cx| {
                        let modifiers = event.keystroke.modifiers;
                        let shortcut = if cfg!(target_os = "macos") {
                            modifiers.platform
                        } else {
                            modifiers.control
                        };
                        if !shortcut
                            || modifiers.alt
                            || modifiers.shift
                            || !keyboard.focus.is_focused(window)
                        {
                            return;
                        }
                        match event.keystroke.key.as_str() {
                            "a" => keyboard.update_selection(window, |selection| {
                                selection.anchor = 0;
                                selection.caret = text_len;
                            }),
                            "c" => {
                                let range = keyboard.selection.get().range();
                                if !range.is_empty() {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        selected_text(&copy_toast, range),
                                    ));
                                }
                            }
                            _ => return,
                        }
                        cx.stop_propagation();
                    })
            });
        div()
            .relative()
            .w_full()
            .child(viewport)
            .when(layout.text_clipped, |body| {
                body.child(edge_fades(theme, scrollable.then(|| self.scroll.clone())))
            })
    }
}

fn text_index(text: &str, layout: &TextLayout, position: Point<Pixels>) -> usize {
    let index = layout
        .index_for_position(position)
        .unwrap_or_else(|index| index);
    text.floor_char_boundary(index.min(text.len()))
}

fn section_selection(selection: &Range<usize>, offset: usize, len: usize) -> Range<usize> {
    selection.start.saturating_sub(offset).min(len)..selection.end.saturating_sub(offset).min(len)
}

fn selected_text(toast: &Toast, selection: Range<usize>) -> String {
    let title_len = toast.title.len();
    let mut text = toast.title[section_selection(&selection, 0, title_len)].to_owned();
    if let Some(content) = &toast.content {
        if selection.contains(&title_len) {
            text.push('\n');
        }
        text.push_str(&content[section_selection(&selection, title_len + 1, content.len())]);
    }
    text
}

struct TextSection<'a> {
    text: &'a SharedString,
    offset: usize,
    font_size: Pixels,
    font: Font,
    color: Hsla,
}

impl TextSection<'_> {
    fn runs(&self, selection: &Range<usize>, highlight: Hsla) -> Vec<TextRun> {
        let range = section_selection(selection, self.offset, self.text.len());
        [
            (range.start, None),
            (range.len(), Some(highlight)),
            (self.text.len() - range.end, None),
        ]
        .into_iter()
        .filter(|(len, _)| *len > 0)
        .map(|(len, background_color)| TextRun {
            len,
            font: self.font.clone(),
            color: self.color,
            background_color,
            underline: None,
            strikethrough: None,
        })
        .collect()
    }
}

fn text_sections(toast: &Toast, theme: Theme) -> impl Iterator<Item = TextSection<'_>> {
    let font = ui_font();
    let mut title_font = font.clone();
    title_font.weight = FontWeight::MEDIUM;
    let title = TextSection {
        text: &toast.title,
        offset: 0,
        font_size: TITLE_FONT_SIZE,
        font: title_font,
        color: theme.text_primary,
    };
    let content = toast.content.as_ref().map(|text| TextSection {
        text,
        offset: toast.title.len() + 1,
        font_size: CONTENT_FONT_SIZE,
        font,
        color: theme.text_muted,
    });
    std::iter::once(title).chain(content)
}

pub(super) fn measure_height(
    toast: &Toast,
    theme: Theme,
    width: Pixels,
    window: &Window,
) -> Pixels {
    text_sections(toast, theme).fold(px(0.0), |height, section| {
        height
            + window
                .text_system()
                .shape_text(
                    section.text.clone(),
                    section.font_size,
                    &section.runs(&(0..0), theme.accent),
                    Some(width),
                    None,
                )
                .map(|lines| {
                    lines.iter().fold(px(0.0), |height, line| {
                        height + line.size(LINE_HEIGHT).height
                    })
                })
                .unwrap_or(LINE_HEIGHT)
    })
}

fn edge_fades(theme: Theme, scroll: Option<ScrollHandle>) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let (above, below) = scroll.as_ref().map_or((px(0.0), FADE_HEIGHT), |scroll| {
                let offset = -scroll.offset().y;
                (offset, scroll.max_offset().height - offset)
            });
            // Paint only at edges with hidden text. The fades have no mouse hitbox.
            for (distance, top) in [(above, true), (below, false)] {
                let height = distance.min(FADE_HEIGHT).min(bounds.size.height / 2.0);
                if height > px(0.0) {
                    let y = if top {
                        bounds.top()
                    } else {
                        bounds.bottom() - height
                    };
                    window.paint_quad(fill(
                        Bounds::new(point(bounds.left(), y), size(bounds.size.width, height)),
                        linear_gradient(
                            if top { 180.0 } else { 0.0 },
                            linear_color_stop(theme.bg_card, 0.0),
                            linear_color_stop(theme.bg_card.opacity(0.0), 1.0),
                        ),
                    ));
                }
            }
        },
    )
    .absolute()
    .inset_0()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn copying_across_title_and_content_preserves_the_separator_and_unicode() {
        let mut toasts = super::super::ToastQueue::default();
        toasts.push(
            "通知🙂".into(),
            Some("路径\n/tmp".into()),
            false,
            Instant::now(),
        );
        let toast = &toasts.items[0];
        let title_end = toast.title.len();
        let content_start = title_end + 1;
        let path_end = content_start + "路径".len();

        assert_eq!(selected_text(toast, "通".len()..path_end), "知🙂\n路径");
        assert_eq!(selected_text(toast, title_end..content_start), "\n");
        assert_eq!(selected_text(toast, content_start..path_end), "路径");
    }
}
