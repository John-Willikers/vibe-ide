//! The workspace's dialogs: New session (plain, or on a teammate's pull
//! request), End session, unsaved changes,
//! "master is read-only", delete confirmation and Create repo (see
//! [`super::planner`]).

use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, Context, Div, Entity, FontWeight, SharedString, Stateful,
    Subscription, Window, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IndexPath, Selectable, Sizable,
    button::{Button, ButtonGroup, ButtonVariants},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    radio::Radio,
    select::{Select, SelectItem, SelectState},
    tag::Tag,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{AgentInfo, AgentProtocol, ClientMsg, FileScope, PullRequestInfo, ServerMsg};

use crate::backend::error_text;
use crate::logic::agents;
use crate::logic::editor as edit;
use crate::logic::merge as merge_rules;
use crate::logic::plan as plan_rules;
use crate::logic::pull_requests::{
    self as pr_rules, ListState, PrPicker, RowAction, TranscriptChoice,
};
use crate::logic::repo_repair;
use crate::modal;

use super::center::FileKey;
use super::{Source, Workspace};

/// One agent in the New session dialog: unavailable ones (not installed
/// on the daemon's host) are shown greyed out with the reason.
#[derive(Debug, Clone)]
pub(super) struct AgentChoice {
    name: SharedString,
    protocol: AgentProtocol,
    reason: Option<SharedString>,
}

impl AgentChoice {
    fn of(a: &AgentInfo) -> Self {
        Self {
            name: a.name.clone().into(),
            protocol: a.protocol,
            reason: (!a.available).then(|| {
                a.reason
                    .clone()
                    .unwrap_or_else(|| "not available".into())
                    .into()
            }),
        }
    }
}

impl SelectItem for AgentChoice {
    type Value = SharedString;

    fn title(&self) -> SharedString {
        self.name.clone()
    }

    fn value(&self) -> &SharedString {
        &self.name
    }

    fn disabled(&self) -> bool {
        self.reason.is_some()
    }

    fn render(&self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let kind = match self.protocol {
            AgentProtocol::Acp => "chat (ACP)",
            AgentProtocol::Claude => "console + chat",
            AgentProtocol::Pty => "console",
        };
        let reason = self.reason.clone();
        h_flex()
            .id(SharedString::from(format!("agent-choice-{}", self.name)))
            .w_full()
            .gap_2()
            .justify_between()
            .child(div().child(self.name.clone()))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .truncate()
                    .child(match &reason {
                        Some(r) => SharedString::from(format!("{kind} · {r}")),
                        None => kind.into(),
                    }),
            )
            .when_some(reason, |el, r| {
                el.tooltip(move |window, cx| Tooltip::new(r.clone()).build(window, cx))
            })
    }
}

pub(super) struct NewSessionDialog {
    pub(super) id: u64,
    pub(super) agent: Entity<SelectState<Vec<AgentChoice>>>,
    pub(super) base: Entity<InputState>,
    pub(super) prompt: Entity<TextareaState>,
    /// A plain new session, or one on a teammate's pull request.
    pub(super) mode: NewSessionMode,
    /// The Pull request mode's list and pick.
    pub(super) pr: PrPicker,
    /// The Pull request mode's filter box.
    pub(super) pr_filter: Entity<InputState>,
    /// "Open in: Chat" (else Console), for either mode.
    pub(super) open_in_chat: bool,
    pub(super) busy: bool,
    pub(super) error: Option<SharedString>,
    /// `error` came from a repo that looks damaged: offer Check & repair.
    pub(super) damaged: bool,
    pub(super) _subs: Vec<Subscription>,
}

/// The New session dialog's two modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NewSessionMode {
    /// A fresh worktree and branch.
    Plain,
    /// The head branch of an open pull request.
    PullRequest,
}

pub(super) struct EndSessionDialog {
    pub(super) id: u64,
    pub(super) session_id: String,
    pub(super) label: String,
    /// Asking the daemon how many commits ending would delete; ending
    /// waits for the answer.
    pub(super) checking: bool,
    /// The base and the count of commits on the branch not on it; `None`
    /// before the answer, or when the check failed.
    pub(super) unmerged: Option<(String, u32)>,
    /// Task ticks on GitHub that ending (deleting its work) undoes.
    pub(super) ticks: u32,
    pub(super) busy: bool,
    pub(super) error: Option<SharedString>,
}

