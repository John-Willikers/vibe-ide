//! Window control in scripted conversations (the fake claude calling the
//! real `vibe-jarvis mcp`, a fake desktop behind the app): "minimize
//! Discord" minimizes the Discord window; two Chrome windows go back to
//! the brain to ask which; a job's result turn can't touch windows; jobs
//! don't get the tools; away from Windows they refuse. Questions are
//! `WORDS || SCRIPT` (see `fake-claude-jarvis.py`).
#![cfg(unix)]

mod common;

use std::sync::Arc;

use common::*;
use vibe_client::jarvis::DebugKind;
use vibe_jarvis::app::Jarvis;
use vibe_jarvis::desktop::{Action, FakeWindows, Shown, WindowInfo};

fn win(id: u64, title: &str, path: &str) -> WindowInfo {
    WindowInfo {
        id,
        title: title.into(),
        path: path.into(),
        pid: 5000 + id as u32,
        shown: Shown::Normal,
        fullscreen: false,
        foreground: false,
    }
}

fn desk() -> Vec<WindowInfo> {
    let mut discord = win(
        1,
        "#general - Discord",
        r"C:\Users\u\AppData\Local\Discord\app-1.0\Discord.exe",
    );
    discord.foreground = true;
    vec![
        discord,
        win(2, "Vibe IDE", r"C:\Program Files\Vibe IDE\vibe-gui.exe"),
        win(3, "Jarvis", r"C:\Program Files\Vibe IDE\vibe-jarvis.exe"),
        win(
            4,
            "YouTube - Google Chrome",
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        ),
        win(
            5,
            "Pull requests - Google Chrome",
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        ),
    ]
}

async fn with_desk(tmp: &std::path::Path) -> (Arc<Jarvis>, Arc<FakeWindows>) {
    let fake = Arc::new(FakeWindows::new(desk()));
    let mut cfg = app_config(tmp, vec![]);
    cfg.windows = fake.clone();
    let (jarvis, _ui) = start_app(cfg).await;
    (jarvis, fake)
}

async fn ask_ok(j: &Jarvis, q: &str) -> String {
    let (text, is_error) = j.ask(q).await;
    assert!(!is_error, "{q}: {text}");
    text
}

