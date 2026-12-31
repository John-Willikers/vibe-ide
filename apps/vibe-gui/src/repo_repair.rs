//! The "Check & repair" dialog for a project repo a crash damaged: lists
//! what `CheckRepo` finds, runs `RepairRepo`, shows its log and what is
//! left. The steps are [`logic::repo_repair`].
//!
//! One [`RepairCenter`] per app, drawn by the app shell over everything.
//! Open it from anywhere with [`open`]: the New session dialog (when git
//! failed with `RepoDamaged`), the project list's card menu and the
//! "Git: check & repair" command use it.

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, FontWeight, Global, Render, SharedString,
    Window, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    spinner::Spinner,
    tag::Tag,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ClientMsg, RepoProblem, ServerMsg};

use crate::backend::{Backend, error_text};
use crate::logic::Generation;
use crate::logic::repo_repair::{self as flow, RepairFlow, Step};
use crate::modal;

const WIDTH: f32 = 620.;
/// Height the problem list and the log scroll at.
const LIST_MAX_H: f32 = 260.;

/// The app's [`RepairCenter`], for [`open`].
struct CenterHandle(Entity<RepairCenter>);

impl Global for CenterHandle {}

/// Open "Check & repair" for project `project_id` (`name` for the title)
/// and start the check. An open dialog for another project is replaced
/// unless it is busy.
pub fn open(project_id: &str, name: &str, window: &mut Window, cx: &mut App) {
    match RepairCenter::global(cx) {
        Some(c) => c.update(cx, |c, cx| c.open(project_id, name, window, cx)),
        None => log::warn!("no repair center to check project {project_id}"),
    }
}

pub struct RepairCenter {
    backend: Option<Backend>,
    generation: Generation,
    dialog: Option<Dialog>,
    next_id: u64,
}

struct Dialog {
    /// This dialog instance: replies for an older one are dropped.
    id: u64,
    flow: RepairFlow,
    focus: FocusHandle,
}

impl RepairCenter {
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

