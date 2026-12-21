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
/// parent directories. No component may be a symlink or `..`, and the
/// file itself may not be a symlink or a directory. Written to a temp file
/// and renamed into place.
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
    if rel_path
        .components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(FileError::new(
            ErrorCode::InvalidRequest,
            format!("upload path must be relative, without `..`: {rel}"),
        ));
    }
    // Walk (and create) the parents one component at a time, never
    // through a symlink, so nothing is created outside the root.
    let mut parent = root
        .canonicalize()
        .map_err(|e| FileError::io(&root.display().to_string(), e))?;
    for c in rel_path.parent().unwrap_or(Path::new("")).components() {
        let Component::Normal(part) = c else {
            continue;
        };
        parent.push(part);
        let meta = match fs::symlink_metadata(&parent) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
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

/// Where session uploads (chat attachments) may go.
pub const ATTACHMENTS_DIR: &str = ".vibe/attachments";
/// Longest attachment file name, in bytes.
pub const MAX_ATTACHMENT_NAME: usize = 200;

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

/// A safe file name: control characters (newlines included) dropped, path
/// separators made `_`, no leading dots, at most [`MAX_ATTACHMENT_NAME`]
/// bytes with the extension kept. Unchanged if already clean.
pub fn sanitize_attachment_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| if c == '/' || c == '\\' { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').trim();
    let cleaned = if cleaned.is_empty() {
        "attachment"
    } else {
        cleaned
    };
    if cleaned.len() <= MAX_ATTACHMENT_NAME {
        return cleaned.to_string();
    }
    let (stem, ext) = match cleaned.rfind('.') {
        Some(i) if i > 0 && cleaned.len() - i <= 32 => (&cleaned[..i], &cleaned[i..]),
        _ => (cleaned, ""),
    };
    let mut end = MAX_ATTACHMENT_NAME - ext.len();
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ext}", &stem[..end])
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
}
