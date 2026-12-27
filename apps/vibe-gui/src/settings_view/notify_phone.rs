//! Settings → Notifications → Phone: the connected host's ntfy channel
//! (`[notifications.ntfy]`). Turning it on has the daemon generate a long
//! random topic; the QR code (the ntfy app's subscribe link) and the
//! copyable topic subscribe the phone once. **Send test** posts one now;
//! **Copy to other hosts** sets the same server and topic on every other
//! host the GUI knows, so they all reach the one subscription. **Only
//! when I'm away** (on by default) holds pushes while the user is at a
//! computer running the app ([`crate::presence`]).

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, ClipboardItem, Context, Focusable, FontWeight, Hsla, SharedString,
    Window, canvas, div, fill, point, px, size,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::Input,
    switch::Switch,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::NotifySettings;

use super::SettingsView;
use super::claude_copy::copy_targets;
use crate::app_settings;
use crate::logic::notify as rules;
use crate::notify::{CopyOutcome, NotifyCenter};

/// Pixels per QR module.
const MODULE: f32 = 4.0;
/// Light modules around the code (the spec's quiet zone).
const QUIET: usize = 4;

/// `text` as a QR code drawn on white (dark modules in black).
fn render_qr(text: &str) -> AnyElement {
    let Some(qr) = rules::qr(text) else {
        return div().into_any_element();
    };
    let side = (qr.size + 2 * QUIET) as f32 * MODULE;
    let black: Hsla = gpui::black();
    div()
        .size(px(side))
        .flex_shrink_0()
        .rounded_md()
        .bg(gpui::white())
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    let m = px(MODULE);
                    for y in 0..qr.size {
                        for x in 0..qr.size {
                            if qr.is_dark(x, y) {
                                let origin = bounds.origin
                                    + point(m * (x + QUIET) as f32, m * (y + QUIET) as f32);
                                window.paint_quad(fill(Bounds::new(origin, size(m, m)), black));
                            }
                        }
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

/// Change the host's rules with `edit` (nothing when they aren't known).
fn edit_rules(cx: &mut App, edit: impl FnOnce(&mut NotifySettings)) {
    let Some(c) = NotifyCenter::global(cx) else {
        return;
    };
    c.update(cx, |c, cx| {
        let Some(mut s) = c.settings().cloned() else {
            return;
        };
        edit(&mut s);
        c.save_settings(s, cx);
    });
}

/// Unix seconds as local `HH:MM` (today) or `Mon D HH:MM`.
fn when(at: i64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_opt(at, 0).single() {
        Some(t) if t.date_naive() == chrono::Local::now().date_naive() => {
            t.format("%H:%M").to_string()
        }
        Some(t) => t.format("%b %-d %H:%M").to_string(),
        None => String::new(),
    }
}

/// The phone block's text fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PhoneField {
    Server,
    Token,
    Idle,
    Unanswered,
}

impl SettingsView {
    pub(super) fn save_phone_field(
        &mut self,
        field: PhoneField,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(s) = NotifyCenter::settings_of(cx) else {
            return;
        };
        let text = text.trim().to_string();
        if matches!(field, PhoneField::Idle | PhoneField::Unanswered) {
            let parsed = if field == PhoneField::Idle {
                rules::parse_idle_minutes(&text)
            } else {
                rules::parse_unanswered_secs(&text)
            };
            match parsed {
                Err(e) => self.notify_pane.away_error = Some(e.into()),
                Ok(v) => {
                    self.notify_pane.away_error = None;
                    if field == PhoneField::Idle && v != s.phone.idle_secs {
                        self.notify_pane.idle_shown = Some(v);
                        edit_rules(cx, |s| s.phone.idle_secs = v);
                    } else if field == PhoneField::Unanswered && v != s.phone.unanswered_secs {
                        self.notify_pane.unanswered_shown = Some(v);
                        edit_rules(cx, |s| s.phone.unanswered_secs = v);
                    }
                }
            }
            cx.notify();
            return;
        }
        if field == PhoneField::Token {
            let new = Some(text).filter(|t| !t.is_empty());
            if new != s.phone.token {
                self.notify_pane.token_shown = Some(new.clone());
                edit_rules(cx, |s| s.phone.token = new);
            }
        } else {
            let new = if text.is_empty() {
                vibe_proto::NTFY_SERVER.to_string()
            } else {
                text
            };
            if !(new.starts_with("https://") || new.starts_with("http://")) {
                self.notify_pane.server_error =
                    Some("Use an http(s):// address, like https://ntfy.sh".into());
                cx.notify();
                return;
            }
            self.notify_pane.server_error = None;
            if new != s.phone.server {
                self.notify_pane.server_shown = Some(new.clone());
                edit_rules(cx, |s| s.phone.server = new);
            }
        }
        cx.notify();
    }

    /// Put the host's server and token into their fields, unless they are
    /// being typed in.
    fn follow_phone_fields(&mut self, s: &NotifySettings, window: &mut Window, cx: &mut App) {
        let pane = &mut self.notify_pane;
        if pane.server_shown.as_ref() != Some(&s.phone.server)
            && !pane.server.read(cx).focus_handle(cx).is_focused(window)
        {
            let v = s.phone.server.clone();
            pane.server.update(cx, |i, cx| i.set_value(v, window, cx));
            pane.server_shown = Some(s.phone.server.clone());
            pane.server_error = None;
        }
        if pane.token_shown.as_ref() != Some(&s.phone.token)
            && !pane.token.read(cx).focus_handle(cx).is_focused(window)
        {
            let v = s.phone.token.clone().unwrap_or_default();
            pane.token.update(cx, |i, cx| i.set_value(v, window, cx));
            pane.token_shown = Some(s.phone.token.clone());
        }
        if pane.idle_shown != Some(s.phone.idle_secs)
            && !pane.idle.read(cx).focus_handle(cx).is_focused(window)
        {
            let v = rules::idle_minutes_text(s.phone.idle_secs);
            pane.idle.update(cx, |i, cx| i.set_value(v, window, cx));
            pane.idle_shown = Some(s.phone.idle_secs);
        }
        if pane.unanswered_shown != Some(s.phone.unanswered_secs)
            && !pane.unanswered.read(cx).focus_handle(cx).is_focused(window)
        {
            let v = s.phone.unanswered_secs.to_string();
            pane.unanswered
                .update(cx, |i, cx| i.set_value(v, window, cx));
            pane.unanswered_shown = Some(s.phone.unanswered_secs);
        }
    }

    pub(super) fn render_phone(
        &mut self,
        s: &NotifySettings,
        editable: bool,
        host: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(center) = NotifyCenter::global(cx) else {
            return div().into_any_element();
        };
        self.follow_phone_fields(s, window, cx);
        let (testing, test_result, copies) = {
            let c = center.read(cx);
            (c.testing(), c.test_result().cloned(), c.copies().to_vec())
        };
        let phone = &s.phone;
        let on = phone.enabled;
        let service = rules::server_host(&phone.server).to_string();
        let public = phone.server.trim().trim_end_matches('/') == vibe_proto::NTFY_SERVER;
        let theme = cx.theme().clone();

        let privacy = if public {
            "Pushes go through ntfy.sh, a public service: anyone who knows the topic can read \
             them, so the topic is long and random (keep it to yourself). Messages are cut to 300 \
             characters and scrubbed of paths, tokens and emails first."
                .to_string()
        } else {
            format!(
                "Pushes go through your ntfy server {service}. Messages are cut to 300 characters \
                 and scrubbed of paths, tokens and emails first."
            )
        };
        let mut body = v_flex().child(Self::row(
            "Phone push",
            Some(privacy.into()),
            Switch::new("notify-phone-on")
                .checked(on)
                .disabled(!editable)
                .on_click(|checked: &bool, _, cx| {
                    let v = *checked;
                    // On without a topic: the daemon generates one.
                    edit_rules(cx, |s| s.phone.enabled = v);
                }),
            cx,
        ));

        let topic = rules::phone_topic(phone).map(str::to_string);
        if let (true, Some(topic)) = (on, topic) {
            let link = rules::subscribe_link(phone).unwrap_or_default();
            let copy_topic = topic.clone();
            let steps = v_flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child("Subscribe once on your phone"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!(
                            "Scan the code with the phone's camera to open it in the ntfy app, or \
                             in the ntfy app tap + (Subscribe to topic) and enter the topic below \
                             ({service})."
                        )),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .bg(theme.secondary)
                                .font_family(theme.mono_font_family.clone())
                                .text_sm()
                                .child(topic.clone()),
                        )
                        .child(
                            Button::new("notify-phone-copy-topic")
                                .ghost()
                                .xsmall()
                                .icon(Lucide::Copy)
                                .tooltip("Copy the topic")
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        copy_topic.clone(),
                                    ))
                                }),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("One topic for every host and project: set the others to it with Copy to other hosts, and mute here, not with topics."),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("notify-phone-test")
                                .outline()
                                .small()
                                .icon(Lucide::Send)
                                .label("Send test")
                                .loading(testing)
                                .disabled(!editable || testing)
                                .on_click({
                                    let center = center.clone();
                                    move |_, _, cx| center.update(cx, |c, cx| c.send_test(cx))
                                }),
                        )
                        .child({
                            let center = center.clone();
                            Button::new("notify-phone-copy-hosts")
                                .ghost()
                                .small()
                                .icon(Lucide::Copy)
                                .label("Copy to other hosts")
                                .disabled(!editable)
                                .on_click(move |_, _, cx| {
                                    let settings = app_settings::get(cx);
                                    let targets = copy_targets(
                                        &settings.recent_hosts,
                                        settings.last_host.as_ref(),
                                        crate::host_picker::LOCAL_SUPPORTED,
                                    );
                                    center.update(cx, |c, cx| c.copy_phone_to(targets, cx));
                                })
                        }),
                );
            let steps = steps
                .when_some(test_result, |el, r| {
                    let (color, text): (Hsla, SharedString) = match r {
                        Ok(()) => (
                            theme.success,
                            "Test sent: it should be on your phone now.".into(),
                        ),
                        Err(e) => (theme.danger, format!("Test failed: {e}").into()),
                    };
                    el.child(div().text_xs().text_color(color).child(text))
                })
                .when_some(s.phone_status.last_error.clone(), |el, e| {
                    let at = s.phone_status.last_error_at.map(when).unwrap_or_default();
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme.danger)
                            .child(format!("Last delivery failed {at}: {e}")),
                    )
                })
                .when_some(s.phone_status.last_sent_at, |el, at| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("Last push from {host}: {}", when(at))),
                    )
                });
            // Copy to other hosts, per host, under the buttons.
            let mut copied = v_flex().gap_0p5();
            for (ix, (label, outcome)) in copies.iter().enumerate() {
                let (icon, color, text): (Lucide, Hsla, String) = match outcome {
                    CopyOutcome::Working => (
                        Lucide::LoaderCircle,
                        theme.muted_foreground,
                        format!("{label}: setting…"),
                    ),
                    CopyOutcome::Done => (
                        Lucide::Check,
                        theme.success,
                        format!("{label}: posts to this topic"),
                    ),
                    CopyOutcome::Failed(e) => {
                        (Lucide::TriangleAlert, theme.danger, format!("{label}: {e}"))
                    }
                };
                copied = copied.child(
                    h_flex()
                        .id(("notify-phone-copied", ix))
                        .gap_1p5()
                        .text_xs()
                        .child(Icon::new(icon).xsmall().text_color(color))
                        .child(div().min_w_0().child(text)),
                );
            }
            body = body.child(
                h_flex()
                    .py_3()
                    .gap_4()
                    .items_start()
                    .border_b_1()
                    .border_color(theme.border.opacity(0.6))
                    .child(render_qr(&link))
                    .child(steps.child(copied)),
            );
        }

        // Away-only.
        let away_only = phone.away_only;
        let presence = center.read(cx).presence().cloned();
        let now_text = match &presence {
            None => String::new(),
            Some(p) if p.manual_away => " Right now: I'm away is on.".into(),
            Some(p) if p.away => " Right now: away.".into(),
            Some(p) if p.held > 0 => format!(
                " Right now: at the computer, {} push{} held.",
                p.held,
                if p.held == 1 { "" } else { "es" }
            ),
            Some(_) => " Right now: at the computer.".into(),
        };
        let away_error = self.notify_pane.away_error.clone();
        body = body
            .child(Self::row(
                "Only push to my phone when I'm away",
                Some(
                    format!(
                        "Away: no keyboard or mouse input on any computer running Vibe for the time below, its screen locked or asleep, or I'm away on (in the bell). Pushes held meanwhile go out when you leave: prompts still waiting, and finished turns from the last 10 minutes still unread.{now_text}"
                    )
                    .into(),
                ),
                Switch::new("notify-phone-away-only")
                    .checked(away_only)
                    .disabled(!editable || !on)
                    .on_click(|checked: &bool, _, cx| {
                        let v = *checked;
                        edit_rules(cx, |s| s.phone.away_only = v);
                    }),
                cx,
            ))
            .child(Self::row(
                "Away after (minutes)",
                Some(match &away_error {
                    Some(e) => e.clone(),
                    None => "Idle this long counts as away.".into(),
                }),
                div().w(px(80.)).child(
                    Input::new(&self.notify_pane.idle)
                        .small()
                        .disabled(!editable || !on || !away_only),
                ),
                cx,
            ))
            .child(Self::row(
                "Unseen prompt to the phone after (seconds)",
                Some(
                    "An input request or finished turn with no keyboard or mouse input at all since it came (you're watching TV) goes to the phone after this, even if you count as at the computer."
                        .into(),
                ),
                div().w(px(80.)).child(
                    Input::new(&self.notify_pane.unanswered)
                        .small()
                        .disabled(!editable || !on || !away_only),
                ),
                cx,
            ));

        let server_error = self.notify_pane.server_error.clone();
        body.child(Self::row(
            "ntfy server",
            Some(match server_error {
                Some(e) => e,
                None => "https://ntfy.sh, or your own ntfy server. Saved on Enter or when you leave the field.".into(),
            }),
            div()
                .w(px(220.))
                .child(Input::new(&self.notify_pane.server).small().disabled(!editable)),
            cx,
        ))
        .child(Self::row(
            "Access token",
            Some(
                "Optional: for a reserved topic on an ntfy account (sent as a Bearer token). Stored in plain text in the host's config.toml."
                    .into(),
            ),
            div()
                .w(px(220.))
                .child(Input::new(&self.notify_pane.token).small().disabled(!editable)),
            cx,
        ))
        .into_any_element()
    }
}
