//! Phone push through [ntfy](https://ntfy.sh): one `POST {server}/{topic}`
//! per notification, the body as the message and the rest in headers:
//!
//! - `Title: <project or host> · <title>`
//! - `Tags: <host>,<project>,<kind emoji>` (an emoji short code ntfy shows
//!   as the emoji)
//! - `Priority`: Low → 2, Normal → 3, High → 4
//! - `Click: <link>` when it is a web page (a PR, an Actions run)
//! - `Authorization: Bearer <token>` only when a token is set
//!
//! Headers that aren't plain ASCII (a `·`, a project name with accents)
//! are RFC 2047 encoded words, which ntfy decodes. Bodies are cut to
//! [`MAX_BODY`] chars, and title and body go through the log redaction
//! of Send feedback ([`vibe_proto::redact`]) first: everything posted to
//! a public ntfy.sh topic can be read by whoever knows its name.
//!
//! Delivery runs on a thread of its own, in order; a failed post is
//! retried 3 times with backoff and never blocks the source. The last
//! success and the last error are kept in [`Delivery`] for Settings.

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vibe_proto::redact::{RedactCtx, redact};
use vibe_proto::{Notification, NotifyChannel, NotifyKind, NotifyPriority};

use super::{Channel, lock};

/// The longest body posted, in chars.
pub(crate) const MAX_BODY: usize = 300;

/// The longest title posted, in chars.
const MAX_TITLE: usize = 120;

/// How long one post may take.
const TIMEOUT: Duration = Duration::from_secs(15);

/// The waits before each retry of a failed post.
pub(crate) const BACKOFF: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(15),
];

/// Where to post.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NtfyTarget {
    /// `https://ntfy.sh`, or a self-hosted server.
    pub server: String,
    pub topic: String,
    /// An ntfy access token (reserved topics).
    pub token: Option<String>,
}

impl NtfyTarget {
    pub fn url(&self) -> String {
        format!(
            "{}/{}",
            self.server.trim().trim_end_matches('/'),
            self.topic.trim()
        )
    }
}

/// What one post carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Message {
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    /// ntfy's 1 (min) to 5 (max).
    pub priority: u8,
    pub click: Option<String>,
}

/// ntfy's priority for ours.
pub(crate) fn priority(p: NotifyPriority) -> u8 {
    match p {
        NotifyPriority::Low => 2,
        NotifyPriority::Normal => 3,
        NotifyPriority::High => 4,
    }
}

/// The emoji short code tagging a kind.
pub(crate) fn kind_tag(kind: NotifyKind) -> &'static str {
    match kind {
        NotifyKind::SessionDone => "white_check_mark",
        NotifyKind::SessionInput => "question",
        NotifyKind::ActionsRunFinished => "gear",
        NotifyKind::ScheduleRun => "alarm_clock",
        NotifyKind::DevDrive => "floppy_disk",
    }
}

/// `s` trimmed and cut to `max` chars, with `…` when cut.
pub(crate) fn truncate(s: &str, max: usize) -> String {
    let s = s.trim();
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", s[..i].trim_end()),
        None => s.to_string(),
    }
}

/// A tag: no commas (they separate tags), trimmed.
fn tag(s: &str) -> String {
    s.replace(',', " ").trim().to_string()
}

/// The post for `n`. `project` is its project's name, when it has one.
pub(crate) fn message(n: &Notification, project: Option<&str>, ctx: &RedactCtx) -> Message {
    let place = project
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .unwrap_or(n.host.as_str());
    let title = truncate(&redact(&n.title, ctx), MAX_TITLE);
    let title = if title.is_empty() {
        place.to_string()
    } else {
        format!("{place} · {title}")
    };
    let mut tags = vec![tag(&n.host)];
    if let Some(p) = project.map(tag).filter(|p| !p.is_empty()) {
        tags.push(p);
    }
    tags.push(kind_tag(n.kind).to_string());
    tags.retain(|t| !t.is_empty());
    let click = n
        .link
        .as_deref()
        .map(str::trim)
        .filter(|l| l.starts_with("https://") || l.starts_with("http://"))
        .map(str::to_string);
    let body = truncate(&redact(&n.body, ctx), MAX_BODY);
    Message {
        title,
        // ntfy shows "triggered" for an empty message.
        body: if body.is_empty() {
            kind_label(n.kind)
        } else {
            body
        },
        tags,
        priority: priority(n.priority),
        click,
    }
}

