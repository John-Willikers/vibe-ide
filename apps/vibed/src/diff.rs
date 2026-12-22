//! `GetDiff` / `ExpandDiff` / `ReadFileAt`: a session's changes as diff rows.
//!
//! The diff of a session is merge-base(session base, `HEAD`) → the working
//! tree, uncommitted and untracked files included, i.e. the same file set as
//! `SessionInfo.files` ([`vibe_git::GitBackend::changed_files`]). Old bytes
//! come from git (`file_at(merge_base, old_path)`), new bytes from disk.
//! Everything here is blocking (git, filesystem, [`vibe_diff`] CPU work) and
//! runs on tokio's blocking pool via the connection's request dispatch.
//!
//! ## Work and size limits for `GetDiff` with `path: None`
//! - At most [`MAX_DIFF_FILES`] files are diffed, and reading stops once
//!   [`MAX_TOTAL_BYTES`] of old + new content has been read; the remaining
//!   changed files are still listed, with `too_large: true` and no rows (the
//!   GUI can ask for them one at a time with `path: Some(..)`).
//! - After [`HIGHLIGHT_BUDGET`] of diffing, later files are diffed without
//!   syntax highlighting or word emphasis.
//! - Any one file over [`vibe_diff::TOO_LARGE_BYTES`] on either side is
//!   reported `too_large` without being read (git blob sizes are checked
//!   with `cat-file --batch-check` first).
//! - A file that can't be read (permissions, git error) is also reported
//!   `too_large`, so one bad file doesn't fail the whole diff.
//!
//! ## Response size
//! A frame may be at most [`vibe_proto::MAX_FRAME_LEN`] (16 MiB). Each reply
//! is estimated ([`estimate_file`]) and, if over [`MAX_REPLY_BYTES`],
//! degraded: first every highlight span is dropped, then the largest files
//! are turned into `too_large` until it fits. `ExpandDiff` drops spans,
//! then returns only as many rows as fit (the rest stays collapsed on the
//! client, which can expand again from the first row it didn't get).
//!
//! ## Expand cache
//! `ExpandDiff` needs the same old/new text the diff was computed from. The
//! decoded text of files diffed one at a time (`GetDiff` with a path, or a
//! previous expand) is cached ([`DiffCache`]) keyed by
//! session, path, merge-base oid and the working file's identity (size,
//! mtime, ctime, inode), so an expand is one `git merge-base` plus a stat
//! and a re-diff of cached text. Entries expire after [`CACHE_TTL`]; at most
//! [`CACHE_ENTRIES`] entries / [`CACHE_BYTES`] of text are kept.

use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vibe_diff::{DiffOptions, TOO_LARGE_BYTES, diff_text, file_diff, is_binary};
use vibe_proto::{
    ChangedFile, DiffMode, DiffRow, DiffSide, ErrorCode, FileDiff, FileStatus, ServerMsg, SplitRow,
};

use crate::files::{self, BINARY_SNIFF, MAX_READ_FILE};
use crate::server::State;

/// `GetDiff` with `path: None` diffs at most this many files.
pub const MAX_DIFF_FILES: usize = 200;
/// ... and stops reading content after this many bytes (old + new).
pub const MAX_TOTAL_BYTES: usize = 20 * 1024 * 1024;
/// Wall time after which the remaining files get no highlights/emphasis.
pub const HIGHLIGHT_BUDGET: Duration = Duration::from_secs(3);
/// Replies estimated above this are degraded (frame limit is 16 MiB).
pub const MAX_REPLY_BYTES: usize = 12 * 1024 * 1024;
/// Expand cache: entry lifetime, entry count and total text size.
pub const CACHE_TTL: Duration = Duration::from_secs(300);
pub const CACHE_ENTRIES: usize = 16;
pub const CACHE_BYTES: usize = 64 * 1024 * 1024;

/// A failed diff request, ready for `ServerMsg::Error`.
#[derive(Debug)]
pub struct DiffError {
    pub code: ErrorCode,
    pub message: String,
}

