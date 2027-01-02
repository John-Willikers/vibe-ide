//! Jarvis's ears with a cloud transcriber, against a local mock WebSocket
//! server speaking ElevenLabs Scribe's realtime protocol and AssemblyAI's
//! v3 streaming one (never a real service). It hears the PCM the client
//! streams: talk (a tone) gets a partial transcript, a pause after it the
//! finished turn (Scribe's `committed_transcript`, AssemblyAI's
//! `end_of_turn`), with the text the test queued. The wake word, the voice
//! check and the fallback transcriber are the fakes of `common/fake_ears`.
#![cfg(unix)]

mod common;

use std::collections::VecDeque;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use common::ears::*;
use common::fake_ears::*;
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::http::StatusCode;
use tungstenite::{Message, accept_hdr};
use vibe_client::jarvis::{CloudSttSettings, SttChoice, Who};

#[derive(Clone, Copy, PartialEq)]
enum Proto {
    Scribe,
    AssemblyAi,
}

/// The mock service.
#[derive(Clone)]
struct Mock {
    url: String,
    /// Connections opened (sessions).
    opened: Arc<AtomicUsize>,
    /// What its turns say, one per finished turn.
    texts: Arc<Mutex<VecDeque<String>>>,
}

impl Mock {
    fn will_say(&self, text: &str) {
        self.texts.lock().unwrap().push_back(text.into());
    }

    fn sessions(&self) -> usize {
        self.opened.load(Ordering::SeqCst)
    }
}

/// How the mock behaves.
#[derive(Clone, Copy)]
struct Script {
    proto: Proto,
    /// Refuse the upgrade with 401.
    refuse: bool,
    /// A turn ends after this much quiet audio (ms) following talk.
    end_after_ms: u32,
    /// Never answer the client's end (commit / Terminate).
    silent_end: bool,
}

fn mock(script: Script) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let path = match script.proto {
        Proto::Scribe => "/v1/speech-to-text/realtime",
        Proto::AssemblyAi => "/v3/ws",
    };
    let m = Mock {
        url: format!("ws://{}{path}", listener.local_addr().unwrap()),
        opened: Arc::new(AtomicUsize::new(0)),
        texts: Arc::new(Mutex::new(VecDeque::new())),
    };
    let mm = m.clone();
    thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { return };
            mm.opened.fetch_add(1, Ordering::SeqCst);
            let mm = mm.clone();
            thread::spawn(move || serve(conn, script, &mm));
        }
    });
    m
}

/// Standard base64, decoded.
fn unbase64(s: &str) -> Vec<u8> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        _ => 63,
    };
    let bytes: Vec<u8> = s.bytes().filter(|c| *c != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            n |= u32::from(val(*c)) << (18 - 6 * i);
        }
        let take = chunk.len().saturating_sub(1);
        for i in 0..take {
            out.push((n >> (16 - 8 * i)) as u8);
        }
    }
    out
}

/// Talk in a frame of 16-bit PCM.
fn voiced(pcm: &[u8]) -> bool {
    let samples: Vec<f32> = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| f32::from(i16::from_le_bytes(*c)) / 32768.0)
        .collect();
    let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32).sqrt();
    rms > 0.02
}

