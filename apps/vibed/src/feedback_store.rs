//! A Feedback session's report on disk, shared by `vibed` and the
//! reporter tool server (`vibed feedback-mcp`, a separate process started
//! by Claude):
//!
//! ```text
//! <state>/feedback/<session_id>/report.json   environment, proposal, sent, logs
//! <state>/feedback/<session_id>/logs.txt      redacted log tails ("Include logs")
//! <state>/feedback/<session_id>/.lock         flock'ed around every change
//! ```
//!
//! The daemon writes the environment when the session starts and `sent`
//! once it is filed; the tool server writes the proposal. Every
//! read-modify-write holds an exclusive `flock` on `.lock` (Unix), and the
//! file is replaced atomically (temp file, rename), so neither loses the
//! other's change. What Send files ([`issue_of`]) is derived from it, never
//! stored.
//!
//! `logs.txt` exists only while "Include logs" is on: the daemon writes it
//! (already redacted, see [`vibe_proto::redact`]) and deletes it, under
//! the same lock, together with `report.json`'s `logs`. Claude reads it
//! with the tool server's `read_logs` and quotes from it in the body's
//! [`LOGS_HEADING`] section.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use vibe_proto::redact::{self, RedactCtx};
use vibe_proto::{
    FeedbackEnvironment, FeedbackIssue, FeedbackKind, FeedbackLogs, FeedbackProposal,
    FeedbackReport, FeedbackSent,
};

/// The report's file in the session's folder.
pub const REPORT_FILE: &str = "report.json";
const LOCK_FILE: &str = ".lock";
/// Longest title Claude may propose (characters).
pub const MAX_TITLE: usize = 200;
/// Longest body Claude may propose (bytes): GitHub takes 65536, the
/// Environment block and the marker need the rest.
pub const MAX_BODY: usize = 60_000;
/// Heading of the block the daemon adds to every report.
pub const ENVIRONMENT_HEADING: &str = "## Environment";
/// The redacted log tails, while logs are included.
pub const LOGS_FILE: &str = "logs.txt";
/// Heading of the body's section quoting log lines.
pub const LOGS_HEADING: &str = "## Logs";

/// `report.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportFile {
    #[serde(default)]
    pub environment: Option<FeedbackEnvironment>,
    #[serde(default)]
    pub proposal: Option<FeedbackProposal>,
    #[serde(default)]
    pub sent: Option<FeedbackSent>,
    /// Set while `logs.txt` is attached ("Include logs").
    #[serde(default)]
    pub logs: Option<FeedbackLogs>,
}

/// One session's report folder.
#[derive(Debug, Clone)]
pub struct ReportStore {
    dir: PathBuf,
}