impl DiffError {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<vibe_core::CoreError> for DiffError {
    fn from(e: vibe_core::CoreError) -> Self {
        Self::new(crate::server::error_code(&e), e.to_string())
    }
}

impl From<files::FileError> for DiffError {
    fn from(e: files::FileError) -> Self {
        Self::new(e.code, e.message)
    }
}

type Result<T> = std::result::Result<T, DiffError>;

/// Diff options shared by `GetDiff` and `ExpandDiff`: they must agree on
/// `context` / `full`, or collapsed ranges wouldn't line up.
fn options(path: &str, fancy: bool) -> DiffOptions {
    DiffOptions {
        highlight: fancy,
        word_diff: fancy,
        ..DiffOptions::for_path(path)
    }
}

/// Reject absolute paths and anything but plain components (`..`, `.`).
pub fn check_rel(path: &str) -> Result<()> {
    // Split by hand: `Path::components` silently drops inner `.`s.
    let ok = !path.is_empty()
        && !path.contains('\0')
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..");
    if ok {
        Ok(())
    } else {
        Err(DiffError::new(
            ErrorCode::InvalidRequest,
            format!("invalid path: {path:?}"),
        ))
    }
}

/// Identity of a working-tree file for the cache (all zero when missing).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct FileStamp {
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    ino: u64,
}

fn stamp(path: &Path) -> FileStamp {
    match fs::symlink_metadata(path) {
        #[cfg(unix)]
        Ok(m) => {
            use std::os::unix::fs::MetadataExt;
            FileStamp {
                len: m.len(),
                mtime: (m.mtime(), m.mtime_nsec()),
                ctime: (m.ctime(), m.ctime_nsec()),
                ino: m.ino(),
            }
        }
        // Portable metadata: length, mtime and creation time (no inode).
        #[cfg(not(unix))]
        Ok(m) => {
            let secs = |t: std::io::Result<std::time::SystemTime>| {
                t.ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or((0, 0), |d| {
                        (d.as_secs() as i64, i64::from(d.subsec_nanos()))
                    })
            };
            FileStamp {
                len: m.len(),
                mtime: secs(m.modified()),
                ctime: secs(m.created()),
                ino: 0,
            }
        }
        Err(_) => FileStamp::default(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheKey {
    session: String,
    path: String,
    base: String,
    stamp: FileStamp,
}

struct CacheEntry {
    key: CacheKey,
    old: Arc<str>,
    new: Arc<str>,
    at: Instant,
}

/// Recently diffed old/new text, for cheap `ExpandDiff`. LRU, newest last.
#[derive(Default)]
pub struct DiffCache {
    entries: Mutex<Vec<CacheEntry>>,
}

impl DiffCache {
    fn get(&self, key: &CacheKey) -> Option<(Arc<str>, Arc<str>)> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|e| e.at.elapsed() < CACHE_TTL);
        let i = entries.iter().position(|e| &e.key == key)?;
        let mut e = entries.remove(i);
        e.at = Instant::now();
        let hit = (Arc::clone(&e.old), Arc::clone(&e.new));
        entries.push(e);
        Some(hit)
    }

    fn put(&self, key: CacheKey, old: Arc<str>, new: Arc<str>) {
        let size = old.len() + new.len();
        if size > CACHE_BYTES {
            return;
        }
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|e| e.key != key && e.at.elapsed() < CACHE_TTL);
        entries.push(CacheEntry {
            key,
            old,
            new,
            at: Instant::now(),
        });
        let mut total: usize = entries.iter().map(|e| e.old.len() + e.new.len()).sum();
        while entries.len() > CACHE_ENTRIES || total > CACHE_BYTES {
            let e = entries.remove(0);
            total -= e.old.len() + e.new.len();
        }
    }
}

/// What was read for one changed file.
enum Content {
    /// `stamp` is the working file's identity taken *before* reading it, so
    /// a concurrent edit can only make the cache entry miss, never lie.
    Bytes {
        old: Vec<u8>,
        new: Vec<u8>,
        stamp: FileStamp,
    },
    TooLarge,
}

fn old_path_of(f: &ChangedFile) -> &str {
    match &f.status {
        FileStatus::Renamed { from } => from,
        _ => &f.path,
    }
}

/// A symlink target's bytes as git stores them: raw on unix, UTF-8 with
/// `/` separators on Windows.
fn link_bytes(target: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        target.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        target.to_string_lossy().replace('\\', "/").into_bytes()
    }
}

