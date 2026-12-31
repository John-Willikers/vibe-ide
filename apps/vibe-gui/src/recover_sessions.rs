//! The "Recover sessions…" dialog (#197): the project's sessions vibed lost
//! track of (`FindLostSessions`: a worktree, branch or Claude transcript
//! left behind by a crash or a lost `sessions.json`), each with a Recover
//! button (`RecoverSession`). A recovered session is back in the session
//! list, exited: Restart resumes its conversation in its worktree.
//!
//! One [`RecoverCenter`] per app, drawn by the app shell over everything;
//! open it from anywhere with [`open`] (the project card's menu, the
//! workspace's "N lost sessions" hint, the command palette). The labels
//! are [`logic::lost_sessions`].

use std::collections::HashMap;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, FontWeight, Global, Render,
    ScrollHandle, SharedString, Window, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    h_flex,
    notification::Notification,
    spinner::Spinner,
    tag::Tag,
    v_flex,
};
use vibe_proto::{ClientMsg, LostSession, ServerMsg};

use crate::backend::{Backend, error_text};
use crate::logic::Generation;
use crate::logic::lost_sessions as labels;
use crate::modal;

const WIDTH: f32 = 640.;
/// Height of the list at most.
const LIST_MAX_H: f32 = 380.;

pub use labels::ACTION_LABEL;

/// Emitted to the app shell.
#[derive(Debug, Clone)]
pub enum RecoverEvent {
    /// A lost session of `project_id` is listed again; `remaining` are
    /// still lost.
    Recovered {
        project_id: String,
        remaining: usize,
    },
    /// The dialog listed `count` lost sessions of `project_id`.
    Found { project_id: String, count: usize },
}

/// The app's [`RecoverCenter`], for [`open`].
struct CenterHandle(Entity<RecoverCenter>);

impl Global for CenterHandle {}

/// Open "Recover sessions…" for project `project_id`.
pub fn open(project_id: &str, window: &mut Window, cx: &mut App) {
    match RecoverCenter::global(cx) {
        Some(c) => c.update(cx, |c, cx| c.open(project_id, window, cx)),
        None => log::warn!("no recover center to recover sessions of {project_id}"),
    }
}

pub struct RecoverCenter {
    backend: Option<Backend>,
    generation: Generation,
    dialog: Option<Dialog>,
    next_id: u64,
}

struct Dialog {
    /// This dialog instance: replies for an older one are dropped.
    id: u64,
    project_id: String,
    loading: bool,
    error: Option<String>,
    sessions: Vec<LostSession>,
    /// The session being recovered.
    busy: Option<String>,
    /// Why recovering a row failed, by session id.
    row_errors: HashMap<String, String>,
    /// Sessions recovered while the dialog was open.
    recovered: usize,
    scroll: ScrollHandle,
    focus: FocusHandle,
}

impl EventEmitter<RecoverEvent> for RecoverCenter {}

impl RecoverCenter {
    pub fn new(_cx: &mut Context<Self>) -> Self {
        Self {
            backend: None,
            generation: Generation::default(),
            dialog: None,
            next_id: 0,
        }
    }

