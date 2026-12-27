//! Settings → Notifications: the connected host's rules (its
//! `[notifications]` in `config.toml`, through
//! [`crate::notify::NotifyCenter`]): the host's master switch, Desktop and
//! Phone per kind, the phone channel ([`super::notify_phone`]), the
//! phone's quiet hours and the muted projects. Every
//! change is sent to the daemon right away (`SetNotifySettings`,
//! `SetProjectMuted`); nothing of it is kept in gui.json.

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, Focusable, FontWeight, SharedString, Subscription, Window,
    div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, Sizable,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputEvent, InputState},
    switch::Switch,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{NotifyChannel, NotifySettings};

use super::SettingsView;
use crate::logic::notify as rules;
use crate::notify::NotifyCenter;

/// The section's own state: the quiet hours and phone fields.
pub(super) struct NotifyPane {
    quiet: Entity<InputState>,
    /// The quiet hours last put into the field (from the host), so a
    /// change on the host refreshes it but typing isn't overwritten.
    quiet_shown: Option<Option<String>>,
    /// The field's validation error.
    quiet_error: Option<SharedString>,
    /// The ntfy server field, and what was last put into it.
    pub(super) server: Entity<InputState>,
    pub(super) server_shown: Option<String>,
    pub(super) server_error: Option<SharedString>,
    /// The ntfy access token field, and what was last put into it.
    pub(super) token: Entity<InputState>,
    pub(super) token_shown: Option<Option<String>>,
    /// "Away after" (minutes) and "Unseen prompt after" (seconds), what
    /// was last put into them, and their validation error.
    pub(super) idle: Entity<InputState>,
    pub(super) idle_shown: Option<u32>,
    pub(super) unanswered: Entity<InputState>,
    pub(super) unanswered_shown: Option<u32>,
    pub(super) away_error: Option<SharedString>,
}

impl NotifyPane {
    pub(super) fn new(
        window: &mut Window,
        cx: &mut Context<SettingsView>,
    ) -> (Self, Vec<Subscription>) {
        let quiet = cx.new(|cx| InputState::new(window, cx).placeholder("22:00-07:00"));
        let server = cx.new(|cx| InputState::new(window, cx).placeholder(vibe_proto::NTFY_SERVER));
        let token = cx.new(|cx| InputState::new(window, cx).placeholder("none").masked(true));
        let mut subs = vec![cx.subscribe(
            &quiet,
            |this: &mut SettingsView, input, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let text = input.read(cx).value().to_string();
                    this.save_quiet(&text, cx);
                }
            },
        )];
        let idle = cx.new(|cx| InputState::new(window, cx).placeholder("2"));
        let unanswered = cx.new(|cx| InputState::new(window, cx).placeholder("60"));
        use super::notify_phone::PhoneField;
        for (field, which) in [
            (&server, PhoneField::Server),
            (&token, PhoneField::Token),
            (&idle, PhoneField::Idle),
            (&unanswered, PhoneField::Unanswered),
        ] {
            subs.push(cx.subscribe(
                field,
                move |this: &mut SettingsView, input, ev: &InputEvent, cx| {
                    if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                        let text = input.read(cx).value().to_string();
                        this.save_phone_field(which, &text, cx);
                    }
                },
            ));
        }
        if let Some(c) = NotifyCenter::global(cx) {
            subs.push(cx.observe(&c, |_, _, cx| cx.notify()));
        }
        (
            Self {
                quiet,
                quiet_shown: None,
                quiet_error: None,
                server,
                server_shown: None,
                server_error: None,
                token,
                token_shown: None,
                idle,
                idle_shown: None,
                unanswered,
                unanswered_shown: None,
                away_error: None,
            },
            subs,
        )
    }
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

impl SettingsView {
    fn save_quiet(&mut self, text: &str, cx: &mut Context<Self>) {
        let current = NotifyCenter::settings_of(cx).and_then(|s| s.quiet);
        match rules::parse_quiet(text) {
            Ok(quiet) => {
                self.notify_pane.quiet_error = None;
                if quiet != current {
                    self.notify_pane.quiet_shown = Some(quiet.clone());
                    edit_rules(cx, |s| s.quiet = quiet);
                }
            }
            Err(why) => self.notify_pane.quiet_error = Some(why.into()),
        }
        cx.notify();
    }

