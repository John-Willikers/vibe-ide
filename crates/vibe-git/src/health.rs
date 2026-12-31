//! Health check and repair of a repo a crash left damaged: zero-filled or
//! truncated `.git/config`, `HEAD`, `index`, refs, `packed-refs` and
//! worktree links.
//!
//! [`check_repo`] reads the files themselves (git can't run at all when
//! `config` or `HEAD` is garbage), then runs `git fsck` once the basics
//! pass. [`repair_repo`] fixes each problem it finds, moving every file it
//! replaces into `.git/vibe-repair-<stamp>/` (never deleting one) and
//! logging what it did. Lost objects are reported, not fixed.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::{GitError, Result, git_cmd, output_with_timeout};

/// How long `git fsck` may run in [`check_repo`].
const FSCK_TIMEOUT: Duration = Duration::from_secs(300);

/// A lock file older than this is left over from a crash, not held by a
/// running git.
const STALE_LOCK_AGE: Duration = Duration::from_secs(10 * 60);

/// Locks in the git dir that block every write when left behind.
const LOCK_FILES: [&str; 4] = ["index.lock", "HEAD.lock", "config.lock", "packed-refs.lock"];

/// What part of the repo a [`RepoProblem`] is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProblemKind {
    /// `.git/config`.
    Config,
    /// `HEAD` of the main checkout or of a worktree.
    Head,
    /// The index (staging area) of the main checkout or a worktree.
    Index,
    /// A loose ref under `refs/`.
    Ref,
    /// `packed-refs`.
    PackedRefs,
    /// A link between the repo and one of its worktrees.
    Worktree,
    /// A stale `*.lock` file left by a git that died.
    Lock,
    /// `git fsck` found missing or broken objects (not fixed by repair).
    Objects,
}

/// One thing wrong with a repo, in words for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoProblem {
    pub kind: ProblemKind,
    /// The damaged file, relative to the repo's folder when it is inside
    /// it (`.git/config`), else absolute.
    pub path: String,
    /// What is wrong with it ("is filled with zero bytes").
    pub reason: String,
    /// [`repair_repo`] can fix it; otherwise `reason` says what to do.
    pub fixable: bool,
}

/// What [`repair_repo`] may use.
#[derive(Debug, Clone, Default)]
pub struct RepairOptions {
    /// A copy of the repo's `config` saved while it was good.
    pub saved_config: Option<Vec<u8>>,
    /// `origin`'s URL for a rebuilt config when there is no saved copy
    /// (else it is looked for in `FETCH_HEAD`).
    pub origin_url: Option<String>,
    /// Names the backup folder `vibe-repair-<stamp>`; any time label.
    pub stamp: String,
    /// The sessions' worktrees, checked and relinked too (see
    /// [`check_repo_with`]).
    pub worktrees: Vec<KnownWorktree>,
}

/// What [`repair_repo`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepairReport {
    /// One line per step, in order.
    pub log: Vec<String>,
    /// Where the replaced files went, when any were.
    pub backup_dir: Option<PathBuf>,
    /// Problems still there after the repair.
    pub remaining: Vec<RepoProblem>,
}

/// The repo's git dir and common dir (the same for a main checkout).
#[derive(Debug, Clone, PartialEq, Eq)]
struct GitDirs {
    git_dir: PathBuf,
    common: PathBuf,
}

/// Locate `path`'s git dirs from the files alone. A `.git` file (the
/// project is itself a linked worktree) is followed.
fn git_dirs(path: &Path) -> Result<GitDirs> {
    let dot = path.join(".git");
    if dot.is_dir() {
        return Ok(GitDirs {
            git_dir: dot.clone(),
            common: dot,
        });
    }
    let bytes = fs::read(&dot).map_err(|_| GitError::NotARepo(path.to_path_buf()))?;
    let git_dir = parse_gitfile(&bytes, path).ok_or_else(|| GitError::NotARepo(path.into()))?;
    let common = fs::read(git_dir.join("commondir"))
        .ok()
        .and_then(|b| text_line(&b))
        .map(|c| absolutize(&git_dir, Path::new(&c)))
        .unwrap_or_else(|| git_dir.clone());
    Ok(GitDirs { git_dir, common })
}

/// Where the repo at `path` keeps its `config` (found from the files, so
/// it works on a damaged repo too); `None` when `path` isn't a repo.
pub fn config_file(path: &Path) -> Option<PathBuf> {
    git_dirs(path).ok().map(|d| d.common.join("config"))
}

/// `gitdir: <path>` from a worktree's `.git` file, relative paths taken
/// from `base`.
fn parse_gitfile(bytes: &[u8], base: &Path) -> Option<PathBuf> {
    let line = text_line(bytes)?;
    let p = line.strip_prefix("gitdir:")?.trim();
    (!p.is_empty()).then(|| absolutize(base, Path::new(p)))
}

fn absolutize(base: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

/// The first line of a small text file, `None` when it is empty, holds a
/// NUL or isn't UTF-8.
fn text_line(bytes: &[u8]) -> Option<String> {
    if bytes.contains(&0) {
        return None;
    }
    let s = std::str::from_utf8(bytes).ok()?;
    let line = s.lines().next()?.trim();
    (!line.is_empty()).then(|| line.to_string())
}

/// Why a small text file is damaged, if it is: empty, zero-filled, other
/// NUL bytes, not UTF-8.
fn text_damage(bytes: &[u8]) -> Option<&'static str> {
    if bytes.is_empty() {
        Some("is empty")
    } else if bytes.iter().all(|&b| b == 0) {
        Some("is filled with zero bytes")
    } else if bytes.contains(&0) {
        Some("contains zero bytes")
    } else if std::str::from_utf8(bytes).is_err() {
        Some("is not text")
    } else {
        None
    }
}

fn is_hex_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A ref name as git would write it (no option-looking or odd names).
fn is_ref_name(s: &str) -> bool {
    s.starts_with("refs/")
        && !s.contains("..")
        && !s.ends_with('/')
        && !s.ends_with(".lock")
        && s.bytes().all(|b| b > b' ' && !b"~^:?*[\\\x7f".contains(&b))
}

/// What a `HEAD` file or loose ref holds.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RefValue {
    Oid(String),
    Symbolic(String),
}

fn parse_ref_value(bytes: &[u8]) -> Option<RefValue> {
    if bytes.contains(&0) {
        return None;
    }
    let s = std::str::from_utf8(bytes)
        .ok()?
        .trim_end_matches(['\n', '\r']);
    if s.contains('\n') {
        return None;
    }
    if let Some(target) = s.strip_prefix("ref: ") {
        return is_ref_name(target.trim()).then(|| RefValue::Symbolic(target.trim().into()));
    }
    is_hex_oid(s).then(|| RefValue::Oid(s.to_ascii_lowercase()))
}