/// One session: turns from the audio, as the service would.
fn serve(conn: TcpStream, script: Script, m: &Mock) {
    let ws = accept_hdr(conn, |_req: &Request, resp: Response| {
        if script.refuse {
            let mut err = ErrorResponse::new(Some(r#"{"detail":"Invalid API key"}"#.into()));
            *err.status_mut() = StatusCode::UNAUTHORIZED;
            return Err(err);
        }
        Ok(resp)
    });
    let Ok(mut ws) = ws else { return };
    let hello = match script.proto {
        Proto::Scribe => r#"{"message_type":"session_started","session_id":"s1","config":{}}"#,
        Proto::AssemblyAi => r#"{"type":"Begin","id":"s1","expires_at":1767000000}"#,
    };
    ws.send(Message::text(hello)).unwrap();
    // Talk heard in the turn so far, and quiet audio since (ms).
    let (mut talking, mut quiet_ms, mut order) = (false, 0u32, 0u64);
    while let Ok(msg) = ws.read() {
        let pcm = match (&msg, script.proto) {
            (Message::Text(t), Proto::Scribe) => {
                let v: serde_json::Value = serde_json::from_str(t.as_str()).unwrap();
                if v["commit"] == true && script.silent_end {
                    continue;
                }
                if v["commit"] == true {
                    // The client's end: nothing in progress to add.
                    ws.close(None).ok();
                    while ws.read().is_ok() {}
                    return;
                }
                unbase64(v["audio_base_64"].as_str().unwrap_or_default())
            }
            (Message::Text(t), Proto::AssemblyAi) if t.contains("Terminate") => {
                ws.send(Message::text(r#"{"type":"Termination"}"#)).ok();
                ws.close(None).ok();
                while ws.read().is_ok() {}
                return;
            }
            (Message::Binary(b), Proto::AssemblyAi) => b.to_vec(),
            (Message::Close(_), _) => return,
            _ => continue,
        };
        let ms = (pcm.len() / 32) as u32;
        if voiced(&pcm) {
            quiet_ms = 0;
            if !talking {
                talking = true;
                let partial = match script.proto {
                    Proto::Scribe => {
                        r#"{"message_type":"partial_transcript","text":"hey"}"#.to_string()
                    }
                    Proto::AssemblyAi => format!(
                        r#"{{"type":"Turn","turn_order":{order},"end_of_turn":false,"turn_is_formatted":false,"transcript":"hey"}}"#
                    ),
                };
                if ws.send(Message::text(partial)).is_err() {
                    return;
                }
            }
            continue;
        }
        quiet_ms += ms;
        if talking && quiet_ms >= script.end_after_ms {
            talking = false;
            let text = m.texts.lock().unwrap().pop_front().unwrap_or_default();
            let done = match script.proto {
                Proto::Scribe => vec![format!(
                    r#"{{"message_type":"committed_transcript","text":{}}}"#,
                    serde_json::to_string(&text).unwrap()
                )],
                Proto::AssemblyAi => vec![
                    format!(
                        r#"{{"type":"Turn","turn_order":{order},"end_of_turn":true,"turn_is_formatted":false,"transcript":{}}}"#,
                        serde_json::to_string(&text.to_lowercase()).unwrap()
                    ),
                    format!(
                        r#"{{"type":"Turn","turn_order":{order},"end_of_turn":true,"turn_is_formatted":true,"transcript":{}}}"#,
                        serde_json::to_string(&text).unwrap()
                    ),
                ],
            };
            order += 1;
            for d in done {
                if ws.send(Message::text(d)).is_err() {
                    return;
                }
            }
        }
    }
}

/// A rig listening through `url` (its own cloud, no key: a local mock).
/// Only the service's end of turn ends a cloud line here (the long
/// silence fallback is out of reach: the mock gets audio at near real
/// time, the scripted microphone plays four times faster).
async fn cloud_rig(url: &str, model: &str) -> (Rig, FakeEngines) {
    cloud_rig_with(url, model, true, Duration::from_secs(60)).await
}

/// [`cloud_rig`], enrolled or not, a cloud line ending after
/// `max_silence` of quiet whatever the service says.
async fn cloud_rig_with(
    url: &str,
    model: &str,
    enrolled: bool,
    max_silence: Duration,
) -> (Rig, FakeEngines) {
    let (r, e) = fake_rig_tuned(false, enrolled, |l| {
        l.cloud_max_silence = max_silence;
        l.max_utterance = Duration::from_secs(60);
    })
    .await;
    let mut settings = r.jarvis.hub.status().ears.settings;
    settings.stt = SttChoice::Cloud;
    settings.cloud_stt = CloudSttSettings {
        model: model.into(),
        base_url: url.into(),
        ..CloudSttSettings::default()
    };
    r.jarvis
        .ears_request(vibe_client::jarvis::Request::SetEars { settings });
    r.wait("the cloud set", || {
        r.jarvis.hub.status().ears.stt.starts_with("cloud:")
    })
    .await;
    (r, e)
}

const SCRIBE: &str = "elevenlabs/scribe-v3-live";
const ASSEMBLYAI: &str = "assemblyai/assemblyai-stt-3-7-realtime";

#[tokio::test]
async fn the_cloud_hears_the_lines_and_nothing_is_streamed_while_idle() {
    let m = mock(Script {
        proto: Proto::Scribe,
        refuse: false,
        end_after_ms: 600,
        silent_end: false,
    });
    let (r, e) = cloud_rig(&m.url, SCRIBE).await;
    assert_eq!(
        r.jarvis.hub.status().ears.stt,
        "cloud: ElevenLabs Scribe v3 Live (Jarvis's own key)"
    );
    // Idle: talk in the room (the user's and someone else's) never leaves
    // the machine.
    r.mic.play(&talk(USER_HZ));
    r.mic.play(&talk(OTHER_HZ));
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(m.sessions(), 0, "streamed while idle");
    // The wake word: the line goes to the cloud, its text to the brain.
    m.will_say("Hey Jarvis, what's running?");
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    assert_eq!(m.sessions(), 1);
    let line = heard_lines(&r).pop().unwrap();
    assert!(
        line.contains("heard by cloud: ElevenLabs Scribe v3 Live (its end of turn)"),
        "{line}"
    );
    assert!(line.contains("s after the speech ended"), "{line}");
    // In the conversation: the next line too, a session of its own.
    r.wait_idle().await;
    m.will_say("And the server?");
    r.mic.play(&talk(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: And the server").await;
    assert_eq!(m.sessions(), 2);
    // The local transcriber never ran.
    assert!(e.audio.lock().unwrap().is_empty());
    // The voice check still ran on the line's audio.
    assert!(
        r.ears_log()
            .iter()
            .filter(|l| l.starts_with("accepted: the user's voice"))
            .count()
            >= 2,
        "{:#?}",
        r.ears_log()
    );
}

#[tokio::test]
async fn assemblyais_end_of_turn_ends_the_line() {
    let m = mock(Script {
        proto: Proto::AssemblyAi,
        refuse: false,
        end_after_ms: 400,
        silent_end: false,
    });
    let (r, e) = cloud_rig(&m.url, ASSEMBLYAI).await;
    m.will_say("Hey Jarvis, what's running?");
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    let line = heard_lines(&r).pop().unwrap();
    assert!(
        line.contains("heard by cloud: AssemblyAI") && line.contains("(its end of turn)"),
        "{line}"
    );
    assert!(e.audio.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_refused_key_or_no_service_falls_back_to_local_for_the_line() {
    let m = mock(Script {
        proto: Proto::Scribe,
        refuse: true,
        end_after_ms: 600,
        silent_end: false,
    });
    let (r, e) = cloud_rig(&m.url, SCRIBE).await;
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    r.wait_log("the cloud speech to text failed: this line is heard locally | ")
        .await;
    let why = r
        .ears_log()
        .into_iter()
        .find(|l| l.starts_with("the cloud speech to text failed"))
        .unwrap();
    assert!(why.contains("401"), "{why}");
    let line = heard_lines(&r).pop().unwrap();
    assert!(line.contains("heard by local"), "{line}");
    // All of the line reached the local transcriber (from before the
    // wake word), not just what came after the cloud gave up.
    assert!(toned_secs(&e.last_audio()) > 1.4);
    // Silently: nothing said about it.
    assert!(
        !r.conv()
            .iter()
            .any(|(w, t)| *w != Who::User && t.contains("cloud")),
        "{:#?}",
        r.conv()
    );
    // Nothing listening there at all: local too.
    let gone = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}/v1", gone.local_addr().unwrap());
    drop(gone);
    let mut settings = r.jarvis.hub.status().ears.settings;
    settings.cloud_stt.base_url = url;
    r.jarvis
        .ears_request(vibe_client::jarvis::Request::SetEars { settings });
    r.wait_idle().await;
    let before = heard_lines(&r).len();
    say(&r, &e, "And the server").await;
    r.wait_said(Who::Jarvis, "You asked: And the server").await;
    let line = heard_lines(&r)[before..].last().cloned().unwrap();
    assert!(line.contains("heard by local"), "{line}");
}

#[tokio::test]
async fn a_pause_mid_sentence_stays_one_cloud_line() {
    // Like Scribe's VAD: a turn ends after 1.5 s of quiet.
    let m = mock(Script {
        proto: Proto::Scribe,
        refuse: false,
        end_after_ms: 1500,
        silent_end: false,
    });
    let (r, _e) = cloud_rig(&m.url, SCRIBE).await;
    m.will_say("Hey Jarvis, what's running?");
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    r.wait_idle().await;
    m.will_say("And the server, the one in the closet.");
    let mut line = talk(USER_HZ);
    line.extend(pause(1.0));
    line.extend(talk(USER_HZ));
    r.mic.play(&line);
    r.wait_said(
        Who::Jarvis,
        "You asked: And the server, the one in the closet",
    )
    .await;
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let lines = heard_lines(&r);
    assert_eq!(lines.len(), 2, "{lines:#?}");
    assert!(heard_secs(&lines[1]) > 3.3, "{}", lines[1]);
}

#[tokio::test]
async fn another_voice_heard_by_the_cloud_isnt_answered() {
    let m = mock(Script {
        proto: Proto::Scribe,
        refuse: false,
        end_after_ms: 600,
        silent_end: false,
    });
    let (r, _e) = cloud_rig(&m.url, SCRIBE).await;
    // The TV says the wake word: the line goes to the cloud (a wake), and
    // the voice check on its audio drops it.
    m.will_say("Hey Jarvis, what's running?");
    r.mic.play(&wake(OTHER_HZ));
    r.wait_log("ignored: another voice").await;
    r.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(answers(&r), 0, "{:#?}", r.conv());
    let line = heard_lines(&r).pop().unwrap();
    assert!(line.contains("heard by cloud"), "{line}");
}

#[tokio::test]
async fn without_a_voiceprint_only_wakes_go_to_the_cloud() {
    let m = mock(Script {
        proto: Proto::Scribe,
        refuse: false,
        end_after_ms: 600,
        silent_end: false,
    });
    let (r, e) = cloud_rig_with(&m.url, SCRIBE, false, Duration::from_secs(60)).await;
    // A reply after he speaks up (no wake word, no voiceprint): never
    // streamed (and ignored).
    r.jarvis.on_host_event("box", &done("s1", "Fix the parser"));
    r.wait_log("follow-up: listening").await;
    e.will_hear("Sure merge it now", 0.8);
    r.mic.play(&talk(USER_HZ));
    r.wait_log("ignored: no voiceprint, conversation lines need one")
        .await;
    assert_eq!(m.sessions(), 0);
    let line = heard_lines(&r).pop().unwrap();
    assert!(line.contains("heard by local"), "{line}");
    // The wake word still goes to the cloud.
    r.wait_idle().await;
    m.will_say("Hey Jarvis, what's running?");
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    assert_eq!(m.sessions(), 1);
}

#[tokio::test]
async fn a_turn_the_service_never_finishes_is_heard_locally() {
    // Never ends a turn, never answers the end: only "hey" so far.
    let m = mock(Script {
        proto: Proto::Scribe,
        refuse: false,
        end_after_ms: u32::MAX,
        silent_end: true,
    });
    let (r, e) = cloud_rig_with(&m.url, SCRIBE, true, Duration::from_millis(1500)).await;
    e.will_hear("A jarvis what's running", 0.8);
    r.mic.play(&wake(USER_HZ));
    r.wait_said(Who::Jarvis, "You asked: What's running").await;
    let why = r
        .ears_log()
        .into_iter()
        .find(|l| l.starts_with("the cloud speech to text failed"))
        .unwrap();
    assert!(why.contains("never finished the turn"), "{why}");
    let line = heard_lines(&r).pop().unwrap();
    assert!(line.contains("heard by local"), "{line}");
    // Answered once, with the whole line (not the cloud's "hey").
    assert_eq!(answers(&r), 1, "{:#?}", r.conv());
    assert!(toned_secs(&e.last_audio()) > 1.4);
}

fn done(session: &str, title: &str) -> vibe_jarvis::snapshot::HostEvent {
    vibe_jarvis::snapshot::HostEvent {
        at_ms: vibe_client::jarvis::now_ms(),
        kind: vibe_jarvis::snapshot::HostEventKind::SessionDone,
        session_id: Some(session.into()),
        project_id: None,
        title: title.into(),
        body: String::new(),
        background: false,
    }
}
