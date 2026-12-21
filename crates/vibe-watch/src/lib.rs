//! Debounced file watching for session worktrees.
//!
//! [`Watcher`] wraps `notify-debouncer-full`. Each watched *root* (a
//! session worktree) is registered under a caller-chosen id; debounced
//! changes come out of the [`Receiver`] as one [`WatchEvent`] per root per
//! batch.
//!
//! ## What counts as a change
//! - Anything in the worktree, except paths with a component named in
//!   [`WatchOptions::ignore_dirs`] (default `.git`, `target`,
//!   `node_modules`): build output and dependency trees would otherwise
//!   flood the daemon with events that can't change the git status.
//! - Git state that moves the diff without touching the working tree: the
//!   worktree's own `HEAD` and `index`, and the repository's refs
//!   (`refs/**`, `packed-refs`, which also catch the base branch moving).
//!   A linked worktree has a `.git` *file* (`gitdir: <repo>/.git/worktrees/<name>`);
//!   its gitdir and the common dir (from `<gitdir>/commondir`) are found
//!   from it. A plain checkout's `.git` directory works too.
//!
//! ## Watch budget (Linux)
//! inotify watches are per directory and limited per user, so on Linux
//! the tree is walked by hand: every directory except ignored ones (and
//! symlinks) gets a non-recursive watch, new directories are added as
//! their creation is seen, and at most [`WatchOptions::max_dirs`]
//! directories are watched per root (beyond that, changes deeper in the
//! tree are not seen; callers should keep a slow periodic refresh as a
//! safety net). Elsewhere (macOS FSEvents) the worktree is watched
//! recursively and only events are filtered.
//!
//! Several roots may share directories (sessions of one repository share
//! its refs); those watches are reference-counted.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use notify_debouncer_full::notify::{self, EventKind, RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{DebounceEventResult, Debouncer, RecommendedCache, new_debouncer};

/// A debounced batch of changes under one root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchEvent {
    /// The id passed to [`Watcher::watch`].
    pub root_id: String,
    /// Changed paths (absolute, canonical root prefix), deduplicated.
    /// Empty when events were lost (queue overflow, watcher error) and
    /// anything under the root may have changed.
    pub paths: Vec<PathBuf>,
}

/// Errors from [`Watcher`].
#[derive(Debug, thiserror::Error)]
pub enum WatchError {
    #[error("watching {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("watcher: {0}")]
    Notify(#[from] notify::Error),
    /// The total watch budget ([`WatchOptions::max_total`]) is used up.
    #[error("watch budget exhausted")]
    Budget,
}

/// How much of a root [`Watcher::watch`] covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Watched {
    /// Some directories aren't watched: the per-root
    /// ([`WatchOptions::max_dirs`]) or total ([`WatchOptions::max_total`])
    /// budget ran out. Changes there go unnoticed until the caller's
    /// periodic refresh.
    pub truncated: bool,
}

/// Tuning for [`Watcher`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchOptions {
    /// Directory names never watched or reported, wherever they appear in
    /// a worktree.
    pub ignore_dirs: Vec<String>,
    /// Linux: most directories watched per root.
    pub max_dirs: usize,
    /// Most watched paths in total, across roots (shared paths count once).
    /// `None`: [`default_total_budget`].
    pub max_total: Option<usize>,
}

/// Half the per-user inotify limit (`/proc/sys/fs/inotify/max_user_watches`,
/// 8192 if unreadable), leaving the rest for the user's other programs.
/// Unlimited where watches aren't per directory.
pub fn default_total_budget() -> usize {
    if !MANUAL_RECURSION {
        return usize::MAX;
    }
    let limit = fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(8192);
    (limit / 2).max(1)
}

impl Default for WatchOptions {
    fn default() -> Self {
        Self {
            ignore_dirs: [".git", "target", "node_modules"]
                .map(String::from)
                .to_vec(),
            max_dirs: 10_000,
            max_total: None,
        }
    }
}

/// Whether directories are watched one by one (inotify) or recursively.
const MANUAL_RECURSION: bool = cfg!(any(target_os = "linux", target_os = "android"));

