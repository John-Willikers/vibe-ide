//! Settings → Claude, page header: **Export profile…**, **Import
//! profile…** (and **Copy to another host…**, see
//! [`super::claude_copy`]).
//!
//! - Export: the "Global instructions (CLAUDE.md)" and "Include secrets"
//!   boxes (secrets off by default, with a warning when ticked), then
//!   `ExportClaudeProfile` and a save dialog for the
//!   `*.vibe-claude.json` file (`*.secrets.vibe-claude.json` with
//!   secrets, readable by its owner only on unix). The profile only ever
//!   goes into that file.
//! - Import: a file from the open dialog, `PreviewClaudeProfile` on the
//!   host, then the checklist (new and differing items ticked, "already
//!   here" and "won't work here" not, the instructions unticked when the
//!   host has its own, with Append / Replace), inputs for the secrets the
//!   file lacks (pre-filled from a file with secrets), and Apply
//!   (`ApplyClaudeProfile`) with each item's result. A marketplace that
//!   installs a plugin by running a command pauses it: its command is
//!   shown, and "Run it and continue" applies again with its sha256.

use std::collections::BTreeSet;
use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{AnyElement, Context, Entity, FontWeight, SharedString, Window, div, px};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputState},
    radio::Radio,
    spinner::Spinner,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{
    ClaudeInstructionsMode, ClaudeProfile, ClaudeProfileApplied, ClaudeProfileItemRef,
    ClaudeProfileKind, ClaudeProfileOutcome, ClaudeProfilePreview, ClaudeProfileStatus, ClientMsg,
    ServerMsg,
};

use super::SettingsView;
use crate::backend::{Backend, error_text};
use crate::logic::claude_profile::{self as logic, SecretField};

/// Which panel is open under the header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Panel {
    #[default]
    Closed,
    Export,
    Import,
    /// Copy to another host: pick it (see `claude_copy`).
    Copy,
}

/// A profile being imported (from a file, or copied from this host).
pub(super) struct Import {
    pub profile: ClaudeProfile,
    /// Where it comes from: the file name or the host.
    pub source: String,
    /// Where it goes: `None` for the connected host.
    pub backend: Option<Backend>,
    /// That host, for the panel's title.
    pub target: String,
    pub preview: Option<ClaudeProfilePreview>,
    pub ticked: BTreeSet<ClaudeProfileItemRef>,
    pub mode: ClaudeInstructionsMode,
    pub fields: Vec<SecretField>,
    /// One per field, built at the first render.
    pub inputs: Vec<Entity<InputState>>,
    pub applying: bool,
    pub applied: Option<ClaudeProfileApplied>,
    /// The sha256s of the marketplace commands the user accepted.
    pub accepted: Vec<String>,
    pub error: Option<SharedString>,
}

impl Import {
    pub fn new(
        profile: ClaudeProfile,
        source: String,
        backend: Option<Backend>,
        target: String,
    ) -> Self {
        let fields = logic::secret_fields(&profile);
        Self {
            profile,
            source,
            backend,
            target,
            preview: None,
            ticked: BTreeSet::new(),
            mode: ClaudeInstructionsMode::Append,
            fields,
            inputs: Vec::new(),
            applying: false,
            applied: None,
            accepted: Vec::new(),
            error: None,
        }
    }
}

pub struct ProfilePane {
    pub(super) panel: Panel,
    pub(super) include_instructions: bool,
    pub(super) include_secrets: bool,
    pub(super) exporting: bool,
    /// "Saved to …", and what the export couldn't read.
    pub(super) note: Option<SharedString>,
    pub(super) error: Option<SharedString>,
    pub(super) import: Option<Import>,
    /// The import's "or type its path" field.
    pub(super) path: Option<Entity<InputState>>,
}

impl Default for ProfilePane {
    fn default() -> Self {
        Self {
            panel: Panel::Closed,
            include_instructions: true,
            include_secrets: false,
            exporting: false,
            note: None,
            error: None,
            import: None,
            path: None,
        }
    }
}

