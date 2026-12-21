//! Settings → Agents: a placeholder until agents can be added and edited
//! from the app (Phase 8 brings `ListAgents` / `SaveAgent` /
//! `DeleteAgent` / `SetDefaultAgent`). Fill [`render`] then.

use gpui::prelude::*;
use gpui::{AnyElement, App, FontWeight, div, px};
use gpui_component::{ActiveTheme, Icon, Sizable, h_flex, v_flex};
use gpui_kit_assets::IconName as Lucide;

pub(super) fn render(cx: &App) -> AnyElement {
    let theme = cx.theme();
    v_flex()
        .mt_2()
        .p_5()
        .gap_3()
        .rounded_xl()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary.opacity(0.5))
        .child(
            h_flex()
                .gap_3()
                .child(
                    div()
                        .size(px(36.))
                        .rounded_lg()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(theme.primary.opacity(0.15))
                        .child(Icon::new(Lucide::Bot).text_color(theme.primary)),
                )
                .child(
                    v_flex()
                        .gap_0p5()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("Coming soon: add Gemini, Codex, OpenCode… agents"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Add, edit and pick the default agent right here."),
                        ),
                ),
        )
        .child(div().text_xs().text_color(theme.muted_foreground).child(
            "For now, agents come from the daemon's config.toml ([agents.<name>] \
                     tables) on each host; the New session dialog lists them.",
        ))
        .child(
            h_flex()
                .gap_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(Icon::new(Lucide::Sparkles).xsmall())
                .child("Claude Code is built in."),
        )
        .into_any_element()
}
