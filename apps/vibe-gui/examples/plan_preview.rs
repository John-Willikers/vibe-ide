//! A session's Plan tab on a hand-made plan, without a daemon: for
//! screenshots and visual polish (`scripts/plan-tab-shot.sh`).
//!
//! `PLAN_PREVIEW_SCENE` picks what to show: `epic` (an epic with three
//! sub-issues part done, a found task and a change not synced yet),
//! `flip` (the same, then a task ticks after a second: the highlight),
//! `error` (GitHub couldn't be read), `empty` (issues without task lists),
//! `stages` (an Epic session: one sub-issue merged, one in review, one
//! waiting: no edit controls), `noplan` (a session without issues: "No
//! plan yet"), `picker` (＋ Add issue open, two issues ticked), `typed`
//! (the picker with `#77` typed, not in the list), `remove` (× asks
//! "Remove #20…?"), `proposed` (no plan yet, Claude proposed two new
//! issues and an existing one, one filing failed: Generate plan above),
//! `proposals` (the epic with proposals: Update plan in the header),
//! `editprop` (a new proposal's title and body open in Edit), `busy` (no
//! plan yet while Claude is mid-turn: Generate plan disabled).
//! `PLAN_PREVIEW_THEME=light` for the light theme.

use std::time::Duration;

use gpui::prelude::*;
use gpui::{App, Bounds, Entity, TitlebarOptions, Window, WindowBounds, WindowOptions, px, size};
use gpui_component::{ActiveTheme, Root, Theme, ThemeMode};
use vibe_gui::plan_tab::PlanTabView;
use vibe_proto::{
    IssueInfo, IssueList, IssueStage, PlanIssue, PlanProposal, PlanProposalKind, PlanTask,
    SessionPlan, SessionStatus,
};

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
        proposals: Vec::new(),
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

/// The project's open issues, for the picker (#18, #19, #20 are in the
/// plan already: hidden).
fn project_issues() -> IssueList {
    let info = |number: u64, title: &str| IssueInfo {
        number,
        title: title.into(),
        body: String::new(),
        url: format!("https://github.com/acme/app/issues/{number}"),
        open: true,
        labels: Vec::new(),
        parent: None,
        children: Vec::new(),
        blocked_by: Vec::new(),
        plan_thread: None,
        sessions: Vec::new(),
        updated_at: String::new(),
        author: "octocat".into(),
    };
    IssueList {
        project_id: "preview".into(),
        issues: vec![
            info(31, "Plan tab: keyboard shortcuts for the task list"),
            info(
                30,
                "Session-mcp: say which issue a found task belongs to when it is ambiguous",
            ),
            info(
                20,
                "Give issue sessions a plan tool so the agent ticks tasks",
            ),
            info(29, "Flaky: plan push races the first GetSessionPlan"),
            info(27, "Docs: how sessions pick their issues"),
            info(
                19,
                "vibed: build a session's live plan from its GitHub issues",
            ),
            info(25, "Plan tab: collapse closed issues"),
        ],
        fetched_at: 1,
        error: None,
        unavailable: None,
        needs_repo: false,
        viewer: Some("octocat".into()),
    }
}

/// What Claude proposed after Generate plan: two new issues (the second's
/// filing failed) and an existing one.
fn proposals() -> Vec<PlanProposal> {
    vec![
        PlanProposal {
            id: "p1".into(),
            kind: PlanProposalKind::New {
                title: "Plan tab: keyboard shortcuts for the task list".into(),
                body: "## Why\nThe task list is mouse-only.\n\n## Tasks\n- [ ] `j`/`k` move between tasks\n- [ ] `Enter` opens the issue on GitHub\n- [ ] Logic tests for the key map\n".into(),
                labels: vec!["enhancement".into(), "gui".into()],
            },
            reason: Some("The diff adds key handling to plan_tab.rs that no issue covers.".into()),
            error: None,
        },
        PlanProposal {
            id: "p2".into(),
            kind: PlanProposalKind::Existing {
                number: 29,
                title: "Flaky: plan push races the first GetSessionPlan".into(),
            },
            reason: Some("the last two commits fix that race".into()),
            error: None,
        },
        PlanProposal {
            id: "p3".into(),
            kind: PlanProposalKind::New {
                title: "Docs: how Generate plan picks issues".into(),
                body: "## Tasks\n- [ ] A README section\n".into(),
                labels: Vec::new(),
            },
            reason: None,
            error: Some("gh: HTTP 502: Server Error (https://api.github.com/repos/acme/app/issues)".into()),
        },
    ]
}

fn scene(name: &str) -> SessionPlan {
    match name {
        "proposed" | "editprop" => SessionPlan {
            items: Vec::new(),
            proposals: proposals(),
            ..epic()
        },
        "proposals" => SessionPlan {
            proposals: proposals()[..2].to_vec(),
            ..epic()
        },
        "noplan" | "busy" => SessionPlan {
            items: Vec::new(),
            ..epic()
        },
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
                    plan.update(cx, |p, cx| {
                        p.set_editable(true, cx);
                        p.set_claude(true, cx);
                        p.set_status(
                            if name == "busy" {
                                SessionStatus::Working
                            } else {
                                SessionStatus::Idle
                            },
                            cx,
                        );
                        p.preview(scene(&name), cx);
                        match name.as_str() {
                            "editprop" => p.preview_edit_proposal("p1", window, cx),
                            "picker" => {
                                p.preview_picker(project_issues(), vec![29, 25], "", window, cx)
                            }
                            "typed" => {
                                p.preview_picker(project_issues(), vec![], "#77", window, cx)
                            }
                            "remove" => p.preview_remove(20, cx),
                            _ => {}
                        }
                    });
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
