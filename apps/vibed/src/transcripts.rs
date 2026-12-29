//! Sharing a session's Claude transcript with the team (issue #176).
//!
//! When a project has `share_transcripts` on, every PR push also pushes a
//! redacted copy of the session's Claude Code transcript to a hidden ref
//! on `origin`: `refs/vibe/transcripts/<branch>/<session-id>`. The ref
//! points at a commit (written straight into the object database, no
//! worktree touched) whose tree holds:
//!
//! - `transcript.jsonl`: the main thread, redacted;
//! - `subagents/agent-*.jsonl`: the subagents' threads, when there are any
//!   (Claude keeps them in `<project dir>/<session-id>/subagents/`);
//! - `meta.json`: a [`SharedTranscriptMeta`].
//!
//! Each push makes a commit whose parent is the previous one, so the push
//! is a fast-forward and the history is kept. Branch pushes, the PR diff
//! and a plain `git fetch` never see these refs.
//!
//! **Redaction.** Every JSON string (keys too) of every line goes through
//! [`vibe_proto::redact::redact`]: tokens, emails, IPs, the user and host
//! names, and home folders (to `~`; #177 rewrites `cwd` on the way in
//! anyway). A line that isn't JSON is redacted as text. Strings longer
//! than [`MAX_INLINE_BYTES`] (inlined tool results) are cut, ending with a
//! `…[truncated N bytes]` marker. Transcripts over [`MAX_TRANSCRIPT_BYTES`]
//! (subagents included) are not shared at all.
//!
//! **Bringing one in (#177).** `StartPrSession` on a teammate's PR reads a
//! shared transcript back ([`fetch_shared`]): to show it in the new
//! session's chat log under a divider ([`seed_events`]), or to resume it
//! ([`install_for_resume`]): written under the new worktree's Claude
//! project folder ([`project_dir_name`]) as the session's own transcript,
//! with `sessionId`, the sharer's (redacted) worktree path and cut images
//! rewritten ([`rewrite_jsonl`]), so the agent's `--resume <id>` finds it.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use vibe_git::{CliGit, GitBackend, GitError, NETWORK_TIMEOUT};
use vibe_proto::SessionInfo;
use vibe_proto::redact::{RedactCtx, redact};

use crate::server::State;

/// Transcripts (main thread plus subagents) bigger than this are skipped.
pub(crate) const MAX_TRANSCRIPT_BYTES: u64 = 25 * 1024 * 1024;
/// JSON strings longer than this (inlined tool results) are truncated.
pub(crate) const MAX_INLINE_BYTES: usize = 64 * 1024;

/// Where shared transcripts live on the remote.
pub(crate) const REF_PREFIX: &str = "refs/vibe/transcripts";
/// Where [`shared_transcripts`] fetches them to locally.
pub(crate) const REMOTE_REF_PREFIX: &str = "refs/vibe/remote-transcripts";

/// The main thread's file in a bundle.
pub(crate) const TRANSCRIPT_FILE: &str = "transcript.jsonl";
/// The metadata file in a bundle.
pub(crate) const META_FILE: &str = "meta.json";
/// The folder of the subagents' threads in a bundle.
pub(crate) const SUBAGENTS_DIR: &str = "subagents";

/// `meta.json` of a shared transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedTranscriptMeta {
    /// The Claude session id (the transcript's file name).
    pub session_id: String,
    pub branch: String,
    /// `git config user.name` of whoever shared it (empty if unset).
    pub author: String,
    pub title: Option<String>,
    pub vibe_version: String,
    /// Unix seconds.
    pub shared_at: i64,
    /// The worktree the conversation ran in, on the sharer's machine,
    /// redacted like the transcript's own `cwd` fields (`~/...`).
    pub cwd: String,
}

/// The files of a shared transcript commit, paths relative to its tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Bundle {
    pub files: Vec<(String, Vec<u8>)>,
}

/// Why a transcript wasn't bundled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Skip {
    /// No transcript file for the session.
    Missing,
    /// Bigger than [`MAX_TRANSCRIPT_BYTES`] (the size in bytes).
    TooLarge(u64),
    /// Reading it failed.
    Io(String),
}

impl std::fmt::Display for Skip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Skip::Missing => write!(f, "no Claude transcript was found for this session"),
            Skip::TooLarge(n) => write!(
                f,
                "the transcript is {} MB, over the {} MB sharing limit",
                n.div_ceil(1024 * 1024),
                MAX_TRANSCRIPT_BYTES / (1024 * 1024)
            ),
            Skip::Io(e) => write!(f, "could not read the transcript: {e}"),
        }
    }
}

/// The subagent transcripts next to `transcript` (`<dir>/<id>/subagents/
/// agent-*.jsonl`), sorted by name.
pub(crate) fn subagent_files(transcript: &Path) -> Vec<PathBuf> {
    let Some(stem) = transcript.file_stem() else {
        return Vec::new();
    };
    let dir = transcript.with_file_name(stem).join(SUBAGENTS_DIR);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("agent-") && n.ends_with(".jsonl"))
        })
        .collect();
    out.sort();
    out
}

