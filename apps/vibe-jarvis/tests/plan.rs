//! Plan mode by voice against an in-process daemon (its Plan threads run
//! the fake chat agent): "let's plan out X" starts a thread and brings
//! the planner's answer back, follow-ups go to the current thread without
//! naming it, the drafts are read back, and publishing them runs when the
//! user asks for it, and is asked first when it was the brain's idea. Unix only: so is the daemon.
#![cfg(unix)]

mod common;

use common::*;
use serde_json::json;
use vibe_jarvis::plan;
use vibe_proto::{ClientMsg, DraftSize, IssueDraft, ServerMsg, SessionKind};

fn confirmation_in(text: &str) -> String {
    let at = text.find("confirm with id \"").expect("a confirmation id") + 17;
    text[at..].split('"').next().unwrap().to_string()
}

fn draft(title: &str) -> IssueDraft {
    IssueDraft {
        id: String::new(),
        parent: None,
        size: DraftSize::Feature,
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_out_loud_follow_ups_drafts_and_publishing() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let state = daemon_with_echo_agent(&tmp.path().join("srv"));
    let _daemon = Daemon::start(&state).await;
    let cfg = app_config(tmp.path(), vec![local_host("box", "server-1", &state)]);
    let (jarvis, _ui) = start_app(cfg).await;
    all_up(&jarvis).await;
    let slot = jarvis.pool.find(Some("box")).unwrap().remove(0);
    let r = slot
        .request(ClientMsg::CreateProject {
            name: "demo-app".into(),
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::ProjectOpened(_)), "{r:?}");

    // Nothing current yet: a follow-up has nowhere to go.
    let (text, err) = brain_tool(&jarvis, plan::PLAN_SAY, json!({"words": "hello"})).await;
    assert!(err && text.contains("No Plan thread is current"), "{text}");

    // "Let's plan out the tray icon on demo-app": a Plan thread, and the
    // planner's first answer comes back.
    let (text, err) = brain_tool(
        &jarvis,
        plan::START_PLAN,
        json!({"project": "demo-app", "prompt": "plan out the tray icon states"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(text.starts_with("Started a Plan thread \""), "{text}");
    assert!(text.contains("for demo-app on "), "{text}");
    assert!(
        text.contains("The planner says:\nAll 3 tests pass."),
        "{text}"
    );
    let current = jarvis.plans.current().expect("a current thread");
    let tid = current.thread_id.clone();
    assert_eq!(
        slot.lock().sessions.get(&tid).map(|s| s.kind.clone()),
        Some(SessionKind::Plan)
    );
    // The brain's context says where follow-ups go.
    let (ctx, _) = jarvis.ask_heard("context").await;
    assert!(ctx.contains("Current Plan thread"), "{ctx}");
    assert!(ctx.contains(&format!("(thread id {})", &tid[..8])), "{ctx}");

    // A spoken follow-up, the thread not named: it goes to the current one.
    let (text, _) = jarvis
        .ask_heard(r#"and the menu too || tool plan_say {"words": "and the menu too"}"#)
        .await;
    assert!(
        text.starts_with("plan_say said: Sent to the plan \""),
        "{text}"
    );
    assert!(
        text.contains("The planner says:\nAll 3 tests pass."),
        "{text}"
    );
    // Two answers in the thread's conversation now.
    let (text, err) = brain_tool(&jarvis, plan::READ_PLAN, json!({})).await;
    assert!(!err, "{text}");
    assert!(text.contains("Drafts: none yet."), "{text}");

    // The planner shaped two drafts (as its tools would).
    for t in ["Tray icon states", "Tray menu"] {
        let r = slot
            .request(ClientMsg::SaveDraft {
                thread_id: tid.clone(),
                draft: draft(t),
            })
            .await
            .unwrap();
        assert!(matches!(r, ServerMsg::Plan(_)), "{r:?}");
    }
    let (text, _) = brain_tool(&jarvis, plan::READ_PLAN, json!({})).await;
    assert!(
        text.contains("d1 \"Tray icon states\" (feature; not published)"),
        "{text}"
    );
    assert!(text.contains("d2 \"Tray menu\""), "{text}");
    let (text, _) = brain_tool(&jarvis, plan::LIST_PLANS, json!({"project": "demo-app"})).await;
    assert!(text.contains("[current]"), "{text}");
    assert!(text.contains("demo-app's idea inbox is empty."), "{text}");

    // The brain wants to publish on its own: asked, words that aren't a
    // yes do nothing, a yes runs it (this project has no GitHub remote,
    // so the publish says why).
    let (text, err) = brain_tool_unasked(&jarvis, plan::PUBLISH_DRAFTS, json!({})).await;
    assert!(!err, "{text}");
    assert!(text.starts_with("NOT DONE YET"), "{text}");
    assert!(
        text.contains("Create 2 GitHub issue(s) in demo-app from the plan"),
        "{text}"
    );
    assert!(
        text.contains("\"Tray icon states\", \"Tray menu\""),
        "{text}"
    );
    let id = confirmation_in(&text);
    let (text, _) = jarvis
        .ask_heard(&format!(
            r#"hmm let me think || tool confirm {{"id": "{id}"}}"#
        ))
        .await;
    assert!(
        text.starts_with("confirm said (error): Refused") && text.contains("not a yes"),
        "{text}"
    );
    let (text, _) = jarvis
        .ask_heard(&format!(
            r#"yeah go ahead || tool confirm {{"id": "{id}"}}"#
        ))
        .await;
    assert!(
        text.starts_with("confirm said (error): The publish failed:"),
        "{text}"
    );
    // "Publish those drafts": the user asked, it runs at once.
    let (text, _) = jarvis
        .ask_heard(&scripted(
            &jarvis,
            "publish those drafts",
            &format!("tool {} {{}}", plan::PUBLISH_DRAFTS),
        ))
        .await;
    assert!(
        text.starts_with("publish_drafts said (error): The publish failed:"),
        "{text}"
    );
    let logged: Vec<String> = jarvis
        .hub
        .panel()
        .debug
        .into_iter()
        .filter(|d| d.kind == vibe_client::jarvis::DebugKind::Action)
        .map(|d| d.text)
        .collect();
    for want in [
        "start_plan (everyday): running",
        "plan_say (everyday): running",
        &format!("publish_drafts (risky): confirmed with a yes ({id})"),
    ] {
        assert!(logged.iter().any(|t| t == want), "{want}: {logged:?}");
    }
    assert!(
        logged
            .iter()
            .any(|t| t.starts_with("publish_drafts (risky): asked: ")
                && t.ends_with(&format!("({id})"))),
        "{logged:?}"
    );
    assert!(
        logged.iter().any(|t| t
            .starts_with("publish_drafts (risky): authorized by: 'publish those drafts")
            && t.ends_with("(rule: \"publish\" and the plan being discussed)")),
        "{logged:?}"
    );

    // A second thread from an inbox idea; then "we're done planning".
    let r = slot
        .request(ClientMsg::AddIdea {
            project_id: current_project(&slot, &tid),
            text: "A sundae-eating mode for the voice".into(),
            attachments: vec![],
        })
        .await
        .unwrap();
    assert!(matches!(r, ServerMsg::Inbox { .. }), "{r:?}");
    let (text, err) = brain_tool(
        &jarvis,
        plan::START_PLAN,
        json!({"project": "demo-app", "idea": "sundae"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(text.contains("The planner says:"), "{text}");
    assert_ne!(jarvis.plans.current().unwrap().thread_id, tid);
    let (text, _) = brain_tool(&jarvis, plan::STOP_PLANNING, json!({})).await;
    assert!(text.starts_with("Done talking to the plan"), "{text}");
    assert!(jarvis.plans.current().is_none());
    // Named again, the first thread answers.
    let (text, err) = brain_tool(
        &jarvis,
        plan::PLAN_SAY,
        json!({"words": "back to the tray", "thread": &tid[..8]}),
    )
    .await;
    assert!(!err && text.contains("The planner says:"), "{text}");
    assert_eq!(jarvis.plans.current().unwrap().thread_id, tid);

    // A planner that's slow: the tool doesn't wait forever.
    jarvis.plans.set_wait(std::time::Duration::ZERO);
    let (text, _) = brain_tool(&jarvis, plan::PLAN_SAY, json!({"words": "anything"})).await;
    assert!(
        text.contains("The planner is still thinking") || text.contains("The planner says:"),
        "{text}"
    );
}

fn current_project(slot: &vibe_jarvis::hosts::Slot, tid: &str) -> String {
    slot.lock().sessions.get(tid).unwrap().project_id.clone()
}
