//! Settings → Claude → Plugins: Claude Code's installed plugins
//! (`ListClaudePlugins`, from `claude plugin list --json` on the server),
//! each with its version and scope, an enable switch
//! (`SetClaudePluginEnabled`), Update (`UpdateClaudePlugin`) and Uninstall
//! with a confirmation (`UninstallClaudePlugin`), and its load errors and
//! notes. Only user-scope plugins can be changed here; the others belong to
//! a repository (or an admin) and are shown read-only. A failed change
//! shows Claude's own message.
//!
//! A user-scope plugin with `userConfig` options gets **Configure**, an
//! inline form of its options (`GetClaudePluginConfig`, saved with
//! `SaveClaudePluginConfig`): text, number, folder and file options as
//! inputs, choices as a select, booleans as a switch. Sensitive values
//! are write-only: the input starts blank and a blank one keeps the
//! stored secret. Options are loaded for every such plugin after the
//! list, so a required option with no value shows a chip on its row.
//!
//! Marketplaces, Browse and installing are in [`super::claude_marketplaces`].

use std::collections::HashMap;

use gpui::prelude::*;
use gpui::{AnyElement, Context, Entity, FontWeight, SharedString, Window, div, px};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, IndexPath, Selectable, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputState},
    select::{Select, SelectState},
    spinner::Spinner,
    switch::Switch,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{
    ClaudePluginConfig, ClaudePluginInfo, ClaudePluginList, ClaudePluginOption, ClientMsg,
    ServerMsg,
};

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
    /// Each configurable plugin's options, by id, loaded after the list.
    configs: HashMap<String, ClaudePluginConfig>,
    /// Why a plugin's options couldn't be loaded, by id.
    config_errors: HashMap<String, SharedString>,
    /// The plugin whose options form is open; its form once its options
    /// are in.
    open: Option<String>,
    form: Option<ConfigForm>,
}

impl PluginsPane {
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// The options form of one plugin.
struct ConfigForm {
    id: String,
    options: Vec<ClaudePluginOption>,
    /// One per option.
    fields: Vec<Field>,
    saving: bool,
    /// Why an option's value is wrong (ours or Claude's), by key.
    field_errors: HashMap<String, SharedString>,
    /// A refusal that names no option, or "nothing changed".
    note: Option<SharedString>,
}

enum Field {
    Text(Entity<InputState>),
    Choice(Entity<SelectState<Vec<SharedString>>>),
    Bool(bool),
}

impl ConfigForm {
    fn new(cfg: &ClaudePluginConfig, window: &mut Window, cx: &mut Context<SettingsView>) -> Self {
        let fields = cfg
            .options
            .iter()
            .map(|o| {
                if o.kind == "boolean" {
                    return Field::Bool(logic::initial_text(o) == "true");
                }
                if !o.choices.is_empty() {
                    let items: Vec<SharedString> =
                        o.choices.iter().cloned().map(SharedString::from).collect();
                    let at = o.choices.iter().position(|c| *c == o.value);
                    return Field::Choice(
                        cx.new(|cx| SelectState::new(items, at.map(IndexPath::new), window, cx)),
                    );
                }
                let placeholder = if o.sensitive {
                    if o.configured {
                        "set — leave blank to keep".to_string()
                    } else {
                        "secret (hidden)".to_string()
                    }
                } else if !o.default.is_empty() {
                    format!("default: {}", o.default)
                } else if matches!(o.kind.as_str(), "directory" | "file") {
                    format!("path of a {} on the server", o.kind)
                } else if o.multiple {
                    "comma-separated".to_string()
                } else {
                    String::new()
                };
                let value = o.value.clone();
                let sensitive = o.sensitive;
                Field::Text(cx.new(|cx| {
                    let mut i = InputState::new(window, cx)
                        .placeholder(placeholder)
                        .masked(sensitive);
                    if !sensitive {
                        i.set_value(value, window, cx);
                    }
                    i
                }))
            })
            .collect();
        Self {
            id: cfg.id.clone(),
            options: cfg.options.clone(),
            fields,
            saving: false,
            field_errors: HashMap::new(),
            note: None,
        }
    }

