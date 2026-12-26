//! Follow mode: with it on, the center pane jumps to each file the agent
//! writes (see [`crate::logic::follow`]). Per session, always Off at first.

use gpui::prelude::*;
use gpui::{AnyElement, Context, SharedString, div, px};
use gpui_component::{ActiveTheme, Icon, Sizable, h_flex, tooltip::Tooltip};
use gpui_kit_assets::IconName as Lucide;

use crate::logic::follow::{Follow, FollowState};
use crate::logic::keymap::Command;

use super::Workspace;

impl Workspace {
    /// The selected session's follow state (Off when there is none).
    pub(super) fn follow_state(&self) -> FollowState {
        self.selected
            .as_ref()
            .and_then(|id| self.follow.get(id))
            .map_or(FollowState::Off, Follow::state)
    }

    /// The toggle (file tab row, command): Off → On, On → Off, Paused → On.
    pub fn toggle_follow(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        self.follow.entry(id).or_default().toggle();
        cx.notify();
    }

    /// The session is gone: so is its follow state.
    pub(super) fn forget_follow(&mut self, id: &str) {
        self.follow.remove(id);
    }

    /// Follow mode's eye at the left of the file tab row: dim when Off,
    /// accented when On, "Paused" next to it when the user looked away.
    pub(super) fn render_follow_toggle(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let state = self.follow_state();
        let on = state == FollowState::On;
        let tip: SharedString = format!(
            "{}{}",
            state.tooltip(),
            crate::commands::hint(Command::ToggleFollow, cx)
        )
        .into();
        let color = match state {
            FollowState::Off => theme.muted_foreground,
            FollowState::On => theme.primary,
            FollowState::Paused => theme.warning,
        };
        h_flex()
            .id("follow-toggle")
            .flex_shrink_0()
            .h(px(24.))
            .px_1p5()
            .gap_1()
            .rounded_md()
            .cursor_pointer()
            .text_xs()
            .when(on, |el| el.bg(theme.secondary_active))
            .when(!on, |el| el.hover(|st| st.bg(theme.secondary_hover)))
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_follow(cx)))
            .child(
                Icon::new(if state == FollowState::Off {
                    Lucide::EyeOff
                } else {
                    Lucide::Eye
                })
                .xsmall()
                .text_color(color),
            )
            .when_some(state.label(), |el, label| {
                el.child(div().text_color(color).child(label))
            })
            .into_any_element()
    }
}