impl ReportStore {
    /// The folder `dir` (it must exist).
    pub fn open(dir: &Path) -> io::Result<Self> {
        if !dir.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no feedback folder {}", dir.display()),
            ));
        }
        Ok(Self {
            dir: dir.to_path_buf(),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// `logs.txt`'s path.
    pub fn logs_path(&self) -> PathBuf {
        self.dir.join(LOGS_FILE)
    }

    /// `logs.txt`; `None` when logs aren't included.
    pub fn read_logs(&self) -> io::Result<Option<String>> {
        match fs::read_to_string(self.logs_path()) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Replace `logs.txt` (call it under [`Self::update`]).
    pub fn write_logs(&self, text: &str) -> io::Result<()> {
        write_bytes(&self.logs_path(), text.as_bytes())
    }

    /// Delete `logs.txt` (call it under [`Self::update`]).
    pub fn remove_logs(&self) -> io::Result<()> {
        match fs::remove_file(self.logs_path()) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// The report; empty when nothing was written yet.
    pub fn load(&self) -> io::Result<ReportFile> {
        match fs::read(self.dir.join(REPORT_FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: {e}", self.dir.join(REPORT_FILE).display()),
                )
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(ReportFile::default()),
            Err(e) => Err(e),
        }
    }

    /// Change the report under the lock; `f`'s error leaves it as it was.
    /// Returns `f`'s value and the report as written.
    pub fn update<T, E: From<io::Error>>(
        &self,
        f: impl FnOnce(&mut ReportFile) -> Result<T, E>,
    ) -> Result<(T, ReportFile), E> {
        let _lock = Lock::take(&self.dir)?;
        let mut file = self.load()?;
        let out = f(&mut file)?;
        write_json(&self.dir.join(REPORT_FILE), &file)?;
        Ok((out, file))
    }
}

/// What Send files for `proposal`: the kind's prefix on the title, the
/// body, the Environment block (when known) and a hidden marker naming
/// the kind (labels from people who can't triage are dropped by GitHub;
/// the marker and the prefix keep the kind findable).
pub fn issue_of(proposal: &FeedbackProposal, env: Option<&FeedbackEnvironment>) -> FeedbackIssue {
    let kind = proposal.kind;
    let mut body = proposal.body.trim().to_string();
    if let Some(env) = env {
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        body.push_str(&environment_block(env));
    }
    body.push_str(&format!("\n\n<!-- vibe-feedback: {} -->\n", kind.as_str()));
    FeedbackIssue {
        title: format!("{} {}", kind.title_prefix(), proposal.title.trim()),
        body,
        labels: vec![kind.label().to_string()],
    }
}

/// The `## Environment` section the daemon adds to every report.
pub fn environment_block(env: &FeedbackEnvironment) -> String {
    let or_unknown = |s: &str| match s.trim() {
        "" => "unknown".to_string(),
        s => s.to_string(),
    };
    format!(
        "{ENVIRONMENT_HEADING}\n\n\
         - Vibe IDE (GUI): {client_version} on {client_os}\n\
         - vibed: {vibed_version} (protocol {protocol}) on {server_os} {server_arch}",
        client_version = or_unknown(&env.client_version),
        client_os = or_unknown(&env.client_os),
        vibed_version = or_unknown(&env.vibed_version),
        protocol = env.protocol,
        server_os = env.server_os,
        server_arch = env.server_arch,
    )
}

/// `file` as the protocol's report for `session_id`; `fallback` stands in
/// for an environment that was never written.
pub fn report_of(
    session_id: &str,
    file: &ReportFile,
    fallback: impl FnOnce() -> FeedbackEnvironment,
) -> FeedbackReport {
    let environment = file.environment.clone().unwrap_or_else(fallback);
    FeedbackReport {
        session_id: session_id.to_string(),
        issue: file
            .proposal
            .as_ref()
            .map(|p| issue_of(p, Some(&environment))),
        environment,
        proposal: file.proposal.clone(),
        sent: file.sent.clone(),
        logs: file.logs.clone(),
    }
}

/// A proposal from the tool's arguments, checked: a known kind, a title
/// (without a kind prefix Claude may have added anyway) and a body within
/// the limits.
pub fn proposal(kind: &str, title: &str, body: &str) -> Result<FeedbackProposal, String> {
    let kind = FeedbackKind::parse(kind)
        .ok_or_else(|| format!("kind must be bug, feature or feedback, not {kind:?}"))?;
    let mut title = title.trim();
    for k in [
        FeedbackKind::Bug,
        FeedbackKind::Feature,
        FeedbackKind::Feedback,
    ] {
        if let Some(rest) = strip_prefix_ci(title, k.title_prefix()) {
            title = rest.trim_start();
        }
    }
    if title.is_empty() {
        return Err("title is empty".into());
    }
    if title.chars().count() > MAX_TITLE {
        return Err(format!("title is longer than {MAX_TITLE} characters"));
    }
    let body = body.trim();
    if body.is_empty() {
        return Err("body is empty".into());
    }
    if body.len() > MAX_BODY {
        return Err(format!("body is longer than {MAX_BODY} bytes"));
    }
    if body.contains(ENVIRONMENT_HEADING) {
        return Err(format!(
            "leave out {ENVIRONMENT_HEADING:?}: Vibe adds it to the report itself"
        ));
    }
    Ok(FeedbackProposal {
        kind,
        title: title.to_string(),
        body: body.to_string(),
    })
}

/// `logs.txt` from the GUI's and the daemon's log tails (each cut to
/// [`redact::TAIL_LINES`] / [`redact::TAIL_BYTES`] and redacted with
/// `ctx`, whoever redacted them before), and how many lines of each it
/// holds.
pub fn logs_text(
    gui: Option<&str>,
    vibed: Option<&str>,
    ctx: &RedactCtx,
) -> (String, FeedbackLogs) {
    let prepare = |text: Option<&str>| -> String {
        let tail = redact::tail(
            text.unwrap_or_default(),
            redact::TAIL_LINES,
            redact::TAIL_BYTES,
        );
        redact::redact(tail.trim_end(), ctx)
    };
    let (gui, vibed) = (prepare(gui), prepare(vibed));
    let count = |t: &str| t.lines().count() as u32;
    let mut out = String::from(
        "Redacted log tails for this report (paths, names, addresses and secrets \
         are already replaced). Quote only the lines that matter, at most about 40.\n",
    );
    for (name, text) in [
        ("Vibe IDE GUI (vibe-gui.log)", &gui),
        ("server (vibed.log)", &vibed),
    ] {
        out.push_str(&format!("\n===== {name}: {} lines =====\n", count(text)));
        if text.is_empty() {
            out.push_str("(no log)\n");
        } else {
            out.push_str(text);
            out.push('\n');
        }
    }
    let logs = FeedbackLogs {
        gui_lines: count(&gui),
        vibed_lines: count(&vibed),
    };
    (out, logs)
}

/// Where `body`'s [`LOGS_HEADING`] section is: from its heading line to
/// the next `#`/`##` heading outside a code fence (or the end).
fn logs_section(body: &str) -> Option<std::ops::Range<usize>> {
    let mut start = None;
    let mut fenced = false;
    let mut pos = 0;
    for line in body.split_inclusive('\n') {
        let t = line.trim();
        if t.starts_with("```") || t.starts_with("~~~") {
            fenced = !fenced;
        } else if !fenced {
            let heading = t.starts_with("# ") || t.starts_with("## ");
            match start {
                None if t.eq_ignore_ascii_case(LOGS_HEADING) => start = Some(pos),
                Some(s) if heading => return Some(s..pos),
                _ => {}
            }
        }
        pos += line.len();
    }
    start.map(|s| s..body.len())
}

/// `body` without its [`LOGS_HEADING`] section (logs unticked).
pub fn strip_logs_section(body: &str) -> String {
    match logs_section(body) {
        Some(r) => {
            let (head, tail) = (body[..r.start].trim_end(), body[r.end..].trim_start());
            match (head.is_empty(), tail.is_empty()) {
                (_, true) => head.to_string(),
                (true, _) => tail.to_string(),
                _ => format!("{head}\n\n{tail}"),
            }
        }
        None => body.to_string(),
    }
}

/// `body` with its [`LOGS_HEADING`] section redacted (again): whatever
/// Claude quoted, or the user pasted, nothing secret goes public.
pub fn redact_logs_section(body: &str, ctx: &RedactCtx) -> String {
    match logs_section(body) {
        Some(r) => format!(
            "{}{}{}",
            &body[..r.start],
            redact::redact(&body[r.clone()], ctx),
            &body[r.end..]
        ),
        None => body.to_string(),
    }
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    write_bytes(path, &bytes)
}

/// Replace `path` atomically (temp file, rename).
fn write_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

/// An exclusive `flock` on `<dir>/.lock` (Unix), released on drop.
struct Lock {
    _file: File,
}

impl Lock {
    fn take(dir: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(LOCK_FILE))?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            loop {
                // SAFETY: flock on a file descriptor we own.
                let r = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
                if r == 0 {
                    break;
                }
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
        Ok(Self { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> FeedbackEnvironment {
        FeedbackEnvironment {
            client_version: "0.1.0+build.57".into(),
            client_os: "windows x86_64".into(),
            vibed_version: "0.1.0".into(),
            protocol: 41,
            server_os: "linux".into(),
            server_arch: "x86_64".into(),
        }
    }

    #[test]
    fn proposals_are_checked_and_lose_a_kind_prefix() {
        let p = proposal("Bug", "  [bug] Diff flickers ", " It flickers. ").unwrap();
        assert_eq!(p.kind, FeedbackKind::Bug);
        assert_eq!(p.title, "Diff flickers");
        assert_eq!(p.body, "It flickers.");
        assert_eq!(
            proposal("feature request", "Dark mode", "x").unwrap().kind,
            FeedbackKind::Feature
        );
        assert!(proposal("question", "t", "b").is_err());
        assert!(proposal("bug", "[Bug]", "b").is_err());
        assert!(proposal("bug", "t", "  ").is_err());
        assert!(proposal("bug", &"t".repeat(MAX_TITLE + 1), "b").is_err());
        assert!(proposal("bug", "t", &"b".repeat(MAX_BODY + 1)).is_err());
        assert!(proposal("bug", "t", "x\n\n## Environment\n\nlinux").is_err());
    }

    #[test]
    fn the_issue_has_the_prefix_environment_and_marker() {
        let p = proposal(
            "bug",
            "Diff flickers",
            "Summary.\n\n## Steps to reproduce\n\n1. Open",
        )
        .unwrap();
        let issue = issue_of(&p, Some(&env()));
        assert_eq!(issue.title, "[Bug] Diff flickers");
        assert_eq!(issue.labels, vec!["bug".to_string()]);
        assert!(
            issue
                .body
                .starts_with("Summary.\n\n## Steps to reproduce\n\n1. Open\n\n## Environment\n\n")
        );
        assert!(
            issue
                .body
                .contains("- Vibe IDE (GUI): 0.1.0+build.57 on windows x86_64\n")
        );
        assert!(
            issue
                .body
                .contains("- vibed: 0.1.0 (protocol 41) on linux x86_64")
        );
        assert!(issue.body.ends_with("\n\n<!-- vibe-feedback: bug -->\n"));

        let f = proposal("feature", "Dark mode", "## What I want\n\nDark.").unwrap();
        let issue = issue_of(&f, None);
        assert_eq!(issue.title, "[Feature] Dark mode");
        assert_eq!(issue.labels, vec!["enhancement".to_string()]);
        assert!(!issue.body.contains(ENVIRONMENT_HEADING));
        assert!(issue.body.contains("<!-- vibe-feedback: feature -->"));
    }

    #[test]
    fn blank_client_fields_read_unknown() {
        let mut e = env();
        e.client_version = " ".into();
        e.client_os = String::new();
        assert!(environment_block(&e).contains("- Vibe IDE (GUI): unknown on unknown\n"));
    }

    #[test]
    fn store_round_trip_keeps_each_writers_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ReportStore::open(tmp.path()).unwrap();
        assert_eq!(store.load().unwrap(), ReportFile::default());
        store
            .update(|f| {
                f.environment = Some(env());
                Ok::<_, io::Error>(())
            })
            .unwrap();
        let p = proposal("feedback", "Love it", "Nice app.").unwrap();
        let (_, file) = store
            .update(|f| {
                f.proposal = Some(p.clone());
                Ok::<_, io::Error>(())
            })
            .unwrap();
        assert_eq!(file.environment, Some(env()));
        assert_eq!(store.load().unwrap(), file);
        let r = report_of("s", &file, || unreachable!());
        assert_eq!(r.issue.unwrap().title, "[Feedback] Love it");
        // A failed change leaves the file alone.
        let e = store.update(|f| {
            f.proposal = None;
            Err::<(), _>(io::Error::other("no"))
        });
        assert!(e.is_err());
        assert_eq!(store.load().unwrap().proposal, Some(p));
        assert!(ReportStore::open(&tmp.path().join("missing")).is_err());
    }

    fn ctx() -> RedactCtx {
        RedactCtx {
            user: Some("jdoe".into()),
            host: Some("bayou".into()),
            home: Some("/home/jdoe".into()),
        }
    }

    #[test]
    fn logs_text_is_cut_redacted_and_counted() {
        let gui = "[WARN vibe_gui] C:\\Users\\jdoe\\x token=ghp_abcdefghij0123456789\n";
        let vibed: String = (0..500)
            .map(|i| format!("vibed line {i} on bayou\n"))
            .collect();
        let (text, logs) = logs_text(Some(gui), Some(&vibed), &ctx());
        assert_eq!(logs.gui_lines, 1);
        assert_eq!(logs.vibed_lines, redact::TAIL_LINES as u32);
        assert!(text.contains("===== Vibe IDE GUI (vibe-gui.log): 1 lines ====="));
        assert!(
            text.contains("[WARN vibe_gui] ~\\x token=<redacted>\n"),
            "{text}"
        );
        assert!(text.contains("vibed line 499 on <host>\n"));
        assert!(!text.contains("vibed line 199 "));
        for leak in ["jdoe", "bayou", "ghp_"] {
            assert!(!text.contains(leak), "{leak}");
        }
        let (none, logs) = logs_text(None, None, &ctx());
        assert_eq!((logs.gui_lines, logs.vibed_lines), (0, 0));
        assert_eq!(none.matches("(no log)").count(), 2);
    }

    #[test]
    fn the_logs_section_is_found_outside_code_fences() {
        let body = "Summary.\n\n## Steps to reproduce\n\n1. Open\n\n## Logs\n\n```\n## not a heading\nERROR /home/jdoe x\n```\n\n## Expected\n\nCalm.";
        assert_eq!(
            strip_logs_section(body),
            "Summary.\n\n## Steps to reproduce\n\n1. Open\n\n## Expected\n\nCalm."
        );
        let redacted = redact_logs_section(body, &ctx());
        assert!(redacted.contains("ERROR ~ x"), "{redacted}");
        assert!(redacted.starts_with("Summary.\n\n## Steps to reproduce\n\n1. Open\n\n## Logs\n"));
        // At the end, and alone.
        assert_eq!(strip_logs_section("A.\n\n## Logs\n\n```\nx\n```\n"), "A.");
        assert_eq!(
            strip_logs_section("## Logs\n\nx\n\n## Why\n\ny"),
            "## Why\n\ny"
        );
        // No section: untouched.
        assert_eq!(
            strip_logs_section("A.\n\n## Login\n\nx"),
            "A.\n\n## Login\n\nx"
        );
        assert_eq!(redact_logs_section("/home/jdoe", &ctx()), "/home/jdoe");
    }

    #[test]
    fn logs_file_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ReportStore::open(tmp.path()).unwrap();
        assert_eq!(store.read_logs().unwrap(), None);
        store.remove_logs().unwrap();
        store.write_logs("a\n").unwrap();
        assert_eq!(store.read_logs().unwrap().as_deref(), Some("a\n"));
        store.remove_logs().unwrap();
        assert!(!store.logs_path().exists());
    }
}
