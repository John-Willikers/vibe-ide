//! Settings → Agents: the daemon's agents (built-ins, presets and
//! `config.toml` ones) with whether they can run on this host, the default
//! marked; add / edit (`SaveAgent`), delete or reset (`DeleteAgent`) and
//! make default (`SetDefaultAgent`). Changes apply to new sessions.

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
use vibe_proto::{AgentConfig, AgentInfo, AgentProtocol, ClientMsg, ServerMsg};

use super::SettingsView;
use crate::backend::{Backend, error_text};
use crate::logic::agents::{install_hint, join_args, protocol_label, split_args, valid_agent_name};

/// The add / edit form.
pub struct AgentEditor {
    /// The agent being edited (`None`: a new one).
    editing: Option<String>,
    /// Fields the form doesn't show, kept as they were.
    base: AgentConfig,
    protocol: AgentProtocol,
    name: Entity<InputState>,
    command: Entity<InputState>,
    args: Entity<InputState>,
    acp_args: Entity<InputState>,
}

#[derive(Default)]
pub struct AgentsPane {
    pub(super) backend: Option<Backend>,
    list: Option<Vec<AgentInfo>>,
    default_agent: String,
    loading: bool,
    busy: bool,
    error: Option<SharedString>,
    editor: Option<AgentEditor>,
}

impl AgentsPane {
    pub fn new(backend: Option<Backend>) -> Self {
        Self {
            backend,
            ..Default::default()
        }
    }
}

