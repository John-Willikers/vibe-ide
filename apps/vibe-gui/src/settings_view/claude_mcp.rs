//! Settings → Claude → MCP servers: Claude's user-scope MCP servers
//! (`ListMcpServers`), with their health on demand, an add form
//! (`AddMcpServer`; secret values masked), remove with a confirmation
//! (`RemoveMcpServer`), and "Install from GitHub" (`InstallMcpFromGitHub`):
//! a setup terminal where Claude installs the server from the repository,
//! shown here; when it exits the list reloads.

use gpui::prelude::*;
use gpui::{AnyElement, Context, Entity, FontWeight, SharedString, Window, div, px};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputState},
    spinner::Spinner,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ClientMsg, McpList, McpServerInfo, ServerMsg};

use super::SettingsView;
use crate::backend::error_text;
use crate::logic::claude::{self as logic, McpForm};

/// Title prefix of the daemon's install terminal.
const INSTALL_TITLE: &str = "Install MCP server";

struct AddForm {
    transport: &'static str,
    name: Entity<InputState>,
    command: Entity<InputState>,
    args: Entity<InputState>,
    url: Entity<InputState>,
    /// Env vars (stdio) or headers (http / sse): name, masked value.
    pairs: Vec<(Entity<InputState>, Entity<InputState>)>,
}

#[derive(Default)]
pub struct McpPane {
    list: Option<McpList>,
    loading: bool,
    checking: bool,
    busy: bool,
    error: Option<SharedString>,
    form: Option<AddForm>,
    confirm_remove: Option<String>,
    install_url: Option<Entity<InputState>>,
    installing: bool,
    /// The install terminal the list was last reloaded after.
    reloaded_after: Option<String>,
}

impl McpPane {
    pub fn reset(&mut self) {
        self.list = None;
        self.loading = false;
        self.checking = false;
        self.busy = false;
        self.error = None;
        self.form = None;
        self.confirm_remove = None;
        self.installing = false;
    }
}

impl SettingsView {
    /// Send an MCP request; all of them reply `McpServers` (or, for the
    /// install, `ToolStarted`).
    fn mcp_request(&mut self, msg: ClientMsg, cx: &mut Context<Self>) {
        let Some(b) = self.agents.backend.clone() else {
            return;
        };
        let editing = matches!(
            msg,
            ClientMsg::AddMcpServer { .. } | ClientMsg::RemoveMcpServer { .. }
        );
        let fut = b.request(msg);
        let setup = self.setup.clone();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                let p = &mut this.claude.mcp;
                p.loading = false;
                p.checking = false;
                p.busy = false;
                p.installing = false;
                match reply {
                    Ok(ServerMsg::McpServers(list)) => {
                        p.error = list.error.clone().map(Into::into);
                        p.list = Some(*list);
                        if editing {
                            p.form = None;
                            p.confirm_remove = None;
                        }
                    }
                    Ok(ServerMsg::ToolStarted(info)) => {
                        p.error = None;
                        setup.update(cx, |s, cx| s.adopt_tool(info, cx));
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

    fn load_mcp(&mut self, health: bool, cx: &mut Context<Self>) {
        let p = &mut self.claude.mcp;
        p.loading = true;
        p.checking = health;
        self.mcp_request(ClientMsg::ListMcpServers { health }, cx);
    }

    fn open_mcp_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let field = |placeholder: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        let form = AddForm {
            transport: "stdio",
            name: field("e.g. context7", window, cx),
            command: field("e.g. npx", window, cx),
            args: field("e.g. -y @upstash/context7-mcp", window, cx),
            url: field("https://example.com/mcp", window, cx),
            pairs: Vec::new(),
        };
        form.name.update(cx, |i, cx| i.focus(window, cx));
        self.claude.mcp.form = Some(form);
        self.add_mcp_pair(window, cx);
        cx.notify();
    }

    fn add_mcp_pair(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &self.claude.mcp.form else {
            return;
        };
        let stdio = form.transport == "stdio";
        let key = cx.new(|cx| {
            InputState::new(window, cx).placeholder(if stdio { "API_KEY" } else { "Authorization" })
        });
        let value = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("value (hidden)")
                .masked(true)
        });
        if let Some(form) = &mut self.claude.mcp.form {
            form.pairs.push((key, value));
        }
        cx.notify();
    }

    fn save_mcp_form(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &self.claude.mcp.form else {
            return;
        };
        let text = |e: &Entity<InputState>| e.read(cx).value().to_string();
        let f = McpForm {
            name: text(&form.name),
            transport: form.transport.to_string(),
            command: text(&form.command),
            args: text(&form.args),
            url: text(&form.url),
            pairs: form.pairs.iter().map(|(k, v)| (text(k), text(v))).collect(),
        };
        match logic::mcp_spec(&f) {
            Ok(server) => {
                self.claude.mcp.busy = true;
                self.mcp_request(ClientMsg::AddMcpServer { server }, cx);
            }
            Err(e) => {
                self.claude.mcp.error = Some(e.into());
                cx.notify();
            }
        }
    }

