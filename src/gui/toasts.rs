//! 右上角通知队列，以及收拢和展开时的叠放布局。

mod text;

use super::BridgeApp;
use super::components::Theme;
use super::motion::{self, MultiSpringState, SpringConfig};
use gpui::{
    AnyElement, Context, Hsla, MouseExitEvent, Pixels, SharedString, Transformation, Window,
    canvas, div, prelude::*, px, radians, rgb,
};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::time::{Duration, Instant};
use text::ToastTextState;

const TOAST_LIFETIME: Duration = Duration::from_secs(3);
const MAX_TOASTS: usize = 12;
const STACK_OFFSET: f32 = 4.0;
const STACK_INSET: f32 = 10.0;
const REFLOW_STAGGER: Duration = Duration::from_millis(32);
const MAX_REFLOW_DELAY: Duration = Duration::from_millis(160);
const REFLOW_SPRING: SpringConfig = SpringConfig {
    stiffness: 560.0,
    damping: 32.0,
};
const EXPANDED_GAP: Pixels = px(9.0);
const SHADOW_PADDING: Pixels = px(12.0);
const LEFT_PADDING: Pixels = px(15.0);
const RIGHT_PADDING: Pixels = px(10.0);
const VERTICAL_PADDING: Pixels = px(11.0);
const CONTENT_GAP: Pixels = px(9.0);
const ICON_SIZE: Pixels = px(16.0);
const ACTION_SIZE: Pixels = px(30.0);
const ACTION_RADIUS: Pixels = px(9.0);
const TOGGLE_WIDTH: Pixels = px(58.0);
const CARD_RADIUS: Pixels = px(13.0);
const PREVIEW_LINES: f32 = 3.0;
const MAX_CARD_HEIGHT: Pixels = px(212.0);
const MIN_CARD_HEIGHT: Pixels = px(52.0);

#[derive(Clone, Copy)]
struct ActionColors {
    bg: Hsla,
    fg: Hsla,
    hover_bg: Hsla,
    hover_fg: Hsla,
}

#[derive(Clone, Copy)]
struct ToastColors {
    layers: [Hsla; 3],
    border: Hsla,
    title: Hsla,
    body: Hsla,
    highlight: Hsla,
    toggle: ActionColors,
    dismiss: ActionColors,
}

impl ToastColors {
    fn for_theme(theme: Theme) -> Self {
        let light = Theme::light();
        let blend = |day, night| motion::lerp_hsla(day, rgb(night).into(), theme.darkness);
        let face = blend(light.bg_card, 0x303030);
        // 操作按钮和卡片的底色不同，切换主题时分别保证文字对比度。
        let action = |day_bg, day_fg, [bg, fg, hover_bg, hover_fg]: [u32; 4]| {
            let bg = blend(day_bg, bg);
            let hover_bg = blend(motion::lerp_hsla(day_bg, day_fg, 0.08), hover_bg);
            let hover_fg = blend(
                motion::lerp_hsla(day_fg, light.text_primary, 0.25),
                hover_fg,
            );
            ActionColors {
                bg,
                fg: Theme::readable_text(blend(day_fg, fg), bg),
                hover_bg,
                hover_fg: Theme::readable_text(hover_fg, hover_bg),
            }
        };
        Self {
            layers: [
                face,
                blend(rgb(0xcfcfd2).into(), 0x595959),
                // 主卡阴影也会压暗中间层，底层再深一些以保留可见的明暗差。
                blend(rgb(0xa9a9ae).into(), 0x424242),
            ],
            border: light.border_subtle.opacity(1.0 - theme.darkness),
            title: Theme::readable_text(blend(light.text_primary, 0xfafafa), face),
            body: Theme::readable_text(blend(light.text_muted, 0xbebebe), face),
            highlight: theme.accent.opacity(0.30),
            toggle: action(
                light.blue_soft,
                light.blue_text,
                [0xfafafa, 0x222222, 0xe3e3e3, 0x000000],
            ),
            dismiss: action(
                light.red_soft,
                light.red_text,
                [0x352525, 0xff7066, 0x502e2a, 0xff9b91],
            ),
        }
    }
}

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
    text_width: Pixels,
    text_height: Pixels,
    has_toggle: bool,
    text_clipped: bool,
}

