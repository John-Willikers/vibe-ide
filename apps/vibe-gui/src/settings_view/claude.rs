//! Settings → Claude: how the server runs Claude Code, without editing
//! files. Four parts:
//!
//! - **Permissions & model** (Vibe settings, `[claude]` in the daemon's
//!   `config.toml`, rendered into session flags): skip permission prompts
//!   or not, and the model of new sessions (`GetClaudeSettings` /
//!   `SaveClaudeSettings`);
//! - **Memory & instructions** ([`super::claude_memory`]): Claude's own
//!   `CLAUDE.md` files and auto-memory folders;
//! - **MCP servers** ([`super::claude_mcp`]): Claude's user-scope MCP
//!   servers, including "install from a GitHub link";
//! - **Plugins** ([`super::claude_plugins`]): Claude Code's installed
//!   plugins, enabled, disabled, configured, updated or uninstalled through
//!   `claude plugin`, and their marketplaces and Browse / Install
//!   ([`super::claude_marketplaces`]).
//!
//! The header's Export / Import profile buttons ([`super::claude_profile`])
//! carry the last three to another host as one file, and Copy to another
//! host ([`super::claude_copy`]) without one.
//!
//! The last three change Claude's own user-scope setup on the server, so
//! they affect Claude everywhere on that host; the page says so. Built so
//! other agents (Codex, Gemini...) can get pages of their own next to it.

use gpui::prelude::*;
use gpui::{AnyElement, Context, Entity, FontWeight, SharedString, Subscription, Window, div, px};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, IndexPath, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    select::{Select, SelectEvent, SelectState},
    spinner::Spinner,
    switch::Switch,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ClientMsg, ServerMsg};

use super::SettingsView;
use super::claude_copy::CopyState;
use super::claude_marketplaces::MarketplacesPane;
use super::claude_mcp::McpPane;
use super::claude_memory::MemoryPane;
use super::claude_plugins::PluginsPane;
use super::claude_profile::ProfilePane;
use crate::backend::error_text;
use crate::logic::claude::{self as logic, ModelChoice};

/// `[claude]` as the daemon last reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ClaudeOptions {
    skip_permissions: bool,
    model: Option<String>,
    models: Vec<String>,
}

#[derive(Default)]
pub struct ClaudePane {
    options: Option<ClaudeOptions>,
    loading: bool,
    saving: bool,
    error: Option<SharedString>,
    /// The model picker, rebuilt when its entries change.
    model_select: Option<Entity<SelectState<Vec<SharedString>>>>,
    model_items: Vec<String>,
    model_sub: Option<Subscription>,
    /// The free-text model field ("Other…").
    custom_model: Option<Entity<InputState>>,
    custom_open: bool,
    subs: Vec<Subscription>,
    pub(super) memory: MemoryPane,
    pub(super) mcp: McpPane,
    pub(super) plugins: PluginsPane,
    pub(super) marketplaces: MarketplacesPane,
    pub(super) profile: ProfilePane,
    pub(super) copy: CopyState,
}

/// Shown under the switch while permissions are skipped; from the
/// security note on `[claude] skip_permissions` in the daemon config.
const SKIP_WARNING: &str = "Claude runs every tool without asking: shell commands, file edits and \
network access, as your user on the server and not limited to the session's worktree. A prompt \
injection in a file or web page Claude reads can then run commands on the server. Turn this off \
for repositories you don't trust.";

/// Shown while permissions are asked for.
const ASK_NOTE: &str = "Claude asks before running tools: answer in the console, or with Allow / \
Deny in the chat view.";

impl SettingsView {
    /// A new connection: everything on the page is reloaded when shown.
    pub(super) fn reset_claude(&mut self) {
        let c = &mut self.claude;
        c.options = None;
        c.loading = false;
        c.saving = false;
        c.error = None;
        c.custom_open = false;
        c.memory.reset();
        c.mcp.reset();
        c.plugins.reset();
        c.marketplaces.reset();
        c.profile.reset();
        c.copy = CopyState::default();
    }

    fn load_claude_settings(&mut self, cx: &mut Context<Self>) {
        if self.claude.loading {
            return;
        }
        self.claude.loading = true;
        self.claude_request(ClientMsg::GetClaudeSettings, cx);
    }

    fn save_claude_settings(
        &mut self,
        skip_permissions: bool,
        model: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.claude.saving = true;
        self.claude_request(
            ClientMsg::SaveClaudeSettings {
                skip_permissions,
                model,
            },
            cx,
        );
    }

