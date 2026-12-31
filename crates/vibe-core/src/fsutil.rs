//! Small filesystem helpers shared by the persistent registries.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Atomically replace `path` with `bytes`: write a temp file in the same
/// directory, fsync it, rename it over `path`, then fsync the directory so
/// the rename itself survives a crash. Readers see the old or the new
/// contents, never a partial file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    // Best effort: some filesystems don't support fsync on directories.
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// `path` with `suffix` appended to its file name (`sessions.json` +
/// `.bak` = `sessions.json.bak`).
pub fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

/// The backup [`write_atomic_with_backup`] keeps next to `path`.
pub fn backup_path(path: &Path) -> PathBuf {
    with_suffix(path, ".bak")
}

/// [`write_atomic`], first copying the current `path` (when it holds valid
/// JSON) to `<path>.bak`. The copy is atomic too, so at every moment one of
/// `path` and its backup is a whole, readable file. A current file that
/// doesn't parse never replaces a good backup.
pub fn write_atomic_with_backup(path: &Path, bytes: &[u8]) -> io::Result<()> {
    match fs::read(path) {
        Ok(old) if serde_json::from_slice::<serde_json::Value>(&old).is_ok() => {
            write_atomic(&backup_path(path), &old)?;
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    write_atomic(path, bytes)
}

/// What [`load_json_with_backup`] found.
#[derive(Debug)]
pub struct Loaded<T> {
    pub value: T,
    /// Set when `path` didn't parse.
    pub recovered: Option<Recovered>,
}

#[derive(Debug)]
pub struct Recovered {
    /// Where the unreadable file's bytes were saved.
    pub corrupt_copy: PathBuf,
    /// The value came from the backup (else it's the default).
    pub from_backup: bool,
}

/// Read JSON `path` (missing: `T::default()`). When it doesn't parse (a
/// crash can leave it truncated or zeroed), its bytes are saved as
/// `<path>.corrupt-<time>` and the value comes from `<path>.bak`
/// ([`write_atomic_with_backup`]), which is also written back to `path`;
/// with no usable backup, `T::default()`. Either way a warning is logged
/// and loading goes on: only I/O errors fail.
pub fn load_json_with_backup<T: serde::de::DeserializeOwned + Default>(
    path: &Path,
) -> io::Result<Loaded<T>> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Loaded {
                value: T::default(),
                recovered: None,
            });
        }
        Err(e) => return Err(e),
    };
    let err = match serde_json::from_slice::<T>(&bytes) {
        Ok(value) => {
            return Ok(Loaded {
                value,
                recovered: None,
            });
        }
        Err(e) => e,
    };
    let corrupt_copy = with_suffix(path, &format!(".corrupt-{}", stamp()));
    // A copy, not a rename: `path` is then replaced atomically, so there's
    // never a moment without it.
    write_atomic(&corrupt_copy, &bytes)?;
    let backup = backup_path(path);
    let restored = fs::read(&backup)
        .ok()
        .and_then(|b| serde_json::from_slice::<T>(&b).ok().map(|v| (v, b)));
    let from_backup = restored.is_some();
    let value = match restored {
        Some((value, b)) => {
            write_atomic(path, &b)?;
            eprintln!(
                "vibe-core: {} is unreadable ({err}); loaded {} instead, the broken file is kept as {}",
                path.display(),
                backup.display(),
                corrupt_copy.display()
            );
            value
        }
        None => {
            fs::remove_file(path)?;
            eprintln!(
                "vibe-core: {} is unreadable ({err}) and there's no usable {}; starting empty, the broken file is kept as {}",
                path.display(),
                backup.display(),
                corrupt_copy.display()
            );
            T::default()
        }
    };
    Ok(Loaded {
        value,
        recovered: Some(Recovered {
            corrupt_copy,
            from_backup,
        }),
    })
}