impl SettingsView {
    /// New connection (or none): reload the list when shown.
    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        if let Some(b) = &backend {
            self.welcome = Some(b.welcome().clone());
        }
        self.agents.backend = backend;
        self.reset_claude();
        self.plugins.reset();
        self.agents.list = None;
        self.agents.busy = false;
        self.agents.loading = false;
        if self.section == super::Section::Agents {
            self.load_agents(cx);
        }
        cx.notify();
    }

    pub(super) fn load_agents(&mut self, cx: &mut Context<Self>) {
        if self.agents.loading {
            return;
        }
        self.agents.loading = true;
        self.agent_request(ClientMsg::ListAgents, cx);
    }

    /// Send an agent request; every one replies with the new list.
    fn agent_request(&mut self, msg: ClientMsg, cx: &mut Context<Self>) {
        let Some(b) = &self.agents.backend else {
            self.agents.loading = false;
            self.agents.error = Some("Not connected to vibed.".into());
            cx.notify();
            return;
        };
        let editing = !matches!(msg, ClientMsg::ListAgents);
        if editing {
            self.agents.busy = true;
        }
        let fut = b.request(msg);
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                let p = &mut this.agents;
                p.loading = false;
                p.busy = false;
                match reply {
                    Ok(ServerMsg::Agents {
                        agents,
                        default_agent,
                    }) => {
                        p.list = Some(agents);
                        p.default_agent = default_agent;
                        p.error = None;
                        if editing {
                            p.editor = None;
                        }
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

    fn open_agent_editor(
        &mut self,
        agent: Option<&AgentInfo>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let base = agent.map(|a| a.config.clone()).unwrap_or(AgentConfig {
            name: String::new(),
            command: String::new(),
            protocol: AgentProtocol::Acp,
            args: Vec::new(),
            resume_args: Vec::new(),
            acp_args: Vec::new(),
            claude_hooks: false,
            session_prompt: false,
        });
        let mut field = |value: String, placeholder: &'static str| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(value)
            })
        };
        let editor = AgentEditor {
            editing: agent.map(|a| a.name.clone()),
            protocol: base.protocol,
            name: field(base.name.clone(), "e.g. gemini"),
            command: field(
                base.command.clone(),
                "executable, e.g. gemini or /usr/local/bin/gemini",
            ),
            args: field(join_args(&base.args), "arguments, e.g. --yolo"),
            acp_args: field(
                join_args(&base.acp_args),
                "ACP server arguments, e.g. --experimental-acp",
            ),
            base,
        };
        editor.name.update(cx, |i, cx| i.focus(window, cx));
        self.agents.editor = Some(editor);
        self.agents.error = None;
        cx.notify();
    }

    fn save_agent(&mut self, cx: &mut Context<Self>) {
        let Some(ed) = &self.agents.editor else {
            return;
        };
        let text = |e: &Entity<InputState>| e.read(cx).value().trim().to_string();
        let name = text(&ed.name);
        let command = text(&ed.command);
        let check = || -> Result<AgentConfig, String> {
            if !valid_agent_name(&name) {
                return Err("Name: letters, digits, - and _ only.".into());
            }
            if command.is_empty() {
                return Err("Command: which program to run.".into());
            }
            let args = split_args(&text(&ed.args)).map_err(|e| format!("Arguments: {e}"))?;
            let acp_args =
                split_args(&text(&ed.acp_args)).map_err(|e| format!("ACP arguments: {e}"))?;
            Ok(AgentConfig {
                name: name.clone(),
                command: command.clone(),
                protocol: ed.protocol,
                args,
                acp_args,
                ..ed.base.clone()
            })
        };
        match check() {
            Ok(spec) => self.agent_request(ClientMsg::SaveAgent { spec }, cx),
            Err(e) => {
                self.agents.error = Some(e.into());
                cx.notify();
            }
        }
    }

    fn render_agent_editor(&self, ed: &AgentEditor, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let label = |t: &'static str| {
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(t)
        };
        let mut protocols = h_flex().gap_1();
        for (p, ix) in [
            (AgentProtocol::Acp, 0usize),
            (AgentProtocol::Pty, 1),
            (AgentProtocol::Claude, 2),
        ] {
            protocols = protocols.child(
                Button::new(("agent-protocol", ix))
                    .small()
                    .when(ed.protocol == p, |b| b.primary())
                    .when(ed.protocol != p, |b| b.outline())
                    .label(protocol_label(p))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(ed) = &mut this.agents.editor {
                            ed.protocol = p;
                            cx.notify();
                        }
                    })),
            );
        }
        let busy = self.agents.busy;
        v_flex()
            .mt_3()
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
                    .child(match &ed.editing {
                        Some(n) => format!("Edit {n}"),
                        None => "Add an agent".to_string(),
                    }),
            )
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        v_flex()
                            .w(px(180.))
                            .gap_1()
                            .child(label("Name"))
                            .child(Input::new(&ed.name).small().disabled(ed.editing.is_some())),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .gap_1()
                            .child(label("Command"))
                            .child(Input::new(&ed.command).small()),
                    ),
            )
            .child(label("How it runs"))
            .child(protocols)
            .child(label("Arguments"))
            .child(Input::new(&ed.args).small())
            .when(ed.protocol == AgentProtocol::Acp, |el| {
                el.child(label("ACP arguments (blank: the arguments above)"))
                    .child(Input::new(&ed.acp_args).small())
            })
            .child(
                h_flex()
                    .pt_1()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("agent-cancel")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.agents.editor = None;
                                this.agents.error = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("agent-save")
                            .primary()
                            .small()
                            .label("Save")
                            .loading(busy)
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.save_agent(cx))),
                    ),
            )
            .into_any_element()
    }

    fn render_agent_row(&self, ix: usize, a: &AgentInfo, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let is_default = a.name == self.agents.default_agent;
        let busy = self.agents.busy;
        let (dot, status) = if a.available {
            (theme.success, "available".to_string())
        } else {
            (
                theme.danger,
                a.reason.clone().unwrap_or_else(|| "not available".into()),
            )
        };
        let hint = (!a.available)
            .then(|| install_hint(&a.name, &a.command))
            .flatten();
        let info = a.clone();
        let name = a.name.clone();
        let name_del = a.name.clone();
        // Claude Code has a page of its own (permissions, model, memory, MCP).
        let configurable = a.protocol == AgentProtocol::Claude && a.builtin;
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
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(a.name.clone()),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(theme.border)
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(protocol_label(a.protocol)),
                            )
                            .when(is_default, |el| {
                                el.child(
                                    div()
                                        .px_1p5()
                                        .rounded_sm()
                                        .bg(theme.primary.opacity(0.15))
                                        .text_xs()
                                        .text_color(theme.primary)
                                        .child("default"),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .text_xs()
                            .child(div().size(px(7.)).rounded_full().bg(dot))
                            .child(div().text_color(theme.muted_foreground).child(status))
                            .child(
                                div()
                                    .font_family(crate::workspace::mono())
                                    .text_color(theme.muted_foreground.opacity(0.8))
                                    .truncate()
                                    .child(
                                        std::iter::once(a.command.clone())
                                            .chain(a.config.args.iter().cloned())
                                            .collect::<Vec<_>>()
                                            .join(" "),
                                    ),
                            ),
                    )
                    .when_some(hint, |el, h| {
                        el.child(
                            h_flex()
                                .gap_1p5()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Install:")
                                .child(div().font_family(crate::workspace::mono()).child(h)),
                        )
                    }),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_1()
                    .when(configurable, |el| {
                        el.child(
                            Button::new(("agent-configure", ix))
                                .outline()
                                .xsmall()
                                .icon(Lucide::Settings2)
                                .label("Configure")
                                .tooltip("Permissions, model, memory and MCP servers")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show(super::Section::Claude, cx)
                                })),
                        )
                    })
                    .when(!is_default, |el| {
                        el.child(
                            Button::new(("agent-default", ix))
                                .ghost()
                                .xsmall()
                                .label("Make default")
                                .disabled(busy || !a.available)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.agent_request(
                                        ClientMsg::SetDefaultAgent { name: name.clone() },
                                        cx,
                                    )
                                })),
                        )
                    })
                    .child(
                        Button::new(("agent-edit", ix))
                            .ghost()
                            .xsmall()
                            .icon(Lucide::Pencil)
                            .tooltip("Edit")
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_agent_editor(Some(&info), window, cx)
                            })),
                    )
                    .child(
                        Button::new(("agent-delete", ix))
                            .ghost()
                            .xsmall()
                            .icon(if a.builtin {
                                Lucide::RotateCcw
                            } else {
                                Lucide::Trash
                            })
                            .tooltip(if a.builtin {
                                "Reset to its built-in settings"
                            } else {
                                "Delete this agent"
                            })
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.agent_request(
                                    ClientMsg::DeleteAgent {
                                        name: name_del.clone(),
                                    },
                                    cx,
                                )
                            })),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn render_agents(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.agents.list.is_none() && !self.agents.loading && self.agents.backend.is_some() {
            self.load_agents(cx);
        }
        let connected = self.agents.backend.is_some();
        let list = self.agents.list.clone();
        let editor = self
            .agents
            .editor
            .as_ref()
            .map(|ed| self.render_agent_editor(ed, cx));
        let rows: Vec<AnyElement> = list
            .iter()
            .flatten()
            .enumerate()
            .map(|(ix, a)| self.render_agent_row(ix, a, cx))
            .collect();
        let theme = cx.theme();
        let body: AnyElement = if !connected {
            div()
                .py_3()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Connect to a host to see and edit its agents.")
                .into_any_element()
        } else if list.is_none() {
            h_flex()
                .py_3()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().small())
                .child("Loading agents…")
                .into_any_element()
        } else {
            v_flex()
                .mt_3()
                .rounded_lg()
                .border_1()
                .border_color(theme.border)
                .overflow_hidden()
                .children(rows)
                .into_any_element()
        };
        v_flex()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Stored in the daemon's config.toml on this host; changes apply to new sessions."),
                    )
                    .child(
                        Button::new("agents-refresh")
                            .ghost()
                            .small()
                            .icon(Lucide::RefreshCw)
                            .tooltip("Reload")
                            .disabled(!connected)
                            .on_click(cx.listener(|this, _, _, cx| this.load_agents(cx))),
                    )
                    .child(
                        Button::new("agents-add")
                            .outline()
                            .small()
                            .icon(IconName::Plus)
                            .label("Add agent")
                            .disabled(!connected || self.agents.editor.is_some())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_agent_editor(None, window, cx)
                            })),
                    ),
            )
            .when_some(self.agents.error.clone(), |el, e| {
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
            .children(editor)
            .child(body)
            .into_any_element()
    }
}
