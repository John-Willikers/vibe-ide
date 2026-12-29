//! Moving a project's folder somewhere else on the host (another folder,
//! another drive): copy it, check the copy, re-register the project there
//! under the same id. The original is kept until the user deletes it
//! ([`delete_old_copy`]), so a failed move never loses data.
//!
//! The caller takes [`ProjectManager::begin_move`] first (no new sessions
//! meanwhile) and then checks that the project has no live sessions: their
//! worktrees point into the original's git data.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use vibe_proto::ProjectInfo;

use crate::error::{CoreError, Result};
use crate::fsutil;
use crate::projects::ProjectManager;

/// Least time between two progress reports (the last one always goes).
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

/// A finished [`move_project`].
#[derive(Debug, Clone)]
pub struct Moved {
    /// The project at its new path.
    pub project: ProjectInfo,
    /// The original folder, still on disk.
    pub old_path: PathBuf,
    /// Its size in bytes.
    pub old_bytes: u64,
}

/// Copies the contents of folder `src` into the existing, empty folder
/// `dst`, calling the progress callback with the bytes copied so far.
pub type Copier<'a> = dyn FnMut(&Path, &Path, &mut dyn FnMut(u64)) -> io::Result<()> + 'a;

/// Move project `id` to `dest` (the new project folder: it must not exist,
/// its parent must, and it must be outside the projects root), reporting
/// `(copied, total)` bytes to `progress`. See the module docs.
pub fn move_project(
    projects: &ProjectManager,
    id: &str,
    dest: &Path,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<Moved> {
    move_project_with(projects, id, dest, progress, &mut copy_tree)
}

/// [`move_project`] with the copy done by `copy` (tests make it fail).
pub fn move_project_with(
    projects: &ProjectManager,
    id: &str,
    dest: &Path,
    progress: &mut dyn FnMut(u64, u64),
    copy: &mut Copier<'_>,
) -> Result<Moved> {
    let old = projects.path_of(id)?;
    let dest = check_dest(projects, &old, dest)?;
    let git = projects.git().clone();
    let repo = git.is_repo(&old);
    // An unborn HEAD (no commit yet) has nothing to compare.
    let head = repo.then(|| git.rev_parse(&old, "HEAD").ok()).flatten();
    let total = tree_size(&old)?;

    // create_dir (not _all) is the atomic "nothing there yet" check, and
    // tells us the folder is ours to remove on failure.
    fs::create_dir(&dest).map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => CoreError::AlreadyExists(dest.display().to_string()),
        _ => e.into(),
    })?;
    let undo = |e: CoreError| -> CoreError {
        let left = vibe_git::remove_dir_retrying(&dest);
        if !left.is_empty() {
            eprintln!(
                "vibed: could not remove the partial copy at {} ({} paths left)",
                dest.display(),
                left.len()
            );
        }
        e
    };

    progress(0, total);
    let mut last = Instant::now();
    let copied = copy(&old, &dest, &mut |done| {
        if last.elapsed() >= PROGRESS_EVERY {
            last = Instant::now();
            progress(done.min(total), total);
        }
    });
    if let Err(e) = copied {
        return Err(undo(CoreError::Io(io::Error::new(
            e.kind(),
            format!("copying {} to {}: {e}", old.display(), dest.display()),
        ))));
    }
    progress(total, total);

    if repo && let Err(why) = verify_copy(projects, &dest, head.as_deref()) {
        return Err(undo(CoreError::Invalid(format!(
            "the copy at {} doesn't check out: {why}; the project was left where it is",
            dest.display()
        ))));
    }
    let project = projects.relocate(id, &dest).map_err(undo)?;
    if repo && let Err(e) = git.prune_worktrees(&dest) {
        // Stale admin entries only cost a warning in `git worktree list`.
        eprintln!("vibed: git worktree prune in {}: {e}", dest.display());
    }
    Ok(Moved {
        project,
        old_path: old,
        old_bytes: total,
    })
}

/// Delete the folder project `id`'s last move left behind, and forget it.
/// Returns the folder deleted.
pub fn delete_old_copy(projects: &ProjectManager, id: &str) -> Result<PathBuf> {
    let old = projects
        .old_copy(id)
        .ok_or_else(|| CoreError::NotFound(format!("an old copy of project {id}")))?;
    // Never the project itself (e.g. moved back by hand and re-added).
    if projects
        .path_of(id)
        .is_ok_and(|p| fsutil::canonicalize(&p).ok() == fsutil::canonicalize(&old).ok())
    {
        projects.forget_old_copy(id)?;
        return Err(CoreError::Invalid(format!(
            "{} is the project's folder now, not an old copy",
            old.display()
        )));
    }
    let left = vibe_git::remove_dir_retrying(&old);
    if let Some(first) = left.first() {
        return Err(CoreError::Io(io::Error::other(format!(
            "could not delete {} ({} paths left, e.g. {}): close what has them open and try again",
            old.display(),
            left.len(),
            first.display()
        ))));
    }
    projects.forget_old_copy(id)?;
    Ok(old)
}

