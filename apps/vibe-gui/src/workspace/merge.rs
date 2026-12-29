//! The "Ready to merge" panel (right side of the center column) and the
//! archived-sessions dropdown.
//!
//! Opening the panel asks the daemon for a `MergePreview` (diff stats,
//! uncommitted work, a conflict pre-check, whether a PR is possible and a
//! suggested title/body). Merge sends `Merge` with
//! `MergeStrategy::LocalWithMessage` or `PullRequest`. After a local merge
//! the panel offers to end the session (remove its worktree); after a PR
//! is opened it shows the link (and **Actions**: the Actions view on the
//! session's branch) and polls `PrStatus` every
//! [`PR_POLL_INTERVAL`] while open, with "Merge PR (squash)". Failed
//! GitHub Actions checks can be re-run from there (`ActionControl` with
//! `RerunFailed`, once per workflow run), or handed to the session's agent
//! with **Fix with AI** (the failed jobs' log tails via `ActionLog`, sent
//! as a message right away).
//!
//! On a teammate's PR the session picked up (`MergePreview::pr_adopted`)
//! the push reads "Push to #N (@author's PR)", only the commit message
//! applies, and "Merge PR" asks first. When origin has commits the
//! worktree lacks (`behind_remote`), a **Pull N new commits** row
//! (`PullSessionBranch`) comes ahead of the push, which waits for it.
//!
//! Every async result checks the workspace generation and the panel's
//! own id, so a reply for a closed (or reopened) panel is dropped.

use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    Animation, AnimationExt, AnyElement, Context, Entity, FontWeight, SharedString, Task,
    Transformation, Window, div, percentage, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Selectable, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputState, Textarea, TextareaState},
    notification::Notification,
    spinner::Spinner,
    tooltip::Tooltip,
    v_flex,
};
use vibe_proto::{
    ActionOp, ArchivedSession, ClientMsg, MergePreview, MergeResult, MergeStrategy, PrMergeMethod,
    PrState, PrStatus, ServerMsg, SessionStatus,
};

use crate::backend::error_text;
use crate::logic::merge::{self as rules, CheckTone, PR_POLL_INTERVAL, Strategy};
use gpui_kit_assets::IconName as Lucide;

use super::{Source, Workspace, mono};

/// Width of the merge panel.
const PANEL_WIDTH: f32 = 440.;

/// Wait after a check re-run request before re-reading the PR status.
const RERUN_SETTLE: std::time::Duration = std::time::Duration::from_secs(2);

/// Where the panel is in the flow.
pub(super) enum Stage {
    /// Choosing a strategy and writing the message.
    Form,
    /// Merged locally into the base branch.
    LocalMerged { message: SharedString },
    /// A pull request exists.
    Pr {
        url: String,
        status: Option<PrStatus>,
        status_error: Option<SharedString>,
        /// `MergePr` in flight.
        merging: bool,
    },
}

pub(super) struct MergePanel {
    pub(super) id: u64,
    pub(super) session_id: String,
    pub(super) preview: Option<MergePreview>,
    pub(super) loading: bool,
    pub(super) error: Option<SharedString>,
    /// Conflicts reported by a failed merge (on top of the pre-check).
    pub(super) conflicts: Vec<String>,
    pub(super) strategy: Strategy,
    pub(super) title: Entity<InputState>,
    pub(super) body: Entity<TextareaState>,
    /// Commit message for uncommitted work pushed to an open PR.
    pub(super) push_message: Entity<InputState>,
    /// `Merge` in flight (opening a PR or pushing to it too).
    pub(super) busy: bool,
    pub(super) stage: Stage,
    /// "End session (remove worktree)" once merged.
    pub(super) end_after: bool,
    /// `EndSession` in flight.
    pub(super) ending: bool,
    pub(super) poll: Option<Task<()>>,
    /// Actions run ids with a re-run request in flight.
    pub(super) rerunning: Vec<u64>,
    /// **Fix with AI** in flight (reading logs, then sending).
    pub(super) fixing: bool,
    /// `PullSessionBranch` in flight.
    pub(super) pulling: bool,
    /// "Merge PR" pressed on someone else's PR: asking first.
    pub(super) confirm_merge: bool,
}

impl MergePanel {
    /// The merge is done (locally, or the PR merged on GitHub).
    fn merged(&self) -> bool {
        match &self.stage {
            Stage::LocalMerged { .. } => true,
            Stage::Pr { status, .. } => status.as_ref().is_some_and(|s| s.state == PrState::Merged),
            Stage::Form => false,
        }
    }
}

impl Workspace {
    /// Does the GUI know of a pull request for this session?
    pub(super) fn has_known_pr(&self, session_id: &str) -> bool {
        self.known_prs.contains_key(session_id)
    }

