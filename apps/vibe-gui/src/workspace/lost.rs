//! The "N lost sessions" hint at the end of the session tab row (#197):
//! asked once when the workspace opens (and on reconnect), it opens the
//! Recover sessions dialog ([`crate::recover_sessions`]).

use gpui::prelude::*;
use gpui::{AnyElement, Context, div};
use gpui_component::{
    Sizable,
    button::{Button, ButtonVariants},
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ClientMsg, ServerMsg};

use crate::logic::lost_sessions as labels;

use super::Workspace;

impl Workspace {
    /// Count the project's lost sessions, for the hint.
    pub(super) fn load_lost(&mut self, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else { return };
        let fut = b.request(ClientMsg::FindLostSessions {
            project_id: self.project.id.clone(),
        });
        let token = self.generation.current();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.generation.is_current(token) {
                    return;
                }
                // An older daemon or an error: no hint.
                if let Ok(ServerMsg::LostSessions { sessions, .. }) = reply {
                    this.set_lost_sessions(sessions.len(), cx);
                }
            });
        })
        .detach();
    }

    /// How many sessions the Recover sessions dialog lists now.
    pub fn set_lost_sessions(&mut self, n: usize, cx: &mut Context<Self>) {
        if self.lost_sessions != n {
            self.lost_sessions = n;
            cx.notify();
        }
    }

    pub(super) fn render_lost_hint(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let label = labels::hint_label(self.lost_sessions)?;
        let project_id = self.project.id.clone();
        Some(
            div()
                .px_1()
                .child(
                    Button::new("lost-sessions-hint")
                        .ghost()
                        .small()
                        .icon(Lucide::LifeBuoy)
                        .label(label)
                        .tooltip(
                            "Sessions vibed lost track of whose worktree, branch or \
                             transcript is still here: recover them",
                        )
                        .on_click(cx.listener(move |_, _, window, cx| {
                            crate::recover_sessions::open(&project_id, window, cx)
                        })),
                )
                .into_any_element(),
        )
    }
}
