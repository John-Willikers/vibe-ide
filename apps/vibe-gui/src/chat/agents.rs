//! The session's Agents tab: every sub-agent the chat launched, running
//! ones first, and any one's thread full-height, followed live (mainly to
//! catch one stuck in a loop).
//!
//! The data is the chat's own transcript ([`Transcript::agents`]); the
//! drawing lives on [`ChatView`] so a thread reuses the chat's message
//! renderer (tool cards, expansions). [`AgentsView`] is the center-pane
//! entity around it: it redraws when the chat changes and once a second
//! while an agent runs (the elapsed times tick).

use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Entity, FontWeight, Hsla, ScrollHandle, SharedString, Subscription, Task,
    Window, div, px, relative,
};
use gpui_component::{
    ActiveTheme, Icon, IconName, Selectable, Sizable,
    button::{Button, ButtonGroup, ButtonVariants},
    h_flex,
    spinner::Spinner,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::AgentRef;

use super::ChatView;
use super::logic;
use super::model::{AgentRow, AgentState};
use super::render::column;

/// Pixels from the bottom that still count as "at the bottom" (the thread
/// keeps following the agent).
const FOLLOW_SLACK: f32 = 48.;
/// Prompt lines shown before "Show the whole prompt".
const PROMPT_LINES: usize = 6;

/// What the Agents tab shows ([`ChatView`] keeps it across tab switches).
#[derive(Default)]
pub(super) struct AgentsState {
    /// The agent whose thread is open (its `tool_use_id`), else the list.
    pub open: Option<String>,
    pub list_scroll: ScrollHandle,
    pub thread_scroll: ScrollHandle,
    /// Jump to the thread's end at the next draw (just opened).
    pub jump: bool,
    /// How a thread draws: Compact ("Conversation", the default) or Full
    /// (the chat's tool cards).
    pub style: logic::RenderStyle,
}

/// The Agents tab in the center pane, around a session's [`ChatView`].
pub struct AgentsView {
    chat: Entity<ChatView>,
    _sub: Subscription,
    _tick: Task<()>,
}

impl AgentsView {
    pub fn new(chat: Entity<ChatView>, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&chat, |_, _, cx| cx.notify());
        let tick = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let alive = this.update(cx, |this, cx| {
                    if this.chat.read(cx).running_agents() > 0 {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        });
        Self {
            chat,
            _sub: sub,
            _tick: tick,
        }
    }

    pub fn session_id<'a>(&self, cx: &'a gpui::App) -> &'a str {
        self.chat.read(cx).session_id()
    }
}

impl Render for AgentsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.chat.update(cx, |c, cx| c.render_agents(window, cx))
    }
}

