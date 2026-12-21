//! The OpenAI-compatible transcriber against a local mock server. Never
//! touches a real API.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;

use vibe_voice::{
    OpenAiCompatTranscriber, Recording, Transcriber, VoiceConfig, VoiceError, VoiceProvider,
    transcriber,
};

/// A multipart part: (name, filename, content-type, data).
type Part = (String, Option<String>, Option<String>, Vec<u8>);

#[derive(Debug)]
struct Captured {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Captured {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn parts(&self) -> Vec<Part> {
        let ct = self.header("content-type").expect("content-type");
        let boundary = ct.split("boundary=").nth(1).expect("boundary").to_string();
        let delim = format!("--{boundary}").into_bytes();
        let mut parts = Vec::new();
        let body = &self.body;
        let mut starts = Vec::new();
        let mut i = 0;
        while i + delim.len() <= body.len() {
            if body[i..].starts_with(&delim) {
                starts.push(i);
                i += delim.len();
            } else {
                i += 1;
            }
        }
        assert!(
            body[*starts.last().unwrap()..].starts_with(format!("--{boundary}--\r\n").as_bytes()),
            "closing delimiter"
        );
        for w in starts.windows(2) {
            let part = &body[w[0] + delim.len() + 2..w[1] - 2]; // skip CRLF after delim, before next
            let split = part
                .windows(4)
                .position(|x| x == b"\r\n\r\n")
                .expect("part header end");
            let head = String::from_utf8(part[..split].to_vec()).unwrap();
            let data = part[split + 4..].to_vec();
            let mut name = String::new();
            let mut filename = None;
            let mut ctype = None;
            for line in head.split("\r\n") {
                let lower = line.to_ascii_lowercase();
                if lower.starts_with("content-disposition:") {
                    for attr in line.split(';').skip(1) {
                        let (k, v) = attr.trim().split_once('=').unwrap();
                        let v = v.trim_matches('"').to_string();
                        match k {
                            "name" => name = v,
                            "filename" => filename = Some(v),
                            _ => {}
                        }
                    }
                } else if lower.starts_with("content-type:") {
                    ctype = Some(line["content-type:".len()..].trim().to_string());
                }
            }
            parts.push((name, filename, ctype, data));
        }
        parts
    }

    fn field(&self, name: &str) -> Option<String> {
        self.parts()
            .into_iter()
            .find(|p| p.0 == name)
            .map(|p| String::from_utf8(p.3).unwrap())
    }
}

/// Serves one request with `status` and `body`; returns the base URL and a
/// receiver for what the client sent.
fn mock_server(status: u16, reply: &'static str) -> (String, mpsc::Receiver<Captured>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let mut it = line.split_whitespace();
        let method = it.next().unwrap().to_string();
        let path = it.next().unwrap().to_string();
        let mut headers = Vec::new();
        loop {
            let mut h = String::new();
            reader.read_line(&mut h).unwrap();
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            let (k, v) = h.split_once(':').unwrap();
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
        let len: usize = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .map(|(_, v)| v.parse().unwrap())
            .expect("content-length");
        let mut body = vec![0; len];
        reader.read_exact(&mut body).unwrap();
        tx.send(Captured {
            method,
            path,
            headers,
            body,
        })
        .unwrap();
        let reason = if status == 200 { "OK" } else { "Error" };
        let mut s = stream;
        write!(
            s,
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        )
        .unwrap();
    });
    (format!("http://{addr}/v1"), rx)
}

fn tone() -> Recording {
    Recording::from_samples((0..1600).map(|i| 0.3 * (i as f32 * 0.1).sin()).collect())
}

#[test]
fn sends_openai_shaped_multipart_request() {
    let (base, rx) = mock_server(200, r#"{"text":"  fix the login bug  "}"#);
    let t = OpenAiCompatTranscriber::new(&base, Some("sk-test-123".into()), "whisper-1")
        .with_language(Some("en".into()));
    let rec = tone();
    let text = t.transcribe(&rec).unwrap();
    assert_eq!(text, "fix the login bug");

    let req = rx.recv().unwrap();
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/v1/audio/transcriptions");
    assert_eq!(req.header("authorization"), Some("Bearer sk-test-123"));
    assert!(
        req.header("content-type")
            .unwrap()
            .starts_with("multipart/form-data; boundary=")
    );

    let parts = req.parts();
    let file = parts.iter().find(|p| p.0 == "file").expect("file part");
    assert_eq!(file.1.as_deref(), Some("speech.wav"));
    assert_eq!(file.2.as_deref(), Some("audio/wav"));
    assert_eq!(file.3, rec.to_wav_bytes());
    assert_eq!(req.field("model").as_deref(), Some("whisper-1"));
    assert_eq!(req.field("response_format").as_deref(), Some("json"));
    assert_eq!(req.field("language").as_deref(), Some("en"));
}

#[test]
fn no_key_means_no_auth_header_and_no_language_field() {
    let (base, rx) = mock_server(200, "plain text answer\n");
    let cfg = VoiceConfig {
        provider: VoiceProvider::Api {
            base_url: format!("{base}/"),
            model: "base.en".into(),
            api_key_env: Some("VIBE_VOICE_TEST_UNSET_VAR".into()),
            api_key: None,
        },
        ..VoiceConfig::default()
    };
    // Only safe if the developer's shell has no VIBE_STT_API_KEY.
    if std::env::var_os("VIBE_STT_API_KEY").is_some() {
        return;
    }
    let text = transcriber(&cfg).unwrap().transcribe(&tone()).unwrap();
    assert_eq!(text, "plain text answer");
    let req = rx.recv().unwrap();
    assert_eq!(req.path, "/v1/audio/transcriptions");
    assert_eq!(req.header("authorization"), None);
    assert_eq!(req.field("language"), None);
    assert_eq!(req.field("model").as_deref(), Some("base.en"));
}

#[test]
fn api_errors_surface_the_service_message() {
    let (base, _rx) = mock_server(
        401,
        r#"{"error":{"message":"Incorrect API key provided","type":"invalid_request_error"}}"#,
    );
    let t = OpenAiCompatTranscriber::new(&base, Some("sk-bad".into()), "whisper-1");
    let err = t.transcribe(&tone()).unwrap_err();
    match &err {
        VoiceError::Api { status, message } => {
            assert_eq!(*status, 401);
            assert_eq!(message, "Incorrect API key provided");
        }
        other => panic!("unexpected {other:?}"),
    }
    assert!(!err.to_string().contains("sk-bad"));
}

#[test]
fn connection_failure_is_an_http_error() {
    // Bind then drop to get a port nothing listens on.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let t = OpenAiCompatTranscriber::new(format!("http://127.0.0.1:{port}/v1"), None, "m");
    assert!(matches!(t.transcribe(&tone()), Err(VoiceError::Http(_))));
}

#[test]
fn empty_recording_is_rejected_before_sending() {
    let t = OpenAiCompatTranscriber::new("http://127.0.0.1:9/v1", None, "m");
    assert!(matches!(
        t.transcribe(&Recording::default()),
        Err(VoiceError::EmptyRecording)
    ));
}