impl ToastLayout {
    fn new(
        width: Pixels,
        is_error: bool,
        expanded: bool,
        measure: impl Fn(Pixels) -> Pixels,
    ) -> Self {
        let mut text_width = width - LEFT_PADDING - RIGHT_PADDING - CONTENT_GAP - ACTION_SIZE;
        if is_error {
            text_width -= ICON_SIZE + CONTENT_GAP;
        }
        let preview_height = text::LINE_HEIGHT * PREVIEW_LINES;
        let mut full_text_height = measure(text_width);
        let has_toggle = full_text_height > preview_height;
        // 先按没有展开按钮的宽度判断是否溢出，再按实际的文字列宽换行。
        if has_toggle {
            text_width -= TOGGLE_WIDTH + CONTENT_GAP;
            full_text_height = measure(text_width);
        }
        let limit = if expanded {
            MAX_CARD_HEIGHT - VERTICAL_PADDING * 2.0
        } else {
            preview_height
        };
        Self {
            text_width,
            text_height: full_text_height.min(limit),
            has_toggle,
            text_clipped: full_text_height > limit,
        }
    }

    fn card_height(self) -> Pixels {
        (self.text_height + VERTICAL_PADDING * 2.0).max(MIN_CARD_HEIGHT)
    }
}

struct ToastLayer {
    id: u64,
    closing: bool,
    height: Pixels,
    position: [f32; 3],
    content: AnyElement,
}

struct ToastFrame {
    inset: Pixels,
    top: Pixels,
    height: Pixels,
    background: Hsla,
    opacity: f32,
    body_opacity: f32,
}

