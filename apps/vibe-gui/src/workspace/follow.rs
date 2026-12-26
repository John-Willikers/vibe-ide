//! Follow mode: with it on, the center pane jumps to each file the agent
//! writes (see [`crate::logic::follow`]). Per session, always Off at first.

use std::time::Instant;

use gpui::prelude::*;
use gpui::{AnyElement, Context, SharedString, div, px};
use gpui_component::{ActiveTheme, Icon, Sizable, h_flex, tooltip::Tooltip};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::SessionInfo;

use crate::diff_view::DiffTarget;
use crate::logic;
use crate::logic::follow::{Follow, FollowState, Step};
use crate::logic::keymap::Command;

use super::Workspace;
use super::center::{ActiveTab, Center};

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
        let state = self.follow.entry(id.clone()).or_default().toggle();
        if state == FollowState::On {
            // Straight to what the agent is writing right now, if anything.
            let now = self
                .selected_session()
                .and_then(|s| s.editing.last().cloned());
            if let Some(path) = now {
                self.follow_write(&id, path, cx);
            }
        }
        self.sync_center_follow(cx);
        cx.notify();
    }

    /// An open diff scrolls to its newest hunk on every load while Follow
    /// is on and showing it; not otherwise.
    pub(super) fn sync_center_follow(&mut self, cx: &mut Context<Self>) {
        let Center::Diff(v) = &self.center else {
            return;
        };
        let (sid, target) = {
            let v = v.read(cx);
            (v.session_id().to_string(), v.target().clone())
        };
        let on = self.follow.get(&sid).is_some_and(|f| {
            f.state() == FollowState::On
                && matches!(&target, DiffTarget::File(p) if f.current() == Some(p.as_str()))
        });
        v.update(cx, |v, _| v.set_follow(on));
    }

    /// Session `id` was updated (`prev`: how it looked before, `None` when
    /// new): if Follow is on and it is the selected session, go to the
    /// file the agent wrote (debounced, see [`Follow::on_write`]).
    pub(super) fn follow_session_changed(
        &mut self,
        prev: Option<&SessionInfo>,
        id: &str,
        cx: &mut Context<Self>,
    ) {
        if self.selected.as_deref() != Some(id)
            || self.follow.get(id).map(Follow::state) != Some(FollowState::On)
        {
            return;
        }
        let Some(next) = self.sessions.iter().find(|s| s.id == id) else {
            return;
        };
        if let Some(path) = logic::follow::latest_write(prev, next) {
            self.follow_write(id, path, cx);
        }
    }

    fn follow_write(&mut self, id: &str, path: String, cx: &mut Context<Self>) {
        let shown = self
            .center_session(cx)
            .filter(|s| s == id)
            .and(self.active_tab(cx));
        let Some(f) = self.follow.get_mut(id) else {
            return;
        };
        if let Some(cur) = f.current()
            && shown != Some(ActiveTab::File(cur.to_string()))
        {
            f.lost_view();
        }
        match f.on_write(path, Instant::now()) {
            Step::Nothing => {}
            Step::Open(path) => self.follow_open(path, cx),
            Step::Schedule(after) => {
                let id = id.to_string();
                let task = cx.spawn({
                    let id = id.clone();
                    async move |this, cx| {
                        cx.background_executor().timer(after).await;
                        let _ = this.update(cx, |this, cx| this.follow_timer(&id, cx));
                    }
                });
                self.follow_timers.insert(id, task);
            }
        }
    }

    fn follow_timer(&mut self, id: &str, cx: &mut Context<Self>) {
        self.follow_timers.remove(id);
        let Some(path) = self
            .follow
            .get_mut(id)
            .and_then(|f| f.on_timer(Instant::now()))
        else {
            return;
        };
        // Only while it is still the session shown.
        if self.selected.as_deref() == Some(id) {
            self.follow_open(path, cx);
        }
    }

    /// Show `path`'s diff without taking keyboard focus.
    fn follow_open(&mut self, path: String, cx: &mut Context<Self>) {
        self.show_diff(DiffTarget::File(path), false, cx);
        self.sync_center_follow(cx);
    }

    /// The user moved the center themselves (to `target`'s diff, or
    /// elsewhere when `None`): the selected session's Follow pauses unless
    /// that is the file it shows anyway.
    pub(super) fn follow_user_moved(
        &mut self,
        target: Option<&DiffTarget>,
        cx: &mut Context<Self>,
    ) {
        let Some(f) = self
            .selected
            .as_ref()
            .and_then(|id| self.follow.get_mut(id))
        else {
            return;
        };
        let path = match target {
            Some(DiffTarget::File(p)) => Some(p.as_str()),
            Some(DiffTarget::All) | None => None,
        };
        if f.user_moved(path) {
            self.sync_center_follow(cx);
            cx.notify();
        }
    }

    /// The session is gone: so is its follow state.
    pub(super) fn forget_follow(&mut self, id: &str) {
        self.follow.remove(id);
        self.follow_timers.remove(id);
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
