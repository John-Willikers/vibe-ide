//! Copy-on-write worktrees: a new worktree whose files are block clones of
//! the main checkout's (see [`crate::clone`]), so it only takes disk space
//! for the files that differ.
//!
//! 1. `git worktree add --no-checkout` makes the worktree with nothing in it.
//! 2. Every regular file whose blob and mode are the same in the base commit
//!    and in the main checkout's index, and that the main checkout doesn't
//!    report as modified, is cloned from the main checkout (keeping its
//!    mtime).
//! 3. `git read-tree <base>` builds the worktree's index; the stat data of
//!    each cloned entry is then written into it by hand (mtime and size from
//!    the main checkout's index entry, the rest from the clone), so git
//!    trusts the clones without hashing them.
//! 4. `git checkout-index` writes everything else (changed since base,
//!    modified in the main checkout, symlinks, submodules, clones that
//!    didn't match).
//!
//! A cloned entry is only stamped clean when the clone's mtime and size are
//! the ones main's index recorded: a file edited in the main checkout after
//! git last looked at it is checked out instead.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::{GitError, Result, command_error, run, run_raw, run_with_stdin};

/// What [`create_worktree_cloned`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CloneStats {
    /// Files cloned from the main checkout.
    pub cloned_files: u64,
    /// Their total size (logical bytes, not disk use).
    pub cloned_bytes: u64,
    /// Index entries written by `git checkout-index` instead.
    pub checked_out: u64,
}

/// Index-entry flags `git ls-files --debug` prints: not checked out
/// (sparse checkout), or added with `git add -N`.
const CE_SKIP_WORKTREE: u32 = 1 << 30;
const CE_INTENT_TO_ADD: u32 = 1 << 29;

/// SHA-1 object ids only: the index layout below assumes 20-byte ids.
const OID_HEX_LEN: usize = 40;
const OID_LEN: usize = 20;

/// Create the worktree at `worktree_path` on new branch `branch` at commit
/// `base_oid`, cloning unchanged files from `repo`'s main checkout. The
/// caller has checked the refs, that the branch doesn't exist yet, and
/// created `worktree_path`'s parent. On error, the worktree and branch are
/// removed again when this made them (an error from `git worktree add`
/// itself leaves things as they were).
pub fn create_worktree_cloned(
    repo: &Path,
    worktree_path: &Path,
    branch: &str,
    base_oid: &str,
) -> Result<CloneStats> {
    if base_oid.len() != OID_HEX_LEN {
        return Err(GitError::Parse(format!(
            "not a SHA-1 commit id: {base_oid} (only SHA-1 repos are cloned)"
        )));
    }
    let args: [&OsStr; 8] = [
        "worktree".as_ref(),
        "add".as_ref(),
        "-q".as_ref(),
        "--no-checkout".as_ref(),
        "-b".as_ref(),
        branch.as_ref(),
        worktree_path.as_os_str(),
        base_oid.as_ref(),
    ];
    let out = run_with_stdin(
        repo,
        &args,
        b"",
        &[("GIT_LFS_SKIP_SMUDGE", OsStr::new("1"))],
    )?;
    if !out.status.success() {
        return Err(command_error(repo, &args, &out));
    }
    match fill(repo, worktree_path, base_oid) {
        Ok(stats) => Ok(stats),
        Err(e) => {
            use crate::GitBackend;
            let cleanup = crate::CliGit.remove_worktree(repo, worktree_path, Some(branch), true);
            match cleanup {
                Ok(left) if left.is_empty() => Err(e),
                Ok(left) => Err(GitError::Parse(format!(
                    "{e}; and {} files of the half-made worktree are left",
                    left.len()
                ))),
                Err(c) => Err(GitError::Parse(format!(
                    "{e}; and removing the half-made worktree failed: {c}"
                ))),
            }
        }
    }
}

