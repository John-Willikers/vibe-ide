//! The cloud live client against a local mock WebSocket server that speaks
//! AssemblyAI's v3 streaming protocol (recorded `Turn` messages). Never
//! touches a real service.

use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::http::StatusCode;
use tungstenite::protocol::CloseFrame;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Message, accept_hdr};
use vibe_voice::VoiceError;
use vibe_voice::cloud::{CloudOptions, CloudStream, FINISH_WAIT, test_session};

/// What the server saw.
#[derive(Debug, Default)]
struct Seen {
    uri: String,
    auth: Option<String>,
    /// Bytes of audio, and the frame sizes.
    audio_bytes: usize,
    frames: Vec<usize>,
    terminated: bool,
}

/// How the mock behaves.
#[derive(Clone, Copy)]
enum Script {
    /// Replay the turns as audio arrives; answer Terminate with the
    /// formatted last turn and Termination.
    Dictation,
    /// Like Dictation, but never answer Terminate.
    Silent,
    /// Refuse the upgrade with 401.
    Unauthorized,
    /// Accept, then close with 1008 after the first audio frame.
    CloseAfterAudio,
}

/// A recorded session: (after this many audio frames, message).
const TURNS: &[(usize, &str)] = &[
    (
        1,
        r#"{"type":"Turn","turn_order":0,"turn_is_formatted":false,"end_of_turn":false,"transcript":"hey","end_of_turn_confidence":0.1,"words":[]}"#,
    ),
    (
        2,
        r#"{"type":"Turn","turn_order":0,"turn_is_formatted":false,"end_of_turn":false,"transcript":"hey claude fix the","words":[]}"#,
    ),
    (
        3,
        r#"{"type":"Turn","turn_order":0,"turn_is_formatted":true,"end_of_turn":true,"transcript":"Hey Claude, fix the worktree.","words":[]}"#,
    ),
    (
        4,
        r#"{"type":"Turn","turn_order":1,"turn_is_formatted":false,"end_of_turn":false,"transcript":"then open a","words":[]}"#,
    ),
    (5, r#"{"type":"openrouter.keepalive"}"#),
];
const LAST_TURN: &str = r#"{"type":"Turn","turn_order":1,"turn_is_formatted":true,"end_of_turn":true,"transcript":"Then open a PR.","words":[]}"#;

fn serve(script: Script) -> (String, mpsc::Receiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}/v3/ws", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut seen = Seen::default();
        let ws = accept_hdr(stream, |req: &Request, resp: Response| {
            seen.uri = req.uri().to_string();
            seen.auth = req
                .headers()
                .get("authorization")
                .map(|v| v.to_str().unwrap().to_string());
            if matches!(script, Script::Unauthorized) {
                let mut err = ErrorResponse::new(Some(r#"{"error":"Invalid API key"}"#.into()));
                *err.status_mut() = StatusCode::UNAUTHORIZED;
                return Err(err);
            }
            Ok(resp)
        });
        let Ok(mut ws) = ws else {
            tx.send(seen).ok();
            return;
        };
        ws.send(Message::text(
            r#"{"type":"Begin","id":"s1","expires_at":1767000000}"#,
        ))
        .unwrap();
        let mut next = 0;
        loop {
            let msg = match ws.read() {
                Ok(m) => m,
                Err(_) => break,
            };
            match msg {
                Message::Binary(b) => {
                    seen.audio_bytes += b.len();
                    seen.frames.push(b.len());
                    if matches!(script, Script::CloseAfterAudio) {
                        ws.close(Some(CloseFrame {
                            code: CloseCode::Policy,
                            reason: "Unauthorized Connection: Insufficient funds".into(),
                        }))
                        .ok();
                        // Let the close go out, then stop.
                        while ws.read().is_ok() {}
                        break;
                    }
                    while next < TURNS.len() && TURNS[next].0 <= seen.frames.len() {
                        ws.send(Message::text(TURNS[next].1)).unwrap();
                        next += 1;
                    }
                }
                Message::Text(t) if t.contains("Terminate") => {
                    seen.terminated = true;
                    if matches!(script, Script::Silent) {
                        // Never answers; the client gives up on its own.
                        thread::sleep(FINISH_WAIT + Duration::from_secs(2));
                        break;
                    }
                    ws.send(Message::text(LAST_TURN)).unwrap();
                    ws.send(Message::text(
                        r#"{"type":"Termination","audio_duration_seconds":1,"session_duration_seconds":1}"#,
                    ))
                    .unwrap();
                    ws.close(None).ok();
                    while ws.read().is_ok() {}
                    break;
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        tx.send(seen).ok();
    });
    (url, rx)
}

fn opts(url: &str) -> CloudOptions {
    CloudOptions {
        url: url.into(),
        model: "assemblyai/assemblyai-stt-3-7-realtime".into(),
        api_key: Some("aai-key".into()),
        sample_rate: 16_000,
        keyterms: vec!["Claude".into(), "worktree".into()],
    }
}

/// 50 ms of quiet audio.
fn chunk() -> Vec<f32> {
    vec![0.01; 800]
}

/// Pushes audio until `want` shows up (or a few seconds pass).
fn push_until(s: &mut CloudStream, want: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut text = String::new();
    while Instant::now() < deadline {
        text = s.push(&chunk()).unwrap();
        if text == want {
            return text;
        }
        thread::sleep(Duration::from_millis(20));
    }
    text
}

#[test]
fn turns_assemble_into_the_final_text() {
    let (url, seen) = serve(Script::Dictation);
    let mut s = CloudStream::connect(&opts(&url)).unwrap();
    // Partial turns replace each other; a finished turn stays.
    assert_eq!(
        push_until(&mut s, "hey claude fix the"),
        "hey claude fix the"
    );
    assert_eq!(
        push_until(&mut s, "Hey Claude, fix the worktree. then open a"),
        "Hey Claude, fix the worktree. then open a"
    );
    // A turn in progress: not the end of the speaker's turn.
    assert!(!s.turn_ended());
    assert!(s.begun());
    let t = Instant::now();
    let text = s.finish().unwrap();
    assert_eq!(text, "Hey Claude, fix the worktree. Then open a PR.");
    assert!(t.elapsed() < FINISH_WAIT, "{:?}", t.elapsed());

    let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(seen.terminated);
    // Session parameters and the key (bare for AssemblyAI).
    assert!(
        seen.uri
            .starts_with("/v3/ws?speech_model=assemblyai-stt-3-7-realtime&sample_rate=16000"),
        "{}",
        seen.uri
    );
    assert!(seen.uri.contains("encoding=pcm_s16le"), "{}", seen.uri);
    assert!(seen.uri.contains("format_turns=true"), "{}", seen.uri);
    assert!(
        seen.uri
            .contains("keyterms_prompt=%5B%22Claude%22%2C%22worktree%22%5D"),
        "{}",
        seen.uri
    );
    assert_eq!(seen.auth.as_deref(), Some("aai-key"));
    // 50 ms frames of 16-bit samples.
    assert!(seen.frames.iter().all(|&n| n == 1600), "{:?}", seen.frames);
    assert_eq!(seen.audio_bytes % 1600, 0);
}

#[test]
fn finish_gives_up_after_its_limit_with_the_text_so_far() {
    let (url, _seen) = serve(Script::Silent);
    let mut s = CloudStream::connect(&opts(&url)).unwrap();
    push_until(&mut s, "Hey Claude, fix the worktree. then open a");
    let t = Instant::now();
    let text = s.finish().unwrap();
    let took = t.elapsed();
    assert_eq!(text, "Hey Claude, fix the worktree. then open a");
    assert!(took >= FINISH_WAIT, "{took:?}");
    assert!(took < FINISH_WAIT + Duration::from_millis(700), "{took:?}");
}

#[test]
fn a_rejected_key_is_a_clear_error() {
    let (url, seen) = serve(Script::Unauthorized);
    let err = CloudStream::connect(&opts(&url)).unwrap_err();
    assert!(matches!(err, VoiceError::Cloud(_)), "{err}");
    let msg = err.to_string();
    assert!(
        msg.contains("API key was rejected") && msg.contains("401"),
        "{msg}"
    );
    assert!(msg.contains("Invalid API key"), "{msg}");
    let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(seen.auth.as_deref(), Some("aai-key"));
}

#[test]
fn a_close_mid_session_ends_it_with_the_reason() {
    let (url, _seen) = serve(Script::CloseAfterAudio);
    let mut s = CloudStream::connect(&opts(&url)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let err = loop {
        match s.push(&chunk()) {
            Ok(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(t) => panic!("no error, text {t:?}"),
            Err(e) => break e,
        }
    };
    let msg = err.to_string();
    assert!(
        msg.contains("Insufficient funds") && msg.contains("1008"),
        "{msg}"
    );
    // Later calls keep failing the same way.
    assert!(s.push(&chunk()).is_err());
    assert!(s.finish().is_err());
}

#[test]
fn nothing_listening_fails_fast() {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let t = Instant::now();
    let err = CloudStream::connect(&opts(&format!("ws://127.0.0.1:{port}/"))).unwrap_err();
    assert!(err.to_string().contains("can't connect"), "{err}");
    assert!(t.elapsed() < Duration::from_secs(3));
}

#[test]
fn test_button_session() {
    let (url, seen) = serve(Script::Dictation);
    let report = test_session(&opts(&url), Duration::from_millis(300)).unwrap();
    assert!(report.contains("Connected"), "{report}");
    assert!(
        seen.recv_timeout(Duration::from_secs(5))
            .unwrap()
            .terminated
    );
}

/// A Scribe session: JSON audio chunks in, partial/committed segments out;
/// the final commit is answered with the last segment.
fn serve_scribe() -> (String, mpsc::Receiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}/api/alpha/realtime", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut seen = Seen::default();
        let mut ws = accept_hdr(stream, |req: &Request, resp: Response| {
            seen.uri = req.uri().to_string();
            seen.auth = req
                .headers()
                .get("authorization")
                .map(|v| v.to_str().unwrap().to_string());
            Ok(resp)
        })
        .unwrap();
        ws.send(Message::text(
            r#"{"message_type":"session_started","session_id":"s1","config":{}}"#,
        ))
        .unwrap();
        let script = [
            (
                1,
                r#"{"message_type":"partial_transcript","text":"hey claude"}"#,
            ),
            (
                2,
                r#"{"message_type":"committed_transcript","text":"Hey Claude, fix the worktree."}"#,
            ),
            (
                3,
                r#"{"message_type":"partial_transcript","text":"then open"}"#,
            ),
        ];
        let mut next = 0;
        while let Ok(msg) = ws.read() {
            let Message::Text(t) = msg else { continue };
            let v: serde_json::Value = serde_json::from_str(t.as_str()).unwrap();
            assert_eq!(v["message_type"], "input_audio_chunk");
            assert_eq!(v["sample_rate"], 16000);
            let audio = v["audio_base_64"].as_str().unwrap();
            if v["commit"] == true {
                seen.terminated = true;
                assert_eq!(audio, "");
                ws.send(Message::text(
                    r#"{"message_type":"committed_transcript","text":"Then open a PR."}"#,
                ))
                .unwrap();
                ws.close(None).ok();
                while ws.read().is_ok() {}
                break;
            }
            // 50 ms of 16-bit audio is 1600 bytes: 2136 base64 characters.
            seen.frames.push(audio.len());
            while next < script.len() && script[next].0 <= seen.frames.len() {
                ws.send(Message::text(script[next].1)).unwrap();
                next += 1;
            }
        }
        tx.send(seen).ok();
    });
    (url, rx)
}

#[test]
fn scribe_segments_assemble_into_the_final_text() {
    let (url, seen) = serve_scribe();
    let mut o = opts(&url);
    o.model = "elevenlabs/scribe-v3-live".into();
    let mut s = CloudStream::connect(&o).unwrap();
    assert_eq!(push_until(&mut s, "hey claude"), "hey claude");
    assert_eq!(
        push_until(&mut s, "Hey Claude, fix the worktree. then open"),
        "Hey Claude, fix the worktree. then open"
    );
    assert!(!s.turn_ended());
    assert!(s.begun());
    let t = Instant::now();
    assert_eq!(
        s.finish().unwrap(),
        "Hey Claude, fix the worktree. Then open a PR."
    );
    assert!(t.elapsed() < FINISH_WAIT, "{:?}", t.elapsed());
    let seen = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(seen.terminated);
    assert!(
        seen.uri
            .contains("model_id=scribe_v3_live&audio_format=pcm_16000&commit_strategy=vad"),
        "{}",
        seen.uri
    );
    assert!(!seen.uri.contains("keyterms"), "{}", seen.uri);
    assert!(seen.frames.iter().all(|&n| n == 2136), "{:?}", seen.frames);
}
