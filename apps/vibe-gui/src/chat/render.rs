//! Drawing the conversation: one list row per [`Row`] (row 0 is the
//! "earlier messages" header), assistant messages as markdown with tool
//! cards, and sub-agent threads nested under their Task card.

use gpui::prelude::*;
use gpui::{AnyElement, Context, FontWeight, Hsla, SharedString, Window, div, img, px, relative};
use gpui_component::{
    ActiveTheme, Icon, IconName, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    clipboard::Clipboard,
    h_flex,
    shimmer::ShimmerText,
    spinner::Spinner,
    text::TextView,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;

use super::ChatView;
use super::ChatViewEvent;
use super::PageSource;
use super::logic::{self, RenderStyle, ThinkingLook};
use super::media::{self, Picture, Prepared};
use super::model::{
    AgentState, AssistantMsg, Part, Row, ToolCall, Transcript, TurnFooter, UserMsg,
};
use super::tools::{self, ToolKind};
use super::view::MediaSlot;
use crate::workspace::mono;

/// Width of the conversation column.
pub const COLUMN: f32 = 780.;
/// Result lines shown before "Show more".
const RESULT_LINES: usize = 12;
/// Nesting depth past which sub-agent threads stop indenting.
const MAX_DEPTH: usize = 4;

pub(super) fn tool_icon(kind: ToolKind) -> Icon {
    let name = match kind {
        ToolKind::Shell => Lucide::SquareTerminal,
        ToolKind::Edit => Lucide::FilePen,
        ToolKind::Read => Lucide::FileText,
        ToolKind::Search => Lucide::Search,
        ToolKind::Agent => Lucide::Bot,
        ToolKind::Web => Lucide::Globe,
        ToolKind::Todo => Lucide::ListTodo,
        ToolKind::Mcp => Lucide::Plug,
        ToolKind::Other => Lucide::Wrench,
    };
    Icon::new(name)
}

/// The centered conversation column.
pub(super) fn column(child: impl IntoElement) -> gpui::Div {
    div()
        .w_full()
        .flex()
        .justify_center()
        .child(div().w_full().max_w(px(COLUMN)).min_w_0().child(child))
}

impl ChatView {
    /// List row `ix`: 0 is the header, then the transcript's rows.
    pub(super) fn render_list_row(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if ix == 0 {
            return self.render_header_row(cx);
        }
        let row_ix = ix - 1;
        let Some(row) = self.log.transcript().rows().get(row_ix).cloned() else {
            return div().into_any_element();
        };
        let body = match row {
            Row::User(u) => self.render_user(&u, cx),
            Row::Assistant { id, continued } => self.render_assistant(&id, continued, window, cx),
            Row::Turn(f) => self.render_footer(&f, cx),
            Row::Error(e) => self.render_error(&e, cx),
            Row::Plan(entries) => {
                let theme = cx.theme();
                v_flex()
                    .gap_1()
                    .py_1()
                    .text_xs()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .text_color(theme.muted_foreground)
                            .font_weight(FontWeight::MEDIUM)
                            .child(Icon::new(Lucide::ListTodo).xsmall())
                            .child("Plan"),
                    )
                    .children(entries.into_iter().map(|e| {
                        let (mark, color) = match e.status {
                            vibe_proto::PlanStatus::Completed => ("☑", theme.success),
                            vibe_proto::PlanStatus::InProgress => ("◐", theme.warning),
                            vibe_proto::PlanStatus::Pending => ("☐", theme.muted_foreground),
                        };
                        h_flex()
                            .gap_2()
                            .pl_1()
                            .child(div().text_color(color).child(mark))
                            .child(div().min_w_0().child(e.content))
                    }))
                    .into_any_element()
            }
            Row::Status(s) => {
                let theme = cx.theme();
                h_flex()
                    .gap_2()
                    .text_xs()
                    .italic()
                    .text_color(theme.muted_foreground)
                    .child(Icon::new(IconName::Info).xsmall())
                    .child(s)
                    .into_any_element()
            }
            Row::Divider(text) => {
                let theme = cx.theme();
                let rule = || div().flex_1().h(px(1.)).bg(theme.border);
                h_flex()
                    .w_full()
                    .gap_2()
                    .py_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(rule())
                    .child(div().flex_none().max_w(relative(0.8)).child(text))
                    .child(rule())
                    .into_any_element()
            }
        };
        column(body).into_any_element()
    }

    fn render_header_row(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        if self.history.loading_older {
            return column(
                h_flex()
                    .justify_center()
                    .gap_2()
                    .py_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(Spinner::new().xsmall())
                    .child("Loading earlier messages…"),
            )
            .into_any_element();
        }
        if self.log.has_more() {
            // Scrolled to the top: fetch the page before (unless the last
            // try failed: then only on a click).
            if !self.history.older_failed {
                cx.spawn(async move |this, cx| {
                    let _ = this.update(cx, |this, cx| this.fetch_older(cx));
                })
                .detach();
            }
            return column(
                h_flex().justify_center().py_1().child(
                    Button::new("chat-older")
                        .ghost()
                        .xsmall()
                        .label("Load earlier messages")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.history.older_failed = false;
                            this.fetch_older(cx)
                        })),
                ),
            )
            .into_any_element();
        }
        div().h(px(8.)).into_any_element()
    }

    fn render_user(&mut self, u: &UserMsg, cx: &mut Context<Self>) -> AnyElement {
        let thumbs: Vec<_> = u
            .images
            .iter()
            .enumerate()
            .map(|(i, im)| self.thumb(&u.id, i, &im.data, cx))
            .collect();
        let theme = cx.theme();
        let mut col = v_flex().w_full().items_end().gap_1p5();
        if !thumbs.is_empty() {
            col = col.child(h_flex().gap_2().flex_wrap().justify_end().children(
                thumbs.into_iter().map(|t| {
                    div()
                        .size(px(112.))
                        .rounded_lg()
                        .overflow_hidden()
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.secondary)
                        .children(t.map(|t| img(t).size_full().object_fit(gpui::ObjectFit::Cover)))
                }),
            ));
        }
        if !u.files.is_empty() {
            col = col.child(
                h_flex().gap_1p5().flex_wrap().justify_end().children(
                    u.files
                        .iter()
                        .map(|(name, _)| file_chip(name, theme.secondary, theme.border, cx)),
                ),
            );
        }
        if !u.text.is_empty() {
            col = col.child(
                div()
                    .max_w(relative(0.85))
                    .px_4()
                    .py_2p5()
                    .rounded(px(18.))
                    .bg(theme.secondary)
                    .text_color(theme.foreground)
                    .line_height(relative(1.5))
                    .child(u.text.clone()),
            );
        }
        col.into_any_element()
    }

    fn render_assistant(
        &mut self,
        id: &str,
        continued: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.log.transcript();
        let Some(m) = t.message(id) else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        let header = (!continued).then(|| {
            h_flex()
                .gap_2()
                .mb_1()
                .child(
                    div()
                        .size(px(22.))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(claude_tint().opacity(0.18))
                        .child(
                            Icon::new(Lucide::Sparkles)
                                .size(px(13.))
                                .text_color(claude_tint()),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Claude"),
                )
                .when(!m.model.is_empty(), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(m.model.clone()),
                    )
                })
        });
        let has_page = m.has_page();
        let body = self.render_message_body(t, m, 0, RenderStyle::Full, window, cx);
        let actions = has_page.then(|| {
            let mid = id.to_string();
            h_flex().child(
                Button::new(SharedString::from(format!("open-page-{id}")))
                    .ghost()
                    .xsmall()
                    .icon(Lucide::FileText)
                    .label("Open as page")
                    .tooltip("Read this answer as a page (tables sort, callouts, charts)")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let md = this
                            .log
                            .transcript()
                            .message(&mid)
                            .and_then(|m| m.page_markdown());
                        if let Some(md) = md {
                            cx.emit(ChatViewEvent::OpenPage(PageSource::Markdown(md)))
                        }
                    })),
            )
        });
        v_flex()
            .w_full()
            .gap_2()
            .when(continued, |el| el.mt(px(-16.)))
            .children(header)
            .child(body)
            .children(actions)
            .into_any_element()
    }

    /// A message's parts (text, thinking, tools), plus the streaming dot;
    /// `style` Compact draws thinking inline and each tool call as a line.
    pub(super) fn render_message_body(
        &self,
        t: &Transcript,
        m: &AssistantMsg,
        depth: usize,
        style: RenderStyle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let last = m.parts.len().saturating_sub(1);
        let mut col = v_flex().w_full().min_w_0().gap_2p5();
        for (i, part) in m.parts.iter().enumerate() {
            let live = m.streaming && i == last;
            if matches!(part, Part::Thinking(t) if t.trim().is_empty()) && !live {
                // Redacted thinking (the norm): nothing to show once over.
                continue;
            }
            let compact = style == RenderStyle::Compact;
            col = col.child(match part {
                Part::Text(text) => self.render_markdown(&m.id, i, text, live, cx),
                Part::Thinking(text) if compact => {
                    self.render_thinking_inline(m, i, text, live, cx)
                }
                Part::Thinking(text) => self.render_thinking(m, i, text, live, cx),
                Part::Tool(tid) => match t.tool(tid) {
                    Some(call) if compact => self.render_tool_line(t, call, cx),
                    Some(call) => self.render_tool(t, call, depth, window, cx),
                    None => div().into_any_element(),
                },
            });
        }
        let waiting = m.streaming
            && !matches!(m.parts.last(), Some(Part::Thinking(_)))
            && !matches!(m.parts.last(), Some(Part::Tool(id)) if t.tool(id).is_some_and(ToolCall::is_running));
        if waiting {
            col = col.child(crate::badges::pulsing(
                SharedString::from(format!("caret-{}", m.id)),
                div().size(px(9.)).rounded_full().bg(claude_tint()),
            ));
        }
        if m.parts.is_empty() && !m.streaming {
            col = col.child(
                div()
                    .text_xs()
                    .italic()
                    .text_color(muted)
                    .child("(no output)"),
            );
        }
        col.into_any_element()
    }

    fn render_markdown(
        &self,
        msg: &str,
        part: usize,
        text: &str,
        live: bool,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = SharedString::from(format!("md-{msg}-{part}"));
        div()
            .w_full()
            .min_w_0()
            .line_height(relative(1.6))
            .child(
                TextView::markdown(id, text.to_string())
                    .selectable(true)
                    .stream_fade(live)
                    .on_link_click(|url, _, window, cx| {
                        if logic::link_allowed(url) {
                            cx.open_url(url);
                        } else {
                            // Never hand other schemes to the OS.
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(url.to_string()));
                            window.push_notification(
                                gpui_component::notification::Notification::warning(format!(
                                    "Not opened (only http/https links open): {url} — copied to the clipboard"
                                )),
                                cx,
                            );
                        }
                    })
                    .code_block_actions(|code, _, _| {
                        Clipboard::new("copy-code")
                            .value(code.code())
                            .tooltip("Copy")
                    }),
            )
            .into_any_element()
    }

    fn render_thinking(
        &self,
        m: &AssistantMsg,
        part: usize,
        text: &str,
        live: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        if live {
            return thinking_shimmer(m, part, cx);
        }
        let has_text = !text.trim().is_empty();
        let key: SharedString = format!("think:{}:{part}", m.id).into();
        let open = self.expanded.contains(&key);
        let row = m.row;
        let toggle_key = key.clone();
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .id(key.clone())
                    .gap_1p5()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .when(has_text, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.text_color(theme.foreground))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_expanded(toggle_key.clone(), row, cx)
                            }))
                    })
                    .child(Icon::new(Lucide::Brain).small())
                    .child("Thought")
                    .when(has_text, |el| {
                        el.child(
                            Icon::new(if open {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .xsmall(),
                        )
                    }),
            )
            .when(open && has_text, |el| {
                el.child(
                    div()
                        .pl_3()
                        .ml_1p5()
                        .border_l_2()
                        .border_color(theme.border)
                        .text_sm()
                        .italic()
                        .text_color(theme.muted_foreground)
                        .child(text.to_string()),
                )
            })
            .into_any_element()
    }

    /// Compact-mode thinking: its text inline, muted and italic beside the
    /// Brain icon, live while it streams (the shimmer only until text comes).
    fn render_thinking_inline(
        &self,
        m: &AssistantMsg,
        part: usize,
        text: &str,
        live: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        match logic::compact_thinking(text, live) {
            ThinkingLook::Skip => div().into_any_element(),
            ThinkingLook::Shimmer => thinking_shimmer(m, part, cx),
            ThinkingLook::Text => h_flex()
                .w_full()
                .min_w_0()
                .items_start()
                .gap_2()
                .child(
                    div().flex_shrink_0().pt_0p5().child(
                        Icon::new(Lucide::Brain)
                            .small()
                            .text_color(theme.muted_foreground),
                    ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .pl_2p5()
                        .border_l_2()
                        .border_color(theme.border)
                        .text_sm()
                        .italic()
                        .line_height(relative(1.5))
                        .text_color(theme.muted_foreground)
                        .child(text.trim().to_string()),
                )
                .into_any_element(),
        }
    }

    /// A tool call's status icon and its tooltip.
    fn tool_status(
        &self,
        t: &Transcript,
        call: &ToolCall,
        kind: ToolKind,
        cx: &mut Context<Self>,
    ) -> (AnyElement, &'static str) {
        let theme = cx.theme();
        // A background agent's call answers at once: it runs until it says so.
        let agent_running =
            kind == ToolKind::Agent && t.agent_state(&call.id) == AgentState::Running;
        match (&call.result, call.abandoned) {
            _ if agent_running => (Spinner::new().small().into_any_element(), "Running"),
            (Some(r), _) if r.is_error => (
                Icon::new(IconName::CircleX)
                    .small()
                    .text_color(theme.danger)
                    .into_any_element(),
                "Failed",
            ),
            (Some(_), _) => (
                Icon::new(IconName::Check)
                    .small()
                    .text_color(theme.success)
                    .into_any_element(),
                "Done",
            ),
            (None, true) => (
                Icon::new(IconName::Ban)
                    .small()
                    .text_color(theme.muted_foreground)
                    .into_any_element(),
                "Stopped",
            ),
            (None, false) => (Spinner::new().small().into_any_element(), "Running"),
        }
    }

    /// Compact-mode tool call: one borderless line (icon, name, step, Haiku
    /// summary, status); clicking it shows the input and result below. A
    /// nested agent stays one line too (it opens from the Agents list).
    fn render_tool_line(
        &self,
        t: &Transcript,
        call: &ToolCall,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = self.summary(call);
        let (status, status_tip) = self.tool_status(t, call, s.kind, cx);
        let media = self.render_media(call, cx);
        let theme = cx.theme();
        let key: SharedString = format!("tool:{}", call.id).into();
        let open = self.expanded.contains(&key);
        let row = call.row;
        let label = logic::tool_line(
            &s.title,
            &s.step,
            call.summary.as_deref(),
            call.is_running(),
        );
        let tip: SharedString = if s.detail.is_empty() {
            s.title.clone().into()
        } else {
            format!("{}: {}", s.title, s.detail).into()
        };
        let toggle_key = key.clone();
        let line =
            h_flex()
                .id(key.clone())
                .w_full()
                .min_w_0()
                .h(px(26.))
                .px_1()
                .gap_2()
                .rounded_md()
                .cursor_pointer()
                .text_sm()
                .hover(|st| st.bg(theme.secondary_hover))
                .tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_expanded(toggle_key.clone(), row, cx)
                }))
                .child(tool_icon(s.kind).small().text_color(theme.muted_foreground))
                .child(
                    div()
                        .flex_shrink_0()
                        .font_weight(FontWeight::MEDIUM)
                        .child(label.name),
                )
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1p5()
                        .text_color(theme.muted_foreground)
                        .when_some(label.step, |el, step| {
                            el.child(div().min_w_0().truncate().child(step))
                        })
                        .when_some(label.summary, |el, summary| {
                            el.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(theme.muted_foreground.opacity(0.8))
                                    .child(format!("— {summary}")),
                            )
                        }),
                )
                .when_some(s.agent.clone(), |el, agent| {
                    el.child(
                        div()
                            .flex_shrink_0()
                            .px_1p5()
                            .rounded_md()
                            .text_xs()
                            .bg(theme.info.opacity(0.15))
                            .text_color(theme.info)
                            .child(agent),
                    )
                })
                .child(
                    div()
                        .id(SharedString::from(format!("tool-status-{}", call.id)))
                        .flex_shrink_0()
                        .tooltip(move |window, cx| {
                            gpui_component::tooltip::Tooltip::new(status_tip).build(window, cx)
                        })
                        .child(status),
                );
        let mut col = v_flex()
            .w_full()
            .min_w_0()
            .child(line)
            .children(media.map(|m| div().ml_6().py_1().child(m)));
        if open {
            col = col.child(
                div()
                    .ml_6()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary.opacity(0.35))
                    .child(self.render_tool_details(call, cx)),
            );
        }
        col.into_any_element()
    }

    fn render_tool(
        &self,
        t: &Transcript,
        call: &ToolCall,
        depth: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = self.summary(call);
        let (status, status_tip) = self.tool_status(t, call, s.kind, cx);
        let media = self.render_media(call, cx);
        let theme = cx.theme();
        let key: SharedString = format!("tool:{}", call.id).into();
        let open = self.expanded.contains(&key);
        let row = call.row;
        let toggle_key = key.clone();
        // The step line ("Run tests…" while it runs); the raw command or
        // path is in its tooltip and in the expanded card.
        let step: SharedString = if call.is_running() && !s.step.ends_with('…') {
            format!("{}…", s.step).into()
        } else {
            s.step.clone().into()
        };
        let tip: SharedString = if s.detail.is_empty() || s.detail == s.step {
            s.title.clone().into()
        } else {
            format!("{}: {}", s.title, s.detail).into()
        };
        let step_el = div()
            .id(SharedString::from(format!("tool-step-{}", call.id)))
            .min_w_0()
            .truncate()
            .text_sm()
            .font_weight(FontWeight::MEDIUM)
            .tooltip(move |window, cx| {
                gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
            })
            .child(step);
        let step_el: AnyElement = match s.file.clone() {
            Some(path) => step_el
                .text_color(theme.link)
                .hover(|st| st.underline())
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.stop_propagation();
                    cx.emit(ChatViewEvent::OpenDiff(path.clone()))
                }))
                .into_any_element(),
            None => step_el.into_any_element(),
        };
        let line = h_flex()
            .flex_1()
            .min_w_0()
            .gap_1p5()
            .child(step_el)
            .when_some(call.summary.clone(), |el, summary| {
                el.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(format!("— {summary}")),
                )
            });
        let header =
            h_flex()
                .id(key.clone())
                .w_full()
                .h(px(32.))
                .px_2p5()
                .gap_2()
                .cursor_pointer()
                .rounded_lg()
                .hover(|st| st.bg(theme.secondary_hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_expanded(toggle_key.clone(), row, cx)
                }))
                .child(
                    Icon::new(if open {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .xsmall()
                    .text_color(theme.muted_foreground),
                )
                .child(tool_icon(s.kind).small().text_color(theme.muted_foreground))
                .child(line)
                .when_some(s.agent.clone(), |el, agent| {
                    el.child(
                        div()
                            .flex_shrink_0()
                            .px_1p5()
                            .py_0p5()
                            .rounded_md()
                            .text_xs()
                            .bg(theme.info.opacity(0.15))
                            .text_color(theme.info)
                            .child(agent),
                    )
                })
                .child(
                    div()
                        .id(SharedString::from(format!("tool-status-{}", call.id)))
                        .flex_shrink_0()
                        .tooltip(move |window, cx| {
                            gpui_component::tooltip::Tooltip::new(status_tip).build(window, cx)
                        })
                        .child(status),
                );
        let mut card = v_flex()
            .w_full()
            .min_w_0()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.35))
            .child(header)
            .children(media.map(|m| div().px_2p5().pb_2p5().child(m)));
        if open {
            card = card.child(self.render_tool_details(call, cx));
        }
        if !call.children.is_empty() {
            card = card.child(self.render_sub_thread(t, call, depth, window, cx));
        }
        card.into_any_element()
    }

    /// What the call read or returned, shown inline: pictures, PDF
    /// pages, HTML cards. `None` when there's nothing to show.
    fn render_media(&self, call: &ToolCall, cx: &mut Context<Self>) -> Option<AnyElement> {
        let result = call.result.as_ref()?;
        let shown: Vec<_> = result
            .media
            .iter()
            .enumerate()
            .filter(|(_, m)| media::kind(&m.media_type).is_some())
            .collect();
        if shown.is_empty() {
            return None;
        }
        let slots: Vec<_> = shown
            .iter()
            .map(|(ix, m)| (*m, self.media_slot(&call.id, *ix, m, call.row, cx)))
            .collect();
        let name = |m: &vibe_proto::ToolMedia| -> String {
            if m.name.is_empty() {
                "Tool result".into()
            } else {
                m.name.clone()
            }
        };
        // A click on any picture opens all of this result's pictures.
        let all: Vec<Picture> = slots
            .iter()
            .flat_map(|(_, s)| match s {
                MediaSlot::Ready(p, _) => match &**p {
                    Prepared::Picture(p) => vec![p.clone()],
                    Prepared::Pdf { pages, .. } => pages.clone(),
                    Prepared::Html { .. } => vec![],
                },
                _ => vec![],
            })
            .collect();
        let title = name(shown[0].1);
        let theme = cx.theme().clone();
        let bg = crate::html_view::theme_from(&theme).bg;
        let all = std::rc::Rc::new(all);
        let mut row = h_flex().w_full().min_w_0().flex_wrap().gap_2();
        for (i, (m, slot)) in slots.into_iter().enumerate() {
            let id = format!("media-{}-{i}", call.id);
            let picture_el = |img_: std::sync::Arc<gpui::Image>, (w, h): (f32, f32), ix: usize| {
                let all = all.clone();
                let title = title.clone();
                let bg = bg.clone();
                div()
                    .id(SharedString::from(format!("{id}-{ix}")))
                    .w(px(w))
                    .h(px(h))
                    .flex_shrink_0()
                    .rounded_md()
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary)
                    .cursor_pointer()
                    .tooltip(|window, cx| {
                        gpui_component::tooltip::Tooltip::new("Open full size").build(window, cx)
                    })
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.stop_propagation();
                        cx.emit(ChatViewEvent::OpenPage(PageSource::Html(
                            media::gallery_page(&title, &all, &bg),
                        )))
                    }))
                    .child(img(img_).size_full().object_fit(gpui::ObjectFit::Contain))
            };
            match slot {
                MediaSlot::Pending => {
                    row = row.child(
                        h_flex()
                            .w(px(160.))
                            .h(px(110.))
                            .justify_center()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.secondary)
                            .child(Spinner::new().small()),
                    );
                }
                MediaSlot::Failed(e) => {
                    row = row.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("Can't show {}: {e}", name(m))),
                    );
                }
                MediaSlot::Ready(p, images) => match &*p {
                    Prepared::Picture(pic) => {
                        if let Some(im) = images.first() {
                            row = row.child(picture_el(im.clone(), pic.fit(media::MAX_H), 0));
                        }
                    }
                    Prepared::Pdf { pages, total } => {
                        let thumbs =
                            pages
                                .iter()
                                .zip(images.iter())
                                .enumerate()
                                .map(|(ix, (pg, im))| {
                                    picture_el(im.clone(), media::page_fit(pg), ix)
                                        .into_any_element()
                                });
                        let more = total.saturating_sub(pages.len());
                        row = row.child(
                            v_flex()
                                .w_full()
                                .gap_1()
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(Icon::new(Lucide::FileText).xsmall())
                                        .child(format!(
                                            "{} · {total} page{}{}",
                                            name(m),
                                            if *total == 1 { "" } else { "s" },
                                            if more > 0 {
                                                format!(", first {} shown", pages.len())
                                            } else {
                                                String::new()
                                            }
                                        )),
                                )
                                .child(h_flex().gap_2().flex_wrap().children(thumbs)),
                        );
                    }
                    Prepared::Html { html, size } => {
                        let html = html.clone();
                        row = row.child(
                            h_flex()
                                .gap_2()
                                .px_2p5()
                                .py_1p5()
                                .rounded_md()
                                .border_1()
                                .border_color(theme.border)
                                .bg(theme.secondary)
                                .child(
                                    Icon::new(Lucide::Globe)
                                        .small()
                                        .text_color(theme.muted_foreground),
                                )
                                .child(
                                    v_flex()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::MEDIUM)
                                                .child(name(m)),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(format!(
                                                    "HTML page · {}",
                                                    crate::logic::files::size_label(*size as u64)
                                                )),
                                        ),
                                )
                                .child(
                                    Button::new(SharedString::from(format!("{id}-open")))
                                        .xsmall()
                                        .outline()
                                        .label("Open as page")
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.stop_propagation();
                                            cx.emit(ChatViewEvent::OpenPage(PageSource::Html(
                                                html.to_string(),
                                            )))
                                        })),
                                ),
                        );
                    }
                },
            }
        }
        Some(row.into_any_element())
    }

    /// The card's summary, computed once per tool call.
    fn summary(&self, call: &ToolCall) -> std::rc::Rc<tools::ToolSummary> {
        let mut cache = self.summaries.borrow_mut();
        if let Some((len, s)) = cache.get(&call.id)
            && *len == call.input_json.len()
        {
            return s.clone();
        }
        let s = std::rc::Rc::new(tools::summarize(
            &call.name,
            &call.input_json,
            &self.worktree,
        ));
        cache.insert(call.id.clone(), (call.input_json.len(), s.clone()));
        s
    }

    fn render_tool_details(&self, call: &ToolCall, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let input = tools::pretty_input(&call.name, &call.input_json);
        let is_bash = call.name == "Bash";
        let more_key: SharedString = format!("more:{}", call.id).into();
        let show_all = self.expanded.contains(&more_key);
        let row = call.row;
        let section = |label: &'static str| {
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(label)
        };
        let code_box = |text: String, color: Hsla| {
            div()
                .w_full()
                .min_w_0()
                .px_2p5()
                .py_2()
                .rounded_md()
                .bg(theme.background)
                .border_1()
                .border_color(theme.border.opacity(0.6))
                .font_family(mono())
                .text_xs()
                .text_color(color)
                .line_height(relative(1.45))
                .child(text)
        };
        let mut body = v_flex()
            .w_full()
            .px_3()
            .pb_3()
            .pt_1()
            .gap_1p5()
            .border_t_1()
            .border_color(theme.border.opacity(0.6))
            .child(section(if is_bash { "Command" } else { "Input" }))
            .child(code_box(
                if is_bash { format!("$ {input}") } else { input },
                theme.foreground,
            ));
        match &call.result {
            Some(r) => {
                let (shown, cut) = if show_all {
                    (r.text.as_str(), false)
                } else {
                    tools::truncate_lines(&r.text, RESULT_LINES)
                };
                let total = r.text.lines().count();
                let shown = if shown.is_empty() { "(empty)" } else { shown };
                body = body
                    .child(section(if r.is_error { "Error" } else { "Result" }))
                    .child(code_box(
                        shown.to_string(),
                        if r.is_error {
                            theme.danger
                        } else {
                            theme.foreground.opacity(0.85)
                        },
                    ));
                if cut || show_all {
                    let k = more_key.clone();
                    body = body.child(
                        Button::new(SharedString::from(format!("more-{}", call.id)))
                            .ghost()
                            .xsmall()
                            .label(if show_all {
                                "Show less".to_string()
                            } else {
                                format!("Show all {total} lines")
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_expanded(k.clone(), row, cx)
                            })),
                    );
                }
            }
            None if call.abandoned => {
                body = body.child(
                    div()
                        .text_xs()
                        .italic()
                        .text_color(theme.muted_foreground)
                        .child("Stopped before it finished."),
                );
            }
            None => {
                body = body.child(
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(Spinner::new().xsmall())
                        .child("Running…"),
                );
            }
        }
        body.into_any_element()
    }

    /// A Task/Agent call's sub-agent messages: collapsed to a count by
    /// default, indented when open.
    fn render_sub_thread(
        &self,
        t: &Transcript,
        call: &ToolCall,
        depth: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let key: SharedString = format!("sub:{}", call.id).into();
        let open = self.expanded.contains(&key);
        let steps = t.sub_steps(&call.id);
        let row = call.row;
        let running = t.agent_state(&call.id) == AgentState::Running;
        let k = key.clone();
        let toggle = h_flex()
            .id(key.clone())
            .px_3()
            .py_1p5()
            .gap_1p5()
            .border_t_1()
            .border_color(theme.border.opacity(0.6))
            .text_xs()
            .text_color(theme.muted_foreground)
            .cursor_pointer()
            .hover(|s| s.text_color(theme.foreground))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_expanded(k.clone(), row, cx)))
            .child(
                Icon::new(if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .xsmall(),
            )
            .child(format!(
                "{steps} step{}{}",
                if steps == 1 { "" } else { "s" },
                if running { " so far" } else { "" }
            ));
        let mut col = v_flex().w_full().child(toggle);
        if open {
            let mut thread = v_flex()
                .gap_3()
                .py_2()
                .pr_3()
                .pl_3()
                .ml_3()
                .mb_2()
                .border_l_2()
                .border_color(theme.info.opacity(0.4));
            for mid in &call.children {
                if let Some(m) = t.message(mid) {
                    thread = thread.child(self.render_message_body(
                        t,
                        m,
                        (depth + 1).min(MAX_DEPTH),
                        RenderStyle::Full,
                        window,
                        cx,
                    ));
                }
            }
            col = col.child(thread);
        }
        col.into_any_element()
    }

    fn render_footer(&self, f: &TurnFooter, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let r = &f.result;
        // The session's first turn (the whole log is loaded): its total is
        // its cost.
        let delta = f.cost_delta_micros.or(r
            .cost_usd_micros
            .filter(|_| f.first && !self.log.has_more()));
        let parts = logic::footer_parts(r, delta);
        let (icon, color) = if r.interrupted {
            (IconName::Ban, theme.warning)
        } else if r.is_error {
            (IconName::CircleX, theme.danger)
        } else {
            (IconName::CircleCheck, theme.muted_foreground)
        };
        h_flex()
            .gap_2()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(Icon::new(icon).xsmall().text_color(color))
            .child(parts.join("  ·  "))
            .when(r.interrupted, |el| {
                el.child(badge("Interrupted", theme.warning))
            })
            .when(r.is_error && !r.interrupted, |el| {
                el.child(badge(r.subtype.replace('_', " "), theme.danger))
            })
            .into_any_element()
    }

    fn render_error(&self, e: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        h_flex()
            .w_full()
            .items_start()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_lg()
            .bg(theme.danger.opacity(0.12))
            .border_1()
            .border_color(theme.danger.opacity(0.45))
            .text_sm()
            .child(
                div().pt_0p5().child(
                    Icon::new(IconName::CircleX)
                        .small()
                        .text_color(theme.danger),
                ),
            )
            .child(div().flex_1().min_w_0().child(e.to_string()))
            .into_any_element()
    }
}