impl ProfilePane {
    /// A new connection: close the panels.
    pub fn reset(&mut self) {
        *self = Self {
            path: self.path.take(),
            ..Self::default()
        };
    }
}

/// Where the save dialog starts.
fn save_dir() -> PathBuf {
    dirs::download_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Write the profile file; one with secrets is created readable by its
/// owner only (unix), never chmodded after the fact.
fn write_file(path: &std::path::Path, text: &str, secret: bool) -> std::io::Result<()> {
    use std::io::Write;
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if secret {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        open.mode(0o600);
        // An existing file keeps its mode with `mode()`: tighten it first.
        if path.exists() {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(not(unix))]
    let _ = secret;
    open.open(path)?.write_all(text.as_bytes())
}

/// `dir/name`, or `dir/<stem>-2<suffix>`... when that's taken.
fn free_path(dir: &std::path::Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, suffix) = match name.find(".vibe-claude.json") {
        Some(at) => {
            let stem = &name[..at];
            match stem.strip_suffix(".secrets") {
                Some(s) => (s, &name[s.len()..]),
                None => (stem, &name[at..]),
            }
        }
        None => (name, ""),
    };
    (2..)
        .map(|n| dir.join(format!("{stem}-{n}{suffix}")))
        .find(|p| !p.exists())
        .unwrap_or(first)
}

impl SettingsView {
    fn profile(&mut self) -> &mut ProfilePane {
        &mut self.claude.profile
    }

    pub(super) fn open_profile_panel(&mut self, panel: Panel, cx: &mut Context<Self>) {
        let p = self.profile();
        p.panel = if p.panel == panel {
            Panel::Closed
        } else {
            panel
        };
        p.note = None;
        p.error = None;
        // Secrets are on by default between your own hosts only.
        p.include_secrets = panel == Panel::Copy;
        p.import = None;
        let pick = p.panel == Panel::Import;
        cx.notify();
        if pick {
            self.pick_profile_file(cx);
        }
    }

    /// `ExportClaudeProfile`, then the save dialog.
    fn export_profile(&mut self, cx: &mut Context<Self>) {
        let Some(b) = self.agents.backend.clone() else {
            return;
        };
        let p = self.profile();
        if p.exporting {
            return;
        }
        p.exporting = true;
        p.error = None;
        p.note = None;
        let fut = b.request(ClientMsg::ExportClaudeProfile {
            include_secrets: p.include_secrets,
            include_instructions: p.include_instructions,
        });
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                let p = this.profile();
                p.exporting = false;
                match reply {
                    Ok(ServerMsg::ClaudeProfileExported(e)) => {
                        let e = *e;
                        let secret = e.profile.includes_secrets;
                        let name = logic::file_name(&e.profile.name, secret);
                        let text = logic::to_file(&e.profile);
                        let warnings = e.warnings.join("\n");
                        let rx = cx.prompt_for_new_path(&save_dir(), Some(&name));
                        cx.spawn(async move |this, cx| {
                            let path = match rx.await {
                                Ok(Ok(Some(path))) => path,
                                Ok(Ok(None)) | Err(_) => return,
                                // No dialog (a desktop without a file
                                // portal): the Downloads folder.
                                Ok(Err(e)) => {
                                    log::warn!("save dialog: {e:#}");
                                    free_path(&save_dir(), &name)
                                }
                            };
                            let written = write_file(&path, &text, secret);
                            let _ = this.update(cx, |this, cx| {
                                let p = this.profile();
                                match written {
                                    Ok(()) => {
                                        let mut note = format!("Saved to {}", path.display());
                                        if !warnings.is_empty() {
                                            note.push_str("\nNot included:\n");
                                            note.push_str(&warnings);
                                        }
                                        p.note = Some(note.into());
                                    }
                                    Err(e) => {
                                        p.error = Some(format!("{}: {e}", path.display()).into())
                                    }
                                }
                                cx.notify();
                            });
                        })
                        .detach();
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

    /// The open dialog, then the preview of the file picked.
    fn pick_profile_file(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import".into()),
        });
        cx.spawn(async move |this, cx| {
            let path = match rx.await {
                Ok(Ok(Some(mut paths))) if !paths.is_empty() => paths.remove(0),
                // Cancelled: the path field stays.
                Ok(Ok(_)) | Err(_) => return,
                Ok(Err(e)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.profile().error = Some(
                            format!("File dialog: {e:#}. Type the file's path instead.").into(),
                        );
                        cx.notify();
                    });
                    return;
                }
            };
            let _ = this.update(cx, |this, cx| this.open_profile_file(path, cx));
        })
        .detach();
    }

    /// Read a profile file (on this computer) and preview it.
    fn open_profile_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let read = std::fs::read_to_string(&path)
            .map_err(|e| format!("{}: {e}", path.display()))
            .and_then(|t| logic::parse_file(&t));
        match read {
            Ok(profile) => {
                let source = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let target = self.host_label();
                self.profile().error = None;
                self.start_import(Import::new(profile, source, None, target), cx);
            }
            Err(e) => self.profile().error = Some(e.into()),
        }
        cx.notify();
    }

    /// The connected host's name, for the panels.
    pub(super) fn host_label(&self) -> String {
        self.welcome
            .as_ref()
            .map(|w| w.host.clone())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "this host".into())
    }

    /// Show `import` and preview it on its host.
    pub(super) fn start_import(&mut self, import: Import, cx: &mut Context<Self>) {
        let backend = import
            .backend
            .clone()
            .or_else(|| self.agents.backend.clone());
        let p = self.profile();
        p.panel = Panel::Import;
        p.error = None;
        let Some(b) = backend else {
            p.error = Some("Not connected to vibed.".into());
            return;
        };
        let fut = b.request(ClientMsg::PreviewClaudeProfile {
            profile: Box::new(import.profile.clone()),
        });
        p.import = Some(import);
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                let Some(i) = this.profile().import.as_mut() else {
                    return;
                };
                match reply {
                    Ok(ServerMsg::ClaudeProfilePreview(pv)) => {
                        i.ticked = logic::default_ticked(&pv.items);
                        i.preview = Some(*pv);
                    }
                    Ok(other) => i.error = Some(format!("unexpected reply: {other:?}").into()),
                    Err(e) => i.error = Some(error_text(&e).into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// `ApplyClaudeProfile` with the ticked items and typed secrets.
    fn apply_profile(&mut self, cx: &mut Context<Self>) {
        let default = self.agents.backend.clone();
        let Some(i) = self.claude.profile.import.as_mut() else {
            return;
        };
        let Some(b) = i.backend.clone().or(default) else {
            return;
        };
        if i.applying || i.ticked.is_empty() {
            return;
        }
        let values: Vec<String> = i
            .inputs
            .iter()
            .map(|input| input.read(cx).value().to_string())
            .collect();
        // Secrets of unticked items aren't sent.
        let fields: Vec<SecretField> = i.fields.clone();
        let secrets = logic::secret_values(&fields, &values)
            .into_iter()
            .filter(|s| {
                fields
                    .iter()
                    .find(|f| f.kind == s.kind && f.owner == s.owner && f.key == s.key)
                    .is_some_and(|f| i.ticked.contains(&f.item()))
            })
            .collect();
        i.applying = true;
        i.error = None;
        let on_this_host = i.backend.is_none();
        let fut = b.request(ClientMsg::ApplyClaudeProfile {
            profile: Box::new(i.profile.clone()),
            secrets,
            selected: i.ticked.iter().cloned().collect(),
            instructions_mode: i.mode,
            accept_commands: i.accepted.clone(),
        });
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if on_this_host {
                    // The rest of the page shows what changed.
                    let c = &mut this.claude;
                    c.memory.reset();
                    c.mcp.reset();
                    c.plugins.reset();
                    c.marketplaces.reset();
                }
                let Some(i) = this.profile().import.as_mut() else {
                    return;
                };
                i.applying = false;
                match reply {
                    Ok(ServerMsg::ClaudeProfileApplied(a)) => i.applied = Some(*a),
                    Ok(other) => i.error = Some(format!("unexpected reply: {other:?}").into()),
                    Err(e) => i.error = Some(error_text(&e).into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn warning_box(text: impl Into<SharedString>, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        h_flex()
            .items_start()
            .gap_2()
            .p_2()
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
            .child(div().flex_1().min_w_0().child(text.into()))
            .into_any_element()
    }

    /// The two export boxes (also used by Copy to another host).
    pub(super) fn render_profile_options(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = &self.claude.profile;
        let busy = p.exporting;
        v_flex()
            .gap_2()
            .child(
                Checkbox::new("claude-profile-instructions")
                    .label("Global instructions (CLAUDE.md)")
                    .checked(p.include_instructions)
                    .disabled(busy)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.profile().include_instructions = *checked;
                        cx.notify();
                    })),
            )
            .child(
                Checkbox::new("claude-profile-secrets")
                    .label("Include secrets (only for your own servers)")
                    .tooltip("The MCP servers' environment and header values")
                    .checked(p.include_secrets)
                    .disabled(busy)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.profile().include_secrets = *checked;
                        cx.notify();
                    })),
            )
            .when(p.include_secrets, |el| {
                let text = if p.panel == Panel::Copy {
                    logic::COPY_SECRETS_NOTE
                } else {
                    logic::SECRETS_WARNING
                };
                el.child(Self::warning_box(text, cx))
            })
            .into_any_element()
    }

    fn render_profile_export(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let p = &self.claude.profile;
        v_flex()
            .gap_2()
            .child(div().text_xs().text_color(theme.muted_foreground).child(
                "Marketplaces, plugins (with their options, never their secret ones), MCP servers \
                 and, if ticked, the global CLAUDE.md, in one file for another host or person.",
            ))
            .child(self.render_profile_options(cx))
            .child(
                h_flex().justify_end().child(
                    Button::new("claude-profile-save")
                        .primary()
                        .small()
                        .icon(Lucide::Download)
                        .label("Save profile…")
                        .loading(p.exporting)
                        .disabled(p.exporting)
                        .on_click(cx.listener(|this, _, _, cx| this.export_profile(cx))),
                ),
            )
            .into_any_element()
    }

    fn status_color(s: ClaudeProfileStatus, cx: &Context<Self>) -> gpui::Hsla {
        let theme = cx.theme();
        match s {
            ClaudeProfileStatus::New => theme.success,
            ClaudeProfileStatus::Same => theme.muted_foreground,
            ClaudeProfileStatus::Differs => theme.warning,
            ClaudeProfileStatus::WontWork => theme.danger,
        }
    }

    fn render_profile_import(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        // The secret inputs need the window: build them once.
        if let Some(i) = self.claude.profile.import.as_mut()
            && i.inputs.len() != i.fields.len()
        {
            let fields = i.fields.clone();
            let inputs = fields
                .iter()
                .map(|f| {
                    cx.new(|cx| {
                        let s = InputState::new(window, cx)
                            .masked(true)
                            .placeholder("leave empty to skip");
                        match &f.prefill {
                            Some(v) => s.default_value(v.clone()),
                            None => s,
                        }
                    })
                })
                .collect();
            if let Some(i) = self.claude.profile.import.as_mut() {
                i.inputs = inputs;
            }
        }
        if self.claude.profile.import.is_none() {
            return self.render_profile_path(window, cx);
        }
        let Some(i) = self.claude.profile.import.as_ref() else {
            return div().into_any_element();
        };
        let mut body = v_flex().gap_2().child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(format!(
                    "{} → {}. Nothing on {} is removed, unless you choose Replace for CLAUDE.md or \
                     tick a differing MCP server.",
                    i.source, i.target, i.target
                )),
        );
        if i.profile.includes_secrets {
            let text = if i.backend.is_some() {
                "This copy carries secrets (MCP keys and tokens): they are written on that host."
            } else {
                "This profile carries secrets (MCP keys and tokens). Keep the file to yourself, \
                 and delete it once imported."
            };
            body = body.child(Self::warning_box(text, cx));
        }
        let Some(preview) = i.preview.as_ref() else {
            let line = match &i.error {
                Some(e) => h_flex()
                    .gap_1p5()
                    .text_sm()
                    .text_color(theme.danger)
                    .child(Icon::new(IconName::TriangleAlert).small())
                    .child(div().flex_1().min_w_0().child(e.clone())),
                None => h_flex()
                    .gap_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(Spinner::new().small())
                    .child(format!("Comparing with {}…", i.target)),
            };
            return body.child(line).into_any_element();
        };
        let busy = i.applying;
        let results = i.applied.as_ref();
        let mut list = v_flex().rounded_lg().border_1().border_color(theme.border);
        for (ix, row) in preview.items.iter().enumerate() {
            let item = row.item.clone();
            let ticked = i.ticked.contains(&item);
            let result = results.and_then(|a| a.results.iter().find(|r| r.item == item));
            let toggle = item.clone();
            let mut line = v_flex()
                .px_3()
                .py_1p5()
                .gap_0p5()
                .when(ix > 0, |el| el.border_t_1().border_color(theme.border))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Checkbox::new(("claude-profile-item", ix))
                                .label(logic::item_label(&item))
                                .checked(ticked)
                                .disabled(busy)
                                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                    if let Some(i) = this.profile().import.as_mut() {
                                        if *checked {
                                            i.ticked.insert(toggle.clone());
                                        } else {
                                            i.ticked.remove(&toggle);
                                        }
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(Self::status_color(row.status, cx))
                                .child(logic::status_text(row.status)),
                        )
                        .child(div().flex_1())
                        .when(busy && ticked, |el| el.child(Spinner::new().small()))
                        .when_some(result, |el, r| {
                            let color = match r.outcome {
                                ClaudeProfileOutcome::Done => theme.success,
                                ClaudeProfileOutcome::Skipped => theme.muted_foreground,
                                ClaudeProfileOutcome::Failed => theme.danger,
                                ClaudeProfileOutcome::NeedsConsent => theme.warning,
                            };
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(color)
                                    .child(logic::outcome_text(r.outcome)),
                            )
                        }),
                );
            // Why it failed goes right under the item, in red.
            let message = result.and_then(|r| {
                logic::result_message(r.outcome, &r.message)
                    .map(|m| (r.outcome == ClaudeProfileOutcome::Failed, m))
            });
            if let Some((true, m)) = &message {
                line = line.child(
                    div()
                        .pl_6()
                        .text_xs()
                        .text_color(theme.danger)
                        .child(m.clone()),
                );
            }
            if !row.detail.is_empty() {
                line = line.child(
                    div()
                        .pl_6()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(row.detail.clone()),
                );
            }
            if let Some((false, m)) = message {
                line = line.child(div().pl_6().text_xs().child(m));
            }
            let instructions_differ = item.kind == ClaudeProfileKind::Instructions
                && row.status == ClaudeProfileStatus::Differs;
            if instructions_differ && ticked {
                let mode = i.mode;
                line = line.child(
                    h_flex()
                        .pl_6()
                        .gap_3()
                        .child(
                            Radio::new("claude-profile-append")
                                .label("Append below this host's (keeps it)")
                                .checked(mode == ClaudeInstructionsMode::Append)
                                .disabled(busy)
                                .on_click(cx.listener(|this, _: &bool, _, cx| {
                                    if let Some(i) = this.profile().import.as_mut() {
                                        i.mode = ClaudeInstructionsMode::Append;
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            Radio::new("claude-profile-replace")
                                .label("Replace this host's")
                                .checked(mode == ClaudeInstructionsMode::Replace)
                                .disabled(busy)
                                .on_click(cx.listener(|this, _: &bool, _, cx| {
                                    if let Some(i) = this.profile().import.as_mut() {
                                        i.mode = ClaudeInstructionsMode::Replace;
                                    }
                                    cx.notify();
                                })),
                        ),
                );
            }
            list = list.child(line);
        }
        body = body.child(list);
        if !preview.warnings.is_empty() {
            body = body.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "Couldn't read on {}: {}",
                        i.target,
                        preview.warnings.join("; ")
                    )),
            );
        }
        // The secrets of the ticked items.
        let shown: Vec<(usize, &SecretField)> = i
            .fields
            .iter()
            .enumerate()
            .filter(|(_, f)| i.ticked.contains(&f.item()))
            .collect();
        if !shown.is_empty() && shown.iter().all(|(ix, _)| *ix < i.inputs.len()) {
            let mut secrets = v_flex().gap_1p5().child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child("Secrets"),
            );
            for (ix, f) in shown {
                secrets = secrets.child(
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .truncate()
                                .child(f.label.clone()),
                        )
                        .child(
                            div()
                                .w(px(280.))
                                .child(Input::new(&i.inputs[ix]).small().disabled(busy)),
                        ),
                );
            }
            body = body.child(secrets);
        }
        for (cix, c) in results
            .iter()
            .flat_map(|a| a.needs_consent.iter())
            .enumerate()
        {
            let sha = c.sha256.clone();
            body = body.child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.warning)
                    .bg(theme.warning.opacity(0.08))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(format!(
                                "Installing {} runs a command on {}",
                                c.id, i.target
                            )),
                    )
                    .child(div().text_xs().child(
                        "Its marketplace installs it by running this command as your user. \
                         Nothing has run yet.",
                    ))
                    .child(
                        div()
                            .p_2()
                            .rounded_md()
                            .bg(theme.secondary)
                            .text_xs()
                            .font_family(crate::workspace::mono())
                            .child(c.command.clone()),
                    )
                    .child(
                        h_flex().justify_end().child(
                            Button::new(("claude-profile-run", cix))
                                .danger()
                                .small()
                                .label("Run it and continue")
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(i) = this.profile().import.as_mut()
                                        && !i.accepted.contains(&sha)
                                    {
                                        i.accepted.push(sha.clone());
                                    }
                                    this.apply_profile(cx);
                                })),
                        ),
                    ),
            );
        }
        if let Some(e) = &i.error {
            body = body.child(
                h_flex()
                    .gap_1p5()
                    .text_sm()
                    .text_color(theme.danger)
                    .child(Icon::new(IconName::TriangleAlert).small())
                    .child(div().flex_1().min_w_0().child(e.clone())),
            );
        }
        let count = i.ticked.len();
        body.child(
            h_flex()
                .gap_2()
                .justify_end()
                .child(
                    Button::new("claude-profile-close")
                        .ghost()
                        .small()
                        .label(if results.is_some() { "Close" } else { "Cancel" })
                        .on_click(cx.listener(|this, _, _, cx| {
                            let p = this.profile();
                            p.panel = Panel::Closed;
                            p.import = None;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("claude-profile-apply")
                        .primary()
                        .small()
                        .label(format!(
                            "Apply {count} item{}",
                            if count == 1 { "" } else { "s" }
                        ))
                        .loading(busy)
                        .disabled(busy || count == 0)
                        .on_click(cx.listener(|this, _, _, cx| this.apply_profile(cx))),
                ),
        )
        .into_any_element()
    }

    /// Before a file is open: Browse…, or its path typed in.
    fn render_profile_path(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let input = match &self.claude.profile.path {
            Some(i) => i.clone(),
            None => {
                let i = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("a *.vibe-claude.json file on this computer")
                });
                self.claude.profile.path = Some(i.clone());
                i
            }
        };
        let theme = cx.theme().clone();
        v_flex()
            .gap_2()
            .child(
                div().text_xs().text_color(theme.muted_foreground).child(
                    "Pick a profile file. Nothing changes until you review it and press Apply.",
                ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&input).small()))
                    .child(
                        Button::new("claude-profile-open")
                            .outline()
                            .small()
                            .label("Open")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let Some(i) = &this.claude.profile.path else {
                                    return;
                                };
                                let typed = i.read(cx).value().trim().to_string();
                                if !typed.is_empty() {
                                    this.open_profile_file(PathBuf::from(typed), cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("claude-profile-browse")
                            .primary()
                            .small()
                            .label("Browse…")
                            .on_click(cx.listener(|this, _, _, cx| this.pick_profile_file(cx))),
                    ),
            )
            .into_any_element()
    }

    /// The header's buttons.
    pub(super) fn render_profile_buttons(&self, cx: &mut Context<Self>) -> AnyElement {
        let open = self.claude.profile.panel;
        let button = |id: &'static str, panel: Panel, icon: Lucide, label: &'static str| {
            let b = Button::new(id).small().icon(icon).label(label);
            // The open panel's button stands out.
            let b = if open == panel {
                b.outline()
            } else {
                b.ghost()
            };
            b.on_click(cx.listener(move |this, _, _, cx| this.open_profile_panel(panel, cx)))
        };
        h_flex()
            .gap_1()
            .child(button(
                "claude-profile-export",
                Panel::Export,
                Lucide::Upload,
                "Export profile…",
            ))
            .child(button(
                "claude-profile-import",
                Panel::Import,
                Lucide::Download,
                "Import profile…",
            ))
            .child(button(
                "claude-profile-copy",
                Panel::Copy,
                Lucide::Copy,
                "Copy to another host…",
            ))
            .into_any_element()
    }

    /// The open panel, if any.
    pub(super) fn render_profile_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let p = &self.claude.profile;
        let (title, body) = match p.panel {
            Panel::Closed if p.note.is_none() && p.error.is_none() => return None,
            Panel::Closed => ("", None),
            Panel::Export => (
                "Export a Claude profile",
                Some(self.render_profile_export(cx)),
            ),
            Panel::Import => (
                "Import a Claude profile",
                Some(self.render_profile_import(window, cx)),
            ),
            Panel::Copy => (
                "Copy this setup to another host",
                Some(self.render_profile_copy(cx)),
            ),
        };
        let theme = cx.theme().clone();
        let p = &self.claude.profile;
        let mut card = v_flex()
            .mt_3()
            .p_3()
            .gap_2()
            .rounded_lg()
            .border_1()
            .border_color(theme.border);
        if !title.is_empty() {
            card = card.child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            );
        }
        if let Some(body) = body {
            card = card.child(body);
        }
        if let Some(note) = &p.note {
            card = card.child(div().text_xs().whitespace_normal().child(note.clone()));
        }
        if let Some(e) = &p.error {
            card = card.child(
                h_flex()
                    .gap_1p5()
                    .text_sm()
                    .text_color(theme.danger)
                    .child(Icon::new(IconName::TriangleAlert).small())
                    .child(div().flex_1().min_w_0().child(e.clone())),
            );
        }
        Some(card.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let name = "box-claude.secrets.vibe-claude.json";
        assert_eq!(free_path(dir.path(), name), dir.path().join(name));
        std::fs::write(dir.path().join(name), "x").unwrap();
        let second = free_path(dir.path(), name);
        assert_eq!(
            second,
            dir.path().join("box-claude-2.secrets.vibe-claude.json")
        );
        std::fs::write(&second, "x").unwrap();
        assert_eq!(
            free_path(dir.path(), name),
            dir.path().join("box-claude-3.secrets.vibe-claude.json")
        );
    }

    #[cfg(unix)]
    #[test]
    fn secrets_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.secrets.vibe-claude.json");
        write_file(&p, "{}", true).unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "{}");
        // An existing, wider file is tightened too.
        let q = dir.path().join("b.json");
        std::fs::write(&q, "old").unwrap();
        std::fs::set_permissions(&q, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_file(&q, "new", true).unwrap();
        assert_eq!(
            std::fs::metadata(&q).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::read_to_string(&q).unwrap(), "new");
    }
}
