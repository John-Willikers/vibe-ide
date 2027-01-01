//! Client half of `scripts/chat-smoke.sh`: drives one real Claude session
//! through the conversation view of a running `vibed`.
//!
//! usage: chat_smoke SOCKET PROJECT [TIMEOUT_SECS]
//!
//! 1. Creates PROJECT and a session whose console prompt is "reply with
//!    the word ready", and waits for that turn to finish (hooks: Idle).
//! 2. Switches to chat; the console turn must show up in the history.
//! 3. Sends "reply with the word pineapple"; passes when a `TextDelta`
//!    containing it and a `TurnResult` arrive.
//! 4. Sends a long request, interrupts it after the first text, and
//!    expects a `TurnResult { interrupted: true }`; then a follow-up turn
//!    ("mango") must still work in the same conversation.
//! 5. Switches back to the console and checks the agent runs again
//!    (`--resume`), then ends the session.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use vibe_proto::{
    AgentEvent, ChatEvent, ClientMsg, ContentBlock, ServerMsg, SessionInfo, SessionStatus,
    TurnResult, ViewMode,
};
use vibe_transport::{Client, ClientEvent, Events};

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: chat_smoke SOCKET PROJECT [TIMEOUT_SECS]");
        return std::process::ExitCode::from(2);
    }
    let timeout = Duration::from_secs(args.get(3).and_then(|s| s.parse().ok()).unwrap_or(300));
    match run(&args[1], &args[2], timeout).await {
        Ok(()) => {
            println!("chat_smoke: PASS");
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("chat_smoke: FAIL: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

struct Watch {
    ev: Events,
    sid: String,
    deadline: Instant,
    last: Option<SessionInfo>,
    /// Text per assistant message id.
    text: HashMap<String, String>,
    results: Vec<TurnResult>,
    pty: String,
    started: Instant,
    /// The console agent's Stop hook was seen.
    turn_done: bool,
}

impl Watch {
    async fn next(&mut self, what: &str) -> anyhow::Result<()> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        let ev = tokio::time::timeout(left, self.ev.recv())
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for {what}"))?;
        let t = self.started.elapsed().as_secs_f32();
        match ev {
            Some(ClientEvent::Server(ServerMsg::SessionUpdated(s))) if s.id == self.sid => {
                if self
                    .last
                    .as_ref()
                    .is_none_or(|l| l.status != s.status || l.view != s.view)
                {
                    println!("[{t:6.1}s] session {:?} / {:?}", s.view, s.status);
                }
                self.last = Some(s);
            }
            Some(ClientEvent::Server(ServerMsg::ChatEvent {
                session_id,
                seq,
                event,
            })) if session_id == self.sid => match &event {
                ChatEvent::TextDelta { id, text } => {
                    self.text.entry(id.clone()).or_default().push_str(text);
                }
                ChatEvent::TurnResult(r) => {
                    println!("[{t:6.1}s] #{seq} {event:?}");
                    self.results.push(r.clone());
                }
                _ => println!("[{t:6.1}s] #{seq} {}", short(&format!("{event:?}"))),
            },
            Some(ClientEvent::Server(ServerMsg::AgentEvent { session_id, event }))
                if session_id == self.sid =>
            {
                println!("[{t:6.1}s] agent {}", short(&format!("{event:?}")));
                if event == AgentEvent::TurnDone {
                    self.turn_done = true;
                }
            }
            Some(ClientEvent::Pty { bytes, .. }) => {
                self.pty.push_str(&String::from_utf8_lossy(&bytes));
            }
            Some(ClientEvent::Disconnected) | None => bail!("disconnected"),
            Some(_) => {}
        }
        Ok(())
    }

    async fn until(&mut self, what: &str, f: impl Fn(&Self) -> bool) -> anyhow::Result<()> {
        while !f(self) {
            self.next(what).await?;
        }
        Ok(())
    }

    fn any_text(&self, needle: &str) -> bool {
        self.text
            .values()
            .any(|t| t.to_lowercase().contains(needle))
    }
}

fn short(s: &str) -> String {
    let mut s = s.replace('\n', " ");
    if s.len() > 160 {
        let mut end = 160;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push('…');
    }
    s
}

/// The PTY output with escape sequences dropped (roughly), last 2000 chars.
fn screen_text(raw: &str) -> String {
    let mut out = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if c.is_ascii_alphabetic() || c == '~' {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if c == '\n' || !c.is_control() {
            out.push(c);
        }
    }
    let tail: Vec<char> = out.chars().rev().take(2000).collect();
    tail.into_iter().rev().collect()
}

fn text(s: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text(s.into())]
}

async fn send(c: &Client, sid: &str, msg: &str) -> anyhow::Result<()> {
    c.request(ClientMsg::ChatSend {
        session_id: sid.into(),
        blocks: text(msg),
    })
    .await
    .context("ChatSend")?;
    Ok(())
}

async fn switch(c: &Client, sid: &str, view: ViewMode) -> anyhow::Result<SessionInfo> {
    match c
        .request(ClientMsg::SwitchView {
            session_id: sid.into(),
            view,
        })
        .await?
    {
        ServerMsg::SessionUpdated(s) => Ok(s),
        other => bail!("SwitchView: {other:?}"),
    }
}

async fn run(sock: &str, project: &str, timeout: Duration) -> anyhow::Result<()> {
    let c = Client::connect_local(sock).await?;
    let ev = c.events().expect("events");
    c.handshake().await?;
    if let Err(e) = c
        .request(ClientMsg::CreateProject {
            name: project.into(),
        })
        .await
    {
        println!("create project: {e} (continuing)");
    }
    let info = match c
        .request(ClientMsg::CreateSession {
            project_id: project.into(),
            base: None,
            agent: None,
            prompt: Some("Reply with the word ready and nothing else. Use no tools.".into()),
            chat: false,
        })
        .await?
    {
        ServerMsg::SessionCreated(info) => info,
        other => bail!("unexpected {other:?}"),
    };
    let sid = info.id.clone();
    println!("session {sid} in {}", info.worktree_path);
    c.request(ClientMsg::Attach {
        session_id: sid.clone(),
        since_offset: None,
    })
    .await?;
    let mut w = Watch {
        ev,
        sid: sid.clone(),
        deadline: Instant::now() + timeout,
        last: None,
        text: HashMap::new(),
        results: Vec::new(),
        pty: String::new(),
        started: Instant::now(),
        turn_done: false,
    };

    // 1. The console turn: done at its Stop hook (`TurnDone`).
    w.until("console turn done", |w| {
        w.turn_done || w.pty.contains("Do you trust") || w.pty.contains("trust this folder")
    })
    .await?;
    if w.pty.contains("Do you trust") {
        bail!("Claude asked about folder trust");
    }
    println!("console turn done; screen:\n{}", screen_text(&w.pty));

    // 2. To chat, with the console turn imported.
    let s = switch(&c, &sid, ViewMode::Chat).await?;
    println!("switched: {:?} / {:?}", s.view, s.status);
    if s.view != ViewMode::Chat {
        bail!("view is {:?}", s.view);
    }
    let (history, _) = match c
        .request(ClientMsg::ChatHistory {
            session_id: sid.clone(),
            before: None,
            limit: 50,
        })
        .await?
    {
        ServerMsg::ChatHistory {
            events, has_more, ..
        } => (events, has_more),
        other => bail!("ChatHistory: {other:?}"),
    };
    println!("imported history: {} entries", history.len());
    for e in &history {
        println!("  #{} {}", e.seq, short(&format!("{:?}", e.event)));
    }
    let imported_prompt = history.iter().any(|e| {
        matches!(&e.event, ChatEvent::UserMessage { blocks, .. }
            if blocks.iter().any(|b| matches!(b, ContentBlock::Text(t) if t.contains("word ready"))))
    });
    let imported_reply = history.iter().any(
        |e| matches!(&e.event, ChatEvent::TextDelta { text, .. } if text.to_lowercase().contains("ready")),
    );
    if !imported_prompt || !imported_reply {
        bail!("console turn not imported (prompt {imported_prompt}, reply {imported_reply})");
    }

    // 3. Pineapple.
    send(
        &c,
        &sid,
        "Reply with the word pineapple and nothing else. Use no tools.",
    )
    .await?;
    w.until("pineapple", |w| {
        w.any_text("pineapple") && !w.results.is_empty()
    })
    .await?;
    let r = &w.results[0];
    if r.is_error {
        bail!("turn failed: {r:?}");
    }
    println!("PASS pineapple ({} ms)", r.duration_ms);

    // 4. Interrupt a long turn.
    let before = w.text.len();
    send(
        &c,
        &sid,
        "Write the numbers from 1 to 400 in words, one per line. Use no tools.",
    )
    .await?;
    w.until("long turn text", |w| w.text.len() > before).await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let r = c
        .request(ClientMsg::Interrupt {
            session_id: sid.clone(),
        })
        .await?;
    println!("interrupt: {r:?}");
    w.until("interrupted result", |w| w.results.len() >= 2)
        .await?;
    let r = &w.results[1];
    if !r.interrupted {
        bail!("turn not marked interrupted: {r:?}");
    }
    println!("PASS interrupt ({})", r.subtype);
    send(
        &c,
        &sid,
        "Reply with the word mango and nothing else. Use no tools.",
    )
    .await?;
    w.until("mango", |w| w.any_text("mango") && w.results.len() >= 3)
        .await?;
    if w.results[2].is_error {
        bail!("turn after interrupt failed: {:?}", w.results[2]);
    }
    println!("PASS resumable after interrupt");

    // 5. Back to the console.
    let s = switch(&c, &sid, ViewMode::Console).await?;
    println!("switched: {:?} / {:?}", s.view, s.status);
    if s.view != ViewMode::Console || matches!(s.status, SessionStatus::Exited { .. }) {
        bail!("console did not restart: {s:?}");
    }
    w.pty.clear();
    c.request(ClientMsg::Attach {
        session_id: sid.clone(),
        since_offset: None,
    })
    .await?;
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(8) {
        let _ = tokio::time::timeout(Duration::from_millis(500), w.next("console output")).await;
    }
    if let Some(s) = &w.last
        && matches!(s.status, SessionStatus::Exited { .. })
    {
        bail!(
            "console agent exited after the switch back: {s:?}\n{}",
            w.pty
        );
    }
    if !w.pty.to_lowercase().contains("mango") {
        println!("note: console screen doesn't show the chat turns (yet)");
    } else {
        println!("console shows the chat conversation");
    }
    println!("PASS console resumed");

    c.request(ClientMsg::EndSession {
        session_id: sid,
        cleanup: true,
        keep_branch: false,
    })
    .await?;
    Ok(())
}
