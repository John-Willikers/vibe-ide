//! `ListDir` / `ReadFile` / `UploadFile` and the file edits (`WriteFile`,
//! `CreatePath`, `RenamePath`, `DeletePath`): access below a project or
//! session root. [`browse_host`] (`BrowseHost`) is the exception: it lists
//! any folder, for the "Add existing folder" browser.
//!
//! Paths from the client are relative to the root. After joining, the result
//! is canonicalized (resolving `..` and symlinks) and must still be inside the
//! canonical root, so neither `..` nor a symlink can escape it.
//!
//! Known limitations (accepted for Phase 1; the peer is the same uid anyway):
//! - Check-then-use race: a path component swapped for a symlink between
//!   `canonicalize` and `open`/`read_dir` could still point outside the
//!   root. Closing it needs `openat2(RESOLVE_BENEATH)` or a component-wise
//!   `O_NOFOLLOW` walk.
//! - A symlink inside the root that points at a *missing* target outside it
//!   reports `NotFound` rather than `InvalidRequest`, revealing that the
//!   target doesn't exist. `..` escapes are rejected lexically first, so
//!   they never reveal anything.

use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use vibe_proto::{DirEntry, ErrorCode, HostDirEntry, ServerMsg};

/// Largest file `ReadFile` returns.
pub const MAX_READ_FILE: u64 = 8 * 1024 * 1024;
/// Largest file `UploadFile` writes.
pub const MAX_UPLOAD_FILE: usize = vibe_proto::attach::MAX_ATTACHMENT;
/// How much of a file is scanned for NUL bytes to decide `is_binary`.
pub const BINARY_SNIFF: usize = 8 * 1024;
/// Never listed.
const HIDDEN: &[&str] = &[".git"];

/// A failed file operation, ready for `ServerMsg::Error`.
#[derive(Debug)]
pub struct FileError {
    pub code: ErrorCode,
    pub message: String,
}

impl FileError {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn io(path: &str, e: io::Error) -> Self {
        let code = if e.kind() == io::ErrorKind::NotFound {
            ErrorCode::NotFound
        } else {
            ErrorCode::Io
        };
        Self::new(code, format!("{path}: {e}"))
    }
}

/// Resolve `rel` (relative, `""` = the root itself) inside `root`.
pub fn resolve(root: &Path, rel: &str) -> Result<PathBuf, FileError> {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute()
        || rel_path
            .components()
            .any(|c| matches!(c, Component::Prefix(_)))
    {
        return Err(FileError::new(
            ErrorCode::InvalidRequest,
            format!("path must be relative: {rel}"),
        ));
    }
    // Lexical check first, so probing outside the root can't tell existing
    // from missing paths apart.
    let mut depth = 0usize;
    for c in rel_path.components() {
        match c {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth = depth.checked_sub(1).ok_or_else(|| {
                    FileError::new(
                        ErrorCode::InvalidRequest,
                        format!("path escapes the root: {rel}"),
                    )
                })?;
            }
            Component::RootDir | Component::Prefix(_) => unreachable!("checked above"),
        }
    }
    // Then canonicalize, which also catches symlinks pointing outside.
    let root = root
        .canonicalize()
        .map_err(|e| FileError::io(&root.display().to_string(), e))?;
    let full = root
        .join(rel_path)
        .canonicalize()
        .map_err(|e| FileError::io(rel, e))?;
    if !full.starts_with(&root) {
        return Err(FileError::new(
            ErrorCode::InvalidRequest,
            format!("path escapes the root: {rel}"),
        ));
    }
    Ok(full)
}

/// Entries of `rel`, directories first, then by name. `.git` and names that
/// aren't valid UTF-8 are skipped.
pub fn list_dir(root: &Path, rel: &str) -> Result<Vec<DirEntry>, FileError> {
    let dir = resolve(root, rel)?;
    let read = fs::read_dir(&dir).map_err(|e| FileError::io(rel, e))?;
    let mut entries = Vec::new();
    for entry in read {
        let entry = entry.map_err(|e| FileError::io(rel, e))?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if HIDDEN.contains(&name.as_str()) {
            continue;
        }
        // Follow symlinks for the kind/size; fall back to the link itself
        // when it dangles.
        let meta = match fs::metadata(entry.path()) {
            Ok(m) => m,
            Err(_) => match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue, // vanished meanwhile
            },
        };
        let is_dir = meta.is_dir();
        entries.push(DirEntry {
            name,
            is_dir,
            size: if is_dir { 0 } else { meta.len() },
        });
    }
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
    Ok(entries)
}