/// Read, redact and bundle the transcript at `transcript` (and its
/// subagents) with `meta`.
pub(crate) fn build_bundle(
    transcript: &Path,
    meta: &SharedTranscriptMeta,
    ctx: &RedactCtx,
) -> Result<Bundle, Skip> {
    let subagents = subagent_files(transcript);
    let size = |p: &Path| fs::metadata(p).map(|m| m.len());
    let mut total = match size(transcript) {
        Ok(n) => n,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Skip::Missing),
        Err(e) => return Err(Skip::Io(e.to_string())),
    };
    for p in &subagents {
        total += size(p).unwrap_or(0);
    }
    if total > MAX_TRANSCRIPT_BYTES {
        return Err(Skip::TooLarge(total));
    }
    let read = |p: &Path| {
        fs::read(p)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .map_err(|e| Skip::Io(e.to_string()))
    };
    let mut files = vec![(
        TRANSCRIPT_FILE.to_string(),
        redact_jsonl(&read(transcript)?, ctx).into_bytes(),
    )];
    for p in &subagents {
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        files.push((
            format!("{SUBAGENTS_DIR}/{name}"),
            redact_jsonl(&read(p)?, ctx).into_bytes(),
        ));
    }
    // The cwd as the redacted lines have it, so #177 can find and rewrite it.
    let meta = SharedTranscriptMeta {
        cwd: redact(&meta.cwd, ctx),
        ..meta.clone()
    };
    let mut meta_json = serde_json::to_vec_pretty(&meta).map_err(|e| Skip::Io(e.to_string()))?;
    meta_json.push(b'\n');
    files.push((META_FILE.to_string(), meta_json));
    Ok(Bundle { files })
}

/// `text` (JSON lines) with every line redacted: JSON lines value by
/// value ([`redact_value`]), others as text. Blank lines are dropped.
pub(crate) fn redact_jsonl(text: &str, ctx: &RedactCtx) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(mut v) => {
                redact_value(&mut v, ctx);
                out.push_str(&v.to_string());
            }
            Err(_) => out.push_str(&truncate(redact(line, ctx))),
        }
        out.push('\n');
    }
    out
}

