//! The ElevenLabs cloud voice against a local mock of its streaming TTS
//! API (never the real service): it speaks with a good key; a refused
//! key, no credit, or no answer in time fall back to Kokoro (a fake local
//! engine here) silently, with the reason in the debug log; and the next
//! utterance tries ElevenLabs again.
#![cfg(unix)]

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use common::*;
use vibe_client::jarvis::{DebugKind, ElevenLabsSettings, Event, Request, VoiceState};
use vibe_jarvis::app::Jarvis;
use vibe_jarvis::voice::VoiceSetup;
use vibe_jarvis::voice::elevenlabs::{ENGINE_ID, ElevenLabsEngine};
use vibe_jarvis::voice::engine::{
    LOCAL_ENGINE, PcmSink, Registry, SpeakOptions, TtsEngine, TtsError, VoiceChoice, speak,
};
use vibe_jarvis::voice::output::{AudioOut, Playback};
use vibe_voice::elevenlabs::{ElevenLabsTts, PCM_RATE, PREMADE_VOICES};

const KEY: &str = "sk_test_key";

/// How the mock answers one request.
#[derive(Clone)]
enum Reply {
    /// 200 with these 16-bit samples, sent in two writes split mid-sample.
    Audio(Vec<i16>),
    /// This status and JSON body.
    Status(u16, &'static str),
    /// Read the request, then say nothing for this long.
    Hang(Duration),
}

/// One request the mock got.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    key: Option<String>,
    body: serde_json::Value,
}

struct Mock {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

/// A mock answering the requests in order with `replies` (the last one
/// again when they run out).
fn mock(replies: Vec<Reply>) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = Arc::clone(&seen);
    thread::spawn(move || {
        for (i, conn) in listener.incoming().enumerate() {
            let Ok(conn) = conn else { return };
            let reply = replies[i.min(replies.len() - 1)].clone();
            let s = Arc::clone(&s);
            thread::spawn(move || serve(conn, reply, &s));
        }
    });
    Mock { url, seen }
}

fn serve(mut conn: TcpStream, reply: Reply, seen: &Mutex<Vec<Seen>>) {
    let mut reader = BufReader::new(conn.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let (mut len, mut key) = (0usize, None);
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).unwrap();
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        let (name, value) = h.split_once(':').unwrap();
        match name.to_ascii_lowercase().as_str() {
            "content-length" => len = value.trim().parse().unwrap(),
            "xi-api-key" => key = Some(value.trim().to_string()),
            _ => {}
        }
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body).unwrap();
    seen.lock().unwrap().push(Seen {
        method,
        path,
        key,
        body: serde_json::from_slice(&body).unwrap_or_default(),
    });
    match reply {
        Reply::Audio(samples) => {
            let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            );
            conn.write_all(head.as_bytes()).unwrap();
            // Split inside a sample: the client joins the halves.
            let cut = bytes.len() / 2 + 1;
            conn.write_all(&bytes[..cut]).unwrap();
            conn.flush().unwrap();
            thread::sleep(Duration::from_millis(20));
            conn.write_all(&bytes[cut..]).unwrap();
        }
        Reply::Status(code, json) => {
            let head = format!(
                "HTTP/1.1 {code} Refused\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                json.len()
            );
            conn.write_all(head.as_bytes()).unwrap();
            conn.write_all(json.as_bytes()).unwrap();
        }
        Reply::Hang(d) => thread::sleep(d),
    }
}

const INVALID_KEY: &str = r#"{"detail":{"status":"invalid_api_key","message":"Invalid API key"}}"#;
const QUOTA: &str = r#"{"detail":{"status":"quota_exceeded","message":"This request exceeds your quota of 10000. You have 3 credits remaining."}}"#;

/// The ElevenLabs engine on `url`, with the test key (short timeouts).
fn eleven(url: &str) -> Arc<ElevenLabsEngine> {
    let e = Arc::new(ElevenLabsEngine::new(ElevenLabsTts {
        base_url: url.into(),
        connect_timeout: Duration::from_secs(2),
        response_timeout: Duration::from_millis(400),
        read_timeout: Duration::from_millis(400),
        ..Default::default()
    }));
    e.set_account(&ElevenLabsSettings {
        api_key: Some(KEY.into()),
        model: "eleven_turbo_v2_5".into(),
        ..Default::default()
    });
    e
}

/// Kokoro's stand-in: one chunk of 7 samples per utterance.
#[derive(Default)]
struct FakeLocal {
    said: Mutex<Vec<(String, SpeakOptions)>>,
}