/// `BrowseHost`: list any folder on this host (`None` = the home folder),
/// with no root restriction: the daemon runs as the user, so this shows
/// nothing they can't already see. A leading `~` is the home folder.
/// Folders first, then by name; hidden entries are kept (the GUI decides).
/// Paths come back canonical and without Windows' `\\?\` prefix.
pub fn browse_host(path: Option<&str>) -> Result<ServerMsg, FileError> {
    let home = || {
        crate::platform::home_dir()
            .ok_or_else(|| FileError::new(ErrorCode::NotFound, "this host has no home folder set"))
    };
    let wanted = match path.map(str::trim).filter(|p| !p.is_empty()) {
        None => home()?,
        Some("~") => home()?,
        Some(p) => match p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
            Some(rest) => home()?.join(rest),
            None => PathBuf::from(p),
        },
    };
    let shown = wanted.display().to_string();
    if !wanted.is_absolute() {
        return Err(FileError::new(
            ErrorCode::InvalidRequest,
            format!("not an absolute path: {shown}"),
        ));
    }
    let dir = crate::platform::canonical(&wanted).map_err(|e| FileError::io(&shown, e))?;
    if !dir.is_dir() {
        return Err(FileError::new(
            ErrorCode::InvalidRequest,
            format!("not a folder: {shown}"),
        ));
    }
    let read = fs::read_dir(&dir).map_err(|e| FileError::io(&shown, e))?;
    let mut entries = Vec::new();
    for entry in read {
        let Ok(entry) = entry else { continue };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        // Follow symlinks for the kind/size; fall back to the link itself
        // when it dangles.
        let meta = match fs::metadata(entry.path()) {
            Ok(m) => m,
            Err(_) => match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue, // vanished meanwhile
            },
        };
        let is_dir = meta.is_dir();
        entries.push(HostDirEntry {
            is_git_repo: is_dir && fs::symlink_metadata(entry.path().join(".git")).is_ok(),
            name,
            is_dir,
            size: if is_dir { 0 } else { meta.len() },
        });
    }
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
    Ok(ServerMsg::HostDirListing {
        parent: dir.parent().map(|p| p.display().to_string()),
        path: dir.display().to_string(),
        roots: host_roots(),
        entries,
    })
}

/// The filesystem roots: the drives that exist on Windows, `/` elsewhere.
fn host_roots() -> Vec<String> {
    if cfg!(windows) {
        (b'A'..=b'Z')
            .map(|d| format!("{}:\\", d as char))
            .filter(|r| Path::new(r).exists())
            .collect()
    } else {
        vec!["/".into()]
    }
}

/// Contents of the file `rel` and whether it looks binary.
pub fn read_file(root: &Path, rel: &str) -> Result<(Vec<u8>, bool), FileError> {
    let path = resolve(root, rel)?;
    let is_dir = || FileError::new(ErrorCode::InvalidRequest, format!("{rel} is a directory"));
    // Windows can't open a directory as a file at all.
    let file = fs::File::open(&path).map_err(|e| {
        if path.is_dir() {
            is_dir()
        } else {
            FileError::io(rel, e)
        }
    })?;
    let meta = file.metadata().map_err(|e| FileError::io(rel, e))?;
    if meta.is_dir() {
        return Err(is_dir());
    }
    let too_large = || {
        FileError::new(
            ErrorCode::InvalidRequest,
            format!("{rel} is larger than {MAX_READ_FILE} bytes"),
        )
    };
    if meta.len() > MAX_READ_FILE {
        return Err(too_large());
    }
    // Read through a cap too, in case the file grew since `metadata`.
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_READ_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| FileError::io(rel, e))?;
    if bytes.len() as u64 > MAX_READ_FILE {
        return Err(too_large());
    }
    let is_binary = bytes[..bytes.len().min(BINARY_SNIFF)].contains(&0);
    Ok((bytes, is_binary))
}

