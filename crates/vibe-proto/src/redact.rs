//! Scrubbing log text before it leaves the machine (Feedback reports'
//! "Include logs", protocol 42). Shared by the GUI, which redacts its own
//! log before uploading it, and `vibed`, which redacts its own (and the
//! GUI's again) before Claude or GitHub sees any of it.
//!
//! [`redact`] replaces:
//!
//! - URL credentials (`https://user:pass@host`), `Authorization` headers,
//!   `Bearer` tokens, GitHub / OpenAI / Anthropic / OpenRouter / GitLab /
//!   AWS token shapes and `password=` / `token=` / `secret=` / `key=`
//!   values with `<redacted>`;
//! - emails with `<email>`;
//! - home folders (`/home/<u>`, `/Users/<u>`, `C:\Users\<u>`, `/root` and
//!   the context's own home) with `~`;
//! - the context's username and hostname with `<user>` / `<host>`;
//! - IPv4 and IPv6 addresses with `<ip>` (loopback and unspecified ones
//!   are kept: they say nothing about anyone).
//!
//! It errs on the side of hiding too much. [`tail`] and [`tail_file`] keep
//! the part worth sending small ([`TAIL_LINES`], [`TAIL_BYTES`]).

use std::io::{self, Read, Seek, SeekFrom};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::OnceLock;

use regex::{Captures, Regex};

/// Most lines of a log a report takes.
pub const TAIL_LINES: usize = 300;
/// Most bytes of a log a report takes.
pub const TAIL_BYTES: usize = 32 * 1024;

/// What [`redact`] hides besides the shapes it knows: this machine's
/// user, host and home folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RedactCtx {
    pub user: Option<String>,
    pub host: Option<String>,
    pub home: Option<String>,
}

impl RedactCtx {
    /// This process's user (`$USER` / `%USERNAME%`), host and home.
    pub fn current() -> Self {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let user = env("USER")
            .or_else(|| env("USERNAME"))
            .or_else(|| env("LOGNAME"));
        let host = hostname();
        let home = env("HOME").or_else(|| env("USERPROFILE"));
        Self { user, host, home }
    }
}