    pub(super) fn open_merge_panel(
        &mut self,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .merge_panel
            .as_ref()
            .is_some_and(|p| p.session_id == session_id)
        {
            // Already open: look again (there may be new work).
            self.load_merge_preview(cx);
            return;
        }
        let title = cx.new(|cx| InputState::new(window, cx).placeholder("Title"));
        let body = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx).placeholder("Description");
            s.set_rows(9, cx);
            s
        });
        let push_message = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Commit message")
                .default_value(rules::FOLLOW_UP_MESSAGE)
        });
        self.next_dialog_id += 1;
        self.merge_panel = Some(MergePanel {
            id: self.next_dialog_id,
            session_id,
            preview: None,
            loading: true,
            error: None,
            conflicts: Vec::new(),
            strategy: Strategy::Local,
            title,
            body,
            push_message,
            busy: false,
            stage: Stage::Form,
            end_after: true,
            ending: false,
            poll: None,
            rerunning: Vec::new(),
            fixing: false,
            pulling: false,
            confirm_merge: false,
        });
        self.load_merge_preview(cx);
        cx.notify();
    }

    /// The session's files changed: if the panel shows it as merged, look
    /// again (new work makes it mergeable again); with a PR, look again so
    /// the "not on the PR" line shows the new work.
    pub(super) fn merge_panel_session_changed(&mut self, session_id: &str, cx: &mut Context<Self>) {
        let stale = self.merge_panel.as_ref().is_some_and(|p| {
            p.session_id == session_id
                && (p.merged() || matches!(p.stage, Stage::Pr { .. }))
                && !p.busy
                && !p.ending
        });
        if stale {
            log::info!("merge panel: session {session_id} changed; re-checking");
            self.load_merge_preview(cx);
        }
    }

    pub(super) fn close_merge_panel(&mut self, cx: &mut Context<Self>) {
        if self.merge_panel.take().is_some() {
            self.refocus_terminal(cx);
            cx.notify();
        }
    }

    /// The open panel if it is still panel `id`.
    fn panel_mut(&mut self, id: u64) -> Option<&mut MergePanel> {
        self.merge_panel.as_mut().filter(|p| p.id == id)
    }

    fn load_merge_preview(&mut self, cx: &mut Context<Self>) {
        let Some(p) = &mut self.merge_panel else {
            return;
        };
        let Some(b) = &self.backend else {
            p.loading = false;
            p.error = Some("Not connected to vibed.".into());
            return;
        };
        p.loading = true;
        let (id, sid) = (p.id, p.session_id.clone());
        let fut = b.request(ClientMsg::MergePreview {
            session_id: sid.clone(),
        });
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                match reply {
                    Ok(ServerMsg::MergePreview(preview)) => this.on_preview(id, *preview, cx),
                    Ok(other) => {
                        if let Some(p) = this.panel_mut(id) {
                            p.loading = false;
                            p.error = Some(format!("unexpected reply: {other:?}").into());
                        }
                    }
                    Err(e) => {
                        if let Some(p) = this.panel_mut(id) {
                            p.loading = false;
                            p.error = Some(error_text(&e).into());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn on_preview(&mut self, id: u64, preview: MergePreview, cx: &mut Context<Self>) {
        let daemon_title = self
            .sessions
            .iter()
            .find(|s| s.id == preview.session_id)
            .and_then(|s| s.title.clone());
        let term_title = self.numbers.term_title(&preview.session_id);
        let title = rules::initial_title(
            &preview.suggested_title,
            daemon_title.as_deref(),
            term_title.as_deref(),
        );
        if let Some(url) = &preview.pr_url {
            self.known_prs
                .insert(preview.session_id.clone(), url.clone());
        }
        log::info!(
            "merge preview {}: {} ahead, {} uncommitted, merged {}, new since merge {}, clean {}",
            preview.branch,
            preview.ahead_commits,
            preview.uncommitted_files,
            preview.merged,
            preview.merged_before,
            preview.clean
        );
        let Some(p) = self.panel_mut(id) else { return };
        p.loading = false;
        p.error = None;
        // Shown as merged, but there's new work: back to the form.
        if p.merged() && !preview.merged && !preview.nothing_to_merge {
            p.stage = Stage::Form;
            p.conflicts.clear();
        }
        p.strategy = rules::initial_strategy(&preview);
        let body = preview.suggested_body.clone();
        let existing_pr = preview.pr_url.clone();
        let in_pr_stage =
            matches!(&p.stage, Stage::Pr { url, .. } if Some(url) == existing_pr.as_ref());
        p.preview = Some(preview);
        let (title_input, body_input) = (p.title.clone(), p.body.clone());
        // Setting an input's text needs the window.
        let handle = self.window;
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                title_input.update(cx, |s, cx| s.set_value(title, window, cx));
                body_input.update(cx, |s, cx| s.set_value(body, window, cx));
            });
        });
        if let Some(url) = existing_pr.filter(|_| !in_pr_stage) {
            self.enter_pr_stage(id, url, cx);
        }
    }

    pub(super) fn set_merge_strategy(&mut self, strategy: Strategy, cx: &mut Context<Self>) {
        if let Some(p) = &mut self.merge_panel
            && !p.busy
        {
            p.strategy = strategy;
            cx.notify();
        }
    }

    pub(super) fn submit_merge(&mut self, cx: &mut Context<Self>) {
        let Some(b) = self.backend.clone() else {
            self.toast_later("Not connected to vibed.", cx);
            return;
        };
        let Some(p) = &mut self.merge_panel else {
            return;
        };
        let Some(preview) = &p.preview else { return };
        let title = p.title.read(cx).value().to_string();
        let body = p.body.read(cx).value().to_string();
        if rules::submit_blocker(preview, p.strategy, &title, p.busy).is_some() {
            return;
        }
        let (title, mut body) = rules::trimmed_message(&title, &body);
        let strategy = match p.strategy {
            Strategy::Local => MergeStrategy::LocalWithMessage { title, body },
            Strategy::PullRequest => {
                // Onto someone else's PR the (hidden) description doesn't
                // apply: the title is just the commit message.
                if rules::adopted_push_label(preview).is_some() {
                    body.clear();
                }
                MergeStrategy::PullRequest { title, body }
            }
        };
        let base = preview.base.clone();
        let local = p.strategy == Strategy::Local;
        p.busy = true;
        p.error = None;
        p.conflicts.clear();
        let id = p.id;
        let fut = b.request(ClientMsg::Merge {
            session_id: p.session_id.clone(),
            strategy,
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                match reply {
                    Ok(ServerMsg::MergeResult(r)) => this.on_merge_result(id, r, local, &base, cx),
                    Ok(other) => this.merge_failed(id, format!("unexpected reply: {other:?}")),
                    Err(e) => this.merge_failed(id, error_text(&e)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn merge_failed(&mut self, id: u64, msg: String) {
        if let Some(p) = self.panel_mut(id) {
            p.busy = false;
            p.error = Some(msg.into());
        }
    }

    fn on_merge_result(
        &mut self,
        id: u64,
        r: MergeResult,
        local: bool,
        base: &str,
        cx: &mut Context<Self>,
    ) {
        if !r.ok {
            if let Some(p) = self.panel_mut(id) {
                p.busy = false;
                p.error = Some(r.message.into());
                p.conflicts = r.conflicts;
            }
            return;
        }
        if local {
            if let Some(p) = self.panel_mut(id) {
                p.busy = false;
                p.stage = Stage::LocalMerged {
                    message: r.message.into(),
                };
            }
            self.toast_success_later(format!("Merged into {base}"), cx);
            // What's now there to push.
            self.load_base_sync(false, cx);
            return;
        }
        let Some(url) = r.pr_url else {
            self.merge_failed(id, "the daemon reported a PR but sent no link".into());
            return;
        };
        let mut opened = true;
        if let Some(p) = self.panel_mut(id) {
            p.busy = false;
            opened = p.preview.as_ref().is_none_or(|pv| pv.pr_url.is_none());
            let sid = p.session_id.clone();
            self.known_prs.insert(sid, url.clone());
        }
        if opened {
            self.toast_success_later("Pull request opened", cx);
        } else {
            self.toast_success_later(r.message, cx);
        }
        self.enter_pr_stage(id, url, cx);
        // The work was committed and pushed: refresh the summary.
        self.load_merge_preview(cx);
    }

    /// Show the PR and start polling its status.
    fn enter_pr_stage(&mut self, id: u64, url: String, cx: &mut Context<Self>) {
        let Some(p) = self.panel_mut(id) else { return };
        p.stage = Stage::Pr {
            url,
            status: None,
            status_error: None,
            merging: false,
        };
        let token = self.generation.current();
        let task = cx.spawn(async move |this, cx| {
            loop {
                let target = this.update(cx, |this, _| {
                    if !this.generation.is_current(token) {
                        return None;
                    }
                    let p = this.merge_panel.as_ref().filter(|p| p.id == id)?;
                    Some((this.backend.clone()?, p.session_id.clone()))
                });
                let Ok(Some((backend, session_id))) = target else {
                    return;
                };
                let reply = backend.request(ClientMsg::PrStatus { session_id }).await;
                let keep = this
                    .update(cx, |this, cx| {
                        let keep = this.on_pr_status(id, reply);
                        cx.notify();
                        keep
                    })
                    .unwrap_or(false);
                if !keep {
                    return;
                }
                cx.background_executor().timer(PR_POLL_INTERVAL).await;
            }
        });
        if let Some(p) = self.panel_mut(id) {
            p.poll = Some(task);
        }
    }

    /// Apply a `PrStatus` reply; `false` stops polling.
    fn on_pr_status(
        &mut self,
        id: u64,
        reply: Result<ServerMsg, vibe_transport::TransportError>,
    ) -> bool {
        let Some(p) = self.panel_mut(id) else {
            return false;
        };
        let Stage::Pr {
            status,
            status_error,
            ..
        } = &mut p.stage
        else {
            return false;
        };
        match reply {
            Ok(ServerMsg::PrStatus(s)) => {
                *status = Some(s);
                *status_error = None;
            }
            Ok(other) => *status_error = Some(format!("unexpected reply: {other:?}").into()),
            Err(e) => *status_error = Some(error_text(&e).into()),
        }
        rules::should_poll(status.as_ref())
    }

    pub(super) fn refresh_pr_status(&mut self, cx: &mut Context<Self>) {
        let Some(p) = &self.merge_panel else { return };
        if let Stage::Pr { url, .. } = &p.stage {
            let (id, url) = (p.id, url.clone());
            self.enter_pr_stage(id, url, cx);
            cx.notify();
        }
    }

    /// Re-run the failed jobs of these GitHub Actions runs (one
    /// `ActionControl { RerunFailed }` each), toast the result, then re-read
    /// the PR status so the checks show as pending again.
    pub(super) fn rerun_checks(&mut self, runs: Vec<u64>, cx: &mut Context<Self>) {
        let Some(b) = self.backend.clone() else {
            self.toast_later("Not connected to vibed.", cx);
            return;
        };
        let project_id = self.project.id.clone();
        let Some(p) = &mut self.merge_panel else {
            return;
        };
        let runs: Vec<u64> = runs
            .into_iter()
            .filter(|r| !p.rerunning.contains(r))
            .collect();
        if runs.is_empty() {
            return;
        }
        p.rerunning.extend(&runs);
        let id = p.id;
        // `request` sends right away: the re-runs go out together.
        let requests: Vec<_> = runs
            .iter()
            .map(|&run_id| {
                b.request(ClientMsg::ActionControl {
                    project_id: project_id.clone(),
                    run_id,
                    op: ActionOp::RerunFailed,
                })
            })
            .collect();
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let mut errors = Vec::new();
            for fut in requests {
                match fut.await {
                    Ok(ServerMsg::Ok) => {}
                    Ok(other) => errors.push(format!("unexpected reply: {other:?}")),
                    Err(e) => errors.push(error_text(&e)),
                }
            }
            let ok = runs.len() - errors.len();
            if ok > 0 {
                // GitHub takes a moment to queue the new attempts.
                cx.background_executor().timer(RERUN_SETTLE).await;
            }
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let Some(p) = this.panel_mut(id) else { return };
                p.rerunning.retain(|r| !runs.contains(r));
                if ok > 0 {
                    this.toast_success_later(rules::rerun_toast(ok), cx);
                    this.refresh_pr_status(cx);
                }
                if !errors.is_empty() {
                    this.toast_later(format!("Re-run failed: {}", errors.join("; ")), cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// **Fix with AI**: read the log tails of the failed Actions jobs (a
    /// few), build one prompt and send it to the session's agent right
    /// away, then bring the session's view to the front. A log that can't
    /// be read is noted in the prompt; the send still happens.
    pub(super) fn fix_checks(&mut self, cx: &mut Context<Self>) {
        let Some(b) = self.backend.clone() else {
            self.toast_later("Not connected to vibed.", cx);
            return;
        };
        let project_id = self.project.id.clone();
        let Some(p) = &mut self.merge_panel else {
            return;
        };
        let Stage::Pr {
            status: Some(pr), ..
        } = &p.stage
        else {
            return;
        };
        if p.fixing || !rules::any_failed(&pr.checks) {
            return;
        }
        let pr = pr.clone();
        p.fixing = true;
        let (id, session_id) = (p.id, p.session_id.clone());
        // `request` sends right away: the log reads go out together.
        let reads: Vec<_> = rules::fix_log_jobs(&pr.checks)
            .into_iter()
            .map(|(name, job_id)| {
                let fut = b.request(ClientMsg::ActionLog {
                    project_id: project_id.clone(),
                    job_id,
                });
                (name, fut)
            })
            .collect();
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let mut logs = Vec::new();
            let mut unread = 0;
            for (name, fut) in reads {
                match fut.await {
                    Ok(ServerMsg::ActionLog { text, .. }) => logs.push((name, text)),
                    Ok(other) => {
                        log::warn!("ActionLog for {name}: unexpected reply {other:?}");
                        unread += 1;
                    }
                    Err(e) => {
                        log::warn!("ActionLog for {name}: {}", error_text(&e));
                        unread += 1;
                    }
                }
            }
            let prompt = rules::fix_checks_prompt(&pr, &logs);
            let failed = pr
                .checks
                .iter()
                .filter(|c| rules::check_tone(c) == CheckTone::Fail)
                .count();
            let sent = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) || this.panel_mut(id).is_none() {
                    return None;
                }
                let Some(view) = this.session_views.get(&session_id).cloned() else {
                    if let Some(p) = this.panel_mut(id) {
                        p.fixing = false;
                    }
                    this.toast_later("The session's view isn't open.", cx);
                    cx.notify();
                    return None;
                };
                // The session comes to the front so the user watches it work.
                this.select_session(session_id.clone(), cx);
                Some(view.update(cx, |v, cx| v.submit_to_agent(prompt, cx)))
            });
            let Ok(Some(sent)) = sent else { return };
            let result = sent.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                if let Some(p) = this.panel_mut(id) {
                    p.fixing = false;
                }
                match result {
                    Ok(()) => this.toast_success_later(rules::fix_checks_toast(failed, unread), cx),
                    Err(e) => this.toast_later(format!("Fix with AI: {e}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// "Merge PR": asks first when it's someone else's PR
    /// ([`rules::merge_confirm`]), then [`merge_pr`](Self::merge_pr).
    pub(super) fn ask_merge_pr(&mut self, cx: &mut Context<Self>) {
        let ask = self
            .merge_panel
            .as_ref()
            .and_then(|p| p.preview.as_ref())
            .is_some_and(|preview| rules::merge_confirm(preview).is_some());
        if ask {
            if let Some(p) = &mut self.merge_panel {
                p.confirm_merge = true;
            }
            cx.notify();
        } else {
            self.merge_pr(cx);
        }
    }

    pub(super) fn cancel_merge_pr(&mut self, cx: &mut Context<Self>) {
        if let Some(p) = &mut self.merge_panel {
            p.confirm_merge = false;
        }
        cx.notify();
    }

    /// **Pull N new commits**: `PullSessionBranch`, then a fresh preview
    /// (and PR status). Conflicts and refusals land in the error line.
    pub(super) fn pull_session_branch(&mut self, cx: &mut Context<Self>) {
        let Some(b) = self.backend.clone() else {
            self.toast_later("Not connected to vibed.", cx);
            return;
        };
        let Some(p) = &mut self.merge_panel else {
            return;
        };
        if p.pulling || p.busy {
            return;
        }
        p.pulling = true;
        p.error = None;
        let id = p.id;
        let fut = b.request(ClientMsg::PullSessionBranch {
            session_id: p.session_id.clone(),
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let result = match reply {
                    Ok(ServerMsg::MergeResult(r)) if r.ok => Ok(r.message),
                    Ok(ServerMsg::MergeResult(r)) => Err(r.message),
                    Ok(other) => Err(format!("unexpected reply: {other:?}")),
                    Err(e) => Err(error_text(&e)),
                };
                let Some(p) = this.panel_mut(id) else { return };
                p.pulling = false;
                let pr_stage = matches!(p.stage, Stage::Pr { .. });
                match result {
                    Ok(message) => {
                        this.toast_success_later(message, cx);
                    }
                    Err(e) => p.error = Some(e.into()),
                }
                // Either way the worktree may have moved (a stopped rebase).
                this.load_merge_preview(cx);
                if pr_stage {
                    this.refresh_pr_status(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn merge_pr(&mut self, cx: &mut Context<Self>) {
        let Some(b) = self.backend.clone() else {
            self.toast_later("Not connected to vibed.", cx);
            return;
        };
        let Some(p) = &mut self.merge_panel else {
            return;
        };
        p.confirm_merge = false;
        let id = p.id;
        let session_id = p.session_id.clone();
        let Stage::Pr {
            status, merging, ..
        } = &mut p.stage
        else {
            return;
        };
        if !rules::can_merge_pr(status.as_ref(), *merging) {
            return;
        }
        *merging = true;
        p.error = None;
        let fut = b.request(ClientMsg::MergePr {
            session_id,
            method: PrMergeMethod::Squash,
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let result = match reply {
                    Ok(ServerMsg::MergeResult(r)) if r.ok => Ok(()),
                    Ok(ServerMsg::MergeResult(r)) => Err(r.message),
                    Ok(other) => Err(format!("unexpected reply: {other:?}")),
                    Err(e) => Err(error_text(&e)),
                };
                let Some(p) = this.panel_mut(id) else { return };
                if let Stage::Pr { merging, .. } = &mut p.stage {
                    *merging = false;
                }
                match result {
                    Ok(()) => {
                        this.toast_success_later("Pull request merged", cx);
                        // Re-read the status: it now says Merged.
                        this.refresh_pr_status(cx);
                    }
                    Err(e) => p.error = Some(e.into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// "Push changes": commit any uncommitted work and push the branch to
    /// the open PR (`Merge { PullRequest }` again; the daemon pushes to the
    /// existing PR instead of opening one).
    pub(super) fn push_pr_changes(&mut self, cx: &mut Context<Self>) {
        let Some(b) = self.backend.clone() else {
            self.toast_later("Not connected to vibed.", cx);
            return;
        };
        let Some(p) = &mut self.merge_panel else {
            return;
        };
        if p.busy || !matches!(p.stage, Stage::Pr { merging: false, .. }) {
            return;
        }
        let Some(preview) = &p.preview else { return };
        if rules::not_on_pr_label(preview.unpushed_commits, preview.uncommitted_files).is_none()
            || preview.behind_remote > 0
            || p.pulling
        {
            return;
        }
        let typed = p.push_message.read(cx).value().trim().to_string();
        let title = if typed.is_empty() {
            rules::FOLLOW_UP_MESSAGE.to_string()
        } else {
            typed
        };
        p.busy = true;
        p.error = None;
        let id = p.id;
        let fut = b.request(ClientMsg::Merge {
            session_id: p.session_id.clone(),
            strategy: MergeStrategy::PullRequest {
                title,
                body: String::new(),
            },
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                match reply {
                    Ok(ServerMsg::MergeResult(r)) if r.ok => this.on_pushed(id, r.message, cx),
                    Ok(ServerMsg::MergeResult(r)) => this.merge_failed(id, r.message),
                    Ok(other) => this.merge_failed(id, format!("unexpected reply: {other:?}")),
                    Err(e) => this.merge_failed(id, error_text(&e)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn on_pushed(&mut self, id: u64, message: String, cx: &mut Context<Self>) {
        let Some(p) = self.panel_mut(id) else { return };
        p.busy = false;
        let input = p.push_message.clone();
        let handle = self.window;
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                input.update(cx, |s, cx| {
                    s.set_value(rules::FOLLOW_UP_MESSAGE, window, cx)
                });
            });
        });
        self.toast_success_later(message, cx);
        // The line goes away, and the push started new checks.
        self.load_merge_preview(cx);
        self.refresh_pr_status(cx);
    }

    /// The project's "Share Claude conversations" setting
    /// (`SetProjectShareTranscripts`): shown ticked right away, put back
    /// (with an error toast) if the daemon refuses.
    pub(super) fn set_share_transcripts(&mut self, share: bool, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else { return };
        let before = self.project.share_transcripts;
        self.project.share_transcripts = share;
        let fut = b.request(ClientMsg::SetProjectShareTranscripts {
            project_id: self.project.id.clone(),
            share,
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                let error = match reply {
                    Ok(ServerMsg::Ok) => return,
                    Ok(other) => format!("unexpected reply: {other:?}"),
                    Err(e) => error_text(&e),
                };
                this.project.share_transcripts = before;
                this.toast_later(format!("Could not change the sharing setting: {error}"), cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// The project's transcript sharing checkbox, for the PR form and the
    /// push row.
    fn render_share_checkbox(&self, id: &'static str, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        v_flex()
            .gap_0p5()
            .child(
                Checkbox::new(id)
                    .label(rules::SHARE_TRANSCRIPTS_LABEL)
                    .checked(self.project.share_transcripts)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.set_share_transcripts(*checked, cx)
                    })),
            )
            .child(
                div()
                    .pl_6()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(rules::SHARE_TRANSCRIPTS_HINT),
            )
            .into_any_element()
    }

    pub(super) fn set_end_after(&mut self, end: bool, cx: &mut Context<Self>) {
        if let Some(p) = &mut self.merge_panel {
            p.end_after = end;
            cx.notify();
        }
    }

    /// "Done" after a merge: end the session (if ticked) and close.
    pub(super) fn finish_merge(&mut self, cx: &mut Context<Self>) {
        let Some(p) = &mut self.merge_panel else {
            return;
        };
        if !p.end_after {
            self.close_merge_panel(cx);
            return;
        }
        let Some(b) = self.backend.clone() else {
            p.error = Some("Not connected to vibed.".into());
            cx.notify();
            return;
        };
        if p.ending {
            return;
        }
        p.ending = true;
        p.error = None;
        let (id, session_id) = (p.id, p.session_id.clone());
        let fut = b.request(ClientMsg::EndSession {
            session_id: session_id.clone(),
            cleanup: true,
            keep_branch: false,
        });
        let token = self.generation.current();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                match reply {
                    Ok(reply) => {
                        // Branches cleanup kept (unmerged commits) are reported.
                        if let ServerMsg::MergeResult(r) = reply {
                            this.toast_later(r.message, cx);
                        }
                        if this.merge_panel.as_ref().is_some_and(|p| p.id == id) {
                            this.merge_panel = None;
                        }
                        this.known_prs.remove(&session_id);
                        if let Some(mut info) =
                            this.sessions.iter().find(|s| s.id == session_id).cloned()
                        {
                            info.status = SessionStatus::Ended;
                            this.apply_session(info, Source::Push, cx);
                        }
                        this.toast_success_later("Session ended and archived", cx);
                        this.load_archived(cx);
                    }
                    Err(e) => {
                        if let Some(p) = this.panel_mut(id) {
                            p.ending = false;
                            p.error = Some(error_text(&e).into());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ---- archived sessions -------------------------------------------------

    pub(super) fn load_archived(&mut self, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else { return };
        let fut = b.request(ClientMsg::ListArchived {
            project_id: self.project.id.clone(),
        });
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                // On an older daemon or a transient error keep what we had.
                if let Ok(ServerMsg::Archived(list)) = reply {
                    this.archived = list;
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn toggle_archived(&mut self, cx: &mut Context<Self>) {
        self.archived_open = !self.archived_open;
        cx.notify();
    }

    /// **Fix**: hand the merge's problem to the session's agent, with a
    /// prompt that says what's wrong and what to do.
    fn fix_button(&self, id: &'static str, cx: &mut Context<Self>) -> AnyElement {
        Button::new(id)
            .small()
            .primary()
            .icon(Lucide::Sparkles)
            .label("Fix")
            .tooltip("Ask the session's agent to fix this (pastes a detailed prompt)")
            .on_click(cx.listener(|this, _, window, cx| this.fix_merge(window, cx)))
            .into_any_element()
    }

    fn fix_merge(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.merge_panel.as_ref() else {
            return;
        };
        let Some(preview) = p.preview.as_ref() else {
            return;
        };
        let prompt = rules::fix_prompt(
            preview,
            &p.conflicts,
            p.error.as_ref().map(|e| e.as_ref()),
            &self.project.path,
        );
        self.send_to_session(prompt, false, window, cx);
    }

    /// Success toast from any context (deferred to the window).
    pub(super) fn toast_success_later(
        &mut self,
        msg: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let msg = msg.into();
        let handle = self.window;
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                window.push_notification(Notification::success(msg), cx)
            });
        });
    }

    // ---- rendering ---------------------------------------------------------

    /// The panel, if open for the selected session.
    pub(super) fn render_merge_panel(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let p = self.merge_panel.as_ref()?;
        if self.selected.as_deref() != Some(p.session_id.as_str()) {
            return None;
        }
        let theme = cx.theme();
        let mut col = v_flex()
            .id("merge-panel-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_4()
            .gap_4();
        if p.loading && p.preview.is_none() {
            col = col.child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(Spinner::new().small())
                    .child("Checking the merge…"),
            );
        }
        if let Some(preview) = &p.preview {
            let info = theme.info;
            let closes = self
                .sessions
                .iter()
                .find(|s| s.id == p.session_id)
                .and_then(|s| crate::logic::plan::closes_line(&s.issues));
            col = col
                .child(self.render_merge_summary(preview, cx))
                .children(closes.map(|line| {
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .text_color(info)
                        .child(Icon::new(Lucide::CircleDot).small())
                        .child(line)
                }))
                .children(rules::remerge_note(preview).map(|note| {
                    bulk_box(
                        rules::BulkWarning {
                            headline: note,
                            lines: Vec::new(),
                        },
                        cx,
                    )
                }))
                .children(rules::branch_note(preview).map(|note| {
                    bulk_box(
                        rules::BulkWarning {
                            headline: note,
                            lines: Vec::new(),
                        },
                        cx,
                    )
                }))
                .child(self.render_conflicts(preview, &p.conflicts, cx))
                .children(rules::bulk_warning(preview).map(|w| bulk_box(w, cx)));
            col = match &p.stage {
                Stage::Form => col
                    .children(
                        self.render_pull_row(p, preview, cx)
                            .filter(|_| p.strategy == Strategy::PullRequest),
                    )
                    .child(self.render_merge_form(p, preview, cx)),
                Stage::LocalMerged { message } => {
                    let col = col.child(success_box(message.clone(), cx));
                    let col = if preview.has_remote {
                        col.child(
                            v_flex()
                                .gap_1()
                                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(
                                    format!("Push {} to origin when you're ready", preview.base),
                                ))
                                .child(self.render_sync_row("merge-sync", cx)),
                        )
                    } else {
                        col
                    };
                    col.child(self.render_finish(p, cx))
                }
                Stage::Pr {
                    url,
                    status,
                    status_error,
                    merging,
                } => {
                    let col = col.child(self.render_pr(
                        url,
                        status.as_ref(),
                        status_error.clone(),
                        *merging,
                        cx,
                    ));
                    let open = status.as_ref().is_none_or(|s| s.state == PrState::Open);
                    let col = if open && !preview.merged {
                        col.children(self.render_pull_row(p, preview, cx))
                            .children(self.render_push_row(p, preview, *merging, cx))
                    } else {
                        col
                    };
                    if p.merged() {
                        col.child(self.render_finish(p, cx))
                    } else {
                        col
                    }
                }
            };
        }
        if let Some(e) = p.error.clone() {
            col = col.child(crate::modal::error_line(e, cx));
            if matches!(p.stage, Stage::Form) && p.preview.is_some() {
                col = col.child(
                    h_flex()
                        .justify_end()
                        .child(self.fix_button("merge-fix-error", cx)),
                );
            }
        }
        let theme = cx.theme();
        Some(
            v_flex()
                .id("merge-panel")
                .flex_shrink_0()
                .w(px(PANEL_WIDTH))
                .h_full()
                .border_l_1()
                .border_color(theme.border)
                .bg(theme.sidebar)
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .h(px(40.))
                        .px_4()
                        .justify_between()
                        .border_b_1()
                        .border_color(theme.border)
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("Ready to merge"),
                        )
                        .child(
                            Button::new("merge-close")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .tooltip("Close")
                                .on_click(cx.listener(|this, _, _, cx| this.close_merge_panel(cx))),
                        ),
                )
                .child(col)
                .into_any_element(),
        )
    }

    fn render_merge_summary(&self, p: &MergePreview, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        v_flex()
            .gap_1()
            .text_sm()
            .child(
                div()
                    .font_family(mono())
                    .text_color(theme.foreground)
                    .child(format!("{}  ←  {}", p.base, rules::merge_source(p))),
            )
            .child(
                div()
                    .text_color(theme.muted_foreground)
                    .child(rules::files_summary(p)),
            )
            .child(
                div()
                    .text_color(theme.muted_foreground)
                    .child(rules::commits_summary(p)),
            )
            .into_any_element()
    }

    fn render_conflicts(
        &self,
        p: &MergePreview,
        extra: &[String],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let mut conflicts: Vec<&String> = p.conflicts.iter().chain(extra).collect();
        conflicts.sort();
        conflicts.dedup();
        if conflicts.is_empty() {
            return h_flex()
                .gap_2()
                .px_3()
                .py_2()
                .rounded_md()
                .bg(theme.success.opacity(0.12))
                .text_sm()
                .text_color(theme.success)
                .child(Icon::new(IconName::CircleCheck).small())
                .child(format!("No conflicts with {}", p.base))
                .into_any_element();
        }
        let n = conflicts.len();
        v_flex()
            .gap_1()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(theme.danger.opacity(0.12))
            .text_sm()
            .child(
                h_flex()
                    .gap_2()
                    .text_color(theme.danger)
                    .child(Icon::new(IconName::CircleX).small())
                    .child(format!(
                        "{n} conflicting file{} with {}",
                        if n == 1 { "" } else { "s" },
                        p.base
                    )),
            )
            .children(conflicts.into_iter().map(|c| {
                div()
                    .pl_6()
                    .font_family(mono())
                    .text_xs()
                    .text_color(theme.foreground)
                    .child(c.clone())
            }))
            .child(
                h_flex()
                    .pt_1()
                    .justify_end()
                    .child(self.fix_button("merge-fix-conflicts", cx)),
            )
            .into_any_element()
    }

    fn render_merge_form(
        &self,
        p: &MergePanel,
        preview: &MergePreview,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let local = p.strategy == Strategy::Local;
        let share = (!local).then(|| self.render_share_checkbox("merge-share-transcripts", cx));
        let theme = cx.theme();
        let pr_block = rules::pr_disabled_reason(preview);
        let strategy_button = |id: &'static str, label: &'static str, icon: IconName, on: bool| {
            let b = Button::new(id).small().icon(icon).label(label);
            if on { b.primary() } else { b.outline() }
        };
        let pr_button = strategy_button("merge-strategy-pr", "GitHub PR", IconName::Github, !local)
            .disabled(pr_block.is_some() || p.busy)
            .on_click(
                cx.listener(|this, _, _, cx| this.set_merge_strategy(Strategy::PullRequest, cx)),
            );
        let pr_button: AnyElement = match pr_block {
            // Disabled buttons don't show tooltips; the wrapper does.
            Some(why) => div()
                .id("merge-strategy-pr-wrap")
                .tooltip(move |window, cx| Tooltip::new(why).build(window, cx))
                .child(pr_button)
                .into_any_element(),
            None => pr_button.into_any_element(),
        };
        let title = p.title.read(cx).value().to_string();
        let blocker = rules::submit_blocker(preview, p.strategy, &title, p.busy);
        // Pushing onto someone else's open PR: its title and description
        // are theirs; only the commit message applies.
        let adopted_push = (!local)
            .then(|| rules::adopted_push_label(preview))
            .flatten();
        let (title_label, body_label) = if local || adopted_push.is_some() {
            ("Commit message", "Details")
        } else {
            ("Pull request title", "Description")
        };
        let submit_label = match (&adopted_push, local) {
            (Some(l), _) => l.clone(),
            (None, true) => "Merge".into(),
            (None, false) => "Create pull request".into(),
        };
        v_flex()
            .gap_3()
            .child(
                v_flex()
                    .gap_1p5()
                    .child(field_label("Merge with", cx))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                strategy_button(
                                    "merge-strategy-local",
                                    "Local merge",
                                    IconName::ArrowDown,
                                    local,
                                )
                                .disabled(p.busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_merge_strategy(Strategy::Local, cx)
                                })),
                            )
                            .child(pr_button),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(match (local, pr_block) {
                                (true, Some(why)) => format!("{why}, so only a local merge is possible."),
                                (true, None) => format!(
                                    "Commits any uncommitted work, then merges into {} in the main checkout.",
                                    preview.base
                                ),
                                (false, _) if adopted_push.is_some() => format!(
                                    "Commits any uncommitted work and pushes {} to origin: your \
                                     commits go onto the existing pull request.",
                                    rules::merge_source(preview),
                                ),
                                (false, _) => format!(
                                    "Pushes {} to origin and opens a pull request into {}.",
                                    rules::merge_source(preview),
                                    preview.base
                                ),
                            }),
                    ),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child(field_label(title_label, cx))
                    .child(Input::new(&p.title).disabled(p.busy)),
            )
            .when(adopted_push.is_none(), |el| {
                el.child(
                    v_flex()
                        .gap_1p5()
                        .child(field_label(body_label, cx))
                        .child(Textarea::new(&p.body).disabled(p.busy)),
                )
            })
            .children(share)
            .child(
                h_flex()
                    .gap_3()
                    .justify_end()
                    .when_some(blocker.clone().filter(|_| !p.busy), |el, why| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(why),
                        )
                    })
                    .child(
                        Button::new("merge-submit")
                            .primary()
                            .label(submit_label)
                            .loading(p.busy)
                            .disabled(blocker.is_some() || p.pulling)
                            .on_click(cx.listener(|this, _, _, cx| this.submit_merge(cx))),
                    ),
            )
            .into_any_element()
    }

    fn render_pr(
        &self,
        url: &str,
        status: Option<&PrStatus>,
        status_error: Option<SharedString>,
        merging: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rerunning: Vec<u64> = self
            .merge_panel
            .as_ref()
            .map(|p| p.rerunning.clone())
            .unwrap_or_default();
        let fixing = self.merge_panel.as_ref().is_some_and(|p| p.fixing);
        let theme = cx.theme();
        let link = url.to_string();
        let label = match rules::pr_number(url) {
            Some(n) => format!("Pull request #{n}"),
            None => "Pull request".to_string(),
        };
        let mut col = v_flex().gap_3().child(
            h_flex()
                .gap_2()
                .child(Icon::new(IconName::Github).small())
                .child(
                    div()
                        .id("merge-pr-link")
                        .cursor_pointer()
                        .text_color(theme.link)
                        .hover(|s| s.underline())
                        .font_weight(FontWeight::MEDIUM)
                        .on_click(move |_, _, cx| cx.open_url(&link))
                        .child(label),
                )
                .child(
                    Icon::new(IconName::ExternalLink)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child(div().flex_1())
                .child(
                    Button::new("merge-pr-actions")
                        .xsmall()
                        .outline()
                        .icon(Lucide::Workflow)
                        .label("Actions")
                        .tooltip("This branch's GitHub Actions runs, live")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(id) =
                                this.merge_panel.as_ref().map(|p| p.session_id.clone())
                            {
                                this.show_actions_for(&id, cx);
                            }
                        })),
                ),
        );
        col = col.child(
            div()
                .text_xs()
                .font_family(mono())
                .text_color(theme.muted_foreground)
                .truncate()
                .child(url.to_string()),
        );
        match status {
            None => {
                col = col.child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(Spinner::new().small())
                        .child("Loading status…"),
                )
            }
            Some(s) => {
                // Re-running only makes sense while the PR is open.
                let open = s.state == PrState::Open;
                let failed = if open {
                    rules::failed_runs(&s.checks)
                } else {
                    vec![]
                };
                let state_color = match s.state {
                    PrState::Open => theme.success,
                    PrState::Merged => theme.primary,
                    PrState::Closed => theme.danger,
                };
                col = col
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .child(
                                div()
                                    .px_2()
                                    .rounded_md()
                                    .bg(state_color.opacity(0.18))
                                    .text_color(state_color)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(rules::pr_state_label(s.state)),
                            )
                            .when(s.state == PrState::Open, |el| {
                                el.child(
                                    div()
                                        .text_color(theme.muted_foreground)
                                        .child(rules::mergeable_label(s.mergeable)),
                                )
                            }),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(field_label("Checks", cx))
                                    .child(div().flex_1())
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(rules::checks_summary(&s.checks)),
                                    )
                                    .when(open && rules::any_failed(&s.checks), |el| {
                                        el.child(
                                            Button::new("merge-pr-fix-checks")
                                                .xsmall()
                                                .primary()
                                                .icon(Lucide::Sparkles)
                                                .label("Fix with AI")
                                                .tooltip(
                                                    "Send the failed checks and their logs to the session's agent",
                                                )
                                                .loading(fixing)
                                                .disabled(fixing)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.fix_checks(cx)
                                                })),
                                        )
                                    })
                                    .when(!failed.is_empty(), |el| {
                                        let runs = failed.clone();
                                        el.child(
                                            Button::new("merge-pr-rerun-failed")
                                                .xsmall()
                                                .outline()
                                                .icon(IconName::RefreshCw)
                                                .label("Re-run failed")
                                                .tooltip("Re-run the failed GitHub Actions jobs")
                                                .loading(
                                                    failed.iter().all(|r| rerunning.contains(r)),
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.rerun_checks(runs.clone(), cx)
                                                })),
                                        )
                                    }),
                            )
                            .children(s.checks.iter().enumerate().map(|(ix, c)| {
                                let tone = rules::check_tone(c);
                                let rerun = c.run_id.filter(|_| open && tone == CheckTone::Fail);
                                let (icon, color) = match tone {
                                    CheckTone::Pass => (IconName::CircleCheck, theme.success),
                                    CheckTone::Fail => (IconName::CircleX, theme.danger),
                                    CheckTone::Pending => (IconName::LoaderCircle, theme.warning),
                                    CheckTone::Skipped => (IconName::Minus, theme.muted_foreground),
                                };
                                let icon = Icon::new(icon).small().text_color(color);
                                // Queued / running checks spin; finished ones
                                // stay still (the next poll swaps the tone).
                                let icon: AnyElement = if tone == CheckTone::Pending {
                                    icon.with_animation(
                                        ("merge-check-spin", ix),
                                        Animation::new(Duration::from_millis(900)).repeat(),
                                        |icon, delta| {
                                            icon.transform(Transformation::rotate(percentage(
                                                delta,
                                            )))
                                        },
                                    )
                                    .into_any_element()
                                } else {
                                    icon.into_any_element()
                                };
                                h_flex()
                                    .gap_2()
                                    .text_sm()
                                    .child(icon)
                                    .child(
                                        div().flex_1().min_w_0().truncate().child(c.name.clone()),
                                    )
                                    .child(
                                        div().text_xs().text_color(theme.muted_foreground).child(
                                            if c.conclusion.is_empty() {
                                                c.status.to_lowercase().replace('_', " ")
                                            } else {
                                                c.conclusion.to_lowercase().replace('_', " ")
                                            },
                                        ),
                                    )
                                    .when_some(rerun, |el, run_id| {
                                        el.child(
                                            Button::new(("merge-pr-rerun", ix))
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::RefreshCw)
                                                .tooltip("Re-run this workflow's failed jobs")
                                                .loading(rerunning.contains(&run_id))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.rerun_checks(vec![run_id], cx)
                                                })),
                                        )
                                    })
                            })),
                    );
            }
        }
        if let Some(e) = status_error {
            col = col.child(crate::modal::error_line(e, cx));
        }
        let open = status.is_none_or(|s| s.state == PrState::Open);
        let confirm = self
            .merge_panel
            .as_ref()
            .filter(|p| p.confirm_merge)
            .and_then(|p| p.preview.as_ref())
            .and_then(rules::merge_confirm);
        if open && let Some(question) = confirm {
            col = col.child(
                v_flex()
                    .gap_2()
                    .p_3()
                    .rounded_md()
                    .bg(theme.warning.opacity(0.12))
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .child(
                                Icon::new(IconName::TriangleAlert)
                                    .small()
                                    .text_color(theme.warning),
                            )
                            .child(div().flex_1().min_w_0().child(question)),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_end()
                            .child(
                                Button::new("merge-pr-confirm-cancel")
                                    .ghost()
                                    .small()
                                    .label("Cancel")
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.cancel_merge_pr(cx)),
                                    ),
                            )
                            .child(
                                Button::new("merge-pr-confirm")
                                    .primary()
                                    .small()
                                    .label("Merge it (squash)")
                                    .loading(merging)
                                    .disabled(!rules::can_merge_pr(status, merging))
                                    .on_click(cx.listener(|this, _, _, cx| this.merge_pr(cx))),
                            ),
                    ),
            );
        } else if open {
            col = col.child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("merge-pr-refresh")
                            .ghost()
                            .small()
                            .icon(IconName::RefreshCw)
                            .tooltip("Refresh status")
                            .on_click(cx.listener(|this, _, _, cx| this.refresh_pr_status(cx))),
                    )
                    .child(
                        Button::new("merge-pr-merge")
                            .primary()
                            .small()
                            .label("Merge PR (squash)")
                            .loading(merging)
                            .disabled(!rules::can_merge_pr(status, merging))
                            .on_click(cx.listener(|this, _, _, cx| this.ask_merge_pr(cx))),
                    ),
            );
        }
        col.into_any_element()
    }

    /// "2 commits and 3 changed files not on the PR" with **Push changes**
    /// (and a commit message when there is uncommitted work); `None` when
    /// the PR has everything.
    fn render_push_row(
        &self,
        p: &MergePanel,
        preview: &MergePreview,
        merging: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let label = rules::not_on_pr_label(preview.unpushed_commits, preview.uncommitted_files)?;
        let theme = cx.theme();
        let needs_message = preview.uncommitted_files > 0;
        let behind = preview.behind_remote > 0;
        let button_label =
            rules::adopted_push_label(preview).unwrap_or_else(|| "Push changes".into());
        Some(
            v_flex()
                .gap_2()
                .p_3()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .child(
                            Icon::new(IconName::ArrowUp)
                                .small()
                                .text_color(theme.warning),
                        )
                        .child(div().flex_1().min_w_0().child(label)),
                )
                .when(needs_message, |el| {
                    el.child(
                        v_flex()
                            .gap_1p5()
                            .child(field_label("Commit message", cx))
                            .child(Input::new(&p.push_message).small().disabled(p.busy)),
                    )
                })
                .child(self.render_share_checkbox("merge-push-share-transcripts", cx))
                .child(
                    h_flex().justify_end().child(
                        Button::new("merge-pr-push")
                            .primary()
                            .small()
                            .icon(IconName::ArrowUp)
                            .label(button_label)
                            .tooltip(if behind {
                                "Pull the new commits on origin first"
                            } else if needs_message {
                                "Commit the changes and push them to the pull request"
                            } else {
                                "Push the new commits to the pull request"
                            })
                            .loading(p.busy)
                            .disabled(p.busy || merging || p.pulling || behind)
                            .on_click(cx.listener(|this, _, _, cx| this.push_pr_changes(cx))),
                    ),
                )
                .into_any_element(),
        )
    }

    /// "@mate pushed 1 new commit to feature/x" with **Pull 1 new commit
    /// from @mate**, ahead of any push; `None` when origin has nothing new.
    fn render_pull_row(
        &self,
        p: &MergePanel,
        preview: &MergePreview,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let note = rules::behind_note(preview)?;
        let label = rules::pull_label(preview)?;
        let theme = cx.theme();
        Some(
            v_flex()
                .gap_2()
                .p_3()
                .rounded_md()
                .border_1()
                .border_color(theme.warning.opacity(0.5))
                .child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .child(
                            Icon::new(IconName::ArrowDown)
                                .small()
                                .text_color(theme.warning),
                        )
                        .child(div().flex_1().min_w_0().child(note)),
                )
                .child(
                    h_flex().justify_end().child(
                        Button::new("merge-pull-branch")
                            .primary()
                            .small()
                            .icon(IconName::ArrowDown)
                            .label(label)
                            .tooltip(
                                "Fast-forward to them, or rebase this session's commits on top \
                                 (never force-pushes)",
                            )
                            .loading(p.pulling)
                            .disabled(p.pulling || p.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.pull_session_branch(cx))),
                    ),
                )
                .into_any_element(),
        )
    }

    fn render_finish(&self, p: &MergePanel, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .gap_3()
            .child(
                Checkbox::new("merge-end-after")
                    .label("End session (remove worktree)")
                    .checked(p.end_after)
                    .disabled(p.ending)
                    .on_click(
                        cx.listener(|this, checked: &bool, _, cx| this.set_end_after(*checked, cx)),
                    ),
            )
            .child(
                h_flex().justify_end().child(
                    Button::new("merge-done")
                        .primary()
                        .label(if p.end_after { "End session" } else { "Done" })
                        .loading(p.ending)
                        .on_click(cx.listener(|this, _, _, cx| this.finish_merge(cx))),
                ),
            )
            .into_any_element()
    }

    /// "Archived (N)" at the end of the session tab row.
    pub(super) fn render_archived_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.archived.is_empty() {
            return None;
        }
        Some(
            div()
                .px_1()
                .child(
                    Button::new("archived-toggle")
                        .ghost()
                        .small()
                        .icon(IconName::Inbox)
                        .label(rules::archived_button_label(self.archived.len()))
                        .selected(self.archived_open)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_archived(cx))),
                )
                .into_any_element(),
        )
    }

    /// The archived list, over everything (closes on an outside click).
    pub(super) fn render_archived_dropdown(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.archived_open || self.archived.is_empty() {
            return None;
        }
        let rows: Vec<AnyElement> = self
            .archived
            .iter()
            .enumerate()
            .map(|(ix, a)| archived_row(ix, a, cx))
            .collect();
        let theme = cx.theme();
        Some(
            div()
                .id("archived-scrim")
                .absolute()
                .inset_0()
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.archived_open = false;
                        cx.notify();
                    }),
                )
                .child(
                    v_flex()
                        .id("archived-list")
                        .absolute()
                        .top(px(84.))
                        .left(px(280.))
                        .w(px(420.))
                        .max_h(px(420.))
                        .overflow_y_scroll()
                        .p_1()
                        .rounded_lg()
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.popover)
                        .shadow_lg()
                        // Clicks inside don't close it.
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            div()
                                .px_2()
                                .py_1()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Archived sessions"),
                        )
                        .children(rows),
                )
                .into_any_element(),
        )
    }
}

