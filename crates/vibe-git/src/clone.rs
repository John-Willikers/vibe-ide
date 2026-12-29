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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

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

/// What [`clone_tree`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TreeStats {
    /// Regular files cloned.
    pub files: u64,
    /// Their total size (logical bytes, not disk use).
    pub bytes: u64,
    /// Folders made.
    pub dirs: u64,
    /// Symlinks and other non-regular entries left out.
    pub skipped: u64,
}

/// Block-clone the folder `src` to `dst`, which must not exist yet:
/// folders are recreated, regular files cloned with [`clone_file_with_times`],
/// symlinks and anything else that isn't a regular file or a folder left
/// out. Never copies: the first file that can't be cloned fails the whole
/// walk, and so does `cancel` turning true (checked before each entry,
/// [`io::ErrorKind::Interrupted`]). On any error, whatever was made under
/// `dst` is removed again. `src` itself must be a real folder, not a
/// symlink to one.
pub fn clone_tree(src: &Path, dst: &Path, cancel: &AtomicBool) -> io::Result<TreeStats> {
    let meta = fs::symlink_metadata(src)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a folder", src.display()),
        ));
    }
    if fs::symlink_metadata(dst).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists", dst.display()),
        ));
    }
    let mut stats = TreeStats::default();
    match clone_dir(src, dst, cancel, &mut stats) {
        Ok(()) => Ok(stats),
        Err(e) => {
            let _ = fs::remove_dir_all(dst);
            Err(e)
        }
    }
}

fn clone_dir(src: &Path, dst: &Path, cancel: &AtomicBool, stats: &mut TreeStats) -> io::Result<()> {
    fs::create_dir(dst)?;
    stats.dirs += 1;
    for entry in fs::read_dir(src)? {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let entry = entry?;
        // Not followed: a symlink's own type.
        let kind = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if kind.is_dir() {
            clone_dir(&entry.path(), &to, cancel, stats)?;
        } else if kind.is_file() {
            let meta = clone_file_with_times(&entry.path(), &to)?;
            stats.files += 1;
            stats.bytes += meta.len();
        } else {
            stats.skipped += 1;
        }
    }
    Ok(())
}

/// How one folder of [`clone_trees`] went.
#[derive(Debug)]
pub enum TreeOutcome {
    /// Cloned whole.
    Cloned(TreeStats),
    /// Not there in the source checkout (or not a real folder).
    Missing,
    /// The destination already has something at that path; left alone.
    Exists,
    /// Cloning failed (nothing was left behind).
    Failed(io::Error),
    /// Not reported within the time limit: cancelled. A folder it was
    /// partway through is removed; one it finished just then stays, whole.
    TimedOut,
}

/// Clone each folder `rels` names (relative paths, already checked to stay
/// inside, see `vibe_plugin`) from the checkout `src_root` into
/// `dst_root` with [`clone_tree`], one after the other, on a background
/// thread. Waits at most `timeout`: what isn't done by then is cancelled
/// (the thread stops at its next entry and removes the partial folder;
/// this doesn't wait for that, [`clone_trees_joinable`] lets the caller) and reported
/// [`TreeOutcome::TimedOut`]. Paths whose source leads outside `src_root`
/// through a symlink count as missing; ones whose destination parent does
/// so out of `dst_root` (a branch can commit such a symlink) fail with
/// [`io::ErrorKind::PermissionDenied`], with nothing made outside.
pub fn clone_trees(
    src_root: &Path,
    dst_root: &Path,
    rels: &[String],
    timeout: Duration,
) -> Vec<(String, TreeOutcome)> {
    clone_trees_joinable(src_root, dst_root, rels, timeout).0
}

/// The thread of a [`clone_trees_joinable`] walk that ran past its time
/// limit. It has been told to stop; [`join`](Self::join) waits until it
/// has (at its next entry, partial folder removed), which whoever removes
/// the destination should do first.
#[derive(Debug)]
pub struct CloneStraggler {
    handle: std::thread::JoinHandle<()>,
}