fn kind_label(kind: NotifyKind) -> String {
    match kind {
        NotifyKind::SessionDone => "Finished its turn",
        NotifyKind::SessionInput => "Needs your input",
        NotifyKind::ActionsRunFinished => "Actions run finished",
        NotifyKind::ScheduleRun => "Schedule ran",
        NotifyKind::DevDrive => "Dev Drive",
    }
    .to_string()
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A header value: as is when it is printable ASCII, else an RFC 2047
/// encoded word (`=?UTF-8?B?…?=`). Line breaks become spaces.
pub(crate) fn header_value(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if s.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        s
    } else {
        format!("=?UTF-8?B?{}?=", base64(s.as_bytes()))
    }
}

/// Windows / macOS: the OS TLS stack with the system trust store.
#[cfg(any(windows, target_os = "macos"))]
fn tls_config() -> ureq::tls::TlsConfig {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    TlsConfig::builder()
        .provider(TlsProvider::NativeTls)
        .root_certs(RootCerts::PlatformVerifier)
        .build()
}

/// Elsewhere: rustls on ring with Mozilla's roots.
#[cfg(not(any(windows, target_os = "macos")))]
fn tls_config() -> ureq::tls::TlsConfig {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    // ring's provider is deprecated only for lacking post-quantum key exchange.
    #[allow(deprecated)]
    let crypto = Arc::new(rustls::crypto::ring::default_provider());
    TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::WebPki)
        .unversioned_rustls_crypto_provider(crypto)
        .build()
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .user_agent(concat!("vibe-ide/", env!("CARGO_PKG_VERSION")))
        .tls_config(tls_config())
        .build()
        .new_agent()
}

/// One post of `msg` to `target`.
pub(crate) fn post(agent: &ureq::Agent, target: &NtfyTarget, msg: &Message) -> Result<(), String> {
    let mut req = agent
        .post(target.url())
        .header("Title", header_value(&msg.title))
        .header("Tags", header_value(&msg.tags.join(",")))
        .header("Priority", msg.priority.to_string());
    if let Some(click) = &msg.click {
        req = req.header("Click", header_value(click));
    }
    if let Some(token) = target
        .token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        req = req.header("Authorization", format!("Bearer {token}"));
    }
    let mut resp = req
        .send(msg.body.as_str())
        .map_err(|e| format!("posting to {}: {e}", target.server.trim()))?;
    let status = resp.status().as_u16();
    if (200..300).contains(&status) {
        return Ok(());
    }
    let text = resp.body_mut().read_to_string().unwrap_or_default();
    // ntfy errors are `{"code":40301,"http":403,"error":"forbidden",...}`.
    let why = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.get("error")?.as_str().map(str::to_string))
        .unwrap_or_else(|| truncate(&text, 200));
    Err(if why.is_empty() {
        format!("{} answered {status}", target.server.trim())
    } else {
        format!("{} answered {status}: {why}", target.server.trim())
    })
}

/// A client error that a retry won't fix (bad topic, wrong token), as
/// opposed to the network or the server being down (and 429: too many).
fn permanent(err: &str) -> bool {
    [
        " answered 400",
        " answered 401",
        " answered 403",
        " answered 404",
        " answered 413",
    ]
    .iter()
    .any(|c| err.contains(c))
}

/// How phone delivery has gone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Delivery {
    /// Unix seconds of the last post that went through.
    pub last_sent_at: Option<i64>,
    /// The last post's failure (after its retries); cleared by a success.
    pub last_error: Option<String>,
    pub last_error_at: Option<i64>,
}

/// Names a project id (`None`: unknown).
pub(crate) type Names = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

struct Shared {
    target: Mutex<Option<NtfyTarget>>,
    delivery: Arc<Mutex<Delivery>>,
    names: Names,
    redact: RedactCtx,
    backoff: Vec<Duration>,
}

impl Shared {
    fn record(&self, result: &Result<(), String>) {
        let mut d = lock(&self.delivery);
        let now = vibe_plan::now();
        match result {
            Ok(()) => {
                d.last_sent_at = Some(now);
                d.last_error = None;
                d.last_error_at = None;
            }
            Err(e) => {
                d.last_error = Some(e.clone());
                d.last_error_at = Some(now);
            }
        }
    }

    fn message(&self, n: &Notification) -> Message {
        let project = n.project_id.as_deref().and_then(|p| (self.names)(p));
        message(n, project.as_deref(), &self.redact)
    }

