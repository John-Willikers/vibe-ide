//! What a project's disk costs per session (#190): the filesystem of the
//! project's volume, whether it can clone files (reflink / block clone),
//! the checkout size, and the volume's free space.
//!
//! On a filesystem that can't clone, every session's worktree is a full
//! copy of the checkout, so the GUI warns about big projects there.
//!
//! Probing walks every tracked file, so it never runs on a request:
//! [`StorageCache::get`] answers from the cache at once and queues a
//! refresh on one background thread when the entry is missing or older
//! than [`TTL`]; the thread reports each finished probe through the
//! cache's callback (the server broadcasts it).

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long a probe stays fresh.
pub(crate) const TTL: Duration = Duration::from_secs(10 * 60);

/// One project's storage, as probed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Probe {
    /// The volume's filesystem as the OS names it (`NTFS`, `ReFS`, `ext4`,
    /// `btrfs`, `apfs`, ...); empty when the volume wasn't found.
    pub filesystem: String,
    /// The volume's mount point (`E:\`, `/`, `/mnt/data`); empty when
    /// the volume wasn't found.
    pub volume: String,
    /// Files on the volume can be cloned (copy-on-write).
    pub can_clone: bool,
    /// Bytes of the checkout: the tracked files of a git repo, or every
    /// file but `.git` elsewhere.
    pub checkout_bytes: u64,
    /// Free bytes on the volume; `None` when the volume wasn't found.
    pub free_bytes: Option<u64>,
}

impl Probe {
    pub fn to_proto(&self) -> vibe_proto::ProjectStorage {
        vibe_proto::ProjectStorage {
            filesystem: self.filesystem.clone(),
            volume: self.volume.clone(),
            can_clone: self.can_clone,
            checkout_bytes: self.checkout_bytes,
            free_bytes: self.free_bytes,
        }
    }
}

/// Probe `path` (a project folder). Blocking, and slow on big checkouts.
pub(crate) fn probe(path: &Path) -> Probe {
    let path = crate::platform::canonical(path).unwrap_or_else(|_| path.to_path_buf());
    let volume = volume_of(&path);
    Probe {
        can_clone: can_clone(&path, volume.as_ref().map(|v| v.mount.as_path())),
        checkout_bytes: checkout_size(&path),
        filesystem: volume
            .as_ref()
            .map(|v| v.filesystem.clone())
            .unwrap_or_default(),
        volume: volume
            .as_ref()
            .map(|v| v.mount.to_string_lossy().into_owned())
            .unwrap_or_default(),
        free_bytes: volume.map(|v| v.free),
    }
}

struct Volume {
    mount: PathBuf,
    filesystem: String,
    free: u64,
}

/// The disk with the longest mount point above `path` (canonical, and
/// without `\\?\` on Windows).
fn volume_of(path: &Path) -> Option<Volume> {
    // sysinfo leaves out virtual filesystems (tmpfs...), which would put
    // a project there on the volume below; the kernel's list has them all.
    #[cfg(target_os = "linux")]
    if let Some(v) = linux_volume_of(path) {
        return Some(v);
    }
    let disks = sysinfo::Disks::new_with_refreshed_list();
    disks
        .list()
        .iter()
        .filter(|d| path.starts_with(d.mount_point()))
        .max_by_key(|d| d.mount_point().as_os_str().len())
        .map(|d| Volume {
            mount: d.mount_point().to_path_buf(),
            filesystem: d.file_system().to_string_lossy().into_owned(),
            free: d.available_space(),
        })
}

/// [`volume_of`] from `/proc/self/mounts`: the longest mount point above
/// `path`, its filesystem type, and free space from `statvfs`.
#[cfg(target_os = "linux")]
fn linux_volume_of(path: &Path) -> Option<Volume> {
    let mounts = fs::read_to_string("/proc/self/mounts").ok()?;
    let (mount, filesystem) = mount_of(&mounts, path)?;
    let free = statvfs_free(&mount)?;
    Some(Volume {
        mount,
        filesystem,
        free,
    })
}

