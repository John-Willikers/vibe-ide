//! The chat view's frame: the message list, the "working" line, the
//! composer (attachment chips, the textarea, attach / mic / send / stop)
//! and the voice settings card.

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, ExternalPaths, FocusHandle, Focusable, FontWeight, Render, SharedString,
    Window, div, img, px, relative,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Selectable, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, Textarea},
    message_scroller::MessageScroller,
    shimmer::ShimmerText,
    spinner::Spinner,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;

use super::attach::Plan;
use super::logic;
use super::render::{claude_tint, column, file_chip};
use super::voice::{self, ProviderKind};
use super::voice_ui::VoiceState;
use super::{ChatView, ToggleVoice};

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
        let settings_open = self.voice.settings.is_some();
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
                            .font_family(crate::workspace::MONO)
                            .child(voice::elapsed_label(secs)),
                    )
                    .into_any_element()
            }
            VoiceState::Starting | VoiceState::Transcribing => Button::new("mic")
                .ghost()
                .small()
                .loading(true)
                .icon(Lucide::Mic)
                .tooltip(if matches!(self.voice.state, VoiceState::Starting) {
                    "Opening the microphone…"
                } else {
                    "Transcribing…"
                })
                .into_any_element(),
            VoiceState::Idle => Button::new("mic")
                .ghost()
                .small()
                .icon(Lucide::Mic)
                .tooltip("Voice input (Ctrl+Shift+Space)")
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
                    .selected(settings_open)
                    .tooltip("Voice settings")
                    .on_click(
                        cx.listener(|this, _, window, cx| this.toggle_voice_settings(window, cx)),
                    ),
            )
            .into_any_element()
    }

    fn render_voice_settings(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let p = self.voice.settings.as_ref()?;
        let theme = cx.theme();
        let label = |t: &'static str| {
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(t)
        };
        let mut providers = h_flex().gap_1().flex_wrap();
        for kind in ProviderKind::ALL {
            let unavailable = kind == ProviderKind::Local && !voice::local_available();
            providers = providers.child(
                Button::new(SharedString::from(format!("voice-kind-{}", kind.label())))
                    .xsmall()
                    .outline()
                    .label(kind.label())
                    .selected(p.kind == kind)
                    .disabled(unavailable)
                    .when(unavailable, |b| {
                        b.tooltip("Not in this build (feature local-whisper)")
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.choose_provider(kind, window, cx)
                    })),
            );
        }
        let local = p.kind == ProviderKind::Local;
        let key_set = !p.key.read(cx).value().trim().is_empty();
        let mut form = v_flex().gap_2().child(label("Provider")).child(providers);
        if local {
            form = form
                .child(label("Model file (ggml)"))
                .child(Input::new(&p.model_path).small());
        } else {
            if p.kind == ProviderKind::Custom {
                let insecure = logic::insecure_remote_http(&p.base_url.read(cx).value());
                form = form
                    .child(label("Base URL (OpenAI-compatible)"))
                    .child(Input::new(&p.base_url).small())
                    .when(insecure, |el| {
                        el.child(
                            h_flex()
                                .gap_1p5()
                                .text_xs()
                                .text_color(theme.warning)
                                .child(Icon::new(IconName::TriangleAlert).xsmall())
                                .child("Plain http to another machine: your audio and key travel unencrypted."),
                        )
                    });
            }
            form = form
                .child(label("Model"))
                .child(Input::new(&p.model).small())
                .child(label("API key environment variable (preferred)"))
                .child(Input::new(&p.key_env).small())
                .child(label("…or the API key itself"))
                .child(Input::new(&p.key).small())
                .when(key_set, |el| {
                    el.child(
                        h_flex()
                            .gap_1p5()
                            .text_xs()
                            .text_color(theme.warning)
                            .child(Icon::new(IconName::TriangleAlert).xsmall())
                            .child("Saved in plain text in gui.json; an environment variable is safer."),
                    )
                });
        }
        form = form
            .child(label("Language (blank: auto-detect)"))
            .child(Input::new(&p.language).small());
        Some(
            v_flex()
                .id("voice-settings")
                .occlude()
                .absolute()
                .bottom(px(64.))
                .left(px(8.))
                .w(px(360.))
                .p_3()
                .gap_3()
                .rounded_xl()
                .bg(theme.popover)
                .border_1()
                .border_color(theme.border)
                .shadow_lg()
                .child(
                    h_flex()
                        .justify_between()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(Icon::new(Lucide::Mic).small())
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child("Voice input"),
                                ),
                        )
                        .child(
                            Button::new("voice-settings-close")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.voice.settings = None;
                                    cx.notify();
                                })),
                        ),
                )
                .child(form)
                .child(
                    h_flex().justify_end().gap_2().child(
                        Button::new("voice-settings-save")
                            .primary()
                            .small()
                            .label("Save")
                            .on_click(cx.listener(|this, _, _, cx| this.save_voice_settings(cx))),
                    ),
                )
                .into_any_element(),
        )
    }

    fn render_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let input = self.ensure_input(window, cx);
        let weak = cx.entity().downgrade();
        let connected = self.backend.is_some();
        let has_content = self.has_content(cx);
        let buttons =
            logic::composer_buttons(self.is_running(), has_content, connected, self.sending);
        let attachments = self.render_attachments(cx);
        let mic = self.render_mic(cx);
        let settings = self.render_voice_settings(cx);
        let theme = cx.theme();
        let textarea = Textarea::new(&input)
            .appearance(false)
            .disabled(!connected)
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
            .when(buttons.stop, |el| {
                el.child(
                    Button::new("stop")
                        .small()
                        .rounded(px(999.))
                        .icon(Lucide::Square)
                        .label("Stop")
                        .loading(self.stopping)
                        .disabled(!connected)
                        .tooltip("Stop Claude (Esc)")
                        .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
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
            "Enter to send · Shift+Enter for a new line · Ctrl+Shift+J for the console".into()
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
                .child(
                    div()
                        .text_center()
                        .text_xs()
                        .text_color(if connected {
                            theme.muted_foreground.opacity(0.8)
                        } else {
                            theme.warning
                        })
                        .child(hint),
                )
                .children(settings),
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
                if ev.keystroke.key == "escape" {
                    if this.voice.settings.take().is_some() {
                        cx.notify();
                    } else if matches!(this.voice.state, VoiceState::Recording { .. }) {
                        this.cancel_voice(cx);
                    } else if this.is_running() {
                        this.stop(cx);
                    }
                }
            }))
            .drag_over::<ExternalPaths>(|style, _, _, cx| style.bg(cx.theme().info.opacity(0.06)))
            .on_drop(
                cx.listener(|this, paths: &ExternalPaths, _, cx| this.on_drop_paths(paths, cx)),
            )
            .child(div().flex_1().min_h_0().w_full().child(list))
            .children(working)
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
