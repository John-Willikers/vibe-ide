//! Header bar and the two tab rows (sessions, changed files).

use gpui::prelude::*;
use gpui::{
    Anchor, AnyElement, ClickEvent, Context, FontWeight, ScrollHandle, SharedString, WeakEntity,
    canvas, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Selectable, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    menu::{ContextMenuExt, PopupMenuItem},
    popover::Popover,
    spinner::Spinner,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ChangedFile, SessionInfo, ViewMode};

use crate::badges;
use crate::logic;
use crate::logic::files;
use crate::logic::keymap::Command;
use crate::session_view::status_dot;

use super::center::ActiveTab;
use super::{MainMode, SessionAction, Workspace, WorkspaceEvent, mono};
use crate::diff_view::{DiffTarget, tone_color};

/// The Run button's dot for `run`: green while live, red when it failed.
fn run_dot(run: &crate::run_view::RunView, cx: &gpui::App) -> Option<gpui::Hsla> {
    let (_, tone) = logic::run::status(run.run(), &logic::run::ClientPhase::Idle);
    let theme = cx.theme();
    logic::run::button_dot(run.is_live(), tone).map(|t| match t {
        logic::run::Tone::Bad => theme.danger,
        _ => theme.success,
    })
}

/// Opacity of a noise tab (lockfile, generated…) that isn't the open one.
const NOISE_OPACITY: f32 = 0.5;

