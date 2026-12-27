//! The HTML viewer: an HTML **string** rendered in a native webview
//! (WebView2 on Windows, WKWebView on macOS, WebKitGTK on Linux X11) inside
//! a gpui panel, via `gpui-webview` (the `webview` cargo feature).
//!
//! The page is sandboxed:
//! - [`sandboxed`] puts a Content-Security-Policy `<meta>` ([`CSP`]) first
//!   in its `<head>`: inline styles, scripts and `data:` images only, so it
//!   can't fetch anything;
//! - navigation is blocked ([`navigation`]): web and mail links open in the
//!   system browser instead, `target=_blank` too;
//! - no IPC handler; devtools only in debug builds.
//!
//! A native webview draws **over** gpui content in its bounds (popovers,
//! menus, tooltips) and can't be clipped. So keep [`HtmlView`] in a panel
//! with nothing popping over it, and hide it while something does: the
//! owner calls [`HtmlView::set_covered`] around its own modals and menus,
//! and app-wide overlays call [`set_window_covered`]. The native view also
//! hides by itself in a frame where the [`HtmlView`] isn't drawn (another
//! tab, a closed panel).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use gpui::prelude::*;
use gpui::{App, Context, SharedString, Window, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme, Sizable as _, v_flex};
use gpui_kit_assets::IconName as Lucide;

/// The policy [`sandboxed`] puts in every page.
pub const CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; \
                       script-src 'unsafe-inline'; img-src data:";

fn csp_meta() -> String {
    format!("<meta http-equiv=\"Content-Security-Policy\" content=\"{CSP}\">")
}

/// `html` with the [`CSP`] `<meta>` as the first thing in its `<head>`
/// (a policy only covers what comes after it):
/// - a document with a `<head>`: right after the `<head>` tag;
/// - a document with `<html>` but no `<head>`: a new `<head>` after it;
/// - a fragment (`<p>…`): wrapped in a whole document;
/// - plain text (no tags at all): escaped, in a `<pre>`.
///
/// When a `<script>` comes before the `<head>` (or a document has neither
/// `<head>` nor `<html>` but starts with a doctype), the meta goes in front
/// of everything instead: the HTML parser moves it into the head anyway.
pub fn sandboxed(html: &str) -> String {
    let meta = csp_meta();
    let lower = html.to_ascii_lowercase();
    if let Some(at) = find_tag(&lower, "head") {
        let end = tag_end(html, at);
        if !lower[..at].contains("<script") {
            return format!("{}{meta}{}", &html[..end], &html[end..]);
        }
        return format!("{meta}{html}");
    }
    if let Some(at) = find_tag(&lower, "html") {
        let end = tag_end(html, at);
        if !lower[..at].contains("<script") {
            return format!("{}<head>{meta}</head>{}", &html[..end], &html[end..]);
        }
        return format!("{meta}{html}");
    }
    if lower.trim_start().starts_with("<!doctype") {
        return format!("{meta}{html}");
    }
    let body = if looks_like_html(html) {
        html.to_string()
    } else {
        format!(
            "<pre style=\"white-space:pre-wrap;font:13px/1.5 ui-monospace,monospace\">{}</pre>",
            escape(html)
        )
    };
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">{meta}\
         <meta name=\"color-scheme\" content=\"light dark\"></head><body>{body}</body></html>"
    )
}

/// Byte offset of the first `<name` start tag in `lower` (already
/// lowercased): `<head>` or `<head lang=..>`, not `<header>`.
fn find_tag(lower: &str, name: &str) -> Option<usize> {
    let open = format!("<{name}");
    let mut from = 0;
    while let Some(i) = lower[from..].find(&open) {
        let at = from + i;
        match lower[at + open.len()..].chars().next() {
            Some(c) if c == '>' || c == '/' || c.is_ascii_whitespace() => return Some(at),
            _ => from = at + open.len(),
        }
    }
    None
}

