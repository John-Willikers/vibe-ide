//! Settings → Claude → Plugins, the install half: Claude Code's plugin
//! marketplaces (`ListClaudeMarketplaces`), each with Update and Remove,
//! and an "Add marketplace" field (`owner/repo`, a git URL or a path); and
//! Browse, a searchable list of the plugins they offer
//! (`ListAvailableClaudePlugins`), each with Install
//! (`InstallClaudePlugin`).
//!
//! When the marketplace installs a plugin by running a command, the
//! daemon replies `ClaudePluginNeedsConsent` and nothing has run: the
//! consent panel shows that exact command, and only "Run it and install"
//! sends the install again with its sha256. An installed plugin shows up
//! in the installed list above (enabled); one with options to set gets a
//! notice on its row and its options form (`claude_plugins`) opens.

use gpui::prelude::*;
use gpui::{AnyElement, Context, Entity, FontWeight, SharedString, Subscription, Window, div, px};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    spinner::Spinner,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{
    ClaudeAvailableList, ClaudeAvailablePlugin, ClaudeMarketplace, ClaudeMarketplaceList,
    ClientMsg, ServerMsg,
};

use super::SettingsView;
use crate::backend::error_text;
use crate::logic::claude as logic;

/// Browse shows this many matches; the search narrows the rest.
const BROWSE_LIMIT: usize = 60;

/// A marketplace command waiting for the user's yes.
#[derive(Debug, Clone)]
struct Consent {
    id: String,
    command: String,
    sha256: String,
}

#[derive(Default)]
pub struct MarketplacesPane {
    list: Option<ClaudeMarketplaceList>,
    loading: bool,
    /// The marketplace a change runs for (`+` for an add).
    busy: Option<String>,
    error: Option<SharedString>,
    confirm_remove: Option<String>,
    source: Option<Entity<InputState>>,
    /// An add went through: empty the field at the next render.
    clear_source: bool,
    browse_open: bool,
    available: Option<ClaudeAvailableList>,
    available_loading: bool,
    search: Option<Entity<InputState>>,
    /// The plugin being installed.
    installing: Option<String>,
    install_error: Option<SharedString>,
    consent: Option<Consent>,
    /// Just installed, with `userConfig` options to set: its row in the
    /// installed list says so.
    pub(super) needs_options: Option<String>,
    subs: Vec<Subscription>,
}

impl MarketplacesPane {
    /// A new connection: reload everything (the inputs stay).
    pub fn reset(&mut self) {
        *self = MarketplacesPane {
            source: self.source.take(),
            search: self.search.take(),
            subs: std::mem::take(&mut self.subs),
            ..Default::default()
        };
    }
}