/// Steps 2 to 4 of the module docs, in the worktree `git worktree add
/// --no-checkout` just made.
fn fill(repo: &Path, wt: &Path, base_oid: &str) -> Result<CloneStats> {
    let base = list_tree(repo, base_oid)?;
    let main = list_index(repo)?;
    let dirty: std::collections::HashSet<Vec<u8>> =
        run(repo, &["diff-files", "--name-only", "-z"])?
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(<[u8]>::to_vec)
            .collect();
    // Entries git stamped at or after its index was written are "racily
    // clean" in main: their content wasn't necessarily checked.
    let main_index = git_path(repo, "index")?;
    let index_mtime = fs::metadata(&main_index)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());

    let mut stats = CloneStats::default();
    let mut cloned: HashMap<Vec<u8>, Stat> = HashMap::new();
    let mut made_dirs: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for (path, (mode, oid)) in &base {
        if !matches!(mode.as_str(), "100644" | "100755") || dirty.contains(path) {
            continue;
        }
        let Some(m) = main.get(path) else {
            continue;
        };
        let racy = u64::from(m.stat.mtime_s) >= index_mtime;
        if m.mode != *mode
            || m.oid != *oid
            || m.flags & (CE_SKIP_WORKTREE | CE_INTENT_TO_ADD) != 0
            || racy
        {
            continue;
        }
        let Ok(rel) = rel_path(path) else {
            continue;
        };
        let src = repo.join(&rel);
        let dst = wt.join(&rel);
        // Never through a link: the index entry is a regular file.
        if !fs::symlink_metadata(&src).is_ok_and(|s| s.file_type().is_file()) {
            continue;
        }
        if let Some(dir) = dst.parent()
            && !made_dirs.contains(dir)
        {
            fs::create_dir_all(dir)?;
            made_dirs.insert(dir.to_path_buf());
        }
        if crate::clone::clone_file_with_times(&src, &dst).is_err() {
            let _ = fs::remove_file(&dst);
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&dst) else {
            continue;
        };
        let clone = Stat::of(&meta);
        // What main's index recorded is what `diff-files` vouched for: the
        // clone must be that very file version.
        let nsec_ok = m.stat.mtime_ns == 0 || m.stat.mtime_ns == clone.mtime_ns;
        if clone.mtime_s != m.stat.mtime_s || !nsec_ok || clone.size != m.stat.size {
            // Changed since; it's checked out over this clone below.
            let _ = fs::remove_file(&dst);
            continue;
        }
        stats.cloned_files += 1;
        stats.cloned_bytes += meta.len();
        cloned.insert(
            path.clone(),
            Stat {
                mtime_s: m.stat.mtime_s,
                mtime_ns: m.stat.mtime_ns,
                size: m.stat.size,
                ..clone
            },
        );
    }

    // A plain v2 index, whatever the repo's settings, so it can be patched.
    let read_tree = [
        "-c",
        "index.version=2",
        "-c",
        "feature.manyFiles=false",
        "-c",
        "core.splitIndex=false",
        "-c",
        "index.sparse=false",
        "-c",
        "index.skipHash=false",
        "read-tree",
        base_oid,
    ];
    run(wt, &read_tree)?;
    let index_path = git_path(wt, "index")?;
    let bytes = fs::read(&index_path)?;
    let (patched, rest) = patch_index(&bytes, &cloned)?;
    let tmp = index_path.with_extension("vibe-tmp");
    fs::write(&tmp, &patched)?;
    fs::rename(&tmp, &index_path)?;

    stats.checked_out = rest.len() as u64;
    if !rest.is_empty() {
        let mut list = Vec::new();
        for p in &rest {
            list.extend_from_slice(p);
            list.push(0);
        }
        let args = ["checkout-index", "-u", "-f", "-z", "--stdin"];
        let out = run_with_stdin(wt, &args, &list, &[])?;
        if !out.status.success() {
            return Err(command_error(wt, &args, &out));
        }
    }
    // `git worktree add` runs this hook (Git LFS installs one); with
    // `--no-checkout` it didn't.
    let zero = "0".repeat(OID_HEX_LEN);
    let hook = [
        "hook",
        "run",
        "--ignore-missing",
        "post-checkout",
        "--",
        &zero,
        base_oid,
        "1",
    ];
    if let Ok(out) = run_raw(wt, &hook)
        && !out.status.success()
    {
        eprintln!(
            "vibed: post-checkout hook in {} failed: {}",
            wt.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(stats)
}

/// `git rev-parse --git-path <name>` in `dir`, absolute.
fn git_path(dir: &Path, name: &str) -> Result<PathBuf> {
    let out = run(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-path", name],
    )?;
    let s = String::from_utf8_lossy(&out).trim().to_string();
    if s.is_empty() {
        return Err(GitError::Parse(format!("no git path for {name}")));
    }
    Ok(PathBuf::from(s))
}

/// A path git printed (`/`-separated bytes) as a relative `PathBuf`.
fn rel_path(path: &[u8]) -> Result<PathBuf> {
    let bad = || GitError::Parse(format!("odd path: {}", String::from_utf8_lossy(path)));
    #[cfg(unix)]
    let p = {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(OsStr::from_bytes(path))
    };
    #[cfg(not(unix))]
    let p = PathBuf::from(std::str::from_utf8(path).map_err(|_| bad())?);
    // git never lists these, but a path that could leave the worktree must
    // not be written.
    let ok = !p.is_absolute()
        && p.components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
    if ok { Ok(p) } else { Err(bad()) }
}

/// A base-tree entry: path, (mode, oid).
type TreeEntry = (Vec<u8>, (String, String));

/// `git ls-tree -r -z <commit>`: path → (mode, oid), blobs and submodules.
fn list_tree(repo: &Path, commit: &str) -> Result<Vec<TreeEntry>> {
    let out = run(repo, &["ls-tree", "-r", "-z", "--full-tree", commit])?;
    let mut list = Vec::new();
    for rec in out.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        // `<mode> SP <type> SP <oid> TAB <path>`
        let tab = rec
            .iter()
            .position(|&b| b == b'\t')
            .ok_or_else(|| GitError::Parse("ls-tree line without a tab".into()))?;
        let head = String::from_utf8_lossy(&rec[..tab]);
        let mut parts = head.split(' ');
        let (Some(mode), Some(_), Some(oid)) = (parts.next(), parts.next(), parts.next()) else {
            return Err(GitError::Parse(format!("ls-tree line: {head}")));
        };
        list.push((rec[tab + 1..].to_vec(), (mode.to_string(), oid.to_string())));
    }
    Ok(list)
}