struct Root {
    worktree: PathBuf,
    /// The worktree's private git dir (`HEAD`, `index`).
    gitdir: Option<PathBuf>,
    /// The repository's common git dir (`refs/`, `packed-refs`).
    common: Option<PathBuf>,
    /// Every path this root holds a watch on.
    watched: HashSet<PathBuf>,
    /// Distinguishes this registration from a later one with the same id.
    epoch: u64,
}

impl Root {
    fn refs(&self) -> Option<PathBuf> {
        self.common.as_ref().map(|c| c.join("refs"))
    }

    /// Is `path` a change this root cares about?
    fn relevant(&self, path: &Path, ignore: &[String]) -> bool {
        if let Some(g) = &self.gitdir
            && path.parent() == Some(g.as_path())
            && matches!(
                path.file_name().and_then(|n| n.to_str()),
                Some("HEAD" | "index")
            )
        {
            return true;
        }
        if let Some(c) = &self.common
            && (path.starts_with(c.join("refs")) || path == c.join("packed-refs"))
        {
            return true;
        }
        match path.strip_prefix(&self.worktree) {
            Ok(rel) => !rel
                .components()
                .any(|c| ignore.iter().any(|i| c.as_os_str() == i.as_str())),
            Err(_) => false,
        }
    }

    /// Trees whose new subdirectories need watches of their own, with
    /// whether the ignore list applies.
    fn trees(&self) -> Vec<(PathBuf, bool)> {
        let mut t = vec![(self.worktree.clone(), true)];
        if let Some(r) = self.refs() {
            t.push((r, false));
        }
        t
    }
}

struct Inner {
    debouncer: Mutex<Option<Debouncer<RecommendedWatcher, RecommendedCache>>>,
    state: Mutex<State>,
    opts: WatchOptions,
    /// Resolved [`WatchOptions::max_total`].
    budget: usize,
}

#[derive(Default)]
struct State {
    roots: HashMap<String, Root>,
    /// Watched path -> number of roots holding it.
    refcount: HashMap<PathBuf, usize>,
    next_epoch: u64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A debounced, filtered watcher over any number of roots. Dropping it
/// stops watching and closes the event [`Receiver`].
pub struct Watcher {
    inner: Arc<Inner>,
}

impl Watcher {
    /// Start a watcher with default [`WatchOptions`]. Events arrive
    /// `debounce` after a path's last change.
    pub fn new(debounce: Duration) -> Result<(Watcher, Receiver<WatchEvent>), WatchError> {
        Self::with_options(debounce, WatchOptions::default())
    }

    pub fn with_options(
        debounce: Duration,
        opts: WatchOptions,
    ) -> Result<(Watcher, Receiver<WatchEvent>), WatchError> {
        let (raw_tx, raw_rx) = mpsc::channel::<DebounceEventResult>();
        let (tx, rx) = mpsc::channel();
        let debouncer = new_debouncer(debounce, None, raw_tx)?;
        let budget = opts.max_total.unwrap_or_else(default_total_budget);
        let inner = Arc::new(Inner {
            debouncer: Mutex::new(Some(debouncer)),
            state: Mutex::new(State::default()),
            opts,
            budget,
        });
        let weak = Arc::downgrade(&inner);
        std::thread::Builder::new()
            .name("vibe-watch".into())
            .spawn(move || {
                // Ends when the debouncer (and with it `raw_tx`) is dropped.
                while let Ok(batch) = raw_rx.recv() {
                    let Some(inner) = weak.upgrade() else { break };
                    let ok = match batch {
                        Ok(events) => dispatch(&inner, events, &tx),
                        // Lost events (e.g. a watch error): tell every root.
                        Err(_) => notify_all(&inner, &tx),
                    };
                    if !ok {
                        break;
                    }
                }
            })
            .map_err(|e| WatchError::Io {
                path: PathBuf::new(),
                source: e,
            })?;
        Ok((Watcher { inner }, rx))
    }