/// Unix ms now (agents' start times are the daemon's).
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The badge's agent: Claude's id when known (the same color as in file
/// badges), else the call's.
fn badge_agent(row: &AgentRow) -> AgentRef {
    AgentRef {
        id: if row.agent_id.is_empty() {
            row.tool_use_id.clone()
        } else {
            row.agent_id.clone()
        },
        kind: row.kind.clone(),
    }
}

/// `(icon, color, label)` for a state.
fn state_look(state: AgentState, cx: &gpui::App) -> (Option<IconName>, Hsla, &'static str) {
    let theme = cx.theme();
    match state {
        AgentState::Running => (None, theme.info, "Running"),
        AgentState::Done => (Some(IconName::Check), theme.success, "Done"),
        AgentState::Failed => (Some(IconName::CircleX), theme.danger, "Failed"),
        AgentState::Stopped => (Some(IconName::Ban), theme.muted_foreground, "Stopped"),
    }
}

fn state_icon(state: AgentState, cx: &gpui::App) -> AnyElement {
    match state_look(state, cx) {
        (Some(icon), color, _) => Icon::new(icon).small().text_color(color).into_any_element(),
        (None, _, _) => Spinner::new().small().into_any_element(),
    }
}

impl ChatView {
    /// Sub-agents running now.
    pub fn running_agents(&self) -> usize {
        self.log.transcript().running_agents()
    }

    /// `(running, total)` sub-agents, or `None` before the first one.
    pub fn agent_counts(&self) -> Option<(usize, usize)> {
        let t = self.log.transcript();
        t.has_agents()
            .then(|| (t.running_agents(), t.agents().len()))
    }

    pub(super) fn render_agents(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rows = self.log.transcript().agents();
        let open = self
            .agents
            .open
            .as_ref()
            .and_then(|id| rows.iter().find(|r| &r.tool_use_id == id))
            .cloned();
        let body = match open {
            Some(row) => self.render_agent_thread(&row, window, cx),
            None => self.render_agent_list(&rows, cx),
        };
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .child(body)
            .into_any_element()
    }

    fn open_agent(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        self.agents.jump = id.is_some();
        self.agents.open = id;
        cx.notify();
    }

    fn render_agent_list(&self, rows: &[AgentRow], cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let now = now_ms();
        let running = rows
            .iter()
            .filter(|r| r.state == AgentState::Running)
            .count();
        let header = h_flex()
            .gap_2()
            .pb_2()
            .child(
                Icon::new(Lucide::Bot)
                    .small()
                    .text_color(theme.muted_foreground),
            )
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Sub-agents"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(logic::agents_tab_tip(running, rows.len())),
            );
        let mut list = v_flex().w_full().gap_1().child(header);
        if rows.is_empty() {
            list = list.child(
                div()
                    .py_6()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("No sub-agents yet. They appear here as Claude launches them."),
            );
        }
        let mut finished_header = false;
        for (ix, row) in rows.iter().enumerate() {
            if row.state != AgentState::Running && !finished_header {
                finished_header = true;
                if running > 0 {
                    list = list.child(
                        div()
                            .pt_3()
                            .pb_1()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child("Finished"),
                    );
                }
            }
            list = list.child(self.render_agent_row(ix, row, now, cx));
        }
        div()
            .id("agents-list")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.agents.list_scroll)
            .px_6()
            .py_5()
            .child(column(list))
            .into_any_element()
    }

    fn render_agent_row(
        &self,
        ix: usize,
        row: &AgentRow,
        now: u64,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (_, _, state_label) = state_look(row.state, cx);
        let elapsed = logic::agent_elapsed_ms(row, now).map(logic::elapsed_label);
        let meta = [
            Some(format!(
                "{} step{}",
                row.steps,
                if row.steps == 1 { "" } else { "s" }
            )),
            elapsed,
            row.background.then(|| "background".to_string()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        let id = row.tool_use_id.clone();
        let kind = if row.kind.is_empty() {
            "agent".to_string()
        } else {
            row.kind.clone()
        };
        let description = if row.description.is_empty() {
            "(no description)".to_string()
        } else {
            row.description.clone()
        };
        h_flex()
            .id(("agent-row", ix))
            .w_full()
            .min_w_0()
            .items_start()
            .gap_2p5()
            .px_3()
            .py_2p5()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.35))
            .cursor_pointer()
            .hover(|s| s.bg(theme.secondary_hover))
            .on_click(cx.listener(move |this, _, _, cx| this.open_agent(Some(id.clone()), cx)))
            .child(div().pt_0p5().child(crate::badges::agent_badge(
                ("agent-badge", ix),
                &badge_agent(row),
                false,
            )))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_1p5()
                            .text_sm()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(kind),
                            )
                            .child(div().flex_1().min_w_0().truncate().child(description)),
                    )
                    .when_some(row.activity.clone(), |el, a| {
                        el.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(a),
                        )
                    }),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_2()
                    .pt_0p5()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(meta)
                    .child(
                        div()
                            .id(("agent-state", ix))
                            .tooltip(move |window, cx| {
                                gpui_component::tooltip::Tooltip::new(state_label).build(window, cx)
                            })
                            .child(state_icon(row.state, cx)),
                    ),
            )
            .into_any_element()
    }

    fn render_agent_thread(
        &mut self,
        row: &AgentRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let running = row.state == AgentState::Running;
        // Follow the agent while it runs, unless the user scrolled up.
        let h = &self.agents.thread_scroll;
        let (offset, max) = (h.offset().y, h.max_offset().y);
        let at_bottom = max <= px(0.) || -offset >= max - px(FOLLOW_SLACK);
        if std::mem::take(&mut self.agents.jump) || (running && at_bottom) {
            h.scroll_to_bottom();
        }
        let theme = cx.theme();
        let (_, color, state_label) = state_look(row.state, cx);
        let elapsed = logic::agent_elapsed_ms(row, now_ms()).map(logic::elapsed_label);
        let bar = h_flex()
            .flex_shrink_0()
            .w_full()
            .h(px(40.))
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                Button::new("agents-back")
                    .ghost()
                    .xsmall()
                    .icon(IconName::ArrowLeft)
                    .label("All agents")
                    .on_click(cx.listener(|this, _, _, cx| this.open_agent(None, cx))),
            )
            .child(crate::badges::agent_badge(
                "agent-thread-badge",
                &badge_agent(row),
                false,
            ))
            .child(
                div()
                    .flex_shrink_0()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(if row.kind.is_empty() {
                        "agent".to_string()
                    } else {
                        row.kind.clone()
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .child(row.description.clone()),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_1p5()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .when_some(elapsed, |el, e| el.child(e))
                    .child(state_icon(row.state, cx))
                    .child(div().text_color(color).child(state_label)),
            )
            .child(self.render_style_toggle(cx));
        let style = self.agents.style;
        let t = self.log.transcript();
        let mut thread = v_flex().w_full().min_w_0().gap_3();
        if let Some(a) = t.sub_agent(&row.tool_use_id)
            && !a.prompt.trim().is_empty()
        {
            thread = thread.child(self.render_agent_prompt(&row.tool_use_id, &a.prompt, cx));
        }
        if let Some(call) = t.tool(&row.tool_use_id) {
            for mid in &call.children {
                if let Some(m) = t.message(mid) {
                    thread = thread.child(self.render_message_body(t, m, 1, style, window, cx));
                }
            }
            if call.children.is_empty() {
                let theme = cx.theme();
                thread = thread.child(
                    div()
                        .text_xs()
                        .italic()
                        .text_color(theme.muted_foreground)
                        .child(if running {
                            "Waiting for its first message…"
                        } else {
                            "(no messages)"
                        }),
                );
            }
        }
        let theme = cx.theme();
        if running {
            thread = thread.child(
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(Spinner::new().xsmall())
                    .child(row.activity.clone().unwrap_or_else(|| "Working…".into())),
            );
        } else if let Some(summary) = row.activity.clone() {
            thread = thread.child(
                v_flex()
                    .gap_1()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(color.opacity(0.45))
                    .bg(color.opacity(0.08))
                    .text_sm()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child("Handed back"),
                    )
                    .child(div().line_height(relative(1.5)).child(summary)),
            );
        }
        v_flex()
            .size_full()
            .child(bar)
            .child(
                div()
                    .id(SharedString::from(format!(
                        "agent-thread-{}",
                        row.tool_use_id
                    )))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.agents.thread_scroll)
                    .px_6()
                    .py_5()
                    .child(column(thread)),
            )
            .into_any_element()
    }

    /// Conversation (text, thinking, one line per tool) | Full (tool cards).
    fn render_style_toggle(&self, cx: &mut Context<Self>) -> AnyElement {
        let compact = self.agents.style == logic::RenderStyle::Compact;
        ButtonGroup::new("agent-thread-style")
            .outline()
            .xsmall()
            .flex_shrink_0()
            .child(
                Button::new("agent-thread-conversation")
                    .label("Conversation")
                    .tooltip("What the agent says and thinks, one line per tool")
                    .selected(compact),
            )
            .child(
                Button::new("agent-thread-full")
                    .label("Full")
                    .tooltip("Every tool call as a card, as in the chat")
                    .selected(!compact),
            )
            .on_click(cx.listener(|this, clicks: &Vec<usize>, _, cx| {
                this.agents.style = if clicks.contains(&1) {
                    logic::RenderStyle::Full
                } else {
                    logic::RenderStyle::Compact
                };
                cx.notify();
            }))
            .into_any_element()
    }

    /// The prompt the agent was given, cut to a few lines until opened.
    fn render_agent_prompt(&self, id: &str, prompt: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let key: SharedString = format!("agent-prompt:{id}").into();
        let show_all = self.expanded.contains(&key);
        let (shown, cut) = if show_all {
            (prompt, false)
        } else {
            super::tools::truncate_lines(prompt, PROMPT_LINES)
        };
        let row = self.log.transcript().tool(id).map_or(0, |c| c.row);
        v_flex()
            .gap_1()
            .px_3()
            .py_2()
            .rounded_lg()
            .bg(theme.secondary)
            .text_sm()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child("Prompt"),
            )
            .child(div().line_height(relative(1.5)).child(shown.to_string()))
            .when(cut || show_all, |el| {
                el.child(
                    Button::new(SharedString::from(format!("agent-prompt-more-{id}")))
                        .ghost()
                        .xsmall()
                        .label(if show_all {
                            "Show less"
                        } else {
                            "Show the whole prompt"
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_expanded(key.clone(), row, cx)
                        })),
                )
            })
            .into_any_element()
    }
}
