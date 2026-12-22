//! `fs/read_text_file` and `fs/write_text_file` for ACP agents, confined
//! to the session's worktree.
//!
//! ACP paths are absolute. A path is accepted only if, lexically
//! normalized, it lies inside the worktree (as configured or
//! canonicalized), not inside its `.git`, and resolving symlinks keeps it
//! there. Writes walk the parent directories one component at a time,
//! creating missing ones and never following a symlink, then open the file
//! with `O_NOFOLLOW` (existing files keep their permissions; on Windows a
//! symlink in the file's place is refused before opening). Same rules as
//! the daemon's `ReadFile` / `UploadFile`; the same check-then-use caveat
//! applies (the agent runs as the user anyway).

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use vibe_agent::hook::absolutize;

/// Largest file an agent may read through the client.
pub const MAX_READ: u64 = 16 * 1024 * 1024;
/// Largest file an agent may write through the client.
pub const MAX_WRITE: usize = 16 * 1024 * 1024;

/// `path` relative to `worktree` (`/`-free components), if it is inside
/// it and not in any `.git` (nested repositories' too). `Err` explains why not.
fn relative(worktree: &Path, path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!("path must be absolute: {}", path.display()));
    }
    let norm = absolutize(path, None);
    let mut roots = vec![absolutize(worktree, None)];
    if let Ok(c) = worktree.canonicalize() {
        roots.push(c);
    }
    let rel = roots
        .iter()
        .find_map(|r| norm.strip_prefix(r).ok().map(Path::to_path_buf))
        .ok_or_else(|| {
            format!(
                "{} is outside the session's worktree {}",
                path.display(),
                worktree.display()
            )
        })?;
    if rel.as_os_str().is_empty() {
        return Err(format!("{} is the worktree itself", path.display()));
    }
    if rel.components().any(|c| c.as_os_str() == ".git") {
        return Err(format!("{}: can't access .git", path.display()));
    }
    if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(format!("bad path {}", path.display()));
    }
    Ok(rel)
}

/// Read a text file (whole, or `limit` lines from 1-based `line`).
pub fn read_text(
    worktree: &Path,
    path: &Path,
    line: Option<u32>,
    limit: Option<u32>,
) -> Result<String, String> {
    let rel = relative(worktree, path)?;
    let root = worktree
        .canonicalize()
        .map_err(|e| format!("{}: {e}", worktree.display()))?;
    let full = root
        .join(&rel)
        .canonicalize()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !full.starts_with(&root) {
        return Err(format!(
            "{} resolves outside the session's worktree",
            path.display()
        ));
    }
    let f = fs::File::open(&full).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    f.take(MAX_READ + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() as u64 > MAX_READ {
        return Err(format!(
            "{} is larger than {MAX_READ} bytes",
            path.display()
        ));
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if line.is_none() && limit.is_none() {
        return Ok(text);
    }
    let skip = line.map_or(0, |l| l.saturating_sub(1) as usize);
    let take = limit.map_or(usize::MAX, |l| l as usize);
    Ok(text.split_inclusive('\n').skip(skip).take(take).collect())
}

/// Write `content` to the file, creating missing parent directories.
pub fn write_text(worktree: &Path, path: &Path, content: &str) -> Result<(), String> {
    if content.len() > MAX_WRITE {
        return Err(format!("content larger than {MAX_WRITE} bytes"));
    }
    let rel = relative(worktree, path)?;
    let mut parent = worktree
        .canonicalize()
        .map_err(|e| format!("{}: {e}", worktree.display()))?;
    let name = rel.file_name().expect("normal components").to_owned();
    for c in rel.parent().unwrap_or(Path::new("")).components() {
        let Component::Normal(part) = c else {
            continue;
        };
        parent.push(part);
        let meta = match fs::symlink_metadata(&parent) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&parent) {
                    Ok(()) => continue,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(format!("{}: {e}", path.display())),
                }
                fs::symlink_metadata(&parent).map_err(|e| format!("{}: {e}", path.display()))?
            }
            other => other.map_err(|e| format!("{}: {e}", path.display()))?,
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "{}: {} is not a plain directory",
                path.display(),
                part.to_string_lossy()
            ));
        }
    }
    let target = parent.join(name);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW).mode(0o644);
    }
    #[cfg(windows)]
    if fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("{}: is a symlink", path.display()));
    }
    let mut f = opts
        .open(&target)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    f.write_all(content.as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_write_inside_only() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("wt");
        fs::create_dir(&wt).unwrap();
        write_text(&wt, &wt.join("a/b/c.txt"), "one\ntwo\nthree\n").unwrap();
        assert_eq!(
            read_text(&wt, &wt.join("a/b/c.txt"), None, None).unwrap(),
            "one\ntwo\nthree\n"
        );
        assert_eq!(
            read_text(&wt, &wt.join("a/b/c.txt"), Some(2), Some(1)).unwrap(),
            "two\n"
        );
        assert_eq!(
            read_text(&wt, &wt.join("a/./b/../b/c.txt"), Some(3), None).unwrap(),
            "three\n"
        );
        // Outside, relative, .git, `..` escapes.
        for bad in [
            dir.path().join("x.txt"),
            wt.join("../x.txt"),
            wt.join(".git/config"),
            wt.join("sub/.git/config"),
            PathBuf::from("rel.txt"),
            wt.clone(),
        ] {
            assert!(write_text(&wt, &bad, "x").is_err(), "{}", bad.display());
            assert!(read_text(&wt, &bad, None, None).is_err());
        }
        assert!(!dir.path().join("x.txt").exists());
        // Symlinks out are refused (unix: creating them on Windows needs
        // a privilege).
        #[cfg(unix)]
        {
            let outside = dir.path().join("outside");
            fs::create_dir(&outside).unwrap();
            fs::write(outside.join("secret"), "s").unwrap();
            std::os::unix::fs::symlink(&outside, wt.join("link")).unwrap();
            assert!(read_text(&wt, &wt.join("link/secret"), None, None).is_err());
            assert!(write_text(&wt, &wt.join("link/new"), "x").is_err());
            assert!(!outside.join("new").exists());
            std::os::unix::fs::symlink(outside.join("secret"), wt.join("filelink")).unwrap();
            assert!(write_text(&wt, &wt.join("filelink"), "x").is_err());
            assert_eq!(fs::read_to_string(outside.join("secret")).unwrap(), "s");
        }
    }

    #[cfg(unix)]
    #[test]
    fn existing_file_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("run.sh");
        fs::write(&f, "old").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
        write_text(dir.path(), &f, "new").unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), "new");
        assert_eq!(
            fs::metadata(&f).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }
}