    /// Watch the worktree `path` (and its git state) as `root_id`,
    /// replacing an earlier root with that id. Blocking: walks the tree.
    /// Git state is watched first (it's small and moves the diff the most),
    /// then as much of the worktree as the budgets allow; see
    /// [`Watched::truncated`]. Errors only if the worktree itself can't be
    /// watched.
    pub fn watch(&self, root_id: &str, path: &Path) -> Result<Watched, WatchError> {
        let worktree = path.canonicalize().map_err(|source| WatchError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        self.unwatch(root_id);
        let (gitdir, common) = git_dirs(&worktree);
        let inner = &self.inner;
        let mut watched = HashSet::new();
        let mut truncated = false;
        // Git state is best effort: a missing refs dir must not fail the root.
        for dir in gitdir.iter().chain(common.iter()) {
            if let Err(WatchError::Budget) =
                add_watch(inner, &mut watched, dir, RecursiveMode::NonRecursive)
            {
                truncated = true;
            }
        }
        if let Some(c) = &common {
            let refs = c.join("refs");
            match if MANUAL_RECURSION {
                add_tree(inner, &mut watched, &refs, false)
            } else {
                add_watch(inner, &mut watched, &refs, RecursiveMode::Recursive).map(|()| false)
            } {
                Ok(t) => truncated |= t,
                Err(WatchError::Budget) => truncated = true,
                Err(_) => {}
            }
        }
        let top = if MANUAL_RECURSION {
            add_tree(inner, &mut watched, &worktree, true)
        } else {
            add_watch(inner, &mut watched, &worktree, RecursiveMode::Recursive).map(|()| false)
        };
        match top {
            Ok(t) => truncated |= t,
            Err(WatchError::Budget) => truncated = true,
            Err(e) => {
                for p in watched {
                    release(inner, &p);
                }
                return Err(e);
            }
        }
        let mut st = lock(&inner.state);
        st.next_epoch += 1;
        let root = Root {
            worktree,
            gitdir,
            common,
            watched,
            epoch: st.next_epoch,
        };
        if let Some(old) = st.roots.insert(root_id.to_owned(), root) {
            // A concurrent `watch` of the same id won the race; drop its watches.
            drop(st);
            for p in old.watched {
                release(inner, &p);
            }
        }
        Ok(Watched { truncated })
    }

    /// Stop watching `root_id` (no-op if unknown).
    pub fn unwatch(&self, root_id: &str) {
        let Some(root) = lock(&self.inner.state).roots.remove(root_id) else {
            return;
        };
        for p in root.watched {
            release(&self.inner, &p);
        }
    }

    /// Ids currently watched.
    pub fn roots(&self) -> Vec<String> {
        lock(&self.inner.state).roots.keys().cloned().collect()
    }

    /// Number of distinct paths with a watch (for tests and diagnostics).
    pub fn watch_count(&self) -> usize {
        lock(&self.inner.state).refcount.len()
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        // Stops the debouncer thread, which drops the raw sender and ends
        // the dispatch thread, which drops the event sender.
        if let Some(d) = lock(&self.inner.debouncer).take() {
            d.stop_nonblocking();
        }
    }
}

/// Take a watch on `path` for the root holding `watched` (refcounted
/// across roots).
fn add_watch(
    inner: &Inner,
    watched: &mut HashSet<PathBuf>,
    path: &Path,
    mode: RecursiveMode,
) -> Result<(), WatchError> {
    if watched.contains(path) {
        // Re-arm: the directory may have been deleted and re-created, which
        // drops an inotify watch. Watching an already watched path is a no-op.
        if let Some(d) = lock(&inner.debouncer).as_mut() {
            let _ = d.watch(path, mode);
        }
        return Ok(());
    }
    {
        let st = lock(&inner.state);
        // A path another root already watches costs nothing extra.
        if !st.refcount.contains_key(path) && st.refcount.len() >= inner.budget {
            return Err(WatchError::Budget);
        }
    }
    if let Some(d) = lock(&inner.debouncer).as_mut() {
        d.watch(path, mode)?;
    }
    watched.insert(path.to_path_buf());
    *lock(&inner.state)
        .refcount
        .entry(path.to_path_buf())
        .or_default() += 1;
    Ok(())
}

/// Drop one reference to `path`'s watch; unwatch it when it was the last.
fn release(inner: &Inner, path: &Path) {
    let last = {
        let mut st = lock(&inner.state);
        match st.refcount.get_mut(path) {
            Some(n) if *n > 1 => {
                *n -= 1;
                false
            }
            Some(_) => {
                st.refcount.remove(path);
                true
            }
            None => false,
        }
    };
    if last && let Some(d) = lock(&inner.debouncer).as_mut() {
        // Fails if the directory is already gone; nothing to undo then.
        let _ = d.unwatch(path);
    }
}

/// Non-recursive watches on `dir` and every subdirectory (no ignored
/// names when `filter`), up to the per-root and total budgets. Symlinks
/// are never followed: every directory is checked with `symlink_metadata`
/// before it is watched or read. `Ok(true)` if a budget ran out.
fn add_tree(
    inner: &Inner,
    watched: &mut HashSet<PathBuf>,
    dir: &Path,
    filter: bool,
) -> Result<bool, WatchError> {
    let mut stack = vec![dir.to_path_buf()];
    let mut first = true;
    while let Some(d) = stack.pop() {
        if watched.len() >= inner.opts.max_dirs {
            return Ok(true);
        }
        let is_real_dir = fs::symlink_metadata(&d).is_ok_and(|m| m.is_dir());
        let added = if is_real_dir {
            add_watch(inner, watched, &d, RecursiveMode::NonRecursive)
        } else {
            Err(WatchError::Io {
                path: d.clone(),
                source: io::Error::new(io::ErrorKind::InvalidInput, "not a directory"),
            })
        };
        match added {
            Ok(()) => {}
            Err(WatchError::Budget) => return Ok(true),
            // The top directory must be watchable; a subdirectory may vanish meanwhile.
            Err(e) if first => return Err(e),
            Err(_) => continue,
        }
        first = false;
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if !ft.is_dir() {
                continue; // also skips symlinks: file_type doesn't follow them
            }
            if filter && is_ignored(&e.file_name(), &inner.opts.ignore_dirs) {
                continue;
            }
            stack.push(e.path());
        }
    }
    Ok(false)
}

fn is_ignored(name: &std::ffi::OsStr, ignore: &[String]) -> bool {
    ignore.iter().any(|i| name == i.as_str())
}

/// The worktree's gitdir and the repository's common dir, if found.
///
/// A `.git` directory is both. A `.git` file (linked worktree) is only
/// trusted if it points at `<common>/worktrees/<name>` whose `commondir`
/// leads back to `<common>` and whose `gitdir` back-link names this
/// worktree's `.git`, so a stray or forged `.git` file can't make us watch
/// some other directory.
fn git_dirs(worktree: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
    let dot_git = worktree.join(".git");
    match fs::symlink_metadata(&dot_git) {
        Ok(m) if m.is_dir() => match dot_git.canonicalize() {
            Ok(g) => (Some(g.clone()), Some(g)),
            Err(_) => (None, None),
        },
        Ok(m) if m.is_file() => linked_git_dirs(worktree, &dot_git).unzip(),
        _ => (None, None),
    }
}

fn linked_git_dirs(worktree: &Path, dot_git: &Path) -> Option<(PathBuf, PathBuf)> {
    let text = fs::read_to_string(dot_git).ok()?;
    let p = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    // `join` keeps an absolute `p` as is.
    let gitdir = worktree.join(p).canonicalize().ok()?;
    let worktrees = gitdir.parent()?;
    if worktrees.file_name()? != "worktrees" {
        return None;
    }
    let common = worktrees.parent()?.to_path_buf();
    let stated = fs::read_to_string(gitdir.join("commondir")).ok()?;
    if gitdir.join(stated.trim()).canonicalize().ok()? != common {
        return None;
    }
    let back = fs::read_to_string(gitdir.join("gitdir")).ok()?;
    let back = Path::new(back.trim()).canonicalize().ok()?;
    (back == dot_git.canonicalize().ok()?).then_some((gitdir, common))
}

/// An empty [`WatchEvent`] for every root: "something may have changed".
fn notify_all(inner: &Inner, tx: &Sender<WatchEvent>) -> bool {
    let ids: Vec<String> = lock(&inner.state).roots.keys().cloned().collect();
    ids.into_iter().all(|root_id| {
        tx.send(WatchEvent {
            root_id,
            paths: Vec::new(),
        })
        .is_ok()
    })
}

fn creates_dir(kind: &EventKind) -> bool {
    use notify::event::{CreateKind, ModifyKind, RenameMode};
    matches!(
        kind,
        EventKind::Create(CreateKind::Folder | CreateKind::Any)
            | EventKind::Modify(ModifyKind::Name(
                RenameMode::To | RenameMode::Both | RenameMode::Any
            ))
    )
}

/// Route one debounced batch: add watches for new directories, then send
/// one event per interested root. False once the receiver is gone.
fn dispatch(
    inner: &Inner,
    events: Vec<notify_debouncer_full::DebouncedEvent>,
    tx: &Sender<WatchEvent>,
) -> bool {
    // The kernel queue overflowed: events were dropped, paths unknown.
    if events.iter().any(|e| e.need_rescan()) && !notify_all(inner, tx) {
        return false;
    }
    let ignore = &inner.opts.ignore_dirs;
    let mut per_root: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut new_dirs: Vec<(String, u64, PathBuf, bool)> = Vec::new();
    {
        let st = lock(&inner.state);
        for ev in &events {
            for p in &ev.paths {
                for (id, root) in &st.roots {
                    if !root.relevant(p, ignore) {
                        continue;
                    }
                    per_root.entry(id.clone()).or_default().push(p.clone());
                    if MANUAL_RECURSION
                        && creates_dir(&ev.kind)
                        // Never `is_dir()`: it follows a symlink out of the tree.
                        && fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
                        && let Some((_, filter)) =
                            root.trees().into_iter().find(|(t, _)| p.starts_with(t))
                    {
                        new_dirs.push((id.clone(), root.epoch, p.clone(), filter));
                    }
                }
            }
        }
    }
    // Watch new directories before reporting, so a consumer that re-reads
    // the tree after the event can't miss writes the watch didn't see.
    // Work on a copy of the root's set without holding the state lock
    // (watching takes it too), then merge if the root is still the same
    // registration; otherwise give the new watches back.
    for (id, epoch, dir, filter) in new_dirs {
        let Some(before) = lock(&inner.state)
            .roots
            .get(&id)
            .filter(|r| r.epoch == epoch)
            .map(|r| r.watched.clone())
        else {
            continue;
        };
        let mut after = before.clone();
        let _ = add_tree(inner, &mut after, &dir, filter);
        let added: Vec<_> = after.difference(&before).cloned().collect();
        let mut st = lock(&inner.state);
        match st.roots.get_mut(&id).filter(|r| r.epoch == epoch) {
            Some(root) => root.watched.extend(added),
            None => {
                drop(st);
                for p in added {
                    release(inner, &p);
                }
            }
        }
    }
    for (root_id, mut paths) in per_root {
        paths.sort();
        paths.dedup();
        if tx.send(WatchEvent { root_id, paths }).is_err() {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::Instant;

    const DEBOUNCE: Duration = Duration::from_millis(100);
    const WAIT: Duration = Duration::from_secs(5);

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A repo with one commit and a linked worktree; returns (tmp, repo, worktree).
    fn repo_with_worktree() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&repo, &["add", "a.txt"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        let wt = tmp.path().join("wt");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                wt.to_str().unwrap(),
            ],
        );
        (tmp, repo, wt)
    }

    /// Next event for `id` within `wait`, skipping others.
    fn next_for(rx: &Receiver<WatchEvent>, id: &str, wait: Duration) -> Option<WatchEvent> {
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.checked_duration_since(Instant::now())?;
            match rx.recv_timeout(left) {
                Ok(ev) if ev.root_id == id => return Some(ev),
                Ok(_) => {}
                Err(_) => return None,
            }
        }
    }