/// One stage-0 entry of the main checkout's index.
#[derive(Debug, Clone)]
struct MainEntry {
    mode: String,
    oid: String,
    flags: u32,
    stat: Stat,
}

/// Index stat data, as git stores it (32-bit fields).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Stat {
    ctime_s: u32,
    ctime_ns: u32,
    mtime_s: u32,
    mtime_ns: u32,
    dev: u32,
    ino: u32,
    uid: u32,
    gid: u32,
    size: u32,
}

impl Stat {
    /// The stat data git itself would record for this file. Truncated to
    /// 32 bits the way git does.
    #[cfg(unix)]
    fn of(meta: &fs::Metadata) -> Stat {
        use std::os::unix::fs::MetadataExt;
        Stat {
            ctime_s: meta.ctime() as u32,
            ctime_ns: meta.ctime_nsec() as u32,
            mtime_s: meta.mtime() as u32,
            mtime_ns: meta.mtime_nsec() as u32,
            dev: meta.dev() as u32,
            ino: meta.ino() as u32,
            uid: meta.uid(),
            gid: meta.gid(),
            size: meta.size() as u32,
        }
    }

    /// Git for Windows: ctime is the creation time; no inode, device or
    /// owner.
    #[cfg(not(unix))]
    fn of(meta: &fs::Metadata) -> Stat {
        let split = |t: std::io::Result<std::time::SystemTime>| {
            t.ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or((0, 0), |d| (d.as_secs() as u32, d.subsec_nanos()))
        };
        let (ctime_s, ctime_ns) = split(meta.created());
        let (mtime_s, mtime_ns) = split(meta.modified());
        Stat {
            ctime_s,
            ctime_ns,
            mtime_s,
            mtime_ns,
            size: meta.len() as u32,
            ..Stat::default()
        }
    }
}

/// The main checkout's stage-0 index entries with their stat data, from
/// `git ls-files -s --debug -z` (works with every index format).
fn list_index(repo: &Path) -> Result<HashMap<Vec<u8>, MainEntry>> {
    let out = run(repo, &["ls-files", "-s", "--debug", "-z"])?;
    parse_ls_files_debug(&out)
}