impl ToastFrame {
    fn new(
        [expanded_y, stacked_y, front_height]: [f32; 3],
        height: Pixels,
        progress: f32,
        [face, middle, back]: [Hsla; 3],
    ) -> Self {
        let stacked = 1.0 - progress;
        let rank = (stacked_y / STACK_OFFSET).max(0.0);
        let depth = rank.min(2.0) * stacked;
        // 背卡使用不透明的灰阶，避免底下的页面文字和阴影透过薄边。
        let resting_color =
            motion::lerp_hsla(motion::lerp_hsla(face, middle, rank), back, rank - 1.0);
        Self {
            inset: px(STACK_INSET * depth),
            top: px(STACK_OFFSET * depth + expanded_y * progress).max(-SHADOW_PADDING / 2.0),
            height: (px(front_height) * stacked + height * progress).min(MAX_CARD_HEIGHT),
            background: motion::lerp_hsla(resting_color, face, progress),
            opacity: 1.0 - (rank - 2.0).clamp(0.0, 1.0) * stacked,
            body_opacity: 1.0 - rank.min(1.0) * stacked,
        }
    }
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
        colors: ToastColors,
        toast: &Toast,
        layout: ToastLayout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = toast.id;
        let closing = toast.closing.is_some();
        let text_state = ToastTextState::for_toast(id, window, cx);
        let close = colors.dismiss;
        let dismiss = div()
            .id(("toast-dismiss", id))
            .size(ACTION_SIZE)
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(ACTION_RADIUS)
            .bg(close.bg)
            .text_color(close.fg)
            .child(text::action_label("×", px(21.0), window))
            .when(!closing, |button| {
                button
                    .cursor_pointer()
                    .focusable()
                    .tab_stop(true)
                    .hover(move |style| style.bg(close.hover_bg).text_color(close.hover_fg))
                    .when(t.keyboard_focus, |button| {
                        button.focus(move |style| {
                            style
                                .bg(close.hover_bg)
                                .text_color(close.hover_fg)
                                .underline()
                        })
                    })
                    .tooltip(Self::text_tooltip(t, "关闭通知"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.update_toasts(cx, |toasts| toasts.dismiss(id, Instant::now()));
                        cx.stop_propagation();
                    }))
            });

        let text = div()
            .w(layout.text_width)
            .flex_shrink_0()
            .child(text_state.render(toast, layout, colors, window));
        let actions = div()
            .flex()
            .flex_shrink_0()
            .gap(CONTENT_GAP)
            .when(layout.has_toggle, |actions| {
                let toggle = colors.toggle;
                let arrow = Self::raw_icon("icons/alt-arrow-down-bold.svg", 12.0, toggle.fg)
                    .group_hover("toast-toggle", move |style| {
                        style.text_color(toggle.hover_fg)
                    })
                    .when(toast.expanded, |icon| {
                        icon.with_transformation(Transformation::rotate(radians(
                            std::f32::consts::PI,
                        )))
                    });
                let label = if toast.expanded { "收起" } else { "展开" };
                // 展开长消息后操作区留在预览时的位置，方便原地收起。
                actions
                    .mt((text::LINE_HEIGHT * PREVIEW_LINES - ACTION_SIZE) / 2.0)
                    .child(
                        div()
                            .id(("toast-toggle", id))
                            .w(TOGGLE_WIDTH)
                            .h(ACTION_SIZE)
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(px(3.0))
                            .rounded(ACTION_RADIUS)
                            .bg(toggle.bg)
                            .text_color(toggle.fg)
                            .child(text::action_label(label, px(12.0), window))
                            .child(arrow)
                            .when(!closing, |button| {
                                button
                                    .group("toast-toggle")
                                    .cursor_pointer()
                                    .focusable()
                                    .tab_stop(true)
                                    .hover(move |style| {
                                        style.bg(toggle.hover_bg).text_color(toggle.hover_fg)
                                    })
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
            })
            .child(dismiss);

        div()
            .size_full()
            .flex()
            .items_center()
            .when(layout.has_toggle, |row| row.items_start())
            .gap(CONTENT_GAP)
            .pl(LEFT_PADDING)
            .pr(RIGHT_PADDING)
            .py(VERTICAL_PADDING)
            .when(toast.is_error, |row| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .when(layout.has_toggle, |icon| {
                            icon.mt((text::LINE_HEIGHT - ICON_SIZE) / 2.0)
                        })
                        .child(Self::icon(
                            "icons/danger-circle-bold.svg",
                            f32::from(ICON_SIZE),
                            close.fg,
                        )),
                )
            })
            .child(text)
            .child(actions)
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
        let colors = ToastColors::for_theme(t);
        let target = if compact {
            [296.0, 16.0]
        } else {
            [320.0, 26.0]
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
        let available_height = (window.viewport_size().height - top).max(px(0.0));
        let items: Vec<_> = toasts
            .items
            .iter()
            .map(|toast| {
                let layout = ToastLayout::new(width, toast.is_error, toast.expanded, |width| {
                    text::measure_height(toast, colors, width, window)
                });
                (toast, layout)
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
                content: Self::toast_content(t, colors, toast, layout, window, cx),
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
                    let mut content_height = px(0.0);
                    let cards: Vec<_> = layers
                        .into_iter()
                        .rev()
                        .map(|layer| {
                            let frame = ToastFrame::new(
                                layer.position,
                                layer.height,
                                progress,
                                colors.layers,
                            );
                            let inset = SHADOW_PADDING + frame.inset;
                            content_height = content_height.max(frame.top + frame.height);
                            let card = div()
                                .absolute()
                                .top(SHADOW_PADDING + frame.top)
                                .left(inset)
                                .right(inset)
                                .h(frame.height)
                                .child(
                                    div()
                                        .size_full()
                                        .rounded(CARD_RADIUS)
                                        .bg(frame.background)
                                        .overflow_hidden()
                                        .opacity(frame.opacity)
                                        .when(frame.opacity > 0.0, |card| {
                                            card.block_mouse_except_scroll()
                                        })
                                        .when(frame.body_opacity > 0.0, |card| {
                                            // 描边独立于文字布局，浅深切换时保持换行和命中区域不变。
                                            card.shadow_sm()
                                                .when(colors.border.a > 0.0, |card| {
                                                    card.child(
                                                        div()
                                                            .absolute()
                                                            .inset_0()
                                                            .rounded(CARD_RADIUS)
                                                            .border_1()
                                                            .border_color(
                                                                colors
                                                                    .border
                                                                    .opacity(frame.body_opacity),
                                                            ),
                                                    )
                                                })
                                                .child(
                                                    div()
                                                        .w(width)
                                                        .h(layer.height)
                                                        .opacity(frame.body_opacity)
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
                                .when(content_height > height, |scroll| {
                                    scroll
                                        .overflow_y_scroll()
                                        .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                                })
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
    fn light_toasts_follow_the_card_and_action_colors_and_keep_the_dark_palette() {
        let theme = Theme::light();
        let light = ToastColors::for_theme(theme);
        let [face, middle, back] = light.layers;
        assert_eq!(face, theme.bg_card);
        assert_eq!(light.border, theme.border_subtle);
        assert!(middle.l < face.l);
        assert!(middle.l - back.l > 0.10);
        assert_eq!(light.title, theme.text_primary);
        assert_eq!(light.body, theme.text_muted);
        assert_eq!(
            (light.toggle.bg, light.toggle.fg),
            (theme.blue_soft, theme.blue_text)
        );
        assert_eq!(
            (light.dismiss.bg, light.dismiss.fg),
            (theme.red_soft, theme.red_text)
        );
        for action in [light.toggle, light.dismiss] {
            assert!(action.hover_fg.l < action.fg.l);
            assert!(action.hover_bg.l < action.bg.l);
        }

        let dark = ToastColors::for_theme(Theme::dark());
        assert_eq!(
            dark.layers,
            [0x303030, 0x595959, 0x424242].map(|c| rgb(c).into())
        );
        assert_eq!(dark.border.a, 0.0);
        assert_eq!(dark.title, Hsla::from(rgb(0xfafafa)));
        assert_eq!(dark.body, Hsla::from(rgb(0xbebebe)));
    }

    #[test]
    fn collapsed_stack_shows_only_two_solid_tapered_edges_behind_the_front() {
        for theme in [Theme::light(), Theme::dark()] {
            let palette = ToastColors::for_theme(theme).layers;
            let frame = |rank: f32, progress| {
                ToastFrame::new(
                    [rank * 85.0, rank * STACK_OFFSET, 52.0],
                    px(76.0),
                    progress,
                    palette,
                )
            };
            for (index, color) in palette.into_iter().enumerate() {
                let rank = index as f32;
                let layer = frame(rank, 0.0);
                assert_eq!(layer.inset, px(10.0 * rank));
                assert_eq!(layer.top, px(4.0 * rank));
                assert_eq!(layer.height, px(52.0));
                assert_eq!(layer.background, color);
                assert_eq!(layer.opacity, 1.0);
                assert_eq!(layer.body_opacity, f32::from(index == 0));
            }
            assert_eq!(frame(3.0, 0.0).opacity, 0.0);
            let moving = frame(2.0, 0.5);
            assert_eq!(moving.inset, px(10.0));
            assert_eq!(moving.top, px(89.0));
            assert_eq!(moving.height, px(64.0));
            assert_eq!(moving.body_opacity, 0.5);
            assert_eq!(
                moving.background,
                motion::lerp_hsla(palette[2], palette[0], 0.5)
            );
            for rank in 1..=3 {
                let expanded = frame(rank as f32, 1.0);
                assert_eq!(expanded.inset, px(0.0));
                assert_eq!(expanded.top, px(85.0 * rank as f32));
                assert_eq!(expanded.height, px(76.0));
                assert_eq!(expanded.background, palette[0]);
                assert_eq!(expanded.opacity, 1.0);
                assert_eq!(expanded.body_opacity, 1.0);
            }
        }
    }

    #[test]
    fn message_column_reserves_only_visible_actions_and_rewraps_with_the_toggle() {
        for width in [px(296.0), px(320.0)] {
            for error in [false, true] {
                let full_width = width - px(if error { 89.0 } else { 64.0 });
                let short = ToastLayout::new(width, error, false, |_| text::LINE_HEIGHT);
                assert_eq!(short.text_width, full_width);
                assert_eq!(short.card_height(), px(52.0));
                assert!(!short.has_toggle);
                let long = ToastLayout::new(width, error, true, |column| {
                    text::LINE_HEIGHT * if column == full_width { 4.0 } else { 6.0 }
                });
                assert!(long.has_toggle);
                assert_eq!(long.text_width, full_width - px(67.0));
                assert_eq!(long.text_height, text::LINE_HEIGHT * 6.0);
            }
        }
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
                    let layout = ToastLayout::new(px(320.0), toast.is_error, false, |_| {
                        text::LINE_HEIGHT * lines
                    });
                    (toast, layout)
                })
                .collect();
            positions.advance(&items, at, 0.25, reduced_motion)
        };
        let (initial, active) = draw(&toasts, now, false);
        assert!(!active);

        let closed_at = now + Duration::from_secs(1);
        assert!(toasts.dismiss(dismissed, closed_at));
        assert_eq!(draw(&toasts, closed_at, false), (initial.clone(), true));
        let step = f32::from(MIN_CARD_HEIGHT + EXPANDED_GAP);
        let final_y = [step, step * 2.0, step * 3.0];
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
            [0.0, step, step * 2.0]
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
        let layout = |height, expanded| ToastLayout::new(px(320.0), false, expanded, |_| height);
        let three_lines = text::LINE_HEIGHT * 3.0;
        assert!(!layout(three_lines, false).has_toggle);

        let four_lines = text::LINE_HEIGHT * 4.0;
        let preview = layout(four_lines, false);
        assert!(preview.has_toggle && preview.text_clipped);
        assert_eq!(preview.text_height, three_lines);
        let expanded = layout(four_lines, true);
        assert!(expanded.has_toggle && !expanded.text_clipped);
        assert_eq!(expanded.text_height, four_lines);

        let long = layout(text::LINE_HEIGHT * 100.0, true);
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
