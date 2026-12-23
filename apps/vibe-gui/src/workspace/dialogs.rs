//! The workspace's dialogs: New session, End session, unsaved changes,
//! "master is read-only", delete confirmation and Create repo (see
//! [`super::planner`]).

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, FontWeight, SharedString, Subscription, Window, div};
use gpui_component::{
    ActiveTheme, Disableable, IndexPath,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    select::{Select, SelectItem, SelectState},
    tooltip::Tooltip,
};
use vibe_proto::{AgentInfo, AgentProtocol, ClientMsg, FileScope, ServerMsg};

use crate::backend::error_text;
use crate::logic::agents;
use crate::logic::editor as edit;
use crate::logic::merge as merge_rules;
use crate::logic::plan as plan_rules;
use crate::modal;

use super::Workspace;
use super::center::FileKey;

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
    pub(super) busy: bool,
    pub(super) error: Option<SharedString>,
    pub(super) _subs: Vec<Subscription>,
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
        base.update(cx, |s, cx| s.focus(window, cx));
        self.next_dialog_id += 1;
        self.dialog = Some(Dialog::NewSession(NewSessionDialog {
            id: self.next_dialog_id,
            agent,
            base,
            prompt,
            busy: false,
            error: None,
            _subs: vec![sub],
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
        if self.backend.is_none() {
            d.error = Some("Not connected to vibed. Reconnect and try again.".into());
            cx.notify();
            return;
        }
        let agent = d.agent.read(cx).selected_value().map(|a| a.to_string());
        let base = Some(d.base.read(cx).value().trim().to_string()).filter(|s| !s.is_empty());
        let prompt = Some(d.prompt.read(cx).value().trim().to_string()).filter(|s| !s.is_empty());
        d.busy = true;
        d.error = None;
        let id = d.id;
        self.creating = false; // the dialog's own request
        self.create_session(agent, base, prompt, Some(id), cx);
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
            Dialog::NewSession(d) => {
                modal::card(
                    500.,
                    "New session",
                    Some("Starts an agent in a fresh worktree and branch of this project.".into()),
                    cx,
                )
                .id("new-session-dialog")
                .child(modal::field(
                    "Agent",
                    Select::new(&d.agent).disabled(d.busy),
                    cx,
                ))
                .child(modal::field(
                    "Base branch",
                    Input::new(&d.base).disabled(d.busy),
                    cx,
                ))
                .child(modal::field(
                    "First prompt",
                    Textarea::new(&d.prompt).disabled(d.busy),
                    cx,
                ))
                .when_some(d.error.clone(), |el, e| el.child(modal::error_line(e, cx)))
                .child(
                    modal::footer()
                        .child(Button::new("ns-cancel").ghost().label("Cancel").on_click(
                            cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                        ))
                        .child(
                            Button::new("ns-create")
                                .primary()
                                .label("Create")
                                .loading(d.busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_new_session(window, cx)
                                })),
                        ),
                )
            }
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
