//! Settings → Updates & about: check automatically, a prominent "Check for
//! updates now" with live status (see [`crate::updates`]), and which
//! build of the app and the server this is.

use gpui::prelude::*;
use gpui::{AnyElement, Context, FontWeight, SharedString, div};
use gpui_component::{ActiveTheme, v_flex};

use super::SettingsView;
use crate::app_settings;

impl SettingsView {
    pub(super) fn render_updates(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = app_settings::get(cx).clone();
        let center = self.updates.clone();
        let theme = cx.theme();
        let info = center.read(cx).info().cloned();
        let build = center.read(cx).build().clone();

        // The manual check, with its live status (and what's new), in a
        // card of its own.
        let notes = info
            .as_ref()
            .filter(|i| i.available && !i.notes.is_empty())
            .map(|i| i.notes.clone());
        let check_card = v_flex()
            .mt_2()
            .p_4()
            .gap_3()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.5))
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child("Check for updates"),
            )
            .child(crate::updates::render_status(
                &center,
                "settings-update",
                "Check for updates now",
                true,
                None,
                cx,
            ))
            .when_some(notes, |el, notes| {
                el.child(
                    v_flex()
                        .gap_1p5()
                        .pt_3()
                        .border_t_1()
                        .border_color(theme.border)
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.muted_foreground)
                                .child(format!(
                                    "What's new since your build ({})",
                                    crate::logic::updates::changes_label(notes.len())
                                )),
                        )
                        .child(crate::updates::render_notes(&notes, 12, cx)),
                )
            });

        let now = chrono::Utc::now().timestamp();
        let last_checked = info
            .as_ref()
            .and_then(|i| i.checked_at)
            .map(|t| crate::logic::relative_time_in(t as i64, now, &chrono::Local))
            .unwrap_or_else(|| "not yet".into());
        let latest = info
            .as_ref()
            .and_then(|i| i.latest.as_ref())
            .map(|l| {
                let when = chrono::DateTime::parse_from_rfc3339(&l.created_at)
                    .map(|t| {
                        t.with_timezone(&chrono::Local)
                            .format("built %b %-d, %-I:%M %p")
                            .to_string()
                    })
                    .unwrap_or_default();
                format!("{} \u{b7} {when}", crate::logic::updates::build_label(l))
            })
            .unwrap_or_else(|| "none yet".into());

        let built = build
            .built_at
            .and_then(|t| chrono::DateTime::from_timestamp(t as i64, 0))
            .map(|t| {
                t.with_timezone(&chrono::Local)
                    .format("%b %-d, %Y %-I:%M %p")
                    .to_string()
            });
        let mono = |text: String| {
            div()
                .text_sm()
                .font_family(crate::workspace::mono())
                .child(text)
        };
        let server = match &self.welcome {
            Some(w) => format!("vibed {} on {}", w.daemon_version, w.host),
            None => "not connected".into(),
        };

        v_flex()
            .child(check_card)
            .child(Self::row(
                "Check automatically",
                Some(
                    "On connect and every 30 minutes. The server polls GitHub every 10 minutes and downloads new master builds ahead of time."
                        .into(),
                ),
                Self::switch("updates-auto", s.updates.auto_check, |s, v| {
                    s.updates.auto_check = v
                }),
                cx,
            ))
            .child(Self::row(
                "Last checked",
                Some(SharedString::from(format!("Newest build on the server: {latest}"))),
                mono(last_checked),
                cx,
            ))
            .child(
                div()
                    .mt_6()
                    .mb_1()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("About"),
            )
            .child(Self::row(
                "Vibe IDE",
                built.map(|b| SharedString::from(format!("Built {b}"))),
                mono(build.display()),
                cx,
            ))
            .child(Self::row(
                "Commit",
                None,
                mono(if build.commit.is_empty() {
                    "unknown".into()
                } else {
                    build.commit.clone()
                }),
                cx,
            ))
            .child(Self::row(
                "Server",
                Some(
                    format!("Protocol {}", vibe_proto::PROTOCOL_VERSION).into(),
                ),
                mono(server),
                cx,
            ))
            .into_any_element()
    }
}
