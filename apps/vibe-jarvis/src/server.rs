//! The app's side of the Jarvis pipe ([`vibe_client::jarvis`]): one task
//! per client. GUIs subscribe to the panel; `vibe-jarvis mcp` sends tool
//! calls; `vibe-jarvis ask` and the panel's box send questions; GUIs
//! ask for gist cards (their hover cards).

use std::sync::Arc;

use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use vibe_client::jarvis::{Event, Request, line, read_line_capped};

use crate::app::Jarvis;

/// Accept clients until the listener fails.
pub async fn serve(mut listener: vibe_ipc::Listener, jarvis: Arc<Jarvis>) {
    loop {
        match listener.accept().await {
            Ok(stream) => {
                if !stream.peer_is_same_user() {
                    log::warn!("pipe: refused a client of another user");
                    continue;
                }
                tokio::spawn(client(stream, Arc::clone(&jarvis)));
            }
            Err(e) => {
                log::warn!("pipe: accept failed: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }
    }
}

async fn client(stream: vibe_ipc::Stream, jarvis: Arc<Jarvis>) {
    let (r, mut w) = tokio::io::split(stream);
    let (tx, mut rx) = mpsc::unbounded_channel::<Event>();
    let writer = tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            if w.write_all(line(&ev).as_bytes()).await.is_err() || w.flush().await.is_err() {
                break;
            }
        }
    });
    let mut r = BufReader::new(r);
    let mut buf = String::new();
    let mut forward: Option<tokio::task::JoinHandle<()>> = None;
    loop {
        buf.clear();
        match read_line_capped(&mut r, &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let text = buf.trim();
        if text.is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(text) {
            Ok(r) => r,
            Err(e) => {
                log::debug!("pipe: skipping an unknown request ({e})");
                continue;
            }
        };
        match req {
            Request::Subscribe => {
                if forward.is_some() {
                    continue;
                }
                let (panel, mut events) = jarvis.hub.subscribe();
                let _ = tx.send(Event::Panel(Box::new(panel)));
                if jarvis.hub.take_panel_request() {
                    let _ = tx.send(Event::ShowPanel);
                }
                let tx = tx.clone();
                let hub = Arc::clone(&jarvis.hub);
                forward = Some(tokio::spawn(async move {
                    loop {
                        match events.recv().await {
                            Ok(ev) => {
                                if tx.send(ev).is_err() {
                                    break;
                                }
                            }
                            // Too slow: it gets the whole panel again.
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                let (panel, again) = hub.subscribe();
                                events = again;
                                if tx.send(Event::Panel(Box::new(panel))).is_err() {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }));
            }
            Request::Ask { id, text } => {
                let jarvis = Arc::clone(&jarvis);
                let tx = tx.clone();
                tokio::spawn(async move {
                    let (text, is_error) = jarvis.ask(&text).await;
                    let _ = tx.send(Event::Answer { id, text, is_error });
                });
            }
            Request::Tool { id, name, args } => {
                let jarvis = Arc::clone(&jarvis);
                let tx = tx.clone();
                tokio::spawn(async move {
                    let (text, is_error, images) = jarvis.tool_call(&name, &args).await;
                    let _ = tx.send(Event::ToolResult {
                        id,
                        text,
                        is_error,
                        images,
                    });
                });
            }
            Request::ShowPanel => jarvis.open_panel(),
            Request::Gist {
                id,
                host,
                session_id,
            } => {
                let card = jarvis
                    .gists
                    .find(host.as_deref(), &session_id)
                    .map(Box::new);
                let _ = tx.send(Event::Gist {
                    id,
                    session_id,
                    card,
                });
            }
            Request::SetVoice { settings } => jarvis.set_voice(settings),
            Request::SetSafety { settings } => jarvis.set_safety(settings),
            Request::StopSpeaking => jarvis.stop_speaking(),
            Request::ResumeHeld => jarvis.resume_held(),
            Request::ClearHeld => jarvis.clear_held(),
            Request::Followed {
                id,
                outcome,
                gui,
                why,
            } => jarvis
                .hub
                .followed(id, crate::follow::FollowAck { outcome, gui, why }),
            Request::Listen
            | Request::Enroll
            | Request::CancelEnroll
            | Request::SetEars { .. }
            | Request::Mute { .. } => jarvis.ears_request(req),
        }
    }
    if let Some(f) = forward {
        f.abort();
    }
    drop(tx);
    let _ = writer.await;
}