/// The longest mount point in `mounts` (the `/proc/mounts` format) above
/// `path`, with its filesystem type. A later line at the same mount point
/// wins (it's mounted over the earlier one).
#[cfg(any(target_os = "linux", test))]
fn mount_of(mounts: &str, path: &Path) -> Option<(PathBuf, String)> {
    let mut best: Option<(PathBuf, String)> = None;
    for line in mounts.lines() {
        let mut fields = line.split_whitespace();
        let (Some(_dev), Some(mount), Some(fs_type)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let mount = PathBuf::from(unescape_mount(mount));
        if !path.starts_with(&mount) {
            continue;
        }
        let longer = best
            .as_ref()
            .is_none_or(|(b, _)| mount.as_os_str().len() >= b.as_os_str().len());
        if longer {
            best = Some((mount, fs_type.to_string()));
        }
    }
    best
}

/// `/proc/mounts` writes space, tab, newline and backslash as `\ooo`.
#[cfg(any(target_os = "linux", test))]
fn unescape_mount(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let n = u32::from(b[i + 1] - b'0') * 64
                + u32::from(b[i + 2] - b'0') * 8
                + u32::from(b[i + 3] - b'0');
            out.push(n as u8);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(target_os = "linux")]
fn statvfs_free(mount: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(mount.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid C string and `st` a writable statvfs.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st.f_bavail as u64 * st.f_frsize as u64)
}

/// Where the clone probe writes its two scratch files: the repo's `.git`
/// when there is one (git never lists it, and it's on the same volume
/// in all but odd setups), else the project folder itself.
fn probe_dir(path: &Path) -> PathBuf {
    let git = path.join(".git");
    if git.is_dir() {
        git
    } else {
        path.to_path_buf()
    }
}

/// Whether a file on `path`'s volume can be cloned: tries it on Linux
/// (`FICLONE`) and macOS (`clonefile`); Windows asks the volume for block
/// refcounting (ReFS, Dev Drive). Any failure reads as "no".
#[allow(unused_variables)]
pub(crate) fn can_clone(path: &Path, mount: Option<&Path>) -> bool {
    #[cfg(unix)]
    {
        try_clone(&probe_dir(path)).unwrap_or(false)
    }
    #[cfg(windows)]
    {
        mount.is_some_and(windows_block_clone)
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// Clone a small scratch file inside `dir`, then remove both copies.
#[cfg(unix)]
fn try_clone(dir: &Path) -> std::io::Result<bool> {
    use std::io::Write;
    let scratch = tempfile::Builder::new()
        .prefix(".vibe-clone-probe")
        .tempdir_in(dir)?;
    let src = scratch.path().join("src");
    let dst = scratch.path().join("dst");
    fs::File::create(&src)?.write_all(&[0x5a; 4096])?;
    Ok(clone_file(&src, &dst))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn clone_file(src: &Path, dst: &Path) -> bool {
    use std::os::fd::AsRawFd;
    let (Ok(from), Ok(to)) = (fs::File::open(src), fs::File::create(dst)) else {
        return false;
    };
    // SAFETY: both descriptors are open for the duration of the call.
    unsafe { libc::ioctl(to.as_raw_fd(), libc::FICLONE, from.as_raw_fd()) == 0 }
}

#[cfg(target_os = "macos")]
fn clone_file(src: &Path, dst: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let (Ok(from), Ok(to)) = (
        CString::new(src.as_os_str().as_bytes()),
        CString::new(dst.as_os_str().as_bytes()),
    ) else {
        return false;
    };
    // SAFETY: both are valid NUL-terminated paths.
    unsafe { libc::clonefile(from.as_ptr(), to.as_ptr(), 0) == 0 }
}

#[cfg(all(
    unix,
    not(any(target_os = "linux", target_os = "android", target_os = "macos"))
))]
fn clone_file(_src: &Path, _dst: &Path) -> bool {
    false
}

/// `FILE_SUPPORTS_BLOCK_REFCOUNTING` in the volume's flags (block
/// cloning: ReFS, which a Dev Drive is).
#[cfg(windows)]
fn windows_block_clone(mount: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;
    const FILE_SUPPORTS_BLOCK_REFCOUNTING: u32 = 0x0800_0000;
    let mut root: Vec<u16> = mount.as_os_str().encode_wide().collect();
    if root.last() != Some(&u16::from(b'\\')) {
        root.push(u16::from(b'\\'));
    }
    root.push(0);
    let mut flags = 0u32;
    // SAFETY: `root` is NUL-terminated; the buffers we don't want are null
    // with size 0, which the API allows.
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut flags,
            std::ptr::null_mut(),
            0,
        )
    };
    ok != 0 && flags & FILE_SUPPORTS_BLOCK_REFCOUNTING != 0
}

/// Bytes a fresh checkout of the project takes: the sizes of git's
/// tracked files as they sit in the folder (so LFS content counts), or,
/// outside a repo, every file under it but `.git`.
pub(crate) fn checkout_size(path: &Path) -> u64 {
    match tracked_files(path) {
        Some(files) => files
            .iter()
            .filter_map(|f| fs::symlink_metadata(path.join(f)).ok())
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .sum(),
        None => walk_size(path),
    }
}