fn hostname() -> Option<String> {
    let from_file = |p: &str| {
        std::fs::read_to_string(p)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    if cfg!(windows) {
        return std::env::var("COMPUTERNAME").ok();
    }
    from_file("/proc/sys/kernel/hostname")
        .or_else(|| from_file("/etc/hostname"))
        .or_else(|| std::env::var("HOSTNAME").ok())
        .filter(|s| !s.trim().is_empty())
}

const REDACTED: &str = "<redacted>";

struct Patterns {
    url_creds: Regex,
    authorization: Regex,
    bearer: Regex,
    tokens: Regex,
    json_secret: Regex,
    kv_secret: Regex,
    colon_secret: Regex,
    email: Regex,
    windows_home: Regex,
    unix_home: Regex,
    ipv4: Regex,
    ipv6: Regex,
}

fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| {
        let re = |s: &str| Regex::new(s).expect("redact pattern");
        // Names whose values are secrets: `password`, `GH_TOKEN`,
        // `api_key`, `client_secret`...
        let secret_name = r"[A-Za-z0-9_.-]*(?i:password|passwd|pwd|token|secret|key)";
        Patterns {
            url_creds: re(r"(?i)\b([a-z][a-z0-9+.-]*://)[^\s/@:]+(?::[^\s/@]*)?@"),
            authorization: re(r#"(?i)\b((?:proxy-)?authorization"?\s*[:=]\s*)[^\r\n]+"#),
            bearer: re(r"(?i)\b(bearer)\s+[A-Za-z0-9._~+/=-]+"),
            tokens: re(concat!(
                r"\b(?:",
                r"gh[pousr]_[A-Za-z0-9]{8,}",
                r"|github_pat_[A-Za-z0-9_]{8,}",
                r"|sk-[A-Za-z0-9_-]{8,}",
                r"|glpat-[A-Za-z0-9_-]{8,}",
                r"|xox[abprs]-[A-Za-z0-9-]{8,}",
                r"|AKIA[0-9A-Z]{16}",
                r")",
            )),
            json_secret: re(&format!(r#"("{secret_name}"\s*:\s*)"(?:[^"\\]|\\.)*""#)),
            kv_secret: re(&format!(
                r#"\b({secret_name})=(?:"[^"]*"|'[^']*'|[^\s&,;"'<>]+)"#
            )),
            colon_secret: re(r"(?i)\b(password|passwd|secret)(\s*:\s*)[^\s,;]+"),
            email: re(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}\b"),
            // `C:\Users\<name>` (also `C:/Users/` and JSON's `C:\\Users\\`);
            // a name with spaces only when a separator follows it.
            windows_home: re(concat!(
                r"(?i)\b[a-z]:(?:\\\\|\\|/)users(?:\\\\|\\|/)",
                r#"(?:[^\\/\r\n"'<>:|*?]+?(\\\\|\\|/)|[^\\/\s"'<>:|*?]+)"#,
            )),
            unix_home: re(r#"(?:/home/|/Users/)[^/\s"'<>:]+|/root\b"#),
            ipv4: re(r"\b(?:\d{1,3}\.){3}\d{1,3}\b"),
            ipv6: re(r"(?i)[0-9a-f:]*:[0-9a-f:]*[0-9a-f:]"),
        }
    })
}

/// `text` with secrets, people and addresses scrubbed (see the module
/// docs).
pub fn redact(text: &str, ctx: &RedactCtx) -> String {
    let p = patterns();
    let mut s = p
        .url_creds
        .replace_all(text, format!("${{1}}{REDACTED}@"))
        .into_owned();
    s = p
        .authorization
        .replace_all(&s, format!("${{1}}{REDACTED}"))
        .into_owned();
    s = p
        .bearer
        .replace_all(&s, format!("${{1}} {REDACTED}"))
        .into_owned();
    s = p.tokens.replace_all(&s, REDACTED).into_owned();
    s = p
        .json_secret
        .replace_all(&s, format!("${{1}}\"{REDACTED}\""))
        .into_owned();
    s = p
        .kv_secret
        .replace_all(&s, format!("${{1}}={REDACTED}"))
        .into_owned();
    s = p
        .colon_secret
        .replace_all(&s, format!("${{1}}${{2}}{REDACTED}"))
        .into_owned();
    s = p
        .email
        .replace_all(&s, |c: &Captures| {
            let m = &c[0];
            // `git@github.com` is a remote, not a person.
            if m.to_ascii_lowercase().starts_with("git@") {
                m.to_string()
            } else {
                "<email>".to_string()
            }
        })
        .into_owned();
    // The context's own home first: it may be anywhere (`/var/lib/x`).
    if let Some(home) = ctx.home.as_deref().map(|h| h.trim_end_matches(['/', '\\']))
        && home.len() > 1
    {
        s = replace_word(&s, home, "~", cfg!(windows) || home.contains('\\'));
    }
    s = p
        .windows_home
        .replace_all(&s, |c: &Captures| {
            format!("~{}", c.get(1).map_or("", |m| m.as_str()))
        })
        .into_owned();
    s = p.unix_home.replace_all(&s, "~").into_owned();
    s = p
        .ipv4
        .replace_all(&s, |c: &Captures| {
            let m = &c[0];
            match m.parse::<Ipv4Addr>() {
                Ok(ip) if !ip.is_loopback() && !ip.is_unspecified() => "<ip>".to_string(),
                _ => m.to_string(),
            }
        })
        .into_owned();
    s = redact_ipv6(&s, &p.ipv6);
    // Names last: an email or a home folder holding them is gone already.
    if let Some(host) = ctx.host.as_deref().map(str::trim) {
        s = replace_word(&s, host, "<host>", true);
        // `box.example.com` is also called `box`.
        if let Some((short, _)) = host.split_once('.') {
            s = replace_word(&s, short, "<host>", true);
        }
    }
    if let Some(user) = ctx.user.as_deref().map(str::trim) {
        s = replace_word(&s, user, "<user>", true);
    }
    s
}

/// IPv6 addresses (checked by parsing) not glued to a word or a path
/// (`Foo::add` is Rust, not `::add`).
fn redact_ipv6(s: &str, re: &Regex) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    for m in re.find_iter(s) {
        // `fe80::` is whole; in `2001:db8::1:` a port's colon follows.
        let whole = m.as_str();
        let cand = if whole.parse::<Ipv6Addr>().is_ok() {
            whole
        } else {
            whole.trim_end_matches(':')
        };
        let before = s[..m.start()].chars().next_back();
        let after = s[m.start() + cand.len()..].chars().next();
        let glued = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        let is_ip = cand.len() > 2
            && !glued(before)
            && !glued(after)
            && after != Some('.')
            && cand
                .parse::<Ipv6Addr>()
                .is_ok_and(|ip| !ip.is_loopback() && !ip.is_unspecified());
        if is_ip {
            out.push_str(&s[last..m.start()]);
            out.push_str("<ip>");
            last = m.start() + cand.len();
        }
    }
    out.push_str(&s[last..]);
    out
}

/// `s` with every `word` (not inside a longer word) replaced by `with`.
/// Words shorter than 3 characters are left alone: they'd hit everything.
fn replace_word(s: &str, word: &str, with: &str, ignore_case: bool) -> String {
    if word.chars().count() < 3 {
        return s.to_string();
    }
    let flags = if ignore_case { "(?i)" } else { "" };
    let escaped = regex::escape(word);
    // `\b` only next to word characters (a home like `/root` starts with `/`).
    let edge = |c: Option<char>| {
        if c.is_some_and(|c| c.is_alphanumeric() || c == '_') {
            r"\b"
        } else {
            ""
        }
    };
    let pattern = format!(
        "{flags}{}{escaped}{}",
        edge(word.chars().next()),
        edge(word.chars().next_back())
    );
    match Regex::new(&pattern) {
        Ok(re) => re.replace_all(s, regex::NoExpand(with)).into_owned(),
        Err(_) => s.replace(word, with),
    }
}

/// The end of `text`: at most `max_lines` lines and `max_bytes` bytes,
/// starting on a whole line when it was cut.
pub fn tail(text: &str, max_lines: usize, max_bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(max_bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    if start > 0 && text.as_bytes()[start - 1] != b'\n' {
        // Cut mid-line: drop the partial line.
        start = text[start..]
            .find('\n')
            .map_or(text.len(), |i| start + i + 1);
    }
    let mut t = &text[start..];
    let body = t.strip_suffix('\n').unwrap_or(t);
    let mut seen = 0;
    for (i, b) in body.bytes().enumerate().rev() {
        if b == b'\n' {
            seen += 1;
            if seen == max_lines {
                t = &t[i + 1..];
                break;
            }
        }
    }
    if max_lines == 0 {
        t = "";
    }
    t
}

/// The [`tail`] of the file at `path` (read from its end, so a big log
/// isn't read whole), lossily UTF-8; `None` when there is no such file.
pub fn tail_file(path: &Path, max_lines: usize, max_bytes: usize) -> io::Result<Option<String>> {
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let len = f.metadata()?.len();
    // One byte more, to know whether the first line is whole.
    let from = len.saturating_sub(max_bytes as u64 + 1);
    f.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes)?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if from > 0 {
        // Read from mid-file: whatever precedes the first newline is a
        // partial line.
        text = match text.find('\n') {
            Some(i) => text[i + 1..].to_string(),
            None => String::new(),
        };
    }
    Ok(Some(tail(&text, max_lines, max_bytes).to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> RedactCtx {
        RedactCtx {
            user: Some("jdoe".into()),
            host: Some("bayou-box.example.net".into()),
            home: Some("/srv/people/jdoe".into()),
        }
    }

    fn r(s: &str) -> String {
        redact(s, &ctx())
    }

    #[test]
    fn unix_and_mac_homes() {
        assert_eq!(r("open /home/alice/src/x.rs"), "open ~/src/x.rs");
        assert_eq!(r("cwd=/Users/Bob.Smith/dev"), "cwd=~/dev");
        assert_eq!(r("\"/home/carol\""), "\"~\"");
        assert_eq!(r("/root/.config and /rooted"), "~/.config and /rooted");
        // The context's own home, wherever it is.
        assert_eq!(r("/srv/people/jdoe/.vibe/vibed.log"), "~/.vibe/vibed.log");
    }

    #[test]
    fn windows_homes() {
        assert_eq!(
            r(r"C:\Users\alice\AppData\Local\Vibe IDE\logs"),
            r"~\AppData\Local\Vibe IDE\logs"
        );
        assert_eq!(r("d:/users/alice/x"), "~/x");
        assert_eq!(
            r(r#"{"path":"C:\\Users\\alice\\proj"}"#),
            r#"{"path":"~\\proj"}"#
        );
        assert_eq!(r(r"C:\Users\Jane Doe\Desktop"), r"~\Desktop");
        assert_eq!(r(r"home is C:\Users\alice"), "home is ~");
        let win = RedactCtx {
            user: Some("Alice".into()),
            host: Some("DESKTOP-7Q2".into()),
            home: Some(r"E:\Profiles\Alice".into()),
        };
        assert_eq!(
            redact(r"E:\Profiles\Alice\x on DESKTOP-7Q2 as alice", &win),
            r"~\x on <host> as <user>"
        );
    }

    #[test]
    fn user_and_host() {
        assert_eq!(r("jdoe@bayou-box.example.net"), "<email>", "an email first");
        assert_eq!(
            r("user jdoe on bayou-box (bayou-box.example.net)"),
            "user <user> on <host> (<host>)"
        );
        // Not inside other words.
        assert_eq!(r("jdoes bayou-boxes"), "jdoes bayou-boxes");
        // Too short to replace safely.
        let short = RedactCtx {
            user: Some("me".into()),
            ..RedactCtx::default()
        };
        assert_eq!(redact("me and memes", &short), "me and memes");
    }

    #[test]
    fn emails() {
        assert_eq!(r("from John.Doe+x@mail.co.uk:"), "from <email>:");
        assert_eq!(
            r("remote git@github.com:o/r.git"),
            "remote git@github.com:o/r.git"
        );
    }

    #[test]
    fn github_tokens() {
        for t in [
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "gho_ABCDEF1234567890abcdef",
            "ghs_16C7e42F292c6912E7710c838347Ae178B4a",
            "ghu_abcdef1234567890",
            "ghr_abcdef1234567890",
            "github_pat_11ABCDEFG0123456789_abcdefghijklmnopqrstuvwxyz",
        ] {
            assert_eq!(r(&format!("got {t}.")), "got <redacted>.", "{t}");
        }
        // Not every word with an underscore.
        assert_eq!(r("ghp_x high_pressure"), "ghp_x high_pressure");
    }

    #[test]
    fn api_keys() {
        for t in [
            "sk-proj-AbCdEf0123456789xyz",
            "sk-ant-api03-AbCdEf0123456789_xyz-QQ",
            "sk-or-v1-0123456789abcdef0123456789abcdef",
            "sk-0123456789abcdef",
            "glpat-AbCdEf0123456789xy",
            "xoxb-1234-5678-abcdefgh",
            "AKIAIOSFODNN7EXAMPLE",
        ] {
            assert_eq!(r(&format!("[{t}]")), "[<redacted>]", "{t}");
        }
        assert_eq!(r("task-123 is risk-free"), "task-123 is risk-free");
    }

    #[test]
    fn headers_and_bearer() {
        assert_eq!(
            r("Authorization: Bearer abc.def-ghi"),
            "Authorization: <redacted>"
        );
        assert_eq!(
            r("header \"authorization\": \"token ghp_x\"\nnext"),
            "header \"authorization\": <redacted>\nnext"
        );
        assert_eq!(
            r("Proxy-Authorization: Basic dXNlcjpwYXNz"),
            "Proxy-Authorization: <redacted>"
        );
        assert_eq!(r("sent bearer eyJhbGciOi.J9x_y"), "sent bearer <redacted>");
    }

    #[test]
    fn key_value_secrets() {
        assert_eq!(
            r("url?token=abc123&x=1 password=hunter2 api_key='k k' GH_TOKEN=\"t\""),
            "url?token=<redacted>&x=1 password=<redacted> api_key=<redacted> GH_TOKEN=<redacted>"
        );
        assert_eq!(
            r("client_secret=s3cr3t; key=v"),
            "client_secret=<redacted>; key=<redacted>"
        );
        assert_eq!(
            r(r#"{"apiKey": "abc\"def", "name": "x", "access_token":"t"}"#),
            r#"{"apiKey": "<redacted>", "name": "x", "access_token":"<redacted>"}"#
        );
        assert_eq!(r("password: hunter2, ok"), "password: <redacted>, ok");
        // Plain words stay.
        assert_eq!(
            r("pressed key Enter, 30 tokens used"),
            "pressed key Enter, 30 tokens used"
        );
    }

    #[test]
    fn url_credentials() {
        assert_eq!(
            r("clone https://bob:s3cret@github.com/o/r.git"),
            "clone https://<redacted>@github.com/o/r.git"
        );
        assert_eq!(
            r("https://x-access-token:ghs_abc@github.com"),
            "https://<redacted>@github.com"
        );
        assert_eq!(r("ssh://deploy@10.0.0.5:22"), "ssh://<redacted>@<ip>:22");
        assert_eq!(
            r("see https://github.com/o/r/issues/1"),
            "see https://github.com/o/r/issues/1"
        );
    }

    #[test]
    fn ip_addresses() {
        assert_eq!(r("from 192.168.1.20:5000"), "from <ip>:5000");
        assert_eq!(
            r("8.8.8.8 and 127.0.0.1 and 0.0.0.0"),
            "<ip> and 127.0.0.1 and 0.0.0.0"
        );
        assert_eq!(
            r("version 1.2.3 and 999.1.1.1"),
            "version 1.2.3 and 999.1.1.1"
        );
        assert_eq!(r("peer [2001:db8::1]:443"), "peer [<ip>]:443");
        assert_eq!(r("fe80::1ff:fe23:4567:890a%eth0"), "<ip>%eth0");
        assert_eq!(r("2001:0db8:85a3:0000:0000:8a2e:0370:7334 ok"), "<ip> ok");
        assert_eq!(r("::1 stays"), "::1 stays");
        // Not times, MACs, Rust paths.
        assert_eq!(
            r("12:34:56 aa:bb:cc:dd:ee:ff Self::add vibed::feedback"),
            "12:34:56 aa:bb:cc:dd:ee:ff Self::add vibed::feedback"
        );
    }

    #[test]
    fn a_log_line_with_everything() {
        let line = "[2026-12-27T10:00:00Z ERROR vibed] gh failed for jdoe@x.io in \
                    /home/jdoe/proj on bayou-box: GH_TOKEN=ghp_0123456789abcdefABCDEF \
                    (https://jdoe:pw@10.1.2.3/api)";
        let out = r(line);
        for secret in [
            "jdoe",
            "bayou",
            "ghp_",
            "0123456789abcdef",
            "pw@",
            "10.1.2.3",
            "x.io",
        ] {
            assert!(!out.contains(secret), "{secret} in {out}");
        }
        assert!(out.contains("10:00:00Z"), "{out}");
        // Redacting twice changes nothing.
        assert_eq!(r(&out), out);
    }

    #[test]
    fn tails() {
        assert_eq!(tail("a\nb\nc\n", 2, 100), "b\nc\n");
        assert_eq!(tail("a\nb\nc", 2, 100), "b\nc");
        assert_eq!(tail("a\nb\nc\n", 10, 100), "a\nb\nc\n");
        assert_eq!(tail("aaaa\nbb\ncc\n", 10, 7), "bb\ncc\n");
        assert_eq!(tail("aaaa\nbb\ncc\n", 10, 6), "bb\ncc\n");
        assert_eq!(tail("aaaa\nbb\ncc\n", 10, 5), "cc\n");
        assert_eq!(tail("abc", 10, 2), "");
        assert_eq!(tail("x\n", 0, 10), "");
        assert_eq!(tail("é\né\n", 10, 4), "é\n");
    }

    #[test]
    fn file_tails() {
        let dir = std::env::temp_dir().join(format!("vibe-redact-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("x.log");
        assert_eq!(tail_file(&path, 10, 10).unwrap(), None);
        let text: String = (0..1000).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&path, &text).unwrap();
        let t = tail_file(&path, TAIL_LINES, TAIL_BYTES).unwrap().unwrap();
        assert_eq!(t.lines().count(), TAIL_LINES);
        assert!(t.starts_with("line 700\n") && t.ends_with("line 999\n"));
        let t = tail_file(&path, 1000, 20).unwrap().unwrap();
        assert_eq!(t, "line 998\nline 999\n");
        // A whole first line when the cut lands right after a newline.
        let t = tail_file(&path, 1000, 18).unwrap().unwrap();
        assert_eq!(t, "line 998\nline 999\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