/// Closing a tab with unsaved changes.
pub(super) struct UnsavedDialog {
    pub(super) id: u64,
    pub(super) key: FileKey,
}

/// An edit was tried on the read-only main checkout.
pub(super) struct MasterDialog {
    pub(super) id: u64,
    /// The file to open in the new session.
    pub(super) path: Option<String>,
}

/// "Delete <path>?" from the explorer.
pub(super) struct DeleteDialog {
    pub(super) id: u64,
    pub(super) scope: FileScope,
    pub(super) path: String,
    pub(super) is_dir: bool,
    pub(super) busy: bool,
    pub(super) error: Option<SharedString>,
}

/// "Create a GitHub repository" for a project without a GitHub remote.
pub(super) struct CreateRepoDialog {
    pub(super) id: u64,
    /// `name` or `owner/name`.
    pub(super) name: Entity<InputState>,
    pub(super) description: Entity<InputState>,
    pub(super) private: bool,
    pub(super) busy: bool,
    pub(super) error: Option<SharedString>,
    pub(super) _subs: Vec<Subscription>,
}

pub(super) enum Dialog {
    NewSession(NewSessionDialog),
    EndSession(EndSessionDialog),
    Unsaved(UnsavedDialog),
    Master(MasterDialog),
    Delete(DeleteDialog),
    CreateRepo(CreateRepoDialog),
}

impl Dialog {
    pub(super) fn id(&self) -> u64 {
        match self {
            Dialog::NewSession(d) => d.id,
            Dialog::EndSession(d) => d.id,
            Dialog::Unsaved(d) => d.id,
            Dialog::Master(d) => d.id,
            Dialog::Delete(d) => d.id,
            Dialog::CreateRepo(d) => d.id,
        }
    }
}

