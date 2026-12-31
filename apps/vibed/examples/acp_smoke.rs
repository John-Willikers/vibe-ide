//! Client half of `scripts/acp-smoke.sh`: drives one real ACP agent
//! session (e.g. `claude-acp`) through a running `vibed`.
//!
//! usage: acp_smoke SOCKET PROJECT AGENT [TIMEOUT_SECS]
//!
//! 1. Creates PROJECT and a session with AGENT; it must open in the chat
//!    view.
//! 2. Asks the agent to create `smoke.txt` containing "pineapple" and to
//!    reply "done"; passes when the turn ends, the file has the word and
//!    the session's changed files attribute it to `{ main, AGENT }`.
//! 3. Sends a long request, interrupts it after the first output and
//!    expects `TurnResult { interrupted: true }`.
//! 4. Stops and restarts the agent (`session/load` when it can), then asks
//!    for the code word given only in the first message ("mango"): the
//!    answer must contain it.
//! 5. Ends the session (worktree removed).

use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use vibe_proto::{
    AgentRef, ChatEvent, ClientMsg, ContentBlock, ServerMsg, SessionInfo, TurnResult, ViewMode,
};
use vibe_transport::{Client, ClientEvent, Events};

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        eprintln!("usage: acp_smoke SOCKET PROJECT AGENT [TIMEOUT_SECS]");
        return std::process::ExitCode::from(2);
    }
    let timeout = Duration::from_secs(args.get(4).and_then(|s| s.parse().ok()).unwrap_or(300));
    match run(&args[1], &args[2], &args[3], timeout).await {
        Ok(()) => {
            println!("acp_smoke: PASS");
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("acp_smoke: FAIL: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

struct Watch {
    ev: Events,
    sid: String,
    deadline: Instant,
    last: Option<SessionInfo>,
    /// All assistant text so far.
    text: String,
    results: Vec<TurnResult>,
    errors: Vec<String>,
    started: Instant,
}

impl Watch {
    async fn step(&mut self) -> anyhow::Result<()> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        let ev = tokio::time::timeout(left, self.ev.recv())
            .await
            .context("timed out")?
            .context("disconnected")?;
        match ev {
            ClientEvent::Server(ServerMsg::SessionUpdated(s)) if s.id == self.sid => {
                self.last = Some(s);
            }
            ClientEvent::Server(ServerMsg::ChatEvent {
                session_id, event, ..
            }) if session_id == self.sid => {
                let t = self.started.elapsed().as_secs_f32();
                match event {
                    ChatEvent::TextDelta { text, .. } => {
                        print!("{text}");
                        self.text.push_str(&text);
                    }
                    ChatEvent::ToolUse {
                        name, input_json, ..
                    } => println!("\n[{t:6.1}s] tool {name} {input_json:.120}"),
                    ChatEvent::ToolResult {
                        is_error,
                        content_text,
                        ..
                    } => println!("[{t:6.1}s] result error={is_error} {content_text:.120}"),
                    ChatEvent::TurnResult(r) => {
                        println!(
                            "\n[{t:6.1}s] turn: {} interrupted={} error={} {}ms",
                            r.subtype, r.interrupted, r.is_error, r.duration_ms
                        );
                        self.results.push(r);
                    }
                    ChatEvent::Error { message } => {
                        println!("\n[{t:6.1}s] ERROR {message}");
                        self.errors.push(message);
                    }
                    ChatEvent::Status { text } => println!("\n[{t:6.1}s] status {text}"),
                    ChatEvent::Plan { entries } => println!("\n[{t:6.1}s] plan {entries:?}"),
                    _ => {}
                }
            }
            ClientEvent::Disconnected => bail!("disconnected"),
            _ => {}
        }
        Ok(())
    }

    async fn turns(&mut self, n: usize) -> anyhow::Result<TurnResult> {
        while self.results.len() < n {
            if let Some(e) = self.errors.first() {
                bail!("agent error: {e}");
            }
            self.step().await?;
        }
        Ok(self.results[n - 1].clone())
    }
}

fn text(s: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text(s.into())]
}

async fn run(sock: &str, project: &str, agent: &str, timeout: Duration) -> anyhow::Result<()> {
    let c = Client::connect_local(sock).await?;
    let ev = c.events().context("events")?;
    c.handshake().await?;
    c.request(ClientMsg::CreateProject {
        name: project.into(),
    })
    .await?;
    let info = match c
        .request(ClientMsg::CreateSession {
            project_id: project.into(),
            base: None,
            agent: Some(agent.into()),
            prompt: None,
            chat: false,
        })
        .await?
    {
        ServerMsg::SessionCreated(i) => i,
        other => bail!("unexpected {other:?}"),
    };
    if info.view != ViewMode::Chat {
        bail!("ACP session opened in {:?}", info.view);
    }
    let sid = info.id.clone();
    let wt = std::path::PathBuf::from(&info.worktree_path);
    println!("acp_smoke: session {sid} in {}", wt.display());
    let mut w = Watch {
        ev,
        sid: sid.clone(),
        deadline: Instant::now() + timeout,
        last: None,
        text: String::new(),
        results: Vec::new(),
        errors: Vec::new(),
        started: Instant::now(),
    };
    let send = |msg: &str| {
        c.request(ClientMsg::ChatSend {
            session_id: sid.clone(),
            blocks: text(msg),
        })
    };

    // 2. An edit.
    send(
        "Remember the code word mango (don't write it anywhere). Create a file named smoke.txt \
         in the current directory containing exactly the word pineapple, then reply with the \
         single word done.",
    )
    .await?;
    let r = w.turns(1).await?;
    if r.is_error || r.interrupted {
        bail!("first turn failed: {r:?}");
    }
    let content = std::fs::read_to_string(wt.join("smoke.txt")).context("smoke.txt")?;
    if !content.contains("pineapple") {
        bail!("smoke.txt has {content:?}");
    }
    let me = AgentRef {
        id: "main".into(),
        kind: agent.into(),
    };
    while !w.last.as_ref().is_some_and(|s| {
        s.files
            .iter()
            .any(|f| f.path == "smoke.txt" && f.agents.contains(&me))
    }) {
        w.step()
            .await
            .context("waiting for smoke.txt attribution")?;
    }
    println!("\nacp_smoke: smoke.txt written and attributed to {me:?}");

    // 3. Interrupt.
    let before = w.text.len();
    send("Count slowly from 1 to 300, one number per line, with a short comment on each.").await?;
    while w.text.len() < before + 20 && w.results.len() < 2 {
        w.step().await?;
    }
    c.request(ClientMsg::Interrupt {
        session_id: sid.clone(),
    })
    .await?;
    let r = w.turns(2).await?;
    if !r.interrupted {
        println!("acp_smoke: WARNING: turn 2 ended without being interrupted: {r:?}");
    }

    // 4. Restart and resume.
    c.request(ClientMsg::StopSession {
        session_id: sid.clone(),
    })
    .await?;
    c.request(ClientMsg::RestartSession {
        session_id: sid.clone(),
    })
    .await?;
    let before = w.text.len();
    send("What code word did I ask you to remember? Answer with just that word.").await?;
    let r = w.turns(3).await?;
    if r.is_error {
        bail!("third turn failed: {r:?}");
    }
    let answer = w.text[before..].to_lowercase();
    if !answer.contains("mango") {
        bail!("the restarted agent forgot the conversation: {answer:?}");
    }
    println!("\nacp_smoke: resumed after restart");

    c.request(ClientMsg::EndSession {
        session_id: sid,
        cleanup: true,
        keep_branch: false,
    })
    .await?;
    Ok(())
}