impl Workspace {
    pub(super) fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        // The session's controls only while the session is shown.
        let session = self
            .selected_session()
            .filter(|_| self.mode == MainMode::Sessions);
        // No session: Run builds the project's main checkout. With one, a
        // project run still live (or shown) keeps a button of its own.
        let project_run = (self.mode == MainMode::Sessions)
            .then(|| self.render_project_run_button(session.is_some(), cx))
            .flatten();
        let (run_alone, run_beside) = if session.is_some() {
            (None, project_run)
        } else {
            (project_run, None)
        };
        h_flex()
            .flex_shrink_0()
            .h(px(44.))
            .px_3()
            .gap_3()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_3()
                    .min_w_0()
                    .child(
                        Button::new("back")
                            .ghost()
                            .small()
                            .icon(IconName::ArrowLeft)
                            .label("Projects")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(WorkspaceEvent::Back))),
                    )
                    .child(
                        Button::new("toggle-explorer")
                            .ghost()
                            .small()
                            .icon(Lucide::PanelLeft)
                            .selected(self.explorer_visible)
                            .tooltip(format!(
                                "Toggle explorer{}",
                                crate::commands::hint(Command::ToggleExplorer, cx)
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_explorer(cx))),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .min_w_0()
                            .child(
                                div()
                                    .text_color(theme.muted_foreground)
                                    .child(self.host.clone()),
                            )
                            .child(div().text_color(theme.muted_foreground).child("›"))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .truncate()
                                    .child(self.project.name.clone()),
                            )
                            .children(crate::notify::render_mute_toggle(
                                "workspace-mute",
                                &self.project.id,
                                true,
                                cx,
                            )),
                    )
                    .child(self.render_mode_switch(cx)),
            )
            .when(session.is_none(), |el| {
                el.child(h_flex().flex_shrink_0().children(run_alone))
            })
            .when_some(session, |el, s| {
                let tone = logic::sessions::status_tone(&s.status);
                let can_merge = self.backend.is_some()
                    && logic::merge::merge_button_enabled(s.files.len(), self.has_known_pr(&s.id));
                let panel_open = self
                    .merge_panel
                    .as_ref()
                    .is_some_and(|p| p.session_id == s.id);
                let sid = s.id.clone();
                let toggle = self.render_view_toggle(&s.id, cx);
                let run_button = self.render_run_button(&s.id, cx);
                let warnings = render_session_warnings(&s.warnings, cx);
                el.child(
                    h_flex()
                        .gap_3()
                        .flex_shrink_0()
                        .text_sm()
                        .children(warnings)
                        .children(toggle)
                        .children(run_beside)
                        .children(run_button)
                        .child(
                            div()
                                .font_family(mono())
                                .text_color(theme.foreground.opacity(0.85))
                                .child(format!("⎇ {}", s.branch)),
                        )
                        .child(
                            h_flex().gap_1p5().child(status_dot(tone, cx)).child(
                                div()
                                    .text_color(theme.muted_foreground)
                                    .child(logic::sessions::status_label(&s.status)),
                            ),
                        )
                        .child(
                            Button::new("merge-open")
                                .small()
                                .outline()
                                .icon(IconName::ArrowDown)
                                .label("Merge…")
                                .selected(panel_open)
                                .disabled(!can_merge)
                                .tooltip(if can_merge {
                                    "Merge this session into its base branch or open a PR"
                                } else {
                                    "No changes to merge yet"
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if panel_open {
                                        this.close_merge_panel(cx);
                                    } else {
                                        this.open_merge_panel(sid.clone(), window, cx);
                                    }
                                })),
                        ),
                )
            })
            .into_any_element()
    }

    /// The project's Run button: shows the main checkout's Run view; a dot
    /// while it runs. `beside_session`: a session is selected too, so the
    /// button is only there while the project run is live, failed or shown
    /// (and is labelled "Main" next to the session's own Run).
    fn render_project_run_button(
        &self,
        beside_session: bool,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let shown = self.project_run_shown();
        let dot = self
            .project_run
            .as_ref()
            .and_then(|v| run_dot(v.read(cx), cx));
        if beside_session && dot.is_none() && !shown {
            return None;
        }
        Some(
            Button::new("project-run-toggle")
                .small()
                .ghost()
                .icon(Lucide::Play)
                .label(if beside_session { "Main" } else { "Run" })
                .selected(shown)
                .tooltip(format!(
                    "Build and run the main checkout{}",
                    if beside_session {
                        String::new()
                    } else {
                        crate::commands::hint(Command::ToggleRunView, cx)
                    }
                ))
                .when_some(dot, |b, color| {
                    b.child(div().size(px(7.)).rounded_full().bg(color))
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    let shown = this.project_run_shown();
                    this.show_project_run(!shown, cx)
                }))
                .into_any_element(),
        )
    }

    /// The Run button for session `id`: shows its Run view; a dot while
    /// something runs.
    fn render_run_button(&self, id: &str, cx: &Context<Self>) -> Option<AnyElement> {
        let view = self.session_views.get(id)?.read(cx);
        // The project's Run view covers the session's while shown.
        let shown = view.run_shown() && !self.project_run_shown();
        let dot = run_dot(view.run_view().read(cx), cx);
        Some(
            Button::new("run-view-toggle")
                .small()
                .ghost()
                .icon(Lucide::Play)
                .label("Run")
                .selected(shown)
                .tooltip(format!(
                    "Build and run this session's worktree{}",
                    crate::commands::hint(Command::ToggleRunView, cx)
                ))
                .when_some(dot, |b, color| {
                    b.child(div().size(px(7.)).rounded_full().bg(color))
                })
                .on_click(cx.listener(|this, _, _, cx| this.toggle_run_view(false, cx)))
                .into_any_element(),
        )
    }

    /// The Console | Chat segmented control for session `id`.
    fn render_view_toggle(&self, id: &str, cx: &Context<Self>) -> Option<AnyElement> {
        let view = self.session_views.get(id)?;
        // ACP sessions are chat-only: no Console to switch to.
        let agent = self.sessions.iter().find(|s| s.id == id).map(|s| &s.agent);
        if agent.is_some_and(|a| logic::agents::is_chat_only(&self.agents, a)) {
            return None;
        }
        let switch = view.read(cx).view_switch();
        let theme = cx.theme();
        let shown = switch.shown();
        let connected = self.backend.is_some();
        // Console asked for mid-turn: the chat stays until the turn ends.
        let waiting = shown == ViewMode::Chat && switch.waiting() == Some(ViewMode::Console);
        let segment =
            |mode: ViewMode, id: &'static str, icon: Lucide| {
                let active = shown == mode;
                let after_turn = waiting && mode == ViewMode::Console;
                let busy = (active && switch.is_switching()) || after_turn;
                // Clicking the chat while waiting cancels the switch.
                let clickable = connected && (!active || waiting);
                let label = if after_turn {
                    "Console after this turn…"
                } else {
                    id
                };
                h_flex()
                    .id(id)
                    .h(px(24.))
                    .px_2p5()
                    .gap_1p5()
                    .rounded_md()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .when(active, |el| {
                        el.bg(theme.background)
                            .text_color(theme.foreground)
                            .shadow_xs()
                    })
                    .when(!active, |el| {
                        el.text_color(theme.muted_foreground).when(connected, |el| {
                            el.cursor_pointer()
                                .hover(|st| st.text_color(theme.foreground))
                        })
                    })
                    .when(clickable && !after_turn, |el| {
                        el.on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_selected_view(Some(mode), cx)
                        }))
                    })
                    .tooltip(move |window, cx| {
                        let hint = crate::commands::hint(Command::ToggleChatView, cx);
                        Tooltip::new(match mode {
                            ViewMode::Console if after_turn => {
                                "Claude is still working: the console opens when this turn ends"
                                    .to_string()
                            }
                            ViewMode::Chat if waiting => {
                                format!("Stay in the chat (cancel the switch){hint}")
                            }
                            ViewMode::Console => format!("The agent's terminal{hint}"),
                            ViewMode::Chat => format!("Conversation view{hint}"),
                        })
                        .build(window, cx)
                    })
                    .child(if busy {
                        Spinner::new().xsmall().into_any_element()
                    } else {
                        Icon::new(icon).xsmall().into_any_element()
                    })
                    .child(label)
            };
        Some(
            h_flex()
                .p(px(2.))
                .gap(px(2.))
                .rounded_lg()
                .bg(theme.secondary)
                .border_1()
                .border_color(theme.border)
                .child(segment(
                    ViewMode::Console,
                    "Console",
                    Lucide::SquareTerminal,
                ))
                .child(segment(ViewMode::Chat, "Chat", Lucide::MessageSquare))
                .into_any_element(),
        )
    }

    pub(super) fn render_session_tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let mut row = h_flex()
            .id("session-tabs")
            .flex_shrink_0()
            .h(px(38.))
            .w_full()
            .bg(theme.tab_bar)
            .border_b_1()
            .border_color(theme.border)
            .overflow_x_scroll();
        let weak = cx.entity().downgrade();
        for (ix, s) in self.sessions.iter().enumerate() {
            let selected =
                self.mode == MainMode::Sessions && self.selected.as_deref() == Some(s.id.as_str());
            row = row.child(self.render_session_tab(ix, s, selected, weak.clone(), cx));
        }
        if !self.sessions_loaded {
            row = row.child(
                h_flex()
                    .px_3()
                    .gap_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(Spinner::new().small())
                    .child("Loading sessions…"),
            );
        } else if let Some(err) = &self.sessions_error {
            row = row.child(
                div()
                    .px_3()
                    .text_sm()
                    .text_color(theme.danger)
                    .truncate()
                    .child(err.clone()),
            );
        }
        let archived = self.render_archived_button(cx);
        let lost = self.render_lost_hint(cx);
        row.child(
            div().px_1().child(
                Button::new("new-session")
                    .ghost()
                    .small()
                    .icon(IconName::Plus)
                    .loading(self.creating)
                    .disabled(self.backend.is_none())
                    .tooltip(format!(
                        "New session…{} · Shift+click: quick console session",
                        crate::commands::hint(Command::NewSessionWithOptions, cx)
                    ))
                    .on_click(cx.listener(|this, ev: &ClickEvent, window, cx| {
                        this.on_new_session(ev, window, cx)
                    })),
            ),
        )
        .children(archived)
        .children(lost)
        .into_any_element()
    }

    pub(super) fn render_session_tab(
        &self,
        ix: usize,
        s: &SessionInfo,
        selected: bool,
        weak: WeakEntity<Self>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let tone = logic::sessions::status_tone(&s.status);
        let label = self.numbers.label(s);
        let issues = logic::plan::issue_refs(&s.issues);
        let missing = logic::sessions::missing_folder_text(&s.status);
        let unavailable = missing.is_some();
        let tooltip = match &issues {
            Some(refs) => format!(
                "⎇ {}  ·  {}  ·  works on {refs}",
                s.branch,
                logic::sessions::status_label(&s.status)
            ),
            None => format!(
                "⎇ {}  ·  {}",
                s.branch,
                logic::sessions::status_label(&s.status)
            ),
        };
        let tooltip: SharedString = match missing {
            Some(m) => format!("{m}\n{tooltip}"),
            None => tooltip,
        }
        .into();
        let group: SharedString = format!("session-tab-{ix}").into();
        let id_select = s.id.clone();
        let id_tip = s.id.clone();
        let id_close = s.id.clone();
        let id_menu = s.id.clone();
        let exited = logic::sessions::is_exited(&s.status);
        let can_restart = logic::sessions::can_restart(&s.status);
        div()
            .id(("session-tab", ix))
            .group(group.clone())
            .h_full()
            .flex()
            .items_center()
            .gap_2()
            .pl_3()
            .pr_1p5()
            .max_w(px(240.))
            .border_r_1()
            .border_color(theme.border)
            .cursor_pointer()
            .text_sm()
            .when(selected, |el| {
                el.bg(theme.tab_active)
                    .text_color(theme.tab_active_foreground)
                    .border_t_2()
                    .border_color(theme.primary)
            })
            .when(!selected, |el| {
                el.text_color(theme.tab_foreground)
                    .hover(|st| st.bg(theme.secondary_hover))
            })
            // Greyed out while its worktree folder is missing.
            .when(unavailable, |el| el.opacity(0.55).italic())
            // With Jarvis running, its gist card under the usual text.
            .tooltip(move |window, cx| {
                crate::jarvis_panel::session_tooltip(&id_tip, tooltip.clone(), window, cx)
            })
            .on_click(cx.listener(move |this, _, _, cx| this.select_session(id_select.clone(), cx)))
            .child(status_dot(tone, cx))
            .child(div().min_w_0().truncate().child(label))
            .when_some(issues, |el, refs| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .font_family(mono())
                        .text_color(theme.muted_foreground)
                        .child(refs),
                )
            })
            .when_some(logic::agents::tab_badge(&s.agent), |el, agent| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .px_1()
                        .rounded_sm()
                        .text_xs()
                        .bg(theme.secondary)
                        .text_color(theme.muted_foreground)
                        .child(agent.to_string()),
                )
            })
            .child(
                div()
                    .id(("session-tab-close", ix))
                    .flex_shrink_0()
                    .rounded_sm()
                    .p_0p5()
                    .text_color(theme.muted_foreground)
                    .hover(|st| st.bg(theme.secondary_active).text_color(theme.foreground))
                    .when(!selected, |el| {
                        el.invisible().group_hover(group, |st| st.visible())
                    })
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.open_end_dialog(id_close.clone(), cx)
                    }))
                    .child(Icon::new(IconName::Close).xsmall()),
            )
            .context_menu(move |menu, _window, _cx| {
                let item = |label: &'static str, action: Option<SessionAction>, end: bool| {
                    let weak = weak.clone();
                    let id = id_menu.clone();
                    PopupMenuItem::new(label).on_click(move |_, _, cx| {
                        let _ = weak.update(cx, |this, cx| match action {
                            Some(a) => this.session_action(a, id.clone(), cx),
                            None if end => this.open_end_dialog(id.clone(), cx),
                            None => {}
                        });
                    })
                };
                if unavailable {
                    return menu
                        .item(item("Retry", Some(SessionAction::Restart), false))
                        .item(item("Forget", Some(SessionAction::Forget), false))
                        .separator()
                        .item(item("End session…", None, true));
                }
                menu.item(
                    item("Restart", Some(SessionAction::Restart), false).disabled(!can_restart),
                )
                .item(item("Stop", Some(SessionAction::Stop), false).disabled(exited))
                .separator()
                .item(item("End session…", None, true))
            })
            .into_any_element()
    }

    pub(super) fn render_file_tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        // The tabs scroll; the "+N more" chip stays pinned on the right.
        let bar = h_flex()
            .flex_shrink_0()
            .h(px(32.))
            .w_full()
            .border_b_1()
            .border_color(theme.border);
        let mut row = h_flex()
            .id("file-tabs")
            .flex_1()
            .min_w_0()
            .h_full()
            .px_1()
            .gap_0p5()
            .overflow_x_scroll()
            .track_scroll(&self.file_tabs_scroll);
        let Some(s) = self.selected_session() else {
            return bar
                .child(
                    row.child(
                        div()
                            .px_2()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Changed files appear here once a session is running"),
                    ),
                )
                .into_any_element();
        };
        let active_tab = self
            .center_session(cx)
            .filter(|sid| sid == &s.id)
            .and_then(|_| self.active_tab(cx));
        // Follow mode's eye, pinned on the left (outside the scrolling row,
        // whose children the "+N more" chip counts by position).
        let bar = bar.child(
            div()
                .flex_shrink_0()
                .pl_1()
                .child(self.render_follow_toggle(cx)),
        );
        // Children of the row before the first file tab (the "+N more" chip
        // counts by position).
        let mut lead = 0;
        // Its live plan, first (a running session without issues gets
        // "No plan yet" and ＋ Add issue).
        if crate::logic::session_plan::has_plan_tab(s) {
            lead += 2;
            let active = active_tab == Some(ActiveTab::Plan);
            row = row
                .child(
                    h_flex()
                        .id("file-tab-plan")
                        .flex_shrink_0()
                        .h(px(24.))
                        .px_2()
                        .gap_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .text_xs()
                        .when(active, |el| el.bg(theme.secondary_active))
                        .when(!active, |el| el.hover(|st| st.bg(theme.secondary_hover)))
                        .tooltip(|window, cx| {
                            Tooltip::new("The session's issues and their tasks, live")
                                .build(window, cx)
                        })
                        .on_click(cx.listener(|this, _, _, cx| this.open_plan(cx)))
                        .child(
                            Icon::new(Lucide::ListTodo)
                                .xsmall()
                                .text_color(theme.muted_foreground),
                        )
                        .child(
                            div()
                                .text_color(theme.foreground)
                                .font_weight(FontWeight::MEDIUM)
                                .child("Plan"),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .mx_1()
                        .w(px(1.))
                        .h(px(16.))
                        .bg(theme.border),
                );
        }
        // A chat session's sub-agents, once it launched one: the running
        // count on the tab.
        if let Some((running, total)) = self.agent_counts(&s.id, cx) {
            lead += 2;
            let active = active_tab == Some(ActiveTab::Agents);
            let tip: SharedString = crate::chat::logic::agents_tab_tip(running, total).into();
            row = row
                .child(
                    h_flex()
                        .id("file-tab-agents")
                        .flex_shrink_0()
                        .h(px(24.))
                        .px_2()
                        .gap_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .text_xs()
                        .when(active, |el| el.bg(theme.secondary_active))
                        .when(!active, |el| el.hover(|st| st.bg(theme.secondary_hover)))
                        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                        .on_click(cx.listener(|this, _, _, cx| this.open_agents(cx)))
                        .child(
                            Icon::new(Lucide::Bot)
                                .xsmall()
                                .text_color(theme.muted_foreground),
                        )
                        .child(
                            div()
                                .text_color(theme.foreground)
                                .font_weight(FontWeight::MEDIUM)
                                .child("Agents"),
                        )
                        .when(running > 0, |el| {
                            el.child(
                                div()
                                    .px_1p5()
                                    .rounded_md()
                                    .bg(theme.info.opacity(0.18))
                                    .text_color(theme.info)
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(running.to_string()),
                            )
                        }),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .mx_1()
                        .w(px(1.))
                        .h(px(16.))
                        .bg(theme.border),
                );
        }
        if s.files.is_empty() {
            return bar
                .child(
                    row.child(
                        div()
                            .px_2()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("No changes yet"),
                    ),
                )
                .into_any_element();
        }
        let n = s.files.len();
        let (adds, dels) = s
            .files
            .iter()
            .fold((0, 0), |(a, d), f| (a + f.additions, d + f.deletions));
        let all_active = active_tab == Some(ActiveTab::All);
        row = row.child(
            h_flex()
                .id("file-tab-all")
                .flex_shrink_0()
                .h(px(24.))
                .px_2()
                .gap_1p5()
                .rounded_md()
                .cursor_pointer()
                .text_xs()
                .when(all_active, |el| el.bg(theme.secondary_active))
                .when(!all_active, |el| {
                    el.hover(|st| st.bg(theme.secondary_hover))
                })
                .on_click(cx.listener(|this, _, _, cx| this.open_diff(DiffTarget::All, cx)))
                .child(
                    Icon::new(IconName::LayoutDashboard)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .text_color(theme.foreground)
                        .font_weight(FontWeight::MEDIUM)
                        .child(format!(
                            "All changes · {n} file{}",
                            if n == 1 { "" } else { "s" }
                        )),
                )
                .when_some(files::churn_label(adds, dels), |el, c| {
                    el.child(div().text_color(theme.muted_foreground).child(c))
                }),
        );
        row = row.child(
            div()
                .flex_shrink_0()
                .mx_1()
                .w(px(1.))
                .h(px(16.))
                .bg(theme.border),
        );
        // The row's children before the first file tab (Plan, Agents, All,
        // dividers).
        let first_file = lead + 2;
        let tab_files = self.tab_files(s);
        let tab_files_len = tab_files.len();
        let hidden = self.clipped_file_tabs(first_file, tab_files.len());
        for (ix, f) in tab_files.iter().enumerate() {
            let editing = s.editing.contains(&f.path);
            // Lockfiles and generated noise: last in the row, dimmed.
            let noise = files::is_noise(&f.path);
            let (letter, tone) = files::file_status(&f.status);
            let (dir, name) = files::split_path(&f.path);
            let active = active_tab.as_ref() == Some(&ActiveTab::File(f.path.clone()));
            // Where it is, and why it sits where it does.
            let reason = files::importance_reason(
                f,
                self.file_tabs
                    .get(&s.id)
                    .and_then(|t| t.activity.get(&f.path)),
            );
            let tip: SharedString = if dir.is_empty() {
                format!("{} \u{2014} {reason}", f.path).into()
            } else {
                format!("{dir}/ \u{2014} {reason}").into()
            };
            let path = f.path.clone();
            row = row.child(
                h_flex()
                    .id(("file-tab", ix))
                    .flex_shrink_0()
                    .h(px(24.))
                    .px_2()
                    .gap_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .text_xs()
                    .when(active, |el| el.bg(theme.secondary_active))
                    .when(!active, |el| el.hover(|st| st.bg(theme.secondary_hover)))
                    .when(noise && !active, |el| el.opacity(NOISE_OPACITY))
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_diff(DiffTarget::File(path.clone()), cx)
                    }))
                    .child(
                        div()
                            .font_family(mono())
                            .font_weight(FontWeight::BOLD)
                            .text_color(tone_color(tone, cx))
                            .child(letter.to_string()),
                    )
                    .child(
                        div()
                            .text_color(tone_color(tone, cx))
                            .child(name.to_string()),
                    )
                    .when(editing, |el| {
                        el.child(badges::editing_dot(("file-tab-editing", ix), theme.warning))
                    })
                    .when_some(files::churn_label(f.additions, f.deletions), |el, c| {
                        el.child(div().text_color(theme.muted_foreground).child(c))
                    })
                    .when(!f.agents.is_empty(), |el| {
                        el.child(badges::agent_badges(
                            format!("file-tab-agents-{ix}"),
                            &f.agents,
                            f.uncertain,
                            theme.muted_foreground,
                        ))
                    }),
            );
        }
        let chip = self.render_more_chip(hidden, &tab_files, &s.editing, active_tab.as_ref(), cx);
        // After layout (this frame's, unlike `hidden`'s), recount; a
        // different count re-renders the row next frame.
        let handle = self.file_tabs_scroll.clone();
        let count = tab_files_len;
        let ws = cx.entity().downgrade();
        let recount = canvas(
            move |_, window, _| {
                if clipped_tabs_of(&handle, first_file, count) != hidden {
                    window.on_next_frame(move |_, cx| {
                        let _ = ws.update(cx, |_, cx| cx.notify());
                    });
                }
            },
            |_, _, _, _| {},
        )
        .size_0();
        bar.child(row).child(chip).child(recount).into_any_element()
    }

    /// How many of the `count` file tabs, the row's children from
    /// `first_file` on, the row's last layout didn't show whole.
    fn clipped_file_tabs(&self, first_file: usize, count: usize) -> usize {
        clipped_tabs_of(&self.file_tabs_scroll, first_file, count)
    }

    /// The chip pinned right of the file tabs: "+N more" when `hidden`
    /// tabs are clipped, a list icon otherwise. It opens a list of every
    /// changed file, in tab order.
    fn render_more_chip(
        &self,
        hidden: usize,
        tab_files: &[&ChangedFile],
        editing: &[String],
        active_tab: Option<&ActiveTab>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let label = (hidden > 0).then(|| format!("+{hidden} more"));
        let mut list = v_flex()
            .id("file-tabs-more-list")
            .w(px(380.))
            .max_h(px(420.))
            .overflow_y_scroll()
            .gap_0p5();
        let mut less_important = false;
        for (ix, f) in tab_files.iter().enumerate() {
            let (letter, tone) = files::file_status(&f.status);
            let (dir, name) = files::split_path(&f.path);
            let active = active_tab == Some(&ActiveTab::File(f.path.clone()));
            // Noise sorts last (unless being written, which pins it first):
            // it goes under a divider.
            let noise = files::is_noise(&f.path) && !editing.contains(&f.path);
            if noise && !less_important {
                less_important = true;
                list = list.child(
                    h_flex()
                        .flex_shrink_0()
                        .w_full()
                        .mt_1()
                        .px_2()
                        .gap_2()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Less important")
                        .child(div().flex_1().h(px(1.)).bg(theme.border)),
                );
            }
            let path = f.path.clone();
            list = list.child(
                h_flex()
                    .id(("file-tabs-more-item", ix))
                    .flex_shrink_0()
                    .w_full()
                    .h(px(24.))
                    .px_2()
                    .gap_1p5()
                    .rounded_md()
                    .cursor_pointer()
                    .text_xs()
                    .when(active, |el| el.bg(theme.secondary_active))
                    .when(!active, |el| el.hover(|st| st.bg(theme.secondary_hover)))
                    .when(noise && !active, |el| el.opacity(NOISE_OPACITY))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.file_tabs_menu = false;
                        this.open_diff(DiffTarget::File(path.clone()), cx)
                    }))
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(mono())
                            .font_weight(FontWeight::BOLD)
                            .text_color(tone_color(tone, cx))
                            .child(letter.to_string()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(tone_color(tone, cx))
                            .child(name.to_string()),
                    )
                    .when(editing.contains(&f.path), |el| {
                        el.child(badges::editing_dot(
                            ("file-tabs-more-editing", ix),
                            theme.warning,
                        ))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_color(theme.muted_foreground)
                            .child(dir.to_string()),
                    )
                    .when_some(files::churn_label(f.additions, f.deletions), |el, c| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .text_color(theme.muted_foreground)
                                .child(c),
                        )
                    }),
            );
        }
        let ws = cx.entity().downgrade();
        h_flex()
            .flex_shrink_0()
            .px_1()
            .border_l_1()
            .border_color(theme.border)
            .child(
                Popover::new("file-tabs-more-popover")
                    .anchor(Anchor::TopRight)
                    .open(self.file_tabs_menu)
                    .on_open_change(move |open, _, cx| {
                        let open = *open;
                        let _ = ws.update(cx, |this, cx| {
                            this.file_tabs_menu = open;
                            cx.notify();
                        });
                    })
                    .trigger(
                        Button::new("file-tabs-more")
                            .ghost()
                            .xsmall()
                            .icon(Lucide::List)
                            .when_some(label, |b, l| b.label(l))
                            .tooltip("All changed files"),
                    )
                    .p_1()
                    .child(list),
            )
            .into_any_element()
    }
}