/// Redact (then [`truncate`]) every string in `v`, object keys included.
pub(crate) fn redact_value(v: &mut Value, ctx: &RedactCtx) {
    match v {
        Value::String(s) => *s = truncate(redact(s, ctx)),
        Value::Array(items) => items.iter_mut().for_each(|i| redact_value(i, ctx)),
        Value::Object(map) => {
            let old = std::mem::take(map);
            for (k, mut val) in old {
                redact_value(&mut val, ctx);
                map.insert(redact(&k, ctx), val);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// `s` cut to [`MAX_INLINE_BYTES`] (on a char boundary) with a
/// `…[truncated N bytes]` marker, when longer.
pub(crate) fn truncate(s: String) -> String {
    if s.len() <= MAX_INLINE_BYTES {
        return s;
    }
    let mut cut = MAX_INLINE_BYTES;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…[truncated {} bytes]", &s[..cut], s.len() - cut)
}

/// Now, in unix seconds.
pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// `refs/vibe/transcripts/<branch>/<session_id>`.
pub(crate) fn ref_name(branch: &str, session_id: &str) -> String {
    format!("{REF_PREFIX}/{branch}/{session_id}")
}

/// `refs/vibe/remote-transcripts/<branch>/<session_id>`: where
/// [`shared_transcripts`] fetched a teammate's shared transcript to.
pub(crate) fn remote_ref_name(branch: &str, session_id: &str) -> String {
    format!("{REMOTE_REF_PREFIX}/{branch}/{session_id}")
}

/// The transcripts shared on `origin` for `branch`, newest first: `git
/// ls-remote` of `refs/vibe/transcripts/<branch>/*`, then (when there are
/// any) a fetch of them into `refs/vibe/remote-transcripts/<branch>/*`
/// ([`remote_ref_name`]), and each one's `meta.json`. A ref whose
/// `meta.json` is missing or unreadable is left out. Network errors come
/// back as they are; callers that only want to know (`has_transcript`)
/// can treat them as "none".
pub fn shared_transcripts(
    repo: &Path,
    branch: &str,
) -> Result<Vec<SharedTranscriptMeta>, GitError> {
    shared_transcripts_with(&CliGit, repo, crate::merge::REMOTE, branch, NETWORK_TIMEOUT)
}

/// The branches with at least one transcript shared on `remote`: one
/// `git ls-remote` of everything under `refs/vibe/transcripts/`.
pub(crate) fn shared_branches(
    git: &impl GitBackend,
    repo: &Path,
    remote: &str,
    timeout: Duration,
) -> Result<std::collections::HashSet<String>, GitError> {
    let refs = git.ls_remote_refs_deep(repo, remote, REF_PREFIX, timeout)?;
    Ok(refs
        .iter()
        .filter_map(|(name, _)| {
            let rest = name.strip_prefix(REF_PREFIX)?.strip_prefix('/')?;
            let (branch, _id) = rest.rsplit_once('/')?;
            Some(branch.to_string())
        })
        .collect())
}

/// [`shared_transcripts`] with its git, remote and timeout spelled out.
pub(crate) fn shared_transcripts_with(
    git: &impl GitBackend,
    repo: &Path,
    remote: &str,
    branch: &str,
    timeout: Duration,
) -> Result<Vec<SharedTranscriptMeta>, GitError> {
    let prefix = format!("{REF_PREFIX}/{branch}");
    let refs = git.ls_remote_refs(repo, remote, &prefix, timeout)?;
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    let local = format!("{REMOTE_REF_PREFIX}/{branch}");
    git.fetch_refs(repo, remote, &prefix, &local, timeout)?;
    let mut out: Vec<SharedTranscriptMeta> = refs
        .iter()
        .filter_map(|(name, _)| {
            let id = name.rsplit('/').next()?;
            let bytes = git
                .file_at(repo, &remote_ref_name(branch, id), META_FILE)
                .ok()??;
            serde_json::from_slice(&bytes).ok()
        })
        .collect();
    out.sort_by(|a, b| {
        b.shared_at
            .cmp(&a.shared_at)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    Ok(out)
}

/// A teammate's shared transcript, read out of the ref
/// [`shared_transcripts`] fetched it to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SharedBundle {
    pub meta: SharedTranscriptMeta,
    /// `transcript.jsonl`.
    pub transcript: String,
    /// `subagents/agent-*.jsonl`: (file name, contents), sorted by name.
    pub subagents: Vec<(String, String)>,
}

/// The shared transcript to use of `list` (newest first, as
/// [`shared_transcripts`] returns it): the one of session `wanted` when
/// given and there, else the newest.
pub(crate) fn pick_transcript<'a>(
    list: &'a [SharedTranscriptMeta],
    wanted: Option<&str>,
) -> Option<&'a SharedTranscriptMeta> {
    wanted
        .and_then(|id| list.iter().find(|m| m.session_id == id))
        .or_else(|| list.first())
}

/// Read the shared transcript of session `session_id` on `branch` out of
/// its fetched ref ([`remote_ref_name`], see [`shared_transcripts`]):
/// `meta.json` and `transcript.jsonl` (both required) and the subagents'
/// threads.
pub(crate) fn read_bundle(
    git: &impl GitBackend,
    repo: &Path,
    branch: &str,
    session_id: &str,
) -> Result<SharedBundle, String> {
    let rev = remote_ref_name(branch, session_id);
    let read = |path: &str| -> Result<Vec<u8>, String> {
        git.file_at(repo, &rev, path)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("the shared transcript has no {path}"))
    };
    let meta: SharedTranscriptMeta = serde_json::from_slice(&read(META_FILE)?)
        .map_err(|e| format!("the shared transcript's {META_FILE} is unreadable: {e}"))?;
    let text = |b: Vec<u8>| String::from_utf8_lossy(&b).into_owned();
    let transcript = text(read(TRANSCRIPT_FILE)?);
    let mut subagents = Vec::new();
    for name in git
        .files_at(repo, &rev, SUBAGENTS_DIR)
        .map_err(|e| e.to_string())?
    {
        let usable =
            name.starts_with("agent-") && name.ends_with(".jsonl") && !name.contains(['/', '\\']);
        if !usable {
            continue;
        }
        let body = read(&format!("{SUBAGENTS_DIR}/{name}"))?;
        subagents.push((name, text(body)));
    }
    Ok(SharedBundle {
        meta,
        transcript,
        subagents,
    })
}

/// What an image too big to share (its data cut by [`truncate`]) becomes
/// on the way in, so a resumed conversation never sends a broken image.
pub(crate) const DROPPED_IMAGE: &str = "[image left out: too big to share]";

/// Claude Code's folder name, under its transcript root, for the
/// conversations run in `cwd`: every character but ASCII letters and
/// digits becomes `-` (`/home/a/.x` → `-home-a--x`).
pub(crate) fn project_dir_name(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// The session id a resumed conversation gets: the teammate's own (so the
/// agent's `--resume <id>` finds it) unless it isn't a UUID or `in_use`
/// says it's taken here (picked up twice, or shared from this machine),
/// then a fresh one.
pub(crate) fn resume_id(theirs: &str, in_use: impl Fn(&str) -> bool) -> String {
    match uuid::Uuid::parse_str(theirs) {
        Ok(u) if !in_use(&u.hyphenated().to_string()) => u.hyphenated().to_string(),
        _ => vibe_core::new_session_id(),
    }
}

/// `text` (a shared transcript's JSON lines) made to belong to session
/// `session_id` run in `to_cwd`: each line's `sessionId` set to it, the
/// sharer's (redacted) worktree `from_cwd` replaced by `to_cwd` wherever
/// it starts a path in a string (`cwd`, tool inputs, results), and images
/// whose data was cut replaced by a [`DROPPED_IMAGE`] text block. Lines
/// that aren't JSON are kept as they are; blank ones dropped.
pub(crate) fn rewrite_jsonl(text: &str, from_cwd: &str, to_cwd: &str, session_id: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(mut v) => {
                rewrite_value(&mut v, from_cwd, to_cwd);
                if let Some(obj) = v.as_object_mut()
                    && obj.contains_key("sessionId")
                {
                    obj.insert("sessionId".into(), Value::String(session_id.into()));
                }
                out.push_str(&v.to_string());
            }
            Err(_) => out.push_str(line),
        }
        out.push('\n');
    }
    out
}

fn rewrite_value(v: &mut Value, from: &str, to: &str) {
    match v {
        Value::String(s) => {
            if let Some(new) = replace_path(s, from, to) {
                *s = new;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|i| rewrite_value(i, from, to)),
        Value::Object(map) => {
            if is_cut_image(map) {
                *v = serde_json::json!({"type": "text", "text": DROPPED_IMAGE});
                return;
            }
            map.values_mut().for_each(|i| rewrite_value(i, from, to));
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// An `{"type":"image","source":{"data":...}}` block whose data was cut.
fn is_cut_image(map: &serde_json::Map<String, Value>) -> bool {
    map.get("type").and_then(Value::as_str) == Some("image")
        && map
            .get("source")
            .and_then(|s| s.get("data"))
            .and_then(Value::as_str)
            .is_some_and(|d| d.contains("…[truncated "))
}

/// `s` with each `from` that is a whole path (or a path's leading part:
/// followed by the end, a separator or a non-path character) replaced by
/// `to`; `None` when there is none.
fn replace_path(s: &str, from: &str, to: &str) -> Option<String> {
    if from.is_empty() || !s.contains(from) {
        return None;
    }
    let path_char = |c: char| c.is_alphanumeric() || matches!(c, '.' | '-' | '_');
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    let mut changed = false;
    while let Some(i) = rest.find(from) {
        let after = &rest[i + from.len()..];
        let whole = !after.chars().next().is_some_and(path_char);
        out.push_str(&rest[..i]);
        out.push_str(if whole { to } else { from });
        changed |= whole;
        rest = after;
    }
    out.push_str(rest);
    changed.then_some(out)
}

/// Install `bundle` so Claude can `--resume` it as session `session_id`
/// in `worktree`: [`rewrite_jsonl`] of its main thread to
/// `<root>/<project_dir_name(worktree)>/<session_id>.jsonl`, and of its
/// subagents to `<that dir>/<session_id>/subagents/`. Returns the main
/// thread's path.
pub(crate) fn install_for_resume(
    bundle: &SharedBundle,
    root: &Path,
    worktree: &Path,
    session_id: &str,
) -> std::io::Result<PathBuf> {
    let dir = root.join(project_dir_name(worktree));
    private_dir(&dir)?;
    let to = worktree.to_string_lossy();
    let from = bundle.meta.cwd.as_str();
    let main = dir.join(format!("{session_id}.jsonl"));
    private_file(
        &main,
        &rewrite_jsonl(&bundle.transcript, from, &to, session_id),
    )?;
    if !bundle.subagents.is_empty() {
        let sub = dir.join(session_id).join(SUBAGENTS_DIR);
        private_dir(&sub)?;
        for (name, text) in &bundle.subagents {
            private_file(&sub.join(name), &rewrite_jsonl(text, from, &to, session_id))?;
        }
    }
    Ok(main)
}

/// Create `dir` (and its parents) owner-only on Unix, like Claude's own.
fn private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)
}

/// Write `text` to a new owner-only (on Unix) file at `path`.
fn private_file(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut o = fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)?.write_all(text.as_bytes())
}

/// `path` as the agent will see it as its working directory (symlinks
/// resolved): the nearest folder of it that exists canonicalized, the rest
/// (not made yet, like a new worktree) joined back on.
pub(crate) fn resolved_path(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(real) = dunce_canonical(cur) {
            return rest.iter().rev().fold(real, |p, part| p.join(part));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                cur = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// `fs::canonicalize` without Windows' `\\?\` prefix (Claude names its
/// folders from the plain path).
fn dunce_canonical(p: &Path) -> std::io::Result<PathBuf> {
    let real = fs::canonicalize(p)?;
    #[cfg(windows)]
    {
        let s = real.to_string_lossy();
        if let Some(plain) = s.strip_prefix(r"\\?\")
            && !plain.starts_with("UNC\\")
        {
            return Ok(PathBuf::from(plain));
        }
    }
    Ok(real)
}

/// A teammate's shared conversation for a PR's `branch`, ready to bring
/// into a session: [`shared_transcripts`], [`pick_transcript`] (`wanted`,
/// else the newest), [`read_bundle`]. `Err` is the session warning saying
/// why there is none.
pub(crate) fn fetch_shared(
    repo: &Path,
    branch: &str,
    wanted: Option<&str>,
) -> Result<SharedBundle, String> {
    let fresh = "so this session starts a fresh conversation";
    let list = shared_transcripts(repo, branch).map_err(|e| {
        format!("Couldn't look up the Claude conversations shared on {branch} ({e}), {fresh}.")
    })?;
    let Some(meta) = pick_transcript(&list, wanted) else {
        return Err(format!(
            "No Claude conversation was shared on {branch}, {fresh}."
        ));
    };
    read_bundle(&CliGit, repo, branch, &meta.session_id).map_err(|e| {
        format!("The Claude conversation shared on {branch} couldn't be read ({e}), {fresh}.")
    })
}

/// The divider above a teammate's conversation in the chat log:
/// "Conversation from @alice's session, shared Dec 28, 2026 10:00 AM"
/// (America/Chicago).
pub(crate) fn divider_text(meta: &SharedTranscriptMeta, resumed: bool) -> String {
    let who = match meta.author.trim() {
        "" => "a teammate's session".to_string(),
        a => format!("@{a}'s session"),
    };
    let when = jiff::Timestamp::from_second(meta.shared_at)
        .ok()
        .and_then(|t| t.in_tz("America/Chicago").ok())
        .map(|z| format!(", shared {}", z.strftime("%b %-d, %Y %-I:%M %p %Z")))
        .unwrap_or_default();
    let tail = if resumed {
        " (resumed: Claude carries on from here)"
    } else {
        ""
    };
    format!("Conversation from {who}{when}{tail}")
}

/// The chat log seed for a teammate's conversation: a [`divider_text`],
/// their conversation as the chat view shows imported transcripts, then a
/// divider where this session's own conversation starts.
pub(crate) fn seed_events(bundle: &SharedBundle, resumed: bool) -> Vec<vibe_proto::ChatEvent> {
    use vibe_proto::ChatEvent;
    let mut events = vec![ChatEvent::Divider {
        text: divider_text(&bundle.meta, resumed),
    }];
    events.extend(vibe_agent::chat::import_transcript(
        bundle.transcript.lines(),
    ));
    events.push(ChatEvent::Divider {
        text: if resumed {
            "Your conversation continues below".to_string()
        } else {
            "End of the shared conversation; yours starts below".to_string()
        },
    });
    events
}

/// Undo [`install_for_resume`] (the session couldn't be created).
pub(crate) fn uninstall(main: &Path) {
    let _ = fs::remove_file(main);
    if let Some(stem) = main.file_stem() {
        let _ = fs::remove_dir_all(main.with_file_name(stem));
    }
    if let Some(dir) = main.parent() {
        let _ = fs::remove_dir(dir);
    }
}

/// What to share and where.
pub(crate) struct Share<'a> {
    /// Where git runs (the session's worktree).
    pub dir: &'a Path,
    pub remote: &'a str,
    pub transcript: &'a Path,
    pub meta: SharedTranscriptMeta,
    pub ctx: &'a RedactCtx,
    pub timeout: Duration,
}

/// Bundle the transcript and push it as a new commit on its ref (parent:
/// the local copy of the ref, the last one shared from here). When the
/// remote has moved on (shared from another clone), its ref is fetched and
/// the push retried once on top of it. Returns the ref name.
pub(crate) fn share(git: &impl GitBackend, s: &Share<'_>) -> Result<String, String> {
    let refname = ref_name(&s.meta.branch, &s.meta.session_id);
    let bundle = build_bundle(s.transcript, &s.meta, s.ctx).map_err(|e| e.to_string())?;
    let message = format!("vibe: transcript of session {}", s.meta.session_id);
    let push = || -> Result<String, GitError> {
        let parent = git.rev_parse(s.dir, &refname).ok();
        let commit = git.write_commit(s.dir, &bundle.files, parent.as_deref(), &message)?;
        git.push_ref(s.dir, s.remote, &commit, &refname, s.timeout)?;
        git.update_ref(s.dir, &refname, &commit)?;
        Ok(commit)
    };
    let pushed = push().or_else(|first| {
        // Mirror the remote's refs of this branch over the local ones.
        let prefix = format!("{REF_PREFIX}/{}", s.meta.branch);
        if git
            .fetch_refs(s.dir, s.remote, &prefix, &prefix, s.timeout)
            .is_err()
        {
            return Err(first);
        }
        push()
    });
    pushed.map(|_| refname).map_err(|e| e.to_string())
}

/// The git `user.name` in `dir` (empty when unset).
fn git_user_name(dir: &Path) -> String {
    std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["config", "--get", "user.name"])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// After a successful push of `branch` for `session`: share its transcript
/// if the project has sharing on. `None` when it's off; otherwise a
/// sentence for the merge result ("Shared..." or why it wasn't). Never
/// fails the merge.
pub(crate) fn share_after_push(
    state: &State,
    session: &SessionInfo,
    worktree: &Path,
    remote: &str,
    branch: &str,
) -> Option<String> {
    if !state.projects.share_transcripts(&session.project_id) {
        return None;
    }
    let not_shared = |why: &str| Some(format!("The Claude conversation was not shared: {why}."));
    let Some(transcript) = state.sessions.find_transcript(&session.id) else {
        return not_shared(&Skip::Missing.to_string());
    };
    let meta = SharedTranscriptMeta {
        session_id: session.id.clone(),
        branch: branch.to_string(),
        author: git_user_name(worktree),
        title: session.title.clone(),
        vibe_version: crate::vibe_build_info().semver(),
        shared_at: now(),
        cwd: session.worktree_path.clone(),
    };
    let ctx = RedactCtx::current();
    let share_req = Share {
        dir: worktree,
        remote,
        transcript: &transcript,
        meta,
        ctx: &ctx,
        timeout: NETWORK_TIMEOUT,
    };
    match share(&CliGit, &share_req) {
        Ok(_) => Some("Shared the Claude conversation with the team (redacted).".to_string()),
        Err(e) => {
            eprintln!(
                "vibed: transcript of session {} not shared: {e}",
                session.id
            );
            not_shared(&e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../tests/fixtures/transcripts/session.jsonl");

    fn ctx() -> RedactCtx {
        RedactCtx {
            user: Some("alice".into()),
            host: Some("devbox".into()),
            home: Some("/home/alice".into()),
        }
    }

    fn meta() -> SharedTranscriptMeta {
        SharedTranscriptMeta {
            session_id: "11111111-2222-3333-4444-555555555555".into(),
            branch: "vibe/abc".into(),
            author: "Alice".into(),
            title: Some("Fix the parser".into()),
            vibe_version: "0.1.0".into(),
            shared_at: 1_766_900_000,
            cwd: "/home/alice/vibed/app/.worktrees/abc".into(),
        }
    }

    #[test]
    fn secrets_are_gone_and_structure_kept() {
        let out = redact_jsonl(FIXTURE, &ctx());
        for secret in [
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "sk-ant-api03-SECRETSECRETSECRET",
            "alice@example.com",
            "203.0.113.7",
            "hunter2",
            "/home/alice",
            "devbox",
        ] {
            assert!(!out.contains(secret), "{secret} leaked: {out}");
        }
        let fixture_lines: Vec<_> = FIXTURE.lines().filter(|l| !l.trim().is_empty()).collect();
        let lines: Vec<_> = out.lines().collect();
        assert_eq!(lines.len(), fixture_lines.len());
        for (a, b) in fixture_lines.iter().zip(&lines) {
            let a: Value = serde_json::from_str(a).unwrap();
            let b: Value = serde_json::from_str(b).unwrap();
            assert_eq!(a["type"], b["type"]);
            assert_eq!(a["uuid"], b["uuid"]);
            assert_eq!(a["sessionId"], b["sessionId"]);
            assert_eq!(a["timestamp"], b["timestamp"]);
        }
        // Paths stay readable.
        assert!(out.contains("~/vibed/app/.worktrees/abc"), "{out}");
    }

    #[test]
    fn redacted_transcript_still_imports() {
        let before = vibe_agent::chat::import_transcript(FIXTURE.lines());
        let out = redact_jsonl(FIXTURE, &ctx());
        let after = vibe_agent::chat::import_transcript(out.lines());
        assert!(!after.is_empty());
        assert_eq!(before.len(), after.len());
        let text = format!("{after:?}");
        assert!(text.contains("Fix the parser please"), "{text}");
        assert!(!text.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"));
    }

    #[test]
    fn huge_strings_are_truncated() {
        let big = "x".repeat(MAX_INLINE_BYTES + 1000);
        let line = serde_json::json!({
            "type": "user",
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": big}
            ]}
        })
        .to_string();
        let out = redact_jsonl(&line, &ctx());
        let v: Value = serde_json::from_str(out.trim()).unwrap();
        let s = v["message"]["content"][0]["content"].as_str().unwrap();
        assert!(
            s.ends_with("…[truncated 1000 bytes]"),
            "{}",
            &s[s.len() - 40..]
        );
        assert!(s.len() < MAX_INLINE_BYTES + 100);
        // Multi-byte chars are cut on a boundary.
        let wide = "é".repeat(MAX_INLINE_BYTES);
        assert!(truncate(wide).contains("…[truncated"));
    }

    #[test]
    fn non_json_lines_are_redacted_as_text() {
        let out = redact_jsonl("not json ghp_abcdefghijklmnopqrstuvwxyz0123\n\n", &ctx());
        assert_eq!(out, "not json <redacted>\n");
    }

    #[test]
    fn bundle_has_transcript_subagents_and_meta() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("-home-alice-app");
        let id = "11111111-2222-3333-4444-555555555555";
        fs::create_dir_all(dir.join(id).join("subagents")).unwrap();
        let path = dir.join(format!("{id}.jsonl"));
        fs::write(&path, FIXTURE).unwrap();
        fs::write(
            dir.join(id).join("subagents").join("agent-a1.jsonl"),
            "{\"type\":\"user\",\"cwd\":\"/home/alice/x\"}\n",
        )
        .unwrap();
        fs::write(dir.join(id).join("subagents").join("notes.txt"), "skip me").unwrap();
        let b = build_bundle(&path, &meta(), &ctx()).unwrap();
        let names: Vec<_> = b.files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            ["transcript.jsonl", "subagents/agent-a1.jsonl", "meta.json"]
        );
        let sub = String::from_utf8(b.files[1].1.clone()).unwrap();
        assert!(sub.contains("\"cwd\":\"~/x\""), "{sub}");
        let m: SharedTranscriptMeta = serde_json::from_slice(&b.files[2].1).unwrap();
        assert_eq!(
            m,
            SharedTranscriptMeta {
                cwd: "~/vibed/app/.worktrees/abc".into(),
                ..meta()
            }
        );
    }

    #[test]
    fn missing_and_oversized_transcripts_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nope.jsonl");
        assert_eq!(build_bundle(&path, &meta(), &ctx()), Err(Skip::Missing));
        let f = fs::File::create(&path).unwrap();
        f.set_len(MAX_TRANSCRIPT_BYTES + 1).unwrap();
        let err = build_bundle(&path, &meta(), &ctx()).unwrap_err();
        assert_eq!(err, Skip::TooLarge(MAX_TRANSCRIPT_BYTES + 1));
        assert!(err.to_string().contains("over the 25 MB sharing limit"));
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A clone of `bare` at `dir`, with signing off and an identity.
    fn clone(bare: &Path, dir: &Path) {
        git(
            bare.parent().unwrap(),
            &["clone", "-q", bare.to_str().unwrap(), dir.to_str().unwrap()],
        );
        git(dir, &["config", "commit.gpgsign", "false"]);
        git(dir, &["config", "user.name", "Alice"]);
        git(dir, &["config", "user.email", "alice@example.com"]);
    }

    #[test]
    fn share_pushes_a_commit_chain_and_recovers_from_another_clone() {
        let tmp = tempfile::tempdir().unwrap();
        let bare = tmp.path().join("origin.git");
        git(
            tmp.path(),
            &["init", "-q", "--bare", bare.to_str().unwrap()],
        );
        let a = tmp.path().join("a");
        clone(&bare, &a);
        let transcript = tmp.path().join("s.jsonl");
        fs::write(&transcript, FIXTURE).unwrap();
        let ctx = ctx();
        let req = |dir| Share {
            dir,
            remote: "origin",
            transcript: &transcript,
            meta: meta(),
            ctx: &ctx,
            timeout: NETWORK_TIMEOUT,
        };
        let refname = share(&CliGit, &req(&a)).unwrap();
        assert_eq!(
            refname,
            "refs/vibe/transcripts/vibe/abc/11111111-2222-3333-4444-555555555555"
        );
        let first = git(&bare, &["rev-parse", &refname]);
        let shown = git(&bare, &["show", &format!("{refname}:transcript.jsonl")]);
        assert!(!shown.contains("ghp_"), "{shown}");
        assert!(git(&bare, &["show", &format!("{refname}:meta.json")]).contains("Fix the parser"));
        // No branch on the remote; nothing in the clone's status.
        assert_eq!(git(&bare, &["branch", "-a"]), "");
        assert_eq!(git(&a, &["status", "--porcelain"]), "");

        share(&CliGit, &req(&a)).unwrap();
        let second = git(&bare, &["rev-parse", &refname]);
        assert_ne!(second, first);
        assert_eq!(git(&bare, &["rev-parse", &format!("{refname}^")]), first);

        // Another clone without the local ref: rejected, fetched, retried.
        let b = tmp.path().join("b");
        clone(&bare, &b);
        share(&CliGit, &req(&b)).unwrap();
        let third = git(&bare, &["rev-parse", &refname]);
        assert_eq!(git(&bare, &["rev-parse", &format!("{refname}^")]), second);
        assert_eq!(git(&b, &["rev-parse", &refname]), third);

        // A push error comes back as text.
        let mut bad = req(&b);
        bad.remote = "nowhere";
        assert!(share(&CliGit, &bad).is_err());
        let mut missing = req(&b);
        let gone = tmp.path().join("gone.jsonl");
        missing.transcript = &gone;
        assert_eq!(
            share(&CliGit, &missing).unwrap_err(),
            Skip::Missing.to_string()
        );
    }

    #[test]
    fn shared_transcripts_lists_and_fetches_a_branchs_transcripts() {
        let tmp = tempfile::tempdir().unwrap();
        let bare = tmp.path().join("origin.git");
        git(
            tmp.path(),
            &["init", "-q", "--bare", bare.to_str().unwrap()],
        );
        let a = tmp.path().join("a");
        clone(&bare, &a);
        let transcript = tmp.path().join("s.jsonl");
        fs::write(&transcript, FIXTURE).unwrap();
        let ctx = ctx();
        let shared = |id: &str, branch: &str, at: i64| {
            let req = Share {
                dir: &a,
                remote: "origin",
                transcript: &transcript,
                meta: SharedTranscriptMeta {
                    session_id: id.into(),
                    branch: branch.into(),
                    shared_at: at,
                    ..meta()
                },
                ctx: &ctx,
                timeout: NETWORK_TIMEOUT,
            };
            share(&CliGit, &req).unwrap();
        };
        shared("s-old", "vibe/abc", 100);
        shared("s-new", "vibe/abc", 200);
        shared("s-other", "vibe/abc/deeper", 300);
        shared("s-elsewhere", "main", 400);

        let b = tmp.path().join("b");
        clone(&bare, &b);
        let list =
            shared_transcripts_with(&CliGit, &b, "origin", "vibe/abc", NETWORK_TIMEOUT).unwrap();
        let ids: Vec<_> = list.iter().map(|m| m.session_id.as_str()).collect();
        assert_eq!(ids, ["s-new", "s-old"]);
        assert_eq!(list[0].branch, "vibe/abc");
        assert_eq!(list[0].author, "Alice");
        assert_eq!(list[0].cwd, "~/vibed/app/.worktrees/abc");
        // Fetched for #177 to read.
        let bundle = CliGit
            .file_at(&b, &remote_ref_name("vibe/abc", "s-new"), TRANSCRIPT_FILE)
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&bundle).contains("Fix the parser please"));
        // Not in the clone's branches.
        assert!(!git(&b, &["branch", "-a"]).contains("transcripts"));

        assert!(
            shared_transcripts_with(&CliGit, &b, "origin", "nothing", NETWORK_TIMEOUT)
                .unwrap()
                .is_empty()
        );
        assert!(
            shared_transcripts_with(&CliGit, &b, "nowhere", "vibe/abc", NETWORK_TIMEOUT).is_err()
        );
        // The public helper uses origin.
        assert_eq!(
            shared_transcripts(&b, "main").unwrap()[0].session_id,
            "s-elsewhere"
        );
        // Which branches have any, in one call.
        let mut branches: Vec<_> = shared_branches(&CliGit, &b, "origin", NETWORK_TIMEOUT)
            .unwrap()
            .into_iter()
            .collect();
        branches.sort();
        assert_eq!(branches, ["main", "vibe/abc", "vibe/abc/deeper"]);
    }

    #[test]
    fn reads_a_bundle_out_of_a_fetched_ref() {
        let tmp = tempfile::tempdir().unwrap();
        let bare = tmp.path().join("origin.git");
        git(
            tmp.path(),
            &["init", "-q", "--bare", bare.to_str().unwrap()],
        );
        let a = tmp.path().join("a");
        clone(&bare, &a);
        let id = "11111111-2222-3333-4444-555555555555";
        let dir = tmp.path().join("projects").join("-home-alice-app");
        fs::create_dir_all(dir.join(id).join("subagents")).unwrap();
        let transcript = dir.join(format!("{id}.jsonl"));
        fs::write(&transcript, FIXTURE).unwrap();
        fs::write(
            dir.join(id).join("subagents").join("agent-a1.jsonl"),
            "{\"type\":\"user\",\"cwd\":\"/home/alice/x\"}\n",
        )
        .unwrap();
        let ctx = ctx();
        let req = Share {
            dir: &a,
            remote: "origin",
            transcript: &transcript,
            meta: meta(),
            ctx: &ctx,
            timeout: NETWORK_TIMEOUT,
        };
        share(&CliGit, &req).unwrap();

        let b = tmp.path().join("b");
        clone(&bare, &b);
        let list =
            shared_transcripts_with(&CliGit, &b, "origin", "vibe/abc", NETWORK_TIMEOUT).unwrap();
        let picked = pick_transcript(&list, None).unwrap();
        let bundle = read_bundle(&CliGit, &b, "vibe/abc", &picked.session_id).unwrap();
        assert_eq!(bundle.meta, list[0]);
        assert_eq!(bundle.meta.cwd, "~/vibed/app/.worktrees/abc");
        assert_eq!(bundle.transcript, redact_jsonl(FIXTURE, &ctx));
        assert_eq!(bundle.subagents.len(), 1);
        assert_eq!(bundle.subagents[0].0, "agent-a1.jsonl");
        assert!(bundle.subagents[0].1.contains("\"cwd\":\"~/x\""));
        // Not fetched: an error, not a panic.
        assert!(read_bundle(&CliGit, &b, "vibe/abc", "nope").is_err());
    }

    #[test]
    fn project_dirs_are_named_like_claudes() {
        assert_eq!(
            project_dir_name(Path::new("/home/ubuntu/.vibe-dev/worktrees/p/ab_c")),
            "-home-ubuntu--vibe-dev-worktrees-p-ab-c"
        );
        assert_eq!(
            project_dir_name(Path::new(r"C:\Users\me\app")),
            "C--Users-me-app"
        );
    }

    #[test]
    fn resume_id_keeps_theirs_unless_taken() {
        let theirs = "11111111-2222-3333-4444-555555555555";
        assert_eq!(resume_id(theirs, |_| false), theirs);
        assert_eq!(
            resume_id("11111111-2222-3333-4444-55555555555A", |_| false),
            "11111111-2222-3333-4444-55555555555a"
        );
        let fresh = resume_id(theirs, |id| id == theirs);
        assert_ne!(fresh, theirs);
        assert!(uuid::Uuid::parse_str(&fresh).is_ok());
        assert_ne!(resume_id("not-a-uuid", |_| false), "not-a-uuid");
    }

    /// The fixture as #176 shares it.
    fn shared_bundle() -> SharedBundle {
        let ctx = ctx();
        SharedBundle {
            meta: SharedTranscriptMeta {
                cwd: redact(&meta().cwd, &ctx),
                ..meta()
            },
            transcript: redact_jsonl(FIXTURE, &ctx),
            subagents: vec![(
                "agent-a1.jsonl".into(),
                redact_jsonl(
                    "{\"type\":\"user\",\"isSidechain\":true,\"sessionId\":\"11111111-2222-3333-4444-555555555555\",\"cwd\":\"/home/alice/vibed/app/.worktrees/abc\"}\n",
                    &ctx,
                ),
            )],
        }
    }

    #[test]
    fn rewrites_cwd_paths_and_session_ids() {
        let from = "~/vibed/app/.worktrees/abc";
        let line = serde_json::json!({
            "type": "assistant",
            "sessionId": "old",
            "cwd": from,
            "message": {"content": [
                {"type": "tool_use", "input": {
                    "file_path": format!("{from}/src/x.rs"),
                    "command": format!("cd {from} && ls {from}def"),
                }},
            ]},
        })
        .to_string();
        let out = rewrite_jsonl(
            &format!("{line}\n\nnot json\n"),
            from,
            "/srv/wt/new",
            "new-id",
        );
        let mut lines = out.lines();
        let v: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(v["sessionId"], "new-id");
        assert_eq!(v["cwd"], "/srv/wt/new");
        let input = &v["message"]["content"][0]["input"];
        assert_eq!(input["file_path"], "/srv/wt/new/src/x.rs");
        // A longer name that only starts like it is left alone.
        assert_eq!(input["command"], format!("cd /srv/wt/new && ls {from}def"));
        assert_eq!(lines.next(), Some("not json"));
        assert_eq!(lines.next(), None);
        // A line without a sessionId doesn't get one.
        let plain = rewrite_jsonl("{\"type\":\"summary\"}", from, "/x", "id");
        assert_eq!(plain, "{\"type\":\"summary\"}\n");
    }

    #[test]
    fn cut_images_are_dropped() {
        let big = "A".repeat(MAX_INLINE_BYTES + 10);
        let image = |data: &str| serde_json::json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": data}});
        let line = serde_json::json!({
            "type": "user",
            "message": {"content": [
                image(&big),
                image("small"),
                {"type": "tool_result", "content": [image(&big)]},
            ]},
        })
        .to_string();
        let shared = redact_jsonl(&line, &ctx());
        let out = rewrite_jsonl(&shared, "~/x", "/y", "id");
        let v: Value = serde_json::from_str(out.trim()).unwrap();
        let content = &v["message"]["content"];
        assert_eq!(
            content[0],
            serde_json::json!({"type": "text", "text": DROPPED_IMAGE})
        );
        assert_eq!(content[1]["source"]["data"], "small");
        assert_eq!(content[2]["content"][0]["text"], DROPPED_IMAGE);
    }

    #[test]
    fn installs_under_the_new_worktrees_project_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("projects");
        let worktree = Path::new("/srv/vibe/worktrees/p1/new-session");
        let id = "99999999-8888-7777-6666-555555555555";
        let bundle = shared_bundle();
        let main = install_for_resume(&bundle, &root, worktree, id).unwrap();
        let dir = root.join("-srv-vibe-worktrees-p1-new-session");
        assert_eq!(main, dir.join(format!("{id}.jsonl")));
        let text = fs::read_to_string(&main).unwrap();
        assert!(!text.contains("11111111-2222"), "{text}");
        assert!(!text.contains("~/vibed/app"), "{text}");
        for l in text.lines() {
            let v: Value = serde_json::from_str(l).unwrap();
            assert_eq!(v["sessionId"], id);
            assert_eq!(v["cwd"], "/srv/vibe/worktrees/p1/new-session");
        }
        // Still a conversation the chat view can show.
        let events = vibe_agent::chat::import_transcript(text.lines());
        assert!(format!("{events:?}").contains("Fix the parser please"));
        let sub = dir.join(id).join("subagents").join("agent-a1.jsonl");
        let sub = fs::read_to_string(sub).unwrap();
        assert!(
            sub.contains(id) && sub.contains("/srv/vibe/worktrees/p1/new-session"),
            "{sub}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&main), 0o600);
            assert_eq!(mode(&dir), 0o700);
        }
        // Rolled back without a trace.
        uninstall(&main);
        assert!(!dir.exists());
        assert!(root.exists());
    }

    #[test]
    fn seed_is_their_conversation_between_dividers() {
        use vibe_proto::ChatEvent;
        let bundle = shared_bundle();
        // 1_766_900_000 = 2025-12-28 05:33:20 UTC.
        assert_eq!(
            divider_text(&bundle.meta, false),
            "Conversation from @Alice's session, shared Dec 27, 2025 11:33 PM CST"
        );
        let anonymous = SharedTranscriptMeta {
            author: " ".into(),
            ..bundle.meta.clone()
        };
        assert!(
            divider_text(&anonymous, true).starts_with("Conversation from a teammate's session"),
        );
        assert!(divider_text(&anonymous, true).ends_with("(resumed: Claude carries on from here)"));

        let events = seed_events(&bundle, false);
        assert!(matches!(&events[0], ChatEvent::Divider { text } if text.contains("@Alice")));
        assert!(matches!(
            events.last(),
            Some(ChatEvent::Divider { text }) if text.contains("yours starts below")
        ));
        let middle = &events[1..events.len() - 1];
        assert_eq!(
            middle,
            vibe_agent::chat::import_transcript(bundle.transcript.lines()).as_slice()
        );
        assert!(format!("{middle:?}").contains("Fix the parser please"));
    }

    #[test]
    fn resolved_paths_keep_the_missing_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let real = fs::canonicalize(tmp.path()).unwrap();
        assert_eq!(
            resolved_path(&tmp.path().join("p").join("id")),
            real.join("p").join("id")
        );
        #[cfg(unix)]
        {
            let link = tmp.path().join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert_eq!(resolved_path(&link.join("new")), real.join("new"));
        }
    }

    #[test]
    fn picks_the_wanted_transcript_else_the_newest() {
        let m = |id: &str| SharedTranscriptMeta {
            session_id: id.into(),
            ..meta()
        };
        let list = [m("new"), m("old")];
        assert_eq!(pick_transcript(&list, None).unwrap().session_id, "new");
        assert_eq!(
            pick_transcript(&list, Some("old")).unwrap().session_id,
            "old"
        );
        assert_eq!(
            pick_transcript(&list, Some("gone")).unwrap().session_id,
            "new"
        );
        assert!(pick_transcript(&[], Some("old")).is_none());
    }
}
