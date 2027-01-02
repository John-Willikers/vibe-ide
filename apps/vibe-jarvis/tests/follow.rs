//! The GUI follows Jarvis: what `start_session`, `start_plan` and
//! `start_issue_work` start is sent to the GUIs watching the pipe as an
//! `Event::Follow` (nothing on a failure; with no GUI watching nothing is
//! sent and none is started), and Jarvis's result says it's on screen only
//! when a GUI answered that it switched. Unix only: so is the daemon.
#![cfg(unix)]

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use serde_json::json;
use tokio::sync::mpsc;
use vibe_client::jarvis::{DebugKind, Event, Follow, FollowOutcome, Link, OpenProject, Request};
use vibe_jarvis::{actions, dispatch, plan};
use vibe_proto::{ClientMsg, IssueInfo, IssueList, ServerMsg, SessionKind};

/// A fake GUI on the pipe: every `Follow` goes to the returned channel,
/// answered with what `answer` holds then (`None`: no answer, like an
/// older GUI).
async fn fake_gui(
    endpoint: &Path,
    answer: Arc<Mutex<Option<FollowOutcome>>>,
) -> mpsc::UnboundedReceiver<Follow> {
    let mut link = Link::connect(endpoint).await.unwrap();
    link.send(&Request::Subscribe).await.unwrap();
    assert!(matches!(link.next().await.unwrap(), Some(Event::Panel(_))));
    let (tx, rx) = mpsc::unbounded_channel();
    let (mut r, mut w) = link.split();
    tokio::spawn(async move {
        while let Ok(Some(ev)) = r.next().await {
            let Event::Follow(f) = ev else { continue };
            let outcome = *answer.lock().unwrap();
            if let Some(outcome) = outcome {
                let _ = w
                    .send(&Request::Followed {
                        id: f.id,
                        outcome,
                        gui: "fake-gui".into(),
                        why: if outcome == FollowOutcome::Noticed {
                            "typed 2 s ago".into()
                        } else {
                            String::new()
                        },
                    })
                    .await;
            }
            if tx.send(*f).is_err() {
                break;
            }
        }
    });
    rx
}

async fn next_follow(rx: &mut mpsc::UnboundedReceiver<Follow>) -> Follow {
    tokio::time::timeout(T, rx.recv())
        .await
        .expect("a Follow event")
        .expect("the fake GUI is gone")
}

async fn no_follow(rx: &mut mpsc::UnboundedReceiver<Follow>) {
    if let Ok(Some(f)) = tokio::time::timeout(Duration::from_millis(400), rx.recv()).await {
        panic!("unexpected follow: {f:?}");
    }
}

fn follow_logged(jarvis: &vibe_jarvis::app::Jarvis, line: &str) -> bool {
    jarvis
        .hub
        .panel()
        .debug
        .iter()
        .any(|d| d.kind == DebugKind::Action && d.text == line)
}