/// The byte offset just past the `>` closing the tag that starts at `at`
/// (the end of `html` when it never closes).
fn tag_end(html: &str, at: usize) -> usize {
    html[at..].find('>').map_or(html.len(), |i| at + i + 1)
}

/// Whether `s` has any markup: `<` followed by a letter, `/` or `!`.
fn looks_like_html(s: &str) -> bool {
    s.as_bytes()
        .windows(2)
        .any(|w| w[0] == b'<' && (w[1].is_ascii_alphabetic() || w[1] == b'/' || w[1] == b'!'))
}

/// `s` escaped for HTML text.
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

/// What to do when the page navigates to a URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nav {
    /// The page itself (`about:blank`, the `data:` URL the HTML string is
    /// loaded as) and in-page `#anchors`: let it.
    Allow,
    /// A web or mail link: block it and open it in the system browser.
    External,
    /// Anything else (`file:`, `javascript:`, custom schemes): block it.
    Block,
}

/// The navigation rule for `url` (see [`Nav`]).
pub fn navigation(url: &str) -> Nav {
    let scheme = url
        .split_once(':')
        .map(|(s, _)| s.to_ascii_lowercase())
        .unwrap_or_default();
    match scheme.as_str() {
        "about" | "data" => Nav::Allow,
        "http" | "https" | "mailto" => Nav::External,
        _ => Nav::Block,
    }
}