/// Write `bytes` to the file `rel` (replacing it), creating missing
/// parent directories. No component may be a symlink or `..`, and the
/// file itself may not be a symlink or a directory. Written to a temp file
/// and renamed into place.
pub fn write_file(root: &Path, rel: &str, bytes: &[u8]) -> Result<(), FileError> {
    write_file_checked(root, rel, bytes, None)
}

/// [`write_file`], refused with `Conflict` when `expected_sha` is given
/// and the file isn't there with that (lowercase hex sha256) content.
pub fn write_file_checked(
    root: &Path,
    rel: &str,
    bytes: &[u8],
    expected_sha: Option<&str>,
) -> Result<(), FileError> {
    if bytes.len() > MAX_UPLOAD_FILE {
        return Err(FileError::new(
            ErrorCode::InvalidRequest,
            format!("file larger than {MAX_UPLOAD_FILE} bytes"),
        ));
    }
    let target = writable_path(root, rel, true)?;
    let meta = fs::symlink_metadata(&target).ok();
    if let Some(meta) = &meta
        && !meta.is_file()
    {
        return Err(FileError::new(
            ErrorCode::InvalidRequest,
            format!("{rel} exists and is not a regular file"),
        ));
    }
    if let Some(want) = expected_sha {
        let current = match meta {
            Some(_) => Some(sha256_hex(
                &fs::read(&target).map_err(|e| FileError::io(rel, e))?,
            )),
            None => None,
        };
        if current.as_deref() != Some(want) {
            return Err(FileError::new(
                ErrorCode::Conflict,
                match current {
                    Some(_) => format!("{rel} changed on disk"),
                    None => format!("{rel} was deleted on disk"),
                },
            ));
        }
    }
    let parent = target.parent().expect("a joined file path has a parent");
    let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|e| FileError::io(rel, e))?;
    io::Write::write_all(&mut tmp, bytes).map_err(|e| FileError::io(rel, e))?;
    tmp.persist(&target)
        .map_err(|e| FileError::io(rel, e.error))?;
    Ok(())
}

/// Create an empty file, or a directory when `dir`, at `rel` (and its
/// missing parents). `AlreadyExists` if something is there.
pub fn create_path(root: &Path, rel: &str, dir: bool) -> Result<(), FileError> {
    let target = writable_path(root, rel, true)?;
    let made = if dir {
        fs::create_dir(&target)
    } else {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map(drop)
    };
    made.map_err(|e| exists_or_io(rel, e))
}

/// Rename or move `from` to `to` (creating `to`'s missing parents). A
/// symlink is moved as the link itself. `AlreadyExists` if `to` exists.
pub fn rename_path(root: &Path, from: &str, to: &str) -> Result<(), FileError> {
    let source = writable_path(root, from, false)?;
    fs::symlink_metadata(&source).map_err(|e| FileError::io(from, e))?;
    let from_parts: Vec<_> = Path::new(from).components().collect();
    if Path::new(to)
        .components()
        .collect::<Vec<_>>()
        .starts_with(&from_parts)
    {
        return Err(FileError::new(
            ErrorCode::InvalidRequest,
            format!("can't move {from} into itself"),
        ));
    }
    let target = writable_path(root, to, true)?;
    if fs::symlink_metadata(&target).is_ok() {
        return Err(FileError::new(
            ErrorCode::AlreadyExists,
            format!("{to} already exists"),
        ));
    }
    fs::rename(&source, &target).map_err(|e| FileError::io(from, e))
}

/// Delete the file (or symlink) `rel`, or the directory `rel` with
/// everything in it.
pub fn delete_path(root: &Path, rel: &str) -> Result<(), FileError> {
    let target = writable_path(root, rel, false)?;
    let meta = fs::symlink_metadata(&target).map_err(|e| FileError::io(rel, e))?;
    if meta.is_dir() {
        fs::remove_dir_all(&target)
    } else {
        fs::remove_file(&target)
    }
    .map_err(|e| FileError::io(rel, e))
}

