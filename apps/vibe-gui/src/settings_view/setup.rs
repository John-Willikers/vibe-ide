//! Settings → Server setup (what the server still needs, with a fix
//! button each and the setup terminal they run in) and Settings →
//! Accounts (the connectors' accounts: GitHub today). State lives in
//! [`crate::setup::SetupCenter`].

use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClipboardItem, Context, Entity, FontWeight, Hsla, SharedString, WeakEntity,
    Window, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputState},
    spinner::Spinner,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{
    ConnectorState, ConnectorStatus, ReadinessItem, ReadinessState, SessionStatus, SetupAction,
};

use super::{Section, SettingsView};
use crate::logic::setup as logic;

/// The git name/email form and the log-out confirmation.
pub struct SetupForm {
    name: Entity<InputState>,
    email: Entity<InputState>,
    /// The name/email form is open.
    identity_open: bool,
    /// "Log out" was clicked once for this (provider, host).
    confirm_logout: Option<(String, String)>,
}

impl SetupForm {
    pub fn new(window: &mut Window, cx: &mut Context<SettingsView>) -> Self {
        Self {
            name: cx.new(|cx| InputState::new(window, cx).placeholder("Your Name")),
            email: cx.new(|cx| InputState::new(window, cx).placeholder("you@example.com")),
            identity_open: false,
            confirm_logout: None,
        }
    }
}

fn state_look(state: ReadinessState, cx: &App) -> (Lucide, Hsla) {
    let theme = cx.theme();
    match state {
        ReadinessState::Ok => (Lucide::CircleCheck, theme.success),
        ReadinessState::Missing => (Lucide::CircleX, theme.danger),
        ReadinessState::NeedsLogin => (Lucide::KeyRound, theme.warning),
        ReadinessState::Warning => (Lucide::TriangleAlert, theme.warning),
        ReadinessState::Optional => (Lucide::CircleDashed, theme.muted_foreground),
    }
}

/// `Name <email>` from the git identity item's detail.
fn split_identity(detail: &str) -> Option<(String, String)> {
    let (name, rest) = detail.split_once(" <")?;
    Some((name.to_string(), rest.strip_suffix('>')?.to_string()))
}

