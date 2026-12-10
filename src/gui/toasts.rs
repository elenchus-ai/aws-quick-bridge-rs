//! 右上角通知队列，以及收拢和展开时的叠放布局。

mod text;

use super::BridgeApp;
use super::components::Theme;
use super::motion::{self, MultiSpringState, SpringConfig};
use gpui::{
    AnyElement, Context, MouseExitEvent, Pixels, SharedString, Transformation, Window, canvas, div,
    prelude::*, px, radians,
};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::time::{Duration, Instant};
use text::ToastTextState;

const TOAST_LIFETIME: Duration = Duration::from_secs(3);
const MAX_TOASTS: usize = 12;
const STACK_BACK_LAYERS: usize = 2;
const STACK_OFFSET: f32 = 7.0;
const STACK_INSET: f32 = 5.0;
const REFLOW_STAGGER: Duration = Duration::from_millis(32);
const MAX_REFLOW_DELAY: Duration = Duration::from_millis(160);
const REFLOW_SPRING: SpringConfig = SpringConfig {
    stiffness: 560.0,
    damping: 32.0,
};
const EXPANDED_GAP: Pixels = px(9.0);
const SHADOW_PADDING: Pixels = px(12.0);
const HORIZONTAL_PADDING: Pixels = px(10.0);
const VERTICAL_PADDING: Pixels = px(10.0);
const CARD_BORDER: Pixels = px(1.0);
const CONTENT_GAP: Pixels = px(7.0);
const ICON_SIZE: Pixels = px(16.0);
const CLOSE_SIZE: f32 = 28.0;
const CLOSE_INSET: f32 = 4.0;
const CLOSE_SPACE: Pixels = px(CLOSE_INSET + CLOSE_SIZE);
const TOGGLE_HEIGHT: Pixels = px(20.0);
const MAX_CARD_HEIGHT: Pixels = px(212.0);
const MIN_CARD_HEIGHT: Pixels = px(49.0);

pub(super) fn gateway_start_failure(port: u16, error: &anyhow::Error) -> (String, String) {
    if error.downcast_ref::<io::Error>().map(io::Error::kind) == Some(io::ErrorKind::AddrInUse) {
        return (
            format!("端口 {port} 已占用"),
            "在设置中更换端口后重试".into(),
        );
    }
    ("网关启动失败".into(), error.to_string())
}

#[derive(Clone)]
struct Toast {
    id: u64,
    title: SharedString,
    content: Option<SharedString>,
    is_error: bool,
    shown_at: Instant,
    closing: Option<Instant>,
    expanded: bool,
}

#[derive(Clone, Default)]
pub(super) struct ToastQueue {
    items: VecDeque<Toast>,
    next_id: u64,
    hovered_at: Option<Instant>,
}

impl ToastQueue {
    pub(super) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(super) fn push(
        &mut self,
        title: String,
        content: Option<String>,
        is_error: bool,
        now: Instant,
    ) {
        self.next_id = self.next_id.wrapping_add(1);
        self.items.push_front(Toast {
            id: self.next_id,
            title: title.into(),
            content: content
                .filter(|content| !content.trim().is_empty())
                .map(Into::into),
            is_error,
            shown_at: now,
            closing: None,
            expanded: false,
        });
        self.items.truncate(MAX_TOASTS);
    }

    fn set_hovered(&mut self, hovered: bool, now: Instant) -> bool {
        match (hovered && !self.is_empty(), self.hovered_at) {
            (true, None) => self.hovered_at = Some(now),
            (false, Some(at)) => {
                self.hovered_at = None;
                for toast in &mut self.items {
                    // 悬停期间到达的通知只暂停它实际存在的时间。
                    toast.shown_at += now.saturating_duration_since(at.max(toast.shown_at));
                }
            }
            _ => return false,
        }
        true
    }

    fn dismiss(&mut self, id: u64, now: Instant) -> bool {
        let Some(toast) = self.items.iter_mut().find(|toast| toast.id == id) else {
            return false;
        };
        if toast.closing.is_some() {
            return false;
        }
        toast.closing = Some(now);
        true
    }

    fn toggle_expanded(&mut self, id: u64, now: Instant) -> bool {
        let Some(toast) = self.items.iter_mut().find(|toast| toast.id == id) else {
            return false;
        };
        if toast.closing.is_some() {
            return false;
        }
        toast.expanded = !toast.expanded;
        if !toast.expanded {
            toast.shown_at = now;
        }
        true
    }