/// Whether `bytes` is a config git can read: not empty, no NUL bytes, and
/// `git config --list` parses it. Used to decide which copies to keep.
pub fn config_is_sound(bytes: &[u8]) -> bool {
    if text_damage(bytes).is_some() {
        return false;
    }
    let Ok(dir) = tempfile::tempdir() else {
        return false;
    };
    let file = dir.path().join("config");
    if fs::write(&file, bytes).is_err() {
        return false;
    }
    config_parses(&file).is_ok()
}

/// `git config --file <file> --list`, run outside any repo; the error is
/// git's message.
fn config_parses(file: &Path) -> std::result::Result<(), String> {
    // From the temp folder: inside the repo git would read the very
    // config it is asked to check before getting to it.
    let dir = std::env::temp_dir();
    let mut cmd = git_cmd(&dir, ["config", "--no-includes", "--file"]);
    cmd.arg(file).arg("--list");
    if let Some(up) = dir.parent() {
        cmd.env("GIT_CEILING_DIRECTORIES", up);
    }
    match cmd.output() {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
        Err(e) => Err(format!("could not run git: {e}")),
    }
}

/// Whether a git error looks like a damaged repo rather than a normal
/// failure: unreadable config, bad objects, a corrupt index, an invalid
/// `HEAD`, or git not seeing a repo where a `.git` exists.
pub fn is_corruption(err: &GitError) -> bool {
    match err {
        GitError::Command { stderr, .. } => looks_corrupt(stderr),
        GitError::NotARepo(path) => path.join(".git").exists(),
        _ => false,
    }
}

/// [`is_corruption`] on git's stderr text.
pub fn looks_corrupt(stderr: &str) -> bool {
    const SIGNS: [&str; 12] = [
        "bad config line",
        "bad config file",
        "bad object",
        "index file corrupt",
        "index file smaller than expected",
        "bad signature 0x",
        "invalid head",
        "invalid gitfile format",
        "is corrupt",
        "unable to read tree",
        "bad numeric config value",
        "corrupt loose",
    ];
    let lower = stderr.to_ascii_lowercase();
    SIGNS.iter().any(|s| lower.contains(s))
}

/// Everything wrong with the repo at `path` (its working-tree folder).
/// Empty when it is healthy. `git fsck` only runs when the files git
/// needs to start are sound.
pub fn check_repo(path: &Path) -> Result<Vec<RepoProblem>> {
    check_repo_with(path, &[])
}

/// [`check_repo`], and also the links of `worktrees` (the sessions'
/// worktrees vibed knows of): each one's `.git` file and its
/// `worktrees/<name>` entry in the repo. Worktree folders that are gone
/// are not checked (nothing to link).
pub fn check_repo_with(path: &Path, worktrees: &[KnownWorktree]) -> Result<Vec<RepoProblem>> {
    let dirs = git_dirs(path)?;
    let mut out = Vec::new();
    check_files(path, &dirs, &mut out);
    check_known_worktrees(path, &dirs, worktrees, &mut out);
    mark_unfindable_worktrees(path, &dirs, worktrees, &mut out);
    if out.iter().all(|p| p.kind == ProblemKind::Lock) {
        out.extend(fsck(path));
    }
    Ok(out)
}

/// A linked worktree vibed made (a session's), with the branch it is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownWorktree {
    pub path: PathBuf,
    pub branch: Option<String>,
}

/// The admin entry (`<common>/worktrees/<name>`) of the worktree at `wt`:
/// the one its `.git` file names, else one whose `gitdir` names it.
fn admin_of(common: &Path, wt: &Path) -> Option<PathBuf> {
    let named = fs::read(wt.join(".git"))
        .ok()
        .and_then(|b| parse_gitfile(&b, wt))
        .filter(|a| a.join("HEAD").exists() || a.join("gitdir").exists());
    named.or_else(|| {
        let mut admins: Vec<PathBuf> = fs::read_dir(common.join("worktrees"))
            .ok()?
            .flatten()
            .map(|e| e.path())
            .collect();
        admins.sort();
        admins
            .into_iter()
            .find(|a| admin_worktree(a).is_some_and(|w| same_path(&w, wt)))
    })
}

/// An admin entry with an unreadable `gitdir` only gets fixed when one of
/// `known` belongs to it (its `.git` file names it, or the folder names
/// match): else it can't be.
fn mark_unfindable_worktrees(
    root: &Path,
    dirs: &GitDirs,
    known: &[KnownWorktree],
    out: &mut [RepoProblem],
) {
    for admin in unlinked_admins(&dirs.common) {
        let found = known.iter().any(|k| {
            k.path.is_dir()
                && (fs::read(k.path.join(".git"))
                    .ok()
                    .and_then(|b| parse_gitfile(&b, &k.path))
                    .is_some_and(|t| same_path(&t, &admin))
                    || k.path.file_name() == admin.file_name())
        });
        let shown = display_path(root, &admin.join("gitdir"));
        if let Some(p) = out.iter_mut().find(|p| p.path == shown)
            && !found
        {
            p.fixable = false;
            p.reason.push_str(
                "; no session's worktree belongs to it, so it can't be found again \
                 (remove the entry with `git worktree prune` if the worktree is gone)",
            );
        }
    }
}

fn check_known_worktrees(
    root: &Path,
    dirs: &GitDirs,
    known: &[KnownWorktree],
    out: &mut Vec<RepoProblem>,
) {
    let branches = branches(&dirs.common);
    for k in known.iter().filter(|k| k.path.is_dir()) {
        let dotgit = k.path.join(".git");
        let shown = display_path(root, &dotgit);
        if out.iter().any(|p| p.path == shown) {
            continue; // already reported from the repo's side
        }
        let bytes = fs::read(&dotgit).ok();
        let target = bytes.as_ref().and_then(|b| parse_gitfile(b, &k.path));
        let admin = admin_of(&dirs.common, &k.path);
        let relinkable =
            admin.is_some() || k.branch.as_ref().is_some_and(|b| branches.contains_key(b));
        let lost = "isn't linked to the repo any more, and its branch is unknown or gone";
        match (target, bytes) {
            (Some(t), _) if t.is_dir() => {}
            (Some(t), _) => out.push(RepoProblem {
                kind: ProblemKind::Worktree,
                path: shown,
                reason: if relinkable {
                    format!(
                        "names {}, which is missing: the session's worktree isn't linked \
                         to the repo any more",
                        display_path(root, &t)
                    )
                } else {
                    format!(
                        "names {}, which is missing; it {lost}",
                        display_path(root, &t)
                    )
                },
                fixable: relinkable,
            }),
            (None, bytes) => {
                let why = match &bytes {
                    None => "is missing",
                    Some(b) => text_damage(b).unwrap_or("doesn't say where the repo is"),
                };
                out.push(RepoProblem {
                    kind: ProblemKind::Worktree,
                    path: shown,
                    reason: if relinkable {
                        format!("(a session's worktree link) {why}")
                    } else {
                        format!("(a session's worktree link) {why}; the worktree {lost}")
                    },
                    fixable: relinkable,
                });
            }
        }
    }
}

