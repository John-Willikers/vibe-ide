//! The HTML viewer: an HTML **string** rendered in a native webview
//! (WebView2 on Windows, WKWebView on macOS, WebKitGTK on Linux X11) inside
//! a gpui panel, via `gpui-webview` (the `webview` cargo feature).
//!
//! The page is sandboxed:
//! - [`sandboxed`] puts a Content-Security-Policy `<meta>` ([`CSP`]) first
//!   in its `<head>`: inline styles, scripts and `data:` images only, so it
//!   can't fetch anything;
//! - navigation is blocked ([`NavGate`]): web and mail links open in the
//!   system browser instead, `target=_blank` too;
//! - no IPC handler; devtools only in debug builds.
//!
//! A native webview draws **over** gpui content in its bounds (popovers,
//! menus, tooltips) and can't be clipped. So keep [`HtmlView`] in a panel
//! with nothing popping over it, and hide it while something does: the
//! owner calls [`HtmlView::set_covered`] around its own modals and menus,
//! and app-wide overlays call [`set_window_covered`] (a view that is part
//! of one, [`HtmlView::in_overlay`], only hides under the others);
//! gpui-component's
//! toasts, dialogs and sheets hide it by themselves. The native view also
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
/// When a `<script>` or the `<body>` comes before the `<head>` (or a
/// document has neither `<head>` nor `<html>` but starts with a doctype),
/// the meta goes in front of everything instead (after the doctype): the
/// HTML parser moves it into the head anyway.
pub fn sandboxed(html: &str) -> String {
    let meta = csp_meta();
    let lower = html.to_ascii_lowercase();
    // Content before the tag we'd inject after: a script ran already, or
    // the parser left the head (a CSP meta in the body is ignored).
    let late =
        |at: usize| lower[..at].contains("<script") || find_tag(&lower[..at], "body").is_some();
    if let Some(at) = find_tag(&lower, "head") {
        let end = tag_end(html, at);
        if !late(at) {
            return format!("{}{meta}{}", &html[..end], &html[end..]);
        }
        return at_top(html, &lower, &meta);
    }
    if let Some(at) = find_tag(&lower, "html") {
        let end = tag_end(html, at);
        if !late(at) {
            return format!("{}<head>{meta}</head>{}", &html[..end], &html[end..]);
        }
        return at_top(html, &lower, &meta);
    }
    if lower.trim_start().starts_with("<!doctype") {
        return at_top(html, &lower, &meta);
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

/// `meta` in front of `html`, after its doctype if it starts with one (a
/// tag before the doctype would put the page in quirks mode).
fn at_top(html: &str, lower: &str, meta: &str) -> String {
    let lead = lower.len() - lower.trim_start().len();
    let at = if lower[lead..].starts_with("<!doctype") {
        tag_end(html, lead)
    } else {
        0
    };
    format!("{}{meta}{}", &html[..at], &html[at..])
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
    /// Our own load of the page (`about:blank` on WebKit, the `data:` URL
    /// WebView2 loads an HTML string as) and in-page `#anchors`: let it.
    Allow,
    /// A web or mail link: block it and open it in the system browser.
    External,
    /// Anything else (`file:`, `javascript:`, custom schemes, a `data:`
    /// document the page opens itself, which would have no CSP): block it.
    Block,
}

/// The navigation rule. WebView2 loads our HTML string as a `data:` URL,
/// WebKit as `about:blank`. So a `data:` URL is allowed only where the
/// engine loads ours that way, and only while that load is pending
/// ([`NavGate::expect_load`]): a page can't navigate to a `data:` document
/// of its own (`location.href = "data:text/html,<script>…"`) and escape the
/// CSP. `about:blank` (WebView2 may report one before our load) doesn't end
/// the pending load.
#[derive(Debug)]
pub struct NavGate {
    own_load: std::cell::Cell<bool>,
    /// The engine loads our page as a `data:` URL (WebView2).
    data_loads: bool,
}

impl Default for NavGate {
    fn default() -> Self {
        Self::for_engine(cfg!(windows))
    }
}

impl NavGate {
    /// A gate for an engine that loads our page as a `data:` URL or not.
    pub fn for_engine(data_loads: bool) -> Self {
        Self {
            own_load: std::cell::Cell::new(false),
            data_loads,
        }
    }

    /// We are about to load a page (build, [`HtmlView::set_html`]).
    pub fn expect_load(&self) {
        self.own_load.set(true);
    }

    /// The rule for a navigation to `url`.
    pub fn decide(&self, url: &str) -> Nav {
        match scheme(url).as_str() {
            "about" => {
                let page = url.split_once('#').map_or(url, |(p, _)| p);
                if page.eq_ignore_ascii_case("about:blank") {
                    Nav::Allow
                } else {
                    Nav::Block
                }
            }
            "data" if self.data_loads && self.own_load.replace(false) => Nav::Allow,
            "http" | "https" | "mailto" => Nav::External,
            _ => Nav::Block,
        }
    }
}

/// Whether a link the page opens in a new window (`target=_blank`,
/// `window.open`) goes to the system browser: web and mail links only.
pub fn opens_externally(url: &str) -> bool {
    matches!(scheme(url).as_str(), "http" | "https" | "mailto")
}

/// `url` for the log: a `data:` URL holds the whole page, so only its start.
#[cfg_attr(not(feature = "webview"), allow(dead_code))]
fn short_url(url: &str) -> String {
    match url.char_indices().nth(80) {
        Some((at, _)) => format!("{}… ({} bytes)", &url[..at], url.len()),
        None => url.to_string(),
    }
}

/// `url`'s scheme, lowercased ("" without one).
fn scheme(url: &str) -> String {
    url.split_once(':')
        .map(|(s, _)| s.to_ascii_lowercase())
        .unwrap_or_default()
}

/// The folder under [`temp_base`] holding "Open in browser" pages.
const TEMP_FOLDER: &str = "vibe-html";
/// Pages older than this are removed when another one is written.
const TEMP_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// A per-user folder for "Open in browser" pages: `$XDG_RUNTIME_DIR` on
/// Linux, else the user's cache dir (`~/.cache`, `%LOCALAPPDATA%`,
/// `~/Library/Caches`), else a `vibe-<uid>` folder in the shared temp dir
/// ([`write_temp_page`] checks we own it).
pub fn temp_base() -> PathBuf {
    if let Some(d) = dirs::runtime_dir().or_else(dirs::cache_dir) {
        return d;
    }
    // SAFETY: getuid has no preconditions.
    #[cfg(unix)]
    let name = format!("vibe-{}", unsafe { libc::getuid() });
    #[cfg(not(unix))]
    let name = "vibe".to_string();
    std::env::temp_dir().join(name)
}

/// Write `page` to a new file `<base>/vibe-html/page-<uuid>.html` and
/// return its path. On unix the folder is `0700` and must be ours (not a
/// symlink, not another user's), the file `0600`. Removes the pages
/// written more than a day ago (the browser has long read them).
pub fn write_temp_page(base: &Path, page: &str) -> std::io::Result<PathBuf> {
    use std::io::Write as _;
    let dir = base.join(TEMP_FOLDER);
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let meta = std::fs::symlink_metadata(&dir)?;
        // SAFETY: getuid has no preconditions.
        let me = unsafe { libc::getuid() };
        if !meta.is_dir() || meta.uid() != me {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{} isn't a folder of this user's", dir.display()),
            ));
        }
        if meta.mode() & 0o077 != 0 {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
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

/// Whether an app-wide overlay is open in `window` ([`set_window_covered`])
/// over a view in `layer` (the overlay it is part of, if any).
pub fn window_covered(layer: Option<&str>, window: &Window, cx: &App) -> bool {
    cx.try_global::<WindowCovers>()
        .and_then(|c| c.0.get(&window.window_handle().window_id()))
        .is_some_and(|keys| covers(keys, layer))
}

/// The layer rule: the open overlay `keys` hide a view in `layer` unless
/// the only one open is that layer itself.
fn covers(keys: &std::collections::BTreeSet<&'static str>, layer: Option<&str>) -> bool {
    keys.iter().any(|k| Some(*k) != layer)
}

/// Whether gpui-component's own window layers show something: a toast, a
/// dialog or a sheet ([`gpui_component::WindowExt`]). Nothing tells a view
/// when these go away, so [`HtmlView`] checks again while one shows
/// ([`RECHECK`]).
fn component_overlay_open(window: &mut Window, cx: &mut App) -> bool {
    use gpui_component::WindowExt as _;
    window.has_active_dialog(cx)
        || window.has_active_sheet(cx)
        || !window.notifications(cx).is_empty()
}

/// How often a page hidden under a toast or dialog checks whether it's gone.
const RECHECK: Duration = Duration::from_millis(250);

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
    /// The app overlay this view is part of ([`HtmlView::in_overlay`]).
    layer: Option<&'static str>,
    #[cfg(feature = "webview")]
    web: Option<native::Native>,
    /// Builds the webview ([`native::start`]) until it is there.
    #[cfg(feature = "webview")]
    starting: Option<gpui::Task<()>>,
    /// Why there is no webview, when there isn't.
    unavailable: Option<SharedString>,
    /// "Open in browser" failed.
    open_error: Option<SharedString>,
    /// Redraws while hidden under a toast or dialog
    /// ([`component_overlay_open`]).
    recheck: Option<gpui::Task<()>>,
}

impl HtmlView {
    /// A viewer showing `html` (a whole document, a fragment or plain text;
    /// see [`sandboxed`]).
    /// The webview itself comes a moment later ([`native::start`]), so this
    /// is fine anywhere: in a click handler, even while rendering.
    pub fn new(html: &str, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let page = sandboxed(html);
        #[cfg(feature = "webview")]
        let unavailable = None;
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
            layer: None,
            #[cfg(feature = "webview")]
            web: None,
            #[cfg(feature = "webview")]
            starting: Some(native::start(window, cx)),
            unavailable,
            open_error: None,
            recheck: None,
        }
    }

    /// This view is part of the app overlay `key` (Settings...): that
    /// overlay's own [`set_window_covered`] doesn't hide it, the others do.
    pub fn in_overlay(mut self, key: &'static str) -> Self {
        self.layer = Some(key);
        self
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
        match write_temp_page(&temp_base(), &self.page) {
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
        let layers = self.embedded() && component_overlay_open(window, cx);
        if layers && self.recheck.is_none() {
            self.recheck = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(RECHECK).await;
                let _ = this.update(cx, |this, cx| {
                    this.recheck = None;
                    cx.notify();
                });
            }));
        }
        // What covers the page (named for the log), if anything.
        let covered_by = if self.covered {
            Some("its owner's overlay")
        } else if layers {
            Some("a toast or dialog")
        } else if window_covered(self.layer, window, cx) {
            Some("an app overlay")
        } else {
            None
        };
        let theme = cx.theme();
        let base = div()
            .id("html-view")
            .size_full()
            .relative()
            .overflow_hidden()
            .bg(theme.background);
        #[cfg(feature = "webview")]
        if let Some(web) = &self.web {
            web.set_shown(covered_by, cx);
            return base.child(web.element()).into_any_element();
        }
        #[cfg(feature = "webview")]
        if self.starting.is_some() {
            return base.into_any_element();
        }
        let _ = covered_by;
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

    use super::{HtmlView, Nav, NavGate, opens_externally, short_url};

    pub(super) struct Native {
        web: Entity<WebView>,
        /// Shared with the [`Undrawn`] guards (weakly): see [`Drawn`].
        handle: Rc<WebViewHandle>,
        /// Bumped by every [`Drawn`] prepaint.
        frame: Rc<Cell<u64>>,
        /// Shared with the navigation handler.
        gate: Rc<NavGate>,
        _links: gpui::Task<()>,
    }

    /// Build an [`HtmlView`]'s webview, in a task of its own: never in the update
    /// (click handler, render) that made the [`HtmlView`].
    ///
    /// WebView2 starts by pumping window messages until it is ready, and
    /// that pump runs gpui's queued foreground tasks too. Any of them that
    /// updates the app while the caller has it borrowed panics, taking the
    /// whole app down (the Markdown "Page" button did, on Windows). So on
    /// Windows the webview is built between two updates, with the app not
    /// borrowed; elsewhere (no pump) in one.
    pub(super) fn start(window: &mut Window, cx: &mut Context<HtmlView>) -> gpui::Task<()> {
        cx.spawn_in(window, async move |this, cx| {
            let made = this.update_in(cx, |v, window, cx| {
                let (builder, parts) = Native::builder(&v.page, cx);
                (v.page.clone(), parts, Build::new(builder, window))
            });
            let Ok((page, parts, build)) = made else {
                return;
            };
            let build = build.outside_update();
            let _ = this.update_in(cx, |v, window, cx| {
                v.starting = None;
                match build.finish(window, cx) {
                    Ok(web) => {
                        log::info!("html view: webview built ({} byte page)", page.len());
                        let native = Native::new(web, parts, cx);
                        // A set_html while it was starting.
                        if v.page != page {
                            native.load(&v.page, cx);
                        }
                        v.web = Some(native);
                    }
                    Err(e) => {
                        log::warn!("html view: no webview: {e:#}");
                        v.unavailable = Some(format!("{e:#}").into());
                    }
                }
                cx.notify();
            });
        })
    }

    /// A webview on its way ([`start`]): [`Build::new`] and
    /// [`Build::finish`] run in updates, [`Build::outside_update`] between
    /// them, with the app not borrowed.
    #[cfg(not(windows))]
    struct Build<'a>(wry::WebViewBuilder<'a>);

    #[cfg(not(windows))]
    impl<'a> Build<'a> {
        fn new(builder: wry::WebViewBuilder<'a>, _: &Window) -> Self {
            Self(builder)
        }

        /// WebKit doesn't pump messages while it starts: nothing to do.
        fn outside_update(self) -> Self {
            self
        }

        fn finish(self, window: &mut Window, cx: &mut App) -> anyhow::Result<WebView> {
            Ok(WebView::build(self.0, window, cx)?)
        }
    }

    #[cfg(windows)]
    enum Build<'a> {
        Start(wry::WebViewBuilder<'a>, anyhow::Result<Parent>),
        Built(anyhow::Result<wry::WebView>),
    }

    #[cfg(windows)]
    impl<'a> Build<'a> {
        fn new(builder: wry::WebViewBuilder<'a>, window: &Window) -> Self {
            // The trait's, not gpui's own `Window::window_handle`.
            let parent = wry::raw_window_handle::HasWindowHandle::window_handle(window)
                .map(|h| Parent(h.as_raw()))
                .map_err(anyhow::Error::from);
            Self::Start(builder, parent)
        }

        /// WebView2 pumps window messages until it is ready, running
        /// gpui's tasks: here they can update the app.
        fn outside_update(self) -> Self {
            match self {
                Self::Start(builder, parent) => {
                    Self::Built(parent.and_then(|p| Ok(builder.build_as_child(&p)?)))
                }
                built => built,
            }
        }

        fn finish(self, window: &mut Window, cx: &mut App) -> anyhow::Result<WebView> {
            match self {
                Self::Built(web) => Ok(WebView::new(web?, window, cx)),
                // Not built outside an update: the pumping way, as before.
                Self::Start(builder, _) => Ok(WebView::build(builder, window, cx)?),
            }
        }
    }

    /// A gpui window's raw handle, for [`wry::WebViewBuilder::build_as_child`]
    /// outside an update (where the [`Window`] can't be borrowed).
    #[cfg(windows)]
    struct Parent(wry::raw_window_handle::RawWindowHandle);

    #[cfg(windows)]
    impl wry::raw_window_handle::HasWindowHandle for Parent {
        fn window_handle(
            &self,
        ) -> Result<wry::raw_window_handle::WindowHandle<'_>, wry::raw_window_handle::HandleError>
        {
            // SAFETY: the HWND of the window the view is in, used right
            // away on the UI thread; build_as_child fails if it has closed.
            Ok(unsafe { wry::raw_window_handle::WindowHandle::borrow_raw(self.0) })
        }
    }

    /// What [`Native::new`] needs from [`Native::builder`].
    pub(super) struct Parts {
        gate: Rc<NavGate>,
        links: async_channel::Receiver<String>,
    }

    impl Native {
        /// The wry builder for `page`: sandboxed navigation, the app's
        /// background.
        fn builder<'a>(page: &str, cx: &App) -> (wry::WebViewBuilder<'a>, Parts) {
            // Links leave the page through this channel: the wry handlers
            // have no gpui context.
            let (tx, rx) = async_channel::unbounded::<String>();
            let tx2 = tx.clone();
            let bg = cx.theme().background.to_rgb();
            let byte = |v: f32| (v.clamp(0., 1.) * 255.).round() as u8;
            let gate = Rc::new(NavGate::default());
            gate.expect_load();
            let handler_gate = gate.clone();
            let builder = wry::WebViewBuilder::new()
                .with_html(page)
                .with_devtools(cfg!(debug_assertions))
                .with_background_color((byte(bg.r), byte(bg.g), byte(bg.b), 255))
                .with_navigation_handler(move |url| match handler_gate.decide(&url) {
                    Nav::Allow => {
                        log::info!("html view: loading {}", short_url(&url));
                        true
                    }
                    Nav::External => {
                        let _ = tx.try_send(url);
                        false
                    }
                    Nav::Block => {
                        log::info!("html view: blocked navigation to {}", short_url(&url));
                        false
                    }
                })
                // target=_blank and window.open.
                .with_new_window_req_handler(move |url, _| {
                    if opens_externally(&url) {
                        let _ = tx2.try_send(url);
                    }
                    wry::NewWindowResponse::Deny
                });
            (builder, Parts { gate, links: rx })
        }

        fn new(web: WebView, parts: Parts, cx: &mut Context<HtmlView>) -> Self {
            let handle = Rc::new(web.handle());
            let web = cx.new(|_| web);
            let rx = parts.links;
            let links = cx.spawn(async move |_, cx| {
                while let Ok(url) = rx.recv().await {
                    log::info!("html view: opening {url} in the browser");
                    cx.update(|cx| cx.open_url(&url));
                }
            });
            Self {
                web,
                handle,
                frame: Rc::new(Cell::new(0)),
                gate: parts.gate,
                _links: links,
            }
        }

        pub(super) fn load(&self, page: &str, cx: &mut App) {
            self.gate.expect_load();
            if let Err(e) = self.web.read(cx).load_html(page) {
                log::warn!("html view: load failed: {e}");
            }
        }

        /// Show the native view, or hide it while `covered_by` something
        /// (a no-op when it already is).
        pub(super) fn set_shown(&self, covered_by: Option<&str>, cx: &mut App) {
            let shown = covered_by.is_none();
            if self.web.read(cx).visible() != shown {
                match covered_by {
                    None => log::info!("html view: shown"),
                    Some(by) => log::info!("html view: hidden under {by}"),
                }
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

// ---- the page kit's theme ----------------------------------------------------

/// The page kit's theme from the app's, so pages match the window.
pub fn theme_from(theme: &gpui_component::Theme) -> vibe_page::Theme {
    let hex = |c: gpui::Hsla| {
        let c = c.to_rgb();
        let byte = |v: f32| (v.clamp(0., 1.) * 255.).round() as u8;
        format!("#{:02x}{:02x}{:02x}", byte(c.r), byte(c.g), byte(c.b))
    };
    let dark = theme.is_dark();
    let base = if dark {
        vibe_page::Theme::dark()
    } else {
        vibe_page::Theme::light()
    };
    vibe_page::Theme {
        bg: hex(theme.background),
        surface: hex(theme.secondary),
        surface_2: hex(theme.muted),
        border: hex(theme.border),
        fg: hex(theme.foreground),
        muted: hex(theme.muted_foreground),
        accent: hex(theme.primary),
        info: hex(theme.info),
        ok: hex(theme.success),
        warn: hex(theme.warning),
        bad: hex(theme.danger),
        dark,
        ..base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `page` with the CSP meta taken out (to compare the rest).
    fn without_csp(page: &str) -> String {
        page.replacen(&csp_meta(), "", 1)
    }

    #[test]
    fn csp_goes_first_in_the_head() {
        let html = "<!DOCTYPE html><html lang=en><HEAD data-x=1><title>t</title>\
                    <script>go()</script></head><body>hi</body></html>";
        let page = sandboxed(html);
        let after_head = page.find("<HEAD data-x=1>").unwrap() + "<HEAD data-x=1>".len();
        assert_eq!(page[after_head..].find(&csp_meta()), Some(0));
        assert!(page.find(&csp_meta()) < page.find("<script>"));
        assert_eq!(without_csp(&page), html);
        assert!(page.contains("default-src 'none'"));
    }

    #[test]
    fn header_is_not_head() {
        let html = "<html><header>top</header><HEAD><title>t</title></HEAD></html>";
        let page = sandboxed(html);
        assert!(page.contains(&format!("<HEAD>{}<title>", csp_meta())));
        assert_eq!(page.matches(&csp_meta()).count(), 1);
        // Only a <header>, no <head>: a new head after <html>.
        let page = sandboxed("<html><header>top</header></html>");
        assert!(page.starts_with(&format!("<html><head>{}</head><header>", csp_meta())));
    }

    #[test]
    fn a_page_without_head_gets_one() {
        let html = "<html><body><p>x</p></body></html>";
        assert_eq!(
            sandboxed(html),
            format!(
                "<html><head>{}</head><body><p>x</p></body></html>",
                csp_meta()
            )
        );
    }

    #[test]
    fn a_script_before_the_head_still_comes_after_the_csp() {
        for html in [
            "<html><script>early()</script><head></head><body></body></html>",
            "<script>early()</script><html><body></body></html>",
            "<!doctype html><title>t</title><script>x()</script><p>y",
            // A <head> after the body: the parser ignores it.
            "<html><body><p>x</p><head></head></body></html>",
        ] {
            let page = sandboxed(html);
            let meta = page.find(&csp_meta()).unwrap();
            assert!(meta < page.find("<script").unwrap_or(usize::MAX), "{page}");
            assert!(meta < page.find("<title").unwrap_or(usize::MAX), "{page}");
            assert!(meta < page.find("<p>").unwrap_or(usize::MAX), "{page}");
            assert_eq!(without_csp(&page), html);
            // In front of everything but a doctype.
            assert!(meta == 0 || page[..meta].eq_ignore_ascii_case("<!doctype html>"));
        }
        assert!(sandboxed("  <!DOCTYPE html><p>x").starts_with("  <!DOCTYPE html><meta"));
    }

    #[test]
    fn fragments_are_wrapped_in_a_document() {
        let page = sandboxed("<table><tr><td>1 < 2</td></tr></table>");
        assert!(page.starts_with("<!doctype html><html><head><meta charset=\"utf-8\">"));
        assert!(page.contains(&csp_meta()));
        assert!(page.ends_with("<body><table><tr><td>1 < 2</td></tr></table></body></html>"));
    }

    #[test]
    fn plain_text_is_escaped_in_a_pre() {
        let page = sandboxed("a < b && c > \"d\"\nline 2");
        assert!(page.contains(&csp_meta()));
        assert!(
            page.contains(">a &lt; b &amp;&amp; c &gt; &quot;d&quot;\nline 2</pre></body></html>")
        );
        assert!(page.contains("<pre style=\"white-space:pre-wrap"));
        // Empty text is a valid (empty) page too.
        assert!(sandboxed("").contains("<body><pre"));
    }

    #[test]
    fn non_ascii_text_keeps_its_bytes() {
        let html = "<html><head><title>Ça va? ✓</title></head></html>";
        assert_eq!(without_csp(&sandboxed(html)), html);
        assert!(sandboxed("naïve ✓").contains("naïve ✓"));
    }

    #[test]
    fn navigation_rules() {
        let gate = NavGate::default();
        for url in ["about:blank", "about:blank#top", "ABOUT:BLANK"] {
            assert_eq!(gate.decide(url), Nav::Allow, "{url}");
        }
        for url in ["https://example.com/", "HTTP://x", "mailto:a@b.c"] {
            assert_eq!(gate.decide(url), Nav::External, "{url}");
            assert!(opens_externally(url));
        }
        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "vibe://x",
            "about:srcdoc",
            "data:text/html,<script>fetch('https://x')</script>",
            "",
            "x",
        ] {
            assert_eq!(gate.decide(url), Nav::Block, "{url}");
            assert!(!opens_externally(url));
        }
    }

    #[test]
    fn only_our_own_load_may_be_a_data_url() {
        // WebView2 loads the HTML string as a data: URL.
        let gate = NavGate::for_engine(true);
        gate.expect_load();
        // An about:blank first doesn't use up the pending load.
        assert_eq!(gate.decide("about:blank"), Nav::Allow);
        assert_eq!(
            gate.decide("data:text/html;charset=utf-8;base64,PHA+"),
            Nav::Allow
        );
        // A data: document the page opens later has no CSP: blocked.
        assert_eq!(
            gate.decide("data:text/html,<script>x()</script>"),
            Nav::Block
        );
        assert_eq!(gate.decide("DATA:text/html,x"), Nav::Block);
        // A blocked or external navigation doesn't end it.
        gate.expect_load();
        assert_eq!(gate.decide("https://example.com/"), Nav::External);
        assert_eq!(gate.decide("javascript:x()"), Nav::Block);
        assert_eq!(gate.decide("data:text/html,page"), Nav::Allow);
        // WebKit loads it as about:blank: data: is never ours there.
        let gate = NavGate::for_engine(false);
        gate.expect_load();
        assert_eq!(gate.decide("about:blank"), Nav::Allow);
        assert_eq!(gate.decide("data:text/html,x"), Nav::Block);
    }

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

    #[cfg(unix)]
    #[test]
    fn the_page_folder_is_private_and_not_a_symlink() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        // A folder someone left open gets tightened to 0700.
        let dir = tmp.path().join(TEMP_FOLDER);
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        write_temp_page(tmp.path(), "x").unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        // A symlink planted in its place is refused.
        let other = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(other.path(), base.path().join(TEMP_FOLDER)).unwrap();
        let err = write_temp_page(base.path(), "x").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read_dir(other.path()).unwrap().count(), 0);
    }

    #[test]
    fn the_page_folder_is_per_user() {
        let base = temp_base();
        assert_ne!(base, std::env::temp_dir());
    }

    #[test]
    fn a_view_in_an_overlay_hides_under_the_others_only() {
        let open = |keys: &[&'static str]| keys.iter().copied().collect();
        // Not in an overlay: any open one hides it.
        assert!(covers(&open(&["settings"]), None));
        assert!(covers(&open(&["app-overlays"]), None));
        assert!(!covers(&open(&[]), None));
        // In Settings: not under Settings itself...
        assert!(!covers(&open(&["settings"]), Some("settings")));
        assert!(!covers(&open(&[]), Some("settings")));
        // ...under the others, with Settings open or not.
        assert!(covers(&open(&["app-overlays"]), Some("settings")));
        assert!(covers(
            &open(&["app-overlays", "settings"]),
            Some("settings")
        ));
    }

    #[test]
    fn the_kit_theme_follows_the_app_theme() {
        let mut app = gpui_component::Theme::default();
        app.colors.background = gpui::rgb(0x102030).into();
        app.colors.danger = gpui::rgb(0xff0000).into();
        let page = theme_from(&app);
        assert_eq!(page.bg, "#102030");
        assert_eq!(page.bad, "#ff0000");
        assert_eq!(page.dark, app.is_dark());
        // What the app has no colour for keeps the kit's default.
        assert!(!page.font.is_empty() && !page.mono.is_empty());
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
