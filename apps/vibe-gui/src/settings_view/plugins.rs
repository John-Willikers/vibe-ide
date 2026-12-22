//! Settings → Plugins: the plugins installed on the server
//! (`ListPlugins`), installed from a git URL or a server folder
//! (`InstallPlugin`), updated from where they came from (`UpdatePlugin`),
//! removed with a confirmation (`RemovePlugin`); load errors inline. Below,
//! every project with a switch per plugin (`SetProjectPlugins`: writes the
//! project's `.vibe/plugins.toml`, a change to commit, and, the first time
//! a plugin with Run targets is enabled, its `.vibe/run.toml`: a notice
//! says so), and a hint when a plugin's `[detect]` matches a project that
//! doesn't enable it yet.
//!
//! Every client hears about changes (`PluginsChanged`), so two windows on
//! one server stay in step. Follows [`super::claude_mcp`].

use gpui::prelude::*;
use gpui::{AnyElement, Context, Entity, FontWeight, SharedString, Window, div, px};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    spinner::Spinner,
    switch::Switch,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{ClientMsg, PluginInfo, PluginList, ProjectPlugins, ServerMsg, WroteRunProfile};

use super::SettingsView;
use crate::backend::error_text;
use crate::logic::plugins as logic;

#[derive(Default)]
pub struct PluginsPane {
    list: Option<PluginList>,
    loading: bool,
    /// A request in flight: "install", or the plugin / project it's about.
    busy: Option<String>,
    error: Option<SharedString>,
    source: Option<Entity<InputState>>,
    /// An install went through: empty the source field on the next render.
    clear_source: bool,
    confirm_remove: Option<String>,
    /// The last `SetProjectPlugins` also wrote the project's
    /// `.vibe/run.toml`.
    wrote_run_profile: Option<WroteRunProfile>,
    /// What the last `SetProjectPlugins` did about committing: the project
    /// and its notice, `true` when it committed.
    commit_notice: Option<(String, String, bool)>,
}

impl PluginsPane {
    pub fn reset(&mut self) {
        self.list = None;
        self.loading = false;
        self.busy = None;
        self.error = None;
        self.confirm_remove = None;
        self.wrote_run_profile = None;
        self.commit_notice = None;
    }
}

impl SettingsView {
    /// Pushed by the daemon after any client's change.
    pub fn on_plugins_changed(&mut self, list: PluginList, cx: &mut Context<Self>) {
        self.plugins.list = Some(list);
        cx.notify();
    }

