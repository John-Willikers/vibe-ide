//! Client half of `scripts/hook-smoke.sh`: drives one real agent session
//! through a running `vibed` and checks the hook telemetry that comes back.
//!
//! usage: hook_smoke SOCKET PROJECT PROMPT [TIMEOUT_SECS]
//!
//! Creates PROJECT (if needed) and a session with PROMPT, then prints every
//! status change, title, agent event and attributed file. Succeeds once a
//! changed file is attributed to a non-main agent and the session went
//! Idle after that, then waits a little for a title. Fails on timeout, or
//! as soon as Claude's folder-trust prompt shows up: creating the project
//! must have marked it trusted.

use std::time::{Duration, Instant};

use vibe_proto::{AgentEvent, ClientMsg, ServerMsg, SessionInfo, SessionStatus};
use vibe_transport::{Client, ClientEvent};

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        eprintln!("usage: hook_smoke SOCKET PROJECT PROMPT [TIMEOUT_SECS]");
        return std::process::ExitCode::from(2);
    }
    let timeout = Duration::from_secs(args.get(4).and_then(|s| s.parse().ok()).unwrap_or(300));
    match run(&args[1], &args[2], &args[3], timeout).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("hook_smoke: FAIL: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run(sock: &str, project: &str, prompt: &str, timeout: Duration) -> anyhow::Result<()> {
    let c = Client::connect_local(sock).await?;
    let mut ev = c.events().expect("events");
    c.handshake().await?;
    match c
        .request(ClientMsg::CreateProject {
            name: project.into(),
        })
        .await
    {
        Ok(_) => {}
        Err(e) => println!("create project: {e} (continuing)"),
    }
    let info = match c
        .request(ClientMsg::CreateSession {
            project_id: project.into(),
            base: None,
            agent: None,
            prompt: Some(prompt.into()),
            chat: false,
        })
        .await?
    {
        ServerMsg::SessionCreated(info) => info,
        other => anyhow::bail!("unexpected {other:?}"),
    };
    let sid = info.id.clone();
    println!("session {sid} in {}", info.worktree_path);
    c.request(ClientMsg::Attach {
        session_id: sid.clone(),
        since_offset: None,
    })
    .await?;

    let start = Instant::now();
    let deadline = start + timeout;
    let mut screen = String::new();
    let mut last: Option<SessionInfo> = None;
    let mut statuses: Vec<SessionStatus> = Vec::new();
    let mut sub_seen_at: Option<Instant> = None;
    let mut done_at: Option<Instant> = None;
    loop {
        let now = Instant::now();
        if let Some(done) = done_at {
            let titled = last.as_ref().is_some_and(|s| s.title.is_some());
            if titled || now >= done + Duration::from_secs(30) {
                break;
            }
        }
        if now >= deadline {
            anyhow::bail!(
                "timed out after {:?}; statuses {statuses:?}; last {last:#?}; screen tail {:?}",
                timeout,
                tail(&screen)
            );
        }
        let wait = (deadline - now).min(Duration::from_secs(1));
        let Ok(next) = tokio::time::timeout(wait, ev.recv()).await else {
            continue;
        };
        match next {
            Some(ClientEvent::Pty { bytes, .. }) => {
                screen.push_str(&String::from_utf8_lossy(&bytes));
                if screen.len() > 200_000 {
                    screen.drain(..100_000);
                }
                // The project was created in the IDE, so it is trusted:
                // Claude must not ask.
                if strip_ansi(&screen).contains("trust this folder") {
                    anyhow::bail!("Claude showed its folder-trust prompt: {:?}", tail(&screen));
                }
            }
            Some(ClientEvent::Server(ServerMsg::SessionUpdated(s))) if s.id == sid => {
                let t = start.elapsed().as_secs_f32();
                if statuses.last() != Some(&s.status) {
                    println!("[{t:>5.1}s] status {:?}", s.status);
                    statuses.push(s.status.clone());
                }
                if last.as_ref().map(|l| &l.title) != Some(&s.title) {
                    println!("[{t:>5.1}s] title {:?}", s.title);
                }
                if last.as_ref().map(|l| &l.editing) != Some(&s.editing) {
                    println!("[{t:>5.1}s] editing {:?}", s.editing);
                }
                for f in &s.files {
                    let before = last
                        .as_ref()
                        .and_then(|l| l.files.iter().find(|o| o.path == f.path));
                    if before.map(|b| (&b.agents, b.uncertain)) != Some((&f.agents, f.uncertain)) {
                        println!(
                            "[{t:>5.1}s] file {} {:?} agents {:?}{}",
                            f.path,
                            f.status,
                            f.agents,
                            if f.uncertain { " (uncertain)" } else { "" }
                        );
                    }
                }
                if sub_seen_at.is_none()
                    && s.files
                        .iter()
                        .any(|f| f.agents.iter().any(|a| !a.is_main()))
                {
                    sub_seen_at = Some(Instant::now());
                }
                if sub_seen_at.is_some() && done_at.is_none() && s.status == SessionStatus::Idle {
                    done_at = Some(Instant::now());
                }
                last = Some(s);
            }
            Some(ClientEvent::Server(ServerMsg::AgentEvent { session_id, event }))
                if session_id == sid =>
            {
                let t = start.elapsed().as_secs_f32();
                match &event {
                    AgentEvent::ToolStart {
                        tool_name,
                        agent,
                        paths,
                        ..
                    } => {
                        println!(
                            "[{t:>5.1}s] event ToolStart {tool_name} by {}/{} {paths:?}",
                            agent.kind, agent.id
                        )
                    }
                    AgentEvent::ToolEnd {
                        agent, paths, ok, ..
                    } => {
                        println!(
                            "[{t:>5.1}s] event ToolEnd by {}/{} {paths:?} ok={ok}",
                            agent.kind, agent.id
                        )
                    }
                    other => println!("[{t:>5.1}s] event {other:?}"),
                }
            }
            Some(ClientEvent::Disconnected) | None => anyhow::bail!("disconnected"),
            Some(_) => {}
        }
    }
    let s = last.expect("updates");
    println!("--- summary");
    println!("statuses: {statuses:?}");
    println!("title: {:?}", s.title);
    for f in &s.files {
        println!(
            "file {} agents {:?} uncertain {}",
            f.path, f.agents, f.uncertain
        );
    }
    let _ = c.request(ClientMsg::StopSession { session_id: sid }).await;
    if !s
        .files
        .iter()
        .any(|f| f.agents.iter().any(|a| !a.is_main()))
    {
        anyhow::bail!("no file attributed to a sub-agent");
    }
    println!("hook_smoke: OK");
    Ok(())
}

fn tail(s: &str) -> String {
    let plain = strip_ansi(s);
    let n = plain.len().saturating_sub(1500);
    plain[plain.ceil_char_boundary(n)..].to_string()
}

/// Drop CSI / OSC escape sequences (good enough to search for words).
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('[') => {
                for c in it.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
                out.push(' ');
            }
            Some(']') => {
                while let Some(c) = it.next() {
                    if c == '\x07' || (c == '\x1b' && it.peek() == Some(&'\\')) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}
