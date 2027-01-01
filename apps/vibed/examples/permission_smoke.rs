//! Client half of `scripts/permission-smoke.sh`: a real Claude session
//! with `[claude] skip_permissions = false` and `model = "haiku"`.
//!
//! usage: permission_smoke SOCKET PROJECT [TIMEOUT_SECS]
//!
//! 1. Creates PROJECT and a session; the console `claude` must run with
//!    `--model haiku` and without `--dangerously-skip-permissions` (read
//!    from `/proc`, as `ps` shows it).
//! 2. Switches to chat and asks Claude to create `allowed.txt` with Bash;
//!    a `PermissionAsk` for Bash must arrive before the file exists, and
//!    after Allow the file must be there.
//! 3. Asks for `denied.txt`; Deny, and the file must not appear.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use vibe_proto::{AgentEvent, ChatEvent, ClientMsg, ContentBlock, ServerMsg, ViewMode};
use vibe_transport::{Client, ClientEvent, Events};

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: permission_smoke SOCKET PROJECT [TIMEOUT_SECS]");
        return std::process::ExitCode::from(2);
    }
    let timeout = Duration::from_secs(args.get(3).and_then(|s| s.parse().ok()).unwrap_or(300));
    match run(&args[1], &args[2], timeout).await {
        Ok(()) => {
            println!("permission_smoke: PASS");
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("permission_smoke: FAIL: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// The command lines of running processes mentioning `needle`.
fn processes_with(needle: &str) -> Vec<String> {
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(raw) = std::fs::read(e.path().join("cmdline")) else {
            continue;
        };
        let line = String::from_utf8_lossy(&raw).replace('\0', " ");
        if line.contains(needle) && !line.contains("permission_smoke") {
            out.push(line);
        }
    }
    out
}

/// Wait for the next `PermissionAsk` of `sid` (printing other events),
/// or a turn result (an error: Claude didn't ask).
async fn next_ask(
    ev: &mut Events,
    sid: &str,
    deadline: Instant,
) -> anyhow::Result<(String, String, String)> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let e = tokio::time::timeout(left, ev.recv())
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for a permission prompt"))?;
        match e {
            Some(ClientEvent::Server(ServerMsg::AgentEvent {
                session_id,
                event:
                    AgentEvent::PermissionAsk {
                        request_id,
                        tool_name,
                        summary,
                    },
            })) if session_id == sid => return Ok((request_id, tool_name, summary)),
            Some(ClientEvent::Server(ServerMsg::ChatEvent {
                session_id,
                event: ChatEvent::TurnResult(r),
                ..
            })) if session_id == sid => bail!("the turn ended without a prompt: {r:?}"),
            Some(ClientEvent::Disconnected) | None => bail!("disconnected"),
            _ => {}
        }
    }
}

/// Wait for the turn to end; any further prompt is denied.
async fn turn_end(c: &Client, ev: &mut Events, sid: &str, deadline: Instant) -> anyhow::Result<()> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let e = tokio::time::timeout(left, ev.recv())
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for the turn to end"))?;
        match e {
            Some(ClientEvent::Server(ServerMsg::ChatEvent {
                session_id,
                event: ChatEvent::TurnResult(r),
                ..
            })) if session_id == sid => {
                println!(
                    "turn ended: {}",
                    r.text.chars().take(200).collect::<String>()
                );
                return Ok(());
            }
            Some(ClientEvent::Server(ServerMsg::AgentEvent {
                session_id,
                event:
                    AgentEvent::PermissionAsk {
                        request_id,
                        tool_name,
                        summary,
                    },
            })) if session_id == sid => {
                println!("denying a further prompt: {tool_name}: {summary}");
                c.request(ClientMsg::PermissionReply {
                    session_id: sid.into(),
                    request_id,
                    allow: false,
                })
                .await?;
            }
            Some(ClientEvent::Disconnected) | None => bail!("disconnected"),
            _ => {}
        }
    }
}

fn text(s: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text(s.into())]
}

async fn run(sock: &str, project: &str, timeout: Duration) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    let c = Client::connect_local(sock).await?;
    let mut ev = c.events().expect("events");
    c.handshake().await?;
    c.request(ClientMsg::CreateProject {
        name: project.into(),
    })
    .await
    .context("CreateProject")?;
    let info = match c
        .request(ClientMsg::CreateSession {
            project_id: project.into(),
            base: None,
            agent: Some("claude".into()),
            prompt: None,
            chat: false,
        })
        .await?
    {
        ServerMsg::SessionCreated(i) => i,
        other => bail!("CreateSession: {other:?}"),
    };
    let sid = info.id.clone();
    println!("session {sid} in {}", info.worktree_path);

    // 1. The console agent's flags.
    let mut procs = Vec::new();
    while procs.is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
        procs = processes_with(&format!("--session-id {sid}"));
    }
    let console = procs.first().context("no claude process for the session")?;
    println!("console: {}", console.chars().take(160).collect::<String>());
    if console.contains("--dangerously-skip-permissions") {
        bail!("the console skips permissions: {console}");
    }
    if !console.contains("--model haiku") {
        bail!("no --model haiku: {console}");
    }

    // 2. Allow.
    c.request(ClientMsg::SwitchView {
        session_id: sid.clone(),
        view: ViewMode::Chat,
    })
    .await
    .context("SwitchView")?;
    let wt = Path::new(&info.worktree_path);
    c.request(ClientMsg::ChatSend {
        session_id: sid.clone(),
        blocks: text(
            "Use the Bash tool to run exactly this command: touch allowed.txt — then reply done.",
        ),
    })
    .await?;
    let (id, tool, summary) = next_ask(&mut ev, &sid, deadline).await?;
    println!("asked: {tool}: {summary}");
    if tool != "Bash" || wt.join("allowed.txt").exists() {
        bail!("expected a Bash prompt before the file exists");
    }
    let chat = processes_with(&sid);
    if let Some(p) = chat.iter().find(|p| p.contains(" -p ")) {
        if !p.contains("--permission-prompt-tool=mcp__vibe-ide__approve") {
            bail!("the chat process has no permission tool: {p}");
        }
        println!("chat process has the permission tool");
    }
    c.request(ClientMsg::PermissionReply {
        session_id: sid.clone(),
        request_id: id,
        allow: true,
    })
    .await?;
    turn_end(&c, &mut ev, &sid, deadline).await?;
    if !wt.join("allowed.txt").exists() {
        bail!("allowed.txt wasn't created after Allow");
    }
    println!("allowed.txt created after Allow");

    // 3. Deny.
    c.request(ClientMsg::ChatSend {
        session_id: sid.clone(),
        blocks: text(
            "Use the Bash tool to run exactly this command: touch denied.txt — if it is refused, \
             don't retry; just say so.",
        ),
    })
    .await?;
    let (id, tool, summary) = next_ask(&mut ev, &sid, deadline).await?;
    println!("asked: {tool}: {summary}");
    c.request(ClientMsg::PermissionReply {
        session_id: sid.clone(),
        request_id: id,
        allow: false,
    })
    .await?;
    turn_end(&c, &mut ev, &sid, deadline).await?;
    if wt.join("denied.txt").exists() {
        bail!("denied.txt exists after Deny");
    }
    println!("denied.txt not created after Deny");
    c.request(ClientMsg::EndSession {
        session_id: sid,
        cleanup: true,
        keep_branch: false,
    })
    .await
    .ok();
    Ok(())
}
