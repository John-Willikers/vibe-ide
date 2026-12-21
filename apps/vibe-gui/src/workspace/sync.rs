//! Push / pull the project's main checkout (master) to and from `origin`:
//! never automatic (several merges can go up in one push). Shown in the
//! explorer when it shows the main checkout, and in the merge panel after a
//! local merge.

use gpui::prelude::*;
use gpui::{AnyElement, Context, div};
use gpui_component::{
    ActiveTheme, Disableable, Sizable,
    button::{Button, ButtonVariants},
    h_flex, v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ClientMsg, ServerMsg, SyncOp};

use crate::backend::error_text;
use crate::logic::merge as rules;

use super::Workspace;

/// What the sync row is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SyncBusy {
    Fetch,
    Push,
    Pull,
}

impl Workspace {
    /// Ask where the main checkout stands (`fetch`: fetch from origin first).
    pub(super) fn load_base_sync(&mut self, fetch: bool, cx: &mut Context<Self>) {
        let Some(b) = self.backend.clone() else {
            return;
        };
        if self.sync_busy.is_some() {
            return;
        }
        if fetch {
            self.sync_busy = Some(SyncBusy::Fetch);
        }
        let fut = b.request(ClientMsg::GetBaseSync {
            project_id: self.project.id.clone(),
            fetch,
        });
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                if fetch {
                    this.sync_busy = None;
                }
                if let Ok(ServerMsg::BaseSync(s)) = reply {
                    this.base_sync = Some(s);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Push or pull the main checkout's branch.
    pub(super) fn sync_base(&mut self, op: SyncOp, cx: &mut Context<Self>) {
        let Some(b) = self.backend.clone() else {
            self.toast_later("Not connected to vibed.", cx);
            return;
        };
        if self.sync_busy.is_some() {
            return;
        }
        self.sync_busy = Some(match op {
            SyncOp::Push => SyncBusy::Push,
            SyncOp::Pull => SyncBusy::Pull,
        });
        let fut = b.request(ClientMsg::SyncBase {
            project_id: self.project.id.clone(),
            op,
        });
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                this.sync_busy = None;
                match reply {
                    Ok(ServerMsg::BaseSynced { ok, message, sync }) => {
                        this.base_sync = Some(sync);
                        if ok {
                            this.toast_success_later(message, cx);
                            if op == SyncOp::Pull {
                                // New files in the main checkout.
                                this.refresh_current(cx);
                            }
                        } else {
                            this.toast_later(message, cx);
                        }
                    }
                    Ok(_) => {}
                    Err(e) => this.toast_later(error_text(&e), cx),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The status line and Push / Pull buttons (`id` keeps element ids
    /// apart where it's shown twice).
    pub(super) fn render_sync_row(&self, id: &'static str, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let s = self.base_sync.as_ref();
        let (push, pull) = rules::sync_labels(s);
        let busy = self.sync_busy;
        let usable = self.backend.is_some()
            && busy.is_none()
            && s.is_some_and(|s| s.branch.is_some() && s.remote_url.is_some());
        let line = match (busy, s) {
            (Some(SyncBusy::Fetch), _) => "Checking origin…".to_string(),
            (_, Some(s)) => rules::sync_summary(s),
            (_, None) => "…".to_string(),
        };
        let tip = s
            .and_then(|s| s.fetch_error.clone())
            .map(|e| format!("Couldn't fetch from origin: {e}"));
        v_flex()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .text_color(if tip.is_some() {
                        theme.warning
                    } else {
                        theme.muted_foreground
                    })
                    .truncate()
                    .child(line),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new((id, 0usize))
                            .xsmall()
                            .outline()
                            .icon(Lucide::ArrowUp)
                            .label(push)
                            .loading(busy == Some(SyncBusy::Push))
                            .disabled(!usable)
                            .tooltip("git push the main checkout's branch to origin")
                            .on_click(
                                cx.listener(|this, _, _, cx| this.sync_base(SyncOp::Push, cx)),
                            ),
                    )
                    .child(
                        Button::new((id, 1usize))
                            .xsmall()
                            .outline()
                            .icon(Lucide::ArrowDown)
                            .label(pull)
                            .loading(busy == Some(SyncBusy::Pull))
                            .disabled(!usable)
                            .tooltip("git pull --ff-only into the main checkout")
                            .on_click(
                                cx.listener(|this, _, _, cx| this.sync_base(SyncOp::Pull, cx)),
                            ),
                    )
                    .child(
                        Button::new((id, 2usize))
                            .xsmall()
                            .ghost()
                            .icon(Lucide::RefreshCw)
                            .loading(busy == Some(SyncBusy::Fetch))
                            .disabled(self.backend.is_none() || busy.is_some())
                            .tooltip(tip.unwrap_or_else(|| {
                                "Check origin for new commits (git fetch)".into()
                            }))
                            .on_click(cx.listener(|this, _, _, cx| this.load_base_sync(true, cx))),
                    ),
            )
            .into_any_element()
    }
}