impl TtsEngine for FakeLocal {
    fn id(&self) -> &str {
        LOCAL_ENGINE
    }
    fn label(&self) -> String {
        "Kokoro (local)".into()
    }
    fn voices(&self) -> Vec<VoiceChoice> {
        Vec::new()
    }
    fn check(&self) -> Result<(), TtsError> {
        Ok(())
    }
    fn synthesize(
        &self,
        text: &str,
        opts: &SpeakOptions,
        sink: PcmSink<'_>,
    ) -> Result<(), TtsError> {
        self.said
            .lock()
            .unwrap()
            .push((text.to_string(), opts.clone()));
        sink(&[0.0; 7], 16_000);
        Ok(())
    }
}

fn registry(local: &Arc<FakeLocal>, cloud: &Arc<ElevenLabsEngine>) -> Registry {
    let mut r = Registry::new();
    r.register_engine(local.clone());
    r.register_engine(cloud.clone());
    r
}

fn george() -> SpeakOptions {
    SpeakOptions {
        voice: PREMADE_VOICES[0].0.into(),
        speed: 1.0,
    }
}

/// Speak `text` with ElevenLabs picked: how it went, and what came out
/// (samples, their rate).
fn say(r: &Registry, text: &str) -> (vibe_jarvis::voice::engine::Spoken, Vec<f32>, u32) {
    let (mut pcm, mut rate) = (Vec::new(), 0);
    let s = speak(r, ENGINE_ID, text, &george(), &mut |p, r| {
        pcm.extend_from_slice(p);
        rate = r;
        true
    })
    .unwrap();
    (s, pcm, rate)
}

#[test]
fn a_good_key_speaks_in_the_elevenlabs_voice() {
    let samples: Vec<i16> = (0..4801).map(|i| (i * 7 % 30000) as i16 - 15000).collect();
    let m = mock(vec![Reply::Audio(samples.clone())]);
    let local = Arc::new(FakeLocal::default());
    let r = registry(&local, &eleven(&m.url));
    let (s, pcm, rate) = say(&r, "The build is green, boss.");
    assert_eq!(s.engine, ENGINE_ID);
    assert_eq!(s.fell_back, None);
    assert_eq!(rate, PCM_RATE);
    // Every sample, in order, halves joined across the split.
    let want: Vec<f32> = samples.iter().map(|&s| s as f32 / 32768.0).collect();
    assert_eq!(pcm, want);
    assert!(local.said.lock().unwrap().is_empty());
    let seen = m.seen.lock().unwrap()[0].clone();
    assert_eq!(seen.method, "POST");
    assert_eq!(
        seen.path,
        format!(
            "/v1/text-to-speech/{}/stream?output_format=pcm_24000",
            PREMADE_VOICES[0].0
        )
    );
    assert_eq!(seen.key.as_deref(), Some(KEY));
    assert_eq!(seen.body["text"], "The build is green, boss.");
    assert_eq!(seen.body["model_id"], "eleven_turbo_v2_5");
}

/// ElevenLabs refuses (or doesn't answer): Kokoro speaks with its own
/// default voice, and why is kept for the debug log.
fn falls_back(reply: Reply, why: &str) {
    let m = mock(vec![reply]);
    let local = Arc::new(FakeLocal::default());
    let r = registry(&local, &eleven(&m.url));
    let (s, pcm, rate) = say(&r, "Tests passed.");
    assert_eq!(s.engine, LOCAL_ENGINE);
    let reason = s.fell_back.unwrap();
    assert!(reason.contains(why), "{reason}");
    assert!(!reason.contains(KEY), "{reason}");
    assert_eq!((pcm.len(), rate), (7, 16_000));
    let said = local.said.lock().unwrap();
    assert_eq!(said[0].0, "Tests passed.");
    assert_eq!(said[0].1.voice, "");
    assert_eq!(m.seen.lock().unwrap().len(), 1);
}

#[test]
fn a_refused_key_falls_back_to_kokoro() {
    falls_back(
        Reply::Status(401, INVALID_KEY),
        "the ElevenLabs key was refused: Invalid API key",
    );
}

#[test]
fn no_credit_falls_back_to_kokoro() {
    falls_back(
        Reply::Status(401, QUOTA),
        "out of ElevenLabs credit: This request exceeds your quota",
    );
    falls_back(Reply::Status(402, "{}"), "out of ElevenLabs credit");
}

