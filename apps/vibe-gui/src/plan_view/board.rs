//! The focus view's Board layout: the selected epic's children laid out
//! by dependency wave ([`rules::draft_waves`]), one column per wave.
//!
//! ```text
//! ┌ Board          [List|Board] [Publish]  ┐
//! │ [EPIC Dark mode         3 children]    │
//! │ WAVE 1 · 2    WAVE 2 · 1    ⚠ CYCLE    │
//! │ ┌──────────┐ ┌──────────┐              │
//! │ │① FEATURE │ │③ FEATURE │              │
//! │ │ Tokens   │ │ Toggle   │              │
//! │ │ excerpt… │ │ ⛓ ① ⛓ ② │              │
//! │ └──────────┘ └──────────┘              │
//! └────────────────────────────────────────┘
//! ```
//!
//! No arrows: a card's blockers show as `⛓ ①` chips, and hovering it
//! lights up the cards it waits on and the ones waiting on it. Clicking
//! a card reads it in the reader pane (the selection is the list's). The
//! board is drawn from the thread's [`PlanState`] on every render, so it
//! follows `PlanUpdated` live.

use std::collections::HashMap;

use gpui::prelude::*;
use gpui::{AnyElement, Context, FontWeight, Hsla, SharedString, div, px};
use gpui_component::{ActiveTheme, h_flex, tooltip::Tooltip, v_flex};
use vibe_proto::{IssueDraft, PlanState};

use crate::logic::plan as rules;

use super::PlanView;
use super::drafts::size_badge;

/// Width of a wave column.
const COLUMN_WIDTH: f32 = 230.;
/// Characters of the body shown on a card.
const EXCERPT_CHARS: usize = 90;

/// How a card is lit while another one is hovered.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Light {
    None,
    Hovered,
    /// The hovered card waits on it.
    Blocker,
    /// It waits on the hovered card.
    Dependent,
}

impl PlanView {
    /// The mouse entered (`true`) or left a card.
    fn board_hovered(&mut self, id: &str, hovered: bool, cx: &mut Context<Self>) {
        let next = if hovered {
            Some(id.to_string())
        } else if self.board_hover.as_deref() == Some(id) {
            None
        } else {
            return;
        };
        if self.board_hover != next {
            self.board_hover = next;
            cx.notify();
        }
    }

    /// The board of `epic` (a draft of `plan`), `selected` being the
    /// draft the reader shows.
    pub(super) fn render_board(
        &self,
        plan: &PlanState,
        epic: &IssueDraft,
        selected: Option<&str>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let drafts = &plan.drafts;
        let waves = rules::draft_waves(drafts, &epic.id);
        let rows = rules::epic_children(drafts, &epic.id);
        let number: HashMap<&str, usize> = rows
            .iter()
            .map(|r| (r.draft.id.as_str(), r.number))
            .collect();
        let links = self
            .board_hover
            .as_deref()
            .map(|h| (h, rules::board_links(drafts, &epic.id, h)));
        let light = |id: &str| match &links {
            Some((h, _)) if *h == id => Light::Hovered,
            Some((_, l)) if l.blockers.contains(id) => Light::Blocker,
            Some((_, l)) if l.dependents.contains(id) => Light::Dependent,
            _ => Light::None,
        };

        // The epic itself, on top: clicking it reads it.
        let epic_id = epic.id.clone();
        let epic_selected = selected == Some(epic.id.as_str());
        let head = h_flex()
            .id("board-epic")
            .flex_shrink_0()
            .mx_3()
            .mt_3()
            .px_2()
            .py_1p5()
            .gap_2()
            .rounded_md()
            .border_1()
            .cursor_pointer()
            .text_sm()
            .border_color(if epic_selected {
                theme.primary
            } else {
                theme.border
            })
            .when(epic_selected, |el| el.bg(theme.secondary_active))
            .when(!epic_selected, |el| {
                el.hover(|st| st.bg(theme.secondary_hover))
            })
            .on_click(cx.listener(move |this, _, _, cx| this.board_select(epic_id.clone(), cx)))
            .child(size_badge(epic.size, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(epic.title.clone()),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(match rows.len() {
                        1 => "1 child".to_string(),
                        n => format!("{n} children"),
                    }),
            )
            .child(published(epic, cx));

        let mut columns = h_flex().items_start().gap_3().p_3();
        if rows.is_empty() {
            columns = columns.child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("No children yet: the board lays them out by what they wait on."),
            );
        }
        let mut card_ix = 0;
        let mut column = |title: String, cards: &[&IssueDraft], cycle: bool| {
            let mut col = v_flex().flex_shrink_0().w(px(COLUMN_WIDTH)).gap_2().child(
                h_flex()
                    .gap_1p5()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if cycle {
                        theme.warning
                    } else {
                        theme.muted_foreground
                    })
                    .child(title.to_uppercase())
                    .child(
                        div()
                            .font_weight(FontWeight::NORMAL)
                            .child(format!("· {}", cards.len())),
                    ),
            );
            for d in cards {
                col = col.child(self.render_card(
                    card_ix,
                    d,
                    drafts,
                    &number,
                    selected == Some(d.id.as_str()),
                    light(&d.id),
                    cx,
                ));
                card_ix += 1;
            }
            col
        };
        let mut cols = Vec::new();
        for (i, wave) in waves.waves.iter().enumerate() {
            cols.push(column(format!("Wave {}", i + 1), wave, false));
        }
        if !waves.cycle.is_empty() {
            cols.push(column("⚠ cycle".into(), &waves.cycle, true));
        }
        columns = columns.children(cols);