/// Claude's accent (the orange of its mark).
/// The "Thinking…" shimmer of a thinking part still streaming.
fn thinking_shimmer(m: &AssistantMsg, part: usize, cx: &gpui::App) -> AnyElement {
    let theme = cx.theme();
    h_flex()
        .gap_2()
        .text_sm()
        .child(
            Icon::new(Lucide::Brain)
                .small()
                .text_color(theme.muted_foreground),
        )
        .child(
            ShimmerText::new("Thinking…").id(SharedString::from(format!("think-{}-{part}", m.id))),
        )
        .into_any_element()
}

pub(super) fn claude_tint() -> Hsla {
    gpui::hsla(15. / 360., 0.63, 0.6, 1.)
}

fn badge(text: impl Into<SharedString>, color: Hsla) -> impl IntoElement {
    div()
        .px_1p5()
        .py_0p5()
        .rounded_md()
        .text_xs()
        .bg(color.opacity(0.15))
        .text_color(color)
        .child(text.into())
}

pub(crate) fn file_chip(name: &str, bg: Hsla, border: Hsla, cx: &gpui::App) -> impl IntoElement {
    let theme = cx.theme();
    h_flex()
        .h(px(28.))
        .px_2p5()
        .gap_1p5()
        .rounded_lg()
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_xs()
        .child(
            Icon::new(IconName::File)
                .xsmall()
                .text_color(theme.muted_foreground),
        )
        .child(div().max_w(px(220.)).truncate().child(name.to_string()))
}
