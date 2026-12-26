//! Follow mode: with it on, the center pane jumps to each file the agent
//! writes (see [`crate::logic::follow`]). Per session, always Off at first.

use gpui::Context;

use crate::logic::follow::{Follow, FollowState};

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
}