    pub(super) fn render_notifications(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(center) = NotifyCenter::global(cx) else {
            return div().into_any_element();
        };
        let (settings, connected, error) = {
            let c = center.read(cx);
            (c.settings().cloned(), c.connected(), c.error().cloned())
        };
        let host = self
            .welcome
            .as_ref()
            .map(|w| w.host.clone())
            .unwrap_or_else(|| "this host".into());
        let theme = cx.theme();
        let Some(s) = settings else {
            let text = if !connected {
                "Connect to a host to see and change its notifications.".to_string()
            } else if let Some(e) = error {
                format!("Couldn't load this host's notification settings: {e}")
            } else {
                "Loading this host's notification settings…".to_string()
            };
            return div()
                .mt_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(text)
                .into_any_element();
        };
        // The quiet hours field follows the host unless it is being typed.
        if self.notify_pane.quiet_shown.as_ref() != Some(&s.quiet)
            && !self
                .notify_pane
                .quiet
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        {
            let value = s.quiet.clone().unwrap_or_default();
            self.notify_pane
                .quiet
                .update(cx, |i, cx| i.set_value(value, window, cx));
            self.notify_pane.quiet_shown = Some(s.quiet.clone());
            self.notify_pane.quiet_error = None;
        }
        let editable = connected;
        let on = s.enabled;
        let theme = cx.theme();

        // Desktop / Phone per kind.
        let mut table = v_flex()
            .mt_2()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .overflow_hidden()
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_3()
                    .bg(theme.secondary)
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
                    .child(div().flex_1().child("When"))
                    .child(div().w(px(80.)).child("Desktop"))
                    .child(div().w(px(80.)).child("Phone")),
            );
        for (ix, route) in rules::routes(&s).into_iter().enumerate() {
            let kind = route.kind;
            table = table.child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_3()
                    .border_t_1()
                    .border_color(theme.border)
                    .text_sm()
                    .when(!on, |el| el.opacity(0.5))
                    .child(div().flex_1().child(rules::kind_label(kind)))
                    .child(
                        div().w(px(80.)).child(
                            Checkbox::new(("notify-desktop", ix))
                                .checked(route.gui)
                                .disabled(!editable || !on)
                                .on_click(move |checked: &bool, _, cx| {
                                    let v = *checked;
                                    edit_rules(cx, |s| {
                                        rules::set_route(s, kind, NotifyChannel::Gui, v)
                                    });
                                }),
                        ),
                    )
                    .child(
                        div().w(px(80.)).child(
                            Checkbox::new(("notify-phone", ix))
                                .checked(route.phone)
                                .disabled(!editable || !on)
                                .on_click(move |checked: &bool, _, cx| {
                                    let v = *checked;
                                    edit_rules(cx, |s| {
                                        rules::set_route(s, kind, NotifyChannel::Phone, v)
                                    });
                                }),
                        ),
                    ),
            );
        }

        // Muted projects.
        let mut muted = v_flex()
            .mt_2()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .overflow_hidden();
        if s.muted_projects.is_empty() {
            muted = muted.child(
                div()
                    .px_3()
                    .py_3()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("No muted projects. Mute one with 🔕 on its card or in its header."),
            );
        }
        for (ix, id) in s.muted_projects.iter().enumerate() {
            let name = center
                .read(cx)
                .project_name(id)
                .unwrap_or_else(|| id.clone());
            let pid = id.clone();
            let center = center.clone();
            muted = muted.child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_3()
                    .when(ix > 0, |el| el.border_t_1().border_color(theme.border))
                    .child(
                        Icon::new(Lucide::BellOff)
                            .small()
                            .text_color(theme.muted_foreground),
                    )
                    .child(div().flex_1().min_w_0().truncate().text_sm().child(name))
                    .child(
                        Button::new(("notify-unmute", ix))
                            .ghost()
                            .xsmall()
                            .icon(Lucide::Bell)
                            .label("Unmute")
                            .disabled(!editable)
                            .on_click(move |_, _, cx| {
                                let pid = pid.clone();
                                center.update(cx, |c, cx| c.set_project_muted(pid, false, cx));
                            }),
                    ),
            );
        }

        let phone = self.render_phone(&s, editable, &host, window, cx);
        let quiet_error = self.notify_pane.quiet_error.clone();
        let theme = cx.theme();
        v_flex()
            .when_some(error.filter(|_| connected), |el, e| {
                el.child(
                    div()
                        .mb_2()
                        .text_sm()
                        .text_color(theme.danger)
                        .child(format!("Couldn't save: {e}")),
                )
            })
            .child(Self::row(
                format!("Notifications on {host}"),
                Some(
                    "The host's master switch: off, nothing notifies, on the desktop or the phone, and nothing new is recorded in the bell."
                        .into(),
                ),
                Switch::new("notify-enabled")
                    .checked(on)
                    .disabled(!editable)
                    .on_click(|checked: &bool, _, cx| {
                        let v = *checked;
                        edit_rules(cx, |s| s.enabled = v);
                    }),
                cx,
            ))
            .child(
                v_flex()
                    .py_3()
                    .border_b_1()
                    .border_color(theme.border.opacity(0.6))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child("Where each kind goes"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Desktop: a toast, and a system notification when the window is in the background. Phone: a push through ntfy, once Phone push below is on. Unticked both, it is still kept in the bell."),
                    )
                    .child(table),
            )
            .child(phone)
            .child(Self::row(
                "Phone quiet hours",
                Some(
                    match quiet_error {
                        Some(e) => e,
                        None => format!(
                            "HH:MM-HH:MM in {host}'s local time (may wrap midnight); inside them only input requests reach the phone. Empty: none. Saved on Enter or when you leave the field."
                        )
                        .into(),
                    },
                ),
                div()
                    .w(px(140.))
                    .child(Input::new(&self.notify_pane.quiet).small().disabled(!editable)),
                cx,
            ))
            .child(
                v_flex()
                    .py_3()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child("Muted projects"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Nothing from these notifies, nor shows in the bell."),
                    )
                    .child(muted),
            )
            .into_any_element()
    }
}
