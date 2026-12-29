//! The project's disk cost (#190): the "each session uses about N GB"
//! notice above the sessions and in the New session dialog (until × for
//! this project), and the "Can clone" line under the main checkout in the
//! explorer. Rules in [`crate::logic::storage`].

use gpui::prelude::*;
use gpui::{AnyElement, Context, SharedString, div};
use gpui_component::{
    ActiveTheme, Icon, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::ProjectStorage;

use crate::logic::storage::{self as rules, StorageAction};

use super::Workspace;

impl Workspace {
    /// A pushed `ProjectStorage` for this project.
    pub(super) fn on_project_storage(
        &mut self,
        project_id: &str,
        storage: &ProjectStorage,
        cx: &mut Context<Self>,
    ) {
        if project_id == self.project.id && self.project.storage.as_ref() != Some(storage) {
            self.project.storage = Some(storage.clone());
            cx.notify();
        }
    }

    fn storage_dismiss_key(&self) -> String {
        rules::dismiss_key(&self.host, &self.project.id)
    }

    /// The notice's text, when it shows.
    pub(super) fn storage_notice(&self, cx: &Context<Self>) -> Option<String> {
        let dismissed =
            crate::app_settings::get(cx).storage_notice_dismissed(&self.storage_dismiss_key());
        let s = self.project.storage.as_ref();
        rules::shows_notice(s, dismissed)
            .then(|| s.map(rules::notice_text))
            .flatten()
    }

    fn dismiss_storage_notice(&mut self, cx: &mut Context<Self>) {
        let key = self.storage_dismiss_key();
        crate::app_settings::change(cx, move |s| s.dismiss_storage_notice(&key));
        cx.notify();
    }

    fn on_storage_action(&mut self, action: StorageAction, cx: &mut Context<Self>) {
        // Only offered once `rules::AVAILABLE` says the action is built.
        match action {
            // HOOK(#191): open the Dev Drive wizard here.
            StorageAction::CreateDevDrive => {}
            // HOOK(#192): start the Move to… action for `self.project` here.
            StorageAction::MoveProject => {}
        }
        self.toast_later(format!("{} isn't in this build.", action.label()), cx);
    }

    /// The notice as a bar (`id` keeps two copies' buttons apart); `None`
    /// when it doesn't show.
    pub(super) fn render_storage_notice(
        &self,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let text = self.storage_notice(cx)?;
        let actions = self
            .project
            .storage
            .as_ref()
            .map(|s| rules::notice_actions(s, rules::AVAILABLE))
            .unwrap_or_default();
        let theme = cx.theme();
        Some(
            h_flex()
                .id(id)
                .flex_shrink_0()
                .w_full()
                .px_3()
                .py_1p5()
                .gap_2()
                .items_center()
                .bg(theme.warning.opacity(0.12))
                .border_b_1()
                .border_color(theme.border)
                .child(
                    Icon::new(Lucide::HardDrive)
                        .small()
                        .text_color(theme.warning),
                )
                .child(div().flex_1().min_w_0().text_sm().child(text))
                .children(actions.into_iter().enumerate().map(|(i, action)| {
                    Button::new((id, i))
                        .xsmall()
                        .outline()
                        .label(action.label())
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.on_storage_action(action, cx)),
                        )
                }))
                .child(
                    Button::new((id, usize::MAX))
                        .ghost()
                        .xsmall()
                        .icon(Icon::new(Lucide::X))
                        .tooltip("Don't show this again for this project")
                        .on_click(cx.listener(|this, _, _, cx| this.dismiss_storage_notice(cx))),
                )
                .into_any_element(),
        )
    }

    /// "Can clone: no · NTFS on E: · 30 GB checkout, 120 GB free", for
    /// the main checkout's details.
    pub(super) fn render_storage_line(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let line: SharedString = rules::clone_line(self.project.storage.as_ref()).into();
        div()
            .text_xs()
            .text_color(theme.muted_foreground)
            .truncate()
            .child(line)
            .into_any_element()
    }
}
