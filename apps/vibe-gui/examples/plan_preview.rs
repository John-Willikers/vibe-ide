//! A session's Plan tab on a hand-made plan, without a daemon: for
//! screenshots and visual polish (`scripts/plan-tab-shot.sh`).
//!
//! `PLAN_PREVIEW_SCENE` picks what to show: `epic` (an epic with three
//! sub-issues part done, a found task and a change not synced yet),
//! `flip` (the same, then a task ticks after a second: the highlight),
//! `error` (GitHub couldn't be read), `empty` (issues without task lists),
//! `stages` (an Epic session: one sub-issue merged, one in review, one
//! waiting).
//! `PLAN_PREVIEW_THEME=light` for the light theme.

use std::time::Duration;

use gpui::prelude::*;
use gpui::{App, Bounds, Entity, TitlebarOptions, Window, WindowBounds, WindowOptions, px, size};
use gpui_component::{ActiveTheme, Root, Theme, ThemeMode};
use vibe_gui::plan_tab::PlanTabView;
use vibe_proto::{IssueStage, PlanIssue, PlanTask, SessionPlan};

struct Preview {
    plan: Entity<PlanTabView>,
}

impl Render for Preview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        gpui::div()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.plan.clone())
    }
}

fn task(text: &str, done: bool, depth: u32) -> PlanTask {
    PlanTask {
        text: text.into(),
        done,
        depth,
        synced: true,
    }
}

fn issue(number: u64, title: &str, parent: Option<u64>, tasks: Vec<PlanTask>) -> PlanIssue {
    PlanIssue {
        number,
        title: title.into(),
        url: format!("https://github.com/acme/app/issues/{number}"),
        open: true,
        parent,
        tasks,
        found: Vec::new(),
        sync_error: None,
        stage: IssueStage::Waiting,
        stage_note: None,
    }
}

/// An epic with three sub-issues, part done.
fn epic() -> SessionPlan {
    let mut parser = issue(
        19,
        "vibed: build a session's live plan from its GitHub issues",
        Some(18),
        vec![
            task(
                "Proto types and messages; bump the protocol version",
                true,
                0,
            ),
            task(
                "Checklist parse/write functions with unit tests (nested lists, `*`/`-` bullets, CRLF)",
                true,
                0,
            ),
            task("`SessionPlan` builder from the session's issues", true, 0),
            task("Single issue", true, 1),
            task("Whole epic, in **dependency order**", true, 1),
            task(
                "Tick/add operations with per-issue serialized GitHub writes",
                false,
                0,
            ),
            task("Push to subscribed clients; periodic refresh", false, 0),
        ],
    );
    parser.found = vec![
        task("Make `fenced` shareable from `vibe_plan::body`", true, 0),
        PlanTask {
            synced: false,
            ..task("Read a single issue with `gh api`", true, 0)
        },
    ];
    parser.sync_error =
        Some("Not saved on GitHub yet (retrying): gh: Service Unavailable (HTTP 503)".into());
    let mut done = issue(
        22,
        "Retire project-plans/*.md in favour of issue-driven plans",
        Some(18),
        vec![task("Update the README", true, 0)],
    );
    done.open = false;
    SessionPlan {
        session_id: "preview".into(),
        items: vec![
            issue(
                18,
                "Issue-driven project plans: a live Plan tab per session",
                None,
                Vec::new(),
            ),
            parser,
            issue(
                20,
                "Give issue sessions a plan tool so the agent ticks tasks",
                Some(18),
                vec![
                    task("`session-mcp` subcommand and its tools", false, 0),
                    task(
                        "Add `--mcp-config` for issue-linked Claude sessions",
                        false,
                        0,
                    ),
                    task(
                        "Manual check: start a session from a [real issue](https://github.com)",
                        false,
                        0,
                    ),
                ],
            ),
            done,
        ],
        updated_at: 1,
        error: None,
        epic: false,
        reading: false,
    }
}

/// [`epic`] as an Epic session: #22 merged, #19 with every box ticked
/// (in review), #20 waiting for its worker.
fn stages() -> SessionPlan {
    let mut plan = epic();
    plan.epic = true;
    for i in &mut plan.items {
        match i.number {
            19 => {
                i.stage = IssueStage::Building;
                i.sync_error = None;
                for t in i.tasks.iter_mut().chain(&mut i.found) {
                    t.done = true;
                    t.synced = true;
                }
            }
            22 => {
                i.open = true;
                i.stage = IssueStage::Merged;
                i.stage_note =
                    Some("Reviewer: approve; the README wording could be tighter.".into());
            }
            _ => {}
        }
    }
    plan
}

fn scene(name: &str) -> SessionPlan {
    match name {
        "error" => SessionPlan {
            error: Some("Couldn't read #19 from GitHub: GitHub isn't connected on the server: connect it in Settings.".into()),
            ..epic()
        },
        "empty" => SessionPlan {
            items: vec![issue(7, "Fix the typo in the footer", None, Vec::new())],
            ..epic()
        },
        "stages" => stages(),
        _ => epic(),
    }
}

fn main() {
    env_logger::init();
    let name = std::env::var("PLAN_PREVIEW_SCENE").unwrap_or_else(|_| "epic".into());
    let light = std::env::var("PLAN_PREVIEW_THEME").is_ok_and(|t| t == "light");
    gpui_platform::application()
        .with_assets(gpui_kit_assets::AllAssets)
        .run(move |cx: &mut App| {
            gpui_component::init(cx);
            Theme::change(
                if light {
                    ThemeMode::Light
                } else {
                    ThemeMode::Dark
                },
                None,
                cx,
            );
            let bounds = Bounds::centered(None, size(px(1100.), px(820.)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Plan preview".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                move |window, cx| {
                    let plan =
                        cx.new(|cx| PlanTabView::new(None, "preview".into(), "preview".into(), cx));
                    plan.update(cx, |p, cx| p.preview(scene(&name), cx));
                    if name == "flip" {
                        let view = plan.clone();
                        cx.spawn(async move |cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(1200))
                                .await;
                            let mut next = epic();
                            next.items[1].tasks[5].done = true;
                            next.items[1].tasks[5].synced = false;
                            view.update(cx, |p, cx| p.preview(next, cx));
                        })
                        .detach();
                    }
                    let preview = cx.new(|_| Preview { plan });
                    cx.new(|cx| Root::new(preview, window, cx))
                },
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}
