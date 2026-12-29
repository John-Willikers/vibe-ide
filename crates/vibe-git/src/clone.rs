//! Block cloning: copy a file by sharing its blocks with the source, on
//! filesystems that can (Btrfs and XFS through `FICLONE`, APFS through
//! `clonefile`, ReFS and Windows Dev Drives through
//! `FSCTL_DUPLICATE_EXTENTS_TO_FILE`, all via `reflink-copy`). Nothing here
//! ever falls back to a full copy: callers decide what to do instead.
//!
//! [`can_clone`] answers whether two places can share blocks: the same
//! volume, and a test clone there works. Its answer is cached per volume.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Set to `1` to never clone (every worktree is a plain checkout).
pub const NO_CLONE_ENV: &str = "VIBE_NO_CLONE";

/// Clone `src` into `dst`, which must not exist yet. Fails, leaving no
/// `dst`, when the filesystem can't clone (never a silent full copy).
/// `dst` gets `src`'s permissions; its times are the clone's own.
pub fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    reflink_copy::reflink(src, dst)
}

/// [`clone_file`], then give `dst` `src`'s modification and access
/// times, as a checkout that only differs in inodes would have. The
/// times (and the returned metadata) come from `src` as it was *after*
/// the clone: an edit to `src` before or during the clone then shows as
/// a newer mtime than the one a caller saw earlier (say, in an index),
/// so the clone can't pass for an unchanged copy of the old content.
pub fn clone_file_with_times(src: &Path, dst: &Path) -> io::Result<fs::Metadata> {
    clone_file(src, dst)?;
    let meta = fs::metadata(src)?;
    let times = fs::FileTimes::new()
        .set_modified(meta.modified()?)
        .set_accessed(meta.accessed()?);
    // Windows needs write access to set times; elsewhere it's harmless.
    fs::OpenOptions::new()
        .write(true)
        .open(dst)?
        .set_times(times)?;
    Ok(meta)
}

/// The id of the volume `path` is on (or, if it isn't a folder, its
/// nearest ancestor that is): `st_dev` on Unix, the volume serial number
/// on Windows. `None` if no ancestor can be read.
pub fn volume_id(path: &Path) -> Option<u64> {
    let dir = existing_ancestor(path)?;
    sys::volume_id(&dir).ok()
}

/// Whether `a` and `b` (or their nearest existing ancestors) are on the
/// same volume. False when either can't be read.
pub fn same_volume(a: &Path, b: &Path) -> bool {
    match (volume_id(a), volume_id(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// Whether a file under `a` can be block-cloned to a place under `b`:
/// both on one volume, and a test clone on it works. Either may not exist
/// yet (its nearest existing ancestor counts). The test writes two small
/// files in `b`'s nearest existing folder and removes them; its answer is
/// cached per volume for the life of the process. Always false with
/// [`NO_CLONE_ENV`] set.
pub fn can_clone(a: &Path, b: &Path) -> bool {
    if clone_disabled() {
        return false;
    }
    let (Some(va), Some(dir_b)) = (volume_id(a), existing_ancestor(b)) else {
        return false;
    };
    let Ok(vb) = sys::volume_id(&dir_b) else {
        return false;
    };
    if va != vb {
        return false;
    }
    let cache = probe_cache();
    if let Some(&known) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&va) {
        return known;
    }
    // Not under the lock: a probe does disk I/O. Two racing probes of
    // one volume agree anyway.
    let works = probe(&dir_b).is_ok();
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(va, works);
    works
}

/// Forget every cached probe result (a volume was reformatted, a test
/// wants a fresh answer).
pub fn forget_probes() {
    probe_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

fn clone_disabled() -> bool {
    std::env::var_os(NO_CLONE_ENV).is_some_and(|v| !v.is_empty() && v != "0")
}

fn probe_cache() -> &'static Mutex<HashMap<u64, bool>> {
    static CACHE: OnceLock<Mutex<HashMap<u64, bool>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Clone a small test file within `dir`, then remove both files.
fn probe(dir: &Path) -> io::Result<()> {
    let mut src = tempfile::Builder::new()
        .prefix(".vibe-clone-probe-")
        .tempfile_in(dir)?;
    // A few blocks: some filesystems treat empty or tiny files specially.
    src.write_all(&[0x5a; 16 * 1024])?;
    src.as_file().sync_all()?;
    let dst = dir.join(format!(
        "{}.clone",
        src.path()
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    let res = clone_file(src.path(), &dst);
    let _ = fs::remove_file(&dst);
    res
}

/// `path` itself if it is a folder, else its nearest ancestor that is
/// one (where a probe can write).
fn existing_ancestor(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find(|p| !p.as_os_str().is_empty() && p.is_dir())
        .map(Path::to_path_buf)
}

#[cfg(unix)]
mod sys {
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    pub fn volume_id(path: &Path) -> io::Result<u64> {
        Ok(std::fs::metadata(path)?.dev())
    }
}

#[cfg(windows)]
mod sys {
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, GetVolumeInformationByHandleW,
    };

    /// The volume serial number (a folder needs backup semantics to open).
    pub fn volume_id(path: &Path) -> io::Result<u64> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        let mut serial: u32 = 0;
        // SAFETY: a valid handle; every out pointer but the serial's is null
        // with a zero size, which the API allows.
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                file.as_raw_handle(),
                std::ptr::null_mut(),
                0,
                &mut serial,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(u64::from(serial))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_path_counts_as_its_nearest_existing_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let deep = tmp.path().join("not/yet/there");
        assert_eq!(volume_id(&deep), volume_id(tmp.path()));
        assert!(same_volume(&deep, tmp.path()));
    }

    #[test]
    fn the_probe_agrees_with_a_real_clone_and_leaves_nothing_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("a.bin");
        fs::write(&src, vec![7u8; 64 * 1024]).unwrap();
        let real = clone_file(&src, &tmp.path().join("b.bin"));
        let probed = can_clone(tmp.path(), &tmp.path().join("later"));
        assert_eq!(real.is_ok(), probed, "clone said {real:?}");
        let mut names: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        let want: &[&str] = if probed {
            &["a.bin", "b.bin"]
        } else {
            &["a.bin"]
        };
        assert_eq!(names, want);
        if !probed {
            eprintln!("skipped the clone half: the temp dir can't reflink");
        }
    }

    #[test]
    fn clone_file_never_copies() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("a");
        fs::write(&src, b"hello").unwrap();
        let dst = tmp.path().join("b");
        match clone_file(&src, &dst) {
            Ok(()) => assert_eq!(fs::read(&dst).unwrap(), b"hello"),
            // No clone support: no copy either.
            Err(_) => assert!(!dst.exists()),
        }
    }
}
