//! The Issues view: the project's open GitHub issues (as the daemon last
//! fetched them), epics as an expandable tree, and **Start session**.
//!
//! `ListIssues` each time the view is shown (the cached copy, plus the
//! daemon's local checks: a remote added since) and on Refresh
//! (`refresh: true`); `Issues` pushes (after a publish, a background
//! refresh) replace the list. Starting a session is the workspace's job
//! (it owns the session tabs): this view emits
//! [`IssuesViewEvent::StartSession`], after asking "one session or one per
//! child" for an epic, and the workspace calls
//! [`IssuesView::start_finished`].

use std::collections::{HashMap, HashSet};

use gpui::prelude::*;
use gpui::{AnyElement, Context, EventEmitter, FontWeight, Render, SharedString, Window, div, px};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Selectable, Sizable,
    button::{Button, ButtonGroup, ButtonVariants},
    h_flex,
    menu::{DropdownMenu, PopupMenu, PopupMenuItem},
    spinner::Spinner,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ClientMsg, IssueList, IssueSessionMode, ServerMsg};

use crate::backend::{Backend, error_text};
use crate::logic::Generation;
use crate::logic::plan::{self as rules, IssueAuthor, IssueRow, IssueSort};
use crate::modal;

/// Emitted to the workspace.
#[derive(Debug, Clone)]
pub enum IssuesViewEvent {
    /// Show an error toast.
    Error(String),
    /// Switch to this session's tab.
    OpenSession(String),
    /// "Connect GitHub": open Settings → Accounts.
    OpenAccounts,
    /// "Create repo": the workspace's Create repo dialog.
    CreateRepo,
    /// Start work on an issue (`StartIssueSession`); `chat`: in the chat
    /// view.
    StartSession {
        number: u64,
        mode: IssueSessionMode,
        chat: bool,
    },
}

pub struct IssuesView {
    backend: Option<Backend>,
    project_id: String,
    generation: Generation,
    /// The view was shown once (the list was asked for).
    loaded: bool,
    list: Option<IssueList>,
    /// `ListIssues` in flight (`true`: a refresh).
    loading: Option<bool>,
    /// The last request failed (no list at all, or a refresh).
    error: Option<SharedString>,
    /// Epics whose children are hidden.
    collapsed: HashSet<u64>,
    /// Tab labels of the project's sessions, by id (for "working on it").
    labels: HashMap<String, String>,
    /// `StartIssueSession` in flight for this issue.
    starting: Option<u64>,
    /// An epic waiting for "one session or one per child".
    choice: Option<u64>,
    /// That dialog's "Open in: Console | Chat" (kept for the next epic).
    open_in_chat: bool,
    /// Everyone's issues, mine, or others'.
    who: IssueAuthor,
    /// The top-level issues' order.
    sort: IssueSort,
}

impl EventEmitter<IssuesViewEvent> for IssuesView {}

impl IssuesView {
    pub fn new(backend: Option<Backend>, project_id: String) -> Self {
        Self {
            backend,
            project_id,
            generation: Generation::default(),
            loaded: false,
            list: None,
            loading: None,
            error: None,
            collapsed: HashSet::new(),
            labels: HashMap::new(),
            starting: None,
            choice: None,
            open_in_chat: false,
            who: IssueAuthor::All,
            sort: IssueSort::Newest,
        }
    }

    /// The view is being shown: the cached list, every time (cheap: the
    /// daemon's cache plus local checks, so a remote or an account added
    /// since shows up).
    pub fn shown(&mut self, cx: &mut Context<Self>) {
        self.loaded = true;
        self.load(false, cx);
    }