        v_flex()
            .size_full()
            .child(head)
            .child(
                div()
                    .id("board-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_scroll()
                    .child(columns),
            )
            .into_any_element()
    }

    /// A card was clicked: read it.
    fn board_select(&mut self, id: String, cx: &mut Context<Self>) {
        self.focus_select(id, cx);
    }

    /// One card: build number, size, title, `#N` once published, the
    /// body's first line and a `⛓` chip per blocker.
    #[allow(clippy::too_many_arguments)]
    fn render_card(
        &self,
        ix: usize,
        d: &IssueDraft,
        drafts: &[IssueDraft],
        number: &HashMap<&str, usize>,
        selected: bool,
        light: Light,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (border, bg): (Hsla, Option<Hsla>) = match light {
            Light::Hovered => (theme.primary, None),
            Light::Blocker => (theme.warning, Some(theme.warning.opacity(0.10))),
            Light::Dependent => (theme.info, Some(theme.info.opacity(0.10))),
            Light::None if selected => (theme.primary, None),
            Light::None => (theme.border, None),
        };
        let excerpt = rules::body_excerpt(&d.body, EXCERPT_CHARS);
        let chips = d.blocked_by.iter().enumerate().map(|(j, r)| {
            let (text, tip) = match number.get(r.as_str()) {
                Some(n) => {
                    let title = drafts
                        .iter()
                        .find(|x| x.id == *r)
                        .map(|x| x.title.as_str())
                        .unwrap_or_default();
                    (
                        format!("⛓ {}", rules::circled(*n)),
                        format!("Waits on {} {title}", rules::circled(*n)),
                    )
                }
                None => {
                    let label = rules::blocker_label(r, drafts);
                    (
                        format!("⛓ {label}"),
                        format!("Waits on {label} (outside this epic)"),
                    )
                }
            };
            let tip = SharedString::from(tip);
            div()
                .id(SharedString::from(format!("board-blocker-{ix}-{j}")))
                .flex_shrink_0()
                .max_w_full()
                .truncate()
                .px_1p5()
                .rounded_sm()
                .text_xs()
                .bg(theme.warning.opacity(0.12))
                .text_color(theme.warning)
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .child(text)
        });
        let id_click = d.id.clone();
        let id_hover = d.id.clone();
        let tip: SharedString = d.title.clone().into();
        v_flex()
            .id(("board-card", ix))
            .w_full()
            .p_2()
            .gap_1()
            .rounded_md()
            .border_1()
            .border_color(border)
            .when(selected, |el| el.border_2())
            .bg(theme.background)
            .when_some(bg, |el, bg| el.bg(bg))
            .when(selected && light == Light::None, |el| {
                el.bg(theme.secondary_active)
            })
            .cursor_pointer()
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                this.board_hovered(&id_hover, *hovered, cx)
            }))
            .on_click(cx.listener(move |this, _, _, cx| this.board_select(id_click.clone(), cx)))
            .child(
                h_flex()
                    .gap_1p5()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(rules::circled(
                                number.get(d.id.as_str()).copied().unwrap_or(0),
                            )),
                    )
                    .child(size_badge(d.size, cx))
                    .child(div().flex_1())
                    .when(d.dirty && d.issue_number.is_some(), |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(theme.warning)
                                .child("●"),
                        )
                    })
                    .child(published(d, cx)),
            )
            .child(
                div()
                    .id(("board-card-title", ix))
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .line_clamp(2)
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .child(d.title.clone()),
            )
            .when(!excerpt.is_empty(), |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .line_clamp(2)
                        .child(excerpt),
                )
            })
            .when(!d.blocked_by.is_empty(), |el| {
                el.child(h_flex().flex_wrap().gap_1().children(chips))
            })
            .into_any_element()
    }
}

/// `✓ #N` once published, nothing before.
fn published(d: &IssueDraft, cx: &Context<PlanView>) -> AnyElement {
    let theme = cx.theme();
    match d.issue_number {
        Some(n) => div()
            .flex_shrink_0()
            .text_xs()
            .font_family(crate::fonts::mono())
            .text_color(theme.success)
            .child(format!("✓ #{n}"))
            .into_any_element(),
        None => div().into_any_element(),
    }
}
