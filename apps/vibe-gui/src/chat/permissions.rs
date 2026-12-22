//! Permission prompts in the chat view: Claude asks before a tool runs
//! when the server's `[claude] skip_permissions` is off (ACP agents when
//! `acp_auto_approve` is off). Each `AgentEvent::PermissionAsk` shows a
//! card above the composer with Allow / Deny; the answer goes back as
//! `ClientMsg::PermissionReply`, and `PermissionResolved` (an answer from
//! any client, or the daemon giving up) removes the card.

use gpui::prelude::*;
use gpui::{AnyElement, Context, FontWeight, SharedString, div, px};
use gpui_component::{
    ActiveTheme, Disableable, Icon, Sizable,
    button::{Button, ButtonVariants},
    h_flex, v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{AgentEvent, ClientMsg};

use super::ChatView;
use super::render::column;
use crate::backend::error_text;

/// One waiting request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAsk {
    pub request_id: String,
    pub tool_name: String,
    pub summary: String,
    /// The answer is on its way.
    pub answering: bool,
    pub error: Option<String>,
}

/// Apply a permission event to the waiting list; true if it changed.
pub fn apply(asks: &mut Vec<PendingAsk>, event: &AgentEvent) -> bool {
    match event {
        AgentEvent::PermissionAsk {
            request_id,
            tool_name,
            summary,
        } => {
            if asks.iter().any(|a| &a.request_id == request_id) {
                return false;
            }
            asks.push(PendingAsk {
                request_id: request_id.clone(),
                tool_name: tool_name.clone(),
                summary: summary.clone(),
                answering: false,
                error: None,
            });
            true
        }
        AgentEvent::PermissionResolved { request_id, .. } => {
            let before = asks.len();
            asks.retain(|a| &a.request_id != request_id);
            asks.len() != before
        }
        _ => false,
    }
}

impl ChatView {
    /// A pushed `PermissionAsk` / `PermissionResolved` for this session.
    pub fn on_permission_event(&mut self, event: &AgentEvent, cx: &mut Context<Self>) {
        if apply(&mut self.permissions, event) {
            cx.notify();
        }
    }

    fn answer_permission(&mut self, request_id: String, allow: bool, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(ask) = self
            .permissions
            .iter_mut()
            .find(|a| a.request_id == request_id)
        else {
            return;
        };
        ask.answering = true;
        ask.error = None;
        let fut = backend.request(ClientMsg::PermissionReply {
            session_id: self.session_id.clone(),
            request_id: request_id.clone(),
            allow,
        });
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                match reply {
                    // Answered (or already gone): the card can go now.
                    Ok(_) => this.permissions.retain(|a| a.request_id != request_id),
                    Err(e) => {
                        let code = e.code();
                        if code == Some(vibe_proto::ErrorCode::NotFound) {
                            this.permissions.retain(|a| a.request_id != request_id);
                        } else if let Some(a) = this
                            .permissions
                            .iter_mut()
                            .find(|a| a.request_id == request_id)
                        {
                            a.answering = false;
                            a.error = Some(error_text(&e));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn render_permission_prompts(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme().clone();
        self.permissions
            .iter()
            .enumerate()
            .map(|(ix, a)| {
                let (allow_id, deny_id) = (a.request_id.clone(), a.request_id.clone());
                let summary: SharedString = a.summary.clone().into();
                column(
                    v_flex()
                        .id(("chat-permission", ix))
                        .w_full()
                        .mb_2()
                        .px_3()
                        .py_2()
                        .gap_1p5()
                        .rounded_lg()
                        .bg(theme.warning.opacity(0.08))
                        .border_1()
                        .border_color(theme.warning.opacity(0.45))
                        .child(
                            h_flex()
                                .gap_2()
                                .text_sm()
                                .child(
                                    Icon::new(Lucide::ShieldQuestionMark)
                                        .small()
                                        .text_color(theme.warning),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(format!("Claude wants to use {}", a.tool_name)),
                                )
                                .child(
                                    Button::new(("permission-deny", ix))
                                        .outline()
                                        .xsmall()
                                        .label("Deny")
                                        .disabled(a.answering)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.answer_permission(deny_id.clone(), false, cx)
                                        })),
                                )
                                .child(
                                    Button::new(("permission-allow", ix))
                                        .primary()
                                        .xsmall()
                                        .label("Allow")
                                        .loading(a.answering)
                                        .disabled(a.answering)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.answer_permission(allow_id.clone(), true, cx)
                                        })),
                                ),
                        )
                        .when(!a.summary.is_empty(), |el| {
                            el.child(
                                div()
                                    .id(("chat-permission-summary", ix))
                                    .max_h(px(120.))
                                    .overflow_y_scroll()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(theme.secondary)
                                    .text_xs()
                                    .font_family(crate::workspace::mono())
                                    .child(summary),
                            )
                        })
                        .when_some(a.error.clone(), |el, e| {
                            el.child(div().text_xs().text_color(theme.danger).child(e))
                        }),
                )
                .into_any_element()
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(id: &str) -> AgentEvent {
        AgentEvent::PermissionAsk {
            request_id: id.into(),
            tool_name: "Bash".into(),
            summary: "ls".into(),
        }
    }

    #[test]
    fn asks_are_added_once_and_resolved() {
        let mut v = Vec::new();
        assert!(apply(&mut v, &ask("a")));
        assert!(!apply(&mut v, &ask("a")), "a replayed ask is not doubled");
        assert!(apply(&mut v, &ask("b")));
        assert_eq!(v.len(), 2);
        let done = AgentEvent::PermissionResolved {
            request_id: "a".into(),
            allow: true,
        };
        assert!(apply(&mut v, &done));
        assert!(!apply(&mut v, &done));
        assert_eq!(v[0].request_id, "b");
        assert!(!apply(&mut v, &AgentEvent::TurnDone));
    }
}