/// Where an edit of `rel` lands: `rel` must name something below the root
/// (not the root itself), with only plain components and nothing inside
/// `.git`. Its parents are walked one component at a time, never through
/// a symlink, so nothing outside the root is touched; missing ones are
/// created when `create_parents`, else they are `NotFound`. The last
/// component is not checked: it may be missing, or be a symlink (the edit
/// then acts on the link, not its target).
fn writable_path(root: &Path, rel: &str, create_parents: bool) -> Result<PathBuf, FileError> {
    let rel_path = Path::new(rel);
    if rel_path
        .components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(FileError::new(
            ErrorCode::InvalidRequest,
            format!("path must be relative, without `..`: {rel}"),
        ));
    }
    let name = match rel_path.components().next_back() {
        Some(Component::Normal(name)) => name,
        _ => {
            return Err(FileError::new(
                ErrorCode::InvalidRequest,
                format!("not a path below the root: {rel:?}"),
            ));
        }
    };
    if HIDDEN
        .iter()
        .any(|h| rel_path.components().any(|c| c.as_os_str() == *h))
    {
        return Err(FileError::new(
            ErrorCode::InvalidRequest,
            format!("can't write inside .git: {rel}"),
        ));
    }
    let mut parent = root
        .canonicalize()
        .map_err(|e| FileError::io(&root.display().to_string(), e))?;
    for c in rel_path.parent().unwrap_or(Path::new("")).components() {
        let Component::Normal(part) = c else {
            continue;
        };
        parent.push(part);
        let meta = match fs::symlink_metadata(&parent) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && create_parents => {
                match fs::create_dir(&parent) {
                    Ok(()) => continue,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(FileError::io(rel, e)),
                }
                fs::symlink_metadata(&parent).map_err(|e| FileError::io(rel, e))?
            }
            other => other.map_err(|e| FileError::io(rel, e))?,
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(FileError::new(
                ErrorCode::InvalidRequest,
                format!("{rel}: {} is not a plain directory", part.to_string_lossy()),
            ));
        }
    }
    Ok(parent.join(name))
}

fn exists_or_io(rel: &str, e: io::Error) -> FileError {
    if e.kind() == io::ErrorKind::AlreadyExists {
        FileError::new(ErrorCode::AlreadyExists, format!("{rel} already exists"))
    } else {
        FileError::io(rel, e)
    }
}

/// Lowercase hex sha256 of `bytes` (what `WriteFile.expected_sha` holds).
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Where session uploads (chat attachments) may go, the longest attachment
/// name, and the name rule (control characters dropped, separators made
/// `_`, no leading dots, length capped): shared with the clients and the
/// plan store.
pub use vibe_proto::attach::{ATTACHMENTS_DIR, MAX_ATTACHMENT_NAME, sanitize_attachment_name};

