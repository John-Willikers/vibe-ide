//! `ListDir` / `ReadFile` / `UploadFile`: access below a project or session root.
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

use vibe_proto::{DirEntry, ErrorCode};

/// Largest file `ReadFile` returns.
pub const MAX_READ_FILE: u64 = 8 * 1024 * 1024;
/// Largest file `UploadFile` writes.
pub const MAX_UPLOAD_FILE: usize = 8 * 1024 * 1024;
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

/// Contents of the file `rel` and whether it looks binary.
pub fn read_file(root: &Path, rel: &str) -> Result<(Vec<u8>, bool), FileError> {
    let path = resolve(root, rel)?;
    let file = fs::File::open(&path).map_err(|e| FileError::io(rel, e))?;
    let meta = file.metadata().map_err(|e| FileError::io(rel, e))?;
    if meta.is_dir() {
        return Err(FileError::new(
            ErrorCode::InvalidRequest,
            format!("{rel} is a directory"),
        ));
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
/// parent directories. Parents must resolve inside the root, and the file
/// itself may not be a symlink or a directory. Written to a temp file and
/// renamed into place.
pub fn write_file(root: &Path, rel: &str, bytes: &[u8]) -> Result<(), FileError> {
    if bytes.len() > MAX_UPLOAD_FILE {
        return Err(FileError::new(
            ErrorCode::InvalidRequest,
            format!("upload larger than {MAX_UPLOAD_FILE} bytes"),
        ));
    }
    let rel_path = Path::new(rel);
    let name = rel_path
        .file_name()
        .filter(|_| {
            matches!(
                rel_path.components().next_back(),
                Some(Component::Normal(_))
            )
        })
        .ok_or_else(|| {
            FileError::new(ErrorCode::InvalidRequest, format!("not a file path: {rel}"))
        })?;
    if HIDDEN
        .iter()
        .any(|h| rel_path.components().any(|c| c.as_os_str() == *h))
    {
        return Err(FileError::new(
            ErrorCode::InvalidRequest,
            format!("can't write inside .git: {rel}"),
        ));
    }
    let parent_rel = rel_path.parent().unwrap_or(Path::new(""));
    let parent_str = parent_rel.to_string_lossy();
    // Lexical checks first (absolute, `..` escapes), then create and
    // re-check the real parent.
    match resolve(root, &parent_str) {
        Ok(_) => {}
        Err(e) if e.code == ErrorCode::NotFound => {
            let canon_root = root
                .canonicalize()
                .map_err(|e| FileError::io(&root.display().to_string(), e))?;
            fs::create_dir_all(canon_root.join(parent_rel)).map_err(|e| FileError::io(rel, e))?;
        }
        Err(e) => return Err(e),
    }
    let parent = resolve(root, &parent_str)?;
    let target = parent.join(name);
    if let Ok(meta) = fs::symlink_metadata(&target)
        && !meta.is_file()
    {
        return Err(FileError::new(
            ErrorCode::InvalidRequest,
            format!("{rel} exists and is not a regular file"),
        ));
    }
    let mut tmp = tempfile::NamedTempFile::new_in(&parent).map_err(|e| FileError::io(rel, e))?;
    io::Write::write_all(&mut tmp, bytes).map_err(|e| FileError::io(rel, e))?;
    tmp.persist(&target)
        .map_err(|e| FileError::io(rel, e.error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