#[test]
fn no_answer_in_time_falls_back_to_kokoro() {
    let start = Instant::now();
    falls_back(Reply::Hang(Duration::from_secs(3)), "ElevenLabs timed out");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn no_service_at_all_falls_back_to_kokoro() {
    // A port nobody listens on.
    let url = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let local = Arc::new(FakeLocal::default());
    let r = registry(&local, &eleven(&url));
    let (s, _, _) = say(&r, "Hello.");
    assert_eq!(s.engine, LOCAL_ENGINE);
    assert!(s.fell_back.unwrap().contains("ElevenLabs"));
}

#[test]
fn the_next_utterance_tries_elevenlabs_again() {
    let m = mock(vec![Reply::Status(401, QUOTA), Reply::Audio(vec![100; 10])]);
    let local = Arc::new(FakeLocal::default());
    let r = registry(&local, &eleven(&m.url));
    assert_eq!(say(&r, "one").0.engine, LOCAL_ENGINE);
    let (s, pcm, _) = say(&r, "two");
    assert_eq!(s.engine, ENGINE_ID);
    assert_eq!(pcm.len(), 10);
    assert_eq!(m.seen.lock().unwrap().len(), 2);
    assert_eq!(local.said.lock().unwrap().len(), 1);
}

#[test]
fn the_account_voices_are_read() {
    let m = mock(vec![Reply::Status(
        200,
        r#"{"voices":[{"voice_id":"clone1","name":"Boss clone","category":"cloned"},{"voice_id":"JBFqnCBsd6RMkjVDRZzb","name":"George","category":"premade"}]}"#,
    )]);
    let e = eleven(&m.url);
    assert_eq!(e.refresh_voices(), Ok(true));
    // Read once per key.
    assert_eq!(e.refresh_voices(), Ok(false));
    let v = e.voices();
    assert_eq!(v[0].id, PREMADE_VOICES[0].0);
    assert_eq!(v[1].label, "Boss clone (cloned)");
    let seen = m.seen.lock().unwrap()[0].clone();
    assert_eq!(
        (seen.method.as_str(), seen.path.as_str()),
        ("GET", "/v1/voices")
    );
}

// The app end to end: ElevenLabs picked in the settings, out of credit.

#[derive(Default)]
struct Out;
struct Play;
impl Playback for Play {
    fn write(&mut self, _: &[f32], _: u32) -> Result<(), String> {
        Ok(())
    }
    fn drain(&mut self, _: &AtomicBool) -> Result<(), String> {
        Ok(())
    }
    fn clear(&mut self) {}
}
impl AudioOut for Out {
    fn devices(&self) -> Vec<String> {
        Vec::new()
    }
    fn open(&self, _: &str) -> Result<Box<dyn Playback>, String> {
        Ok(Box::new(Play))
    }
}

async fn start(tmp: &Path, local: Arc<FakeLocal>, url: String) -> (Arc<Jarvis>, Arc<RecordingUi>) {
    setup_env();
    let mut cfg = app_config(tmp, vec![]);
    cfg.voice = Some(VoiceSetup {
        settings_path: Some(tmp.join("jarvis.json")),
        registry: Arc::new(move || {
            let mut r = Registry::new();
            r.register_engine(local.clone());
            // Its key comes from the settings file.
            r.register_engine(Arc::new(ElevenLabsEngine::new(ElevenLabsTts {
                base_url: url.clone(),
                response_timeout: Duration::from_millis(400),
                ..Default::default()
            })));
            r
        }),
        out: Arc::new(Out),
        kokoro: None,
    });
    let ui = Arc::new(RecordingUi::default());
    let jarvis = Jarvis::start(cfg, ui.clone()).await.unwrap();
    (jarvis, ui)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn out_of_credit_he_keeps_talking_in_kokoro_and_the_debug_log_says_why() {
    let m = mock(vec![Reply::Status(401, QUOTA)]);
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("jarvis.json"),
        format!(r#"{{"voice":{{"engine":"elevenlabs","elevenlabs":{{"api_key":"{KEY}"}}}}}}"#),
    )
    .unwrap();
    let local = Arc::new(FakeLocal::default());
    let (jarvis, ui) = start(tmp.path(), local.clone(), m.url.clone()).await;
    let status = jarvis.hub.status().voice;
    assert_eq!(status.settings.engine, ENGINE_ID);
    assert!(status.engines.iter().any(|e| e.id == ENGINE_ID));
    assert_eq!(status.voices[0].id, PREMADE_VOICES[0].0);

    let ev = vibe_client::jarvis::call(
        &jarvis.cfg.endpoint,
        Request::Ask {
            id: 1,
            text: "report the build".into(),
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(
            ev,
            Event::Answer {
                is_error: false,
                ..
            }
        ),
        "{ev:?}"
    );
    // Piece by piece (a sentence or two at a time).
    wait_for("spoken by Kokoro", || {
        !local.said.lock().unwrap().is_empty()
    })
    .await;
    wait_for("the reason in the debug log", || {
        jarvis.hub.panel().debug.iter().any(|d| {
            d.kind == DebugKind::Voice
                && d.text == "ElevenLabs (cloud) failed; Kokoro (local) spoke instead"
                && d.detail.contains("out of ElevenLabs credit")
        })
    })
    .await;
    // The speak request carried the key from the settings.
    assert!(
        m.seen
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.method == "POST" && s.key.as_deref() == Some(KEY))
    );
    // Silent: no toast, the voice isn't broken.
    assert!(ui.toasts.lock().unwrap().is_empty(), "{:?}", ui.toasts);
    assert_ne!(jarvis.hub.status().voice.state, VoiceState::Broken);
}