/// The file checks of [`check_repo`], without fsck.
fn check_files(root: &Path, dirs: &GitDirs, out: &mut Vec<RepoProblem>) {
    let show = |p: &Path| display_path(root, p);
    let common = &dirs.common;

    // config
    let config = common.join("config");
    match fs::read(&config) {
        Err(e) => out.push(problem(
            ProblemKind::Config,
            show(&config),
            format!("can't be read: {e}"),
        )),
        Ok(b) if b.is_empty() => out.push(problem(
            ProblemKind::Config,
            show(&config),
            "is empty (the remote and branch settings are gone)".into(),
        )),
        Ok(b) => {
            if let Some(why) = text_damage(&b) {
                out.push(problem(ProblemKind::Config, show(&config), why.into()));
            } else if let Err(e) = config_parses(&config) {
                out.push(problem(
                    ProblemKind::Config,
                    show(&config),
                    format!("can't be parsed: {e}"),
                ));
            }
        }
    }

    // HEAD, index (of the main checkout, or this worktree)
    check_head(&dirs.git_dir.join("HEAD"), &show, out);
    check_index(&dirs.git_dir.join("index"), common, &show, out);

    // packed-refs
    let packed = common.join("packed-refs");
    if let Ok(b) = fs::read(&packed)
        && let Some(why) = packed_refs_damage(&b)
    {
        out.push(problem(ProblemKind::PackedRefs, show(&packed), why));
    }

    // loose refs
    for (name, file) in loose_ref_files(common) {
        let ok = fs::read(&file).is_ok_and(|b| parse_ref_value(&b).is_some());
        if !ok {
            let why = fs::read(&file)
                .ok()
                .and_then(|b| text_damage(&b))
                .unwrap_or("doesn't hold a commit id");
            out.push(problem(
                ProblemKind::Ref,
                show(&file),
                format!("(branch or tag {}) {why}", short_ref(&name)),
            ));
        }
    }

    // worktree admin entries
    if let Ok(entries) = fs::read_dir(common.join("worktrees")) {
        let mut admins: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        admins.sort();
        for admin in admins.into_iter().filter(|p| p.is_dir()) {
            check_worktree_admin(&admin, common, &show, out);
        }
    }

    // stale locks
    for lock in stale_locks(dirs) {
        out.push(problem(
            ProblemKind::Lock,
            show(&lock),
            "is a lock left behind by a git that stopped; it blocks changes".into(),
        ));
    }
}

fn problem(kind: ProblemKind, path: String, reason: String) -> RepoProblem {
    RepoProblem {
        kind,
        path,
        reason,
        fixable: true,
    }
}

fn display_path(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| p.to_string_lossy().into_owned())
}

fn short_ref(name: &str) -> &str {
    name.strip_prefix("refs/heads/")
        .or_else(|| name.strip_prefix("refs/tags/"))
        .or_else(|| name.strip_prefix("refs/"))
        .unwrap_or(name)
}

fn check_head(head: &Path, show: &dyn Fn(&Path) -> String, out: &mut Vec<RepoProblem>) {
    let why = match fs::read(head) {
        Err(e) => format!("can't be read: {e}"),
        Ok(b) => match parse_ref_value(&b) {
            Some(_) => return,
            None => text_damage(&b)
                .unwrap_or("doesn't name a branch or commit")
                .to_string(),
        },
    };
    out.push(problem(ProblemKind::Head, show(head), why));
}

/// The repo uses SHA-256 object ids (its index checksum isn't SHA-1).
fn is_sha256(common: &Path) -> bool {
    fs::read_to_string(common.join("config")).is_ok_and(|c| {
        c.to_ascii_lowercase()
            .replace([' ', '\t'], "")
            .contains("objectformat=sha256")
    })
}

fn check_index(
    index: &Path,
    common: &Path,
    show: &dyn Fn(&Path) -> String,
    out: &mut Vec<RepoProblem>,
) {
    let Ok(b) = fs::read(index) else {
        return; // no index is fine (nothing staged yet)
    };
    if let Some(why) = index_damage(&b, !is_sha256(common)) {
        out.push(problem(ProblemKind::Index, show(index), why.into()));
    }
}

/// Why an index file is unreadable: wrong signature or version, too
/// short, or (`sha1`) a checksum that doesn't match.
fn index_damage(b: &[u8], sha1: bool) -> Option<&'static str> {
    if b.is_empty() {
        return Some("is empty");
    }
    if b.iter().all(|&x| x == 0) {
        return Some("is filled with zero bytes");
    }
    if b.len() < 12 + 20 || &b[..4] != b"DIRC" {
        return Some("is not an index file (bad signature or too short)");
    }
    let version = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
    if !(2..=4).contains(&version) {
        return Some("has an unknown index version");
    }
    if sha1 {
        let (data, trailer) = b.split_at(b.len() - 20);
        // index.skipHash writes a zero trailer.
        let zero = trailer.iter().all(|&x| x == 0);
        if !zero && sha1_smol::Sha1::from(data).digest().bytes() != trailer {
            return Some("is truncated or damaged (its checksum doesn't match)");
        }
    }
    None
}

/// Valid `packed-refs` lines: the header, `<oid> <ref>`, `^<oid>`.
fn packed_refs_damage(b: &[u8]) -> Option<String> {
    if let Some(why) = text_damage(b).filter(|_| !b.is_empty()) {
        return Some(why.into());
    }
    let text = String::from_utf8_lossy(b);
    for (n, line) in text.lines().enumerate() {
        if !packed_line_ok(line) {
            return Some(format!("line {} can't be read", n + 1));
        }
    }
    None
}

fn packed_line_ok(line: &str) -> bool {
    if line.is_empty() || line.starts_with('#') {
        return true;
    }
    if let Some(oid) = line.strip_prefix('^') {
        return is_hex_oid(oid);
    }
    line.split_once(' ')
        .is_some_and(|(oid, name)| is_hex_oid(oid) && is_ref_name(name))
}