impl SettingsView {
    /// Send a marketplace request; all of them reply `ClaudeMarketplaces`.
    fn marketplaces_request(&mut self, msg: ClientMsg, cx: &mut Context<Self>) {
        let Some(b) = self.agents.backend.clone() else {
            return;
        };
        let fut = b.request(msg);
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                let m = &mut this.claude.marketplaces;
                m.loading = false;
                let was_add = m.busy.take().as_deref() == Some("+");
                match reply {
                    Ok(ServerMsg::ClaudeMarketplaces(list)) => {
                        m.error = list.error.clone().map(Into::into);
                        m.confirm_remove = None;
                        m.clear_source |= was_add;
                        m.list = Some(*list);
                        // What can be installed changed with them.
                        m.available = None;
                        if was_add {
                            m.browse_open = true;
                        }
                        if m.browse_open {
                            this.load_available(cx);
                        }
                    }
                    Ok(other) => m.error = Some(format!("unexpected reply: {other:?}").into()),
                    Err(e) => m.error = Some(error_text(&e).into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn load_marketplaces(&mut self, cx: &mut Context<Self>) {
        self.claude.marketplaces.loading = true;
        self.marketplaces_request(ClientMsg::ListClaudeMarketplaces, cx);
    }

    fn change_marketplace(&mut self, key: String, msg: ClientMsg, cx: &mut Context<Self>) {
        let m = &mut self.claude.marketplaces;
        if m.busy.is_some() {
            return;
        }
        m.busy = Some(key);
        m.error = None;
        self.marketplaces_request(msg, cx);
    }

    fn add_marketplace(&mut self, cx: &mut Context<Self>) {
        let Some(input) = &self.claude.marketplaces.source else {
            return;
        };
        let source = input.read(cx).value().trim().to_string();
        if source.is_empty() {
            self.claude.marketplaces.error =
                Some("Type a marketplace: owner/repo, a git URL or a path on the server.".into());
            cx.notify();
            return;
        }
        self.change_marketplace("+".into(), ClientMsg::AddClaudeMarketplace { source }, cx);
    }

    fn load_available(&mut self, cx: &mut Context<Self>) {
        let Some(b) = self.agents.backend.clone() else {
            return;
        };
        self.claude.marketplaces.available_loading = true;
        let fut = b.request(ClientMsg::ListAvailableClaudePlugins);
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                let m = &mut this.claude.marketplaces;
                m.available_loading = false;
                m.available = Some(match reply {
                    Ok(ServerMsg::ClaudeAvailablePlugins(a)) => *a,
                    Ok(other) => ClaudeAvailableList {
                        plugins: Vec::new(),
                        error: Some(format!("unexpected reply: {other:?}")),
                    },
                    Err(e) => ClaudeAvailableList {
                        plugins: Vec::new(),
                        error: Some(error_text(&e)),
                    },
                });
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Install `id`; with `accept`, the sha256 of the command the user
    /// just accepted.
    fn install_claude_plugin(
        &mut self,
        id: String,
        accept: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(b) = self.agents.backend.clone() else {
            return;
        };
        let m = &mut self.claude.marketplaces;
        if m.installing.is_some() {
            return;
        }
        m.installing = Some(id.clone());
        m.install_error = None;
        m.consent = None;
        let fut = b.request(ClientMsg::InstallClaudePlugin {
            id: id.clone(),
            accept_command: accept,
        });
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                let m = &mut this.claude.marketplaces;
                m.installing = None;
                match reply {
                    Ok(ServerMsg::ClaudePlugins(list)) => {
                        if let Some(a) = &mut m.available {
                            a.plugins.retain(|p| p.id != id);
                        }
                        m.needs_options = list
                            .plugins
                            .iter()
                            .any(|p| p.id == id && p.has_user_config)
                            .then(|| id.clone());
                        let configure = m.needs_options.clone();
                        let p = &mut this.claude.plugins;
                        p.error = list.error.clone().map(Into::into);
                        p.list = Some(*list);
                        // It has options to set: open its form right away.
                        if let Some(id) = configure {
                            this.open_claude_plugin_form(id, cx);
                        }
                    }
                    Ok(ServerMsg::ClaudePluginNeedsConsent {
                        id,
                        command,
                        sha256,
                    }) => {
                        m.consent = Some(Consent {
                            id,
                            command,
                            sha256,
                        });
                    }
                    Ok(other) => {
                        m.install_error = Some(format!("unexpected reply: {other:?}").into())
                    }
                    Err(e) => m.install_error = Some(format!("{id}: {}", error_text(&e)).into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn render_marketplace_row(
        &self,
        ix: usize,
        m: &ClaudeMarketplace,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let pane = &self.claude.marketplaces;
        let any_busy = pane.busy.is_some();
        let busy = pane.busy.as_deref() == Some(m.name.as_str());
        let confirming = pane.confirm_remove.as_deref() == Some(m.name.as_str());
        let from = match (m.source.as_str(), m.location.as_str()) {
            (_, "") => m.source.clone(),
            ("", l) => l.to_string(),
            (s, l) => format!("{s}: {l}"),
        };
        let info = v_flex()
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(m.name.clone()),
            )
            .child(
                div()
                    .text_xs()
                    .font_family(crate::workspace::mono())
                    .text_color(theme.muted_foreground)
                    .truncate()
                    .child(from),
            );
        let name = m.name.clone();
        let controls = if confirming {
            h_flex()
                .gap_1()
                .child(div().text_xs().child("Remove this marketplace?"))
                .child(
                    Button::new(("claude-market-remove-no", ix))
                        .ghost()
                        .xsmall()
                        .label("Keep")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.claude.marketplaces.confirm_remove = None;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new(("claude-market-remove-yes", ix))
                        .danger()
                        .xsmall()
                        .label("Remove")
                        .loading(busy)
                        .disabled(any_busy)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let msg = ClientMsg::RemoveClaudeMarketplace { name: name.clone() };
                            this.change_marketplace(name.clone(), msg, cx);
                        })),
                )
        } else {
            let ask = m.name.clone();
            h_flex()
                .gap_1()
                .when(busy, |el| el.child(Spinner::new().small()))
                .child(
                    Button::new(("claude-market-update", ix))
                        .ghost()
                        .xsmall()
                        .icon(Lucide::RefreshCw)
                        .tooltip("Fetch the marketplace's latest catalog")
                        .disabled(any_busy)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let msg = ClientMsg::UpdateClaudeMarketplace { name: name.clone() };
                            this.change_marketplace(name.clone(), msg, cx);
                        })),
                )
                .child(
                    Button::new(("claude-market-remove", ix))
                        .ghost()
                        .xsmall()
                        .icon(Lucide::Trash)
                        .tooltip("Remove this marketplace")
                        .disabled(any_busy)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.claude.marketplaces.confirm_remove = Some(ask.clone());
                            cx.notify();
                        })),
                )
        };
        h_flex()
            .px_3()
            .py_1p5()
            .gap_3()
            .when(ix > 0, |el| el.border_t_1().border_color(theme.border))
            .child(info)
            .child(controls.flex_shrink_0())
            .into_any_element()
    }

    fn render_available_row(
        &self,
        ix: usize,
        p: &ClaudeAvailablePlugin,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let pane = &self.claude.marketplaces;
        let installing = pane.installing.as_deref() == Some(p.id.as_str());
        let blocked = pane.installing.is_some() || pane.consent.is_some();
        let mut meta = vec![p.marketplace.clone()];
        if !p.version.is_empty() {
            meta.push(format!("v{}", p.version));
        }
        if let Some(n) = p.install_count {
            meta.push(logic::installs_text(n));
        }
        let id = p.id.clone();
        h_flex()
            .px_3()
            .py_2()
            .gap_3()
            .items_start()
            .when(ix > 0, |el| el.border_t_1().border_color(theme.border))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(
                        if p.name.is_empty() {
                            p.id.clone()
                        } else {
                            p.name.clone()
                        },
                    ))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(meta.join(" · ")),
                    )
                    .when(!p.description.is_empty(), |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .line_clamp(2)
                                .child(p.description.clone()),
                        )
                    }),
            )
            .child(
                Button::new(("claude-available-install", ix))
                    .outline()
                    .xsmall()
                    .icon(Lucide::Download)
                    .label("Install")
                    .loading(installing)
                    .disabled(blocked)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.install_claude_plugin(id.clone(), None, cx);
                    })),
            )
            .into_any_element()
    }

    /// The marketplace's install command, before anything runs.
    fn render_consent(&self, c: &Consent, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let (id, sha) = (c.id.clone(), c.sha256.clone());
        let marketplace =
            c.id.rsplit_once('@')
                .map(|(_, m)| m)
                .unwrap_or("its marketplace");
        v_flex()
            .p_3()
            .gap_2()
            .rounded_lg()
            .border_1()
            .border_color(theme.warning)
            .bg(theme.warning.opacity(0.08))
            .child(
                h_flex()
                    .gap_1p5()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .small()
                            .text_color(theme.warning),
                    )
                    .child(format!("Installing {} runs a command on the server", c.id)),
            )
            .child(div().text_xs().child(format!(
                "Marketplace \"{marketplace}\" installs this plugin by running this command as \
                 your user on the server. Nothing has run yet."
            )))
            .child(
                div()
                    .id("claude-consent-command")
                    .p_2()
                    .rounded_md()
                    .bg(theme.secondary)
                    .max_h(px(160.))
                    .overflow_y_scroll()
                    .text_xs()
                    .font_family(crate::workspace::mono())
                    .child(c.command.clone()),
            )
            .child(
                div()
                    .text_xs()
                    .font_family(crate::workspace::mono())
                    .text_color(theme.muted_foreground)
                    .child(format!("sha256 {}", c.sha256)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("claude-consent-cancel")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.claude.marketplaces.consent = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("claude-consent-run")
                            .danger()
                            .small()
                            .label("Run it and install")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.install_claude_plugin(id.clone(), Some(sha.clone()), cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_browse(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let query = self
            .claude
            .marketplaces
            .search
            .as_ref()
            .map(|s| s.read(cx).value().to_string())
            .unwrap_or_default();
        let pane = &self.claude.marketplaces;
        let search = pane.search.clone().expect("created in render");
        let matches: Vec<ClaudeAvailablePlugin> = pane
            .available
            .iter()
            .flat_map(|a| a.plugins.iter())
            .filter(|p| logic::available_matches(p, &query))
            .cloned()
            .collect();
        let total = matches.len();
        let error = pane.available.as_ref().and_then(|a| a.error.clone());
        let loading = pane.available_loading;
        let loaded = pane.available.is_some();
        let rows: Vec<AnyElement> = matches
            .iter()
            .take(BROWSE_LIMIT)
            .enumerate()
            .map(|(ix, p)| self.render_available_row(ix, p, cx))
            .collect();
        let body: AnyElement = if !loaded {
            h_flex()
                .py_2()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .when(loading, |el| {
                    el.child(Spinner::new().small())
                        .child("Reading the marketplaces…")
                })
                .into_any_element()
        } else if rows.is_empty() {
            div()
                .py_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(if query.trim().is_empty() {
                    "Every plugin these marketplaces offer is installed."
                } else {
                    "No plugin matches."
                })
                .into_any_element()
        } else {
            div()
                .id("claude-available")
                .max_h(px(420.))
                .overflow_y_scroll()
                .rounded_lg()
                .border_1()
                .border_color(theme.border)
                .child(v_flex().children(rows))
                .into_any_element()
        };
        v_flex()
            .mt_2()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child("Available plugins"),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&search).small()))
                    .child(
                        Button::new("claude-available-reload")
                            .ghost()
                            .small()
                            .icon(Lucide::RefreshCw)
                            .tooltip("Runs claude plugin list --available")
                            .loading(loading)
                            .disabled(loading)
                            .on_click(cx.listener(|this, _, _, cx| this.load_available(cx))),
                    ),
            )
            .when_some(error, |el, e| {
                el.child(div().text_sm().text_color(theme.danger).child(e))
            })
            .child(body)
            .when(total > BROWSE_LIMIT, |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!(
                            "{} more: search to narrow the list.",
                            total - BROWSE_LIMIT
                        )),
                )
            })
            .into_any_element()
    }

    /// Marketplaces, Browse and the consent panel, under the installed
    /// plugins.
    pub(super) fn render_claude_marketplaces(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let m = &self.claude.marketplaces;
        if m.list.is_none() && !m.loading && m.error.is_none() {
            self.load_marketplaces(cx);
        }
        if self.claude.marketplaces.source.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("owner/repo, a git URL or a path on the server")
            });
            let sub = cx.subscribe(&input, |this, _, ev: &InputEvent, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.add_marketplace(cx);
                }
            });
            self.claude.marketplaces.subs.push(sub);
            self.claude.marketplaces.source = Some(input);
        }
        if self.claude.marketplaces.search.is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search plugins"));
            let sub = cx.subscribe(&input, |_, _, ev: &InputEvent, cx| {
                if let InputEvent::Change = ev {
                    cx.notify();
                }
            });
            self.claude.marketplaces.subs.push(sub);
            self.claude.marketplaces.search = Some(input);
        }
        if std::mem::take(&mut self.claude.marketplaces.clear_source)
            && let Some(s) = self.claude.marketplaces.source.clone()
        {
            s.update(cx, |s, cx| s.set_value("", window, cx));
        }
        let rows: Vec<AnyElement> = self
            .claude
            .marketplaces
            .list
            .clone()
            .iter()
            .flat_map(|l| l.marketplaces.iter())
            .enumerate()
            .map(|(ix, m)| self.render_marketplace_row(ix, m, cx))
            .collect();
        let consent = self
            .claude
            .marketplaces
            .consent
            .clone()
            .map(|c| self.render_consent(&c, cx));
        let browse = self
            .claude
            .marketplaces
            .browse_open
            .then(|| self.render_browse(cx));
        let theme = cx.theme().clone();
        let m = &self.claude.marketplaces;
        let source = m.source.clone().expect("created above");
        let adding = m.busy.as_deref() == Some("+");
        let label = |t: &'static str| {
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(t)
        };
        let list: AnyElement = if m.list.is_none() {
            h_flex()
                .py_1()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .when(m.loading, |el| {
                    el.child(Spinner::new().small())
                        .child("Loading marketplaces…")
                })
                .into_any_element()
        } else if rows.is_empty() {
            div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("No marketplaces yet: add one below.")
                .into_any_element()
        } else {
            v_flex()
                .rounded_lg()
                .border_1()
                .border_color(theme.border)
                .overflow_hidden()
                .children(rows)
                .into_any_element()
        };
        let browse_open = m.browse_open;
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(label("Marketplaces")))
                    .child(
                        Button::new("claude-browse")
                            .outline()
                            .small()
                            .icon(if browse_open {
                                Lucide::ChevronUp
                            } else {
                                Lucide::Search
                            })
                            .label(if browse_open {
                                "Hide plugins"
                            } else {
                                "Browse plugins"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                let m = &mut this.claude.marketplaces;
                                m.browse_open = !m.browse_open;
                                if m.browse_open && m.available.is_none() && !m.available_loading {
                                    this.load_available(cx);
                                }
                                cx.notify();
                            })),
                    ),
            )
            .when_some(m.error.clone(), |el, e| {
                el.child(
                    h_flex()
                        .gap_1p5()
                        .text_sm()
                        .text_color(theme.danger)
                        .child(Icon::new(IconName::TriangleAlert).small())
                        .child(e),
                )
            })
            .child(list)
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&source).small()))
                    .child(
                        Button::new("claude-market-add")
                            .outline()
                            .small()
                            .icon(IconName::Plus)
                            .label("Add marketplace")
                            .loading(adding)
                            .disabled(m.busy.is_some())
                            .on_click(cx.listener(|this, _, _, cx| this.add_marketplace(cx))),
                    ),
            )
            .when_some(m.install_error.clone(), |el, e| {
                el.child(
                    h_flex()
                        .gap_1p5()
                        .text_sm()
                        .text_color(theme.danger)
                        .child(Icon::new(IconName::TriangleAlert).small())
                        .child(e),
                )
            })
            .children(consent)
            .children(browse)
            .into_any_element()
    }
}