    /// The project has no GitHub remote yet, per the last list (`None`:
    /// none received yet).
    pub fn needs_repo(&self) -> Option<bool> {
        self.list.as_ref().map(|l| l.needs_repo)
    }

    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        self.generation.bump();
        self.loading = None;
        self.starting = None;
        let connected = backend.is_some();
        self.backend = backend;
        if connected && self.loaded {
            self.load(false, cx);
        }
        cx.notify();
    }

    /// The project's session tab labels (for the sessions working on an
    /// issue).
    pub fn set_session_labels(&mut self, labels: HashMap<String, String>, cx: &mut Context<Self>) {
        if labels != self.labels {
            self.labels = labels;
            cx.notify();
        }
    }

    pub fn on_server_msgs(&mut self, msgs: &[ServerMsg], cx: &mut Context<Self>) {
        for msg in msgs {
            match msg {
                ServerMsg::Issues(list) if list.project_id == self.project_id => {
                    self.list = Some((**list).clone());
                    cx.notify();
                }
                // An account was connected or disconnected.
                ServerMsg::Connectors(_) if self.loaded => self.load(false, cx),
                _ => {}
            }
        }
    }

    /// The workspace's `StartIssueSession` finished (`error`: why not).
    pub fn start_finished(&mut self, error: Option<String>, cx: &mut Context<Self>) {
        self.starting = None;
        if let Some(e) = error {
            cx.emit(IssuesViewEvent::Error(format!(
                "Could not start a session: {e}"
            )));
        }
        cx.notify();
    }

    fn load(&mut self, refresh: bool, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else {
            return;
        };
        if self.loading.is_some() {
            return;
        }
        self.loading = Some(refresh);
        let fut = b.request(ClientMsg::ListIssues {
            project_id: self.project_id.clone(),
            refresh,
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.loading = None;
                match reply {
                    Ok(ServerMsg::Issues(list)) => {
                        this.error = None;
                        this.list = Some(*list);
                    }
                    Ok(other) => this.error = Some(format!("unexpected reply {other:?}").into()),
                    Err(e) => this.error = Some(error_text(&e).into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Start session on issue `number`: an epic with open children asks
    /// first.
    fn start(&mut self, number: u64, cx: &mut Context<Self>) {
        let Some(list) = &self.list else { return };
        let Some(issue) = list.issues.iter().find(|i| i.number == number) else {
            return;
        };
        if rules::start_needs_choice(issue, &list.issues) {
            self.choice = Some(number);
            cx.notify();
        } else {
            self.start_with(number, IssueSessionMode::Single, cx);
        }
    }

    fn start_with(&mut self, number: u64, mode: IssueSessionMode, cx: &mut Context<Self>) {
        if self.starting.is_some() {
            return;
        }
        if self.backend.is_none() {
            cx.emit(IssuesViewEvent::Error("Not connected to vibed.".into()));
            return;
        }
        // Only the epic dialog offers the chat view.
        let chat = self.choice.take().is_some() && self.open_in_chat;
        self.starting = Some(number);
        cx.emit(IssuesViewEvent::StartSession { number, mode, chat });
        cx.notify();
    }

    fn toggle_epic(&mut self, number: u64, cx: &mut Context<Self>) {
        if !self.collapsed.remove(&number) {
            self.collapsed.insert(number);
        }
        cx.notify();
    }

    // ---- rendering ---------------------------------------------------------

    fn render_header(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let refreshing = self.loading == Some(true);
        let age = self
            .list
            .as_ref()
            .map(|l| rules::fetched_label(l.fetched_at));
        h_flex()
            .flex_shrink_0()
            .h(px(44.))
            .px_4()
            .gap_3()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(Lucide::CircleDot).small())
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Open issues"))
                    .when_some(age, |el, age| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(age),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(self.render_author_filter(cx))
                    .child(self.render_sort(cx))
                    .child(
                        Button::new("issues-refresh")
                            .small()
                            .ghost()
                            .icon(IconName::RefreshCw)
                            .label("Refresh")
                            .loading(refreshing)
                            .disabled(self.backend.is_none() || self.loading.is_some())
                            .tooltip("Fetch the issues from GitHub now")
                            .on_click(cx.listener(|this, _, _, cx| this.load(true, cx))),
                    ),
            )
            .into_any_element()
    }

    /// The logged-in GitHub login, as of the last fetch.
    fn viewer(&self) -> Option<&str> {
        self.list
            .as_ref()
            .and_then(|l| l.viewer.as_deref())
            .filter(|v| !v.is_empty())
    }

    /// "Everyone | Mine | Others".
    fn render_author_filter(&self, cx: &Context<Self>) -> AnyElement {
        let viewer = self.viewer().map(str::to_string);
        let known = viewer.is_some();
        IssueAuthor::ALL
            .into_iter()
            .enumerate()
            .fold(
                ButtonGroup::new("issues-who").outline().small(),
                |group, (ix, who)| {
                    let tip = match (who, &viewer) {
                        (IssueAuthor::All, _) => "Issues opened by anyone".to_string(),
                        (_, None) => {
                            "Refresh first: who is logged in to GitHub isn't known yet".to_string()
                        }
                        (IssueAuthor::Mine, Some(me)) => format!("Issues opened by @{me}"),
                        (IssueAuthor::Others, Some(me)) => {
                            format!("Issues opened by anyone but @{me}")
                        }
                    };
                    group.child(
                        Button::new(("issues-who", ix))
                            .label(who.label())
                            .tooltip(tip)
                            .selected(self.who == who)
                            .disabled(who != IssueAuthor::All && !known),
                    )
                },
            )
            .on_click(cx.listener(|this, clicks: &Vec<usize>, _, cx| {
                if let Some(who) = clicks.first().and_then(|ix| IssueAuthor::ALL.get(*ix)) {
                    this.who = *who;
                    cx.notify();
                }
            }))
            .into_any_element()
    }

    /// "Sort: Newest ▾".
    fn render_sort(&self, cx: &Context<Self>) -> AnyElement {
        let weak = cx.entity().downgrade();
        let current = self.sort;
        Button::new("issues-sort")
            .small()
            .ghost()
            .icon(Lucide::ArrowUpDown)
            .label(format!("Sort: {}", current.label()))
            .tooltip("The order of the top-level issues (children stay under their epic)")
            .dropdown_menu(move |menu: PopupMenu, _, _| {
                IssueSort::ALL.into_iter().fold(menu, |menu, sort| {
                    let weak = weak.clone();
                    menu.item(
                        PopupMenuItem::new(sort.label())
                            .checked(sort == current)
                            .on_click(move |_, _, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.sort = sort;
                                    cx.notify();
                                });
                            }),
                    )
                })
            })
            .into_any_element()
    }

    /// Notes above the list: GitHub unavailable, a failed refresh.
    fn render_notes(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let mut out = Vec::new();
        let list = self.list.as_ref();
        if let Some(l) = list
            && let Some(why) = l.unavailable.clone()
        {
            let buttons = rules::banner_buttons(Some(&why), l.needs_repo);
            out.push(
                h_flex()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(theme.warning.opacity(0.12))
                    .text_sm()
                    .child(
                        Icon::new(Lucide::TriangleAlert)
                            .small()
                            .text_color(theme.warning),
                    )
                    .child(div().flex_1().min_w_0().child(why))
                    .when(buttons.create_repo, |el| {
                        el.child(
                            Button::new("issues-create-repo")
                                .xsmall()
                                .primary()
                                .icon(Lucide::Github)
                                .label("Create repo")
                                .disabled(self.backend.is_none())
                                .tooltip("Create a GitHub repository for this project")
                                .on_click(
                                    cx.listener(|_, _, _, cx| cx.emit(IssuesViewEvent::CreateRepo)),
                                ),
                        )
                    })
                    .when(buttons.connect, |el| {
                        el.child(
                            Button::new("issues-connect")
                                .xsmall()
                                .outline()
                                .icon(Lucide::Github)
                                .label("Connect GitHub…")
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.emit(IssuesViewEvent::OpenAccounts)
                                })),
                        )
                    })
                    .into_any_element(),
            );
        }
        let stale = match (list, &self.error) {
            (Some(_), Some(e)) => Some(e.to_string()),
            (Some(l), None) => l.error.clone(),
            _ => None,
        };
        if let Some(e) = stale {
            out.push(
                h_flex()
                    .gap_2()
                    .px_3()
                    .py_1p5()
                    .rounded_md()
                    .bg(theme.secondary)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(Icon::new(Lucide::Info).xsmall())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(format!("Showing the cached copy (out of date): {e}")),
                    )
                    .into_any_element(),
            );
        }
        out
    }

    fn render_row(&self, ix: usize, row: &IssueRow, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let i = row.issue;
        let number = i.number;
        let url = i.url.clone();
        let starting = self.starting == Some(number);
        let connected = self.backend.is_some() && self.starting.is_none();
        let chevron = if row.epic && row.children > 0 {
            let icon = if row.collapsed {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            };
            div()
                .id(("issue-fold", ix))
                .flex_shrink_0()
                .cursor_pointer()
                .text_color(theme.muted_foreground)
                .hover(|st| st.text_color(theme.foreground))
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_epic(number, cx)))
                .child(Icon::new(icon).small())
                .into_any_element()
        } else {
            div().flex_shrink_0().w(px(16.)).into_any_element()
        };
        let sessions: Vec<(String, String)> = i
            .sessions
            .iter()
            .map(|id| {
                let label = self
                    .labels
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| "a session".into());
                (id.clone(), label)
            })
            .collect();
        let blocked = (!i.blocked_by.is_empty()).then(|| {
            let refs: Vec<String> = i.blocked_by.iter().map(|n| format!("#{n}")).collect();
            format!("blocked by {}", refs.join(", "))
        });
        let tip: SharedString = format!("Open #{number} on GitHub").into();
        let start_label = if row.epic && row.children > 0 {
            "Start…"
        } else {
            "Start session"
        };
        h_flex()
            .id(("issue-row", ix))
            .pl(px(12. + row.depth as f32 * 22.))
            .pr_3()
            .py_2()
            .gap_2()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .hover(|st| st.bg(theme.secondary_hover))
            .child(chevron)
            .child(
                div()
                    .flex_shrink_0()
                    .font_family(crate::fonts::mono())
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(format!("#{number}")),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .when(row.epic, |el| el.font_weight(FontWeight::SEMIBOLD))
                                    .child(i.title.clone()),
                            )
                            .when(row.epic && row.children > 0, |el| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(format!(
                                            "{} child issue{}",
                                            row.children,
                                            if row.children == 1 { "" } else { "s" }
                                        )),
                                )
                            }),
                    )
                    .when(
                        !i.author.is_empty()
                            || !i.labels.is_empty()
                            || blocked.is_some()
                            || !sessions.is_empty(),
                        |el| {
                            el.child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1()
                                    .text_xs()
                                    .when(!i.author.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .text_color(theme.muted_foreground)
                                                .child(format!("@{}", i.author)),
                                        )
                                    })
                                    .children(i.labels.iter().map(|l| {
                                        div()
                                            .px_1p5()
                                            .rounded_sm()
                                            .bg(theme.secondary)
                                            .text_color(theme.muted_foreground)
                                            .child(l.clone())
                                    }))
                                    .when_some(blocked, |el, b| {
                                        el.child(div().text_color(theme.warning).child(b))
                                    })
                                    .children(sessions.into_iter().enumerate().map(
                                        |(k, (id, label))| {
                                            div()
                                                .id(SharedString::from(format!(
                                                    "issue-session-{ix}-{k}"
                                                )))
                                                .flex()
                                                .gap_1()
                                                .items_center()
                                                .px_1p5()
                                                .rounded_sm()
                                                .bg(theme.info.opacity(0.15))
                                                .text_color(theme.info)
                                                .cursor_pointer()
                                                .hover(|st| st.underline())
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    cx.emit(IssuesViewEvent::OpenSession(
                                                        id.clone(),
                                                    ))
                                                }))
                                                .child("●")
                                                .child(label)
                                        },
                                    )),
                            )
                        },
                    ),
            )
            .child(
                Button::new(("issue-open", ix))
                    .xsmall()
                    .ghost()
                    .icon(Lucide::ExternalLink)
                    .tooltip(tip)
                    .on_click(move |_, _, cx| cx.open_url(&url)),
            )
            .child(
                Button::new(("issue-start", ix))
                    .xsmall()
                    .outline()
                    .icon(Lucide::Play)
                    .label(start_label)
                    .loading(starting)
                    .disabled(!connected)
                    .tooltip(if row.epic && row.children > 0 {
                        "Start work on this epic: one session, or one per child issue"
                    } else {
                        "Start a session that works on this issue (its merge closes it)"
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.start(number, cx))),
            )
            .into_any_element()
    }

    /// "One session for the whole epic" vs "one per child issue" vs an
    /// Epic session (a coordinator running sub-agents).
    fn render_choice(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let number = self.choice?;
        let list = self.list.as_ref()?;
        let issue = list.issues.iter().find(|i| i.number == number)?;
        let children = rules::issue_rows(&list.issues, &HashSet::new())
            .into_iter()
            .filter(|r| r.issue.parent == Some(number) || issue.children.contains(&r.issue.number))
            .count();
        let card = modal::card(
            480.,
            format!("Start work on epic #{number}"),
            Some(issue.title.clone().into()),
            cx,
        )
        .id("epic-start-dialog")
        .child(
            v_flex()
                .gap_2()
                .child(
                    Button::new("epic-single")
                        .outline()
                        .w_full()
                        .label("One session for the whole epic")
                        .tooltip("Its merge closes the epic and all its children")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.start_with(number, IssueSessionMode::Single, cx)
                        })),
                )
                .child(
                    Button::new("epic-per-child")
                        .outline()
                        .w_full()
                        .label(format!(
                            "One session per child issue ({children}, in dependency order)"
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.start_with(number, IssueSessionMode::PerChild, cx)
                        })),
                )
                .child(
                    Button::new("epic-coordinated")
                        .outline()
                        .w_full()
                        .label(
                            "Epic session: sub-agents build each child, reviewed and merged for you",
                        )
                        .tooltip(
                            "One session coordinates: children run in waves that wait for their \
                             blockers, and each is reviewed and merged into its branch",
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.start_with(number, IssueSessionMode::Epic, cx)
                        })),
                )
                .child(
                    h_flex()
                        .pt_2()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child("Open in"),
                        )
                        .child(
                            ButtonGroup::new("epic-open-in")
                                .outline()
                                .small()
                                .child(
                                    Button::new("epic-open-console")
                                        .icon(Lucide::SquareTerminal)
                                        .label("Console")
                                        .tooltip("Claude Code's own terminal UI")
                                        .selected(!self.open_in_chat),
                                )
                                .child(
                                    Button::new("epic-open-chat")
                                        .icon(Lucide::MessageSquare)
                                        .label("Chat")
                                        .tooltip("Vibe IDE's chat view (you can switch later)")
                                        .selected(self.open_in_chat),
                                )
                                .on_click(cx.listener(|this, clicks: &Vec<usize>, _, cx| {
                                    this.open_in_chat = clicks.contains(&1);
                                    cx.notify();
                                })),
                        ),
                ),
        )
        .child(
            modal::footer().child(Button::new("epic-cancel").ghost().label("Cancel").on_click(
                cx.listener(|this, _, _, cx| {
                    this.choice = None;
                    cx.notify();
                }),
            )),
        );
        Some(modal::modal(
            "epic-start-scrim",
            card,
            |this: &mut Self, _, cx| {
                this.choice = None;
                cx.notify();
            },
            cx,
        ))
    }
}

