//! The chat view on a hand-made conversation, without a daemon: for
//! screenshots and visual polish (`scripts/chat-shot.sh`).
//!
//! `CHAT_PREVIEW_SCENE` picks what to show:
//! `done` (first turn), `expanded` (cards and the sub-agent thread open),
//! `streaming` (a second turn running, with Stop), `attach` (composer with
//! an image and a file), `recording`
//! (the mic recording a test tone; set `VIBE_VOICE_FAKE_MIC=1`),
//! `model-download` (the mic with local Whisper's model not downloaded yet:
//! the download prompt; point `VIBE_MODELS_DIR` at an empty dir), `empty`.

use gpui::prelude::*;
use gpui::{App, Bounds, Entity, TitlebarOptions, Window, WindowBounds, WindowOptions, px, size};
use gpui_component::{ActiveTheme, Root, Theme, ThemeMode};
use vibe_gui::chat::{ChatView, fixture, init};

struct Preview {
    chat: Entity<ChatView>,
    scene: String,
    applied: bool,
}

impl Render for Preview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.applied {
            self.applied = true;
            let scene = self.scene.clone();
            let chat = self.chat.clone();
            window.defer(cx, move |window, cx| {
                chat.update(cx, |c, cx| apply(&scene, c, window, cx));
            });
        }
        gpui::div()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.chat.clone())
    }
}

fn apply(scene: &str, c: &mut ChatView, window: &mut Window, cx: &mut Context<ChatView>) {
    let mut events = fixture::first_turn();
    match scene {
        "empty" => return,
        "streaming" | "attach" | "recording" | "model-download" => {
            events.extend(fixture::second_turn_streaming())
        }
        _ => {}
    }
    c.preview_load(fixture::entries(events), cx);
    match scene {
        "expanded" => {
            for k in ["tool:t-bash1", "sub:t-task", "tool:t-edit"] {
                c.preview_expand(k, cx);
            }
            c.preview_scroll_top(cx);
        }
        "attach" => {
            c.preview_attach("screenshot.png", fixture::demo_png(480, 300), cx);
            c.preview_attach("pasted-1.png", fixture::demo_png(200, 200), cx);
            c.preview_attach("ci-log.txt", b"error: test failed\n".to_vec(), cx);
            c.preview_draft(
                "Here's the failing run, can you also check the flaky one?",
                window,
                cx,
            );
        }
        "recording" | "model-download" => {
            c.preview_draft("Also rename the helper to", window, cx);
            c.preview_record(window, cx);
        }
        _ => {}
    }
}

fn main() {
    env_logger::init();
    let scene = std::env::var("CHAT_PREVIEW_SCENE").unwrap_or_else(|_| "done".into());
    gpui_platform::application()
        .with_assets(gpui_kit_assets::AllAssets)
        .run(move |cx: &mut App| {
            gpui_component::init(cx);
            init(cx);
            if scene == "recording" {
                // Records without needing local Whisper's model on disk
                // (nothing is transcribed in the shot).
                let mut settings = vibe_gui::settings::Settings::default();
                settings.voice.provider = vibe_voice::VoiceProvider::openai();
                vibe_gui::app_settings::init_with(settings, cx);
            }
            Theme::change(ThemeMode::Dark, None, cx);
            let bounds = Bounds::centered(None, size(px(1200.), px(900.)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Chat preview".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                move |window, cx| {
                    let chat = cx.new(|cx| {
                        ChatView::new("preview".into(), fixture::WORKTREE.into(), None, false, cx)
                    });
                    let preview = cx.new(|_| Preview {
                        chat,
                        scene,
                        applied: false,
                    });
                    cx.new(|cx| Root::new(preview, window, cx))
                },
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}