    pub(super) fn advance(&mut self, now: Instant) -> bool {
        let count = self.items.len();
        self.items.retain(|toast| {
            toast
                .closing
                .is_none_or(|at| now.saturating_duration_since(at) < motion::EXIT_DURATION)
        });
        let mut changed = self.items.len() != count;
        if self.is_empty() {
            self.hovered_at = None;
        } else if self.hovered_at.is_none() {
            for toast in &mut self.items {
                if !toast.expanded
                    && toast.closing.is_none()
                    && now.saturating_duration_since(toast.shown_at) >= TOAST_LIFETIME
                {
                    toast.closing = Some(now);
                    changed = true;
                }
            }
        }
        changed
    }
}

#[derive(Clone, Copy)]
struct ToastLayout {
    text_height: Pixels,
    has_toggle: bool,
    text_clipped: bool,
}

impl ToastLayout {
    fn new(full_text_height: Pixels, expanded: bool) -> Self {
        let preview_height = text::LINE_HEIGHT * 3.0;
        let limit = if expanded {
            MAX_CARD_HEIGHT - TOGGLE_HEIGHT - (VERTICAL_PADDING + CARD_BORDER) * 2.0
        } else {
            preview_height
        };
        Self {
            text_height: full_text_height.min(limit),
            has_toggle: full_text_height > preview_height,
            text_clipped: full_text_height > limit,
        }
    }

    fn card_height(self) -> Pixels {
        let toggle_height = if self.has_toggle {
            TOGGLE_HEIGHT
        } else {
            px(0.0)
        };
        (self.text_height + toggle_height + (VERTICAL_PADDING + CARD_BORDER) * 2.0)
            .max(MIN_CARD_HEIGHT)
    }
}

struct ToastLayer {
    id: u64,
    closing: bool,
    height: Pixels,
    position: [f32; 3],
    content: AnyElement,
}

#[derive(Default)]
struct ToastPositions {
    slots: HashMap<u64, ToastSlot>,
}

struct ToastSlot {
    spring: MultiSpringState<3>,
    destination: [f32; 3],
    move_at: Instant,
}

impl ToastPositions {
    fn advance(
        &mut self,
        items: &[(&Toast, ToastLayout)],
        now: Instant,
        pixel_tolerance: f32,
        reduced_motion: bool,
    ) -> (Vec<[f32; 3]>, bool) {
        self.slots
            .retain(|id, _| items.iter().any(|(toast, _)| toast.id == *id));
        let front_height = items
            .iter()
            .find(|(toast, _)| toast.closing.is_none())
            .or_else(|| items.first())
            .map_or(0.0, |(_, layout)| f32::from(layout.card_height()));
        let mut expanded_y = 0.0;
        let mut stacked_y = 0.0;
        let mut next_move_at = now;
        let mut needs_frame = false;

        let positions = items
            .iter()
            .map(|&(toast, layout)| {
                let destination = [expanded_y, stacked_y, front_height];
                let slot = self.slots.entry(toast.id).or_insert_with(|| ToastSlot {
                    spring: MultiSpringState::new(destination, destination, now),
                    destination,
                    move_at: now,
                });
                let closing = toast.closing.is_some();
                if !closing {
                    let [_, previous_stacked_y, _] = slot.destination;
                    if stacked_y < previous_stacked_y {
                        // 只延后需要补位的通知，每条保留自己的位移和速度。
                        slot.move_at = next_move_at;
                        next_move_at = (next_move_at + REFLOW_STAGGER).min(now + MAX_REFLOW_DELAY);
                    } else if stacked_y > previous_stacked_y {
                        slot.move_at = now;
                    }
                    slot.destination = destination;
                    expanded_y += f32::from(layout.card_height() + EXPANDED_GAP);
                    stacked_y += STACK_OFFSET;
                }

                let waiting = !closing && !reduced_motion && now < slot.move_at;
                let target = if closing || waiting {
                    slot.spring.targets()
                } else {
                    slot.destination
                };
                let (position, moving) = slot.spring.advance_with_policy(
                    target,
                    now,
                    REFLOW_SPRING,
                    Some(pixel_tolerance),
                    reduced_motion,
                );
                needs_frame |= waiting || moving;
                position
            })
            .collect();
        (positions, needs_frame)
    }
}

