//! Settings → Claude → Plugins: Claude Code's installed plugins
//! (`ListClaudePlugins`, from `claude plugin list --json` on the server),
//! each with its version and scope, an enable switch
//! (`SetClaudePluginEnabled`), Update (`UpdateClaudePlugin`) and Uninstall
//! with a confirmation (`UninstallClaudePlugin`), and its load errors and
//! notes. Only user-scope plugins can be changed here; the others belong to
//! a repository (or an admin) and are shown read-only. A failed change
//! shows Claude's own message.
//!
//! Marketplaces, Browse and installing are in [`super::claude_marketplaces`].

use gpui::prelude::*;
use gpui::{AnyElement, Context, FontWeight, SharedString, Window, div};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    spinner::Spinner,
    switch::Switch,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ClaudePluginInfo, ClaudePluginList, ClientMsg, ServerMsg};

use super::SettingsView;
use crate::backend::error_text;
use crate::logic::claude as logic;

#[derive(Default)]
pub struct PluginsPane {
    pub(super) list: Option<ClaudePluginList>,
    loading: bool,
    /// The plugin a change is running for.
    busy: Option<String>,
    pub(super) error: Option<SharedString>,
    confirm_uninstall: Option<String>,
}

impl PluginsPane {
    pub fn reset(&mut self) {
        self.list = None;
        self.loading = false;
        self.busy = None;
        self.error = None;
        self.confirm_uninstall = None;
    }
}