/// `git ls-files -z`; `None` when `path` isn't a work tree.
fn tracked_files(path: &Path) -> Option<Vec<PathBuf>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["-c", "core.quotepath=off", "ls-files", "-z"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(
        out.stdout
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| PathBuf::from(String::from_utf8_lossy(s).into_owned()))
            .collect(),
    )
}

/// Total size of the regular files under `dir`, skipping `.git` folders
/// and never following symlinks.
fn walk_size(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if e.file_name() != ".git" {
                    stack.push(e.path());
                }
            } else if ft.is_file() {
                total += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    total
}

/// Called with `(project_id, probe)` when a background probe finishes.
pub(crate) type OnProbed = Box<dyn Fn(&str, &Probe) + Send + Sync>;

struct Entry {
    probe: Option<Probe>,
    probed_at: Option<Instant>,
    /// Queued or running right now.
    pending: bool,
}

#[derive(Default)]
struct Inner {
    /// Keyed by project path: a moved project probes afresh.
    entries: HashMap<PathBuf, Entry>,
    queue: VecDeque<(String, PathBuf)>,
    worker: bool,
}

/// Cached probes, refreshed on one background thread.
pub(crate) struct StorageCache {
    inner: Arc<(Mutex<Inner>, Condvar)>,
    on_probed: Arc<OnProbed>,
    probe: Arc<dyn Fn(&Path) -> Probe + Send + Sync>,
    ttl: Duration,
}

impl StorageCache {
    pub fn new(on_probed: OnProbed) -> Self {
        Self::with(on_probed, Arc::new(probe), TTL)
    }