    /// Make `center` the one [`open`] uses.
    pub fn install(center: &Entity<Self>, cx: &mut App) {
        cx.set_global(CenterHandle(center.clone()));
    }

    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<CenterHandle>().map(|h| h.0.clone())
    }

    /// The dialog is on screen (the app draws [`Self`] then).
    pub fn is_open(&self) -> bool {
        self.dialog.is_some()
    }

    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        self.generation.bump();
        self.backend = backend;
        if let Some(d) = &mut self.dialog {
            d.loading = false;
            if d.busy.take().is_some() {
                d.error = Some(
                    "The connection to vibed was lost. Check the session list, then try again."
                        .into(),
                );
            }
        }
        cx.notify();
    }

    /// See [`open`].
    pub fn open(&mut self, project_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.next_id += 1;
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        self.dialog = Some(Dialog {
            id: self.next_id,
            project_id: project_id.to_string(),
            loading: true,
            error: None,
            sessions: Vec::new(),
            busy: None,
            row_errors: HashMap::new(),
            recovered: 0,
            scroll: ScrollHandle::new(),
            focus,
        });
        self.load(window, cx);
        cx.notify();
    }

    fn close(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog.as_ref().is_some_and(|d| d.busy.is_none()) {
            self.dialog = None;
            cx.notify();
        }
    }

    /// Ask the daemon for the project's lost sessions.
    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = &mut self.dialog else {
            return;
        };
        let Some(backend) = self.backend.clone() else {
            d.loading = false;
            d.error = Some("Not connected to vibed. Reconnect and try again.".into());
            return;
        };
        d.loading = true;
        d.error = None;
        let id = d.id;
        let token = self.generation.current();
        let fut = backend.request(ClientMsg::FindLostSessions {
            project_id: d.project_id.clone(),
        });
        cx.spawn_in(window, async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let Some(d) = this.dialog.as_mut().filter(|d| d.id == id) else {
                    return;
                };
                d.loading = false;
                match reply {
                    Ok(ServerMsg::LostSessions { sessions, .. }) => {
                        d.row_errors
                            .retain(|k, _| sessions.iter().any(|s| &s.id == k));
                        d.sessions = sessions;
                        let ev = RecoverEvent::Found {
                            project_id: d.project_id.clone(),
                            count: d.sessions.len(),
                        };
                        cx.emit(ev);
                    }
                    Ok(other) => d.error = Some(format!("unexpected reply: {other:?}")),
                    Err(e) => d.error = Some(error_text(&e)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn recover(&mut self, session_id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(d) = &mut self.dialog else {
            return;
        };
        if d.busy.is_some() {
            return;
        }
        d.busy = Some(session_id.clone());
        d.row_errors.remove(&session_id);
        let id = d.id;
        let token = self.generation.current();
        let fut = backend.request(ClientMsg::RecoverSession {
            project_id: d.project_id.clone(),
            id: session_id.clone(),
        });
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let reply = fut.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let Some(d) = this.dialog.as_mut().filter(|d| d.id == id) else {
                    return;
                };
                d.busy = None;
                match reply {
                    Ok(ServerMsg::SessionCreated(info)) => {
                        let name = d
                            .sessions
                            .iter()
                            .find(|s| s.id == session_id)
                            .map(labels::title)
                            .unwrap_or_else(|| info.branch.clone());
                        d.sessions.retain(|s| s.id != session_id);
                        d.recovered += 1;
                        window.push_notification(
                            Notification::success(format!(
                                "Recovered \u{201c}{name}\u{201d}. Restart it to resume its \
                                 conversation."
                            )),
                            cx,
                        );
                        let ev = RecoverEvent::Recovered {
                            project_id: d.project_id.clone(),
                            remaining: d.sessions.len(),
                        };
                        cx.emit(ev);
                    }
                    Ok(other) => {
                        d.row_errors
                            .insert(session_id, format!("unexpected reply: {other:?}"));
                    }
                    Err(e) => {
                        d.row_errors.insert(session_id, error_text(&e));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_row(&self, d: &Dialog, l: &LostSession, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let busy = d.busy.as_deref() == Some(l.id.as_str());
        let sid = l.id.clone();
        let error = d.row_errors.get(&l.id).cloned();
        let tag = if l.needs_repair {
            Some(Tag::warning().small().child("needs repair"))
        } else if l.worktree_path.is_none() {
            Some(Tag::secondary().small().child("folder gone"))
        } else {
            None
        };
        let detail = labels::detail(l);
        h_flex()
            .id(SharedString::from(format!("lost-{}", l.id)))
            .w_full()
            .items_start()
            .gap_3()
            .p_3()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .min_w_0()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(labels::title(l)),
                            )
                            .children(tag),
                    )
                    .when(!detail.is_empty(), |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(detail),
                        )
                    })
                    .when_some(l.worktree_path.clone(), |el, p| {
                        el.child(
                            div()
                                .text_xs()
                                .truncate()
                                .font_family(crate::fonts::mono())
                                .text_color(theme.muted_foreground)
                                .child(crate::logic::tilde_path(&p, crate::logic::home())),
                        )
                    })
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.foreground.opacity(0.8))
                            .child(labels::plan(l)),
                    )
                    .when_some(error, |el, e| el.child(modal::error_line(e.into(), cx))),
            )
            .child(
                Button::new(SharedString::from(format!("recover-{}", l.id)))
                    .small()
                    .primary()
                    .label("Recover")
                    .loading(busy)
                    .disabled(d.busy.is_some() || self.backend.is_none())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.recover(sid.clone(), window, cx)
                    })),
            )
            .into_any_element()
    }

    fn render_dialog(&self, d: &Dialog, cx: &mut Context<Self>) -> AnyElement {
        let rows: Vec<AnyElement> = d
            .sessions
            .iter()
            .map(|l| self.render_row(d, l, cx))
            .collect();
        let theme = cx.theme();
        let body: AnyElement = if d.loading {
            h_flex()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().small())
                .child("Looking for worktrees, branches and transcripts\u{2026}")
                .into_any_element()
        } else if rows.is_empty() && d.error.is_none() {
            div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(if d.recovered > 0 {
                    "All lost sessions are back in the session list."
                } else {
                    "No lost sessions: every worktree vibed made for this project is listed."
                })
                .into_any_element()
        } else {
            v_flex()
                .id("lost-rows")
                .max_h(px(LIST_MAX_H))
                .gap_2()
                .overflow_y_scroll()
                .track_scroll(&d.scroll)
                .children(rows)
                .into_any_element()
        };
        let busy = d.busy.is_some();
        let footer = modal::footer()
            .child(
                Button::new("lost-refresh")
                    .ghost()
                    .label("Look again")
                    .disabled(busy || d.loading)
                    .on_click(cx.listener(|this, _, window, cx| this.load(window, cx))),
            )
            .child(
                Button::new("lost-close")
                    .label("Close")
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
            );
        let card = modal::card(
            WIDTH,
            "Recover sessions",
            Some(SharedString::from(
                "Sessions vibed lost track of (after a crash or a lost session list) whose \
                 worktree, branch or Claude transcript is still here. A recovered session \
                 comes back stopped: Restart resumes it where it left off.",
            )),
            cx,
        )
        .id("recover-dialog")
        .track_focus(&d.focus)
        .child(body)
        .when_some(d.error.clone(), |el, e| {
            el.child(modal::error_line(e.into(), cx))
        })
        .child(footer);
        modal::modal("recover-scrim", card, Self::close, cx)
    }
}

impl Render for RecoverCenter {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dialog = self.dialog.as_ref().map(|d| self.render_dialog(d, cx));
        div().size_full().relative().children(dialog)
    }
}