    /// The form's values, one per option.
    fn texts(&self, cx: &Context<SettingsView>) -> Vec<String> {
        self.fields
            .iter()
            .map(|f| match f {
                Field::Text(i) => i.read(cx).value().to_string(),
                Field::Choice(s) => s
                    .read(cx)
                    .selected_value()
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                Field::Bool(b) => b.to_string(),
            })
            .collect()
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
                        let missing: Vec<String> = list
                            .plugins
                            .iter()
                            .filter(|x| x.has_user_config && logic::plugin_editable(x))
                            .filter(|x| !p.configs.contains_key(&x.id))
                            .map(|x| x.id.clone())
                            .collect();
                        p.list = Some(*list);
                        for id in missing {
                            this.load_claude_plugin_config(id, cx);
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

    /// Send an options request for plugin `id`; both reply
    /// `ClaudePluginConfig`. Only the save's own reply (`is_save`) settles
    /// the form: closed once saved; kept as typed when refused, with
    /// Claude's message next to the option it names. A Get's reply only
    /// refreshes the stored options, even when it lands mid-save.
    fn claude_plugin_config_request(
        &mut self,
        id: String,
        msg: ClientMsg,
        is_save: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(b) = self.agents.backend.clone() else {
            return;
        };
        let fut = b.request(msg);
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                let p = &mut this.claude.plugins;
                // The form that sent this save, if it's still open.
                let form = p
                    .form
                    .as_mut()
                    .filter(|f| is_save && f.saving && f.id == id);
                match reply {
                    Ok(ServerMsg::ClaudePluginConfig(cfg)) => {
                        p.config_errors.remove(&id);
                        match (form, logic::save_outcome(is_save, &cfg)) {
                            (Some(f), Some(logic::SaveOutcome::Refused { option, message })) => {
                                f.saving = false;
                                match option {
                                    Some(k) if f.options.iter().any(|o| o.key == k) => {
                                        f.field_errors.insert(k, message.into());
                                    }
                                    _ => f.note = Some(message.into()),
                                }
                            }
                            (Some(_), Some(logic::SaveOutcome::Saved)) => {
                                p.form = None;
                                p.open = None;
                            }
                            _ => {}
                        }
                        p.configs.insert(id.clone(), *cfg);
                    }
                    other => {
                        let why: SharedString = match other {
                            Ok(other) => format!("unexpected reply: {other:?}").into(),
                            Err(e) => error_text(&e).into(),
                        };
                        match form {
                            Some(f) => {
                                f.saving = false;
                                f.note = Some(why);
                            }
                            None if !is_save => {
                                p.config_errors.insert(id.clone(), why);
                            }
                            None => {}
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn load_claude_plugin_config(&mut self, id: String, cx: &mut Context<Self>) {
        let msg = ClientMsg::GetClaudePluginConfig { id: id.clone() };
        self.claude_plugin_config_request(id, msg, false, cx);
    }

    /// Open or close plugin `id`'s options form.
    fn toggle_claude_plugin_form(&mut self, id: String, cx: &mut Context<Self>) {
        let p = &mut self.claude.plugins;
        if p.open.as_deref() == Some(id.as_str()) {
            p.form = None;
            p.open = None;
            cx.notify();
            return;
        }
        self.open_claude_plugin_form(id, cx);
    }

    /// Open plugin `id`'s options form (right after it was installed from
    /// Browse, for one).
    pub(super) fn open_claude_plugin_form(&mut self, id: String, cx: &mut Context<Self>) {
        let p = &mut self.claude.plugins;
        p.form = None;
        p.open = Some(id.clone());
        // Fresh values each time it opens.
        p.configs.remove(&id);
        p.config_errors.remove(&id);
        self.load_claude_plugin_config(id, cx);
    }

    fn save_claude_plugin_form(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &self.claude.plugins.form else {
            return;
        };
        if form.saving {
            return;
        }
        let texts = form.texts(cx);
        let changes = logic::config_changes(&form.options, &texts);
        let id = form.id.clone();
        let Some(form) = self.claude.plugins.form.as_mut() else {
            return;
        };
        form.field_errors.clear();
        form.note = None;
        match changes {
            Err((key, why)) => {
                form.field_errors.insert(key, why.into());
                cx.notify();
            }
            Ok(values) if values.is_empty() => {
                form.note = Some("Nothing changed.".into());
                cx.notify();
            }
            Ok(values) => {
                form.saving = true;
                let msg = ClientMsg::SaveClaudePluginConfig {
                    id: id.clone(),
                    values,
                };
                self.claude_plugin_config_request(id, msg, true, cx);
            }
        }
    }

    fn render_claude_plugin_form(&self, form: &ConfigForm, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let mut body = v_flex().gap_2p5();
        for (i, (o, field)) in form.options.iter().zip(&form.fields).enumerate() {
            let label =
                h_flex()
                    .gap_1p5()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(logic::option_label(o).to_string()),
                    )
                    .when(o.required, |el| {
                        el.child(div().text_xs().text_color(theme.danger).child("required"))
                    })
                    .when(o.sensitive, |el| {
                        el.child(div().text_xs().text_color(theme.muted_foreground).child(
                            if o.configured {
                                "secret, set"
                            } else {
                                "secret"
                            },
                        ))
                    })
                    .when(
                        o.kind == "number" && (o.min.is_some() || o.max.is_some()),
                        |el| {
                            el.child(div().text_xs().text_color(theme.muted_foreground).child(
                                format!(
                                    "{} – {}",
                                    o.min.as_deref().unwrap_or("…"),
                                    o.max.as_deref().unwrap_or("…")
                                ),
                            ))
                        },
                    );
            let input: AnyElement = match field {
                Field::Text(state) => Input::new(state)
                    .small()
                    .when(o.sensitive, |i| i.mask_toggle())
                    .disabled(form.saving)
                    .into_any_element(),
                Field::Choice(state) => Select::new(state)
                    .small()
                    .w(px(280.))
                    .cleanable(!o.required)
                    .placeholder(if o.default.is_empty() {
                        "not set".to_string()
                    } else {
                        format!("default: {}", o.default)
                    })
                    .disabled(form.saving)
                    .into_any_element(),
                Field::Bool(on) => Switch::new(("claude-plugin-option", i))
                    .checked(*on)
                    .disabled(form.saving)
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        if let Some(f) = this.claude.plugins.form.as_mut()
                            && let Some(Field::Bool(b)) = f.fields.get_mut(i)
                        {
                            *b = *checked;
                        }
                        cx.notify();
                    }))
                    .into_any_element(),
            };
            let mut item = v_flex().gap_1().child(label);
            if !o.description.is_empty() {
                item = item.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(o.description.clone()),
                );
            }
            item = item.child(input);
            if let Some(e) = form.field_errors.get(&o.key) {
                item = item.child(
                    h_flex()
                        .gap_1p5()
                        .text_xs()
                        .text_color(theme.danger)
                        .child(Icon::new(IconName::TriangleAlert).xsmall())
                        .child(e.clone()),
                );
            }
            body = body.child(item);
        }
        if form.options.is_empty() {
            body = body.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("This plugin has no options."),
            );
        }
        let saving = form.saving;
        body.child(
            h_flex()
                .gap_2()
                .when_some(form.note.clone(), |el, n| {
                    el.child(div().flex_1().text_xs().text_color(theme.warning).child(n))
                })
                .when(form.note.is_none(), |el| el.child(div().flex_1()))
                .child(
                    Button::new("claude-plugin-config-cancel")
                        .ghost()
                        .xsmall()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.claude.plugins.form = None;
                            this.claude.plugins.open = None;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("claude-plugin-config-save")
                        .primary()
                        .xsmall()
                        .label("Save")
                        .loading(saving)
                        .disabled(saving || form.options.is_empty())
                        .tooltip("Runs claude plugin configure")
                        .on_click(cx.listener(|this, _, _, cx| this.save_claude_plugin_form(cx))),
                ),
        )
        .into_any_element()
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
        let configurable = editable && p.has_user_config;
        let open = pane.open.as_deref() == Some(p.id.as_str());
        let unset: Vec<String> = pane
            .configs
            .get(&p.id)
            .map(|c| {
                logic::unset_required(&c.options)
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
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
                }))
                .when(configurable && !unset.is_empty(), |el| {
                    el.child(
                        h_flex()
                            .id(("claude-plugin-unset", ix))
                            .gap_1()
                            .px_1p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(theme.warning)
                            .text_xs()
                            .text_color(theme.warning)
                            .child(Icon::new(IconName::TriangleAlert).xsmall())
                            .child(if unset.len() == 1 {
                                "1 required option unset".to_string()
                            } else {
                                format!("{} required options unset", unset.len())
                            })
                            .tooltip({
                                let names = unset.join(", ");
                                move |window, cx| {
                                    gpui_component::tooltip::Tooltip::new(format!(
                                        "Not set: {names}"
                                    ))
                                    .build(window, cx)
                                }
                            }),
                    )
                }),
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
        // Just installed from Browse, with userConfig options to set (its
        // options form opened by itself).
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
            let id_config = p.id.clone();
            h_flex()
                .flex_shrink_0()
                .gap_1()
                .when(busy, |el| el.child(Spinner::new().small()))
                .when(configurable, |el| {
                    el.child(
                        Button::new(("claude-plugin-configure", ix))
                            .ghost()
                            .xsmall()
                            .icon(Lucide::Settings)
                            .label("Configure")
                            .selected(open)
                            .tooltip("Edit this plugin's options")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_claude_plugin_form(id_config.clone(), cx);
                            })),
                    )
                })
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
        let row = h_flex().gap_3().items_start().child(info).child(controls);
        let expanded: Option<AnyElement> = open.then(|| {
            if let Some(f) = pane.form.as_ref().filter(|f| f.id == p.id) {
                self.render_claude_plugin_form(f, cx)
            } else if let Some(e) = pane.config_errors.get(&p.id) {
                h_flex()
                    .gap_1p5()
                    .text_xs()
                    .text_color(theme.danger)
                    .child(Icon::new(IconName::TriangleAlert).xsmall())
                    .child(e.clone())
                    .into_any_element()
            } else {
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(Spinner::new().small())
                    .child("Loading options…")
                    .into_any_element()
            }
        });
        v_flex()
            .px_3()
            .py_2p5()
            .gap_2p5()
            .when(ix > 0, |el| el.border_t_1().border_color(theme.border))
            .child(row)
            .when_some(expanded, |el, form| {
                el.child(
                    div()
                        .p_3()
                        .rounded_md()
                        .bg(theme.muted.opacity(0.4))
                        .child(form),
                )
            })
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
        // Build the open form once its options are in (it needs the window).
        let p = &self.claude.plugins;
        if let Some(id) = &p.open
            && p.form.is_none()
            && let Some(cfg) = p.configs.get(id).cloned()
        {
            self.claude.plugins.form = Some(ConfigForm::new(&cfg, window, cx));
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
                let p = &mut this.claude.plugins;
                p.error = None;
                p.configs.clear();
                p.config_errors.clear();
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