/// The folder under the temp dir holding "Open in browser" pages.
const TEMP_FOLDER: &str = "vibe-html";
/// Pages older than this are removed when another one is written.
const TEMP_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Write `page` to a new file `<temp>/vibe-html/page-<uuid>.html` (only
/// the user can read it on unix) and return its path. Removes the pages
/// written more than a day ago (the browser has long read them).
pub fn write_temp_page(temp: &Path, page: &str) -> std::io::Result<PathBuf> {
    use std::io::Write as _;
    let dir = temp.join(TEMP_FOLDER);
    std::fs::create_dir_all(&dir)?;
    prune_temp_pages(&dir, SystemTime::now());
    let path = dir.join(format!("page-{}.html", uuid::Uuid::new_v4().simple()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(&path)?.write_all(page.as_bytes())?;
    Ok(path)
}

/// Remove the `page-*.html` files in `dir` last written before
/// `now - TEMP_MAX_AGE`.
fn prune_temp_pages(dir: &Path, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("page-") && name.ends_with(".html")) {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > TEMP_MAX_AGE));
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// The gpui application for this platform. With the `webview` feature on
/// Linux the app runs on X11 (XWayland under a Wayland desktop) when there
/// is an X display: WebKitGTK can only be embedded in an X11 window.
/// `VIBE_WAYLAND=1` keeps Wayland (the HTML viewer then falls back to
/// "Open in browser").
pub fn application() -> gpui::Application {
    #[cfg(all(feature = "webview", target_os = "linux"))]
    if std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty())
        && std::env::var_os("VIBE_WAYLAND").is_none_or(|v| v.is_empty() || v == "0")
    {
        return gpui_platform::linux(gpui::WindowingModes::X11);
    }
    gpui_platform::application()
}

// ---- app-wide overlays -------------------------------------------------------

/// The app-wide overlays open in each window (a gpui global): `key`s set
/// with [`set_window_covered`].
#[derive(Default)]
struct WindowCovers(
    std::collections::HashMap<gpui::WindowId, std::collections::BTreeSet<&'static str>>,
);

impl gpui::Global for WindowCovers {}

/// Mark the overlay `key` (the palette, a full-window panel...) as open or
/// closed in `window`: every [`HtmlView`] there hides while any is open.
/// Call it from the overlay owner's `render` (before its children render)
/// or when the overlay opens and closes.
pub fn set_window_covered(key: &'static str, covered: bool, window: &mut Window, cx: &mut App) {
    let id = window.window_handle().window_id();
    let covers = cx.default_global::<WindowCovers>();
    let keys = covers.0.entry(id).or_default();
    let changed = if covered {
        keys.insert(key)
    } else {
        keys.remove(key)
    };
    if keys.is_empty() {
        covers.0.remove(&id);
    }
    if changed {
        window.refresh();
    }
}

/// Whether an app-wide overlay is open in `window` ([`set_window_covered`]).
pub fn window_covered(window: &Window, cx: &App) -> bool {
    cx.try_global::<WindowCovers>()
        .is_some_and(|c| c.0.contains_key(&window.window_handle().window_id()))
}

// ---- the view ----------------------------------------------------------------

/// Shows an HTML string. With the `webview` feature and a webview available
/// (an X11 window on Linux, the WebView2 runtime on Windows) it renders
/// inside the panel; otherwise it shows why, and an "Open in browser"
/// button.
pub struct HtmlView {
    /// The page as loaded: [`sandboxed`].
    page: String,
    /// Hidden by the owner ([`HtmlView::set_covered`]).
    covered: bool,
    #[cfg(feature = "webview")]
    web: Option<native::Native>,
    /// Why there is no webview, when there isn't.
    unavailable: Option<SharedString>,
    /// "Open in browser" failed.
    open_error: Option<SharedString>,
}

impl HtmlView {
    /// A viewer showing `html` (a whole document, a fragment or plain text;
    /// see [`sandboxed`]).
    pub fn new(html: &str, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let page = sandboxed(html);
        #[cfg(feature = "webview")]
        let (web, unavailable) = match native::Native::build(&page, window, cx) {
            Ok(n) => (Some(n), None),
            Err(e) => {
                log::warn!("html view: no webview: {e:#}");
                (None, Some(SharedString::from(format!("{e:#}"))))
            }
        };
        #[cfg(not(feature = "webview"))]
        let unavailable = {
            let _ = (window, cx);
            Some(SharedString::from(
                "This build of Vibe IDE has no embedded web view.",
            ))
        };
        Self {
            page,
            covered: false,
            #[cfg(feature = "webview")]
            web,
            unavailable,
            open_error: None,
        }
    }

    /// Show another page in place.
    pub fn set_html(&mut self, html: &str, cx: &mut Context<Self>) {
        self.page = sandboxed(html);
        #[cfg(feature = "webview")]
        if let Some(web) = &self.web {
            web.load(&self.page, cx);
        }
        cx.notify();
    }

    /// The page as shown (with the CSP).
    pub fn page(&self) -> &str {
        &self.page
    }

    /// Whether the page renders inside the panel (else: the fallback).
    pub fn embedded(&self) -> bool {
        self.unavailable.is_none()
    }

    /// Write the page to a temp file and open it with the system's default
    /// app for `.html` (the browser). The page keeps its CSP there too.
    pub fn open_in_browser(&mut self, cx: &mut Context<Self>) {
        match write_temp_page(&std::env::temp_dir(), &self.page) {
            Ok(path) => {
                self.open_error = None;
                cx.open_with_system(&path);
            }
            Err(e) => {
                log::warn!("html view: can't write the page: {e}");
                self.open_error = Some(format!("Couldn't write the page: {e}").into());
            }
        }
        cx.notify();
    }

    /// Hide the native webview while something of the owner's (a modal, a
    /// menu, a popover) covers it; `false` shows it again.
    pub fn set_covered(&mut self, covered: bool, cx: &mut Context<Self>) {
        if self.covered != covered {
            self.covered = covered;
            cx.notify();
        }
    }
}

impl Render for HtmlView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let covered = self.covered || window_covered(window, cx);
        let theme = cx.theme();
        let base = div()
            .id("html-view")
            .size_full()
            .relative()
            .overflow_hidden()
            .bg(theme.background);
        #[cfg(feature = "webview")]
        if let Some(web) = &self.web {
            web.set_shown(!covered, cx);
            return base.child(web.element()).into_any_element();
        }
        let _ = covered;
        let reason = self.unavailable.clone().unwrap_or_default();
        let error = self.open_error.clone();
        base.flex()
            .items_center()
            .justify_center()
            .p_4()
            .child(
                v_flex()
                    .max_w(px(420.))
                    .gap_2()
                    .items_center()
                    .text_sm()
                    .child(
                        div()
                            .text_color(theme.foreground)
                            .child("This page can't be shown inside Vibe."),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_center()
                            .text_color(theme.muted_foreground)
                            .child(reason),
                    )
                    .child(
                        Button::new("html-view-open-browser")
                            .small()
                            .primary()
                            .icon(Lucide::ExternalLink)
                            .label("Open in browser")
                            .on_click(cx.listener(|this, _, _, cx| this.open_in_browser(cx))),
                    )
                    .children(error.map(|e| div().text_xs().text_color(theme.danger).child(e))),
            )
            .into_any_element()
    }
}

