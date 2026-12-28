//! **Open as page**: a draft's body, or a spike's plan or findings, as a
//! kit page ([`files::markdown_page`]) in a dialog over the Plan tab.
//!
//! The draft panel is full of menus, inputs and dialogs a native webview
//! would draw over, so the page never shows inline: it gets a dialog of
//! its own holding one [`HtmlView`], made when it opens and dropped (the
//! webview with it) when it closes. While it is up the scrim takes every
//! click; what can still open over it (the New idea dialog by its
//! shortcut, the workspace's dialogs and menus) hides the webview through
//! [`HtmlView::set_covered`].

use gpui::prelude::*;
use gpui::{AnyElement, Context, ElementId, Entity, Window, div, px};
use gpui_component::{
    ActiveTheme, Sizable,
    button::{Button, ButtonVariants},
};
use gpui_kit_assets::IconName as Lucide;

use crate::html_view::{HtmlView, theme_from};
use crate::logic::files;
use crate::logic::plan::{self as rules, PageSource};

use super::PlanView;

/// The open page dialog.
pub struct PageDialog {
    thread_id: String,
    source: PageSource,
    title: String,
    /// The Markdown shown (kept when its draft or spike goes away).
    text: String,
    /// The theme it was rendered in.
    theme: vibe_page::Theme,
    view: Entity<HtmlView>,
}

impl PlanView {
    /// Open `source` of the selected thread as a page (nothing when it
    /// has nothing to show). Made here, outside rendering: WebView2 pumps
    /// window messages while it starts.
    pub(super) fn open_page(
        &mut self,
        source: PageSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self.selected.clone() else {
            return;
        };
        let Some((title, text)) = self.plan().and_then(|p| rules::page_content(p, &source)) else {
            return;
        };
        let theme = theme_from(cx.theme());
        let html = files::markdown_page(&text, &theme);
        let view = cx.new(|cx| HtmlView::new(&html, window, cx));
        window.focus(&self.page_focus, cx);
        self.page = Some(PageDialog {
            thread_id,
            source,
            title,
            text,
            theme,
            view,
        });
        cx.notify();
    }

    /// Close the page dialog. Dropping the last handle on its
    /// [`HtmlView`] destroys the native webview.
    pub(super) fn close_page(&mut self, cx: &mut Context<Self>) {
        if self.page.take().is_some() {
            self.refocus(cx);
        }
    }

    /// The workspace's own dialogs and menus are over the Plan tab (the
    /// page dialog's webview hides under them).
    pub fn set_covered(&mut self, covered: bool, cx: &mut Context<Self>) {
        if self.covered != covered {
            self.covered = covered;
            cx.notify();
        }
    }

    /// Before rendering: the page follows its draft or spike (a pushed
    /// plan) and the theme, and hides while another dialog is over it.
    pub(super) fn sync_page(&mut self, cx: &mut Context<Self>) {
        let covered = self.covered
            || self.new_idea.is_some()
            || self.viewing_image.is_some()
            || self.ending.is_some();
        let theme = theme_from(cx.theme());
        let Some(p) = &mut self.page else {
            return;
        };
        if let Some((title, text)) = self
            .plans
            .get(&p.thread_id)
            .and_then(|plan| rules::page_content(plan, &p.source))
        {
            p.title = title;
            if text != p.text {
                p.text = text;
                p.theme = theme.clone();
                let html = files::markdown_page(&p.text, &theme);
                p.view.update(cx, |v, cx| v.set_html(&html, cx));
            }
        }
        if p.theme != theme {
            let html = files::markdown_page(&p.text, &theme);
            p.theme = theme;
            p.view.update(cx, |v, cx| v.set_html(&html, cx));
        }
        p.view.update(cx, |v, cx| v.set_covered(covered, cx));
    }

    /// The page dialog, wide ([`rules::page_dialog_size`]): the page, then
    /// Open in browser and Close. Nothing in it pops over the page.
    pub(super) fn render_page_dialog(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let p = self.page.as_ref()?;
        let theme = cx.theme();
        let (card_w, page_h) = rules::page_dialog_size(
            f32::from(window.viewport_size().width),
            f32::from(window.viewport_size().height),
        );
        let open = p.view.clone();
        let card = crate::modal::card(card_w, p.title.clone(), None, cx)
            .id("plan-page")
            .track_focus(&self.page_focus)
            .child(
                div()
                    .w_full()
                    .h(px(page_h))
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .overflow_hidden()
                    .child(p.view.clone()),
            )
            .child(
                crate::modal::footer()
                    .child(
                        Button::new("plan-page-open-browser")
                            .small()
                            .outline()
                            .icon(Lucide::ExternalLink)
                            .label("Open in browser")
                            .on_click(move |_, _, cx| {
                                open.update(cx, |v, cx| v.open_in_browser(cx));
                            }),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("plan-page-close")
                            .ghost()
                            .label("Close")
                            .on_click(cx.listener(|this, _, _, cx| this.close_page(cx))),
                    ),
            );
        Some(crate::modal::modal_dismissable(
            "plan-page-scrim",
            card,
            |this: &mut Self, _, cx| this.close_page(cx),
            cx,
        ))
    }
}

/// An **Open as page** button for `source` (shown only where
/// [`rules::offers_page`] says so).
pub(super) fn page_button(
    id: impl Into<ElementId>,
    source: PageSource,
    cx: &Context<PlanView>,
) -> Button {
    Button::new(id)
        .xsmall()
        .ghost()
        .icon(Lucide::FileText)
        .label("Open as page")
        .tooltip("Read it as a page, with tables and callouts")
        .on_click(cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            this.open_page(source.clone(), window, cx)
        }))
}