/// The path a session-scope upload of `rel` is written to: it must be
/// `.vibe/attachments/<name>`, and `<name>` is sanitized (see
/// [`sanitize_attachment_name`]; a clean name is kept as is).
pub fn attachment_upload_path(rel: &str) -> Result<String, FileError> {
    let name = rel
        .strip_prefix(ATTACHMENTS_DIR)
        .and_then(|r| r.strip_prefix('/'))
        .filter(|n| !n.is_empty() && !n.contains('/'))
        .ok_or_else(|| {
            FileError::new(
                ErrorCode::InvalidRequest,
                format!("session uploads go to {ATTACHMENTS_DIR}/<name>, not {rel}"),
            )
        })?;
    Ok(format!(
        "{ATTACHMENTS_DIR}/{}",
        sanitize_attachment_name(name)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Symlinks: creating them on Windows needs a privilege.
    #[cfg(unix)]
    #[test]
    fn resolve_rejects_escapes() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("sub")).unwrap();
        assert!(resolve(root.path(), "").is_ok());
        assert!(resolve(root.path(), "sub/..").is_ok());
        for bad in ["..", "../", "sub/../..", "/etc", "../nonexistent"] {
            let e = resolve(root.path(), bad).unwrap_err();
            assert_eq!(e.code, ErrorCode::InvalidRequest, "{bad}");
        }
        std::os::unix::fs::symlink("/", root.path().join("out")).unwrap();
        let e = resolve(root.path(), "out/etc").unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidRequest);
        let e = resolve(root.path(), "missing").unwrap_err();
        assert_eq!(e.code, ErrorCode::NotFound);
    }

    fn browse(path: Option<&str>) -> (String, Option<String>, Vec<String>, Vec<HostDirEntry>) {
        match browse_host(path).unwrap() {
            ServerMsg::HostDirListing {
                path,
                parent,
                roots,
                entries,
            } => (path, parent, roots, entries),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn browse_host_defaults_to_home() {
        let home = crate::platform::canonical(&crate::platform::home_dir().unwrap()).unwrap();
        let (path, parent, roots, _) = browse(None);
        assert_eq!(path, home.display().to_string());
        assert_eq!(parent, home.parent().map(|p| p.display().to_string()));
        assert!(!roots.is_empty());
        assert_eq!(browse(Some("~")).0, path);
        assert_eq!(browse(Some("  ")).0, path);
    }

    #[test]
    fn browse_host_root_has_no_parent() {
        let root = std::env::temp_dir()
            .ancestors()
            .last()
            .unwrap()
            .to_path_buf();
        let (path, parent, roots, entries) = browse(Some(&root.display().to_string()));
        assert_eq!(parent, None, "{path}");
        assert!(roots.contains(&path), "{roots:?} {path}");
        assert!(!entries.is_empty());
        #[cfg(unix)]
        assert_eq!(roots, vec!["/".to_string()]);
    }

    #[test]
    fn browse_host_sorts_shows_hidden_and_marks_repos() {
        let root = tempfile::tempdir().unwrap();
        for d in ["zdir", "Adir", "repo/.git", ".hidden", "notrepo/sub/.git"] {
            fs::create_dir_all(root.path().join(d)).unwrap();
        }
        fs::create_dir(root.path().join("worktree")).unwrap();
        // A worktree's `.git` is a file.
        fs::write(root.path().join("worktree/.git"), "gitdir: x").unwrap();
        fs::write(root.path().join("b.txt"), "hello").unwrap();
        fs::write(root.path().join(".env"), "").unwrap();
        let (path, parent, _, entries) = browse(Some(&root.path().display().to_string()));
        let canon = crate::platform::canonical(root.path()).unwrap();
        assert_eq!(path, canon.display().to_string());
        assert!(!path.starts_with(r"\\?\"), "{path}");
        assert_eq!(parent, canon.parent().map(|p| p.display().to_string()));
        let got: Vec<(&str, bool, bool)> = entries
            .iter()
            .map(|e| (e.name.as_str(), e.is_dir, e.is_git_repo))
            .collect();
        assert_eq!(
            got,
            vec![
                (".hidden", true, false),
                ("Adir", true, false),
                ("notrepo", true, false),
                ("repo", true, true),
                ("worktree", true, true),
                ("zdir", true, false),
                (".env", false, false),
                ("b.txt", false, false),
            ]
        );
        assert_eq!(entries.iter().find(|e| e.name == "b.txt").unwrap().size, 5);
        // `..` is normalized away.
        let up = browse(Some(
            &root.path().join("zdir").join("..").display().to_string(),
        ));
        assert_eq!(up.0, path);
    }

    #[test]
    fn browse_host_rejects_missing_files_and_relative_paths() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("f.txt"), "x").unwrap();
        let missing = root.path().join("nope").display().to_string();
        let e = browse_host(Some(&missing)).unwrap_err();
        assert_eq!(e.code, ErrorCode::NotFound);
        assert!(e.message.contains("nope"), "{}", e.message);
        let file = root.path().join("f.txt").display().to_string();
        let e = browse_host(Some(&file)).unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidRequest);
        assert!(e.message.contains("not a folder"), "{}", e.message);
        let e = browse_host(Some("relative/dir")).unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidRequest);
    }

    #[cfg(unix)]
    #[test]
    fn browse_host_reports_unreadable_folders() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let locked = root.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let result = browse_host(Some(&locked.display().to_string()));
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        // Root can read anything.
        if let Err(e) = result {
            assert_eq!(e.code, ErrorCode::Io);
            assert!(e.message.contains("locked"), "{}", e.message);
        }
    }

    #[test]
    fn list_dir_sorts_dirs_first_and_hides_git() {
        let root = tempfile::tempdir().unwrap();
        for d in ["zdir", "adir", ".git"] {
            fs::create_dir(root.path().join(d)).unwrap();
        }
        fs::write(root.path().join("b.txt"), "12345").unwrap();
        fs::write(root.path().join("a.txt"), "").unwrap();
        let names: Vec<_> = list_dir(root.path(), "")
            .unwrap()
            .into_iter()
            .map(|e| (e.name, e.is_dir, e.size))
            .collect();
        assert_eq!(
            names,
            vec![
                ("adir".into(), true, 0),
                ("zdir".into(), true, 0),
                ("a.txt".into(), false, 0),
                ("b.txt".into(), false, 5),
            ]
        );
    }

    #[test]
    fn read_file_detects_binary_and_size_cap() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("t"), "text").unwrap();
        fs::write(root.path().join("b"), b"a\0b").unwrap();
        assert_eq!(
            read_file(root.path(), "t").unwrap(),
            (b"text".to_vec(), false)
        );
        assert!(read_file(root.path(), "b").unwrap().1);
        let big = fs::File::create(root.path().join("big")).unwrap();
        big.set_len(MAX_READ_FILE + 1).unwrap();
        let e = read_file(root.path(), "big").unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidRequest);
        let e = read_file(root.path(), "").unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidRequest);
    }

    // Symlinks: creating them on Windows needs a privilege.
    #[cfg(unix)]
    #[test]
    fn write_file_creates_parents_and_stays_inside() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_file(root, ".vibe/attachments/a.txt", b"hi").unwrap();
        assert_eq!(
            fs::read(root.join(".vibe/attachments/a.txt")).unwrap(),
            b"hi"
        );
        write_file(root, ".vibe/attachments/a.txt", b"again").unwrap();
        assert_eq!(
            fs::read(root.join(".vibe/attachments/a.txt")).unwrap(),
            b"again"
        );
        for bad in ["../x", "/etc/x", "a/../../x", ".git/config", "", "dir/.."] {
            assert_eq!(
                write_file(root, bad, b"x").unwrap_err().code,
                ErrorCode::InvalidRequest,
                "{bad}"
            );
        }
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("link")).unwrap();
        assert_eq!(
            write_file(root, "link/x", b"x").unwrap_err().code,
            ErrorCode::InvalidRequest
        );
        assert!(!outside.path().join("x").exists());
        let big = vec![0u8; MAX_UPLOAD_FILE + 1];
        assert!(write_file(root, "big", &big).is_err());
    }

    // Symlinks: creating them on Windows needs a privilege.
    #[cfg(unix)]
    #[test]
    fn write_file_never_creates_through_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir(&root).unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        // A symlinked directory inside the root pointing outside, with the
        // rest of the path missing: nothing may be created out there.
        std::os::unix::fs::symlink(&outside, root.join(".vibe")).unwrap();
        let e = write_file(&root, ".vibe/attachments/a.txt", b"x").unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidRequest);
        assert!(!outside.join("attachments").exists());
        // A symlink as the file itself.
        fs::create_dir(root.join("d")).unwrap();
        std::os::unix::fs::symlink(outside.join("t"), root.join("d/f")).unwrap();
        assert!(write_file(&root, "d/f", b"x").is_err());
        assert!(!outside.join("t").exists());
        // A file where a directory should be.
        fs::write(root.join("plain"), b"").unwrap();
        assert!(write_file(&root, "plain/x", b"x").is_err());
    }

    #[test]
    fn attachment_paths_and_names() {
        assert_eq!(
            attachment_upload_path(".vibe/attachments/k3-shot 1.png").unwrap(),
            ".vibe/attachments/k3-shot 1.png"
        );
        for bad in [
            "notes.txt",
            ".vibe/other/x",
            ".vibe/attachments/",
            ".vibe/attachments/a/b",
            ".vibe/attachmentsX/a",
        ] {
            assert!(attachment_upload_path(bad).is_err(), "{bad}");
        }
        assert_eq!(
            attachment_upload_path(".vibe/attachments/..").unwrap(),
            ".vibe/attachments/attachment"
        );
        assert_eq!(sanitize_attachment_name("a\nb\r\tc.txt"), "abc.txt");
        assert_eq!(sanitize_attachment_name("..\\x"), "_x");
        assert_eq!(sanitize_attachment_name(".env"), "env");
        let long = format!("{}.tar.gz", "é".repeat(300));
        let s = sanitize_attachment_name(&long);
        assert!(s.len() <= MAX_ATTACHMENT_NAME, "{}", s.len());
        assert!(s.ends_with(".gz"));
        assert_eq!(sanitize_attachment_name(&s), s, "idempotent");
    }

    #[test]
    fn write_file_checked_refuses_stale_writes() {
        let root = tempfile::tempdir().unwrap();
        let r = root.path();
        fs::write(r.join("a.txt"), "one").unwrap();
        let sha = sha256_hex(b"one");
        write_file_checked(r, "a.txt", b"two", Some(&sha)).unwrap();
        assert_eq!(fs::read(r.join("a.txt")).unwrap(), b"two");
        // The client still thinks it's "one": refused, nothing written.
        let e = write_file_checked(r, "a.txt", b"three", Some(&sha)).unwrap_err();
        assert_eq!(e.code, ErrorCode::Conflict);
        assert_eq!(fs::read(r.join("a.txt")).unwrap(), b"two");
        let e = write_file_checked(r, "gone.txt", b"x", Some(&sha)).unwrap_err();
        assert_eq!(e.code, ErrorCode::Conflict);
        assert!(!r.join("gone.txt").exists());
        write_file_checked(r, "a.txt", b"four", None).unwrap();
        assert_eq!(fs::read(r.join("a.txt")).unwrap(), b"four");
    }

    #[test]
    fn create_rename_delete() {
        let root = tempfile::tempdir().unwrap();
        let r = root.path();
        create_path(r, "docs/notes", true).unwrap();
        assert!(r.join("docs/notes").is_dir());
        create_path(r, "docs/notes/todo.md", false).unwrap();
        assert_eq!(fs::read(r.join("docs/notes/todo.md")).unwrap(), b"");
        for (path, dir) in [("docs/notes", true), ("docs/notes/todo.md", false)] {
            let e = create_path(r, path, dir).unwrap_err();
            assert_eq!(e.code, ErrorCode::AlreadyExists, "{path}");
        }

        rename_path(r, "docs/notes/todo.md", "plans/todo.md").unwrap();
        assert!(r.join("plans/todo.md").is_file());
        assert!(!r.join("docs/notes/todo.md").exists());
        fs::write(r.join("b.md"), "b").unwrap();
        let e = rename_path(r, "b.md", "plans/todo.md").unwrap_err();
        assert_eq!(e.code, ErrorCode::AlreadyExists);
        let e = rename_path(r, "docs", "docs/inner").unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidRequest);
        let e = rename_path(r, "missing", "x").unwrap_err();
        assert_eq!(e.code, ErrorCode::NotFound);

        delete_path(r, "docs").unwrap();
        assert!(!r.join("docs").exists());
        delete_path(r, "b.md").unwrap();
        assert!(!r.join("b.md").exists());
        let e = delete_path(r, "b.md").unwrap_err();
        assert_eq!(e.code, ErrorCode::NotFound);
    }

    // Symlinks: creating them on Windows needs a privilege.
    #[cfg(unix)]
    #[test]
    fn edits_stay_inside_the_root() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let r = root.path();
        fs::create_dir(r.join(".git")).unwrap();
        fs::write(r.join(".git/HEAD"), "ref").unwrap();
        fs::write(outside.path().join("keep.txt"), "keep").unwrap();
        std::os::unix::fs::symlink(outside.path(), r.join("out")).unwrap();
        for bad in [
            "",
            ".",
            "..",
            "../x",
            "a/../../x",
            "/etc/x",
            ".git/HEAD",
            ".git",
        ] {
            let e = delete_path(r, bad).unwrap_err();
            assert_eq!(e.code, ErrorCode::InvalidRequest, "delete {bad:?}");
            let e = create_path(r, bad, false).unwrap_err();
            assert_eq!(e.code, ErrorCode::InvalidRequest, "create {bad:?}");
            let e = rename_path(r, "out", bad).unwrap_err();
            assert_eq!(e.code, ErrorCode::InvalidRequest, "rename to {bad:?}");
        }
        // Through the symlink: refused; on the symlink: acts on the link.
        let e = delete_path(r, "out/keep.txt").unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidRequest);
        let e = rename_path(r, "out/keep.txt", "here.txt").unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidRequest);
        delete_path(r, "out").unwrap();
        assert!(outside.path().join("keep.txt").exists());
        assert!(r.join(".git/HEAD").exists());
    }
}