    fn install_mcp(&mut self, cx: &mut Context<Self>) {
        let Some(input) = &self.claude.mcp.install_url else {
            return;
        };
        let url = input.read(cx).value().trim().to_string();
        if !logic::is_github_repo(&url) {
            self.claude.mcp.error =
                Some("Paste a GitHub repository link, like https://github.com/owner/name.".into());
            cx.notify();
            return;
        }
        if self.setup.read(cx).tool().is_some_and(|t| t.running()) {
            self.claude.mcp.error =
                Some("Finish (or stop) the command in the setup terminal first.".into());
            cx.notify();
            return;
        }
        self.claude.mcp.installing = true;
        self.mcp_request(ClientMsg::InstallMcpFromGitHub { url }, cx);
    }

    fn render_mcp_form(&self, form: &AddForm, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let label = |t: &'static str| {
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(t)
        };
        let stdio = form.transport == "stdio";
        let mut kinds = h_flex().gap_1();
        for (ix, (t, name)) in [
            ("stdio", "Command (stdio)"),
            ("http", "HTTP"),
            ("sse", "SSE"),
        ]
        .into_iter()
        .enumerate()
        {
            kinds = kinds.child(
                Button::new(("mcp-kind", ix))
                    .small()
                    .when(form.transport == t, |b| b.primary())
                    .when(form.transport != t, |b| b.outline())
                    .label(name)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(f) = &mut this.claude.mcp.form {
                            f.transport = t;
                        }
                        cx.notify();
                    })),
            );
        }
        let mut pairs = v_flex().gap_1();
        for (ix, (k, v)) in form.pairs.iter().enumerate() {
            pairs = pairs.child(
                h_flex()
                    .gap_2()
                    .child(div().w(px(200.)).child(Input::new(k).small()))
                    .child(div().flex_1().child(Input::new(v).small().mask_toggle()))
                    .child(
                        Button::new(("mcp-pair-remove", ix))
                            .ghost()
                            .xsmall()
                            .icon(Lucide::X)
                            .tooltip("Remove")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(f) = &mut this.claude.mcp.form
                                    && ix < f.pairs.len()
                                {
                                    f.pairs.remove(ix);
                                }
                                cx.notify();
                            })),
                    ),
            );
        }
        let busy = self.claude.mcp.busy;
        v_flex()
            .p_4()
            .gap_2()
            .rounded_lg()
            .border_1()
            .border_color(theme.primary.opacity(0.5))
            .bg(theme.secondary.opacity(0.5))
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Add an MCP server (user scope)"),
            )
            .child(label("Name"))
            .child(div().w(px(240.)).child(Input::new(&form.name).small()))
            .child(label("Type"))
            .child(kinds)
            .when(stdio, |el| {
                el.child(
                    h_flex()
                        .gap_3()
                        .child(
                            v_flex()
                                .w(px(200.))
                                .gap_1()
                                .child(label("Command"))
                                .child(Input::new(&form.command).small()),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .gap_1()
                                .child(label("Arguments"))
                                .child(Input::new(&form.args).small()),
                        ),
                )
            })
            .when(!stdio, |el| {
                el.child(label("URL")).child(Input::new(&form.url).small())
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(label(if stdio {
                        "Environment variables"
                    } else {
                        "Headers"
                    }))
                    .child(
                        Button::new("mcp-pair-add")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .label("Add")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.add_mcp_pair(window, cx)),
                            ),
                    ),
            )
            .child(pairs)
            .child(
                h_flex()
                    .pt_1()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("mcp-cancel")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.claude.mcp.form = None;
                                this.claude.mcp.error = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("mcp-save")
                            .primary()
                            .small()
                            .label("Add server")
                            .loading(busy)
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.save_mcp_form(cx))),
                    ),
            )
            .into_any_element()
    }

    fn render_mcp_row(&self, ix: usize, s: &McpServerInfo, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let confirming = self.claude.mcp.confirm_remove.as_deref() == Some(s.name.as_str());
        let busy = self.claude.mcp.busy;
        let (dot, status) = match (&s.health, s.healthy) {
            (Some(h), Some(true)) => (theme.success, h.clone()),
            (Some(h), _) => (theme.danger, h.clone()),
            (None, _) => (theme.muted_foreground.opacity(0.5), String::new()),
        };
        let mut secrets: Vec<String> = s.env.clone();
        secrets.extend(s.headers.iter().cloned());
        let (name_ask, name_yes) = (s.name.clone(), s.name.clone());
        h_flex()
            .px_3()
            .py_2p5()
            .gap_3()
            .when(ix > 0, |el| el.border_t_1().border_color(theme.border))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().size(px(7.)).rounded_full().bg(dot))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(s.name.clone()),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(theme.border)
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(s.transport.clone()),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_family(crate::workspace::mono())
                            .text_color(theme.muted_foreground.opacity(0.9))
                            .truncate()
                            .child(logic::mcp_target(s)),
                    )
                    .when(!secrets.is_empty(), |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!("{} (values hidden)", secrets.join(", "))),
                        )
                    })
                    .when(!status.is_empty(), |el| {
                        el.child(div().text_xs().text_color(dot).line_clamp(2).child(status))
                    }),
            )
            .child(if confirming {
                h_flex()
                    .flex_shrink_0()
                    .gap_1()
                    .child(div().text_xs().child("Remove from Claude?"))
                    .child(
                        Button::new(("mcp-remove-no", ix))
                            .ghost()
                            .xsmall()
                            .label("Keep")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.claude.mcp.confirm_remove = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(("mcp-remove-yes", ix))
                            .danger()
                            .xsmall()
                            .label("Remove")
                            .loading(busy)
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.claude.mcp.busy = true;
                                this.mcp_request(
                                    ClientMsg::RemoveMcpServer {
                                        name: name_yes.clone(),
                                    },
                                    cx,
                                )
                            })),
                    )
                    .into_any_element()
            } else {
                Button::new(("mcp-remove", ix))
                    .ghost()
                    .xsmall()
                    .icon(Lucide::Trash)
                    .tooltip("Remove this server")
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.claude.mcp.confirm_remove = Some(name_ask.clone());
                        cx.notify();
                    }))
                    .into_any_element()
            })
            .into_any_element()
    }

    pub(super) fn render_claude_mcp(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = &self.claude.mcp;
        if p.list.is_none() && !p.loading && p.error.is_none() {
            self.load_mcp(false, cx);
        }
        if self.claude.mcp.install_url.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx).placeholder("https://github.com/owner/some-mcp-server")
            });
            self.claude.mcp.install_url = Some(input);
        }
        // The install terminal finished: the server may be there now.
        let finished = self.setup.read(cx).tool().and_then(|t| {
            (!t.running() && t.info.title.starts_with(INSTALL_TITLE)).then(|| t.info.id.clone())
        });
        if let Some(id) = finished
            && self.claude.mcp.reloaded_after.as_ref() != Some(&id)
        {
            self.claude.mcp.reloaded_after = Some(id);
            self.load_mcp(false, cx);
        }
        let install_terminal = self
            .setup
            .read(cx)
            .tool()
            .is_some_and(|t| t.info.title.starts_with(INSTALL_TITLE));
        let tool = install_terminal
            .then(|| self.render_tool(window, cx))
            .flatten();
        let form = self
            .claude
            .mcp
            .form
            .as_ref()
            .map(|f| self.render_mcp_form(f, cx));
        let rows: Vec<AnyElement> = self
            .claude
            .mcp
            .list
            .iter()
            .flat_map(|l| l.servers.iter())
            .enumerate()
            .map(|(ix, s)| self.render_mcp_row(ix, s, cx))
            .collect();
        let p = &self.claude.mcp;
        let theme = cx.theme().clone();
        let loaded = p.list.is_some();
        let empty = rows.is_empty();
        let (loading, checking, installing) = (p.loading, p.checking, p.installing);
        let error = p.error.clone();
        let url = p.install_url.clone().expect("created above");
        let list: AnyElement = if !loaded {
            h_flex()
                .py_3()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .when(loading, |el| {
                    el.child(Spinner::new().small())
                        .child("Loading MCP servers…")
                })
                .into_any_element()
        } else if empty {
            div()
                .py_3()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("No user-scope MCP servers yet.")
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
        let actions = h_flex()
            .gap_1()
            .child(
                Button::new("mcp-health")
                    .ghost()
                    .small()
                    .icon(Lucide::Activity)
                    .label("Check health")
                    .loading(checking)
                    .disabled(loading)
                    .tooltip("Runs claude mcp list (connects to every server)")
                    .on_click(cx.listener(|this, _, _, cx| this.load_mcp(true, cx))),
            )
            .child(
                Button::new("mcp-add")
                    .outline()
                    .small()
                    .icon(IconName::Plus)
                    .label("Add server")
                    .disabled(self.claude.mcp.form.is_some())
                    .on_click(cx.listener(|this, _, window, cx| this.open_mcp_form(window, cx))),
            )
            .into_any_element();
        let install = v_flex()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child("Install from GitHub"),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&url).small()))
                    .child(
                        Button::new("mcp-install")
                            .outline()
                            .small()
                            .icon(Lucide::Download)
                            .label("Install with Claude")
                            .loading(installing)
                            .disabled(installing)
                            .on_click(cx.listener(|this, _, _, cx| this.install_mcp(cx))),
                    ),
            )
            .child(div().text_xs().text_color(theme.muted_foreground).child(
                "Claude reads the repository, installs the server and registers it, asking \
                         before each step and for any API keys it needs, in a terminal below.",
            ));
        Self::claude_section(
            "MCP servers",
            "Claude's user-scope servers (~/.claude.json), available in every project on this host.",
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
                .children(form)
                .child(list)
                .child(install)
                .children(tool),
            cx,
        )
    }
}