/// `name -> oid` from `packed-refs`' readable lines.
fn packed_refs(common: &Path) -> BTreeMap<String, String> {
    let Ok(text) = fs::read(common.join("packed-refs")) else {
        return BTreeMap::new();
    };
    String::from_utf8_lossy(&text)
        .lines()
        .filter(|l| !l.starts_with('#') && !l.starts_with('^'))
        .filter_map(|l| l.split_once(' '))
        .filter(|(oid, name)| is_hex_oid(oid) && is_ref_name(name))
        .map(|(oid, name)| (name.to_string(), oid.to_ascii_lowercase()))
        .collect()
}

/// `(ref name, file)` of every loose ref file under `refs/`.
fn loose_ref_files(common: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    walk_files(&common.join("refs"), "refs", &mut out);
    out.retain(|(name, _)| !name.ends_with(".lock"));
    out.sort();
    out
}

fn walk_files(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let Ok(name) = e.file_name().into_string() else {
            continue;
        };
        let path = e.path();
        let full = format!("{prefix}/{name}");
        if path.is_dir() {
            walk_files(&path, &full, out);
        } else {
            out.push((full, path));
        }
    }
}

/// Branch name -> commit id, from `packed-refs` and readable loose refs.
fn branches(common: &Path) -> BTreeMap<String, String> {
    let mut all = packed_refs(common);
    for (name, file) in loose_ref_files(common) {
        if let Some(RefValue::Oid(oid)) = fs::read(&file).ok().and_then(|b| parse_ref_value(&b)) {
            all.insert(name, oid);
        }
    }
    all.into_iter()
        .filter_map(|(n, o)| n.strip_prefix("refs/heads/").map(|b| (b.to_string(), o)))
        .collect()
}

fn check_worktree_admin(
    admin: &Path,
    common: &Path,
    show: &dyn Fn(&Path) -> String,
    out: &mut Vec<RepoProblem>,
) {
    check_head(&admin.join("HEAD"), show, out);
    let commondir = admin.join("commondir");
    match fs::read(&commondir) {
        Ok(b) if text_line(&b).is_some() => {}
        Ok(b) => out.push(problem(
            ProblemKind::Worktree,
            show(&commondir),
            text_damage(&b).unwrap_or("is blank").into(),
        )),
        Err(_) => out.push(problem(
            ProblemKind::Worktree,
            show(&commondir),
            "is missing".into(),
        )),
    }
    let gitdir = admin.join("gitdir");
    match fs::read(&gitdir).ok().and_then(|b| text_line(&b)) {
        Some(_) => {}
        None => out.push(problem(
            ProblemKind::Worktree,
            show(&gitdir),
            "doesn't say where the worktree is".into(),
        )),
    }
    // A worktree index can only be rebuilt from its folder.
    if let Some(wt) = admin_worktree(admin) {
        let before = out.len();
        check_index(&admin.join("index"), common, show, out);
        if out.len() > before && !wt.is_dir() {
            out.last_mut().expect("just pushed").fixable = false;
        }
        // Its `.git` file must point back here.
        let dotgit = wt.join(".git");
        if wt.is_dir() {
            let back = fs::read(&dotgit)
                .ok()
                .and_then(|b| parse_gitfile(&b, &wt))
                .is_some_and(|p| same_path(&p, admin));
            if !back {
                out.push(problem(
                    ProblemKind::Worktree,
                    show(&dotgit),
                    "doesn't point at the repo any more".into(),
                ));
            }
        }
    }
}

/// Admin entries whose `gitdir` can't be read.
fn unlinked_admins(common: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(common.join("worktrees")) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|a| a.is_dir() && admin_worktree(a).is_none())
        .collect();
    out.sort();
    out
}

/// The worktree folder an admin entry's `gitdir` names.
fn admin_worktree(admin: &Path) -> Option<PathBuf> {
    let line = text_line(&fs::read(admin.join("gitdir")).ok()?)?;
    let dotgit = absolutize(admin, Path::new(&line));
    dotgit.parent().map(Path::to_path_buf)
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Lock files older than [`STALE_LOCK_AGE`] in the git dirs and `refs/`.
fn stale_locks(dirs: &GitDirs) -> Vec<PathBuf> {
    let mut cands: Vec<PathBuf> = LOCK_FILES
        .iter()
        .flat_map(|f| [dirs.git_dir.join(f), dirs.common.join(f)])
        .collect();
    let mut refs = Vec::new();
    walk_files(&dirs.common.join("refs"), "refs", &mut refs);
    cands.extend(
        refs.into_iter()
            .filter(|(n, _)| n.ends_with(".lock"))
            .map(|(_, p)| p),
    );
    let now = SystemTime::now();
    let mut seen = BTreeSet::new();
    cands
        .into_iter()
        .filter(|p| seen.insert(p.clone()))
        .filter(|p| {
            fs::metadata(p)
                .and_then(|m| m.modified())
                .is_ok_and(|t| now.duration_since(t).unwrap_or_default() >= STALE_LOCK_AGE)
        })
        .collect()
}

/// `git fsck --no-dangling --connectivity-only`, as problems. A timeout
/// or a git that won't run finds nothing.
fn fsck(path: &Path) -> Vec<RepoProblem> {
    let cmd = git_cmd(
        path,
        [
            "fsck",
            "--no-dangling",
            "--connectivity-only",
            "--no-progress",
        ],
    );
    let Ok(out) = output_with_timeout(cmd, FSCK_TIMEOUT) else {
        return Vec::new();
    };
    if out.status.success() {
        return Vec::new();
    }
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("Checking") && !l.starts_with("notice:"))
        .collect();
    lines.dedup();
    const MAX: usize = 20;
    let more = lines.len().saturating_sub(MAX);
    let mut reason = lines[..lines.len().min(MAX)].join("\n");
    if more > 0 {
        reason.push_str(&format!("\n... and {more} more"));
    }
    if reason.is_empty() {
        reason = "git fsck failed".into();
    }
    vec![RepoProblem {
        kind: ProblemKind::Objects,
        path: ".git/objects".into(),
        reason: format!(
            "{reason}\nSome objects are missing or damaged; re-fetch them from origin \
             (git fetch origin) or re-clone."
        ),
        fixable: false,
    }]
}

// ---- repair -------------------------------------------------------------