fn archived_row(ix: usize, a: &ArchivedSession, cx: &gpui::App) -> AnyElement {
    let theme = cx.theme();
    let pr = a.pr_url.clone();
    let stats = format!(
        "{} file{} · +{} −{}",
        a.files_changed,
        if a.files_changed == 1 { "" } else { "s" },
        a.additions,
        a.deletions
    );
    v_flex()
        .px_2()
        .py_1p5()
        .gap_0p5()
        .rounded_md()
        .hover(|s| s.bg(theme.secondary_hover))
        .child(
            h_flex()
                .gap_2()
                .justify_between()
                .child(
                    div()
                        .text_sm()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .child(rules::archived_label(a)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(if a.merged_at.is_some() {
                            theme.success
                        } else {
                            theme.muted_foreground
                        })
                        .child(rules::archived_when(a)),
                ),
        )
        .child(
            h_flex()
                .gap_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(div().font_family(mono()).child(rules::archived_route(a)))
                .child(stats)
                .when_some(pr, |el, url| {
                    let label = match rules::pr_number(&url) {
                        Some(n) => format!("PR #{n}"),
                        None => "PR".into(),
                    };
                    el.child(
                        div()
                            .id(("archived-pr", ix))
                            .cursor_pointer()
                            .text_color(theme.link)
                            .hover(|s| s.underline())
                            .on_click(move |_, _, cx| cx.open_url(&url))
                            .child(label),
                    )
                }),
        )
        .into_any_element()
}

/// Yellow box listing large files / busy directories a merge would commit.
fn bulk_box(w: rules::BulkWarning, cx: &gpui::App) -> AnyElement {
    let theme = cx.theme();
    v_flex()
        .gap_1()
        .px_3()
        .py_2()
        .rounded_md()
        .bg(theme.warning.opacity(0.12))
        .text_sm()
        .child(
            h_flex()
                .gap_2()
                .items_start()
                .text_color(theme.warning)
                .child(Icon::new(IconName::TriangleAlert).small().flex_shrink_0())
                .child(div().flex_1().min_w_0().child(w.headline)),
        )
        .children(w.lines.into_iter().map(|l| {
            div()
                .pl_6()
                .font_family(mono())
                .text_xs()
                .text_color(theme.foreground)
                .child(l)
        }))
        .into_any_element()
}

fn field_label(label: &'static str, cx: &gpui::App) -> AnyElement {
    div()
        .text_sm()
        .font_weight(FontWeight::MEDIUM)
        .text_color(cx.theme().foreground.opacity(0.9))
        .child(label)
        .into_any_element()
}

fn success_box(message: SharedString, cx: &gpui::App) -> AnyElement {
    let theme = cx.theme();
    h_flex()
        .items_start()
        .gap_2()
        .px_3()
        .py_2()
        .rounded_md()
        .bg(theme.success.opacity(0.12))
        .text_sm()
        .text_color(theme.success)
        .child(
            div()
                .flex_shrink_0()
                .pt(px(2.))
                .child(Icon::new(IconName::CircleCheck).small()),
        )
        .child(div().flex_1().min_w_0().child(message))
        .into_any_element()
}
