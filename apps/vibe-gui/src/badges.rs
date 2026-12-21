//! Small telemetry widgets: agent badges, the pulsing "editing now" dot and
//! the pulse used by status dots that want attention.

use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    Animation, AnimationExt, AnyElement, ElementId, FontWeight, Hsla, SharedString, div, hsla,
    pulsating_between, px,
};
use gpui_component::tooltip::Tooltip;
use vibe_proto::AgentRef;

use crate::logic::agents::{self, BADGE_COLORS};

/// One pulse period.
const PULSE: Duration = Duration::from_millis(1400);
/// Badges drawn per file before "+n".
pub const MAX_BADGES: usize = 3;

/// Badge fill per palette slot: distinct hues that read on the dark theme.
pub fn badge_fill(slot: usize) -> Hsla {
    const HUES: [f32; BADGE_COLORS] = [
        200., // sky
        280., // violet
        330., // pink
        160., // teal
        30.,  // orange
        250., // indigo
        100., // lime
        5.,   // red
    ];
    hsla(HUES[slot % BADGE_COLORS] / 360., 0.62, 0.52, 1.)
}

/// The main agent's (neutral) badge fill.
pub fn main_fill() -> Hsla {
    hsla(0., 0., 0.55, 1.)
}

/// Fill for `agent`'s badge.
pub fn agent_fill(agent: &AgentRef) -> Hsla {
    agents::badge_color(agent).map_or_else(main_fill, badge_fill)
}

/// A round 14 px badge with the agent's letter and a tooltip. `id` must be
/// unique among its siblings.
pub fn agent_badge(id: impl Into<ElementId>, agent: &AgentRef, uncertain: bool) -> AnyElement {
    let tip: SharedString = agents::badge_tooltip(agent, uncertain).into();
    let fill = agent_fill(agent);
    div()
        .id(id)
        .flex_shrink_0()
        .size(px(14.))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(if uncertain { fill.opacity(0.45) } else { fill })
        .when(uncertain, |el| el.border_1().border_color(fill))
        .text_color(hsla(0., 0., 0.08, 1.))
        .text_size(px(9.))
        .font_weight(FontWeight::BOLD)
        .child(agents::badge_letter(agent).to_string())
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .into_any_element()
}

/// Up to [`MAX_BADGES`] badges, then a muted "+n".
pub fn agent_badges(
    key: impl Into<SharedString>,
    agents: &[AgentRef],
    uncertain: bool,
    muted: Hsla,
) -> AnyElement {
    let key: SharedString = key.into();
    let mut row = div().flex().flex_shrink_0().items_center().gap(px(2.));
    for (i, a) in agents.iter().take(MAX_BADGES).enumerate() {
        row = row.child(agent_badge(
            ElementId::NamedInteger(key.clone(), i as u64),
            a,
            uncertain,
        ));
    }
    if agents.len() > MAX_BADGES {
        row = row.child(
            div()
                .text_size(px(10.))
                .text_color(muted)
                .child(format!("+{}", agents.len() - MAX_BADGES)),
        );
    }
    row.into_any_element()
}

/// Wrap `el` in a slow opacity pulse.
pub fn pulsing(id: impl Into<ElementId>, el: gpui::Div) -> AnyElement {
    el.with_animation(
        id,
        Animation::new(PULSE)
            .repeat()
            .with_easing(pulsating_between(0.3, 1.0)),
        |el, delta| el.opacity(delta),
    )
    .into_any_element()
}

/// The pulsing "editing now" dot, with a tooltip.
pub fn editing_dot(id: impl Into<ElementId>, color: Hsla) -> AnyElement {
    let id: ElementId = id.into();
    let dot = div()
        .id(id.clone())
        .flex_shrink_0()
        .size(px(7.))
        .rounded_full()
        .bg(color)
        .tooltip(|window, cx| Tooltip::new("An agent is editing this file").build(window, cx));
    dot.with_animation(
        id,
        Animation::new(Duration::from_millis(900))
            .repeat()
            .with_easing(pulsating_between(0.25, 1.0)),
        |el, delta| el.opacity(delta),
    )
    .into_any_element()
}