impl SettingsView {
    pub(super) fn render_setup(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let center = self.setup.clone();
        let c = center.read(cx);
        let theme = cx.theme();
        let connected = c.connected();
        let checking = c.checking();
        let busy = c.busy();
        let tool_running = c.tool().is_some_and(|t| t.running());

        let header =
            h_flex()
                .mt_2()
                .gap_3()
                .justify_between()
                .child(div().text_xs().text_color(theme.muted_foreground).child(
                    match c.readiness() {
                        Some(r) if r.needs_attention() => {
                            "Fix these once and every session on this server is ready to go."
                        }
                        Some(_) => "All set: this server is ready for sessions.",
                        None if connected => "Checking the server…",
                        None => "Connect to a server to check it.",
                    },
                ))
                .child({
                    let center = center.clone();
                    Button::new("setup-recheck")
                        .outline()
                        .small()
                        .icon(Lucide::RefreshCw)
                        .label(if checking {
                            "Checking…"
                        } else {
                            "Check again"
                        })
                        .disabled(checking || !connected)
                        .on_click(move |_, _, cx| center.update(cx, |c, cx| c.refresh(true, cx)))
                });

        let mut items: Vec<ReadinessItem> =
            c.readiness().map(|r| r.items.clone()).unwrap_or_default();
        // The GUI's own check of the ssh host: the password tip, last of
        // the built-ins.
        items.extend(c.password_item(cx));
        let ssh_host = c.ssh_host().map(str::to_string);
        // The built-in items, then a card per plugin with its requirements.
        // `ix` stays the item's index in `items` (unique button ids).
        let (builtin, groups) = logic::grouped(&items);
        let index_of = |it: &ReadinessItem| {
            items
                .iter()
                .position(|x| std::ptr::eq(x, it))
                .unwrap_or_default()
        };
        let sections = std::iter::once((None, builtin))
            .chain(groups.into_iter().map(|(name, list)| (Some(name), list)));
        let mut cards: Vec<AnyElement> = Vec::new();
        for (group, rows) in sections {
            if let Some(name) = &group {
                cards.push(
                    h_flex()
                        .mt_5()
                        .gap_2()
                        .items_center()
                        .child(
                            Icon::new(Lucide::Puzzle)
                                .small()
                                .text_color(theme.muted_foreground),
                        )
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(format!("{name} plugin")),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("needs these on the server"),
                        )
                        .into_any_element(),
                );
            }
            let mut list = v_flex()
                .mt_3()
                .when(group.is_some(), |el| el.mt_2())
                .rounded_lg()
                .border_1()
                .border_color(theme.border)
                .overflow_hidden();
            if group.is_none() && items.iter().all(|i| i.id == logic::PASSWORD_ITEM) {
                list = list.child(
                    h_flex()
                        .px_4()
                        .py_3()
                        .gap_2()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .when(checking, |el| el.child(Spinner::new().xsmall()))
                        .child(if connected {
                            "Looking at what's installed…"
                        } else {
                            "Not connected."
                        }),
                );
            }
            for (row, item) in rows.into_iter().enumerate() {
                let ix = index_of(item);
                let password_tip = item.id == logic::PASSWORD_ITEM;
                let (icon, color) = if password_tip {
                    (Lucide::ShieldQuestionMark, cx.theme().warning)
                } else {
                    state_look(item.state, cx)
                };
                let mut buttons = h_flex().gap_1p5().flex_shrink_0();
                for (ai, action) in item.actions.iter().copied().enumerate() {
                    let label = logic::action_label(action, item);
                    let primary = logic::is_primary(ai, item);
                    let running_this = c.busy_on(action, &item.id)
                        || (action == SetupAction::ConnectGitHub
                            && c.connector_busy("github", "github.com"));
                    let needs_terminal = !matches!(
                        action,
                        SetupAction::ConnectGitHub
                            | SetupAction::ShareGitHubWithGit
                            | SetupAction::SetGitIdentity
                    );
                    let center = center.clone();
                    let detail = item.detail.clone();
                    let ok = item.state == ReadinessState::Ok;
                    let this_item = item.clone();
                    buttons = buttons.child(
                        Button::new(("setup-action", ix * 8 + ai))
                            .when(primary, |b| b.primary())
                            .when(!primary, |b| b.outline())
                            .small()
                            .label(label)
                            .tooltip(logic::action_hint(action))
                            .loading(running_this)
                            .disabled(
                                !connected || busy.is_some() || (needs_terminal && tool_running),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if action == SetupAction::SetGitIdentity {
                                    this.open_identity(ok.then_some(detail.as_str()), window, cx);
                                } else if action == SetupAction::ConnectGitHub {
                                    // The login (its code, link and progress)
                                    // lives on the Accounts page: go there.
                                    this.show(Section::Accounts, cx);
                                    center.update(cx, |c, cx| c.run(action, cx));
                                } else if action == SetupAction::InstallPluginRequirement {
                                    center
                                        .update(cx, |c, cx| c.install_requirement(&this_item, cx));
                                } else {
                                    center.update(cx, |c, cx| c.run(action, cx));
                                }
                            })),
                    );
                }
                // No installer for this OS: the plugin's page says how.
                if let Some(url) = item.link.clone() {
                    buttons = buttons.child(
                        Button::new(("setup-link", ix))
                            .outline()
                            .small()
                            .icon(Lucide::ExternalLink)
                            .label(logic::link_label(item))
                            .tooltip(url.clone())
                            .on_click(move |_, _, cx| cx.open_url(&url)),
                    );
                }
                if password_tip && let Some(host) = ssh_host.clone() {
                    buttons = buttons.child(
                        Button::new(("setup-not-now", ix))
                            .ghost()
                            .small()
                            .label("Not now")
                            .tooltip("Hide this tip for this host")
                            .on_click(move |_, _, cx| {
                                let host = host.clone();
                                crate::app_settings::change(cx, move |s| {
                                    s.dismiss_password_tip(&host)
                                });
                            }),
                    );
                }
                list = list.child(
                    h_flex()
                        .px_4()
                        .py_3()
                        .gap_3()
                        .when(row > 0, |el| el.border_t_1().border_color(theme.border))
                        .child(Icon::new(icon).small().text_color(color))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    div()
                                        .id(("setup-title", ix))
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .when(password_tip, |el| {
                                            el.tooltip(|window, cx| {
                                                Tooltip::new(logic::PASSWORD_TIP).build(window, cx)
                                            })
                                        })
                                        .child(item.title.clone()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(item.detail.clone()),
                                ),
                        )
                        .child(buttons),
                );
                if item.id == "git-identity" && self.setup_form.identity_open {
                    list = list.child(self.render_identity_form(cx));
                }
            }
            cards.push(list.into_any_element());
        }

        let error = c.error().map(|e| {
            h_flex()
                .mt_3()
                .px_3()
                .py_2()
                .gap_2()
                .rounded_md()
                .bg(theme.danger.opacity(0.1))
                .border_1()
                .border_color(theme.danger.opacity(0.4))
                .text_xs()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .xsmall()
                        .text_color(theme.danger),
                )
                .child(e.to_string())
        });

        let terminal = self.render_tool(window, cx);
        let dev_drive = self
            .welcome
            .as_ref()
            .filter(|w| crate::logic::dev_drive::host_is_windows(&w.projects_root))
            .map(|_| self.render_dev_drive_card(cx));
        v_flex()
            .child(header)
            .children(error)
            .children(cards)
            .children(dev_drive)
            .children(terminal)
            .into_any_element()
    }

    /// Native Windows hosts: the Dev Drive wizard's way in.
    fn render_dev_drive_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        h_flex()
            .mt_5()
            .px_4()
            .py_3()
            .gap_3()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .child(
                Icon::new(Lucide::HardDrive)
                    .small()
                    .text_color(theme.muted_foreground),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child("Dev Drive for fast session worktrees"),
                    )
                    .child(div().text_xs().text_color(theme.muted_foreground).child(
                        "On NTFS every session copies the project's files. On a Dev \
                                 Drive (ReFS) they are cloned in moments. Vibe makes one as a \
                                 growable VHDX file on a drive you have: no repartitioning.",
                    )),
            )
            .child(
                Button::new("setup-dev-drive")
                    .outline()
                    .small()
                    .icon(Lucide::HardDrive)
                    .label("Set up a Dev Drive…")
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(crate::commands::SetUpDevDrive), cx)
                    }),
            )
            .into_any_element()
    }

    /// The "Password login is on" tip on `host`'s row in Settings →
    /// Connection: a hover text, the fix (it runs in Server setup's
    /// terminal, so it opens that page) or the docs link, and "Not now".
    pub(super) fn render_password_tip(
        &self,
        host: &str,
        item: &ReadinessItem,
        this: WeakEntity<SettingsView>,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let c = self.setup.read(cx);
        let tool_running = c.tool().is_some_and(|t| t.running());
        let mut el = h_flex().gap_1p5().flex_shrink_0().child(
            h_flex()
                .id("password-tip")
                .gap_1()
                .px_1p5()
                .py_0p5()
                .rounded_md()
                .bg(theme.warning.opacity(0.12))
                .text_xs()
                .text_color(theme.warning)
                .child(Icon::new(Lucide::ShieldQuestionMark).xsmall())
                .child(logic::PASSWORD_TITLE)
                .tooltip(|window, cx| Tooltip::new(logic::PASSWORD_TIP).build(window, cx)),
        );
        if item.actions.contains(&SetupAction::DisablePasswordLogin) {
            let center = self.setup.clone();
            el = el.child(
                Button::new("password-tip-fix")
                    .outline()
                    .xsmall()
                    .label("Turn off")
                    .tooltip(logic::action_hint(SetupAction::DisablePasswordLogin))
                    .disabled(c.busy().is_some() || tool_running)
                    .on_click(move |_, _, cx| {
                        let _ = this.update(cx, |v, cx| v.show(Section::Setup, cx));
                        center.update(cx, |c, cx| c.run(SetupAction::DisablePasswordLogin, cx));
                    }),
            );
        } else if let Some(url) = item.link.clone() {
            el = el.child(
                Button::new("password-tip-docs")
                    .ghost()
                    .xsmall()
                    .icon(Lucide::ExternalLink)
                    .label(logic::link_label(item))
                    .tooltip(url.clone())
                    .on_click(move |_, _, cx| cx.open_url(&url)),
            );
        }
        let host = host.to_string();
        el.child(
            Button::new("password-tip-dismiss")
                .ghost()
                .xsmall()
                .label("Not now")
                .tooltip("Hide this tip for this host")
                .on_click(move |_, _, cx| {
                    let host = host.clone();
                    crate::app_settings::change(cx, move |s| s.dismiss_password_tip(&host));
                }),
        )
        .into_any_element()
    }

    /// The setup terminal card: what runs, the sign-in link, the terminal.
    pub(super) fn render_tool(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let center = self.setup.clone();
        let c = center.read(cx);
        let slot = c.tool()?;
        let theme = cx.theme();
        let running = slot.running();
        let status: SharedString = match &slot.info.status {
            SessionStatus::Exited { code: Some(0) } => "Finished".into(),
            SessionStatus::Exited { code: Some(n) } => format!("Exited with code {n}").into(),
            SessionStatus::Exited { code: None } | SessionStatus::Ended => "Stopped".into(),
            _ => "Running on the server".into(),
        };
        let status_color = match &slot.info.status {
            SessionStatus::Exited { code: Some(0) } => theme.success,
            SessionStatus::Exited { .. } | SessionStatus::Ended => theme.danger,
            _ => theme.muted_foreground,
        };
        // The sign-in link only matters while the login waits for its code.
        let link = slot.info.link.clone().filter(|_| running);
        let login_hint = link.is_some();
        let view = slot.view.clone();
        Some(
            v_flex()
                .mt_4()
                .rounded_lg()
                .border_1()
                .border_color(theme.border)
                .overflow_hidden()
                .child(
                    h_flex()
                        .px_4()
                        .py_2p5()
                        .gap_3()
                        .bg(theme.secondary.opacity(0.6))
                        .border_b_1()
                        .border_color(theme.border)
                        .child(
                            Icon::new(Lucide::SquareTerminal)
                                .small()
                                .text_color(theme.muted_foreground),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(slot.info.title.clone()),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .text_xs()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .font_family(crate::workspace::mono())
                                                .text_color(theme.muted_foreground)
                                                .child(crate::logic::setup::command_line(
                                                    &slot.info.command,
                                                )),
                                        )
                                        .child(div().text_color(status_color).child(status)),
                                ),
                        )
                        .when_some(link.clone(), |el, url| {
                            let copy = url.clone();
                            el.child(
                                Button::new("tool-open-link")
                                    .primary()
                                    .small()
                                    .icon(Lucide::ExternalLink)
                                    .label("Open sign-in page")
                                    .on_click(move |_, _, cx| cx.open_url(&url)),
                            )
                            .child(
                                Button::new("tool-copy-link")
                                    .ghost()
                                    .small()
                                    .icon(Lucide::Copy)
                                    .tooltip("Copy the link")
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy.clone(),
                                        ))
                                    }),
                            )
                        })
                        .child({
                            let center = center.clone();
                            if running {
                                Button::new("tool-stop")
                                    .outline()
                                    .small()
                                    .icon(Lucide::Square)
                                    .label("Stop")
                                    .on_click(move |_, _, cx| {
                                        center.update(cx, |c, cx| c.stop_tool(cx))
                                    })
                            } else {
                                Button::new("tool-close")
                                    .ghost()
                                    .small()
                                    .icon(Lucide::X)
                                    .tooltip("Close the terminal")
                                    .on_click(move |_, _, cx| {
                                        center.update(cx, |c, cx| c.close_tool(cx))
                                    })
                            }
                        }),
                )
                .when(login_hint, |el| {
                    el.child(
                        div()
                            .px_4()
                            .py_2()
                            .text_xs()
                            .bg(theme.accent.opacity(0.08))
                            .border_b_1()
                            .border_color(theme.border)
                            .child(format!(
                                "1. Open the sign-in page and sign in.  2. Copy the code it shows.  3. Click the terminal below and paste it ({}), then press Enter.",
                                paste_shortcut()
                            )),
                    )
                })
                .child(div().h(px(340.)).w_full().bg(theme.background).child(view))
                .into_any_element(),
        )
    }

    fn render_identity_form(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let saving = self.setup.read(cx).busy() == Some(SetupAction::SetGitIdentity);
        h_flex()
            .px_4()
            .py_3()
            .gap_2()
            .bg(theme.secondary.opacity(0.4))
            .border_t_1()
            .border_color(theme.border)
            .child(
                div()
                    .w(px(200.))
                    .child(Input::new(&self.setup_form.name).small()),
            )
            .child(
                div()
                    .w(px(240.))
                    .child(Input::new(&self.setup_form.email).small()),
            )
            .child(
                Button::new("identity-save")
                    .primary()
                    .small()
                    .label("Save")
                    .loading(saving)
                    .on_click(cx.listener(|this, _, _, cx| this.save_identity(cx))),
            )
            .child(
                Button::new("identity-cancel")
                    .ghost()
                    .small()
                    .label("Cancel")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.setup_form.identity_open = false;
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn open_identity(
        &mut self,
        current: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (name, email) = current.and_then(split_identity).unwrap_or_default();
        self.setup_form
            .name
            .update(cx, |s, cx| s.set_value(name, window, cx));
        self.setup_form
            .email
            .update(cx, |s, cx| s.set_value(email, window, cx));
        self.setup_form.identity_open = true;
        cx.notify();
    }

    fn save_identity(&mut self, cx: &mut Context<Self>) {
        let name = self.setup_form.name.read(cx).value().trim().to_string();
        let email = self.setup_form.email.read(cx).value().trim().to_string();
        if name.is_empty() || email.is_empty() {
            self.error = Some("Enter both a name and an email.".into());
            cx.notify();
            return;
        }
        self.error = None;
        self.setup_form.identity_open = false;
        self.setup
            .update(cx, |c, cx| c.set_git_identity(name, email, cx));
        cx.notify();
    }

    pub(super) fn render_accounts(&self, cx: &mut Context<Self>) -> AnyElement {
        let center = self.setup.clone();
        let c = center.read(cx);
        let theme = cx.theme();
        let list: Vec<ConnectorStatus> = c.connectors().to_vec();
        let mut col = v_flex().mt_2().gap_3();
        if list.is_empty() {
            col = col.child(div().text_sm().text_color(theme.muted_foreground).child(
                if c.connected() {
                    "Loading accounts…"
                } else {
                    "Connect to a server to see its accounts."
                },
            ));
        }
        for (ix, s) in list.iter().enumerate() {
            col = col.child(self.render_account(ix, s, cx));
        }
        col = col.child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Accounts live on the server, in its GitHub CLI, so git, gh and the agents in your sessions use them too. Vibe IDE never sees the tokens. GitLab and others will show up here as they're added."),
        );
        if let Some(e) = c.error() {
            col = col.child(
                div()
                    .text_sm()
                    .text_color(theme.danger)
                    .child(e.to_string()),
            );
        }
        col.into_any_element()
    }

    fn render_account(&self, ix: usize, s: &ConnectorStatus, cx: &Context<Self>) -> AnyElement {
        let center = self.setup.clone();
        let theme = cx.theme();
        let busy = center.read(cx).connector_busy(&s.provider, &s.host);
        let sharing = center.read(cx).busy() == Some(SetupAction::ShareGitHubWithGit);
        let provider = s.provider.clone();
        let host = s.host.clone();
        let icon = if s.provider == "github" {
            Lucide::Github
        } else {
            Lucide::Plug
        };

        let (status, status_color): (SharedString, Hsla) = match (&s.state, &s.account) {
            _ if !s.available => ("Unavailable".into(), theme.danger),
            (ConnectorState::LoggedIn, Some(a)) => (
                match &a.name {
                    Some(n) => format!("{n} (@{})", a.login),
                    None => format!("@{}", a.login),
                }
                .into(),
                theme.success,
            ),
            (ConnectorState::LoggingIn { .. }, _) => ("Waiting for you…".into(), theme.warning),
            _ => ("Not connected".into(), theme.muted_foreground),
        };

        let mut body = v_flex().gap_3();
        if !s.available {
            body = body.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(s.reason.clone().unwrap_or_default()),
            );
        }
        match &s.state {
            ConnectorState::LoggingIn {
                user_code,
                verification_uri,
            } => {
                let code = user_code.clone();
                let url = verification_uri.clone();
                let (p, h) = (provider.clone(), host.clone());
                let center = center.clone();
                body = body.child(
                    v_flex()
                        .gap_2()
                        .p_3()
                        .rounded_md()
                        .bg(theme.accent.opacity(0.08))
                        .border_1()
                        .border_color(theme.border)
                        .child(div().text_xs().child(format!(
                            "Open {url} on any computer, sign in, and enter this code:"
                        )))
                        .child(
                            h_flex()
                                .gap_3()
                                .child(
                                    div()
                                        .text_2xl()
                                        .font_weight(FontWeight::BOLD)
                                        .font_family(crate::workspace::mono())
                                        .child(user_code.clone()),
                                )
                                .child(
                                    Button::new(("account-copy", ix))
                                        .outline()
                                        .small()
                                        .icon(Lucide::Copy)
                                        .label("Copy code")
                                        .on_click(move |_, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                code.clone(),
                                            ))
                                        }),
                                )
                                .child(
                                    Button::new(("account-open", ix))
                                        .primary()
                                        .small()
                                        .icon(Lucide::ExternalLink)
                                        .label("Open GitHub")
                                        .on_click(move |_, _, cx| cx.open_url(&url)),
                                )
                                .child(
                                    Button::new(("account-cancel", ix))
                                        .ghost()
                                        .small()
                                        .label("Cancel")
                                        .on_click(move |_, _, cx| {
                                            center
                                                .update(cx, |c, cx| c.connector_cancel(&p, &h, cx))
                                        }),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(Spinner::new().xsmall())
                                .child("This updates by itself once you approve it."),
                        ),
                );
            }
            ConnectorState::LoggedIn => {
                let scopes = s
                    .account
                    .as_ref()
                    .map(|a| a.scopes.join(", "))
                    .unwrap_or_default();
                body = body.child(
                    v_flex()
                        .gap_1()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .when(!scopes.is_empty(), |el| {
                            el.child(format!("Access: {scopes}"))
                        })
                        .child(if s.shared_with_git {
                            h_flex()
                                .gap_1p5()
                                .child(
                                    Icon::new(Lucide::CircleCheck)
                                        .xsmall()
                                        .text_color(theme.success),
                                )
                                .child("git on the server pushes and clones as this account.")
                                .into_any_element()
                        } else {
                            let center = center.clone();
                            h_flex()
                                .gap_2()
                                .child("git on the server doesn't use this account yet.")
                                .child(
                                    Button::new(("account-share", ix))
                                        .outline()
                                        .xsmall()
                                        .label("Use it for git")
                                        .loading(sharing)
                                        .on_click(move |_, _, cx| {
                                            center.update(cx, |c, cx| c.share_with_git(cx))
                                        }),
                                )
                                .into_any_element()
                        }),
                );
            }
            ConnectorState::LoggedOut => {}
        }
        if let Some(e) = &s.error {
            body = body.child(div().text_xs().text_color(theme.danger).child(e.clone()));
        }

        let confirming =
            self.setup_form.confirm_logout.as_ref() == Some(&(provider.clone(), host.clone()));
        let action: AnyElement = match &s.state {
            _ if !s.available => div().into_any_element(),
            ConnectorState::LoggedIn => {
                let (p, h) = (provider.clone(), host.clone());
                Button::new(("account-logout", ix))
                    .when(confirming, |b| b.danger())
                    .when(!confirming, |b| b.outline())
                    .small()
                    .icon(Lucide::LogOut)
                    .label(if confirming { "Really log out?" } else { "Log out" })
                    .tooltip("Logs the server's gh out too: pushes and updates stop working until you connect again.")
                    .loading(busy)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let key = (p.clone(), h.clone());
                        if this.setup_form.confirm_logout.as_ref() == Some(&key) {
                            this.setup_form.confirm_logout = None;
                            this.setup.update(cx, |c, cx| c.connector_logout(&key.0, &key.1, cx));
                        } else {
                            this.setup_form.confirm_logout = Some(key);
                        }
                        cx.notify();
                    }))
                    .into_any_element()
            }
            ConnectorState::LoggingIn { .. } => div().into_any_element(),
            ConnectorState::LoggedOut => {
                let p = provider.clone();
                Button::new(("account-connect", ix))
                    .primary()
                    .small()
                    .icon(Lucide::LogIn)
                    .label(format!("Connect {}", s.provider_name))
                    .loading(busy)
                    .on_click(move |_, _, cx| {
                        let p = p.clone();
                        center.update(cx, |c, cx| c.connector_login(&p, None, cx))
                    })
                    .into_any_element()
            }
        };

        v_flex()
            .p_4()
            .gap_3()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_3()
                    .child(Icon::new(icon).text_color(theme.foreground))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(s.provider_name.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(s.host.clone()),
                                    ),
                            )
                            .child(div().text_xs().text_color(status_color).child(status)),
                    )
                    .child(action),
            )
            .child(body)
            .into_any_element()
    }
}

/// How to paste into a terminal on this OS.
fn paste_shortcut() -> &'static str {
    if cfg!(target_os = "macos") {
        "Cmd+V"
    } else if cfg!(target_os = "windows") {
        "Ctrl+V or right-click"
    } else {
        "Ctrl+Shift+V"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_detail_splits() {
        assert_eq!(
            split_identity("John Willikers <jw@example.com>"),
            Some(("John Willikers".into(), "jw@example.com".into()))
        );
        assert_eq!(split_identity("Not set: commits need them."), None);
    }
}