/// The absolute folder to move to: `dest` with its parent canonicalized.
fn check_dest(projects: &ProjectManager, old: &Path, dest: &Path) -> Result<PathBuf> {
    let bad = |reason: &str| CoreError::InvalidPath {
        path: dest.to_path_buf(),
        reason: reason.to_string(),
    };
    if !dest.is_absolute() {
        return Err(bad("use an absolute path"));
    }
    let (Some(parent), Some(Component::Normal(name))) =
        (dest.parent(), dest.components().next_back())
    else {
        return Err(bad("pick a folder to move the project into"));
    };
    let parent = fsutil::canonicalize(parent).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => bad("its parent folder doesn't exist"),
        _ => e.into(),
    })?;
    if !parent.is_dir() {
        return Err(bad("its parent is not a folder"));
    }
    let dest = parent.join(name);
    if fs::symlink_metadata(&dest).is_ok() {
        return Err(CoreError::AlreadyExists(dest.display().to_string()));
    }
    if dest.starts_with(projects.root()) {
        return Err(bad(
            "this is inside the projects root: pick a folder outside it",
        ));
    }
    let old = fsutil::canonicalize(old)?;
    if dest.starts_with(&old) {
        return Err(bad("this is inside the project itself"));
    }
    Ok(dest)
}

/// The copy is a working repo of its own at the same commit.
fn verify_copy(
    projects: &ProjectManager,
    dest: &Path,
    head: Option<&str>,
) -> std::result::Result<(), String> {
    let git = projects.git();
    // `git status` runs: the index and objects are readable.
    git.is_clean(dest)
        .map_err(|e| format!("git status failed: {e}"))?;
    // Its own repo, not one a parent folder happens to hold.
    let root = vibe_git::main_repo_root(dest).map_err(|e| e.to_string())?;
    let same = |a: &Path, b: &Path| fsutil::canonicalize(a).ok() == fsutil::canonicalize(b).ok();
    if !same(&root, dest) {
        return Err(format!("git finds the repository at {}", root.display()));
    }
    if let Some(head) = head {
        let now = git.rev_parse(dest, "HEAD").map_err(|e| e.to_string())?;
        if now != head {
            return Err(format!("HEAD is {now}, the original's is {head}"));
        }
    }
    Ok(())
}

/// Bytes in the files under `path` (links not followed).
pub fn tree_size(path: &Path) -> io::Result<u64> {
    let mut total = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                total += entry.metadata()?.len();
            }
        }
    }
    Ok(total)
}

/// The platform's copy of folder `src`'s contents into `dst`: robocopy on
/// Windows, [`copy_tree_std`] elsewhere.
pub fn copy_tree(src: &Path, dst: &Path, progress: &mut dyn FnMut(u64)) -> io::Result<()> {
    #[cfg(windows)]
    {
        robocopy(src, dst, progress)
    }
    #[cfg(not(windows))]
    {
        copy_tree_std(src, dst, progress)
    }
}

/// Recursive copy of folder `src`'s contents into the existing folder
/// `dst`: folders, files (permissions and modification times kept, so git
/// doesn't re-hash everything) and symlinks (as links).
pub fn copy_tree_std(src: &Path, dst: &Path, progress: &mut dyn FnMut(u64)) -> io::Result<()> {
    let mut done = 0;
    copy_dir(src, dst, &mut done, progress)
}

