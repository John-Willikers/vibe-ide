//! Settings → Usage: the plan-limits pill.

use gpui::prelude::*;
use gpui::{AnyElement, Context};
use gpui_component::v_flex;

use super::SettingsView;
use crate::app_settings;

impl SettingsView {
    pub(super) fn render_usage(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = app_settings::get(cx).clone();
        v_flex()
            .child(Self::row(
                "Show plan limits in the top bar",
                Some(
                    "A pill per agent account with its fullest windows; click it for details."
                        .into(),
                ),
                Self::switch("usage-pill", s.usage.show_pill, |s, v| {
                    s.usage.show_pill = v
                }),
                cx,
            ))
            .into_any_element()
    }
}
