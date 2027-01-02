//! The chat view on a hand-made conversation, without a daemon: for
//! screenshots and visual polish (`scripts/chat-shot.sh`).
//!
//! `CHAT_PREVIEW_SCENE` picks what to show:
//! `done` (first turn), `expanded` (cards and the sub-agent thread open),
//! `streaming` (a second turn running, with Stop), `attach` (composer with
//! an image and a file), `recording`
//! (the mic recording a test tone; set `VIBE_VOICE_FAKE_MIC=1`),
//! `model-download` (the mic with local Whisper's model not downloaded yet:
//! the download prompt; point `VIBE_MODELS_DIR` at an empty dir), `empty`,
//! and the voice steps: `dictate` (records `VIBE_VOICE_FAKE_MIC=file:x.wav`
//! with the local `CHAT_PREVIEW_MODEL`, stops after
//! `CHAT_PREVIEW_STOP_AFTER` seconds and transcribes), `transcribing` /
//! `slow` / `loading` (a step that never ends: its timer runs),
//! `downloading` (a model download in progress), `voice-error`,
//! `cleanup` (a cloud dictation just landed: the Clean up button),
//! `agents` (the Agents tab's list: two background agents at work, two
//! finished), `agent-thread` (one running agent's thread, as a
//! conversation: its thinking, text and one line per tool) and
//! `agent-thread-full` (the same with tool cards), and `media` (tool
//! calls that read a picture, a PDF, an HTML page and an SVG, and a
//! screenshot: previewed inline).

use gpui::prelude::*;
use gpui::{App, Bounds, Entity, TitlebarOptions, Window, WindowBounds, WindowOptions, px, size};
use gpui_component::{ActiveTheme, Root, Theme, ThemeMode};
use vibe_gui::chat::{AgentsView, ChatView, fixture, init};

struct Preview {
    chat: Entity<ChatView>,
    /// The Agents tab instead of the chat (`agents` scenes).
    agents: Option<Entity<AgentsView>>,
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
            .child(match &self.agents {
                Some(a) => a.clone().into_any_element(),
                None => self.chat.clone().into_any_element(),
            })
    }
}

fn apply(scene: &str, c: &mut ChatView, window: &mut Window, cx: &mut Context<ChatView>) {
    let mut events = fixture::first_turn();
    match scene {
        "empty" => return,
        "media" => events = fixture::media_turn(),
        "agents" | "agent-thread" | "agent-thread-full" => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64);
            events = fixture::agents_turn(now);
        }
        "streaming" | "attach" | "recording" | "model-download" | "dictate" | "transcribing"
        | "loading" | "downloading" | "voice-error" | "slow" | "cleanup" => {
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
        "media" => c.preview_scroll_top(cx),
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
        "dictate" => {
            // Records `VIBE_VOICE_FAKE_MIC=file:…` and stops after
            // CHAT_PREVIEW_STOP_AFTER seconds (default 5).
            c.preview_draft("Next:", window, cx);
            c.preview_record(window, cx);
            let secs: f32 = std::env::var("CHAT_PREVIEW_STOP_AFTER")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(5.0);
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs_f32(secs))
                    .await;
                let _ = this.update_in(cx, |c, window, cx| c.preview_record(window, cx));
            })
            .detach();
        }
        "transcribing" | "slow" => {
            c.preview_draft("Also rename the helper to", window, cx);
            c.preview_voice_busy(vibe_voice::job::Step::Transcribing, window, cx);
        }
        "loading" => {
            c.preview_draft("Also rename the helper to", window, cx);
            c.preview_voice_busy(vibe_voice::job::Step::LoadingModel, window, cx);
        }
        "downloading" => {
            let kind = vibe_voice::models::ModelKind::LargeV3Turbo;
            vibe_gui::model_downloads::preview_downloading(
                kind,
                412 * 1024 * 1024,
                3.1 * 1024.0 * 1024.0,
                cx,
            );
            c.preview_voice_download(kind, window, cx);
        }
        "cleanup" => c.preview_dictated(
            "Next: ",
            "hey cloud can you rename the helper in the work tree and open a PR",
            window,
            cx,
        ),
        "agent-thread" => c.preview_open_agent("ag-port", cx),
        "agent-thread-full" => {
            c.preview_open_agent("ag-port", cx);
            c.preview_agent_full(cx);
        }
        "voice-error" => {
            c.preview_draft("Also rename the helper to", window, cx);
            c.preview_voice_error("Voice: Loading the speech model timed out after 60 s", cx);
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
            if let Ok(model) = std::env::var("CHAT_PREVIEW_MODEL") {
                // Local Whisper with this model (from VIBE_MODELS_DIR).
                let mut settings = vibe_gui::settings::Settings::default();
                settings.voice.provider = vibe_voice::VoiceProvider::local(
                    vibe_voice::models::ModelKind::from_id(&model).expect("CHAT_PREVIEW_MODEL"),
                );
                vibe_gui::app_settings::init_with(settings, cx);
            } else if scene == "recording" {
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
                    let agents = scene
                        .starts_with("agent")
                        .then(|| cx.new(|cx| AgentsView::new(chat.clone(), cx)));
                    let preview = cx.new(|_| Preview {
                        chat,
                        agents,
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