/// Fix what [`check_repo`] finds at `path`, as far as it can: each step
/// runs only for a problem it found, and every file it replaces is moved
/// into `.git/vibe-repair-<stamp>/` first.
pub fn repair_repo(path: &Path, opts: &RepairOptions) -> Result<RepairReport> {
    let dirs = git_dirs(path)?;
    let mut problems = Vec::new();
    check_files(path, &dirs, &mut problems);
    check_known_worktrees(path, &dirs, &opts.worktrees, &mut problems);
    mark_unfindable_worktrees(path, &dirs, &opts.worktrees, &mut problems);
    let mut r = Repairer {
        root: path.to_path_buf(),
        dirs,
        backup: None,
        stamp: if opts.stamp.is_empty() {
            "now".into()
        } else {
            opts.stamp.clone()
        },
        log: Vec::new(),
        known: opts.worktrees.clone(),
        reset_later: Vec::new(),
    };
    if problems.is_empty() {
        r.log.push("Nothing to repair in the repo's files.".into());
    }
    let has = |k: ProblemKind| problems.iter().any(|p| p.kind == k);

    if has(ProblemKind::Lock) {
        for p in problems.iter().filter(|p| p.kind == ProblemKind::Lock) {
            let file = r.root.join(&p.path);
            r.move_aside(&file)?;
            r.log
                .push(format!("Moved the stale lock {} aside.", p.path));
        }
    }
    if has(ProblemKind::Config) {
        r.repair_config(opts)?;
    }
    if has(ProblemKind::PackedRefs) {
        r.repair_packed_refs()?;
    }
    // The sessions' links next: HEAD and index repairs of a worktree need
    // to know where it is.
    if has(ProblemKind::Worktree) {
        r.relink_known_worktrees()?;
    }
    // HEAD before refs: git doesn't see a repo at all while it is broken.
    for p in problems.iter().filter(|p| p.kind == ProblemKind::Head) {
        let head = r.root.join(&p.path);
        let known = head.parent().and_then(|admin| r.known_branch(admin));
        r.repair_head(&head, known.as_deref())?;
    }
    for p in problems.iter().filter(|p| p.kind == ProblemKind::Ref) {
        r.repair_ref(&r.root.join(&p.path))?;
    }
    for p in problems
        .iter()
        .filter(|p| p.kind == ProblemKind::Worktree && p.path.ends_with("commondir"))
    {
        let file = r.root.join(&p.path);
        r.move_aside(&file)?;
        fs::write(&file, "../..\n")?;
        r.log
            .push(format!("Rewrote {} to point at the repo.", p.path));
    }
    if has(ProblemKind::Worktree) {
        // git rewrites the links in place: keep copies first.
        for p in problems.iter().filter(|p| p.kind == ProblemKind::Worktree) {
            r.copy_aside(&r.root.join(&p.path))?;
        }
        r.worktree_repair();
    }
    for p in problems.iter().filter(|p| p.kind == ProblemKind::Index) {
        r.repair_index(&r.root.join(&p.path))?;
    }
    for wt in std::mem::take(&mut r.reset_later) {
        r.rebuild_worktree_index(&wt);
    }

    let mut remaining = Vec::new();
    check_files(path, &r.dirs, &mut remaining);
    check_known_worktrees(path, &r.dirs, &opts.worktrees, &mut remaining);
    mark_unfindable_worktrees(path, &r.dirs, &opts.worktrees, &mut remaining);
    if remaining.iter().all(|p| p.kind == ProblemKind::Lock) {
        remaining.extend(fsck(path));
    }
    if remaining.is_empty() {
        r.log.push("The repo checks out healthy now.".into());
    } else {
        r.log.push(format!(
            "{} problem(s) are left; see the list.",
            remaining.len()
        ));
    }
    Ok(RepairReport {
        log: r.log,
        backup_dir: r.backup,
        remaining,
    })
}

struct Repairer {
    root: PathBuf,
    dirs: GitDirs,
    backup: Option<PathBuf>,
    stamp: String,
    log: Vec<String>,
    known: Vec<KnownWorktree>,
    /// Worktrees whose admin entry was made again: their index is built
    /// once the rest is repaired.
    reset_later: Vec<PathBuf>,
}

impl Repairer {
    fn show(&self, p: &Path) -> String {
        display_path(&self.root, p)
    }

    /// The branch vibed knows the worktree of admin entry `admin` is on.
    fn known_branch(&self, admin: &Path) -> Option<String> {
        self.known
            .iter()
            .find(|k| admin_of(&self.dirs.common, &k.path).is_some_and(|a| same_path(&a, admin)))
            .and_then(|k| k.branch.clone())
    }

    /// Link each known worktree and the repo both ways again: fix a
    /// broken `gitdir` in its admin entry, rewrite its `.git` file, or
    /// (the entry gone) make the entry again on its branch.
    fn relink_known_worktrees(&mut self) -> Result<()> {
        let common = self.dirs.common.clone();
        for k in self.known.clone() {
            if !k.path.is_dir() {
                continue;
            }
            let dotgit = k.path.join(".git");
            let shown_wt = k.path.display().to_string();
            // The admin entry: as linked now, or by its folder name with
            // an unreadable gitdir.
            let by_name = k
                .path
                .file_name()
                .map(|n| common.join("worktrees").join(n))
                .filter(|a| a.is_dir() && admin_worktree(a).is_none());
            let admin = admin_of(&common, &k.path).or(by_name);
            let admin = match admin {
                Some(a) => a,
                None => match self.recreate_admin(&k)? {
                    Some(a) => a,
                    None => continue,
                },
            };
            // admin -> worktree
            let gitdir = admin.join("gitdir");
            let points_here = admin_worktree(&admin).is_some_and(|w| same_path(&w, &k.path));
            if !points_here {
                self.move_aside(&gitdir)?;
                fs::write(&gitdir, format!("{}\n", dotgit.display()))?;
                self.log.push(format!(
                    "Pointed {} back at the worktree {shown_wt}.",
                    self.show(&gitdir)
                ));
            }
            // worktree -> admin
            let linked = fs::read(&dotgit)
                .ok()
                .and_then(|b| parse_gitfile(&b, &k.path))
                .is_some_and(|t| same_path(&t, &admin));
            if !linked {
                self.move_aside(&dotgit)?;
                fs::write(&dotgit, format!("gitdir: {}\n", admin.display()))?;
                self.log.push(format!(
                    "Rewrote {} to point at the repo.",
                    dotgit.display()
                ));
            }
        }
        Ok(())
    }

