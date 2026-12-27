//! The Send feedback view on a hand-made conversation and report, without
//! a daemon: for screenshots of the issue preview card
//! (`scripts/feedback-shot.sh`).
//!
//! `FEEDBACK_PREVIEW_SCENE` picks what to show: `start` (no conversation
//! yet: the first message's composer), `waiting` (Claude asked a question,
//! no draft yet), `draft` (the proposed issue with Send), `sending`,
//! `error` (gh logged out: the red reason and the Settings link),
//! `logs` ("Include logs" ticked: the redacted `## Logs` section) and
//! `sent` ("Filed as #N" with its link).
//! `FEEDBACK_PREVIEW_THEME=light` for the light theme.

use gpui::prelude::*;
use gpui::{App, Bounds, Entity, TitlebarOptions, Window, WindowBounds, WindowOptions, px, size};
use gpui_component::{ActiveTheme, Root, Theme, ThemeMode};
use vibe_gui::chat::{fixture, init};
use vibe_gui::feedback::FeedbackView;
use vibe_proto::{
    ErrorCode, FeedbackEnvironment, FeedbackIssue, FeedbackKind, FeedbackLogs, FeedbackProposal,
    FeedbackReport, FeedbackSent, SessionInfo, SessionKind, SessionStatus, ViewMode,
};

const SESSION: &str = "fb-preview";
const BODY: &str = "## What happened\n\n\
Switching to a session whose diff has many files (40+) makes the diff view \
flash white for a moment before it draws.\n\n\
## Steps to reproduce\n\n\
1. Open a project with two sessions, one with a large diff.\n\
2. Switch between them quickly with the session tabs.\n\n\
## Expected\n\n\
The diff view keeps the old content until the new one is ready.";
const LOGS: &str = "\n\n## Logs\n\n```\n\
[2026-12-27T10:02:11Z WARN  vibe_gui::diff] diff of 41 files took 812 ms (~/proj)\n\
[2026-12-27T10:02:11Z WARN  vibe_transport] ssh <user>@<ip>: slow reply (640 ms)\n\
```";

struct Preview {
    view: Entity<FeedbackView>,
    scene: String,
    applied: bool,
}

impl Render for Preview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.applied {
            self.applied = true;
            let scene = self.scene.clone();
            let view = self.view.clone();
            window.defer(cx, move |window, cx| {
                view.update(cx, |v, cx| apply(&scene, v, window, cx));
            });
        }
        gpui::div()
            .size_full()
            .relative()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.view.clone())
    }
}

fn session() -> SessionInfo {
    SessionInfo {
        id: SESSION.into(),
        project_id: String::new(),
        title: Some("Feedback: The diff view flickers".into()),
        branch: String::new(),
        worktree_path: "/home/dev/.local/state/vibe/feedback/fb-preview".into(),
        agent: "claude".into(),
        status: SessionStatus::Idle,
        view: ViewMode::Chat,
        files: vec![],
        created_at: 0,
        editing: vec![],
        pending_view: None,
        kind: SessionKind::Feedback,
        issues: Vec::new(),
        warnings: Vec::new(),
    }
}

fn report(with_issue: bool, sent: bool, logs: bool) -> FeedbackReport {
    let body = if logs {
        format!("{BODY}{LOGS}")
    } else {
        BODY.to_string()
    };
    let environment = FeedbackEnvironment {
        client_version: "0.1.0+build.131.4f2a9c1".into(),
        client_os: "windows x86_64".into(),
        vibed_version: "0.1.0+build.131.4f2a9c1".into(),
        protocol: vibe_proto::PROTOCOL_VERSION,
        server_os: "linux".into(),
        server_arch: "x86_64".into(),
    };
    let proposal = FeedbackProposal {
        kind: FeedbackKind::Bug,
        title: "Diff view flickers white when switching to a session with a big diff".into(),
        body: body.clone(),
    };
    let issue = FeedbackIssue {
        title: format!("[Bug] {}", proposal.title),
        body: format!(
            "{body}\n\n## Environment\n\n\
             - Vibe IDE (GUI): {} on {}\n\
             - vibed: {} (protocol {}) on {} {}\n\n\
             <!-- vibe-feedback: bug -->\n",
            environment.client_version,
            environment.client_os,
            environment.vibed_version,
            environment.protocol,
            environment.server_os,
            environment.server_arch,
        ),
        labels: vec!["bug".into()],
    };
    FeedbackReport {
        session_id: SESSION.into(),
        environment,
        proposal: with_issue.then_some(proposal),
        issue: with_issue.then_some(issue),
        sent: sent.then(|| FeedbackSent {
            number: 131,
            url: "https://github.com/John-Willikers/vibe-ide/issues/131".into(),
        }),
        logs: logs.then_some(FeedbackLogs {
            gui_lines: 214,
            vibed_lines: 300,
        }),
    }
}

fn apply(scene: &str, v: &mut FeedbackView, window: &mut Window, cx: &mut Context<FeedbackView>) {
    v.preview_online(cx);
    let mut events = fixture::feedback_turns();
    match scene {
        "start" => {
            v.preview_draft(
                "The diff view flickers when I switch sessions quickly.",
                window,
                cx,
            );
            return;
        }
        "waiting" => events.truncate(5),
        _ => {}
    }
    let entries = fixture::entries(events);
    let (with_issue, sent) = (scene != "waiting", scene == "sent");
    let error = (scene == "error").then(|| {
        (
            ErrorCode::Conflict,
            "GitHub isn't connected on the server: connect it in Settings.".to_string(),
        )
    });
    v.preview(
        session(),
        entries,
        Some(report(with_issue, sent, scene == "logs")),
        scene == "sending",
        error,
        cx,
    );
}

fn main() {
    env_logger::init();
    let scene = std::env::var("FEEDBACK_PREVIEW_SCENE").unwrap_or_else(|_| "draft".into());
    let light = std::env::var("FEEDBACK_PREVIEW_THEME").is_ok_and(|t| t == "light");
    gpui_platform::application()
        .with_assets(gpui_kit_assets::AllAssets)
        .run(move |cx: &mut App| {
            gpui_component::init(cx);
            init(cx);
            Theme::change(
                if light {
                    ThemeMode::Light
                } else {
                    ThemeMode::Dark
                },
                None,
                cx,
            );
            let bounds = Bounds::centered(None, size(px(1280.), px(860.)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Feedback preview".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                move |window, cx| {
                    let view = cx.new(|cx| FeedbackView::new(None, window, cx));
                    let preview = cx.new(|_| Preview {
                        view,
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