/// Parse `ls-files -s --debug -z`: per entry `<mode> <oid> <stage>\t<path>`,
/// a NUL, then five `\n`-terminated lines of stat data.
fn parse_ls_files_debug(out: &[u8]) -> Result<HashMap<Vec<u8>, MainEntry>> {
    let bad = |what: &str| GitError::Parse(format!("ls-files --debug: {what}"));
    let mut map = HashMap::new();
    let mut rest = out;
    while !rest.is_empty() {
        let nul = rest
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| bad("no NUL"))?;
        let rec = &rest[..nul];
        rest = &rest[nul + 1..];
        let mut lines = Vec::with_capacity(5);
        for _ in 0..5 {
            let nl = rest
                .iter()
                .position(|&b| b == b'\n')
                .ok_or_else(|| bad("short stat"))?;
            lines.push(String::from_utf8_lossy(&rest[..nl]).into_owned());
            rest = &rest[nl + 1..];
        }
        let tab = rec
            .iter()
            .position(|&b| b == b'\t')
            .ok_or_else(|| bad("no tab"))?;
        let head = String::from_utf8_lossy(&rec[..tab]);
        let mut parts = head.split(' ');
        let (Some(mode), Some(oid), Some(stage)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(bad(&head));
        };
        // `name: a:b` / `name: a<TAB>name: b`: all numbers, in order.
        let nums = |line: &str, hex_last: bool| -> Result<Vec<u64>> {
            let fields: Vec<&str> = line
                .split(['\t', ' '])
                .filter(|f| !f.is_empty() && !f.ends_with(':'))
                .flat_map(|f| f.split(':'))
                .collect();
            fields
                .iter()
                .enumerate()
                .map(|(i, f)| {
                    let radix = if hex_last && i + 1 == fields.len() {
                        16
                    } else {
                        10
                    };
                    u64::from_str_radix(f, radix).map_err(|_| bad(line))
                })
                .collect()
        };
        let ctime = nums(&lines[0], false)?;
        let mtime = nums(&lines[1], false)?;
        let devino = nums(&lines[2], false)?;
        let uidgid = nums(&lines[3], false)?;
        let sizeflags = nums(&lines[4], true)?;
        let all = [&ctime, &mtime, &devino, &uidgid, &sizeflags];
        if all.iter().any(|v| v.len() != 2) {
            return Err(bad("stat fields"));
        }
        if stage != "0" {
            continue;
        }
        map.insert(
            rec[tab + 1..].to_vec(),
            MainEntry {
                mode: mode.to_string(),
                oid: oid.to_string(),
                flags: sizeflags[1] as u32,
                stat: Stat {
                    ctime_s: ctime[0] as u32,
                    ctime_ns: ctime[1] as u32,
                    mtime_s: mtime[0] as u32,
                    mtime_ns: mtime[1] as u32,
                    dev: devino[0] as u32,
                    ino: devino[1] as u32,
                    uid: uidgid[0] as u32,
                    gid: uidgid[1] as u32,
                    size: sizeflags[0] as u32,
                },
            },
        );
    }
    Ok(map)
}