fn copy_dir(
    src: &Path,
    dst: &Path,
    done: &mut u64,
    progress: &mut dyn FnMut(u64),
) -> io::Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            fs::create_dir(&to)?;
            copy_dir(&from, &to, done, progress)?;
            if let Ok(meta) = entry.metadata() {
                // Best effort: folder modes (e.g. read-only) after filling it.
                let _ = fs::set_permissions(&to, meta.permissions());
            }
        } else if kind.is_symlink() {
            copy_link(&from, &to)?;
        } else {
            *done += fs::copy(&from, &to)?;
            if let Ok(modified) = entry.metadata().and_then(|m| m.modified()) {
                let _ = fs::File::options()
                    .write(true)
                    .open(&to)
                    .and_then(|f| f.set_modified(modified));
            }
            progress(*done);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn copy_link(from: &Path, to: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(fs::read_link(from)?, to)
}

#[cfg(windows)]
fn copy_link(from: &Path, to: &Path) -> io::Result<()> {
    let target = fs::read_link(from)?;
    if fs::metadata(from).is_ok_and(|m| m.is_dir()) {
        std::os::windows::fs::symlink_dir(target, to)
    } else {
        std::os::windows::fs::symlink_file(target, to)
    }
}

/// `robocopy src dst /E /COPY:DAT /R:1 /W:1`, progress from the sizes it
/// prints per file as it starts copying it.
#[cfg(windows)]
fn robocopy(src: &Path, dst: &Path, progress: &mut dyn FnMut(u64)) -> io::Result<()> {
    use std::io::{BufRead, BufReader};
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut child = Command::new("robocopy")
        .arg(src)
        .arg(dst)
        // /BYTES: plain sizes; /NP: no per-file percentages; /NDL /NJH:
        // no folder lines or header. File lines and the summary stay.
        .args([
            "/E",
            "/COPY:DAT",
            "/R:1",
            "/W:1",
            "/BYTES",
            "/NP",
            "/NDL",
            "/NJH",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    let mut done = 0u64;
    let mut tail: Vec<String> = Vec::new();
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).split(b'\n') {
            let line = String::from_utf8_lossy(&line?).trim_end().to_string();
            if let Some(bytes) = robocopy_file_bytes(&line) {
                done += bytes;
                progress(done);
            } else if !line.trim().is_empty() {
                tail.push(line);
                if tail.len() > 12 {
                    tail.remove(0);
                }
            }
        }
    }
    let status = child.wait()?;
    // Robocopy's exit code is a bit set: 8 and up means something failed.
    match status.code() {
        Some(c) if c < 8 => Ok(()),
        code => Err(io::Error::other(format!(
            "robocopy failed ({}): {}",
            code.map_or("killed".to_string(), |c| format!("exit {c}")),
            tail.join(" / ")
        ))),
    }
}

/// The size on a robocopy file line (`\t    New File  \t\t   12345\tC:\x`).
#[cfg(any(windows, test))]
fn robocopy_file_bytes(line: &str) -> Option<u64> {
    let mut fields = line.split('\t').map(str::trim).filter(|f| !f.is_empty());
    let class = fields.next()?;
    if !class
        .chars()
        .all(|c| c.is_ascii_alphabetic() || c == ' ' || c == '*')
    {
        return None;
    }
    let size = fields.next()?.parse().ok()?;
    // A path follows the size on a file line.
    fields.next()?;
    Some(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn robocopy_file_lines() {
        assert_eq!(
            robocopy_file_bytes("\t    New File  \t\t   12345\tC:\\src\\a.txt"),
            Some(12345)
        );
        assert_eq!(
            robocopy_file_bytes("\t    Newer     \t\t       0\tC:\\src\\b"),
            Some(0)
        );
        assert_eq!(robocopy_file_bytes("   Bytes :   100   100   0"), None);
        assert_eq!(robocopy_file_bytes(""), None);
        assert_eq!(
            robocopy_file_bytes("2026/12/29 10:00:00 ERROR 5 (0x00000005) Copying File C:\\x"),
            None
        );
    }

    #[test]
    fn std_copy_keeps_files_links_and_sizes() {
        let src = tempfile::TempDir::new().unwrap();
        let dst = tempfile::TempDir::new().unwrap();
        fs::create_dir_all(src.path().join("a/b")).unwrap();
        fs::write(src.path().join("a/b/f.txt"), b"hello").unwrap();
        fs::write(src.path().join("top"), vec![7u8; 1000]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("top", src.path().join("link")).unwrap();

        let mut seen = Vec::new();
        copy_tree_std(src.path(), dst.path(), &mut |n| seen.push(n)).unwrap();
        assert_eq!(fs::read(dst.path().join("a/b/f.txt")).unwrap(), b"hello");
        assert_eq!(seen.last(), Some(&1005));
        assert_eq!(tree_size(dst.path()).unwrap(), 1005);
        assert_eq!(tree_size(src.path()).unwrap(), 1005);
        #[cfg(unix)]
        assert_eq!(
            fs::read_link(dst.path().join("link")).unwrap(),
            Path::new("top")
        );
        let m = |p: &Path| fs::metadata(p).unwrap().modified().unwrap();
        assert_eq!(m(&src.path().join("top")), m(&dst.path().join("top")));
    }
}
