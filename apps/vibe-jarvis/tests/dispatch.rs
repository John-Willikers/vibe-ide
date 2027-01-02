//! Spinning up work on issues against two in-process daemons that both
//! have the project: the open issues listed, one issue started at once on
//! the host with room (the one running fewer sessions), an epic as an
//! Epic coordinator, a batch the user asked for at once, and one that grew
//! past what they asked for asked first. The daemons'
//! issue lists are seeded caches (no GitHub here). Unix only: so is the
//! daemon.
#![cfg(unix)]

mod common;

use std::path::Path;

use common::*;
use serde_json::json;
use vibe_jarvis::dispatch;
use vibe_proto::{
    ClientMsg, IssueInfo, IssueList, ServerMsg, SessionInfo, SessionKind, SessionStatus, ViewMode,
};

fn confirmation_in(text: &str) -> String {
    let at = text.find("confirm with id \"").expect("a confirmation id") + 17;
    text[at..].split('"').next().unwrap().to_string()
}

fn issue(number: u64, title: &str, children: Vec<u64>, parent: Option<u64>) -> IssueInfo {
    IssueInfo {
        number,
        title: title.into(),
        body: format!("## Why\n{title}.\n\n## Tasks\n- [ ] Do it"),
        url: format!("https://github.com/me/demo-app/issues/{number}"),
        open: true,
        labels: vec!["enhancement".into()],
        parent,
        children,
        blocked_by: vec![],
        plan_thread: None,
        sessions: vec![],
        updated_at: "2027-01-02T10:00:00Z".into(),
        author: "me".into(),
    }
}