/// The native webview (the `webview` feature).
#[cfg(feature = "webview")]
mod native {
    use std::cell::Cell;
    use std::rc::{Rc, Weak};

    use gpui::{
        AnyElement, App, AppContext as _, Context, ElementId, Entity, GlobalElementId, IntoElement,
        LayoutId, ParentElement, Pixels, Style, Styled, Window, div,
    };
    use gpui_component::ActiveTheme;
    use gpui_webview::{WebView, WebViewHandle};

    use super::{HtmlView, Nav, navigation};

    pub(super) struct Native {
        web: Entity<WebView>,
        /// Shared with the [`Undrawn`] guards (weakly): see [`Drawn`].
        handle: Rc<WebViewHandle>,
        /// Bumped by every [`Drawn`] prepaint.
        frame: Rc<Cell<u64>>,
        _links: gpui::Task<()>,
    }

    impl Native {
        pub(super) fn build(
            page: &str,
            window: &mut Window,
            cx: &mut Context<HtmlView>,
        ) -> anyhow::Result<Self> {
            // Links leave the page through this channel: the wry handlers
            // have no gpui context.
            let (tx, rx) = async_channel::unbounded::<String>();
            let tx2 = tx.clone();
            let bg = cx.theme().background.to_rgb();
            let byte = |v: f32| (v.clamp(0., 1.) * 255.).round() as u8;
            let builder = wry::WebViewBuilder::new()
                .with_html(page)
                .with_devtools(cfg!(debug_assertions))
                .with_background_color((byte(bg.r), byte(bg.g), byte(bg.b), 255))
                .with_navigation_handler(move |url| match navigation(&url) {
                    Nav::Allow => true,
                    Nav::External => {
                        let _ = tx.try_send(url);
                        false
                    }
                    Nav::Block => {
                        log::info!("html view: blocked navigation to {url}");
                        false
                    }
                })
                // target=_blank and window.open.
                .with_new_window_req_handler(move |url, _| {
                    if navigation(&url) == Nav::External {
                        let _ = tx2.try_send(url);
                    }
                    wry::NewWindowResponse::Deny
                });
            let web = WebView::build(builder, window, cx)?;
            let handle = Rc::new(web.handle());
            let web = cx.new(|_| web);
            let links = cx.spawn(async move |_, cx| {
                while let Ok(url) = rx.recv().await {
                    log::info!("html view: opening {url} in the browser");
                    cx.update(|cx| cx.open_url(&url));
                }
            });
            Ok(Self {
                web,
                handle,
                frame: Rc::new(Cell::new(0)),
                _links: links,
            })
        }

        pub(super) fn load(&self, page: &str, cx: &mut App) {
            if let Err(e) = self.web.read(cx).load_html(page) {
                log::warn!("html view: load failed: {e}");
            }
        }

        /// Show or hide the native view (a no-op when it already is).
        pub(super) fn set_shown(&self, shown: bool, cx: &mut App) {
            if self.web.read(cx).visible() != shown {
                self.web
                    .update(cx, |w, _| if shown { w.show() } else { w.hide() });
            }
        }