impl Workspace {
    pub(super) fn open_new_session_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = agents::preselect(
            &self.agents,
            self.project.default_agent.as_deref(),
            &self.default_agent,
        )
        .map(IndexPath::new);
        let choices: Vec<AgentChoice> = self.agents.iter().map(AgentChoice::of).collect();
        let agent = cx.new(|cx| SelectState::new(choices, selected, window, cx));
        self.refresh_agents(window, cx);
        let base = cx.new(|cx| {
            InputState::new(window, cx).placeholder("default (the project's current branch)")
        });
        let prompt = cx.new(|cx| {
            let mut s =
                TextareaState::new(window, cx).placeholder("Optional first prompt for the agent");
            s.set_rows(4, cx);
            s
        });
        let sub = cx.subscribe_in(&base, window, |this, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                this.submit_new_session(window, cx);
            }
        });
        let pr_filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter by number, title, @author or branch")
        });
        let filter_sub = cx.subscribe_in(
            &pr_filter,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.submit_pr_session(window, cx),
                _ => {}
            },
        );
        base.update(cx, |s, cx| s.focus(window, cx));
        self.next_dialog_id += 1;
        self.dialog = Some(Dialog::NewSession(NewSessionDialog {
            id: self.next_dialog_id,
            agent,
            base,
            prompt,
            mode: NewSessionMode::Plain,
            pr: PrPicker::new(),
            pr_filter,
            open_in_chat: crate::app_settings::get(cx).sessions.default_view
                == crate::settings::DefaultView::Chat,
            busy: false,
            error: None,
            damaged: false,
            _subs: vec![sub, filter_sub],
        }));
        cx.notify();
    }

    /// Re-read the daemon's agents (installed since, or edited) and update
    /// an open New session dialog.
    fn refresh_agents(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else {
            return;
        };
        let fut = b.request(ClientMsg::ListAgents);
        let token = self.generation.current();
        cx.spawn_in(window, async move |this, cx| {
            let Ok(ServerMsg::Agents {
                agents: list,
                default_agent,
            }) = fut.await
            else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.agents = list;
                this.default_agent = default_agent.into();
                if let Some(Dialog::NewSession(d)) = &this.dialog {
                    let keep = d.agent.read(cx).selected_value().cloned();
                    let choices: Vec<AgentChoice> =
                        this.agents.iter().map(AgentChoice::of).collect();
                    let pick = keep
                        .and_then(|k| {
                            this.agents
                                .iter()
                                .position(|a| a.name.as_str() == k.as_ref() && a.available)
                        })
                        .or_else(|| {
                            agents::preselect(
                                &this.agents,
                                this.project.default_agent.as_deref(),
                                &this.default_agent,
                            )
                        });
                    d.agent.update(cx, |s, cx| {
                        s.set_items(choices, window, cx);
                        if let Some(ix) = pick {
                            s.set_selected_index(Some(IndexPath::new(ix)), window, cx);
                        }
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn submit_new_session(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::NewSession(d)) = &mut self.dialog else {
            return;
        };
        if d.busy {
            return;
        }
        if d.mode == NewSessionMode::PullRequest {
            self.submit_pr_session(_window, cx);
            return;
        }
        if self.backend.is_none() {
            d.error = Some("Not connected to vibed. Reconnect and try again.".into());
            cx.notify();
            return;
        }
        let agent = d.agent.read(cx).selected_value().map(|a| a.to_string());
        let base = Some(d.base.read(cx).value().trim().to_string()).filter(|s| !s.is_empty());
        let prompt = Some(d.prompt.read(cx).value().trim().to_string()).filter(|s| !s.is_empty());
        let chat = Some(d.open_in_chat);
        d.busy = true;
        d.error = None;
        d.damaged = false;
        let id = d.id;
        self.creating = false; // the dialog's own request
        self.create_session(agent, base, prompt, chat, Some(id), cx);
    }

    // ---- Pull request mode ------------------------------------------------

    /// Switch the New session dialog between a plain session and one on a
    /// pull request; the PR list loads the first time it's shown.
    pub(super) fn set_new_session_mode(
        &mut self,
        mode: NewSessionMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Dialog::NewSession(d)) = &mut self.dialog else {
            return;
        };
        if d.busy || d.mode == mode {
            return;
        }
        d.mode = mode;
        d.error = None;
        d.damaged = false;
        let load =
            mode == NewSessionMode::PullRequest && d.pr.list == ListState::Loading && !d.pr.loading;
        match mode {
            NewSessionMode::Plain => d.base.update(cx, |s, cx| s.focus(window, cx)),
            NewSessionMode::PullRequest => d.pr_filter.update(cx, |s, cx| s.focus(window, cx)),
        }
        if load {
            self.load_pull_requests(false, cx);
        }
        cx.notify();
    }

    /// `ListPullRequests` for the dialog (`refresh`: past the daemon's
    /// cache, the refresh button).
    pub(super) fn load_pull_requests(&mut self, refresh: bool, cx: &mut Context<Self>) {
        let Some(Dialog::NewSession(d)) = &mut self.dialog else {
            return;
        };
        let seq = d.pr.begin_request();
        let Some(b) = &self.backend else {
            d.pr.apply_reply(
                seq,
                Err("Not connected to vibed. Reconnect and try again.".into()),
            );
            cx.notify();
            return;
        };
        let dialog_id = d.id;
        let fut = b.list_pull_requests(self.project.id.clone(), refresh);
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                if let Some(Dialog::NewSession(d)) = &mut this.dialog
                    && d.id == dialog_id
                    && d.pr.apply_reply(seq, reply)
                {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Pick PR `number` in the list.
    fn select_pr(&mut self, number: u64, cx: &mut Context<Self>) {
        if let Some(Dialog::NewSession(d)) = &mut self.dialog
            && !d.busy
        {
            d.pr.select(number);
            d.error = None;
            cx.notify();
        }
    }

    /// The Pull request mode's primary button: start a session on the
    /// picked PR, or jump to the one already open on it.
    pub(super) fn submit_pr_session(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::NewSession(d)) = &mut self.dialog else {
            return;
        };
        if d.busy || d.mode != NewSessionMode::PullRequest {
            return;
        }
        let Some(pr) = d.pr.selected_pr() else {
            return;
        };
        let number = pr.number;
        match pr_rules::row_action(pr, &self.sessions) {
            RowAction::Unsupported(_) => return,
            RowAction::Open(id) => {
                self.dialog = None;
                self.select_session(id, cx);
                cx.notify();
                return;
            }
            RowAction::Start => {}
        }
        let Some(b) = &self.backend else {
            d.error = Some("Not connected to vibed. Reconnect and try again.".into());
            cx.notify();
            return;
        };
        let agent = d.agent.read(cx).selected_value().map(|a| a.to_string());
        let fut = b.start_pr_session(
            self.project.id.clone(),
            number,
            agent,
            d.open_in_chat,
            d.pr.transcript(),
        );
        d.busy = true;
        d.error = None;
        d.damaged = false;
        let dialog_id = d.id;
        let stamp = self.clock.stamp();
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let dialog_open = this.dialog.as_ref().map(Dialog::id) == Some(dialog_id);
                match reply {
                    Ok(info) => {
                        if dialog_open {
                            this.dialog = None;
                        }
                        let id = info.id.clone();
                        this.apply_session(info, Source::Reply(stamp), cx);
                        this.select_session(id, cx);
                    }
                    Err(e) => {
                        let msg = pr_rules::list_error_text(&e);
                        match &mut this.dialog {
                            Some(Dialog::NewSession(d)) if dialog_open => {
                                d.busy = false;
                                d.error = Some(msg.into());
                            }
                            _ => this.toast_later(
                                format!("Could not start a session on #{number}: {msg}"),
                                cx,
                            ),
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn open_end_dialog(&mut self, session_id: String, cx: &mut Context<Self>) {
        let Some(s) = self.sessions.iter().find(|s| s.id == session_id) else {
            return;
        };
        self.next_dialog_id += 1;
        let dialog_id = self.next_dialog_id;
        let check = self.backend.as_ref().map(|b| {
            b.request(ClientMsg::UnmergedCommits {
                session_id: session_id.clone(),
            })
        });
        self.dialog = Some(Dialog::EndSession(EndSessionDialog {
            id: dialog_id,
            label: self.numbers.label(s),
            session_id,
            checking: check.is_some(),
            unmerged: None,
            ticks: 0,
            busy: false,
            error: None,
        }));
        cx.notify();
        let Some(fut) = check else {
            return;
        };
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let Some(Dialog::EndSession(d)) = &mut this.dialog else {
                    return;
                };
                if d.id != dialog_id {
                    return;
                }
                d.checking = false;
                match reply {
                    Ok(ServerMsg::UnmergedCommits {
                        base, count, ticks, ..
                    }) => {
                        d.unmerged = Some((base, count));
                        d.ticks = ticks;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        d.error = Some(
                            format!("Couldn't count its unmerged commits: {}", error_text(&e))
                                .into(),
                        )
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn close_dialog(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog.take().is_some() {
            self.refocus_terminal(cx);
            cx.notify();
        }
    }

    /// Keyboard focus back to the selected session's terminal (after a
    /// dialog closes).
    pub(super) fn refocus_terminal(&mut self, cx: &mut Context<Self>) {
        if let Some(v) = self
            .selected
            .as_ref()
            .and_then(|id| self.session_views.get(id))
        {
            v.update(cx, |v, cx| v.request_focus(cx));
        }
    }

    pub(super) fn render_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.dialog.as_ref()?;
        let card = match dialog {
            Dialog::NewSession(d) => self.render_new_session(d, cx),
            Dialog::EndSession(d) => {
                let warning = d
                    .unmerged
                    .as_ref()
                    .and_then(|(base, n)| merge_rules::end_unmerged_warning(base, *n));
                let has_unmerged = warning.is_some();
                let unticks = merge_rules::end_untick_note(d.ticks, has_unmerged);
                modal::card(
                    460.,
                    format!("End {}?", d.label),
                    Some(
                        "End session and delete its worktree/branch? Uncommitted work in it is lost."
                            .into(),
                    ),
                    cx,
                )
                .id("end-session-dialog")
                .when_some(warning, |el, w| {
                    el.child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(cx.theme().danger)
                            .child(w),
                    )
                })
                .when_some(unticks, |el, n| {
                    el.child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(n),
                    )
                })
                .when_some(d.error.clone(), |el, e| el.child(modal::error_line(e, cx)))
                .child(
                    modal::footer()
                        .child(
                            Button::new("end-cancel").ghost().label("Cancel").on_click(
                                cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                            ),
                        )
                        .when(has_unmerged, |el| {
                            el.child(
                                Button::new("end-keep-branch")
                                    .outline()
                                    .label("Keep branch")
                                    .tooltip("End the session and remove its worktree, but keep its branch and commits")
                                    .disabled(d.busy)
                                    .on_click(cx.listener(|this, _, _, cx| this.end_session(true, cx))),
                            )
                        })
                        .child(
                            Button::new("end-confirm")
                                .danger()
                                .label(if has_unmerged { "Delete commits" } else { "End session" })
                                .loading(d.busy || d.checking)
                                .on_click(cx.listener(|this, _, _, cx| this.end_session(false, cx))),
                        )
                        .when(has_unmerged, |el| {
                            el.child(
                                Button::new("end-merge")
                                    .primary()
                                    .label("Merge…")
                                    .disabled(d.busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.merge_instead_of_ending(window, cx)
                                    })),
                            )
                        }),
                )
            }
            Dialog::Unsaved(d) => modal::card(
                460.,
                format!("Save changes to {}?", edit::file_name(&d.key.path)),
                Some("Your changes are lost if you don't save them.".into()),
                cx,
            )
            .id("unsaved-dialog")
            .child(
                modal::footer()
                    .child(
                        Button::new("unsaved-cancel").ghost().label("Cancel").on_click(
                            cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                        ),
                    )
                    .child(
                        Button::new("unsaved-discard")
                            .danger()
                            .label("Don't save")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_after_prompt(false, window, cx)
                            })),
                    )
                    .child(
                        Button::new("unsaved-save")
                            .primary()
                            .label("Save")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_after_prompt(true, window, cx)
                            })),
                    ),
            ),
            Dialog::Master(d) => modal::card(
                480.,
                format!("{} is read-only", self.master_label()),
                Some(
                    match &d.path {
                        Some(p) => format!(
                            "Edits happen in a session, on its own branch. Start a new session from {} with {} open?",
                            self.master_label(),
                            edit::file_name(p)
                        ),
                        None => format!(
                            "Edits happen in a session, on its own branch. Start a new session from {}?",
                            self.master_label()
                        ),
                    }
                    .into(),
                ),
                cx,
            )
            .id("master-dialog")
            .child(
                modal::footer()
                    .child(
                        Button::new("master-cancel").ghost().label("Cancel").on_click(
                            cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                        ),
                    )
                    .child(
                        Button::new("master-start")
                            .primary()
                            .label("Start session")
                            .on_click(cx.listener(|this, _, _, cx| this.start_master_session(cx))),
                    ),
            ),
            Dialog::Delete(d) => modal::card(
                460.,
                format!("Delete {}?", edit::file_name(&d.path)),
                Some(
                    if d.is_dir {
                        format!("{} and everything in it will be deleted. Anything committed is still in git.", d.path)
                    } else {
                        format!("{} will be deleted. If it was committed, git still has it.", d.path)
                    }
                    .into(),
                ),
                cx,
            )
            .id("delete-dialog")
            .when_some(d.error.clone(), |el, e| el.child(modal::error_line(e, cx)))
            .child(
                modal::footer()
                    .child(
                        Button::new("delete-cancel").ghost().label("Cancel").on_click(
                            cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                        ),
                    )
                    .child(
                        Button::new("delete-confirm")
                            .danger()
                            .label("Delete")
                            .loading(d.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.confirm_delete(cx))),
                    ),
            ),
            Dialog::CreateRepo(d) => {
                let checked = plan_rules::validate_repo_name(&d.name.read(cx).value());
                let hint = checked.as_ref().err().cloned();
                modal::card(
                    500.,
                    "Create a GitHub repository",
                    Some(
                        "Creates the repository with gh, adds it as this project's origin \
                         and pushes the current branch (if it has commits)."
                            .into(),
                    ),
                    cx,
                )
                .id("create-repo-dialog")
                .child(
                    modal::field("Repository name", Input::new(&d.name).disabled(d.busy), cx)
                        .child(
                            div()
                                .text_xs()
                                .text_color(match &hint {
                                    Some(_) => cx.theme().danger,
                                    None => cx.theme().muted_foreground,
                                })
                                .child(hint.unwrap_or_else(|| {
                                    "name, or owner/name for an organization".into()
                                })),
                        ),
                )
                .child(modal::field(
                    "Description",
                    Input::new(&d.description).disabled(d.busy),
                    cx,
                ))
                .child(
                    Checkbox::new("create-repo-private")
                        .label("Private")
                        .tooltip("Only you (and people you invite) can see it")
                        .checked(d.private)
                        .disabled(d.busy)
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            if let Some(Dialog::CreateRepo(d)) = &mut this.dialog {
                                d.private = *checked;
                                cx.notify();
                            }
                        })),
                )
                .when_some(d.error.clone(), |el, e| el.child(modal::error_line(e, cx)))
                .child(
                    modal::footer()
                        .child(
                            Button::new("create-repo-cancel")
                                .ghost()
                                .label("Cancel")
                                .disabled(d.busy)
                                .on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.close_dialog(window, cx)
                                    }),
                                ),
                        )
                        .child(
                            Button::new("create-repo-confirm")
                                .primary()
                                .label("Create")
                                .loading(d.busy)
                                .disabled(checked.is_err())
                                .on_click(cx.listener(|this, _, _, cx| this.submit_create_repo(cx))),
                        ),
                )
            }
        };
        Some(modal::modal(
            "ws-dialog-scrim",
            card,
            Self::close_dialog,
            cx,
        ))
    }
}