impl Render for IssuesView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = self.render_header(cx);
        let notes = self.render_notes(cx);
        let choice = self.render_choice(cx);
        let theme = cx.theme();
        let mut body = v_flex()
            .id("issues-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        match &self.list {
            None => {
                body = body.child(
                    div().p_4().child(match &self.error {
                        Some(e) => modal::error_line(e.clone(), cx).into_any_element(),
                        None => h_flex()
                            .gap_2()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(Spinner::new().small())
                            .child("Loading issues…")
                            .into_any_element(),
                    }),
                );
            }
            Some(list) => {
                let rows = rules::issue_rows_by(
                    &list.issues,
                    &self.collapsed,
                    self.who,
                    self.viewer(),
                    self.sort,
                );
                if rows.is_empty() {
                    let any_open = list.issues.iter().any(|i| i.open);
                    body = body.child(
                        div()
                            .p_4()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(if list.fetched_at == 0 {
                                "No issues fetched yet. Refresh to load them from GitHub."
                            } else if any_open && self.who == IssueAuthor::Mine {
                                "None of the open issues are yours."
                            } else if any_open && self.who == IssueAuthor::Others {
                                "Every open issue is yours."
                            } else {
                                "No open issues. Plan some in the Plan tab."
                            }),
                    );
                }
                for (ix, row) in rows.iter().enumerate() {
                    body = body.child(self.render_row(ix, row, cx));
                }
            }
        }
        v_flex()
            .size_full()
            .relative()
            .bg(theme.background)
            .child(header)
            .when(!notes.is_empty(), |el| {
                el.child(v_flex().p_3().gap_2().children(notes))
            })
            .child(body)
            .children(choice)
    }
}