/// Working-tree bytes of a changed file the way git sees it: a symlink is
/// its target path, a missing file (or a directory, e.g. a submodule) is
/// empty. Never follows a symlink. `Ok(None)` if over `limit`.
fn read_working(worktree: &Path, rel: &str, limit: usize) -> io::Result<Option<Vec<u8>>> {
    let path = worktree.join(rel);
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Some(Vec::new())),
        Err(e) => return Err(e),
    };
    if meta.file_type().is_symlink() {
        return Ok(Some(link_bytes(&fs::read_link(&path)?)));
    }
    if !meta.is_file() {
        return Ok(Some(Vec::new()));
    }
    if meta.len() > limit as u64 {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    fs::File::open(&path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok((bytes.len() <= limit).then_some(bytes))
}

/// Old (merge-base) and new (working tree) content of one changed file.
fn read_pair(
    state: &State,
    sid: &str,
    worktree: &Path,
    base: &str,
    f: &ChangedFile,
) -> Result<Content> {
    let stamp = stamp(&worktree.join(&f.path));
    let new = if f.status == FileStatus::Deleted {
        Vec::new()
    } else {
        match read_working(worktree, &f.path, TOO_LARGE_BYTES)
            .map_err(|e| DiffError::new(ErrorCode::Io, format!("{}: {e}", f.path)))?
        {
            Some(b) => b,
            None => return Ok(Content::TooLarge),
        }
    };
    let old = match f.status {
        FileStatus::Added | FileStatus::Untracked => Vec::new(),
        _ => match state
            .sessions
            .file_at(sid, base, old_path_of(f), TOO_LARGE_BYTES as u64)?
        {
            Some(b) if b.too_large => return Ok(Content::TooLarge),
            Some(b) => b.bytes,
            None => Vec::new(),
        },
    };
    Ok(Content::Bytes { old, new, stamp })
}

fn too_large(f: &ChangedFile) -> FileDiff {
    FileDiff {
        path: f.path.clone(),
        old_path: matches!(f.status, FileStatus::Renamed { .. }).then(|| old_path_of(f).to_owned()),
        status: f.status.clone(),
        rows: Vec::new(),
        binary: false,
        split: Vec::new(),
        too_large: true,
        old_no_newline_at_eof: false,
        new_no_newline_at_eof: false,
    }
}

/// Diff one file; with `cache`, remember its text for `ExpandDiff`.
fn diff_one(
    cache: Option<&State>,
    sid: &str,
    base: &str,
    f: &ChangedFile,
    (old, new, stamp): (&[u8], &[u8], FileStamp),
    mode: DiffMode,
    fancy: bool,
) -> FileDiff {
    let old_path = matches!(f.status, FileStatus::Renamed { .. }).then(|| old_path_of(f));
    let fd = file_diff(
        &f.path,
        old_path,
        f.status.clone(),
        old,
        new,
        mode,
        &options(&f.path, fancy),
    );
    if let Some(state) = cache
        && !fd.binary
        && !fd.too_large
    {
        let key = CacheKey {
            session: sid.to_owned(),
            path: f.path.clone(),
            base: base.to_owned(),
            stamp,
        };
        state.diff_cache.put(
            key,
            String::from_utf8_lossy(old).into(),
            String::from_utf8_lossy(new).into(),
        );
    }
    fd
}

fn find_changed(state: &State, sid: &str, path: &str) -> Result<ChangedFile> {
    state
        .sessions
        .changed_files(sid)?
        .into_iter()
        .find(|f| f.path == path)
        .ok_or_else(|| DiffError::new(ErrorCode::NotFound, format!("{path}: file has no changes")))
}

/// `GetDiff`.
///
/// Known race (accepted): `diff_base` and `changed_files` each compute
/// their own merge-base. If HEAD moves between the two calls (an agent
/// commits or resets), the old-side content can come from a different
/// merge-base than the one the file list was computed against, so a
/// file's rows or status may briefly disagree. It is self-correcting: the
/// HEAD/ref change is a watcher event, which re-reads the files and
/// publishes `SessionUpdated`, and the GUI refetches the diff on that.
pub fn get_diff(state: &State, sid: &str, path: Option<&str>, mode: DiffMode) -> Result<ServerMsg> {
    if let Some(p) = path {
        check_rel(p)?;
    }
    let info = state.sessions.get(sid)?;
    let worktree = Path::new(&info.worktree_path);
    let base = state.sessions.diff_base(sid)?;
    let changed = match path {
        Some(p) => vec![find_changed(state, sid, p)?],
        None => state.sessions.changed_files(sid)?,
    };

    // Only a single-file diff warms the expand cache: a whole-session diff
    // would just churn it (and copy every file); an expand there
    // recomputes on demand.
    let warm = path.is_some();
    diff_changed(state, sid, worktree, &base, &changed, mode, warm)
}

/// Most paths one `GetDiffFiles` may ask for.
pub const MAX_DIFF_FILES_PATHS: usize = 20;

/// `GetDiffFiles`: like `GetDiff` for several paths, without warming the
/// expand cache; paths without changes (reverted) are left out.
pub fn get_diff_files(
    state: &State,
    sid: &str,
    paths: &[String],
    mode: DiffMode,
) -> Result<ServerMsg> {
    if paths.len() > MAX_DIFF_FILES_PATHS {
        return Err(DiffError::new(
            ErrorCode::InvalidRequest,
            format!(
                "at most {MAX_DIFF_FILES_PATHS} paths per GetDiffFiles (got {}); use GetDiff",
                paths.len()
            ),
        ));
    }
    for p in paths {
        check_rel(p)?;
    }
    let info = state.sessions.get(sid)?;
    let worktree = Path::new(&info.worktree_path);
    let base = state.sessions.diff_base(sid)?;
    let wanted: std::collections::HashSet<&str> = paths.iter().map(String::as_str).collect();
    let changed: Vec<ChangedFile> = state
        .sessions
        .changed_files(sid)?
        .into_iter()
        .filter(|f| wanted.contains(f.path.as_str()))
        .collect();
    diff_changed(state, sid, worktree, &base, &changed, mode, false)
}

/// Diff `changed` into a `DiffResult`, within the whole-session work and
/// size limits; `warm`: remember the text for `ExpandDiff`.
fn diff_changed(
    state: &State,
    sid: &str,
    worktree: &Path,
    base: &str,
    changed: &[ChangedFile],
    mode: DiffMode,
    warm: bool,
) -> Result<ServerMsg> {
    let started = Instant::now();
    let mut read_bytes = 0usize;
    let mut files = Vec::with_capacity(changed.len());
    for (i, f) in changed.iter().enumerate() {
        if !warm && (i >= MAX_DIFF_FILES || read_bytes > MAX_TOTAL_BYTES) {
            files.push(too_large(f));
            continue;
        }
        match read_pair(state, sid, worktree, base, f) {
            // An unreadable file (permissions, vanished blob, git error)
            // is reported like a too-large one rather than failing the
            // whole diff; the protocol has no per-file error field.
            Err(_) | Ok(Content::TooLarge) => files.push(too_large(f)),
            Ok(Content::Bytes { old, new, stamp }) => {
                read_bytes += old.len() + new.len();
                let fancy = started.elapsed() < HIGHLIGHT_BUDGET;
                let cache = warm.then_some(state);
                files.push(diff_one(
                    cache,
                    sid,
                    base,
                    f,
                    (&old, &new, stamp),
                    mode,
                    fancy,
                ));
            }
        }
    }
    fit_files(&mut files, MAX_REPLY_BYTES);
    Ok(ServerMsg::DiffResult(vibe_proto::DiffResult {
        session_id: sid.to_owned(),
        files,
    }))
}

/// `ExpandDiff`.
pub fn expand_diff(
    state: &State,
    sid: &str,
    path: &str,
    (old_start, new_start, count): (u32, u32, u32),
    mode: DiffMode,
) -> Result<ServerMsg> {
    check_rel(path)?;
    let info = state.sessions.get(sid)?;
    let worktree = Path::new(&info.worktree_path);
    let base = state.sessions.diff_base(sid)?;
    let key = CacheKey {
        session: sid.to_owned(),
        path: path.to_owned(),
        base: base.clone(),
        stamp: stamp(&worktree.join(path)),
    };
    let (old, new) = match state.diff_cache.get(&key) {
        Some(hit) => hit,
        None => {
            let f = find_changed(state, sid, path)?;
            let (old, new, stamp) = match read_pair(state, sid, worktree, &base, &f)? {
                Content::Bytes { old, new, stamp } if !is_binary(&old) && !is_binary(&new) => {
                    (old, new, stamp)
                }
                _ => {
                    return Err(DiffError::new(
                        ErrorCode::InvalidRequest,
                        format!("{path}: binary or too large, nothing to expand"),
                    ));
                }
            };
            let old: Arc<str> = String::from_utf8_lossy(&old).into();
            let new: Arc<str> = String::from_utf8_lossy(&new).into();
            let key = CacheKey { stamp, ..key };
            state
                .diff_cache
                .put(key, Arc::clone(&old), Arc::clone(&new));
            (old, new)
        }
    };
    let td = diff_text(&old, &new, &options(path, true));
    let (mut rows, mut split) = (Vec::new(), Vec::new());
    match mode {
        DiffMode::Unified => rows = td.expand_unified(old_start, new_start, count),
        DiffMode::SideBySide => split = td.expand_split(old_start, new_start, count),
    }
    fit_rows(&mut rows, &mut split, MAX_REPLY_BYTES);
    Ok(ServerMsg::DiffRows {
        session_id: sid.to_owned(),
        path: path.to_owned(),
        rows,
        split,
    })
}

/// `ReadFileAt`.
pub fn read_file_at(state: &State, sid: &str, path: &str, side: DiffSide) -> Result<ServerMsg> {
    check_rel(path)?;
    let bytes = match side {
        DiffSide::Working => {
            let info = state.sessions.get(sid)?;
            files::read_file(Path::new(&info.worktree_path), path)?.0
        }
        DiffSide::Base => {
            let base = state.sessions.diff_base(sid)?;
            let blob = state
                .sessions
                .file_at(sid, &base, path, MAX_READ_FILE)?
                .ok_or_else(|| {
                    DiffError::new(ErrorCode::NotFound, format!("{path}: not in the diff base"))
                })?;
            if blob.too_large {
                return Err(DiffError::new(
                    ErrorCode::InvalidRequest,
                    format!("{path} is larger than {MAX_READ_FILE} bytes"),
                ));
            }
            blob.bytes
        }
    };
    let is_binary = bytes[..bytes.len().min(BINARY_SNIFF)].contains(&0);
    Ok(ServerMsg::FileContent {
        path: path.to_owned(),
        bytes,
        is_binary,
    })
}

// ------------------------------------------------------------- size budget

/// Rough postcard size of a row (text + spans + tags/varints).
pub fn estimate_row(r: &DiffRow) -> usize {
    16 + r.text.len() + r.highlights.len() * 8
}

fn estimate_split(r: &SplitRow) -> usize {
    match r {
        SplitRow::Full(r) => 1 + estimate_row(r),
        SplitRow::Pair { left, right } => {
            2 + left.as_ref().map_or(0, estimate_row) + right.as_ref().map_or(0, estimate_row)
        }
    }
}

/// Rough postcard size of a [`FileDiff`].
pub fn estimate_file(f: &FileDiff) -> usize {
    32 + f.path.len()
        + f.old_path.as_ref().map_or(0, String::len)
        + f.rows.iter().map(estimate_row).sum::<usize>()
        + f.split.iter().map(estimate_split).sum::<usize>()
}

fn strip_row(r: &mut DiffRow) {
    r.highlights = Vec::new();
}

fn strip_split(r: &mut SplitRow) {
    match r {
        SplitRow::Full(r) => strip_row(r),
        SplitRow::Pair { left, right } => {
            left.iter_mut().chain(right.iter_mut()).for_each(strip_row);
        }
    }
}

/// Degrade `files` until their estimated size is at most `budget`: drop
/// all highlight spans, then mark the largest files `too_large`.
pub fn fit_files(files: &mut [FileDiff], budget: usize) {
    let total = |files: &[FileDiff]| files.iter().map(estimate_file).sum::<usize>();
    if total(files) <= budget {
        return;
    }
    for f in files.iter_mut() {
        f.rows.iter_mut().for_each(strip_row);
        f.split.iter_mut().for_each(strip_split);
    }
    let mut size = total(files);
    while size > budget {
        let Some(big) = files
            .iter_mut()
            .filter(|f| !f.rows.is_empty() || !f.split.is_empty())
            .max_by_key(|f| estimate_file(f))
        else {
            break;
        };
        let before = estimate_file(big);
        big.rows = Vec::new();
        big.split = Vec::new();
        big.too_large = true;
        size = size - before + estimate_file(big);
    }
}

/// Degrade expanded rows to fit `budget`: drop spans, then truncate.
pub fn fit_rows(rows: &mut Vec<DiffRow>, split: &mut Vec<SplitRow>, budget: usize) {
    let total = |rows: &[DiffRow], split: &[SplitRow]| {
        rows.iter().map(estimate_row).sum::<usize>()
            + split.iter().map(estimate_split).sum::<usize>()
    };
    if total(rows, split) <= budget {
        return;
    }
    rows.iter_mut().for_each(strip_row);
    split.iter_mut().for_each(strip_split);
    let mut size = 0;
    rows.retain(|r| {
        size += estimate_row(r);
        size <= budget
    });
    let mut size = 0;
    split.retain(|r| {
        size += estimate_split(r);
        size <= budget
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_proto::{RowKind, Span};

    fn row(text: &str, spans: usize) -> DiffRow {
        DiffRow {
            kind: RowKind::Context,
            old_line: Some(1),
            new_line: Some(1),
            text: text.into(),
            highlights: vec![
                Span {
                    start: 0,
                    end: 1,
                    style: 1,
                    emphasis: false
                };
                spans
            ],
        }
    }

    fn file(path: &str, rows: Vec<DiffRow>) -> FileDiff {
        FileDiff {
            path: path.into(),
            old_path: None,
            status: FileStatus::Modified,
            rows,
            binary: false,
            split: vec![],
            too_large: false,
            old_no_newline_at_eof: false,
            new_no_newline_at_eof: false,
        }
    }

    #[test]
    fn check_rel_rejects_escapes() {
        for ok in ["a", "a/b.rs", "dir/sub/x"] {
            assert!(check_rel(ok).is_ok(), "{ok}");
        }
        for bad in ["", "/etc/passwd", "../x", "a/../../x", "a/./b", ".", "a\0b"] {
            assert_eq!(
                check_rel(bad).unwrap_err().code,
                ErrorCode::InvalidRequest,
                "{bad}"
            );
        }
    }

    #[test]
    fn estimate_tracks_postcard_size() {
        let f = file("src/a.rs", (0..100).map(|_| row("let x = 1;", 3)).collect());
        let real = postcard::to_stdvec(&f).unwrap().len();
        let est = estimate_file(&f);
        assert!(est >= real, "estimate {est} must not undercount {real}");
        assert!(est < real * 3, "estimate {est} too pessimistic vs {real}");
    }

    #[test]
    fn fit_files_strips_spans_then_drops_largest() {
        let mut files = vec![
            file("small", vec![row("x", 50)]),
            file("big", (0..1000).map(|_| row("0123456789", 2)).collect()),
        ];
        // Fits once spans are gone: no file is dropped.
        let spanless: usize = 32 * 2 + 10 + (16 + 1) + 1000 * (16 + 10);
        fit_files(&mut files, spanless + 10);
        assert!(files.iter().all(|f| !f.too_large));
        assert!(
            files
                .iter()
                .all(|f| f.rows.iter().all(|r| r.highlights.is_empty()))
        );
        // Tighter: the big one goes.
        fit_files(&mut files, 500);
        assert!(files[1].too_large && files[1].rows.is_empty());
        assert!(!files[0].too_large && !files[0].rows.is_empty());
    }

    #[test]
    fn fit_rows_truncates() {
        let mut rows: Vec<_> = (0..100).map(|_| row("abcd", 4)).collect();
        let mut split = vec![];
        fit_rows(&mut rows, &mut split, 10 * (16 + 4));
        assert_eq!(rows.len(), 10);
        assert!(rows.iter().all(|r| r.highlights.is_empty()));
    }

    #[test]
    fn cache_is_lru_and_keyed() {
        let c = DiffCache::default();
        let key = |i: usize| CacheKey {
            session: "s".into(),
            path: format!("f{i}"),
            base: "b".into(),
            stamp: FileStamp::default(),
        };
        for i in 0..CACHE_ENTRIES + 1 {
            c.put(key(i), "o".into(), "n".into());
        }
        assert!(c.get(&key(0)).is_none(), "oldest evicted");
        assert!(c.get(&key(1)).is_some());
        let mut other = key(1);
        other.base = "c".into();
        assert!(c.get(&other).is_none(), "different base misses");
    }
}