impl CloneStraggler {
    /// Wait for the cancelled walk to stop.
    pub fn join(self) {
        let _ = self.handle.join();
    }
}

/// [`clone_trees`], also handing back the walk's thread when it timed out
/// and is still stopping.
pub fn clone_trees_joinable(
    src_root: &Path,
    dst_root: &Path,
    rels: &[String],
    timeout: Duration,
) -> (Vec<(String, TreeOutcome)>, Option<CloneStraggler>) {
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let (src_root, dst_root, list) = (
        src_root.to_path_buf(),
        dst_root.to_path_buf(),
        rels.to_vec(),
    );
    let stop = Arc::clone(&cancel);
    let spawned = std::thread::Builder::new()
        .name("vibe-clone-trees".into())
        .spawn(move || {
            let root = src_root.canonicalize().ok();
            let dst_canon = dst_root.canonicalize().ok();
            for rel in list {
                let outcome = clone_one(
                    &src_root,
                    root.as_deref(),
                    &dst_root,
                    dst_canon.as_deref(),
                    &rel,
                    &stop,
                );
                if tx.send((rel, outcome)).is_err() {
                    return;
                }
            }
        });
    let handle = match spawned {
        Ok(h) => h,
        Err(e) => {
            let failed = rels
                .iter()
                .map(|r| {
                    (
                        r.clone(),
                        TreeOutcome::Failed(io::Error::other(e.to_string())),
                    )
                })
                .collect();
            return (failed, None);
        }
    };
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    while out.len() < rels.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(done) => out.push(done),
            Err(_) => break,
        }
    }
    if out.len() < rels.len() {
        cancel.store(true, Ordering::Relaxed);
        for rel in &rels[out.len()..] {
            out.push((rel.clone(), TreeOutcome::TimedOut));
        }
        return (out, Some(CloneStraggler { handle }));
    }
    // Every result is in: the thread is done (or just returning).
    (out, None)
}

fn clone_one(
    src_root: &Path,
    canon_root: Option<&Path>,
    dst_root: &Path,
    canon_dst_root: Option<&Path>,
    rel: &str,
    cancel: &AtomicBool,
) -> TreeOutcome {
    let src = src_root.join(rel);
    let real = match (fs::symlink_metadata(&src), canon_root, src.canonicalize()) {
        (Ok(m), Some(root), Ok(real)) if m.is_dir() && real.starts_with(root) => real,
        _ => return TreeOutcome::Missing,
    };
    let dst = dst_root.join(rel);
    if fs::symlink_metadata(&dst).is_ok() {
        return TreeOutcome::Exists;
    }
    // The worktree is a checkout of some branch, which may commit a
    // symlink where a declared path's parent folder would be: never
    // follow one out of the worktree. Checked on the nearest existing
    // ancestor before anything is made, and on the parent itself after.
    let Some(dst_canon) = canon_dst_root else {
        return TreeOutcome::Failed(io::Error::other(format!(
            "can't resolve {}",
            dst_root.display()
        )));
    };
    let Some(parent) = dst.parent() else {
        return TreeOutcome::Failed(outside(&dst));
    };
    let inside = |p: &Path| {
        p.canonicalize()
            .is_ok_and(|real| real.starts_with(dst_canon))
    };
    if !existing_ancestor(parent).is_some_and(|a| inside(&a)) {
        return TreeOutcome::Failed(outside(&dst));
    }
    if let Err(e) = fs::create_dir_all(parent) {
        return TreeOutcome::Failed(e);
    }
    if !inside(parent) {
        return TreeOutcome::Failed(outside(&dst));
    }
    match clone_tree(&real, &dst, cancel) {
        Ok(stats) => TreeOutcome::Cloned(stats),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => TreeOutcome::TimedOut,
        Err(e) => TreeOutcome::Failed(e),
    }
}

