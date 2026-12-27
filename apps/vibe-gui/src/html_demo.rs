//! `vibe-gui --html-demo`: a window with a sample page in an
//! [`HtmlView`] panel, for checking the HTML viewer by hand (a hidden,
//! dev-only flag; it needs no daemon). The page has a table, CSS
//! gradients and a JS animation, tries a `fetch()` to the network (the CSP
//! must block it) and has links (they must open in the system browser).
//! The toolbar covers the panel with a modal, stops drawing it, swaps the
//! page and opens it in the browser.
//!
//! `VIBE_HTML_DEMO_AUTO=1` steps through those by itself every 4 seconds
//! (scripts/html-demo-shot.sh takes a screenshot of each step).

use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    App, Bounds, Context, Entity, SharedString, TitlebarOptions, Window, WindowBounds,
    WindowOptions, div, px, size,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme, Root, Sizable as _, h_flex, v_flex};

use crate::html_view::HtmlView;

/// The sample page: table, gradients, a JS animation, a network fetch and
/// links.
pub const SAMPLE_PAGE: &str = r##"<!doctype html>
<html lang="en"><head><title>Vibe HTML viewer demo</title>
<style>
html{min-height:100%}
body{min-height:100vh;box-sizing:border-box;margin:0;padding:20px;color:#fff;
  font:14px/1.5 system-ui,sans-serif;
  background:linear-gradient(135deg,#1e3c72 0%,#2a5298 45%,#7b2ff7 100%)}
h1{margin:0 0 12px;font-size:22px;background:linear-gradient(90deg,#ffd86f,#fc6262);
  -webkit-background-clip:text;background-clip:text;color:transparent}
table{border-collapse:collapse;background:#0003;margin:8px 0}
th,td{border:1px solid #fff6;padding:4px 12px;text-align:left}
th{background:linear-gradient(#fff3,#fff1)}
.row{display:flex;gap:16px;align-items:center;margin:10px 0}
#ball{width:28px;height:28px;border-radius:50%;
  background:radial-gradient(circle at 30% 30%,#fff,#00e5a0 60%,#007a55)}
#track{position:relative;width:260px;height:28px;background:#0003;border-radius:14px}
.ok{color:#7dffb0}.bad{color:#ff8a8a}
a{color:#ffd86f}
</style></head><body>
<h1>HTML string in a Vibe panel</h1>
<table>
<tr><th>Check</th><th>Expected</th><th>Seen</th></tr>
<tr><td>Table + CSS gradients</td><td>rendered</td><td class="ok">you're looking at it</td></tr>
<tr><td>JS animation</td><td>ball moves</td><td id="ticks">0 frames</td></tr>
<tr><td>fetch() to the network</td><td>blocked by the CSP</td><td id="fetch">pending</td></tr>
<tr><td>CSP violation</td><td>reported</td><td id="csp">none yet</td></tr>
</table>
<div class="row"><div id="track"><div id="ball" style="position:absolute;left:0"></div></div></div>
<p>Links open in the system browser, not here:
<a href="https://example.com/">example.com</a> ·
<a href="https://example.org/" target="_blank">example.org (new window)</a> ·
<a href="mailto:someone@example.com">mail</a> ·
<a href="#bottom">#bottom (stays)</a></p>
<p>A data: page would have no CSP, so it's blocked:
<a href="data:text/html,<h1>escaped the CSP</h1>">data: link</a></p>
<p id="bottom" style="opacity:.7">Page loaded at <span id="at"></span>.</p>
<script>
document.getElementById('at').textContent = new Date().toLocaleTimeString();
let n = 0;
(function step(){
  n++;
  const x = (Math.sin(n / 30) + 1) / 2 * 232;
  document.getElementById('ball').style.left = x + 'px';
  document.getElementById('ticks').textContent = n + ' frames';
  requestAnimationFrame(step);
})();
document.addEventListener('securitypolicyviolation', e => {
  const c = document.getElementById('csp');
  c.textContent = e.violatedDirective + ' ' + e.blockedURI;
  c.className = 'ok';
});
fetch('https://example.com/', {mode: 'no-cors'})
  .then(r => { const f = document.getElementById('fetch');
               f.textContent = 'ALLOWED (' + r.type + ')'; f.className = 'bad'; })
  .catch(e => { const f = document.getElementById('fetch');
                f.textContent = 'blocked: ' + e; f.className = 'ok'; });
</script>
</body></html>"##;

/// A second page, for "Swap page": a fragment (no `<html>`/`<head>`).
const FRAGMENT_PAGE: &str = "<h2 style=\"font-family:sans-serif\">A fragment</h2>\
    <p style=\"font-family:sans-serif\">No &lt;head&gt; here: the viewer wrapped it \
    in a document with the CSP.</p>";

struct Demo {
    view: Entity<HtmlView>,
    /// The modal over the panel.
    modal: bool,
    /// The panel is drawn.
    panel: bool,
    /// Showing [`FRAGMENT_PAGE`].
    swapped: bool,
    step: SharedString,
    _auto: Option<gpui::Task<()>>,
}

impl Demo {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let view = cx.new(|cx| HtmlView::new(SAMPLE_PAGE, window, cx));
        let auto = std::env::var_os("VIBE_HTML_DEMO_AUTO")
            .is_some_and(|v| v == "1")
            .then(|| {
                cx.spawn(async move |this, cx| {
                    for step in 1..=4u8 {
                        cx.background_executor().timer(Duration::from_secs(4)).await;
                        let ok = this.update(cx, |d: &mut Demo, cx| {
                            match step {
                                1 => d.set_modal(true, cx),
                                2 => {
                                    d.set_modal(false, cx);
                                    d.panel = false;
                                }
                                3 => d.panel = true,
                                _ => d.swap(cx),
                            }
                            d.step = format!("auto step {step}").into();
                            eprintln!("html-demo: step {step}");
                            cx.notify();
                        });
                        if ok.is_err() {
                            return;
                        }
                    }
                })
            });
        Self {
            view,
            modal: false,
            panel: true,
            swapped: false,
            step: "".into(),
            _auto: auto,
        }
    }

    fn set_modal(&mut self, open: bool, cx: &mut Context<Self>) {
        self.modal = open;
        // The modal sits on the panel: the webview must not draw over it.
        self.view.update(cx, |v, cx| v.set_covered(open, cx));
        cx.notify();
    }

    fn swap(&mut self, cx: &mut Context<Self>) {
        self.swapped = !self.swapped;
        let page = if self.swapped {
            FRAGMENT_PAGE
        } else {
            SAMPLE_PAGE
        };
        self.view.update(cx, |v, cx| v.set_html(page, cx));
    }
}

impl Render for Demo {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let embedded = self.view.read(cx).embedded();
        let toolbar = h_flex()
            .gap_2()
            .p_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                Button::new("demo-modal")
                    .small()
                    .label("Cover with a modal")
                    .on_click(cx.listener(|this, _, _, cx| this.set_modal(true, cx))),
            )
            .child(
                Button::new("demo-panel")
                    .small()
                    .label(if self.panel {
                        "Stop drawing the panel"
                    } else {
                        "Draw the panel"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.panel = !this.panel;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("demo-swap")
                    .small()
                    .label("Swap page")
                    .on_click(cx.listener(|this, _, _, cx| this.swap(cx))),
            )
            .child(
                Button::new("demo-browser")
                    .small()
                    .label("Open in browser")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.view.update(cx, |v, cx| v.open_in_browser(cx))
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "{} {}",
                        if embedded {
                            "embedded webview"
                        } else {
                            "no webview (fallback)"
                        },
                        self.step
                    )),
            );
        let sidebar = v_flex()
            .w(px(200.))
            .h_full()
            .p_3()
            .gap_2()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(div().text_sm().child("gpui sidebar"))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("The page on the right is a native webview inside a gpui panel."),
            );
        let panel = div().flex_1().min_w_0().h_full().p_3().child(
            div()
                .size_full()
                .border_1()
                .border_color(theme.border)
                .rounded_md()
                .overflow_hidden()
                .when(self.panel, |el| el.child(self.view.clone()))
                .when(!self.panel, |el| {
                    el.flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme.muted_foreground)
                        .child("(panel not drawn: the webview must be gone)")
                }),
        );
        let modal = self.modal.then(|| {
            let card = crate::modal::card(
                380.,
                "A gpui modal",
                Some("The webview hides while this is open, so it can't draw over it.".into()),
                cx,
            )
            .child(
                h_flex().justify_end().child(
                    Button::new("demo-modal-close")
                        .small()
                        .primary()
                        .label("Close")
                        .on_click(cx.listener(|this, _, _, cx| this.set_modal(false, cx))),
                ),
            );
            crate::modal::modal(
                "demo-modal-scrim",
                card,
                |this: &mut Self, _, cx| this.set_modal(false, cx),
                cx,
            )
        });
        v_flex()
            .size_full()
            .relative()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(toolbar)
            .child(h_flex().flex_1().min_h_0().child(sidebar).child(panel))
            .children(modal)
    }
}

/// Open the demo window. Blocks until it closes.
pub fn run() {
    crate::html_view::application()
        .with_assets(gpui_kit_assets::AllAssets)
        .run(|cx: &mut App| {
            gpui_component::init(cx);
            crate::fonts::init(cx);
            let bounds = Bounds::centered(None, size(px(1200.), px(760.)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Vibe IDE: HTML viewer demo".into()),
                        ..Default::default()
                    }),
                    app_id: Some("vibe-ide".into()),
                    ..Default::default()
                },
                |window, cx| {
                    let demo = cx.new(|cx| Demo::new(window, cx));
                    cx.new(|cx| Root::new(demo, window, cx))
                },
            )
            .detach_and_log_err(cx);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            cx.activate(true);
        });
}