    /// Send a settings request; both reply `ClaudeSettings`.
    fn claude_request(&mut self, msg: ClientMsg, cx: &mut Context<Self>) {
        let Some(b) = &self.agents.backend else {
            self.claude.loading = false;
            self.claude.saving = false;
            self.claude.error = Some("Not connected to vibed.".into());
            cx.notify();
            return;
        };
        let fut = b.request(msg);
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                let c = &mut this.claude;
                c.loading = false;
                c.saving = false;
                match reply {
                    Ok(ServerMsg::ClaudeSettings {
                        skip_permissions,
                        model,
                        models,
                    }) => {
                        c.error = None;
                        c.custom_open = false;
                        c.options = Some(ClaudeOptions {
                            skip_permissions,
                            model,
                            models,
                        });
                    }
                    Ok(other) => c.error = Some(format!("unexpected reply: {other:?}").into()),
                    Err(e) => c.error = Some(error_text(&e).into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The model picker for `opts`, (re)built when its entries changed.
    fn ensure_model_select(
        &mut self,
        opts: &ClaudeOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<SelectState<Vec<SharedString>>> {
        let (items, selected) = logic::model_items(&opts.models, opts.model.as_deref());
        if let Some(s) = &self.claude.model_select
            && self.claude.model_items == items
        {
            let s = s.clone();
            let want = SharedString::from(items[selected].clone());
            if s.read(cx).selected_value() != Some(&want) {
                s.update(cx, |s, cx| {
                    s.set_selected_index(Some(IndexPath::new(selected)), window, cx)
                });
            }
            return s;
        }
        let shared: Vec<SharedString> = items.iter().cloned().map(SharedString::from).collect();
        let state = cx.new(|cx| {
            SelectState::new(shared, Some(IndexPath::new(selected)), window, cx).searchable(true)
        });
        let sub = cx.subscribe_in(
            &state,
            window,
            |this, _, ev: &SelectEvent<Vec<SharedString>>, window, cx| {
                let SelectEvent::Confirm(Some(choice)) = ev else {
                    return;
                };
                let Some(opts) = this.claude.options.clone() else {
                    return;
                };
                match logic::model_choice(choice) {
                    ModelChoice::Other => {
                        let input = this.custom_model_input(opts.model.as_deref(), window, cx);
                        input.update(cx, |i, cx| i.focus(window, cx));
                        this.claude.custom_open = true;
                        cx.notify();
                    }
                    ModelChoice::Default => {
                        if opts.model.is_some() {
                            this.save_claude_settings(opts.skip_permissions, None, cx);
                        }
                    }
                    ModelChoice::Named(m) => {
                        if opts.model.as_deref() != Some(m.as_str()) {
                            this.save_claude_settings(opts.skip_permissions, Some(m), cx);
                        }
                    }
                }
            },
        );
        self.claude.model_select = Some(state.clone());
        self.claude.model_items = items;
        self.claude.model_sub = Some(sub);
        state
    }

    fn custom_model_input(
        &mut self,
        current: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(i) = &self.claude.custom_model {
            return i.clone();
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("a model id, e.g. claude-opus-5-5[1m]")
                .default_value(current.unwrap_or_default().to_string())
        });
        let sub = cx.subscribe(&input, |this, _, ev: &InputEvent, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                this.save_custom_model(cx);
            }
        });
        self.claude.subs.push(sub);
        self.claude.custom_model = Some(input.clone());
        input
    }

    fn save_custom_model(&mut self, cx: &mut Context<Self>) {
        let (Some(opts), Some(input)) = (&self.claude.options, &self.claude.custom_model) else {
            return;
        };
        let skip = opts.skip_permissions;
        match logic::typed_model(&input.read(cx).value()) {
            Ok(model) => self.save_claude_settings(skip, model, cx),
            Err(e) => {
                self.claude.error = Some(e.into());
                cx.notify();
            }
        }
    }

    /// A titled block of the page.
    pub(super) fn claude_section(
        title: &'static str,
        blurb: impl Into<SharedString>,
        actions: Option<AnyElement>,
        body: impl IntoElement,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        v_flex()
            .mt_6()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(title),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(blurb.into()),
                            ),
                    )
                    .children(actions),
            )
            .child(body)
            .into_any_element()
    }

    fn render_claude_options(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(opts) = self.claude.options.clone() else {
            let theme = cx.theme();
            return h_flex()
                .py_3()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().small())
                .child("Loading Claude's settings…")
                .into_any_element();
        };
        let select = self.ensure_model_select(&opts, window, cx);
        let saving = self.claude.saving;
        let custom = self
            .claude
            .custom_open
            .then(|| self.claude.custom_model.clone())
            .flatten();
        let skip = opts.skip_permissions;
        let model = opts.model.clone();
        let theme = cx.theme().clone();
        let switch = Switch::new("claude-skip-permissions")
            .checked(skip)
            .disabled(saving)
            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                this.save_claude_settings(*checked, model.clone(), cx);
            }));
        let note = if skip {
            h_flex()
                .items_start()
                .gap_2()
                .p_3()
                .rounded_lg()
                .bg(theme.warning.opacity(0.08))
                .border_1()
                .border_color(theme.warning.opacity(0.4))
                .text_xs()
                .child(
                    Icon::new(Lucide::TriangleAlert)
                        .small()
                        .text_color(theme.warning),
                )
                .child(div().flex_1().min_w_0().child(SKIP_WARNING))
        } else {
            h_flex()
                .items_start()
                .gap_2()
                .p_3()
                .rounded_lg()
                .bg(theme.success.opacity(0.08))
                .border_1()
                .border_color(theme.success.opacity(0.4))
                .text_xs()
                .child(
                    Icon::new(Lucide::ShieldCheck)
                        .small()
                        .text_color(theme.success),
                )
                .child(div().flex_1().min_w_0().child(ASK_NOTE))
        };
        let picker = h_flex()
            .gap_2()
            .when(saving, |el| el.child(Spinner::new().small()))
            .child(
                Select::new(&select)
                    .w(px(260.))
                    .small()
                    .disabled(saving)
                    .search_placeholder("Search models…"),
            );
        v_flex()
            .child(Self::row(
                "Skip permission prompts",
                Some("Passes --dangerously-skip-permissions to Claude in your sessions.".into()),
                switch,
                cx,
            ))
            .child(note)
            .child(Self::row(
                "Default model",
                Some("--model for new sessions; Claude's default when none is set.".into()),
                picker,
                cx,
            ))
            .when_some(custom, |el, input| {
                el.child(
                    h_flex()
                        .pb_3()
                        .gap_2()
                        .justify_end()
                        .child(div().w(px(320.)).child(Input::new(&input).small()))
                        .child(
                            Button::new("claude-model-save")
                                .primary()
                                .small()
                                .label("Use this model")
                                .disabled(saving)
                                .on_click(cx.listener(|this, _, _, cx| this.save_custom_model(cx))),
                        )
                        .child(
                            Button::new("claude-model-cancel")
                                .ghost()
                                .small()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.claude.custom_open = false;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(
                div()
                    .pt_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(
                        "Applies to new sessions (and to a session when it restarts). Plan threads, \
                         spikes, titles and dictation keep their own settings.",
                    ),
            )
            .into_any_element()
    }

    pub(super) fn render_claude(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let connected = self.agents.backend.is_some();
        if !connected {
            let theme = cx.theme();
            return div()
                .py_3()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Connect to a host to configure its Claude Code.")
                .into_any_element();
        }
        if self.claude.options.is_none() && !self.claude.loading && self.claude.error.is_none() {
            self.load_claude_settings(cx);
        }
        let options = self.render_claude_options(window, cx);
        let memory = self.render_claude_memory(window, cx);
        let mcp = self.render_claude_mcp(window, cx);
        let plugins = self.render_claude_plugins(window, cx);
        let profile_buttons = self.render_profile_buttons(cx);
        let profile_panel = self.render_profile_panel(window, cx);
        let theme = cx.theme();
        let error = self.claude.error.clone();
        v_flex()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(
                                "Permissions and the model are Vibe settings (the daemon's config.toml). \
                                 Memory, MCP servers and plugins are Claude's own setup on the server.",
                            ),
                    )
                    .child(profile_buttons)
                    .child(
                        Button::new("claude-refresh")
                            .ghost()
                            .small()
                            .icon(Lucide::RefreshCw)
                            .tooltip("Reload")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.reset_claude();
                                cx.notify();
                            })),
                    ),
            )
            .children(profile_panel)
            .when_some(error, |el, e| {
                el.child(
                    h_flex()
                        .mt_2()
                        .gap_1p5()
                        .text_sm()
                        .text_color(theme.danger)
                        .child(Icon::new(IconName::TriangleAlert).small())
                        .child(e),
                )
            })
            .child(Self::claude_section(
                "Permissions & model",
                "How Vibe starts Claude Code in your sessions.",
                None,
                options,
                cx,
            ))
            .child(memory)
            .child(mcp)
            .child(plugins)
            .into_any_element()
    }
}