    /// Make `<common>/worktrees/<name>` again for a worktree whose entry
    /// is gone, on its branch; `None` (logged) without a branch to use.
    fn recreate_admin(&mut self, k: &KnownWorktree) -> Result<Option<PathBuf>> {
        let common = self.dirs.common.clone();
        let branch = k
            .branch
            .clone()
            .filter(|b| branches(&common).contains_key(b));
        let Some(branch) = branch else {
            self.log.push(format!(
                "Couldn't relink the worktree {}: its branch is unknown or gone.",
                k.path.display()
            ));
            return Ok(None);
        };
        let base = k
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "worktree".into());
        let mut name = base.clone();
        let mut n = 1;
        while common.join("worktrees").join(&name).exists() {
            name = format!("{base}{n}");
            n += 1;
        }
        let admin = common.join("worktrees").join(&name);
        fs::create_dir_all(&admin)?;
        fs::write(admin.join("commondir"), "../..\n")?;
        fs::write(
            admin.join("gitdir"),
            format!("{}\n", k.path.join(".git").display()),
        )?;
        fs::write(admin.join("HEAD"), format!("ref: refs/heads/{branch}\n"))?;
        self.log.push(format!(
            "Made the repo's entry for the worktree {} again ({}, on {branch}).",
            k.path.display(),
            self.show(&admin)
        ));
        self.reset_later.push(k.path.clone());
        Ok(Some(admin))
    }

    /// Build a worktree's index from its `HEAD` (mixed reset: its files
    /// stay as they are).
    fn rebuild_worktree_index(&mut self, wt: &Path) {
        match git_cmd(wt, ["reset", "-q"]).output() {
            Ok(out) if out.status.success() => self.log.push(format!(
                "Rebuilt the index of {} (its files kept as they are).",
                wt.display()
            )),
            Ok(out) => self.log.push(format!(
                "Rebuilding the index of {} failed: {}",
                wt.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            )),
            Err(e) => self
                .log
                .push(format!("Couldn't run git in {}: {e}", wt.display())),
        }
    }

    /// `.git/vibe-repair-<stamp>/`, made the first time.
    fn backup_dir(&mut self) -> Result<PathBuf> {
        if let Some(b) = &self.backup {
            return Ok(b.clone());
        }
        let base = format!("vibe-repair-{}", self.stamp);
        let mut dir = self.dirs.common.join(&base);
        let mut n = 2;
        while dir.exists() {
            dir = self.dirs.common.join(format!("{base}-{n}"));
            n += 1;
        }
        fs::create_dir_all(&dir)?;
        self.log
            .push(format!("Keeping the damaged files in {}.", self.show(&dir)));
        self.backup = Some(dir.clone());
        Ok(dir)
    }

    /// Move `file` into the backup folder, under its path in the git dir
    /// (or `outside/<name>` for files out of it). Missing files are fine.
    fn move_aside(&mut self, file: &Path) -> Result<()> {
        if fs::symlink_metadata(file).is_err() {
            return Ok(());
        }
        let mut dest = self.backup_path(file)?;
        // Moved aside twice (rewritten by an earlier step): keep both.
        let mut n = 2;
        while fs::symlink_metadata(&dest).is_ok() {
            let mut name = self.backup_path(file)?.into_os_string();
            name.push(format!(".{n}"));
            dest = PathBuf::from(name);
            n += 1;
        }
        if fs::rename(file, &dest).is_err() {
            fs::copy(file, &dest)?;
            fs::remove_file(file)?;
        }
        Ok(())
    }

    /// Like [`Self::move_aside`] but leaves `file` where it is; nothing
    /// when a copy of it is kept already (the damaged one, by an earlier
    /// step).
    fn copy_aside(&mut self, file: &Path) -> Result<()> {
        if !file.is_file() {
            return Ok(());
        }
        let dest = self.backup_path(file)?;
        if !dest.exists() {
            fs::copy(file, &dest)?;
        }
        Ok(())
    }

    /// Where `file` goes in the backup folder: its path in the git dir, or
    /// `outside/<parent><name>` for files out of it.
    fn backup_path(&mut self, file: &Path) -> Result<PathBuf> {
        let backup = self.backup_dir()?;
        let rel = file
            .strip_prefix(&self.dirs.common)
            .map(Path::to_path_buf)
            .unwrap_or_else(|_| {
                let name = file
                    .parent()
                    .and_then(Path::file_name)
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let leaf = file.file_name().unwrap_or_default().to_string_lossy();
                PathBuf::from("outside").join(format!("{name}{leaf}"))
            });
        let dest = backup.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(dest)
    }

    fn repair_config(&mut self, opts: &RepairOptions) -> Result<()> {
        let file = self.dirs.common.join("config");
        let saved = opts
            .saved_config
            .as_ref()
            .filter(|b| config_is_sound(b))
            .cloned();
        self.move_aside(&file)?;
        if let Some(bytes) = saved {
            fs::write(&file, bytes)?;
            self.log
                .push("Restored .git/config from the copy Vibe saved while it was good.".into());
            return Ok(());
        }
        let url = opts
            .origin_url
            .clone()
            .filter(|u| !u.trim().is_empty())
            .or_else(|| fetch_head_url(&self.dirs.common));
        let text = minimal_config(&self.dirs.common, url.as_deref());
        fs::write(&file, text)?;
        match url {
            Some(u) => self.log.push(format!(
                "No saved copy of .git/config: wrote a minimal one with origin = {u}. \
                 Other settings it had (extra remotes, hooks, aliases) are gone."
            )),
            None => self.log.push(
                "No saved copy of .git/config and no known origin URL: wrote a minimal one \
                 without a remote. Add it back with `git remote add origin <url>`."
                    .into(),
            ),
        }
        Ok(())
    }

    fn repair_packed_refs(&mut self) -> Result<()> {
        let file = self.dirs.common.join("packed-refs");
        let text = fs::read(&file).unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        let mut keep = String::new();
        let mut last_kept = false;
        let mut dropped = 0;
        for line in text.lines() {
            if line.starts_with('#') || line.is_empty() {
                continue; // the header's traits may no longer hold
            }
            let ok = packed_line_ok(line);
            if line.starts_with('^') {
                if ok && last_kept {
                    keep.push_str(line);
                    keep.push('\n');
                }
                continue;
            }
            last_kept = ok;
            if ok {
                keep.push_str(line);
                keep.push('\n');
            } else {
                dropped += 1;
            }
        }
        self.move_aside(&file)?;
        if !keep.is_empty() {
            fs::write(&file, &keep)?;
        }
        self.log.push(format!(
            "Rebuilt packed-refs from its readable lines ({dropped} unreadable dropped)."
        ));
        // Refs that only lived in the damaged lines: bring back what the
        // reflogs remember.
        let have: BTreeSet<String> = packed_refs(&self.dirs.common)
            .into_keys()
            .chain(
                loose_ref_files(&self.dirs.common)
                    .into_iter()
                    .map(|(n, _)| n),
            )
            .collect();
        let mut logs = Vec::new();
        walk_files(&self.dirs.common.join("logs/refs"), "refs", &mut logs);
        for (name, _) in logs {
            if have.contains(&name) || !is_ref_name(&name) {
                continue;
            }
            if let Some(oid) = self.reflog_tip(&self.dirs.common.join("logs").join(&name)) {
                let file = self.dirs.common.join(&name);
                if let Some(parent) = file.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&file, format!("{oid}\n"))?;
                self.log.push(format!(
                    "Restored {} at {} from its reflog.",
                    short_ref(&name),
                    &oid[..7]
                ));
            }
        }
        Ok(())
    }

    /// The newest commit id in a reflog that names an existing commit.
    fn reflog_tip(&self, log: &Path) -> Option<String> {
        let text = fs::read(log).ok()?;
        let text = String::from_utf8_lossy(&text);
        text.lines()
            .rev()
            .filter_map(|l| l.split(' ').nth(1))
            .filter(|oid| is_hex_oid(oid) && oid.bytes().any(|b| b != b'0'))
            .find(|oid| self.commit_exists(oid))
            .map(str::to_ascii_lowercase)
    }

    fn commit_exists(&self, oid: &str) -> bool {
        git_cmd(&self.root, ["cat-file", "-e", &format!("{oid}^{{commit}}")])
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn repair_ref(&mut self, file: &Path) -> Result<()> {
        let Ok(rel) = file.strip_prefix(&self.dirs.common) else {
            return Ok(());
        };
        let name = rel.to_string_lossy().replace('\\', "/");
        let shown = short_ref(&name).to_string();
        let from_log = self.reflog_tip(&self.dirs.common.join("logs").join(&name));
        self.move_aside(file)?;
        if let Some(oid) = from_log {
            fs::write(file, format!("{oid}\n"))?;
            self.log.push(format!(
                "Restored {shown} at {} from its reflog.",
                &oid[..7]
            ));
        } else if let Some(oid) = packed_refs(&self.dirs.common).get(&name) {
            self.log.push(format!(
                "Removed the damaged {shown}: its packed copy at {} shows through.",
                &oid[..oid.len().min(7)]
            ));
        } else {
            self.log.push(format!(
                "Couldn't restore {shown}: no reflog or packed copy remembers it \
                 (the damaged file is in the backup folder)."
            ));
        }
        Ok(())
    }

    /// Point a damaged `HEAD` (main or a worktree's) at a branch again.
    fn repair_head(&mut self, head: &Path, known: Option<&str>) -> Result<()> {
        let git_dir = head.parent().unwrap_or(&self.dirs.common).to_path_buf();
        let main = same_path(&git_dir, &self.dirs.git_dir);
        let mut branches = branches(&self.dirs.common);
        // Broken branch refs with a reflog come back right after this.
        for (name, _) in loose_ref_files(&self.dirs.common) {
            if let Some(b) = name.strip_prefix("refs/heads/")
                && !branches.contains_key(b)
                && let Some(oid) = last_reflog_oid(&self.dirs.common.join("logs").join(&name))
            {
                branches.insert(b.to_string(), oid);
            }
        }
        let checked_out = self.checked_out_elsewhere(&git_dir);
        let log = fs::read(git_dir.join("logs/HEAD")).unwrap_or_default();
        let log = String::from_utf8_lossy(&log).into_owned();
        let last = log.lines().rev().find_map(parse_reflog_line);

        // The branch the reflog last checked out; else a free branch at the
        // reflog's last commit (newest-updated first); else (main) the
        // default branch.
        let from_log = log
            .lines()
            .rev()
            .filter_map(parse_reflog_line)
            .find_map(|(_, msg)| {
                let to = msg
                    .strip_prefix("checkout: moving from ")?
                    .rsplit(" to ")
                    .next()?;
                Some(to.to_string())
            })
            .filter(|b| branches.contains_key(b) && !checked_out.contains(b));
        let at_tip = last.as_ref().and_then(|(oid, _)| {
            let admin_name = git_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned());
            branches
                .iter()
                .filter(|(b, o)| *o == oid && !checked_out.contains(*b))
                .max_by_key(|(b, _)| {
                    (
                        branch_log_time(&self.dirs.common, b),
                        admin_name.as_deref() == Some(b.as_str()),
                    )
                })
                .map(|(b, _)| b.clone())
        });
        let default = ["master", "main"]
            .into_iter()
            .find(|b| branches.contains_key(*b))
            .map(String::from)
            .or_else(|| branches.keys().next().cloned());
        let known = known
            .filter(|b| branches.contains_key(*b))
            .map(String::from);
        let pick = if main {
            // The default branch when HEAD's last commit is its tip.
            let default_at_tip = default.clone().filter(|d| {
                last.as_ref()
                    .is_none_or(|(oid, _)| branches.get(d) == Some(oid))
            });
            known.or(from_log).or(default_at_tip).or(at_tip).or(default)
        } else {
            known.or(from_log).or(at_tip)
        };
        let shown = self.show(head);
        self.move_aside(head)?;
        if let Some(b) = pick {
            fs::write(head, format!("ref: refs/heads/{b}\n"))?;
            self.log.push(format!("Pointed {shown} at branch {b}."));
        } else if let Some((oid, _)) = last {
            fs::write(head, format!("{oid}\n"))?;
            self.log.push(format!(
                "Pointed {shown} at commit {} (its last one; no branch matches).",
                &oid[..7]
            ));
        } else {
            fs::write(head, "ref: refs/heads/master\n")?;
            self.log.push(format!(
                "Pointed {shown} at master: no branch or history was found."
            ));
        }
        Ok(())
    }

    /// Branches the other HEADs (main and worktrees) have checked out.
    fn checked_out_elsewhere(&self, git_dir: &Path) -> BTreeSet<String> {
        let mut heads = vec![self.dirs.common.join("HEAD")];
        if let Ok(entries) = fs::read_dir(self.dirs.common.join("worktrees")) {
            heads.extend(entries.flatten().map(|e| e.path().join("HEAD")));
        }
        heads
            .into_iter()
            .filter(|h| h.parent().is_none_or(|p| !same_path(p, git_dir)))
            .filter_map(
                |h| match fs::read(&h).ok().and_then(|b| parse_ref_value(&b)) {
                    Some(RefValue::Symbolic(r)) => r.strip_prefix("refs/heads/").map(String::from),
                    _ => None,
                },
            )
            .collect()
    }

    /// Move a damaged index aside and rebuild it from `HEAD` with a mixed
    /// `git reset` (working-tree files are kept as they are).
    fn repair_index(&mut self, index: &Path) -> Result<()> {
        let git_dir = index.parent().unwrap_or(&self.dirs.common).to_path_buf();
        let worktree = if same_path(&git_dir, &self.dirs.git_dir) {
            self.root.clone()
        } else {
            match admin_worktree(&git_dir).filter(|w| w.is_dir()) {
                Some(w) => w,
                None => {
                    self.log.push(format!(
                        "Couldn't rebuild {}: its worktree folder is gone.",
                        self.show(index)
                    ));
                    return Ok(());
                }
            }
        };
        let shown = self.show(index);
        self.move_aside(index)?;
        let out = git_cmd(&worktree, ["reset", "-q"]).output()?;
        if out.status.success() {
            self.log.push(format!(
                "Rebuilt {shown} from HEAD (files on disk kept; anything that was staged \
                 is unstaged now)."
            ));
        } else {
            self.log.push(format!(
                "Rebuilding {shown} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(())
    }

    /// `git worktree repair` for the links in both directions.
    fn worktree_repair(&mut self) {
        // git takes an unreadable gitdir for one naming the entry itself
        // and writes that back: never let it near one.
        if let Some(admin) = unlinked_admins(&self.dirs.common).first() {
            self.log.push(format!(
                "Skipped git worktree repair: {} doesn't say where its worktree is, and \
                 no session's worktree points at it.",
                self.show(&admin.join("gitdir"))
            ));
            return;
        }
        let mut paths = Vec::new();
        if let Ok(entries) = fs::read_dir(self.dirs.common.join("worktrees")) {
            for admin in entries.flatten().map(|e| e.path()) {
                if let Some(wt) = admin_worktree(&admin).filter(|w| w.is_dir()) {
                    paths.push(wt);
                }
            }
        }
        paths.sort();
        let mut cmd = git_cmd(&self.root, ["worktree", "repair"]);
        cmd.args(&paths);
        match cmd.output() {
            Ok(out) => {
                let said = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                let said = said.trim();
                self.log.push(if said.is_empty() {
                    "Ran git worktree repair.".into()
                } else {
                    format!("Ran git worktree repair: {}", said.replace('\n', "; "))
                });
            }
            Err(e) => self
                .log
                .push(format!("Couldn't run git worktree repair: {e}")),
        }
    }
}

/// `(new oid, message)` of a reflog line
/// (`<old> <new> <name> <email> <time> <tz>\t<message>`).
fn parse_reflog_line(line: &str) -> Option<(String, String)> {
    let (head, msg) = line.split_once('\t').unwrap_or((line, ""));
    let new = head.split(' ').nth(1)?;
    (is_hex_oid(new) && new.bytes().any(|b| b != b'0'))
        .then(|| (new.to_ascii_lowercase(), msg.trim().to_string()))
}

/// When `branch`'s reflog last moved it (unix seconds; 0 without one).
fn branch_log_time(common: &Path, branch: &str) -> i64 {
    let Ok(text) = fs::read(common.join("logs/refs/heads").join(branch)) else {
        return 0;
    };
    String::from_utf8_lossy(&text)
        .lines()
        .next_back()
        .and_then(|l| {
            let head = l.split('\t').next()?;
            let mut it = head.rsplit(' ');
            let _tz = it.next()?;
            it.next()?.parse().ok()
        })
        .unwrap_or(0)
}

/// The newest commit id a reflog file records (unchecked).
fn last_reflog_oid(log: &Path) -> Option<String> {
    let text = fs::read(log).ok()?;
    String::from_utf8_lossy(&text)
        .lines()
        .rev()
        .find_map(parse_reflog_line)
        .map(|(oid, _)| oid)
}

/// The URL in `FETCH_HEAD` (`... branch 'x' of <url>`), the last remote
/// fetched from.
fn fetch_head_url(common: &Path) -> Option<String> {
    let text = fs::read(common.join("FETCH_HEAD")).ok()?;
    let text = String::from_utf8_lossy(&text);
    text.lines()
        .filter_map(|l| l.rsplit_once(" of "))
        .map(|(_, url)| url.trim().to_string())
        .find(|u| !u.is_empty() && !u.contains(char::is_whitespace))
}

/// A config to start the repo again: `core` settings for this platform,
/// `origin` when its URL is known, and the default branch tracking it.
fn minimal_config(common: &Path, origin: Option<&str>) -> String {
    let sha256 = branches(common).values().any(|o| o.len() == 64);
    let worktree_config = fs::read_dir(common.join("worktrees"))
        .is_ok_and(|mut d| d.any(|e| e.is_ok_and(|e| e.path().join("config.worktree").exists())));
    let mut s = String::from("[core]\n");
    s.push_str(&format!(
        "\trepositoryformatversion = {}\n",
        if sha256 || worktree_config { 1 } else { 0 }
    ));
    s.push_str(&format!("\tfilemode = {}\n", !cfg!(windows)));
    s.push_str("\tbare = false\n\tlogallrefupdates = true\n");
    if cfg!(windows) {
        s.push_str("\tsymlinks = false\n\tignorecase = true\n");
    }
    if cfg!(target_os = "macos") {
        s.push_str("\tignorecase = true\n\tprecomposeunicode = true\n");
    }
    if sha256 || worktree_config {
        s.push_str("[extensions]\n");
        if sha256 {
            s.push_str("\tobjectformat = sha256\n");
        }
        if worktree_config {
            s.push_str("\tworktreeConfig = true\n");
        }
    }
    if let Some(url) = origin {
        s.push_str(&format!(
            "[remote \"origin\"]\n\turl = {}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n",
            url.trim()
        ));
        let remote = remote_branches(common);
        for b in branches(common).keys() {
            if remote.contains(b) && !b.contains(['"', '\\']) {
                s.push_str(&format!(
                    "[branch \"{b}\"]\n\tremote = origin\n\tmerge = refs/heads/{b}\n"
                ));
            }
        }
    }
    s
}

/// Branch names `origin` has, from its remote-tracking refs.
fn remote_branches(common: &Path) -> BTreeSet<String> {
    packed_refs(common)
        .into_keys()
        .chain(loose_ref_files(common).into_iter().map(|(n, _)| n))
        .filter_map(|n| n.strip_prefix("refs/remotes/origin/").map(String::from))
        .filter(|b| b != "HEAD")
        .collect()
}

#[cfg(test)]
mod tests;