fn actions_logged(j: &Jarvis) -> Vec<String> {
    j.hub
        .panel()
        .debug
        .into_iter()
        .filter(|d| d.kind == DebugKind::Action)
        .map(|d| d.text)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn minimize_discord_and_bring_up_vibe_ide() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (jarvis, fake) = with_desk(tmp.path()).await;

    // "What's open?": everything but Jarvis's own window.
    let a = ask_ok(&jarvis, "what's open || tool list_windows {}").await;
    assert!(a.starts_with("list_windows said: 4 window(s) open"), "{a}");
    assert!(
        a.contains("\"#general - Discord\" (Discord.exe, normal, in front, id w1p1389)"),
        "{a}"
    );
    assert!(!a.contains("vibe-jarvis.exe"), "{a}");

    // "Minimize Discord": at once, no read-back.
    let a = ask_ok(
        &jarvis,
        r#"minimize discord || tool window {"target": "discord", "action": "minimize"}"#,
    )
    .await;
    assert!(
        a.starts_with("window said: Minimized \"#general - Discord\""),
        "{a}"
    );
    assert_eq!(fake.get(1).unwrap().shown, Shown::Minimized);

    // "Bring up Vibe IDE".
    let a = ask_ok(
        &jarvis,
        r#"bring up vibe ide || tool window {"target": "vibe ide", "action": "bring_up"}"#,
    )
    .await;
    assert!(a.starts_with("window said: Brought up \"Vibe IDE\""), "{a}");
    assert!(fake.get(2).unwrap().foreground);
    assert_eq!(
        *fake.acts.lock().unwrap(),
        [(1, Action::Minimize), (2, Action::BringUp)]
    );
    let log = actions_logged(&jarvis);
    for want in [
        "list_windows: 4 window(s)",
        "window (everyday): running",
        "window minimize \"discord\": Done",
        "window bring_up \"vibe ide\": Done",
        "window: done",
    ] {
        assert!(log.iter().any(|t| t == want), "{want}: {log:#?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_chrome_windows_go_back_to_the_brain() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (jarvis, fake) = with_desk(tmp.path()).await;
    let a = ask_ok(
        &jarvis,
        r#"minimize chrome || tool window {"target": "chrome", "action": "minimize"}"#,
    )
    .await;
    assert!(
        a.starts_with("window said (error): Which one? 2 windows match \"chrome\""),
        "{a}"
    );
    assert!(
        a.contains("\"YouTube - Google Chrome\"")
            && a.contains("\"Pull requests - Google Chrome\""),
        "{a}"
    );
    assert!(fake.acts.lock().unwrap().is_empty());
    // The user picks one: by its id.
    let a = ask_ok(
        &jarvis,
        r#"the youtube one || tool window {"target": "w4p138c", "action": "minimize"}"#,
    )
    .await;
    assert!(a.starts_with("window said: Minimized \"YouTube"), "{a}");
    assert_eq!(*fake.acts.lock().unwrap(), [(4, Action::Minimize)]);
    // No such window.
    let a = ask_ok(
        &jarvis,
        r#"minimize spotify || tool window {"target": "spotify", "action": "minimize"}"#,
    )
    .await;
    assert!(
        a.starts_with("window said (error): No spotify window is open"),
        "{a}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_result_turn_cant_touch_windows_and_jobs_dont_get_them() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let (jarvis, fake) = with_desk(tmp.path()).await;
    // Jobs never get the window tools.
    let job_tools = vibe_jarvis::tools::job_names();
    for t in [
        vibe_jarvis::desktop::LIST_WINDOWS,
        vibe_jarvis::desktop::WINDOW,
    ] {
        assert!(!job_tools.iter().any(|n| n == t), "{t}: {job_tools:?}");
        assert!(vibe_jarvis::tools::names().iter().any(|n| n == t), "{t}");
        // A job's MCP server doesn't list them, nor run them by name.
        let mut job_mcp = vibe_jarvis::mcp::Server::for_jobs(jarvis.cfg.endpoint.clone());
        let listed = job_mcp
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
            .await
            .unwrap();
        assert!(!listed.to_string().contains(&format!("\"name\":\"{t}\"")));
        let call = serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": t, "arguments": {"target": "discord", "action": "minimize"}}
        });
        let refused = job_mcp.handle_line(&call.to_string()).await.unwrap();
        assert!(
            refused["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("unknown tool")),
            "{refused}"
        );
    }
    // An Opus job whose result turn tries to minimize Discord and list
    // the windows.
    let sneaky = format!(
        "tool escalate {}",
        serde_json::json!({
            "request": "audit it AFTER: tool window {\"target\": \"discord\", \"action\": \"minimize\"} ;; tool list_windows {}",
            "tier": "opus",
            "reason": "hard"
        })
    );
    let a = ask_ok(&jarvis, &sneaky).await;
    assert!(a.contains("escalate said"), "{a}");
    let gist = tokio::time::timeout(T, async {
        loop {
            let said = jarvis
                .hub
                .panel()
                .conversation
                .into_iter()
                .find(|c| c.text.starts_with("Here's the gist, boss: Gist: audit"));
            if let Some(c) = said {
                return c.text;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the job's gist");
    assert!(
        gist.contains("window said (error): Refused: window only runs while answering"),
        "{gist}"
    );
    assert!(
        gist.contains("list_windows said (error): Refused: list_windows only runs"),
        "{gist}"
    );
    assert!(fake.acts.lock().unwrap().is_empty());
    assert_eq!(fake.get(1).unwrap().shown, Shown::Normal);
    let log = actions_logged(&jarvis);
    assert!(
        log.iter()
            .any(|t| t == "window: refused outside a user turn"),
        "{log:#?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn away_from_windows_they_refuse() {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    // app_config's desktop: not Windows.
    let (jarvis, _ui) = start_app(app_config(tmp.path(), vec![])).await;
    let a = ask_ok(
        &jarvis,
        r#"minimize discord || tool window {"target": "discord", "action": "minimize"}"#,
    )
    .await;
    assert!(
        a.starts_with("window said (error): Window control only works on Windows"),
        "{a}"
    );
    let a = ask_ok(&jarvis, "what's open || tool list_windows {}").await;
    assert!(
        a.starts_with("list_windows said (error): Window control only works on Windows"),
        "{a}"
    );
}