        pub(super) fn element(&self) -> AnyElement {
            div()
                .size_full()
                .child(Drawn {
                    handle: Rc::downgrade(&self.handle),
                    frame: self.frame.clone(),
                })
                .child(self.web.clone())
                .into_any_element()
        }
    }

    /// A zero-size element drawn with the webview. Its element state, an
    /// [`Undrawn`] guard, lives as long as gpui keeps drawing it: in the
    /// first frame without it gpui drops the state, and the guard hides
    /// the native view, which would otherwise stay on screen where it was
    /// last drawn (not drawing a native view doesn't hide it).
    struct Drawn {
        handle: Weak<WebViewHandle>,
        frame: Rc<Cell<u64>>,
    }

    struct Undrawn {
        handle: Weak<WebViewHandle>,
        frame: Rc<Cell<u64>>,
        /// The frame this guard was last drawn in.
        drawn: u64,
    }

    impl Drop for Undrawn {
        fn drop(&mut self) {
            // Not when the view moved elsewhere and another guard drew it
            // since (a newer frame number).
            if self.frame.get() == self.drawn
                && let Some(h) = self.handle.upgrade()
            {
                let _ = h.raw().set_visible(false);
            }
        }
    }

    impl gpui::Element for Drawn {
        type RequestLayoutState = ();
        type PrepaintState = ();

        fn id(&self) -> Option<ElementId> {
            Some("html-view-drawn".into())
        }

        fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
            None
        }

        fn request_layout(
            &mut self,
            _: Option<&GlobalElementId>,
            _: Option<&gpui::InspectorElementId>,
            window: &mut Window,
            cx: &mut App,
        ) -> (LayoutId, ()) {
            let style = Style {
                position: gpui::Position::Absolute,
                ..Default::default()
            };
            (window.request_layout(style, [], cx), ())
        }

        fn prepaint(
            &mut self,
            id: Option<&GlobalElementId>,
            _: Option<&gpui::InspectorElementId>,
            _: gpui::Bounds<Pixels>,
            _: &mut (),
            window: &mut Window,
            _: &mut App,
        ) {
            let Some(id) = id else { return };
            let drawn = self.frame.get() + 1;
            self.frame.set(drawn);
            window.with_element_state(id, |state: Option<Undrawn>, _| {
                let mut guard = state.unwrap_or_else(|| Undrawn {
                    handle: self.handle.clone(),
                    frame: self.frame.clone(),
                    drawn,
                });
                guard.drawn = drawn;
                ((), guard)
            });
        }

        fn paint(
            &mut self,
            _: Option<&GlobalElementId>,
            _: Option<&gpui::InspectorElementId>,
            _: gpui::Bounds<Pixels>,
            _: &mut (),
            _: &mut (),
            _: &mut Window,
            _: &mut App,
        ) {
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_pages_are_new_files_with_the_page() {
        let tmp = tempfile::tempdir().unwrap();
        let a = write_temp_page(tmp.path(), "<p>a</p>").unwrap();
        let b = write_temp_page(tmp.path(), "<p>b</p>").unwrap();
        assert_ne!(a, b);
        assert_eq!(a.parent().unwrap(), tmp.path().join(TEMP_FOLDER));
        assert_eq!(a.extension().unwrap(), "html");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "<p>b</p>");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&a).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn old_temp_pages_are_pruned() {
        let tmp = tempfile::tempdir().unwrap();
        let page = write_temp_page(tmp.path(), "x").unwrap();
        let dir = tmp.path().join(TEMP_FOLDER);
        let other = dir.join("notes.txt");
        std::fs::write(&other, "keep").unwrap();
        // Just under a day later the page stays...
        prune_temp_pages(
            &dir,
            SystemTime::now() + TEMP_MAX_AGE - Duration::from_secs(60),
        );
        assert!(page.exists());
        // ...past that it goes; other files stay.
        prune_temp_pages(
            &dir,
            SystemTime::now() + TEMP_MAX_AGE + Duration::from_secs(60),
        );
        assert!(!page.exists());
        assert!(other.exists());
    }
}