    /// Send a plugin request; all of them reply `Plugins`. `busy`: what
    /// it's about, for the spinners.
    fn plugins_request(&mut self, msg: ClientMsg, busy: Option<String>, cx: &mut Context<Self>) {
        let Some(b) = self.agents.backend.clone() else {
            self.plugins.error = Some("Not connected to vibed.".into());
            cx.notify();
            return;
        };
        let installing = matches!(msg, ClientMsg::InstallPlugin { .. });
        let removing = matches!(msg, ClientMsg::RemovePlugin { .. });
        let setting = match &msg {
            ClientMsg::SetProjectPlugins { project_id, .. } => Some(project_id.clone()),
            _ => None,
        };
        self.plugins.busy = busy;
        let fut = b.request(msg);
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                let p = &mut this.plugins;
                p.loading = false;
                p.busy = None;
                match reply {
                    Ok(ServerMsg::Plugins(mut list)) => {
                        p.error = None;
                        if let Some(project_id) = setting {
                            p.wrote_run_profile = list.wrote_run_profile.take();
                            p.commit_notice = if let Some(c) = list.committed.take() {
                                Some((c.project_id.clone(), logic::committed_text(&c), true))
                            } else {
                                list.not_committed.take().map(|why| {
                                    let run_toml = p.wrote_run_profile.is_some();
                                    let text = logic::not_committed_text(&why, run_toml);
                                    (project_id, text, false)
                                })
                            };
                        }
                        p.list = Some(*list);
                        if removing {
                            p.confirm_remove = None;
                        }
                        if installing {
                            p.clear_source = true;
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

    fn load_plugins(&mut self, cx: &mut Context<Self>) {
        self.plugins.loading = true;
        self.plugins_request(ClientMsg::ListPlugins, None, cx);
    }

    fn install_plugin(&mut self, cx: &mut Context<Self>) {
        let Some(input) = &self.plugins.source else {
            return;
        };
        let source = input.read(cx).value().trim().to_string();
        if !logic::source_ok(&source) {
            self.plugins.error = Some(
                "Paste a git URL (optionally #ref or #ref:folder) or a folder path on the server."
                    .into(),
            );
            cx.notify();
            return;
        }
        self.plugins_request(
            ClientMsg::InstallPlugin { source },
            Some("install".into()),
            cx,
        );
    }

    fn set_project_plugin(
        &mut self,
        project: &ProjectPlugins,
        name: &str,
        on: bool,
        cx: &mut Context<Self>,
    ) {
        let enabled = logic::toggled(&project.enabled, name, on);
        self.plugins_request(
            ClientMsg::SetProjectPlugins {
                project_id: project.project_id.clone(),
                enabled,
            },
            Some(project.project_id.clone()),
            cx,
        );
    }

    fn render_plugin_row(&self, ix: usize, p: &PluginInfo, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let pane = &self.plugins;
        let confirming = pane.confirm_remove.as_deref() == Some(p.name.as_str());
        let busy_here = pane.busy.as_deref() == Some(p.name.as_str());
        let any_busy = pane.busy.is_some();
        let contents = logic::contents(p);
        let (name_up, name_ask, name_yes) = (p.name.clone(), p.name.clone(), p.name.clone());
        let can_update = p.source.is_some();
        let dot = if p.error.is_some() {
            theme.danger
        } else {
            theme.success
        };
        h_flex()
            .px_3()
            .py_2p5()
            .gap_3()
            .items_start()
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
                                    .child(p.name.clone()),
                            )
                            .when(!p.version.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(p.version.clone()),
                                )
                            }),
                    )
                    .when(!p.description.is_empty(), |el| {
                        el.child(div().text_xs().child(p.description.clone()))
                    })
                    .when(!contents.is_empty(), |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(contents),
                        )
                    })
                    .child(
                        div()
                            .text_xs()
                            .font_family(crate::workspace::mono())
                            .text_color(theme.muted_foreground.opacity(0.9))
                            .truncate()
                            .child(logic::source_label(p)),
                    )
                    .when_some(p.error.clone(), |el, e| {
                        el.child(
                            h_flex()
                                .gap_1p5()
                                .items_start()
                                .text_xs()
                                .text_color(theme.danger)
                                .child(Icon::new(IconName::TriangleAlert).xsmall())
                                .child(div().flex_1().min_w_0().child(e)),
                        )
                    }),
            )
            .child(if confirming {
                h_flex()
                    .flex_shrink_0()
                    .gap_1()
                    .child(div().text_xs().child("Remove from the server?"))
                    .child(
                        Button::new(("plugin-remove-no", ix))
                            .ghost()
                            .xsmall()
                            .label("Keep")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.plugins.confirm_remove = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(("plugin-remove-yes", ix))
                            .danger()
                            .xsmall()
                            .label("Remove")
                            .loading(busy_here)
                            .disabled(any_busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.plugins_request(
                                    ClientMsg::RemovePlugin {
                                        name: name_yes.clone(),
                                    },
                                    Some(name_yes.clone()),
                                    cx,
                                )
                            })),
                    )
                    .into_any_element()
            } else {
                h_flex()
                    .flex_shrink_0()
                    .gap_1()
                    .child(
                        Button::new(("plugin-update", ix))
                            .ghost()
                            .xsmall()
                            .icon(Lucide::RefreshCw)
                            .label("Update")
                            .loading(busy_here)
                            .disabled(any_busy || !can_update)
                            .tooltip(if can_update {
                                "Fetch it again from its source"
                            } else {
                                "Copied in by hand: no source to update from"
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.plugins_request(
                                    ClientMsg::UpdatePlugin {
                                        name: name_up.clone(),
                                    },
                                    Some(name_up.clone()),
                                    cx,
                                )
                            })),
                    )
                    .child(
                        Button::new(("plugin-remove", ix))
                            .ghost()
                            .xsmall()
                            .icon(Lucide::Trash)
                            .tooltip("Remove this plugin")
                            .disabled(any_busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.plugins.confirm_remove = Some(name_ask.clone());
                                cx.notify();
                            })),
                    )
                    .into_any_element()
            })
            .into_any_element()
    }

    fn render_project_plugins(
        &self,
        ix: usize,
        project: &ProjectPlugins,
        installed: &[PluginInfo],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let busy = self.plugins.busy.as_deref() == Some(project.project_id.as_str());
        // A .vibe/plugins.toml that doesn't read is left for the user to fix.
        let any_busy = self.plugins.busy.is_some() || project.error.is_some();
        let mut toggles = v_flex().gap_1();
        for (pix, p) in installed.iter().filter(|p| p.error.is_none()).enumerate() {
            let on = project.enabled.contains(&p.name);
            let (proj, name) = (project.clone(), p.name.clone());
            toggles = toggles.child(
                h_flex()
                    .gap_2()
                    .child(
                        Switch::new(SharedString::from(format!(
                            "plugin-on-{}-{}",
                            project.project_id, p.name
                        )))
                        .small()
                        .checked(on)
                        .disabled(any_busy)
                        .on_click(cx.listener(
                            move |this, checked: &bool, _, cx| {
                                this.set_project_plugin(&proj, &name, *checked, cx);
                            },
                        )),
                    )
                    .child(div().text_sm().child(p.name.clone()))
                    .when(pix == 0 && busy, |el| el.child(Spinner::new().xsmall())),
            );
        }
        // Enabled but not installed: shown so they can be turned off.
        for (mix, name) in logic::missing(project, installed).into_iter().enumerate() {
            let (proj, name_off) = (project.clone(), name.to_string());
            toggles = toggles.child(
                h_flex()
                    .gap_2()
                    .child(
                        Switch::new(SharedString::from(format!(
                            "plugin-missing-{}-{mix}",
                            project.project_id
                        )))
                        .small()
                        .checked(true)
                        .disabled(any_busy)
                        .on_click(cx.listener(
                            move |this, _: &bool, _, cx| {
                                this.set_project_plugin(&proj, &name_off, false, cx);
                            },
                        )),
                    )
                    .child(div().text_sm().child(name.to_string()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.warning)
                            .child("not installed on this server"),
                    ),
            );
        }
        let mut hints = v_flex().gap_1();
        for (hix, name) in project.suggested.iter().enumerate() {
            let (proj, name_on) = (project.clone(), name.clone());
            hints = hints.child(
                h_flex()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(theme.primary.opacity(0.08))
                    .child(
                        Icon::new(Lucide::Lightbulb)
                            .xsmall()
                            .text_color(theme.primary),
                    )
                    .child(div().flex_1().text_xs().child(logic::suggestion_text(name)))
                    .child(
                        Button::new(SharedString::from(format!(
                            "plugin-hint-{}-{hix}",
                            project.project_id
                        )))
                        .primary()
                        .xsmall()
                        .label("Enable")
                        .disabled(any_busy)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_project_plugin(&proj, &name_on, true, cx);
                        })),
                    ),
            );
        }
        let wrote = self
            .plugins
            .wrote_run_profile
            .as_ref()
            .filter(|w| w.project_id == project.project_id)
            .map(logic::wrote_run_profile_text);
        let commit_notice = self
            .plugins
            .commit_notice
            .as_ref()
            .filter(|(id, ..)| *id == project.project_id)
            .map(|(_, text, ok)| (text.clone(), *ok));
        let nothing = installed.iter().all(|p| p.error.is_some())
            && logic::missing(project, installed).is_empty();
        v_flex()
            .px_3()
            .py_2p5()
            .gap_1p5()
            .when(ix > 0, |el| el.border_t_1().border_color(theme.border))
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(project.name.clone()),
            )
            .when_some(project.error.clone(), |el, e| {
                el.child(div().text_xs().text_color(theme.danger).child(format!(
                    "{e} Fix or delete the file to change plugins here."
                )))
            })
            .when(!project.suggested.is_empty(), |el| el.child(hints))
            .when_some(wrote, |el, text| {
                el.child(
                    h_flex()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(theme.success.opacity(0.08))
                        .child(
                            Icon::new(Lucide::FileCheck)
                                .xsmall()
                                .text_color(theme.success),
                        )
                        .child(div().flex_1().text_xs().child(text))
                        .child(
                            Button::new(SharedString::from(format!(
                                "plugin-wrote-run-{}",
                                project.project_id
                            )))
                            .ghost()
                            .xsmall()
                            .icon(Lucide::X)
                            .tooltip("Dismiss")
                            .on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.plugins.wrote_run_profile = None;
                                    cx.notify();
                                },
                            )),
                        ),
                )
            })
            .when_some(commit_notice, |el, (text, ok)| {
                let (icon, color) = if ok {
                    (Lucide::GitBranch, theme.success)
                } else {
                    (Lucide::TriangleAlert, theme.warning)
                };
                el.child(
                    h_flex()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(color.opacity(0.08))
                        .child(Icon::new(icon).xsmall().text_color(color))
                        .child(div().flex_1().text_xs().child(text))
                        .child(
                            Button::new(SharedString::from(format!(
                                "plugin-commit-{}",
                                project.project_id
                            )))
                            .ghost()
                            .xsmall()
                            .icon(Lucide::X)
                            .tooltip("Dismiss")
                            .on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.plugins.commit_notice = None;
                                    cx.notify();
                                },
                            )),
                        ),
                )
            })
            .children(project.drift.iter().map(|d| {
                h_flex()
                    .gap_2()
                    .child(
                        Icon::new(Lucide::TriangleAlert)
                            .xsmall()
                            .text_color(theme.warning),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(theme.warning)
                            .child(format!("{d}. Turn it off and on to re-pin it.")),
                    )
            }))
            .when(nothing, |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Install a plugin above to enable it here."),
                )
            })
            .when(!nothing, |el| el.child(toggles))
            .into_any_element()
    }

    pub(super) fn render_plugins(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.agents.backend.is_none() {
            let theme = cx.theme();
            return div()
                .py_3()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Connect to a host to manage its plugins.")
                .into_any_element();
        }
        let p = &self.plugins;
        if p.list.is_none() && !p.loading && p.error.is_none() {
            self.load_plugins(cx);
        }
        if self.plugins.source.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx).placeholder(
                    "https://github.com/owner/repo#main:plugins/name, or a folder on the server",
                )
            });
            self._subs
                .push(cx.subscribe(&input, |this, _, ev: &InputEvent, cx| {
                    if let InputEvent::PressEnter { .. } = ev {
                        this.install_plugin(cx);
                    }
                }));
            self.plugins.source = Some(input);
        }
        if std::mem::take(&mut self.plugins.clear_source)
            && let Some(input) = self.plugins.source.clone()
        {
            input.update(cx, |i, cx| i.set_value("", window, cx));
        }
        let installed: Vec<PluginInfo> = self
            .plugins
            .list
            .as_ref()
            .map(|l| l.plugins.clone())
            .unwrap_or_default();
        let projects: Vec<ProjectPlugins> = self
            .plugins
            .list
            .as_ref()
            .map(|l| l.projects.clone())
            .unwrap_or_default();
        let rows: Vec<AnyElement> = installed
            .iter()
            .enumerate()
            .map(|(ix, p)| self.render_plugin_row(ix, p, cx))
            .collect();
        let project_rows: Vec<AnyElement> = projects
            .iter()
            .enumerate()
            .map(|(ix, pr)| self.render_project_plugins(ix, pr, &installed, cx))
            .collect();
        let theme = cx.theme().clone();
        let p = &self.plugins;
        let loaded = p.list.is_some();
        let loading = p.loading;
        let installing = p.busy.as_deref() == Some("install");
        let any_busy = p.busy.is_some();
        let error = p.error.clone();
        let dir = p
            .list
            .as_ref()
            .map(|l| l.plugins_dir.clone())
            .unwrap_or_default();
        let source = p.source.clone().expect("created above");
        let framed = |rows: Vec<AnyElement>| {
            v_flex()
                .rounded_lg()
                .border_1()
                .border_color(theme.border)
                .overflow_hidden()
                .children(rows)
                .into_any_element()
        };
        let muted = |t: &'static str| {
            div()
                .py_3()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(t)
                .into_any_element()
        };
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
            muted("No plugins installed on this server yet.")
        } else {
            framed(rows)
        };
        let projects_list: AnyElement = if !loaded {
            div().into_any_element()
        } else if project_rows.is_empty() {
            muted("No projects on this server yet.")
        } else {
            framed(project_rows)
        };
        let install = v_flex()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child("Install"),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&source).small()))
                    .child(
                        Button::new("plugin-install")
                            .outline()
                            .small()
                            .icon(Lucide::Download)
                            .label("Install")
                            .loading(installing)
                            .disabled(any_busy)
                            .on_click(cx.listener(|this, _, _, cx| this.install_plugin(cx))),
                    ),
            )
            .child(div().text_xs().text_color(theme.muted_foreground).child(
                "A git URL (add #branch, #tag or #commit, and :folder for a plugin inside the \
                 repository), a GitHub …/tree/<branch>/<folder> link, or a folder on the server. \
                 It is checked before it replaces anything.",
            ));
        let refresh = Button::new("plugins-refresh")
            .ghost()
            .small()
            .icon(Lucide::RefreshCw)
            .tooltip("Reload")
            .disabled(loading)
            .on_click(cx.listener(|this, _, _, cx| {
                this.plugins.error = None;
                this.load_plugins(cx);
            }))
            .into_any_element();
        v_flex()
            .when_some(error, |el, e| {
                el.child(
                    h_flex()
                        .mt_2()
                        .gap_1p5()
                        .items_start()
                        .text_sm()
                        .text_color(theme.danger)
                        .child(Icon::new(IconName::TriangleAlert).small())
                        .child(div().flex_1().min_w_0().child(e)),
                )
            })
            .child(Self::claude_section(
                "Installed",
                if dir.is_empty() {
                    "Plugins installed on this server, for every project.".to_string()
                } else {
                    format!("Plugins installed on this server, in {dir}.")
                },
                Some(refresh),
                v_flex().gap_3().child(list).child(install),
                cx,
            ))
            .child(Self::claude_section(
                "Projects",
                "Which plugins each project uses. Saved in the project's .vibe/plugins.toml: \
                 commit it so everyone working on the project gets the same plugins.",
                None,
                projects_list,
                cx,
            ))
            .into_any_element()
    }
}