    /// Post `n` with retries (on the delivery thread).
    fn deliver(&self, agent: &ureq::Agent, n: &Notification) {
        let Some(target) = lock(&self.target).clone() else {
            return;
        };
        let msg = self.message(n);
        let mut result = post(agent, &target, &msg);
        for wait in &self.backoff {
            match &result {
                Err(e) if !permanent(e) => {
                    eprintln!("vibed: phone push: {e}; retrying in {}s", wait.as_secs());
                    std::thread::sleep(*wait);
                    result = post(agent, &target, &msg);
                }
                _ => break,
            }
        }
        if let Err(e) = &result {
            eprintln!("vibed: phone push of {:?} failed: {e}", n.title);
        }
        self.record(&result);
    }
}

/// The phone channel: posts to the configured ntfy topic (nothing while
/// none is set).
pub(crate) struct NtfyChannel {
    shared: Arc<Shared>,
    queue: Mutex<mpsc::Sender<Notification>>,
}

impl NtfyChannel {
    /// A channel recording its outcomes in `delivery`, naming projects
    /// with `names`.
    pub fn new(delivery: Arc<Mutex<Delivery>>, names: Names) -> Self {
        Self::with_backoff(delivery, names, BACKOFF.to_vec())
    }

    pub fn with_backoff(
        delivery: Arc<Mutex<Delivery>>,
        names: Names,
        backoff: Vec<Duration>,
    ) -> Self {
        let shared = Arc::new(Shared {
            target: Mutex::new(None),
            delivery,
            names,
            redact: RedactCtx::current(),
            backoff,
        });
        let (tx, rx) = mpsc::channel::<Notification>();
        let worker = Arc::clone(&shared);
        let spawned = std::thread::Builder::new()
            .name("vibed-ntfy".into())
            .spawn(move || {
                let agent = agent();
                while let Ok(n) = rx.recv() {
                    worker.deliver(&agent, &n);
                }
            });
        if let Err(e) = spawned {
            eprintln!("vibed: phone push thread: {e}");
        }
        Self {
            shared,
            queue: Mutex::new(tx),
        }
    }

    /// Post to `target` from now on (`None`: phone push off).
    pub fn set_target(&self, target: Option<NtfyTarget>) {
        *lock(&self.shared.target) = target;
    }
}

impl Channel for NtfyChannel {
    fn channel(&self) -> NotifyChannel {
        NotifyChannel::Phone
    }

    fn configure(&self, s: &vibe_proto::NotifySettings) {
        self.set_target(super::ntfy_target(&s.phone));
    }

    fn deliver(&self, n: &Notification) {
        if lock(&self.shared.target).is_none() {
            return;
        }
        let _ = lock(&self.queue).send(n.clone());
    }

