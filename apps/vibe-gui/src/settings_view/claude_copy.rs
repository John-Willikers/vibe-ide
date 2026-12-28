//! Settings → Claude → **Copy to another host…**: the import flow of
//! [`super::claude_profile`] without a file, between two hosts the GUI
//! has saved (the host picker's recent hosts and this computer).
//!
//! It exports this host's profile (`ExportClaudeProfile`; secrets ticked
//! by default, since both hosts are the user's, but still a choice),
//! opens a second connection to the other host (no bootstrap: a host
//! whose `vibed` is on another protocol says to connect to it once), and
//! shows the preview checklist there: Apply runs on that host. The
//! profile goes from one daemon to the other through this GUI only.

use gpui::prelude::*;
use gpui::{AnyElement, Context, div};
use gpui_component::{
    ActiveTheme, Disableable, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    radio::Radio,
    v_flex,
};
use vibe_proto::{ClientMsg, ServerMsg};

use super::SettingsView;
use super::claude_profile::Import;
use crate::app_settings;
use crate::backend::error_text;
use crate::settings::HostChoice;

/// The other hosts Copy can go to: the recent ones and this computer,
/// without the one connected now.
pub(super) fn copy_targets(
    recent: &[String],
    current: Option<&HostChoice>,
    local: bool,
) -> Vec<HostChoice> {
    let mut out: Vec<HostChoice> = recent.iter().map(|r| HostChoice::from_recent(r)).collect();
    if local {
        out.push(HostChoice::Local);
    }
    let mut seen = std::collections::HashSet::new();
    // `recent_key` is unique per host (`None` only for this computer).
    out.retain(|c| Some(c) != current && seen.insert(c.recent_key()));
    out
}

/// What Copy is doing.
#[derive(Default)]
pub struct CopyState {
    /// The host picked.
    pub(super) picked: Option<HostChoice>,
    pub(super) busy: bool,
}

impl SettingsView {
    /// Export here, connect there, then preview there.
    fn start_copy(&mut self, cx: &mut Context<Self>) {
        let Some(here) = self.agents.backend.clone() else {
            return;
        };
        let Some(choice) = self.claude.copy.picked.clone() else {
            return;
        };
        let target = match crate::cli::target_of(&choice) {
            Ok(t) => t,
            Err(e) => {
                self.claude.profile.error = Some(format!("{e:#}").into());
                cx.notify();
                return;
            }
        };
        let p = &self.claude.profile;
        let export = here.request(ClientMsg::ExportClaudeProfile {
            include_secrets: p.include_secrets,
            include_instructions: p.include_instructions,
        });
        let connect = here.connect_sibling(target);
        self.claude.copy.busy = true;
        self.claude.profile.error = None;
        let source = self.host_label();
        let label = choice.label();
        cx.spawn(async move |this, cx| {
            let exported = export.await;
            let connected = connect.await;
            let _ = this.update(cx, |this, cx| {
                this.claude.copy.busy = false;
                let profile = match exported {
                    Ok(ServerMsg::ClaudeProfileExported(e)) => e.profile,
                    Ok(other) => {
                        this.claude.profile.error =
                            Some(format!("unexpected reply: {other:?}").into());
                        cx.notify();
                        return;
                    }
                    Err(e) => {
                        this.claude.profile.error =
                            Some(format!("Export: {}", error_text(&e)).into());
                        cx.notify();
                        return;
                    }
                };
                let backend = match connected {
                    Ok(c) => c.backend,
                    Err(e) => {
                        let hint = if crate::backend::is_version_mismatch(&e) {
                            format!(" Connect to {label} once from the host picker to update it.")
                        } else {
                            String::new()
                        };
                        this.claude.profile.error =
                            Some(format!("Connecting to {label}: {e:#}.{hint}").into());
                        cx.notify();
                        return;
                    }
                };
                let target = if backend.welcome().host.is_empty() {
                    label
                } else {
                    format!("{label} ({})", backend.welcome().host)
                };
                this.start_import(Import::new(profile, source, Some(backend), target), cx);
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn render_profile_copy(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let settings = app_settings::get(cx);
        let targets = copy_targets(
            &settings.recent_hosts,
            settings.last_host.as_ref(),
            crate::host_picker::LOCAL_SUPPORTED,
        );
        let theme = cx.theme().clone();
        let busy = self.claude.copy.busy;
        let picked = self.claude.copy.picked.clone();
        let mut body = v_flex().gap_2().child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(format!(
                    "Sets up Claude on another of your hosts like {}: you review the changes there \
                     before anything is applied, and nothing there is removed unless you choose Replace \
                     for CLAUDE.md or tick a differing MCP server.",
                    self.host_label()
                )),
        );
        if targets.is_empty() {
            return body
                .child(div().text_sm().child(
                    "No other host yet: connect to one once (Switch host), then come back here.",
                ))
                .into_any_element();
        }
        let mut list = v_flex().gap_1().child(
            div()
                .text_xs()
                .font_weight(gpui::FontWeight::MEDIUM)
                .child("To"),
        );
        for (ix, t) in targets.iter().enumerate() {
            let choice = t.clone();
            list = list.child(
                Radio::new(("claude-copy-host", ix))
                    .label(settings.host_label(t))
                    .checked(picked.as_ref() == Some(t))
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _: &bool, _, cx| {
                        this.claude.copy.picked = Some(choice.clone());
                        cx.notify();
                    })),
            );
        }
        body = body
            .child(list)
            .child(self.render_profile_options(cx))
            .child(
                h_flex().justify_end().child(
                    Button::new("claude-copy-start")
                        .primary()
                        .small()
                        .label(match &picked {
                            Some(t) => format!("Compare with {}", t.label()),
                            None => "Pick a host".into(),
                        })
                        .loading(busy)
                        .disabled(busy || picked.is_none())
                        .on_click(cx.listener(|this, _, _, cx| this.start_copy(cx))),
                ),
            );
        body.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn other_hosts_only() {
        let recent = vec!["box".to_string(), "wsl:Ubuntu".into(), "nas".into()];
        let t = copy_targets(&recent, Some(&HostChoice::Remote("box".into())), true);
        assert_eq!(
            t,
            [
                HostChoice::Wsl("Ubuntu".into()),
                HostChoice::Remote("nas".into()),
                HostChoice::Local
            ]
        );
        let t = copy_targets(&recent, Some(&HostChoice::Local), true);
        assert_eq!(t.len(), 3);
        assert!(!t.contains(&HostChoice::Local));
        assert!(copy_targets(&[], Some(&HostChoice::Local), true).is_empty());
        // Repeats anywhere in the list show once.
        let dup = vec!["a".to_string(), "b".into(), "a".into()];
        assert_eq!(
            copy_targets(&dup, None, false),
            [
                HostChoice::Remote("a".into()),
                HostChoice::Remote("b".into())
            ]
        );
    }
}