fn outside(dst: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "{} leads outside the worktree through a symlink",
            dst.display()
        ),
    )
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

    /// `root/Library` with nested folders, an empty folder, and (on Unix)
    /// a symlink.
    fn cache_fixture(root: &Path) -> PathBuf {
        let lib = root.join("Library");
        fs::create_dir_all(lib.join("Artifacts/00")).unwrap();
        fs::create_dir_all(lib.join("Empty")).unwrap();
        fs::write(lib.join("ArtifactDB"), vec![1u8; 40_000]).unwrap();
        fs::write(lib.join("Artifacts/00/abc"), vec![2u8; 9_000]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/hostname", lib.join("link")).unwrap();
        lib
    }

    #[test]
    fn clone_tree_clones_files_and_folders_and_skips_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let src = cache_fixture(tmp.path());
        if !can_clone(tmp.path(), tmp.path()) {
            eprintln!("skipped: the temp dir can't reflink (set TMPDIR to a Btrfs/XFS folder)");
            return;
        }
        let dst = tmp.path().join("wt/Library");
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        let stats = clone_tree(&src, &dst, &AtomicBool::new(false)).unwrap();
        assert_eq!(stats.files, 2);
        assert_eq!(stats.bytes, 49_000);
        assert_eq!(stats.dirs, 4); // Library, Artifacts, Artifacts/00, Empty
        assert_eq!(stats.skipped, u64::from(cfg!(unix)));
        assert_eq!(fs::read(dst.join("ArtifactDB")).unwrap(), vec![1u8; 40_000]);
        assert_eq!(
            fs::read(dst.join("Artifacts/00/abc")).unwrap(),
            vec![2u8; 9_000]
        );
        assert!(dst.join("Empty").is_dir());
        assert!(fs::symlink_metadata(dst.join("link")).is_err());
        // Times come along, as with every clone.
        let mtime = |p: &Path| fs::metadata(p).unwrap().modified().unwrap();
        assert_eq!(
            mtime(&src.join("ArtifactDB")),
            mtime(&dst.join("ArtifactDB"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn clone_trees_never_follows_a_symlinked_parent_out_of_the_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, dst, away) = (
            tmp.path().join("main"),
            tmp.path().join("wt"),
            tmp.path().join("away"),
        );
        fs::create_dir_all(src.join("Cache/Deep/More")).unwrap();
        fs::write(src.join("Cache/Deep/More/f"), b"x").unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::create_dir_all(&away).unwrap();
        // The worktree's branch committed `Cache` as a symlink leading out.
        std::os::unix::fs::symlink(&away, dst.join("Cache")).unwrap();
        let rels = ["Cache/Deep".to_string(), "Cache/Deep/More".to_string()];
        let out = clone_trees(&src, &dst, &rels, Duration::from_secs(30));
        assert_eq!(out.len(), 2);
        for (rel, outcome) in &out {
            assert!(
                matches!(outcome, TreeOutcome::Failed(e) if e.kind() == io::ErrorKind::PermissionDenied),
                "{rel}: {outcome:?}"
            );
        }
        assert_eq!(
            fs::read_dir(&away).unwrap().count(),
            0,
            "made something outside the worktree"
        );
    }

    #[test]
    fn clone_tree_without_clone_support_leaves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let src = cache_fixture(tmp.path());
        if can_clone(tmp.path(), tmp.path()) {
            eprintln!("skipped: the temp dir can reflink, so nothing fails here");
            return;
        }
        let dst = tmp.path().join("Library2");
        assert!(clone_tree(&src, &dst, &AtomicBool::new(false)).is_err());
        assert!(!dst.exists(), "a failed clone must not leave a copy");
    }

    #[test]
    fn clone_tree_refuses_an_existing_destination_or_a_non_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let src = cache_fixture(tmp.path());
        let dst = tmp.path().join("there");
        fs::create_dir(&dst).unwrap();
        fs::write(dst.join("mine"), b"keep").unwrap();
        let err = clone_tree(&src, &dst, &AtomicBool::new(false)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(dst.join("mine")).unwrap(), b"keep");
        let file = src.join("ArtifactDB");
        let err = clone_tree(&file, &tmp.path().join("x"), &AtomicBool::new(false)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn a_cancelled_clone_tree_stops_and_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let src = cache_fixture(tmp.path());
        let dst = tmp.path().join("Library2");
        let err = clone_tree(&src, &dst, &AtomicBool::new(true)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(!dst.exists());
    }

    #[test]
    fn clone_trees_reports_each_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        cache_fixture(&main);
        fs::create_dir_all(main.join("Assets/Cache")).unwrap();
        fs::write(main.join("Assets/Cache/c"), b"cached").unwrap();
        fs::write(main.join("file"), b"not a folder").unwrap();
        let wt = tmp.path().join("wt");
        fs::create_dir_all(wt.join("Tracked")).unwrap();
        fs::create_dir_all(main.join("Tracked")).unwrap();
        let rels: Vec<String> = ["Library", ".godot", "Assets/Cache", "file", "Tracked"]
            .map(String::from)
            .to_vec();
        let out = clone_trees(&main, &wt, &rels, Duration::from_secs(60));
        let names: Vec<&str> = out.iter().map(|(r, _)| r.as_str()).collect();
        assert_eq!(
            names,
            ["Library", ".godot", "Assets/Cache", "file", "Tracked"]
        );
        assert!(matches!(out[1].1, TreeOutcome::Missing), "{:?}", out[1]);
        assert!(matches!(out[3].1, TreeOutcome::Missing), "{:?}", out[3]);
        assert!(matches!(out[4].1, TreeOutcome::Exists), "{:?}", out[4]);
        if can_clone(&main, &wt) {
            assert!(matches!(out[0].1, TreeOutcome::Cloned(s) if s.files == 2));
            assert!(matches!(out[2].1, TreeOutcome::Cloned(s) if s.files == 1));
            assert_eq!(fs::read(wt.join("Assets/Cache/c")).unwrap(), b"cached");
        } else {
            assert!(matches!(out[0].1, TreeOutcome::Failed(_)), "{:?}", out[0]);
            assert!(!wt.join("Library").exists());
            assert!(!wt.join("Assets/Cache").exists());
            eprintln!("clone half skipped: the temp dir can't reflink");
        }
        // Nothing goes to `.godot`, which main doesn't have.
        assert!(!wt.join(".godot").exists());
    }

    #[cfg(unix)]
    #[test]
    fn clone_trees_doesnt_follow_a_symlink_out_of_the_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        cache_fixture(&outside);
        let main = tmp.path().join("main");
        fs::create_dir_all(&main).unwrap();
        std::os::unix::fs::symlink(&outside, main.join("Out")).unwrap();
        let wt = tmp.path().join("wt");
        fs::create_dir_all(&wt).unwrap();
        let rels = vec!["Out/Library".to_string(), "Out".to_string()];
        let out = clone_trees(&main, &wt, &rels, Duration::from_secs(60));
        assert!(
            out.iter().all(|(_, o)| matches!(o, TreeOutcome::Missing)),
            "{out:?}"
        );
        assert!(!wt.join("Out").exists());
    }

    #[test]
    fn clone_trees_times_out() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        cache_fixture(&main);
        let wt = tmp.path().join("wt");
        fs::create_dir_all(&wt).unwrap();
        let (out, straggler) =
            clone_trees_joinable(&main, &wt, &["Library".to_string()], Duration::ZERO);
        // Either it won the race with a zero timeout, or it timed out.
        assert_eq!(out.len(), 1);
        assert_eq!(
            straggler.is_some(),
            matches!(out[0].1, TreeOutcome::TimedOut)
        );
        if let Some(s) = straggler {
            // The thread notices the cancel at its next entry and cleans
            // up; only a folder it had just finished may stay, whole.
            s.join();
            let lib = wt.join("Library");
            if lib.exists() {
                assert!(lib.join("ArtifactDB").is_file());
                assert!(lib.join("Artifacts/00/abc").is_file());
                assert!(lib.join("Empty").is_dir());
            }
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