    fn with(
        on_probed: OnProbed,
        probe: Arc<dyn Fn(&Path) -> Probe + Send + Sync>,
        ttl: Duration,
    ) -> Self {
        Self {
            inner: Arc::new((Mutex::new(Inner::default()), Condvar::new())),
            on_probed: Arc::new(on_probed),
            probe,
            ttl,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The last probe of `project_id` at `path` (`None` before the first
    /// one finishes). Never blocks on a probe: a missing or stale entry
    /// queues a background refresh, reported through the callback.
    pub fn get(&self, project_id: &str, path: &Path) -> Option<Probe> {
        let mut inner = self.lock();
        let entry = inner.entries.entry(path.to_path_buf()).or_insert(Entry {
            probe: None,
            probed_at: None,
            pending: false,
        });
        let cached = entry.probe.clone();
        let stale = entry.probed_at.is_none_or(|t| t.elapsed() >= self.ttl);
        if stale && !entry.pending {
            entry.pending = true;
            inner
                .queue
                .push_back((project_id.to_string(), path.to_path_buf()));
            self.inner.1.notify_one();
            if !inner.worker {
                inner.worker = true;
                self.spawn_worker();
            }
        }
        cached
    }

    /// Forget `path`'s probe and probe it again (e.g. after the project
    /// moved drives).
    #[allow(dead_code)]
    pub fn invalidate(&self, path: &Path) {
        if let Some(e) = self.lock().entries.get_mut(path) {
            e.probed_at = None;
        }
    }

    fn spawn_worker(&self) {
        let inner = Arc::clone(&self.inner);
        let on_probed = Arc::clone(&self.on_probed);
        let probe = Arc::clone(&self.probe);
        let spawned = std::thread::Builder::new()
            .name("vibed-storage-probe".into())
            .spawn(move || {
                loop {
                    let job = {
                        let (lock, cvar) = &*inner;
                        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(job) = g.queue.pop_front() {
                                break job;
                            }
                            g = cvar.wait(g).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    let (id, path) = job;
                    let result = probe(&path);
                    {
                        let mut g = inner.0.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(e) = g.entries.get_mut(&path) {
                            e.probe = Some(result.clone());
                            e.probed_at = Some(Instant::now());
                            e.pending = false;
                        }
                    }
                    on_probed(&id, &result);
                }
            });
        if let Err(e) = spawned {
            eprintln!("vibed: storage probe thread failed to start: {e}");
            self.lock().worker = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn checkout_size_counts_tracked_files_only() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        git(p, &["init", "-q"]);
        fs::write(p.join("a.txt"), vec![b'a'; 1000]).unwrap();
        fs::create_dir(p.join("sub")).unwrap();
        fs::write(p.join("sub/b.bin"), vec![0u8; 2500]).unwrap();
        fs::write(p.join("untracked.log"), vec![0u8; 9999]).unwrap();
        git(p, &["add", "a.txt", "sub/b.bin"]);
        assert_eq!(checkout_size(p), 3500);
    }

    #[test]
    fn checkout_size_walks_a_plain_folder_without_git() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(p.join("a"), vec![0u8; 10]).unwrap();
        fs::create_dir_all(p.join("x/y")).unwrap();
        fs::write(p.join("x/y/b"), vec![0u8; 20]).unwrap();
        // Not a repo for git (no HEAD etc.), but skipped by the walk.
        fs::create_dir(p.join(".git")).unwrap();
        fs::write(p.join(".git/big"), vec![0u8; 5000]).unwrap();
        assert_eq!(walk_size(p), 30);
    }

    /// The test temp dir here is ext4 or tmpfs, neither of which clones;
    /// on a filesystem that might (Btrfs, XFS, APFS...), say so and skip.
    #[test]
    fn probe_reports_no_clone_on_ext4_or_tmpfs() {
        let dir = tempfile::tempdir().unwrap();
        let got = probe(dir.path());
        let fs_name = got.filesystem.to_ascii_lowercase();
        if !matches!(
            fs_name.as_str(),
            "ext4" | "ext3" | "ext2" | "tmpfs" | "ntfs"
        ) {
            eprintln!("skipped: temp dir is on {fs_name:?}, which may clone");
            return;
        }
        assert!(!got.can_clone, "{fs_name} can't clone");
        assert!(!got.volume.is_empty());
        assert!(got.free_bytes.is_some());
        // The scratch files are gone again.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// tmpfs explicitly (the temp dir above is usually ext4): `/dev/shm`
    /// on Linux. The clone answer holds even where the volume isn't
    /// listed; skipped where there's no writable tmpfs there.
    #[cfg(target_os = "linux")]
    #[test]
    fn probe_reports_no_clone_on_tmpfs() {
        let Ok(dir) = tempfile::tempdir_in("/dev/shm") else {
            eprintln!("skipped: no writable /dev/shm");
            return;
        };
        let got = probe(dir.path());
        if got.filesystem != "tmpfs" {
            eprintln!("skipped: /dev/shm is {:?}, not tmpfs", got.filesystem);
            return;
        }
        assert!(!got.can_clone, "tmpfs can't clone");
        // The scratch files are gone again.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn mount_of_picks_the_longest_mount_point_above_the_path() {
        let mounts = "/dev/md3 / ext4 rw 0 0\n\
                      tmpfs /dev/shm tmpfs rw 0 0\n\
                      /dev/sdb1 /mnt/my\\040data xfs rw 0 0\n\
                      /dev/sdc1 /mnt/my\\040data btrfs rw 0 0\n";
        let at = |p: &str| mount_of(mounts, Path::new(p));
        assert_eq!(at("/dev/shm/x"), Some(("/dev/shm".into(), "tmpfs".into())));
        assert_eq!(at("/dev/shmx"), Some(("/".into(), "ext4".into())));
        // Escaped space; the later mount over the same point wins.
        assert_eq!(
            at("/mnt/my data/proj"),
            Some(("/mnt/my data".into(), "btrfs".into()))
        );
        assert_eq!(at("/home/u"), Some(("/".into(), "ext4".into())));
        assert_eq!(mount_of("", Path::new("/x")), None);
    }

    #[test]
    fn cache_answers_at_once_then_reports_the_background_probe() {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let calls = Arc::new(Mutex::new(0u32));
        let counted = Arc::clone(&calls);
        let fake = move |_: &Path| {
            *counted.lock().unwrap() += 1;
            Probe {
                filesystem: "ext4".into(),
                volume: "/".into(),
                can_clone: false,
                checkout_bytes: 42,
                free_bytes: Some(7),
            }
        };
        let cache = StorageCache::with(
            Box::new(move |id, p| {
                tx.lock()
                    .unwrap()
                    .send((id.to_string(), p.clone()))
                    .unwrap()
            }),
            Arc::new(fake),
            Duration::from_secs(3600),
        );
        let path = Path::new("/nowhere/proj");
        assert_eq!(cache.get("proj", path), None);
        // A second ask while the first is queued doesn't queue another.
        let _ = cache.get("proj", path);
        let (id, p) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(id, "proj");
        assert_eq!(p.checkout_bytes, 42);
        assert_eq!(cache.get("proj", path), Some(p));
        assert_eq!(*calls.lock().unwrap(), 1, "fresh: not probed again");

        cache.invalidate(path);
        assert!(
            cache.get("proj", path).is_some(),
            "stale value still served"
        );
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(*calls.lock().unwrap(), 2);
    }
}