/// The project's issue cache in daemon `state` (what `ListIssues` serves
/// without GitHub).
fn seed_issues(state: &Path, project_id: &str) {
    let list = IssueList {
        project_id: project_id.into(),
        issues: vec![
            issue(12, "Fix the tray icon", vec![], None),
            issue(20, "Jarvis epic", vec![21, 22], None),
            issue(21, "Jarvis hands", vec![], Some(20)),
            issue(22, "Jarvis ears", vec![], Some(20)),
            issue(23, "Jarvis voice", vec![], None),
            issue(24, "Jarvis eyes", vec![], None),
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

/// A made-up running session in the snapshot (the host looks busier).
fn busy_session(id: &str, project_id: &str) -> SessionInfo {
    SessionInfo {
        id: id.into(),
        project_id: project_id.into(),
        title: Some(format!("busy {id}")),
        branch: format!("vibe/{id}"),
        worktree_path: format!("/w/{id}"),
        agent: "claude".into(),
        status: SessionStatus::Working,
        view: ViewMode::Chat,
        files: vec![],
        created_at: 0,
        editing: vec![],
        pending_view: None,
        kind: SessionKind::Code,
        issues: vec![],
        warnings: vec![],
    }
}

async fn sessions_on(slot: &vibe_jarvis::hosts::Slot) -> Vec<SessionInfo> {
    match slot
        .request(ClientMsg::ListSessions { project_id: None })
        .await
        .unwrap()
    {
        ServerMsg::Sessions(l) => l
            .into_iter()
            .filter(|s| s.status != SessionStatus::Ended)
            .collect(),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn issues_listed_started_on_the_host_with_room_and_a_batch_only_as_asked() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let a_state = daemon_with_echo_agent(&tmp.path().join("a"));
    let b_state = daemon_with_echo_agent(&tmp.path().join("b"));
    let _a = Daemon::start(&a_state).await;
    let _b = Daemon::start(&b_state).await;
    let cfg = app_config(
        tmp.path(),
        vec![
            local_host("pc", "the PC", &a_state),
            local_host("server", "the server", &b_state),
        ],
    );
    let (jarvis, _ui) = start_app(cfg).await;
    all_up(&jarvis).await;
    let a = jarvis.pool.find(Some("pc")).unwrap().remove(0);
    let b = jarvis.pool.find(Some("server")).unwrap().remove(0);
    let mut ids = Vec::new();
    for (slot, state) in [(&a, &a_state), (&b, &b_state)] {
        let r = slot
            .request(ClientMsg::CreateProject {
                name: "demo-app".into(),
            })
            .await
            .unwrap();
        let ServerMsg::ProjectOpened(p) = r else {
            panic!("{r:?}")
        };
        seed_issues(state, &p.id);
        jarvis.pool.refresh(slot).await;
        ids.push(p.id);
    }
    // The PC is busy with three sessions of its own.
    for i in 0..3 {
        let s = busy_session(&format!("busy000{i}-0000"), &ids[0]);
        a.lock().sessions.insert(s.id.clone(), s);
    }

    // "What's open on demo-app?": the Issues tab's list.
    let (text, err) = brain_tool(
        &jarvis,
        dispatch::LIST_ISSUES,
        json!({"project": "demo-app"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(text.contains("6 open issue(s) in demo-app:"), "{text}");
    assert!(
        text.contains("- #12 \"Fix the tray icon\" [enhancement]"),
        "{text}"
    );
    assert!(
        text.contains("- #20 \"Jarvis epic\" (epic: 2 children, 2 open)"),
        "{text}"
    );
    assert!(
        text.contains("- #21 \"Jarvis hands\" (part of #20)"),
        "{text}"
    );

    // One issue: at once, on the server (the PC runs three sessions), and
    // it says why.
    let (text, err) = brain_tool(
        &jarvis,
        dispatch::START_ISSUE_WORK,
        json!({"project": "demo-app", "issues": [12]}),
    )
    .await;
    assert!(!err, "{text}");
    // (The two daemons share this machine's CPU and memory; what tells
    // them apart is the sessions running.)
    assert!(text.contains("3 sessions running)"), "{text}");
    assert!(text.contains("nothing running);"), "{text}");
    assert!(
        text.contains("- #12 \"Fix the tray icon\": started \""),
        "{text}"
    );
    assert!(text.contains("(one session)"), "{text}");
    let on_b = sessions_on(&b).await;
    assert!(
        on_b.iter().any(|s| s.issues == [12]),
        "the server has #12's session: {on_b:?}"
    );
    assert!(sessions_on(&a).await.is_empty());

    // "Start the Jarvis epic": one Epic coordinator session.
    let (text, err) = brain_tool(
        &jarvis,
        dispatch::START_ISSUE_WORK,
        json!({"project": "demo-app", "issues": [20], "host": "server"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(text.contains("because "), "{text}");
    assert!(text.contains("as asked"), "{text}");
    assert!(text.contains("(an Epic coordinator session)"), "{text}");

    // "Start sessions for all the open issues": a batch the user asked
    // for starts at once.
    let (text, _) = jarvis
        .ask_heard(&scripted(
            &jarvis,
            "start sessions for all the open issues",
            &format!(
                "tool {} {}",
                dispatch::START_ISSUE_WORK,
                json!({"project": "demo-app", "issues": [21, 22]})
            ),
        ))
        .await;
    assert!(text.starts_with("start_issue_work said: On "), "{text}");
    assert!(text.contains("- #21 \"Jarvis hands\": started"), "{text}");
    assert!(text.contains("- #22 \"Jarvis ears\": started"), "{text}");
    assert!(
        action_log(&jarvis).iter().any(|t| t.starts_with(
            "start_issue_work (risky): authorized by: 'start sessions for all the open issues"
        )),
        "{:?}",
        action_log(&jarvis)
    );

    // "Start a session for issue 23", and the brain starts 23 and 24: the
    // scope grew, so the batch is asked, with the host and the issues;
    // words that aren't a yes start nothing, a yes starts them.
    let before = sessions_on(&b).await.len();
    let (text, _) = jarvis
        .ask_heard(&scripted(
            &jarvis,
            "start a session for issue 23",
            &format!(
                "tool {} {}",
                dispatch::START_ISSUE_WORK,
                json!({"project": "demo-app", "issues": [23, 24]})
            ),
        ))
        .await;
    let text = text
        .strip_prefix("start_issue_work said: ")
        .unwrap_or(&text);
    assert!(text.starts_with("NOT DONE YET"), "{text}");
    assert!(
        text.contains("Start work on 2 issue(s) in demo-app on "),
        "{text}"
    );
    assert!(
        text.contains("#23 \"Jarvis voice\" (one session), #24 \"Jarvis eyes\" (one session)"),
        "{text}"
    );
    assert!(text.contains("it starts 2 sessions at once"), "{text}");
    assert!(
        text.contains("the user named issue(s) #23, not all of #23, #24"),
        "{text}"
    );
    assert_eq!(sessions_on(&b).await.len(), before);
    let id = confirmation_in(text);
    let (text, _) = jarvis
        .ask_heard(&format!(
            r#"hmm what else || tool confirm {{"id": "{id}"}}"#
        ))
        .await;
    assert!(text.starts_with("confirm said (error): Refused"), "{text}");
    let (text, _) = jarvis
        .ask_heard(&format!(r#"yeah || tool confirm {{"id": "{id}"}}"#))
        .await;
    assert!(text.starts_with("confirm said: On "), "{text}");
    assert!(text.contains("- #23 \"Jarvis voice\": started"), "{text}");
    assert!(text.contains("- #24 \"Jarvis eyes\": started"), "{text}");
    let on_b = sessions_on(&b).await;
    for n in [21, 22, 23, 24] {
        assert!(on_b.iter().any(|s| s.issues == [n]), "#{n}: {on_b:?}");
    }
    // The host was pinned at the question: nothing went to the PC.
    assert!(sessions_on(&a).await.is_empty());
}