/// [`files::clipped_tabs`] for the row behind `handle`, from its last
/// layout (tabs it hasn't laid out yet count as shown).
fn clipped_tabs_of(handle: &ScrollHandle, first_file: usize, count: usize) -> usize {
    let view = handle.bounds();
    let off = f32::from(handle.offset().x);
    let left = f32::from(view.left()) - off;
    let right = f32::from(view.right()) - off;
    files::clipped_tabs(
        left,
        right,
        (first_file..first_file + count)
            .filter_map(|ix| handle.bounds_for_item(ix))
            .map(|b| (f32::from(b.left()), f32::from(b.right()))),
    )
}

/// A warning sign in the header when the session's last start had problems
/// (a plugin the project enables is missing or broken...); hover for them.
fn render_session_warnings(warnings: &[String], cx: &Context<Workspace>) -> Option<AnyElement> {
    if warnings.is_empty() {
        return None;
    }
    let theme = cx.theme();
    let tooltip: SharedString = warnings.join("\n").into();
    Some(
        h_flex()
            .id("session-warnings")
            .gap_1()
            .text_color(theme.warning)
            .child(Icon::new(Lucide::TriangleAlert).small())
            .child(if warnings.len() == 1 {
                "1 warning".to_string()
            } else {
                format!("{} warnings", warnings.len())
            })
            .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
            .into_any_element(),
    )
}