    fn drain(rx: &Receiver<WatchEvent>) {
        std::thread::sleep(DEBOUNCE * 4);
        while rx.try_recv().is_ok() {}
    }

    #[test]
    fn reports_file_changes_and_skips_ignored_dirs() {
        let (_tmp, _repo, wt) = repo_with_worktree();
        fs::create_dir_all(wt.join("target/debug")).unwrap();
        let (w, rx) = Watcher::new(DEBOUNCE).unwrap();
        w.watch("s1", &wt).unwrap();

        fs::write(wt.join("target/debug/out.o"), "x").unwrap();
        assert_eq!(next_for(&rx, "s1", DEBOUNCE * 6), None, "target/ ignored");

        let started = Instant::now();
        fs::write(wt.join("a.txt"), "changed\n").unwrap();
        let ev = next_for(&rx, "s1", WAIT).expect("change reported");
        assert!(ev.paths.iter().any(|p| p.ends_with("a.txt")), "{ev:?}");
        eprintln!("watch latency: {:?}", started.elapsed());

        // New directories are picked up (inotify needs a watch per dir).
        fs::create_dir_all(wt.join("src/deep")).unwrap();
        drain(&rx);
        fs::write(wt.join("src/deep/new.rs"), "fn x() {}").unwrap();
        let ev = next_for(&rx, "s1", WAIT).expect("file in new dir reported");
        assert!(
            ev.paths.iter().any(|p| p.ends_with("src/deep/new.rs")),
            "{ev:?}"
        );

        w.unwatch("s1");
        drain(&rx);
        fs::write(wt.join("a.txt"), "again\n").unwrap();
        assert_eq!(next_for(&rx, "s1", DEBOUNCE * 6), None, "unwatched");
        assert_eq!(w.watch_count(), 0);
    }