/// Write `stats` into the matching entries of a v2/v3 SHA-1 index, drop its
/// extensions and re-seal it. Returns the new index and the paths of the
/// entries left without stat data (to be checked out).
fn patch_index(bytes: &[u8], stats: &HashMap<Vec<u8>, Stat>) -> Result<(Vec<u8>, Vec<Vec<u8>>)> {
    let bad = |what: &str| GitError::Parse(format!("worktree index: {what}"));
    let u32_at = |b: &[u8], at: usize| -> Result<u32> {
        b.get(at..at + 4)
            .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
            .ok_or_else(|| bad("truncated"))
    };
    if bytes.len() < 12 + OID_LEN || &bytes[..4] != b"DIRC" {
        return Err(bad("not an index"));
    }
    let version = u32_at(bytes, 4)?;
    if !(2..=3).contains(&version) {
        return Err(bad(&format!("version {version}")));
    }
    let count = u32_at(bytes, 8)? as usize;
    let mut out = bytes[..12].to_vec();
    let mut rest = Vec::new();
    let mut at = 12;
    for _ in 0..count {
        let flags_at = at + 40 + OID_LEN;
        let flags = bytes
            .get(flags_at..flags_at + 2)
            .map(|s| u16::from_be_bytes([s[0], s[1]]))
            .ok_or_else(|| bad("truncated entry"))?;
        let extended = version >= 3 && flags & 0x4000 != 0;
        let name_at = flags_at + 2 + if extended { 2 } else { 0 };
        let name_len = match usize::from(flags & 0x0fff) {
            0x0fff => bytes
                .get(name_at..)
                .and_then(|s| s.iter().position(|&b| b == 0))
                .ok_or_else(|| bad("unterminated name"))?,
            n => n,
        };
        // 1 to 8 NULs pad each entry to a multiple of 8 bytes.
        let len = (name_at - at + name_len + 8) & !7;
        let entry = bytes
            .get(at..at + len)
            .ok_or_else(|| bad("truncated entry"))?;
        let name = &bytes[name_at..name_at + name_len];
        let mut entry = entry.to_vec();
        match stats.get(name) {
            Some(s) => {
                let put = |e: &mut Vec<u8>, off: usize, v: u32| {
                    e[off..off + 4].copy_from_slice(&v.to_be_bytes())
                };
                put(&mut entry, 0, s.ctime_s);
                put(&mut entry, 4, s.ctime_ns);
                put(&mut entry, 8, s.mtime_s);
                put(&mut entry, 12, s.mtime_ns);
                put(&mut entry, 16, s.dev);
                put(&mut entry, 20, s.ino);
                // 24: the mode, from the base tree.
                put(&mut entry, 28, s.uid);
                put(&mut entry, 32, s.gid);
                put(&mut entry, 36, s.size);
            }
            None => rest.push(name.to_vec()),
        }
        out.extend_from_slice(&entry);
        at += len;
    }
    // Extensions (cache tree and the like) are optional and may go, but not
    // ones the entries depend on.
    let end = bytes.len() - OID_LEN;
    let mut ext = at;
    while ext + 8 <= end {
        let sig = &bytes[ext..ext + 4];
        if sig == b"link" || sig == b"sdir" {
            return Err(bad("split or sparse index"));
        }
        ext += 8 + u32_at(bytes, ext + 4)? as usize;
    }
    if ext != end {
        return Err(bad("trailing bytes"));
    }
    let digest = sha1_smol::Sha1::from(&out).digest().bytes();
    out.extend_from_slice(&digest);
    Ok((out, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ls_files_debug_records() {
        let out = b"100644 7a6c693b928086949305bbfd908cbfb3999cc2a0 0\tCargo.toml\0  ctime: 1798526663:842816442\n  mtime: 1798526663:842816443\n  dev: 2307\tino: 6690247\n  uid: 1000\tgid: 1000\n  size: 5220\tflags: 40000000\n100755 5de72abfdeac9ba2c723e7b522381fd5b40c60f9 2\tx y\0  ctime: 1:2\n  mtime: 3:4\n  dev: 5\tino: 6\n  uid: 7\tgid: 8\n  size: 9\tflags: 0\n";
        let map = parse_ls_files_debug(out).unwrap();
        assert_eq!(map.len(), 1, "stage 2 is skipped");
        let e = &map[&b"Cargo.toml".to_vec()];
        assert_eq!(e.mode, "100644");
        assert_eq!(e.oid, "7a6c693b928086949305bbfd908cbfb3999cc2a0");
        assert_eq!(e.flags, CE_SKIP_WORKTREE);
        assert_eq!(
            e.stat,
            Stat {
                ctime_s: 1798526663,
                ctime_ns: 842816442,
                mtime_s: 1798526663,
                mtime_ns: 842816443,
                dev: 2307,
                ino: 6690247,
                uid: 1000,
                gid: 1000,
                size: 5220,
            }
        );
        assert!(parse_ls_files_debug(b"100644 x 0\tp\0  ctime: 1:2\n").is_err());
    }

    #[test]
    fn rel_paths_stay_inside() {
        assert_eq!(rel_path(b"a/b.txt").unwrap(), PathBuf::from("a/b.txt"));
        assert!(rel_path(b"../x").is_err());
        assert!(rel_path(b"/etc/passwd").is_err());
        assert!(rel_path(b"a/./b").is_ok());
    }

    #[test]
    fn rejects_what_it_cannot_patch() {
        assert!(patch_index(b"nope", &HashMap::new()).is_err());
        let mut v4 = b"DIRC\0\0\0\x04\0\0\0\0".to_vec();
        v4.extend_from_slice(&[0; OID_LEN]);
        assert!(patch_index(&v4, &HashMap::new()).is_err());
        let mut empty = b"DIRC\0\0\0\x02\0\0\0\0".to_vec();
        empty.extend_from_slice(&[0; OID_LEN]);
        let (out, rest) = patch_index(&empty, &HashMap::new()).unwrap();
        assert!(rest.is_empty());
        assert_eq!(&out[..12], &empty[..12]);
        assert_eq!(
            &out[12..],
            sha1_smol::Sha1::from(&empty[..12]).digest().bytes()
        );
    }
}