    fn send_now(&self, n: &Notification) -> Result<(), String> {
        let target = lock(&self.shared.target)
            .clone()
            .ok_or_else(|| "phone push is off on this host".to_string())?;
        let result = post(&agent(), &target, &self.shared.message(n));
        self.shared.record(&result);
        result
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    /// One request the mock server got.
    #[derive(Debug, Clone)]
    pub struct Seen {
        pub path: String,
        pub headers: Vec<(String, String)>,
        pub body: String,
    }

    impl Seen {
        pub fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    /// A local HTTP server answering each request with the next of
    /// `statuses` (the last one repeats). Returns its base URL and what
    /// it got.
    pub fn mock(statuses: Vec<u16>) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for (i, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                let mut headers = Vec::new();
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    let h = h.trim_end();
                    if h.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':') {
                        headers.push((k.trim().to_string(), v.trim().to_string()));
                    }
                }
                let len: usize = headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                lock(&log).push(Seen {
                    path,
                    headers,
                    body: String::from_utf8_lossy(&body).into_owned(),
                });
                let status = statuses[i.min(statuses.len() - 1)];
                let reply = if status == 200 {
                    String::from("{\"id\":\"x\"}")
                } else {
                    format!("{{\"code\":{status}01,\"http\":{status},\"error\":\"nope\"}}")
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        (url, seen)
    }

    pub fn note(kind: NotifyKind, priority: NotifyPriority) -> Notification {
        Notification {
            id: "n1".into(),
            at: 0,
            host: "box".into(),
            project_id: Some("app-id".into()),
            kind,
            title: "Fix parser".into(),
            body: "Claude needs your permission to use Bash".into(),
            link: Some("vibe://session/s1".into()),
            priority,
            read: false,
        }
    }

    fn names() -> Names {
        Arc::new(|id: &str| (id == "app-id").then(|| "My App".to_string()))
    }

    fn wait_for(seen: &Arc<Mutex<Vec<Seen>>>, n: usize) {
        for _ in 0..200 {
            if lock(seen).len() >= n {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("got {} requests, wanted {n}", lock(seen).len());
    }

    fn wait_until(delivery: &Arc<Mutex<Delivery>>, f: impl Fn(&Delivery) -> bool) {
        for _ in 0..200 {
            if f(&lock(delivery)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("delivery is {:?}", lock(delivery));
    }

    #[test]
    fn headers_map_the_notification() {
        let (url, seen) = mock(vec![200]);
        let delivery = Arc::<Mutex<Delivery>>::default();
        let ch = NtfyChannel::with_backoff(Arc::clone(&delivery), names(), vec![]);
        ch.set_target(Some(NtfyTarget {
            server: format!("{url}/"),
            topic: "vibe-abc".into(),
            token: None,
        }));
        ch.deliver(&note(NotifyKind::SessionInput, NotifyPriority::High));
        let mut run = note(NotifyKind::ActionsRunFinished, NotifyPriority::Low);
        run.project_id = None;
        run.title = "CI #2 on master".into();
        run.link = Some("https://github.com/o/r/actions/runs/2".into());
        ch.deliver(&run);
        wait_for(&seen, 2);
        let seen = lock(&seen).clone();
        let input = &seen[0];
        assert_eq!(input.path, "/vibe-abc");
        assert_eq!(input.body, "Claude needs your permission to use Bash");
        let title = format!("=?UTF-8?B?{}?=", base64("My App · Fix parser".as_bytes()));
        assert_eq!(input.header("Title"), Some(title.as_str()));
        assert_eq!(input.header("Tags"), Some("box,My App,question"));
        assert_eq!(input.header("Priority"), Some("4"));
        assert_eq!(input.header("Click"), None, "vibe:// links stay home");
        assert_eq!(input.header("Authorization"), None);
        // Host-wide: titled with the host; a web link is the click.
        let run = &seen[1];
        let title = format!("=?UTF-8?B?{}?=", base64("box · CI #2 on master".as_bytes()));
        assert_eq!(run.header("Title"), Some(title.as_str()));
        assert_eq!(run.header("Tags"), Some("box,gear"));
        assert_eq!(run.header("Priority"), Some("2"));
        assert_eq!(
            run.header("Click"),
            Some("https://github.com/o/r/actions/runs/2")
        );
        wait_until(&delivery, |d| d.last_sent_at.is_some());
        assert_eq!(lock(&delivery).last_error, None);
    }

    #[test]
    fn a_token_is_a_bearer_and_send_now_reports() {
        let (url, seen) = mock(vec![200, 403]);
        let delivery = Arc::<Mutex<Delivery>>::default();
        let ch = NtfyChannel::with_backoff(Arc::clone(&delivery), names(), vec![]);
        let n = note(NotifyKind::SessionDone, NotifyPriority::Normal);
        assert!(ch.send_now(&n).is_err(), "no target yet");
        ch.set_target(Some(NtfyTarget {
            server: url,
            topic: "t".into(),
            token: Some("tk_secret".into()),
        }));
        ch.send_now(&n).unwrap();
        assert_eq!(
            lock(&seen)[0].header("Authorization"),
            Some("Bearer tk_secret")
        );
        assert_eq!(lock(&seen)[0].header("Priority"), Some("3"));
        let err = ch.send_now(&n).unwrap_err();
        assert!(err.contains("403") && err.contains("nope"), "{err}");
        assert_eq!(lock(&delivery).last_error.as_deref(), Some(err.as_str()));
    }

    #[test]
    fn failures_are_retried_then_reported() {
        // Fails twice, then goes through: one delivery, three posts.
        let (url, seen) = mock(vec![500, 503, 200]);
        let delivery = Arc::<Mutex<Delivery>>::default();
        let backoff = vec![Duration::from_millis(5); 3];
        let ch = NtfyChannel::with_backoff(Arc::clone(&delivery), names(), backoff.clone());
        ch.set_target(Some(NtfyTarget {
            server: url,
            topic: "t".into(),
            token: None,
        }));
        ch.deliver(&note(NotifyKind::SessionDone, NotifyPriority::Normal));
        wait_until(&delivery, |d| d.last_sent_at.is_some());
        assert_eq!(lock(&seen).len(), 3);
        assert_eq!(lock(&delivery).last_error, None);

        // Down for good: 1 + 3 retries, then the error is kept.
        let (url, seen) = mock(vec![502]);
        let delivery = Arc::<Mutex<Delivery>>::default();
        let ch = NtfyChannel::with_backoff(Arc::clone(&delivery), names(), backoff.clone());
        ch.set_target(Some(NtfyTarget {
            server: url,
            topic: "t".into(),
            token: None,
        }));
        ch.deliver(&note(NotifyKind::SessionDone, NotifyPriority::Normal));
        wait_until(&delivery, |d| d.last_error.is_some());
        assert_eq!(lock(&seen).len(), 4);
        assert!(lock(&delivery).last_error.as_ref().unwrap().contains("502"));

        // A wrong token isn't retried.
        let (url, seen) = mock(vec![401]);
        let delivery = Arc::<Mutex<Delivery>>::default();
        let ch = NtfyChannel::with_backoff(Arc::clone(&delivery), names(), backoff);
        ch.set_target(Some(NtfyTarget {
            server: url,
            topic: "t".into(),
            token: None,
        }));
        ch.deliver(&note(NotifyKind::SessionDone, NotifyPriority::Normal));
        wait_until(&delivery, |d| d.last_error.is_some());
        assert_eq!(lock(&seen).len(), 1);
    }

    #[test]
    fn nothing_is_posted_without_a_target() {
        let (url, seen) = mock(vec![200]);
        let delivery = Arc::<Mutex<Delivery>>::default();
        let ch = NtfyChannel::with_backoff(Arc::clone(&delivery), names(), vec![]);
        ch.deliver(&note(NotifyKind::SessionDone, NotifyPriority::Normal));
        ch.set_target(Some(NtfyTarget {
            server: url,
            topic: "t".into(),
            token: None,
        }));
        ch.set_target(None);
        ch.deliver(&note(NotifyKind::SessionDone, NotifyPriority::Normal));
        std::thread::sleep(Duration::from_millis(50));
        assert!(lock(&seen).is_empty());
    }

    #[test]
    fn bodies_are_cut_and_redacted() {
        let ctx = RedactCtx {
            user: Some("harlan".into()),
            host: Some("box".into()),
            home: Some("/home/harlan".into()),
        };
        let mut n = note(NotifyKind::SessionInput, NotifyPriority::High);
        n.body = format!(
            "cat /home/harlan/.env with token=ghp_{} {}",
            "a".repeat(36),
            "x".repeat(400)
        );
        n.title = "deploy for harlan@example.com".into();
        let m = message(&n, None, &ctx);
        assert!(
            !m.body.contains("ghp_") && !m.body.contains("/home/harlan"),
            "{}",
            m.body
        );
        assert!(m.body.chars().count() <= MAX_BODY + 1, "{}", m.body.len());
        assert!(m.body.ends_with('…'));
        assert!(!m.title.contains("example.com"), "{}", m.title);
        assert!(m.title.starts_with("box · "), "{}", m.title);
        // An empty body still says something.
        n.body = "  ".into();
        assert_eq!(message(&n, Some("App"), &ctx).body, "Needs your input");
    }

    #[test]
    fn header_values_and_base64() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(header_value("plain, ascii"), "plain, ascii");
        assert_eq!(header_value("two\nlines"), "two lines");
        assert_eq!(header_value("é"), "=?UTF-8?B?w6k=?=");
        assert_eq!(truncate("  abc  ", 5), "abc");
        assert_eq!(truncate("abcdef", 3), "abc…");
        assert_eq!(tag("a,b"), "a b");
    }

    /// The real ntfy.sh, over TLS: a post to a fresh random topic reads
    /// back with its title, tags and priority decoded. Needs the network:
    /// `cargo test -p vibed --lib ntfy_sh_round_trip -- --ignored`.
    #[test]
    #[ignore]
    fn ntfy_sh_round_trip() {
        let topic = crate::notify::generate_topic();
        let target = NtfyTarget {
            server: "https://ntfy.sh".into(),
            topic: topic.clone(),
            token: None,
        };
        let mut n = note(NotifyKind::SessionInput, NotifyPriority::High);
        n.title = "Fix parsér".into();
        let msg = message(&n, Some("My App"), &RedactCtx::default());
        let agent = agent();
        post(&agent, &target, &msg).unwrap();
        // ntfy.sh's message cache lags the post a little.
        let mut line = String::new();
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(250));
            let mut resp = agent
                .get(format!("https://ntfy.sh/{topic}/json?poll=1&since=all"))
                .call()
                .unwrap();
            let text = resp.body_mut().read_to_string().unwrap();
            if let Some(l) = text.lines().next() {
                line = l.to_string();
                break;
            }
        }
        assert!(!line.is_empty(), "nothing on {topic}");
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["title"], "My App · Fix parsér", "{v}");
        assert_eq!(v["message"], "Claude needs your permission to use Bash");
        assert_eq!(v["priority"], 4);
        let tags: Vec<&str> = v["tags"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t.as_str())
            .collect();
        assert_eq!(tags, ["box", "My App", "question"]);
    }
}