const ON_SCREEN: &str = "(On screen: Vibe IDE switched to it.";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sessions_and_plan_threads_are_shown_in_the_gui_watching() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_echo_agent(&tmp.path().join("srv"));
    let _daemon = Daemon::start(&state).await;
    let mut cfg = app_config(tmp.path(), vec![local_host("box", "server-1", &state)]);
    // A GUI to start: never started for a follow.
    let started = tmp.path().join("gui-started");
    let gui = tmp.path().join("fake-gui");
    std::fs::write(&gui, format!("#!/bin/sh\ntouch {}\n", started.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&gui, std::fs::Permissions::from_mode(0o755)).unwrap();
    cfg.gui = Some(gui);
    let endpoint = cfg.endpoint.clone();
    let (jarvis, _ui) = start_app(cfg).await;
    all_up(&jarvis).await;
    let slot = jarvis.pool.find(Some("box")).unwrap().remove(0);
    let r = slot
        .request(ClientMsg::CreateProject {
            name: "demo-app".into(),
        })
        .await
        .unwrap();
    let ServerMsg::ProjectOpened(project) = r else {
        panic!("{r:?}")
    };

    // No GUI watching: started all the same, nothing shown, none launched.
    let (text, err) = brain_tool(
        &jarvis,
        actions::START_SESSION,
        json!({"project": "demo-app", "prompt": "fix the tray icon"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(!text.contains("On screen"), "{text}");
    assert!(follow_logged(
        &jarvis,
        "follow start_session: skipped, no Vibe IDE watching"
    ));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!started.exists(), "a GUI was started for a follow");

    // A GUI watching that follows.
    let answer = Arc::new(Mutex::new(Some(FollowOutcome::Switched)));
    let mut follows = fake_gui(&endpoint, answer.clone()).await;
    wait_for("the GUI watching", || jarvis.hub.watchers() > 0).await;
    let before: Vec<String> = slot.lock().sessions.keys().cloned().collect();
    let (text, err) = brain_tool(
        &jarvis,
        actions::START_SESSION,
        json!({"project": "demo-app", "prompt": "add a tray menu"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(text.starts_with("Started \""), "{text}");
    assert!(text.contains(ON_SCREEN), "{text}");
    assert!(text.contains("\"It's up on your screen.\""), "{text}");
    let f = next_follow(&mut follows).await;
    let new_id = slot
        .lock()
        .sessions
        .keys()
        .find(|k| !before.contains(k))
        .cloned()
        .expect("the new session");
    assert_eq!(
        f.open,
        OpenProject {
            host: "box".into(),
            project: project.id.clone(),
            session: Some(new_id.clone()),
            ..Default::default()
        }
    );
    assert!(f.what.starts_with("the session \""), "{}", f.what);
    assert!(follow_logged(&jarvis, "follow start_session: switched"));
    assert!(!started.exists());

    // A failure: nothing to show.
    let (text, err) = brain_tool(
        &jarvis,
        actions::START_SESSION,
        json!({"project": "no-such-project"}),
    )
    .await;
    assert!(err, "{text}");
    no_follow(&mut follows).await;

    // A Plan thread: shown the moment it exists, its id in the event.
    let (text, err) = brain_tool(
        &jarvis,
        plan::START_PLAN,
        json!({"project": "demo-app", "prompt": "plan out the tray icon states"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(text.contains(ON_SCREEN), "{text}");
    let f = next_follow(&mut follows).await;
    let tid = jarvis.plans.current().expect("a current thread").thread_id;
    assert_eq!(
        f.open,
        OpenProject {
            host: "box".into(),
            project: project.id.clone(),
            plan_thread: Some(tid.clone()),
            ..Default::default()
        }
    );
    assert!(f.what.starts_with("the Plan thread \""), "{}", f.what);
    assert_eq!(
        slot.lock().sessions.get(&tid).map(|s| s.kind.clone()),
        Some(SessionKind::Plan)
    );

    // The user was busy in the GUI: a notice there, so nothing is said to
    // be on screen.
    *answer.lock().unwrap() = Some(FollowOutcome::Noticed);
    let (text, err) = brain_tool(
        &jarvis,
        plan::PLAN_SAY,
        json!({"words": "and the menu too"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(!text.contains("On screen"), "{text}");
    assert!(text.contains("shows a notice for it"), "{text}");
    let f = next_follow(&mut follows).await;
    assert_eq!(f.open.plan_thread.as_deref(), Some(tid.as_str()));
    assert!(follow_logged(&jarvis, "follow plan_say: noticed"));

    // Already shown (or Follow Jarvis off): skipped, nothing said.
    *answer.lock().unwrap() = Some(FollowOutcome::Skipped);
    let (text, _) = brain_tool(&jarvis, plan::PLAN_SAY, json!({"words": "and icons"})).await;
    assert!(
        !text.contains("On screen") && !text.contains("notice"),
        "{text}"
    );
    next_follow(&mut follows).await;

    // An older GUI that doesn't answer: nothing said, and the wait is short.
    *answer.lock().unwrap() = None;
    let t0 = std::time::Instant::now();
    let (text, err) = brain_tool(
        &jarvis,
        actions::START_SESSION,
        json!({"project": "demo-app"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(!text.contains("On screen"), "{text}");
    assert!(t0.elapsed() < Duration::from_secs(10));
    next_follow(&mut follows).await;
    assert!(follow_logged(&jarvis, "follow start_session: no answer"));
    assert!(!started.exists());
}

fn issue(number: u64, title: &str, children: Vec<u64>, parent: Option<u64>) -> IssueInfo {
    IssueInfo {
        number,
        title: title.into(),
        body: format!("## Why\n{title}.\n\n## Tasks\n- [ ] Do it"),
        url: format!("https://github.com/me/demo-app/issues/{number}"),
        open: true,
        labels: vec![],
        parent,
        children,
        blocked_by: vec![],
        plan_thread: None,
        sessions: vec![],
        updated_at: "2027-01-02T10:00:00Z".into(),
        author: "me".into(),
    }
}

/// The project's issue cache in daemon `state` (no GitHub here).
fn seed_issues(state: &Path, project_id: &str) {
    let list = IssueList {
        project_id: project_id.into(),
        issues: vec![
            issue(12, "Fix the tray icon", vec![], None),
            issue(20, "Jarvis epic", vec![21, 22], None),
            issue(21, "Jarvis hands", vec![], Some(20)),
            issue(22, "Jarvis ears", vec![], Some(20)),
        ],
        fetched_at: 1,
        error: None,
        unavailable: None,
        needs_repo: false,
        viewer: Some("me".into()),
    };
    let dir = state.join("plans").join(project_id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("issues.json"),
        serde_json::to_vec_pretty(&list).unwrap(),
    )
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn issue_work_shows_its_session_and_an_epic_its_plan_tab() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_echo_agent(&tmp.path().join("srv"));
    let _daemon = Daemon::start(&state).await;
    let cfg = app_config(tmp.path(), vec![local_host("box", "server-1", &state)]);
    let endpoint = cfg.endpoint.clone();
    let (jarvis, _ui) = start_app(cfg).await;
    all_up(&jarvis).await;
    let slot = jarvis.pool.find(Some("box")).unwrap().remove(0);
    let r = slot
        .request(ClientMsg::CreateProject {
            name: "demo-app".into(),
        })
        .await
        .unwrap();
    let ServerMsg::ProjectOpened(project) = r else {
        panic!("{r:?}")
    };
    seed_issues(&state, &project.id);
    jarvis.pool.refresh(&slot).await;
    let answer = Arc::new(Mutex::new(Some(FollowOutcome::Switched)));
    let mut follows = fake_gui(&endpoint, answer).await;
    wait_for("the GUI watching", || jarvis.hub.watchers() > 0).await;

    // One issue: its session.
    let (text, err) = brain_tool(
        &jarvis,
        dispatch::START_ISSUE_WORK,
        json!({"project": "demo-app", "issues": [12]}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(text.contains(ON_SCREEN), "{text}");
    let f = next_follow(&mut follows).await;
    let sid = f.open.session.clone().expect("a session");
    let s = slot.lock().sessions.get(&sid).cloned().expect("listed");
    assert_eq!(s.issues, [12]);
    assert!(!f.open.session_plan);
    assert_eq!(f.open.host, "box");
    assert_eq!(f.open.project, project.id);

    // The epic: its coordinator session, on its Plan tab.
    let (text, err) = brain_tool(
        &jarvis,
        dispatch::START_ISSUE_WORK,
        json!({"project": "demo-app", "issues": [20]}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(text.contains("(an Epic coordinator session)"), "{text}");
    let f = next_follow(&mut follows).await;
    assert!(f.open.session_plan, "{f:?}");
    assert!(f.what.starts_with("the Epic session \""), "{}", f.what);
    let sid = f.open.session.clone().expect("a session");
    // (An Epic session's plan: its children, then the epic.)
    let issues = slot.lock().sessions.get(&sid).map(|s| s.issues.clone());
    assert!(
        issues.as_ref().is_some_and(|i| i.contains(&20)),
        "{issues:?}"
    );

    // An issue that can't start: no follow.
    let (text, err) = brain_tool(
        &jarvis,
        dispatch::START_ISSUE_WORK,
        json!({"project": "no-such-project", "issues": [12]}),
    )
    .await;
    assert!(err, "{text}");
    no_follow(&mut follows).await;
}

fn confirmation_in(text: &str) -> String {
    let at = text.find("confirm with id \"").expect("a confirmation id") + 17;
    text[at..].split('"').next().unwrap().to_string()
}

fn draft(title: &str) -> vibe_proto::IssueDraft {
    vibe_proto::IssueDraft {
        id: String::new(),
        parent: None,
        size: vibe_proto::DraftSize::Feature,
        title: title.into(),
        body: "## Why\nBecause.\n\n## Tasks\n- [ ] Do it".into(),
        labels: vec![],
        blocked_by: vec![],
        order: 0,
        issue_number: None,
        issue_url: None,
        dirty: false,
        updated_at: 0,
    }
}

/// A fake `gh` in `dir`: creating an issue answers #7, every other call
/// prints `{}`; with `<dir>/fail` there, every call fails. Returns the
/// `PATH` with it first.
fn fake_gh(dir: &Path) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).unwrap();
    let gh = dir.join("gh");
    let script = format!(
        r#"#!/bin/sh
[ -f '{fail}' ] && {{ echo "fake gh: GitHub is down" >&2; exit 1; }}
case "$*" in
  *"-X POST"*"/issues"*) cat >/dev/null; echo '{{"number": 7, "id": 70, "html_url": "https://github.com/me/demo-app/issues/7"}}' ;;
  *) cat >/dev/null 2>&1; echo '{{}}' ;;
esac
"#,
        fail = dir.join("fail").display()
    );
    std::fs::write(&gh, script).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = dir.as_os_str().to_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    path
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn published_drafts_show_their_plan_thread() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_echo_agent(&tmp.path().join("srv"));
    let bin = tmp.path().join("bin");
    let _daemon = Daemon::start_with_path(&state, Some(fake_gh(&bin))).await;
    let cfg = app_config(tmp.path(), vec![local_host("box", "server-1", &state)]);
    let endpoint = cfg.endpoint.clone();
    let (jarvis, _ui) = start_app(cfg).await;
    all_up(&jarvis).await;
    let slot = jarvis.pool.find(Some("box")).unwrap().remove(0);
    let r = slot
        .request(ClientMsg::CreateProject {
            name: "demo-app".into(),
        })
        .await
        .unwrap();
    let ServerMsg::ProjectOpened(project) = r else {
        panic!("{r:?}")
    };
    // A GitHub remote (never reached: gh is the fake one).
    let git = std::process::Command::new("git")
        .arg("-C")
        .arg(&project.path)
        .args([
            "remote",
            "add",
            "origin",
            "https://github.com/me/demo-app.git",
        ])
        .status()
        .unwrap();
    assert!(git.success());
    let answer = Arc::new(Mutex::new(Some(FollowOutcome::Switched)));
    let mut follows = fake_gui(&endpoint, answer).await;
    wait_for("the GUI watching", || jarvis.hub.watchers() > 0).await;

    let (text, err) = brain_tool(&jarvis, plan::START_PLAN, json!({"project": "demo-app"})).await;
    assert!(!err, "{text}");
    let tid = next_follow(&mut follows)
        .await
        .open
        .plan_thread
        .expect("a thread");
    let r = slot
        .request(ClientMsg::SaveDraft {
            thread_id: tid.clone(),
            draft: draft("Tray menu"),
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::Plan(_)), "{r:?}");

    // Read back (nothing shown yet), then "do it": on GitHub, and its
    // thread is shown.
    let (text, _) = brain_tool(&jarvis, plan::PUBLISH_DRAFTS, json!({})).await;
    assert!(text.starts_with("NOT DONE YET"), "{text}");
    no_follow(&mut follows).await;
    let id = confirmation_in(&text);
    let (text, _) = jarvis
        .ask_heard(&format!(r#"do it || tool confirm {{"id": "{id}"}}"#))
        .await;
    assert!(
        text.starts_with("confirm said: On GitHub now: #7"),
        "{text}"
    );
    assert!(text.contains(ON_SCREEN), "{text}");
    let f = next_follow(&mut follows).await;
    assert_eq!(f.open.plan_thread.as_deref(), Some(tid.as_str()));
    assert_eq!(f.open.project, project.id);
    assert!(follow_logged(&jarvis, "follow publish_drafts: switched"));

    // A publish that fails shows nothing.
    let r = slot
        .request(ClientMsg::SaveDraft {
            thread_id: tid.clone(),
            draft: draft("Tray icon"),
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::Plan(_)), "{r:?}");
    std::fs::write(bin.join("fail"), "").unwrap();
    let (text, _) = brain_tool(&jarvis, plan::PUBLISH_DRAFTS, json!({})).await;
    let id = confirmation_in(&text);
    let (text, _) = jarvis
        .ask_heard(&format!(r#"do it || tool confirm {{"id": "{id}"}}"#))
        .await;
    assert!(
        text.starts_with("confirm said (error): The publish failed:"),
        "{text}"
    );
    no_follow(&mut follows).await;
}