    #[test]
    fn reports_commits_in_a_linked_worktree() {
        let (_tmp, _repo, wt) = repo_with_worktree();
        let (w, rx) = Watcher::new(DEBOUNCE).unwrap();
        fs::write(wt.join("b.txt"), "b\n").unwrap();
        git(&wt, &["add", "b.txt"]);
        w.watch("s1", &wt).unwrap();
        drain(&rx);
        // Only git state changes: index/HEAD in the worktree's gitdir and
        // the branch ref in the common dir.
        git(&wt, &["commit", "-q", "-m", "b"]);
        let ev = next_for(&rx, "s1", WAIT).expect("commit reported");
        assert!(
            ev.paths
                .iter()
                .all(|p| p.components().any(|c| c.as_os_str() == ".git")),
            "only git paths: {ev:?}"
        );
    }

    #[test]
    fn shared_refs_are_refcounted() {
        let (tmp, repo, wt) = repo_with_worktree();
        let wt2 = tmp.path().join("wt2");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "other",
                wt2.to_str().unwrap(),
            ],
        );
        let (w, rx) = Watcher::new(DEBOUNCE).unwrap();
        w.watch("s1", &wt).unwrap();
        w.watch("s2", &wt2).unwrap();
        w.unwatch("s1");
        drain(&rx);
        // s2 still sees ref changes though s1 released the shared watches.
        git(&repo, &["branch", "-q", "extra"]);
        assert!(next_for(&rx, "s2", WAIT).is_some());
        w.unwatch("s2");
        assert_eq!(w.watch_count(), 0);
    }

    #[test]
    fn dropping_the_watcher_closes_the_receiver() {
        let (_tmp, _repo, wt) = repo_with_worktree();
        let (w, rx) = Watcher::new(DEBOUNCE).unwrap();
        w.watch("s1", &wt).unwrap();
        drop(w);
        assert_eq!(
            rx.recv_timeout(WAIT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn git_dirs_of_linked_worktree_and_plain_repo() {
        let (_tmp, repo, wt) = repo_with_worktree();
        let common = repo.join(".git").canonicalize().unwrap();
        let (g, c) = git_dirs(&wt.canonicalize().unwrap());
        assert_eq!(g.unwrap(), common.join("worktrees/wt"));
        assert_eq!(c.unwrap(), common);
        let (g, c) = git_dirs(&repo);
        assert_eq!(g.unwrap(), common);
        assert_eq!(c.unwrap(), common);
    }

    /// Symlinked directories are never followed, neither when the tree is
    /// walked nor when they appear later.
    #[test]
    fn symlinked_dirs_are_not_followed() {
        let (tmp, _repo, wt) = repo_with_worktree();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(outside.join("sub")).unwrap();
        std::os::unix::fs::symlink(&outside, wt.join("early")).unwrap();
        let (w, rx) = Watcher::new(DEBOUNCE).unwrap();
        w.watch("s1", &wt).unwrap();
        let before = w.watch_count();
        std::os::unix::fs::symlink(&outside, wt.join("late")).unwrap();
        // The symlink itself is a change in the worktree...
        next_for(&rx, "s1", WAIT).expect("new symlink reported");
        // ...and so is one renamed in (a rename event, which `is_dir()`
        // would follow to the target).
        std::os::unix::fs::symlink(&outside, tmp.path().join("staged")).unwrap();
        fs::rename(tmp.path().join("staged"), wt.join("moved")).unwrap();
        next_for(&rx, "s1", WAIT).expect("renamed symlink reported");
        drain(&rx);
        // ...but nothing behind either link is watched.
        assert_eq!(w.watch_count(), before, "no watches through symlinks");
        fs::write(outside.join("sub/f.txt"), "x").unwrap();
        fs::write(outside.join("g.txt"), "x").unwrap();
        assert_eq!(next_for(&rx, "s1", DEBOUNCE * 6), None);
    }

    /// A `.git` file pointing anywhere but a gitdir of this repo that links
    /// back to the worktree is ignored.
    #[test]
    fn forged_gitdir_is_rejected() {
        let (tmp, repo, wt) = repo_with_worktree();
        let wt = wt.canonicalize().unwrap();
        // Not under .git/worktrees/.
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", elsewhere.display()),
        )
        .unwrap();
        assert_eq!(git_dirs(&wt), (None, None));
        // Under .git/worktrees/ but belonging to another worktree.
        let wt2 = tmp.path().join("wt2");
        git(
            &repo,
            &["worktree", "add", "-q", "-b", "two", wt2.to_str().unwrap()],
        );
        let other = repo.join(".git/worktrees/wt2").canonicalize().unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}\n", other.display())).unwrap();
        assert_eq!(git_dirs(&wt), (None, None));
    }

    /// The total number of watches is capped across roots; a root that
    /// doesn't fit is watched partially and reported truncated.
    #[test]
    fn total_watches_are_capped() {
        let (tmp, repo, wt) = repo_with_worktree();
        for i in 0..10 {
            fs::create_dir_all(wt.join(format!("d{i}"))).unwrap();
        }
        let opts = WatchOptions {
            max_total: Some(8),
            ..WatchOptions::default()
        };
        let (w, _rx) = Watcher::with_options(DEBOUNCE, opts).unwrap();
        let first = w.watch("s1", &wt).unwrap();
        assert!(first.truncated, "{first:?}");
        assert_eq!(w.watch_count(), 8);
        // Nothing left for a second root.
        let wt2 = tmp.path().join("wt2");
        git(
            &repo,
            &["worktree", "add", "-q", "-b", "two", wt2.to_str().unwrap()],
        );
        let second = w.watch("s2", &wt2).unwrap();
        assert!(second.truncated);
        assert!(w.watch_count() <= 8);
        // Room again once the first goes.
        w.unwatch("s1");
        w.unwatch("s2");
        let again = w.watch("s2", &wt2).unwrap();
        assert!(!again.truncated, "{again:?}");
        // Default budget derives from the kernel limit.
        assert!(default_total_budget() > 0);
    }
}