impl BridgeApp {
    fn update_toasts(
        &mut self,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut ToastQueue) -> bool,
    ) {
        let mut shared = self.shared.lock();
        if update(&mut shared.toasts) {
            self.visible_state.toasts = shared.toasts.clone();
            drop(shared);
            cx.notify();
        }
    }

    fn set_toasts_hovered(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if hovered != self.visible_state.toasts.hovered_at.is_some() {
            self.update_toasts(cx, |toasts| toasts.set_hovered(hovered, Instant::now()));
        }
    }

    fn toast_content(
        t: Theme,
        toast: &Toast,
        layout: ToastLayout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = toast.id;
        let closing = toast.closing.is_some();
        let text_state = ToastTextState::for_toast(id, window, cx);
        let (icon, color) = if toast.is_error {
            ("icons/danger-circle-bold.svg", t.red_text)
        } else {
            ("icons/check-circle-bold.svg", t.green_text)
        };
        div()
            .relative()
            .size_full()
            .flex()
            .items_start()
            .gap(CONTENT_GAP)
            .pl(HORIZONTAL_PADDING)
            .pr(CLOSE_SPACE + CONTENT_GAP)
            .py(VERTICAL_PADDING)
            .child(
                div()
                    .mt((text::LINE_HEIGHT - ICON_SIZE) / 2.0)
                    .flex_shrink_0()
                    .child(Self::icon(icon, f32::from(ICON_SIZE), color)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .flex_1()
                    .min_w(px(0.0))
                    .child(text_state.render(toast, layout, t, window))
                    .when(layout.has_toggle, |body| {
                        body.child(
                            div()
                                .id(("toast-toggle", id))
                                .h(TOGGLE_HEIGHT)
                                .flex()
                                .items_center()
                                .gap(px(3.0))
                                .text_color(t.text_muted)
                                .child(text::toggle_label(
                                    if toast.expanded { "收起" } else { "展开" },
                                    window,
                                ))
                                .child(
                                    Self::raw_icon(
                                        "icons/alt-arrow-down-bold.svg",
                                        10.0,
                                        t.text_muted,
                                    )
                                    .group_hover("toast-toggle", move |style| {
                                        style.text_color(t.accent_text)
                                    })
                                    .when(
                                        toast.expanded,
                                        |icon| {
                                            icon.with_transformation(Transformation::rotate(
                                                radians(std::f32::consts::PI),
                                            ))
                                        },
                                    ),
                                )
                                .when(!closing, |button| {
                                    button
                                        .group("toast-toggle")
                                        .cursor_pointer()
                                        .focusable()
                                        .tab_stop(true)
                                        .hover(move |style| style.text_color(t.accent_text))
                                        .when(t.keyboard_focus, |button| {
                                            button.focus(|style| style.underline())
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            text_state.reset_scroll();
                                            this.update_toasts(cx, |toasts| {
                                                toasts.toggle_expanded(id, Instant::now())
                                            });
                                            cx.stop_propagation();
                                        }))
                                }),
                        )
                    }),
            )
            .child(
                div()
                    .id(("toast-dismiss", id))
                    .absolute()
                    .top(px(CLOSE_INSET))
                    .right(px(CLOSE_INSET))
                    .size(px(CLOSE_SIZE))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(6.0))
                    .text_size(px(20.0))
                    .line_height(px(23.0))
                    .text_color(t.text_muted)
                    .child("×")
                    .when(!closing, |button| {
                        button
                            .cursor_pointer()
                            .focusable()
                            .tab_stop(true)
                            .hover(move |style| style.bg(t.bg_hover).text_color(t.text_primary))
                            .focus(move |style| style.bg(t.bg_hover))
                            .tooltip(Self::text_tooltip(t, "关闭通知"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.update_toasts(cx, |toasts| toasts.dismiss(id, Instant::now()));
                                cx.stop_propagation();
                            }))
                    }),
            )
            .into_any_element()
    }

    pub(super) fn render_toasts(
        t: Theme,
        toasts: &ToastQueue,
        top: Pixels,
        compact: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let now = motion::frame_time(window);
        let target = if compact {
            [200.0, 16.0]
        } else {
            [208.0, 26.0]
        };
        let ([width, right], resizing) =
            window.with_global_id("toast-width".into(), |id, window| {
                let tolerance = 0.5 / window.scale_factor();
                window.with_element_state(id, |state: Option<MultiSpringState<2>>, _| {
                    let mut state =
                        state.unwrap_or_else(|| MultiSpringState::new(target, target, now));
                    (
                        state.advance_with_policy(
                            target,
                            now,
                            SpringConfig::SMOOTH,
                            Some(tolerance),
                            motion::is_reduced_motion(),
                        ),
                        state,
                    )
                })
            });
        if resizing {
            motion::request_frame(window);
        }
        let (width, right) = (px(width), px(right));
        let text_width = width
            - (CARD_BORDER + CONTENT_GAP) * 2.0
            - HORIZONTAL_PADDING
            - ICON_SIZE
            - CLOSE_SPACE;
        let available_height = (window.viewport_size().height - top).max(px(0.0));
        let items: Vec<_> = toasts
            .items
            .iter()
            .map(|toast| {
                let height = text::measure_height(toast, t, text_width, window);
                (toast, ToastLayout::new(height, toast.expanded))
            })
            .collect();
        let (positions, moving) = window.with_global_id("toast-positions".into(), |id, window| {
            let pixel_tolerance = 0.5 / window.scale_factor();
            window.with_element_state(id, |state: Option<ToastPositions>, _| {
                let mut state = state.unwrap_or_default();
                let frame =
                    state.advance(&items, now, pixel_tolerance, motion::is_reduced_motion());
                (frame, state)
            })
        });
        if moving {
            motion::request_frame(window);
        }
        let layers: Vec<_> = items
            .into_iter()
            .zip(positions)
            .map(|((toast, layout), position)| ToastLayer {
                id: toast.id,
                closing: toast.closing.is_some(),
                height: layout.card_height(),
                position,
                content: Self::toast_content(t, toast, layout, window, cx),
            })
            .collect();
        let hovered = toasts.hovered_at.is_some();
        let reading = toasts
            .items
            .iter()
            .any(|toast| toast.expanded && toast.closing.is_none());
        let expanded = (hovered || reading) && layers.len() > 1;
        let hover_area = div()
            .id("toast-hover-area")
            .absolute()
            .inset_0()
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                this.set_toasts_hovered(*hovered, cx);
            }))
            .on_mouse_move(cx.listener(|this, _, _, cx| this.set_toasts_hovered(true, cx)));

        div()
            .id("toast-stack")
            .absolute()
            .top(top - SHADOW_PADDING)
            .right(right - SHADOW_PADDING)
            .w(width + SHADOW_PADDING * 2.0)
            .when(hovered, |stack| {
                let exit = cx.listener(|this, _: &MouseExitEvent, _, cx| {
                    this.set_toasts_hovered(false, cx);
                });
                stack.child(
                    canvas(
                        |_, _, _| (),
                        move |_, (), window, _| {
                            window.on_mouse_event(
                                move |event: &MouseExitEvent, phase, window, cx| {
                                    if phase.bubble() {
                                        exit(event, window, cx);
                                    }
                                },
                            );
                        },
                    )
                    .absolute()
                    .size(px(0.0)),
                )
            })
            .child(motion::spring_value(
                "toast-stack-expansion",
                if expanded { 1.0 } else { 0.0 },
                SpringConfig::SNAPPY,
                move |progress| {
                    let progress = progress.clamp(0.0, 1.0);
                    let stacked = 1.0 - progress;
                    let mut content_height = px(0.0);
                    let cards: Vec<_> = layers
                        .into_iter()
                        .rev()
                        .map(|layer| {
                            let [expanded_y, stacked_y, front_height] = layer.position;
                            let rank = stacked_y / STACK_OFFSET;
                            let depth = rank.clamp(0.0, STACK_BACK_LAYERS as f32);
                            let inset = SHADOW_PADDING + px(STACK_INSET * depth * stacked);
                            let y = px(STACK_OFFSET * depth * stacked + expanded_y * progress)
                                .max(-SHADOW_PADDING / 2.0);
                            let card_height = (px(front_height) * stacked
                                + layer.height * progress)
                                .min(MAX_CARD_HEIGHT);
                            let card_alpha =
                                1.0 - (rank - STACK_BACK_LAYERS as f32).clamp(0.0, 1.0) * stacked;
                            let body_alpha = 1.0 - rank.clamp(0.0, 1.0) * stacked;
                            content_height = content_height.max(y + card_height);
                            let card = div()
                                .absolute()
                                .top(SHADOW_PADDING + y)
                                .left(inset)
                                .right(inset)
                                .h(card_height)
                                .child(
                                    Self::card(t)
                                        .p(px(0.0))
                                        .size_full()
                                        .overflow_hidden()
                                        .shadow_sm()
                                        .opacity(card_alpha)
                                        .when(card_alpha > 0.0, |card| {
                                            card.block_mouse_except_scroll()
                                        })
                                        .when(body_alpha > 0.0, |card| {
                                            card.child(
                                                div()
                                                    .size_full()
                                                    .opacity(body_alpha)
                                                    .child(layer.content),
                                            )
                                        }),
                                );
                            motion::slide_fade_from_right(("toast", layer.id), layer.closing, card)
                        })
                        .collect();
                    let content_height = content_height + SHADOW_PADDING * 2.0;
                    let height = content_height.min(available_height);
                    div()
                        .relative()
                        .h(height)
                        .w_full()
                        .child(
                            div()
                                .id("toast-scroll")
                                .size_full()
                                .when(content_height > height, |scroll| scroll.overflow_y_scroll())
                                .child(div().relative().h(content_height).w_full().children(cards)),
                        )
                        // 悬浮命中在卡片上方，通知拦截点击时仍能展开整个堆栈。
                        .child(hover_area)
                },
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occupied_gateway_port_has_a_localized_title_and_recovery_step() {
        let error = anyhow::Error::new(io::Error::new(io::ErrorKind::AddrInUse, "bind error"))
            .context("listener failed");
        let (title, detail) = gateway_start_failure(18765, &error);
        assert_eq!(title, "端口 18765 已占用");
        assert_eq!(detail, "在设置中更换端口后重试");

        let other = anyhow::anyhow!("listener unavailable");
        let (title, detail) = gateway_start_failure(18765, &other);
        assert_eq!(title, "网关启动失败");
        assert_eq!(detail, "listener unavailable");
    }

    #[test]
    fn queued_toasts_keep_the_latest_first_and_bound_bursts() {
        let now = Instant::now();
        let mut toasts = ToastQueue::default();
        for index in 0..=MAX_TOASTS {
            toasts.push(index.to_string(), None, false, now);
        }
        assert_eq!(toasts.items.len(), MAX_TOASTS);
        assert_eq!(toasts.items[0].title.as_ref(), MAX_TOASTS.to_string());
        assert_eq!(toasts.items[MAX_TOASTS - 1].title.as_ref(), "1");

        let latest = toasts.items[0].id;
        assert!(toasts.dismiss(latest, now));
        assert!(!toasts.advance(now));
        assert!(toasts.advance(now + motion::EXIT_DURATION));
        assert_eq!(toasts.items.len(), MAX_TOASTS - 1);
        assert_ne!(toasts.items[0].id, latest);
    }

    #[test]
    fn closing_a_toast_reflows_its_successors_with_individual_delays_and_bounces() {
        let now = Instant::now();
        let mut toasts = ToastQueue::default();
        for label in ["last", "next", "first", "dismissed", "above"] {
            let detail = (label == "dismissed").then(|| "More text".to_string());
            toasts.push(label.into(), detail, false, now);
        }
        let dismissed = toasts.items[1].id;
        let mut positions = ToastPositions::default();
        let mut draw = |queue: &ToastQueue, at: Instant, reduced_motion| {
            let items: Vec<_> = queue
                .items
                .iter()
                .map(|toast| {
                    let lines = if toast.content.is_some() { 2.0 } else { 1.0 };
                    (toast, ToastLayout::new(text::LINE_HEIGHT * lines, false))
                })
                .collect();
            positions.advance(&items, at, 0.25, reduced_motion)
        };
        let (initial, active) = draw(&toasts, now, false);
        assert!(!active);

        let closed_at = now + Duration::from_secs(1);
        assert!(toasts.dismiss(dismissed, closed_at));
        assert_eq!(draw(&toasts, closed_at, false), (initial.clone(), true));
        let final_y = [58.0, 116.0, 174.0];
        let mut started_at = [None; 3];
        let mut overshot = [false; 3];
        let mut settled = false;
        for frame in 1..=36 {
            let at = closed_at + Duration::from_secs_f32(frame as f32 / 60.0);
            toasts.advance(at);
            let (layout, moving) = draw(&toasts, at, false);
            assert_eq!(layout[0], initial[0]);
            if layout.len() == initial.len() {
                assert_eq!(layout[1], initial[1]);
            }
            for (index, position) in layout[layout.len() - 3..].iter().enumerate() {
                if position[0] < initial[index + 2][0] {
                    started_at[index].get_or_insert(frame);
                }
                overshot[index] |= position[0] < final_y[index] - 1.0;
                if !moving {
                    assert_eq!(position[0], final_y[index]);
                }
            }
            if !moving {
                settled = true;
                break;
            }
        }
        let [first, second, third] = started_at.map(Option::unwrap);
        assert_eq!(first, 1);
        assert!(second >= first + 2 && third >= second + 2);
        assert_eq!(overshot, [true; 3]);
        assert!(settled);

        let closed_again_at = closed_at + Duration::from_secs(1);
        assert!(toasts.dismiss(toasts.items[0].id, closed_again_at));
        let (layout, moving) = draw(&toasts, closed_again_at, true);
        assert_eq!(
            layout[1..]
                .iter()
                .map(|position| position[0])
                .collect::<Vec<_>>(),
            [0.0, 58.0, 116.0]
        );
        assert!(!moving);
    }

    #[test]
    fn hovering_preserves_each_toasts_remaining_lifetime() {
        let now = Instant::now();
        let mut toasts = ToastQueue::default();
        toasts.push("first".into(), None, false, now);
        assert!(toasts.set_hovered(true, now + Duration::from_secs(2)));
        toasts.push("second".into(), None, true, now + Duration::from_secs(4));
        assert!(!toasts.advance(now + Duration::from_secs(8)));
        assert!(toasts.set_hovered(false, now + Duration::from_secs(8)));

        assert!(!toasts.advance(now + Duration::from_millis(8999)));
        let first_expiry = now + Duration::from_secs(9);
        assert!(toasts.advance(first_expiry));
        assert!(toasts.items[1].closing.is_some());
        assert!(toasts.items[0].closing.is_none());
        assert!(toasts.advance(first_expiry + motion::EXIT_DURATION));
        assert_eq!(toasts.items.len(), 1);
        assert!(toasts.advance(now + Duration::from_secs(11)));
        assert!(toasts.items[0].closing.is_some());
    }

    #[test]
    fn long_text_has_a_three_line_preview_and_a_capped_expanded_height() {
        let three_lines = text::LINE_HEIGHT * 3.0;
        assert!(!ToastLayout::new(three_lines, false).has_toggle);

        let four_lines = text::LINE_HEIGHT * 4.0;
        let preview = ToastLayout::new(four_lines, false);
        assert!(preview.has_toggle && preview.text_clipped);
        assert_eq!(preview.text_height, three_lines);
        let expanded = ToastLayout::new(four_lines, true);
        assert!(expanded.has_toggle && !expanded.text_clipped);
        assert_eq!(expanded.text_height, four_lines);

        let long = ToastLayout::new(text::LINE_HEIGHT * 100.0, true);
        assert!(long.text_clipped);
        assert_eq!(long.card_height(), MAX_CARD_HEIGHT);
    }

    #[test]
    fn content_is_optional_for_both_success_and_error_toasts() {
        let now = Instant::now();
        let mut toasts = ToastQueue::default();
        for is_error in [false, true] {
            toasts.push("通知".into(), None, is_error, now);
            assert_eq!(toasts.items[0].title.as_ref(), "通知");
            assert!(toasts.items[0].content.is_none());
            toasts.push("通知".into(), Some("路径 /tmp/测试".into()), is_error, now);
            let toast = &toasts.items[0];
            assert_eq!(toast.title.as_ref(), "通知");
            assert_eq!(
                toast.content.as_ref().map(SharedString::as_ref),
                Some("路径 /tmp/测试")
            );
            assert_eq!(toast.is_error, is_error);
        }
    }

    #[test]
    fn expanding_one_toast_only_pauses_that_toast_and_collapse_restores_expiry() {
        let now = Instant::now();
        let mut toasts = ToastQueue::default();
        toasts.push("short".into(), None, false, now);
        toasts.push("long".into(), Some("detail".into()), false, now);
        let id = toasts.items[0].id;
        assert!(toasts.toggle_expanded(id, now));

        let collapse_at = now + TOAST_LIFETIME;
        assert!(toasts.advance(collapse_at));
        assert!(toasts.items[0].closing.is_none());
        assert_eq!(toasts.items[1].closing, Some(collapse_at));
        assert!(!toasts.toggle_expanded(toasts.items[1].id, collapse_at));
        assert!(toasts.toggle_expanded(id, collapse_at));
        assert!(toasts.advance(collapse_at + motion::EXIT_DURATION));
        assert!(toasts.items[0].closing.is_none());
        assert!(toasts.advance(collapse_at + TOAST_LIFETIME));
        assert!(toasts.items[0].closing.is_some());
    }
}