/// A file-name-safe local time (America/Chicago when the zone database
/// has it), down to the nanosecond so two in one second don't collide.
fn stamp() -> String {
    let now = jiff::ZonedDateTime::now();
    let now = now.in_tz("America/Chicago").unwrap_or(now);
    now.strftime("%Y%m%d-%H%M%S-%f").to_string()
}

/// `fs::canonicalize`, minus Windows' `\\?\` prefix on drive paths
/// (`\\?\C:\x` becomes `C:\x`). cmd.exe can't run in a `\\?\` folder:
/// it falls back to `C:\Windows`, so programs started there write files
/// in the wrong place.
pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path).map(plain)
}

/// `path` without a `\\?\` drive prefix (UNC `\\?\UNC\` paths are kept).
pub fn plain(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_drops_the_verbatim_drive_prefix_only() {
        assert_eq!(plain(r"\\?\C:\p\x".into()), PathBuf::from(r"C:\p\x"));
        let unc = PathBuf::from(r"\\?\UNC\server\share");
        assert_eq!(plain(unc.clone()), unc);
        assert_eq!(plain("/tmp/x".into()), PathBuf::from("/tmp/x"));
    }

    #[test]
    fn replaces_contents_and_leaves_no_temp_files() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("state.json");
        write_atomic(&p, b"one").unwrap();
        write_atomic(&p, b"two").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"two");
        let names: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["state.json"]);
    }

    #[derive(Debug, Default, PartialEq, serde::Deserialize)]
    struct File {
        n: u32,
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn backup_keeps_the_previous_good_file() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("s.json");
        write_atomic_with_backup(&p, br#"{"n":1}"#).unwrap();
        assert!(!backup_path(&p).exists(), "nothing to back up yet");
        write_atomic_with_backup(&p, br#"{"n":2}"#).unwrap();
        assert_eq!(fs::read(backup_path(&p)).unwrap(), br#"{"n":1}"#);
        // A broken current file never replaces the good backup.
        fs::write(&p, b"\0\0\0").unwrap();
        write_atomic_with_backup(&p, br#"{"n":3}"#).unwrap();
        assert_eq!(fs::read(backup_path(&p)).unwrap(), br#"{"n":1}"#);
        assert_eq!(fs::read(&p).unwrap(), br#"{"n":3}"#);
    }

    #[test]
    fn corrupt_file_loads_from_the_backup_and_is_kept_aside() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("s.json");
        fs::write(backup_path(&p), br#"{"n":7}"#).unwrap();
        fs::write(&p, br#"{"n":"#).unwrap();
        let got = load_json_with_backup::<File>(&p).unwrap();
        assert_eq!(got.value, File { n: 7 });
        let r = got.recovered.unwrap();
        assert!(r.from_backup);
        assert_eq!(fs::read(&r.corrupt_copy).unwrap(), br#"{"n":"#);
        assert!(r.corrupt_copy.to_string_lossy().contains("s.json.corrupt-"));
        // Restored in place: the next load is clean.
        let again = load_json_with_backup::<File>(&p).unwrap();
        assert_eq!(again.value, File { n: 7 });
        assert!(again.recovered.is_none());
    }

    #[test]
    fn corrupt_file_without_a_backup_starts_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("s.json");
        fs::write(&p, b"garbage").unwrap();
        let got = load_json_with_backup::<File>(&p).unwrap();
        assert_eq!(got.value, File::default());
        assert!(!got.recovered.unwrap().from_backup);
        assert!(!p.exists());
        let n = names(tmp.path());
        assert_eq!(n.len(), 1);
        assert!(n[0].starts_with("s.json.corrupt-"), "{n:?}");
        // Missing: the default, nothing recovered.
        assert!(
            load_json_with_backup::<File>(&p)
                .unwrap()
                .recovered
                .is_none()
        );
    }

    #[test]
    fn missing_directory_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(write_atomic(&tmp.path().join("nope/x.json"), b"x").is_err());
    }
}
