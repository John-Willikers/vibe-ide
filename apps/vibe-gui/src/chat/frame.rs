//! The chat view's frame: the message list, the "working" line, the
//! banners, and the [`super::Composer`] (with this view's Stop button in
//! its action row).

use gpui::prelude::*;
use gpui::{
    Animation, AnimationExt, AnyElement, Context, ExternalPaths, FocusHandle, Focusable,
    FontWeight, Render, WeakEntity, Window, div, px, relative,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    message_scroller::MessageScroller,
    shimmer::ShimmerText,
    spinner::Spinner,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;

use super::logic;
use super::render::{claude_tint, column};
use super::{ChatView, ChatViewEvent, ToggleVoice};

impl Focusable for ChatView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ChatView {
    fn render_empty(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let loading = self.history.loading && self.log.transcript().rows().is_empty();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .px_4()
            .when(loading, |el| {
                el.child(Spinner::new()).child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Loading the conversation…"),
                )
            })
            .when(!loading, |el| {
                el.child(
                    div()
                        .size(px(44.))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(claude_tint().opacity(0.15))
                        .child(
                            Icon::new(Lucide::Sparkles)
                                .size(px(22.))
                                .text_color(claude_tint()),
                        ),
                )
                .child(
                    div()
                        .text_xl()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("What should we build?"),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .text_center()
                        .max_w(px(460.))
                        .child(
                            "Claude works in this session's worktree. Attach files or images, \
                             or hold a thought with the mic.",
                        ),
                )
            })
            .when_some(self.history.error.clone(), |el, e| {
                el.child(div().text_sm().text_color(theme.danger).child(e))
            })
            .into_any_element()
    }

    /// The session moves to the console when this turn ends: say so, and
    /// offer to switch now (stopping Claude) or to stay.
    fn render_switch_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.switch_after_turn {
            return None;
        }
        let theme = cx.theme();
        let text = if self.is_running() || self.sending {
            "Claude is still working — switching to Console when this turn ends."
        } else {
            "Switching to Console…"
        };
        Some(
            column(
                h_flex()
                    .id("chat-switch-banner")
                    .w_full()
                    .mb_2()
                    .px_3()
                    .py_1p5()
                    .gap_2()
                    .rounded_lg()
                    .bg(theme.info.opacity(0.1))
                    .border_1()
                    .border_color(theme.info.opacity(0.35))
                    .text_xs()
                    .child(Spinner::new().xsmall().color(theme.info))
                    .child(div().flex_1().min_w_0().child(text))
                    .child(
                        Button::new("switch-now")
                            .danger()
                            .outline()
                            .xsmall()
                            .label("Switch now (stops Claude)")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ChatViewEvent::SwitchNow))),
                    )
                    .child(
                        Button::new("stay-in-chat")
                            .ghost()
                            .xsmall()
                            .label("Stay in Chat")
                            .on_click(
                                cx.listener(|_, _, _, cx| cx.emit(ChatViewEvent::StayInChat)),
                            ),
                    ),
            )
            .into_any_element(),
        )
    }

    /// "Claude is working…" above the composer while a turn runs.
    fn render_working(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.is_running() {
            return None;
        }
        let theme = cx.theme();
        Some(
            column(
                h_flex()
                    .gap_2()
                    .px_1()
                    .pb_1p5()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(Spinner::new().xsmall().color(claude_tint()))
                    .child(
                        ShimmerText::new(if self.stopping {
                            "Stopping…"
                        } else {
                            "Claude is working…"
                        })
                        .id("chat-working"),
                    ),
            )
            .into_any_element(),
        )
    }

    /// The Stop button, drawn in the composer's action row (see
    /// [`super::Composer::set_trailing`]). Stop never takes Send's place
    /// under the pointer at once: it fades in a moment after a send (and
    /// only acts after a second, see `logic::StopGuard`), outlined in red.
    pub(super) fn render_stop(&self, chat: WeakEntity<ChatView>) -> Option<AnyElement> {
        let running = self.is_running();
        if !running || !self.stop_guard.visible(std::time::Instant::now()) {
            return None;
        }
        Some(
            div()
                .child(
                    Button::new("stop")
                        .danger()
                        .outline()
                        .small()
                        .rounded(px(999.))
                        .icon(Lucide::Square)
                        .label("Stop")
                        .loading(self.stopping)
                        .disabled(self.backend.is_none())
                        .tooltip("Stop Claude (Esc with an empty message)")
                        .on_click(move |_, _, cx| {
                            let _ = chat.update(cx, |this, cx| this.stop("Stop button", cx));
                        }),
                )
                .with_animation(
                    ("stop-fade-in", self.sends as usize),
                    Animation::new(std::time::Duration::from_millis(250)),
                    |el, delta| el.opacity(delta),
                )
                .into_any_element(),
        )
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.flush_remeasure(cx);
        self.ensure_composer_sub(window, cx);
        let status = self.composer_status(cx);
        self.composer.update(cx, |c, cx| c.set_status(status, cx));
        let empty = self.log.transcript().rows().is_empty();
        let list: AnyElement = if empty {
            self.render_empty(cx)
        } else {
            let this = cx.entity();
            let jump_label = if self.unseen {
                "New messages"
            } else {
                "Jump to latest"
            };
            MessageScroller::new("chat-list", self.scroller.clone(), move |ix, window, cx| {
                this.update(cx, |this, cx| this.render_list_row(ix, window, cx))
            })
            .with_list_style({
                let mut s = gpui::StyleRefinement::default();
                s.padding.left = Some(px(24.).into());
                s.padding.right = Some(px(24.).into());
                s.padding.top = Some(px(20.).into());
                s.padding.bottom = Some(px(24.).into());
                s
            })
            .with_jump_button_label(jump_label)
            .with_jump_button_renderer({
                let unseen = self.unseen;
                move |b| if unseen { b.label("New messages") } else { b }
            })
            .with_bottom_fade(cx.theme().background)
            .into_any_element()
        };
        let working = self.render_working(cx);
        let switch_banner = self.render_switch_banner(cx);
        let permission_prompts = self.render_permission_prompts(cx);
        let composer = column(self.composer.clone());
        let theme = cx.theme();
        v_flex()
            .id("chat-view")
            .key_context("ChatView")
            .track_focus(&self.focus)
            .size_full()
            .bg(theme.background)
            // The focused composer handles it first; this is for the rest
            // of the chat.
            .on_action(cx.listener(|this, _: &ToggleVoice, window, cx| {
                this.composer.update(cx, |c, cx| c.toggle_voice(window, cx))
            }))
            .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, _, cx| {
                // An Esc used here stops there (the Plan tab's focus view
                // leaves on an Esc the chat doesn't use).
                if ev.keystroke.key == "escape" {
                    if this.composer.read(cx).voice_active() {
                        this.composer.update(cx, |c, cx| c.cancel_voice(cx));
                        cx.stop_propagation();
                    } else if logic::escape_action(
                        this.is_running(),
                        !this.has_content(cx),
                        this.stop_guard.armed(std::time::Instant::now()),
                    ) == logic::EscapeAction::Interrupt
                    {
                        this.stop("Escape", cx);
                        cx.stop_propagation();
                    }
                }
            }))
            .drag_over::<ExternalPaths>(|style, _, _, cx| style.bg(cx.theme().info.opacity(0.06)))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.composer.update(cx, |c, cx| c.on_drop_paths(paths, cx))
            }))
            .child(div().flex_1().min_h_0().w_full().child(list))
            .children(working)
            .child(div().w_full().px_6().children(permission_prompts))
            .children(switch_banner)
            .child(
                div()
                    .w_full()
                    .px_6()
                    .pb_4()
                    .max_w(relative(1.))
                    .child(composer),
            )
    }
}