impl SettingsView {
    /// Send a plugin request; all of them reply `ClaudePlugins`. A change
    /// that fails keeps the list and shows Claude's message.
    fn claude_plugins_request(&mut self, msg: ClientMsg, cx: &mut Context<Self>) {
        let Some(b) = self.agents.backend.clone() else {
            return;
        };
        let fut = b.request(msg);
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                let p = &mut this.claude.plugins;
                p.loading = false;
                p.busy = None;
                match reply {
                    Ok(ServerMsg::ClaudePlugins(list)) => {
                        p.error = list.error.clone().map(Into::into);
                        p.confirm_uninstall = None;
                        p.list = Some(*list);
                    }
                    Ok(other) => p.error = Some(format!("unexpected reply: {other:?}").into()),
                    Err(e) => p.error = Some(error_text(&e).into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn load_claude_plugins(&mut self, cx: &mut Context<Self>) {
        self.claude.plugins.loading = true;
        self.claude_plugins_request(ClientMsg::ListClaudePlugins, cx);
    }

    /// Run a change for plugin `id`.
    fn change_claude_plugin(&mut self, id: String, msg: ClientMsg, cx: &mut Context<Self>) {
        if self.claude.plugins.busy.is_some() {
            return;
        }
        self.claude.plugins.busy = Some(id);
        self.claude.plugins.error = None;
        self.claude_plugins_request(msg, cx);
    }

    fn render_claude_plugin_row(
        &self,
        ix: usize,
        p: &ClaudePluginInfo,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let pane = &self.claude.plugins;
        let editable = logic::plugin_editable(p);
        let any_busy = pane.busy.is_some();
        let busy = pane.busy.as_deref() == Some(p.id.as_str());
        let confirming = pane.confirm_uninstall.as_deref() == Some(p.id.as_str());
        let title = logic::plugin_title(p);
        let chip = |text: String| {
            div()
                .px_1p5()
                .rounded_sm()
                .border_1()
                .border_color(theme.border)
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(text)
        };
        let mut info = v_flex().flex_1().min_w_0().gap_0p5().child(
            h_flex()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .when(!p.enabled, |d| d.text_color(theme.muted_foreground))
                        .child(title),
                )
                .when(!p.version.is_empty(), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .font_family(crate::workspace::mono())
                            .text_color(theme.muted_foreground)
                            .child(format!("v{}", p.version)),
                    )
                })
                .child(chip(if p.scope.is_empty() {
                    "unknown scope".into()
                } else {
                    p.scope.clone()
                })),
        );
        info = info.child(
            div()
                .text_xs()
                .font_family(crate::workspace::mono())
                .text_color(theme.muted_foreground.opacity(0.9))
                .truncate()
                .child(p.id.clone()),
        );
        if !p.description.is_empty() {
            info = info.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .line_clamp(2)
                    .child(p.description.clone()),
            );
        }
        if !p.mcp_servers.is_empty() {
            info = info.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("MCP servers: {}", p.mcp_servers.join(", "))),
            );
        }
        for (k, e) in p.errors.iter().enumerate() {
            info = info.child(
                h_flex()
                    .id(("claude-plugin-error", ix * 1000 + k))
                    .items_start()
                    .gap_1p5()
                    .text_xs()
                    .text_color(theme.danger)
                    .child(Icon::new(IconName::TriangleAlert).xsmall())
                    .child(div().flex_1().min_w_0().child(e.clone())),
            );
        }
        for (k, n) in p.notes.iter().enumerate() {
            info = info.child(
                h_flex()
                    .id(("claude-plugin-note", ix * 1000 + k))
                    .items_start()
                    .gap_1p5()
                    .text_xs()
                    .text_color(theme.warning)
                    .child(Icon::new(Lucide::Info).xsmall())
                    .child(div().flex_1().min_w_0().child(n.clone())),
            );
        }
        // Just installed from Browse, with userConfig options to set.
        // TODO(#97): open the configure form from here.
        if self.claude.marketplaces.needs_options.as_deref() == Some(p.id.as_str()) {
            info = info.child(
                h_flex()
                    .gap_1p5()
                    .text_xs()
                    .text_color(theme.warning)
                    .child(Icon::new(Lucide::Info).xsmall())
                    .child("Installed. This plugin has options to set."),
            );
        }
        if !editable {
            info = info.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "Installed at {} scope: change it with claude plugin there.",
                        if p.scope.is_empty() {
                            "another"
                        } else {
                            &p.scope
                        }
                    )),
            );
        }
        let controls: AnyElement = if confirming {
            let id = p.id.clone();
            h_flex()
                .flex_shrink_0()
                .gap_1()
                .child(div().text_xs().child("Uninstall from Claude?"))
                .child(
                    Button::new(("claude-plugin-uninstall-no", ix))
                        .ghost()
                        .xsmall()
                        .label("Keep")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.claude.plugins.confirm_uninstall = None;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new(("claude-plugin-uninstall-yes", ix))
                        .danger()
                        .xsmall()
                        .label("Uninstall")
                        .loading(busy)
                        .disabled(any_busy)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let msg = ClientMsg::UninstallClaudePlugin { id: id.clone() };
                            this.change_claude_plugin(id.clone(), msg, cx);
                        })),
                )
                .into_any_element()
        } else {
            let (id_switch, id_update, id_ask) = (p.id.clone(), p.id.clone(), p.id.clone());
            h_flex()
                .flex_shrink_0()
                .gap_1()
                .when(busy, |el| el.child(Spinner::new().small()))
                .when(editable, |el| {
                    el.child(
                        Button::new(("claude-plugin-update", ix))
                            .ghost()
                            .xsmall()
                            .icon(Lucide::RefreshCw)
                            .tooltip("Update to the marketplace's latest version")
                            .disabled(any_busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let msg = ClientMsg::UpdateClaudePlugin {
                                    id: id_update.clone(),
                                };
                                this.change_claude_plugin(id_update.clone(), msg, cx);
                            })),
                    )
                    .child(
                        Button::new(("claude-plugin-uninstall", ix))
                            .ghost()
                            .xsmall()
                            .icon(Lucide::Trash)
                            .tooltip("Uninstall this plugin")
                            .disabled(any_busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.claude.plugins.confirm_uninstall = Some(id_ask.clone());
                                cx.notify();
                            })),
                    )
                })
                .child(
                    Switch::new(("claude-plugin-enabled", ix))
                        .checked(p.enabled)
                        .disabled(!editable || any_busy)
                        .tooltip(if !editable {
                            "Not a user-scope plugin"
                        } else if p.enabled {
                            "Enabled: turn off to disable it"
                        } else {
                            "Disabled: turn on to enable it"
                        })
                        .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                            let msg = ClientMsg::SetClaudePluginEnabled {
                                id: id_switch.clone(),
                                enabled: *checked,
                            };
                            this.change_claude_plugin(id_switch.clone(), msg, cx);
                        })),
                )
                .into_any_element()
        };
        h_flex()
            .px_3()
            .py_2p5()
            .gap_3()
            .items_start()
            .when(ix > 0, |el| el.border_t_1().border_color(theme.border))
            .child(info)
            .child(controls)
            .into_any_element()
    }

    pub(super) fn render_claude_plugins(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let marketplaces = self.render_claude_marketplaces(window, cx);
        let p = &self.claude.plugins;
        if p.list.is_none() && !p.loading && p.error.is_none() {
            self.load_claude_plugins(cx);
        }
        let rows: Vec<AnyElement> = self
            .claude
            .plugins
            .list
            .iter()
            .flat_map(|l| l.plugins.iter())
            .enumerate()
            .map(|(ix, plugin)| self.render_claude_plugin_row(ix, plugin, cx))
            .collect();
        let p = &self.claude.plugins;
        let theme = cx.theme().clone();
        let loaded = p.list.is_some();
        let loading = p.loading;
        let error = p.error.clone();
        let list: AnyElement = if !loaded {
            h_flex()
                .py_3()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .when(loading, |el| {
                    el.child(Spinner::new().small()).child("Loading plugins…")
                })
                .into_any_element()
        } else if rows.is_empty() {
            div()
                .py_3()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(if error.is_some() {
                    ""
                } else {
                    "No Claude Code plugins installed."
                })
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
        let actions = Button::new("claude-plugins-reload")
            .ghost()
            .small()
            .icon(Lucide::RefreshCw)
            .label("Reload")
            .loading(loading)
            .disabled(loading || p.busy.is_some())
            .tooltip("Runs claude plugin list")
            .on_click(cx.listener(|this, _, _, cx| {
                this.claude.plugins.error = None;
                this.load_claude_plugins(cx);
            }))
            .into_any_element();
        Self::claude_section(
            "Plugins",
            "Claude Code plugins installed on this host (claude plugin list): skills, agents, \
             hooks and MCP servers bundled together.",
            Some(actions),
            v_flex()
                .gap_3()
                .when_some(error, |el, e| {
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
                .child(div().text_xs().text_color(theme.muted_foreground).child(
                    "Changes take effect in new sessions (and in a session when it restarts).",
                ))
                .child(marketplaces),
            cx,
        )
    }
}