// ---- New session dialog rendering ------------------------------------------

impl Workspace {
    fn render_new_session(&self, d: &NewSessionDialog, cx: &mut Context<Self>) -> Stateful<Div> {
        let pr_mode = d.mode == NewSessionMode::PullRequest;
        let description = if pr_mode {
            "Picks up a teammate's open pull request: a worktree on its branch, \
             and merging pushes onto the same PR."
        } else {
            "Starts an agent in a fresh worktree and branch of this project."
        };
        let switch = ButtonGroup::new("ns-mode")
            .outline()
            .small()
            .child(
                Button::new("ns-mode-plain")
                    .icon(Lucide::GitBranch)
                    .label("New branch")
                    .selected(!pr_mode)
                    .disabled(d.busy),
            )
            .child(
                Button::new("ns-mode-pr")
                    .icon(Lucide::GitPullRequest)
                    .label("Pull request")
                    .tooltip("Open a teammate's pull request as a session")
                    .selected(pr_mode)
                    .disabled(d.busy),
            )
            .on_click(cx.listener(|this, clicks: &Vec<usize>, window, cx| {
                let mode = if clicks.contains(&1) {
                    NewSessionMode::PullRequest
                } else {
                    NewSessionMode::Plain
                };
                this.set_new_session_mode(mode, window, cx);
            }));
        let card = modal::card(
            if pr_mode { 620. } else { 500. },
            "New session",
            Some(description.into()),
            cx,
        )
        .id("new-session-dialog")
        .child(h_flex().child(switch))
        .child(modal::field(
            "Agent",
            Select::new(&d.agent).disabled(d.busy),
            cx,
        ));
        let card = if pr_mode {
            self.render_pr_mode(d, card, cx)
        } else {
            card.child(modal::field(
                "Base branch",
                Input::new(&d.base).disabled(d.busy),
                cx,
            ))
            .child(modal::field(
                "First prompt",
                Textarea::new(&d.prompt).disabled(d.busy),
                cx,
            ))
            .children(self.render_open_in(d, cx))
        };
        let action =
            d.pr.selected_pr()
                .map(|p| pr_rules::row_action(p, &self.sessions));
        let (label, enabled) = if pr_mode {
            (
                pr_rules::primary_label(action.as_ref()),
                matches!(action, Some(RowAction::Start | RowAction::Open(_))),
            )
        } else {
            ("Create", true)
        };
        // Each session's worktree costs a full copy here (#190).
        let storage = self
            .render_storage_notice("ns-storage", cx)
            .map(|n| div().rounded_md().overflow_hidden().child(n));
        let damaged = d.damaged.then(|| self.render_damaged_repo(cx));
        card.children(storage)
            .when_some(d.error.clone(), |el, e| el.child(modal::error_line(e, cx)))
            .children(damaged)
            .child(
                modal::footer()
                    .child(
                        Button::new("ns-cancel").ghost().label("Cancel").on_click(
                            cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                        ),
                    )
                    .child(
                        Button::new("ns-create")
                            .primary()
                            .label(label)
                            .loading(d.busy)
                            .disabled(!enabled)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_new_session(window, cx)
                            })),
                    ),
            )
    }

    /// "This repo looks damaged — Check & repair…" under a `RepoDamaged`
    /// error.
    fn render_damaged_repo(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        h_flex()
            .gap_2()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(theme.warning)
            .child(
                Icon::new(Lucide::TriangleAlert)
                    .small()
                    .text_color(theme.warning),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .child(repo_repair::DAMAGED_HINT),
            )
            .child(
                Button::new("ns-repair")
                    .small()
                    .outline()
                    .label(repo_repair::ACTION_LABEL)
                    .on_click(cx.listener(|this, _, window, cx| {
                        let (id, name) = (this.project.id.clone(), this.project.name.clone());
                        crate::repo_repair::open(&id, &name, window, cx);
                    })),
            )
    }

    /// The Pull request mode: filter + refresh, the PR list.
    fn render_pr_mode(
        &self,
        d: &NewSessionDialog,
        card: Stateful<Div>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let search = h_flex()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(&d.pr_filter).cleanable(true).disabled(d.busy)),
            )
            .child(
                Button::new("ns-pr-refresh")
                    .ghost()
                    .icon(Lucide::RefreshCw)
                    .tooltip("Ask GitHub again")
                    .loading(d.pr.loading)
                    .disabled(d.busy)
                    .on_click(cx.listener(|this, _, _, cx| this.load_pull_requests(true, cx))),
            );
        let muted = cx.theme().muted_foreground;
        let note = |text: &'static str| {
            div()
                .py_6()
                .w_full()
                .text_center()
                .text_sm()
                .text_color(muted)
                .child(text)
                .into_any_element()
        };
        let body: AnyElement = match &d.pr.list {
            ListState::Loading => note("Loading pull requests…"),
            ListState::Failed(e) => v_flex()
                .py_2()
                .gap_2()
                .child(modal::error_line(e.clone().into(), cx))
                .child(
                    h_flex().child(
                        Button::new("ns-pr-retry")
                            .outline()
                            .small()
                            .icon(Lucide::RefreshCw)
                            .label("Try again")
                            .loading(d.pr.loading)
                            .disabled(d.busy)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.load_pull_requests(true, cx)),
                            ),
                    ),
                )
                .into_any_element(),
            ListState::Loaded(prs) if prs.is_empty() => note("No open pull requests."),
            ListState::Loaded(prs) => {
                let query = d.pr_filter.read(cx).value().to_string();
                let hits = pr_rules::filter(prs, &query);
                if hits.is_empty() {
                    note("No pull request matches.")
                } else {
                    let rows: Vec<AnyElement> = hits
                        .into_iter()
                        .map(|(ix, _)| self.render_pr_row(&prs[ix], d, cx))
                        .collect();
                    v_flex()
                        .id("ns-pr-list")
                        .max_h(px(320.))
                        .overflow_y_scroll()
                        .gap_1()
                        .children(rows)
                        .into_any_element()
                }
            }
        };
        let starting =
            d.pr.selected_pr()
                .filter(|p| pr_rules::row_action(p, &self.sessions) == RowAction::Start);
        let transcript = starting
            .filter(|p| p.has_transcript)
            .map(|_| self.render_transcript_choice(d, cx));
        let open_in = starting.and_then(|_| self.render_open_in(d, cx));
        card.child(search)
            .child(body)
            .children(transcript)
            .children(open_in)
    }

    /// "Their Claude conversation": resume it, show it and start fresh, or
    /// ignore it (only for a PR with a shared transcript).
    fn render_transcript_choice(&self, d: &NewSessionDialog, cx: &mut Context<Self>) -> Div {
        let radios = TranscriptChoice::ALL.into_iter().enumerate().fold(
            v_flex().gap_1p5(),
            |list, (ix, choice)| {
                list.child(
                    Radio::new(("ns-pr-transcript", ix))
                        .label(choice.label())
                        .checked(d.pr.transcript == choice)
                        .disabled(d.busy)
                        .on_click(cx.listener(move |this, _: &bool, _, cx| {
                            if let Some(Dialog::NewSession(d)) = &mut this.dialog {
                                d.pr.transcript = choice;
                                cx.notify();
                            }
                        })),
                )
            },
        );
        modal::field("Their Claude conversation", radios, cx)
    }

    /// "Open in: Console | Chat", as in the epic dialog; none for an agent
    /// that only has the chat view.
    fn render_open_in(&self, d: &NewSessionDialog, cx: &mut Context<Self>) -> Option<Div> {
        let agent = d.agent.read(cx).selected_value().map(|a| a.to_string());
        if agent.is_some_and(|a| agents::is_chat_only(&self.agents, &a)) {
            return None;
        }
        let row = h_flex()
            .gap_2()
            .items_center()
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child("Open in"),
            )
            .child(
                ButtonGroup::new("ns-open-in")
                    .outline()
                    .small()
                    .disabled(d.busy)
                    .child(
                        Button::new("ns-open-console")
                            .icon(Lucide::SquareTerminal)
                            .label("Console")
                            .tooltip("Claude Code's own terminal UI")
                            .selected(!d.open_in_chat),
                    )
                    .child(
                        Button::new("ns-open-chat")
                            .icon(Lucide::MessageSquare)
                            .label("Chat")
                            .tooltip("Vibe IDE's chat view (you can switch later)")
                            .selected(d.open_in_chat),
                    )
                    .on_click(cx.listener(|this, clicks: &Vec<usize>, _, cx| {
                        if let Some(Dialog::NewSession(d)) = &mut this.dialog {
                            d.open_in_chat = clicks.contains(&1);
                            cx.notify();
                        }
                    })),
            );
        Some(row)
    }

    /// One PR: `#N title`, draft and 💬 markers, `@author · ⎇ head ·
    /// updated 2h ago`, and "Open session" or the fork note on the right.
    fn render_pr_row(
        &self,
        pr: &PullRequestInfo,
        d: &NewSessionDialog,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let action = pr_rules::row_action(pr, &self.sessions);
        let selected = d.pr.selected == Some(pr.number);
        let pickable = !matches!(action, RowAction::Unsupported(_));
        let number = pr.number;
        let meta = [
            format!("@{}", pr.author),
            format!("⎇ {}", pr.head),
            pr_rules::updated_label(&pr.updated_at),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
        let on_click = cx.listener(move |this, ev: &ClickEvent, window, cx| {
            this.select_pr(number, cx);
            if ev.click_count() >= 2 {
                this.submit_pr_session(window, cx);
            }
        });
        let theme = cx.theme();
        let right: Option<AnyElement> = match &action {
            RowAction::Open(_) => Some(
                Tag::success()
                    .outline()
                    .xsmall()
                    .child("Open session")
                    .into_any_element(),
            ),
            RowAction::Unsupported(why) => Some(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(*why)
                    .into_any_element(),
            ),
            RowAction::Start => None,
        };
        h_flex()
            .id(SharedString::from(format!("ns-pr-{number}")))
            .w_full()
            .px_3()
            .py_2()
            .gap_3()
            .rounded_md()
            .border_1()
            .border_color(gpui::transparent_black())
            .when(selected, |el| {
                el.bg(theme.list_active)
                    .border_color(theme.list_active_border)
            })
            .when(pickable && !selected, |el| {
                el.cursor_pointer().hover(|s| s.bg(theme.secondary_hover))
            })
            .when(!pickable, |el| el.opacity(0.5))
            .when(pickable, |el| el.on_click(on_click))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .min_w_0()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("#{number}")),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(pr.title.clone()),
                            )
                            .when(pr.draft, |el| {
                                el.child(Tag::secondary().outline().xsmall().child("Draft"))
                            })
                            .when(pr.has_transcript, |el| {
                                el.child(
                                    div()
                                        .id(SharedString::from(format!("ns-pr-chat-{number}")))
                                        .flex_shrink_0()
                                        .text_sm()
                                        .child("💬")
                                        .tooltip(|window, cx| {
                                            Tooltip::new(
                                                "A teammate shared their Claude conversation",
                                            )
                                            .build(window, cx)
                                        }),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .child(meta),
                    ),
            )
            .children(right)
            .into_any_element()
    }
}
