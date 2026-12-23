//! A composer with its sketch pad open on a hand-drawn level layout, for
//! screenshots (`scripts/sketch-shot.sh`). `SKETCH_PREVIEW_SCENE`: `pad`
//! (the pad open, the default), `composer` (closed, the 🎨 button) or
//! `attached` (the drawing exported and attached, as Attach does).
//! `SKETCH_PREVIEW_PNG=path` also writes the exported PNG there.

use gpui::prelude::*;
use gpui::{App, Bounds, Entity, TitlebarOptions, Window, WindowBounds, WindowOptions, px, size};
use gpui_component::{ActiveTheme, Root};
use vibe_gui::chat::sketch::model::{COLORS, Kind, Scene, Shape, Size, pt, render_png};
use vibe_gui::chat::{Composer, ComposerOptions, init};

struct Preview {
    composer: Entity<Composer>,
}

impl Render for Preview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        gpui::div()
            .size_full()
            .flex()
            .flex_col()
            .justify_end()
            .p_6()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.composer.clone())
    }
}

fn demo() -> Scene {
    let mut s = Scene::default();
    let mut add = |kind, color: u32, size| s.add(Shape { kind, color, size });
    add(
        Kind::Rect(pt(80., 80.), pt(380., 300.), false),
        COLORS[0],
        Size::Medium,
    );
    add(
        Kind::Rect(pt(560., 120.), pt(820., 320.), true),
        COLORS[6],
        Size::Medium,
    );
    add(
        Kind::Ellipse(pt(200., 160.), pt(260., 220.), true),
        COLORS[2],
        Size::Small,
    );
    add(
        Kind::Arrow(pt(380., 190.), pt(560., 220.)),
        COLORS[0],
        Size::Large,
    );
    add(
        Kind::Pen(
            (0..60)
                .map(|i| {
                    let t = i as f32 / 59.;
                    pt(120. + 600. * t, 420. + 30. * (t * 12.).sin())
                })
                .collect(),
        ),
        COLORS[5],
        Size::Medium,
    );
    add(
        Kind::Text(pt(96., 92.), "Spawn room".into()),
        COLORS[0],
        Size::Medium,
    );
    add(
        Kind::Text(pt(580., 132.), "Boss".into()),
        COLORS[8],
        Size::Large,
    );
    add(
        Kind::Text(pt(400., 150.), "door".into()),
        COLORS[3],
        Size::Small,
    );
    add(
        Kind::Text(pt(120., 470.), "river (slows the player)".into()),
        COLORS[5],
        Size::Small,
    );
    s
}

fn main() {
    env_logger::init();
    let scene = std::env::var("SKETCH_PREVIEW_SCENE").unwrap_or_else(|_| "pad".into());
    if let Ok(path) = std::env::var("SKETCH_PREVIEW_PNG") {
        std::fs::write(path, render_png(&demo(), 960., 560.).expect("render")).expect("write");
    }
    gpui_platform::application()
        .with_assets(gpui_kit_assets::AllAssets)
        .run(move |cx: &mut App| {
            gpui_component::init(cx);
            init(cx);
            let bounds = Bounds::centered(None, size(px(1400.), px(900.)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Sketch preview".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                move |window, cx| {
                    let composer = cx.new(|cx| {
                        let mut c = Composer::new(
                            ComposerOptions {
                                placeholder: "Message Claude…".into(),
                                ..ComposerOptions::default()
                            },
                            cx,
                        );
                        match scene.as_str() {
                            "pad" => c.preview_sketch(demo(), cx),
                            "attached" => c.add_attachment(
                                "sketch-1.png".into(),
                                render_png(&demo(), 960., 560.).expect("render"),
                                cx,
                            ),
                            _ => {}
                        }
                        c
                    });
                    let preview = cx.new(|_| Preview { composer });
                    cx.new(|cx| Root::new(preview, window, cx))
                },
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}
