//! The chat view's frame: the message list, the "working" line, the
//! composer (attachment chips, the textarea, attach / mic / send / stop).

use gpui::prelude::*;
use gpui::{
    Animation, AnimationExt, AnyElement, Context, ExternalPaths, FocusHandle, Focusable,
    FontWeight, Render, SharedString, Window, div, img, px, relative,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::Textarea,
    message_scroller::MessageScroller,
    shimmer::ShimmerText,
    spinner::Spinner,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;

use super::attach::Plan;
use super::logic;
use super::render::{claude_tint, column, file_chip};
use super::voice;
use super::voice_ui::VoiceState;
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

    fn render_attachments(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.attachments.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let mut row = h_flex()
            .id("chat-attachments")
            .gap_2()
            .flex_wrap()
            .px_3()
            .pt_3();
        for a in &self.attachments {
            let id = a.id;
            let remove = div()
                .id(("attach-remove", id as usize))
                .absolute()
                .top(px(-6.))
                .right(px(-6.))
                .size(px(18.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(theme.foreground.opacity(0.85))
                .text_color(theme.background)
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| this.remove_attachment(id, cx)))
                .child(Icon::new(IconName::Close).size(px(11.)));
            let note = match a.plan {
                Plan::Upload { image: true } => Some("sent as a file (over 5 MB)"),
                _ => None,
            };
            let chip: AnyElement = match a.is_image {
                true => div()
                    .id(("attach-thumb", id as usize))
                    .relative()
                    .size(px(64.))
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .child(
                        div().size_full().rounded_lg().overflow_hidden().children(
                            a.thumb
                                .clone()
                                .map(|t| img(t).size_full().object_fit(gpui::ObjectFit::Cover)),
                        ),
                    )
                    .when_some(note, |el, n| {
                        el.tooltip(move |window, cx| {
                            gpui_component::tooltip::Tooltip::new(n).build(window, cx)
                        })
                    })
                    .child(remove)
                    .into_any_element(),
                false => div()
                    .relative()
                    .child(file_chip(&a.name, theme.background, theme.border, cx))
                    .child(remove)
                    .into_any_element(),
            };
            row = row.child(chip);
        }
        Some(row.into_any_element())
    }

    fn render_mic(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let mic: AnyElement = match &self.voice.state {
            VoiceState::Recording { .. } => {
                let bars = voice::meter_bars(self.voice.level(), 5);
                let secs = self.voice.elapsed().map_or(0, |d| d.as_secs());
                h_flex()
                    .id("mic")
                    .h(px(30.))
                    .px_2p5()
                    .gap_2()
                    .rounded_full()
                    .cursor_pointer()
                    .bg(theme.danger.opacity(0.16))
                    .border_1()
                    .border_color(theme.danger.opacity(0.5))
                    .text_color(theme.danger)
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_voice(window, cx)))
                    .tooltip(|window, cx| {
                        gpui_component::tooltip::Tooltip::new("Stop and transcribe")
                            .build(window, cx)
                    })
                    .child(div().size(px(8.)).rounded_sm().bg(theme.danger))
                    .child(h_flex().h(px(16.)).gap(px(2.)).items_center().children(
                        bars.into_iter().map(|b| {
                            div()
                                .w(px(3.))
                                .h(px(16. * b))
                                .rounded_full()
                                .bg(theme.danger)
                        }),
                    ))
                    .child(
                        div()
                            .text_xs()
                            .font_family(crate::workspace::mono())
                            .child(voice::elapsed_label(secs)),
                    )
                    .into_any_element()
            }
            state if state.busy() => Button::new("mic")
                .ghost()
                .small()
                .loading(true)
                .icon(Lucide::Mic)
                .tooltip(match state {
                    VoiceState::Starting { .. } => "Opening the microphone\u{2026}",
                    VoiceState::Stopping { .. } => "Finishing the recording\u{2026}",
                    VoiceState::Downloading { .. } => "Downloading the speech model\u{2026}",
                    _ => "Transcribing\u{2026} (Esc cancels)",
                })
                .into_any_element(),
            _ => Button::new("mic")
                .ghost()
                .small()
                .icon(Lucide::Mic)
                .tooltip(format!(
                    "Voice input{}",
                    crate::commands::hint(crate::logic::keymap::Command::ToggleVoice, cx)
                ))
                .on_click(cx.listener(|this, _, window, cx| this.toggle_voice(window, cx)))
                .into_any_element(),
        };
        h_flex()
            .gap_0()
            .child(mic)
            .child(
                Button::new("mic-settings")
                    .ghost()
                    .xsmall()
                    .icon(IconName::ChevronUp)
                    .tooltip("Voice settings")
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(crate::commands::VoiceSettings), cx)
                    }),
            )
            .into_any_element()
    }

    fn render_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.flush_ghost_clear(window, cx);
        let input = self.ensure_input(window, cx);
        let weak = cx.entity().downgrade();
        let connected = self.backend.is_some();
        let has_content = self.has_content(cx);
        let buttons =
            logic::composer_buttons(self.is_running(), has_content, connected, self.sending);
        let stop_visible = buttons.stop && self.stop_guard.visible(std::time::Instant::now());
        let attachments = self.render_attachments(cx);
        let mic = self.render_mic(cx);
        let voice_prompt = self.render_voice_prompt(cx);
        let theme = cx.theme();
        let textarea = Textarea::new(&input)
            .appearance(false)
            .disabled(!connected)
            // Live dictation writes here meanwhile.
            .readonly(self.voice.state.live_active())
            .on_paste(move |item, _, cx| {
                weak.update(cx, |this, cx| this.on_paste(item, cx))
                    .unwrap_or(false)
            });
        let actions = h_flex()
            .w_full()
            .px_2()
            .pb_2()
            .gap_1()
            .child(
                Button::new("attach")
                    .ghost()
                    .small()
                    .icon(Lucide::Paperclip)
                    .tooltip("Attach files")
                    .disabled(!connected)
                    .on_click(cx.listener(|this, _, _, cx| this.pick_files(cx))),
            )
            .child(mic)
            .child(div().flex_1())
            // Stop never takes Send's place under the pointer at once: it
            // fades in a moment after a send (and only acts after a
            // second, see `logic::StopGuard`), outlined in red.
            .when(stop_visible, |el| {
                el.child(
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
                                .disabled(!connected)
                                .tooltip("Stop Claude (Esc with an empty message)")
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.stop("Stop button", cx)),
                                ),
                        )
                        .with_animation(
                            ("stop-fade-in", self.sends as usize),
                            Animation::new(std::time::Duration::from_millis(250)),
                            |el, delta| el.opacity(delta),
                        ),
                )
            })
            .when(buttons.send, |el| {
                el.child(
                    Button::new("send")
                        .primary()
                        .small()
                        .rounded(px(999.))
                        .icon(IconName::ArrowUp)
                        .loading(self.sending)
                        .disabled(!buttons.send_enabled)
                        .tooltip(if buttons.stop {
                            "Queue this message for after the current turn"
                        } else {
                            "Send (Enter)"
                        })
                        .on_click(cx.listener(|this, _, window, cx| this.send(window, cx))),
                )
            });
        let hint: SharedString = if !connected {
            "Not connected to vibed: messages can't be sent until it's back.".into()
        } else {
            match crate::commands::chord_label(crate::logic::keymap::Command::ToggleChatView, cx)
                .filter(|_| self.has_console)
            {
                Some(k) => {
                    format!("Enter to send · Shift+Enter for a new line · {k} for the console")
                        .into()
                }
                None => "Enter to send · Shift+Enter for a new line".into(),
            }
        };
        column(
            v_flex()
                .relative()
                .w_full()
                .gap_1p5()
                .child(
                    v_flex()
                        .w_full()
                        .rounded(px(20.))
                        .bg(theme.secondary)
                        .border_1()
                        .border_color(theme.border)
                        .when(!connected, |el| el.opacity(0.7))
                        .children(attachments)
                        .child(div().px_2().pt_1p5().child(textarea))
                        .child(actions),
                )
                .child(voice_prompt.unwrap_or_else(|| {
                    div()
                        .text_center()
                        .text_xs()
                        .text_color(if connected {
                            theme.muted_foreground.opacity(0.8)
                        } else {
                            theme.warning
                        })
                        .child(hint)
                        .into_any_element()
                })),
        )
        .into_any_element()
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.drawn_at = std::time::Instant::now();
        self.flush_remeasure(cx);
        let input = self.ensure_input(window, cx);
        if std::mem::take(&mut self.focus_pending) {
            input.update(cx, |i, cx| i.focus(window, cx));
        }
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
        let composer = self.render_composer(window, cx);
        let theme = cx.theme();
        v_flex()
            .id("chat-view")
            .key_context("ChatView")
            .track_focus(&self.focus)
            .size_full()
            .bg(theme.background)
            .on_action(
                cx.listener(|this, _: &ToggleVoice, window, cx| this.toggle_voice(window, cx)),
            )
            .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, _, cx| {
                // An Esc used here stops there (the Plan tab's focus view
                // leaves on an Esc the chat doesn't use).
                if ev.keystroke.key == "escape" {
                    if matches!(this.voice.state, VoiceState::Recording { .. })
                        || this.voice.state.busy()
                    {
                        this.cancel_voice(cx);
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
            .on_drop(
                cx.listener(|this, paths: &ExternalPaths, _, cx| this.on_drop_paths(paths, cx)),
            )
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