    pub fn is_open(&self) -> bool {
        self.dialog.is_some()
    }

    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        self.generation.bump();
        self.backend = backend;
        if let Some(d) = &mut self.dialog {
            match d.flow.step {
                Step::Checking => d
                    .flow
                    .checked(Err("The connection to vibed was lost.".into())),
                Step::Repairing(_) => d.flow.repaired(Err(
                    "The connection to vibed was lost during the repair. Check again to see \
                     where it got to."
                        .into(),
                )),
                _ => {}
            }
        }
        cx.notify();
    }

    fn open(&mut self, project_id: &str, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(d) = &self.dialog
            && (d.flow.busy() || d.flow.project_id == project_id)
        {
            if !d.flow.busy() {
                self.check(cx);
            }
            return;
        }
        self.next_id += 1;
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        self.dialog = Some(Dialog {
            id: self.next_id,
            flow: RepairFlow::new(project_id, name),
            focus,
        });
        self.send_check(cx);
        cx.notify();
    }

    /// "Check again".
    fn check(&mut self, cx: &mut Context<Self>) {
        if let Some(d) = &mut self.dialog
            && d.flow.recheck()
        {
            self.send_check(cx);
            cx.notify();
        }
    }

    fn send_check(&mut self, cx: &mut Context<Self>) {
        let Some(d) = &mut self.dialog else {
            return;
        };
        let Some(b) = &self.backend else {
            d.flow.checked(Err(
                "Not connected to vibed. Reconnect and try again.".into()
            ));
            return;
        };
        let fut = b.request(ClientMsg::CheckRepo {
            project_id: d.flow.project_id.clone(),
        });
        let id = d.id;
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let Some(d) = this.dialog.as_mut().filter(|d| d.id == id) else {
                    return;
                };
                d.flow.checked(match reply {
                    Ok(ServerMsg::RepoHealth(h)) => Ok(*h),
                    Ok(other) => Err(format!("unexpected reply: {other:?}")),
                    Err(e) => Err(error_text(&e)),
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn repair(&mut self, cx: &mut Context<Self>) {
        let Some(d) = &mut self.dialog else {
            return;
        };
        let Some(b) = &self.backend else {
            d.flow.error = Some("Not connected to vibed. Reconnect and try again.".into());
            cx.notify();
            return;
        };
        if !d.flow.start_repair() {
            return;
        }
        let fut = b.request(ClientMsg::RepairRepo {
            project_id: d.flow.project_id.clone(),
        });
        let id = d.id;
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let Some(d) = this.dialog.as_mut().filter(|d| d.id == id) else {
                    return;
                };
                d.flow.repaired(match reply {
                    Ok(ServerMsg::RepoRepaired(r)) => Ok(*r),
                    Ok(other) => Err(format!("unexpected reply: {other:?}")),
                    Err(e) => Err(error_text(&e)),
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn close(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        // A running repair finishes in the daemon either way; keep its
        // answer on screen.
        if self.dialog.as_ref().is_some_and(|d| !d.flow.busy()) {
            self.dialog = None;
            cx.notify();
        }
    }

    fn render_dialog(&self, d: &Dialog, cx: &mut Context<Self>) -> AnyElement {
        let f = &d.flow;
        let theme = cx.theme();
        let title = format!("Check & repair \u{201c}{}\u{201d}", f.name);
        let summary = f.summary();
        let mut body = v_flex().gap_3();
        if f.busy() {
            body = body.child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(Spinner::new().small())
                    .child(summary.clone()),
            );
        } else if !summary.is_empty() {
            body = body.child(div().text_sm().child(summary.clone()));
        }
        if let Step::Repaired(r) = &f.step {
            body = body.child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child("What the repair did"),
                    )
                    .child(
                        v_flex()
                            .id("repair-log")
                            .max_h(px(LIST_MAX_H))
                            .overflow_y_scroll()
                            .gap_0p5()
                            .p_2()
                            .rounded_md()
                            .bg(theme.secondary)
                            .text_xs()
                            .font_family(crate::fonts::mono())
                            .children(r.log.iter().map(|l| div().child(l.clone()))),
                    )
                    .when_some(r.backup_dir.clone(), |el, b| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!("The damaged files are kept in {b}.")),
                        )
                    }),
            );
        }
        let problems = f.problems();
        if !problems.is_empty() {
            body = body.child(
                v_flex()
                    .id("repair-problems")
                    .max_h(px(LIST_MAX_H))
                    .overflow_y_scroll()
                    .gap_2()
                    .children(problems.iter().map(|p| render_problem(p, cx))),
            );
        }
        let card = modal::card(
            WIDTH,
            title,
            Some(SharedString::from(
                "A crash can leave git's own files (config, HEAD, the index, branch refs, \
                 worktree links) empty or full of zero bytes, and then every git command \
                 fails.",
            )),
            cx,
        )
        .id("repair-dialog")
        .track_focus(&d.focus)
        .child(body)
        .when_some(f.error.clone(), |el, e| {
            el.child(modal::error_line(e.into(), cx))
        })
        .child(self.render_footer(f, cx));
        modal::modal("repair-scrim", card, Self::close, cx)
    }

    fn render_footer(&self, f: &RepairFlow, cx: &mut Context<Self>) -> AnyElement {
        let repairing = matches!(f.step, Step::Repairing(_));
        modal::footer()
            .child(
                Button::new("repair-close")
                    .ghost()
                    .label("Close")
                    .disabled(f.busy())
                    .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
            )
            .child(
                Button::new("repair-recheck")
                    .ghost()
                    .label("Check again")
                    .disabled(f.busy() || self.backend.is_none())
                    .on_click(cx.listener(|this, _, _, cx| this.check(cx))),
            )
            .when(f.can_repair() || repairing, |el| {
                el.child(
                    Button::new("repair-run")
                        .primary()
                        .label("Repair")
                        .loading(repairing)
                        .disabled(!f.can_repair() || self.backend.is_none())
                        .on_click(cx.listener(|this, _, _, cx| this.repair(cx))),
                )
            })
            .into_any_element()
    }
}

fn render_problem(p: &RepoProblem, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let tag = if p.fixable {
        Tag::warning()
    } else {
        Tag::danger()
    };
    h_flex()
        .items_start()
        .gap_2()
        .child(
            div().flex_shrink_0().pt(px(2.)).child(
                Icon::new(Lucide::TriangleAlert)
                    .small()
                    .text_color(if p.fixable {
                        theme.warning
                    } else {
                        theme.danger
                    }),
            ),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    h_flex()
                        .gap_2()
                        .child(tag.small().child(flow::kind_label(p.kind)))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_sm()
                                .font_family(crate::fonts::mono())
                                .child(p.path.clone()),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(p.reason.clone()),
                )
                .when(!p.fixable, |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme.danger)
                            .child("Repair can't fix this one."),
                    )
                }),
        )
        .into_any_element()
}

impl Render for RepairCenter {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dialog = self.dialog.as_ref().map(|d| self.render_dialog(d, cx));
        div().size_full().relative().children(dialog)
    }
}
