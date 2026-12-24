//! Marking folders as trusted for Claude Code, so sessions don't stop at
//! its "Do you trust this folder?" prompt (whose default is "No, exit").
//!
//! Claude keeps trust in its global config (`~/.claude.json`, or
//! `$CLAUDE_CONFIG_DIR/.claude.json`) as
//! `projects["<abs path>"].hasTrustDialogAccepted = true`, keyed on the
//! main repository root (a linked worktree resolves to the repo it was
//! added from). vibed only ever sets it with the user's consent: creating a
//! project in the IDE, or adding one with "Trust this folder" ticked; a
//! session's worktree is added as a fallback only when its project root is
//! already trusted.
//!
//! The file is Claude's and Claude rewrites it often, so an update is
//! careful: read it, change only that one key (everything else kept as is,
//! key order included), write a temp file in the same directory with the
//! same permissions, check the file didn't change meanwhile, rename it
//! over, then re-read to confirm; a lost race is retried. A file that isn't
//! valid JSON is never overwritten. A symlinked config is written at its
//! target (even a not-yet-existing one), never over the link.
//!
//! Without a lock shared with Claude there is still a tiny window: if
//! Claude rewrites the file between our "unchanged?" check and our rename
//! (microseconds), its change is lost, and if it writes back a copy it read
//! before our rename, our key is (the re-read catches that one and
//! retries). The first is the price of not locking a file Claude never
//! locks either; it only ever costs Claude one of its own bookkeeping
//! updates, which it repeats.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{Map, Value, json};

/// The per-project flag Claude Code checks.
pub const TRUST_KEY: &str = "hasTrustDialogAccepted";
/// Attempts before giving up on a file that keeps changing under us.
const ATTEMPTS: usize = 5;
const RETRY_DELAY: Duration = Duration::from_millis(50);

/// Claude Code's global config file: `$CLAUDE_CONFIG_DIR/.claude.json`,
/// else `$HOME/.claude.json` (`%USERPROFILE%` on Windows).
pub fn default_config_file() -> Option<PathBuf> {
    let nonempty = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    if let Some(dir) = nonempty("CLAUDE_CONFIG_DIR") {
        return Some(PathBuf::from(dir).join(".claude.json"));
    }
    nonempty(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(|h| PathBuf::from(h).join(".claude.json"))
}

/// The keys `dir` is stored under: as given and, if different, canonical.
/// On Windows: as given and with `/` separators (Claude's own spelling),
/// since `canonicalize` returns `\\?\` paths no one else uses.
fn keys(dir: &Path) -> Vec<String> {
    let mut keys = vec![dir.to_string_lossy().into_owned()];
    let mut add = |k: String| {
        if !keys.contains(&k) {
            keys.push(k);
        }
    };
    if cfg!(windows) {
        add(keys_slashed(&dir.to_string_lossy()));
    } else if let Ok(c) = fs::canonicalize(dir) {
        add(c.to_string_lossy().into_owned());
    }
    keys
}

/// A Windows path with `/` separators.
fn keys_slashed(path: &str) -> String {
    path.replace('\\', "/")
}

fn trusted_in(v: &Value, key: &str) -> bool {
    v.get("projects")
        .and_then(|p| p.get(key))
        .and_then(|p| p.get(TRUST_KEY))
        .and_then(Value::as_bool)
        == Some(true)
}

/// Whether Claude Code trusts `dir` according to `file`.
pub fn is_trusted(file: &Path, dir: &Path) -> bool {
    let Ok(bytes) = fs::read(file) else {
        return false;
    };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    keys(dir).iter().any(|k| trusted_in(&v, k))
}

/// `file` with symlinks followed (with `read_link`, so a link to a file
/// that doesn't exist yet still resolves to where it would be).
fn resolve_links(file: &Path) -> PathBuf {
    let mut p = file.to_path_buf();
    for _ in 0..16 {
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => match fs::read_link(&p) {
                Ok(t) if t.is_absolute() => p = t,
                Ok(t) => p = p.parent().unwrap_or(Path::new("/")).join(t),
                Err(_) => break,
            },
            _ => break,
        }
    }
    p
}

/// Length and mtime: enough to notice that Claude rewrote the file.
fn signature(path: &Path) -> Option<(u64, SystemTime)> {
    let m = fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()?))
}

/// On Windows, opening or renaming over a file that another process has
/// open (or is mid-rename) fails with "Access is denied": a lost race, not
/// a real permission problem.
fn in_use(e: &io::Error) -> bool {
    cfg!(windows) && e.kind() == io::ErrorKind::PermissionDenied
}

/// Mark every dir in `dirs` trusted in `file` (see the module docs). Ok
/// once a re-read shows all of them trusted.
pub fn trust(file: &Path, dirs: &[PathBuf]) -> io::Result<()> {
    let keys: Vec<String> = dirs.iter().flat_map(|d| keys(d)).collect();
    update(
        file,
        &format!("mark {} trusted", keys.join(", ")),
        |v| keys.iter().all(|k| trusted_in(v, k)),
        |projects| {
            for k in &keys {
                let entry = projects
                    .entry(k.clone())
                    .or_insert_with(|| Value::Object(Map::new()));
                if !entry.is_object() {
                    *entry = Value::Object(Map::new());
                }
                entry
                    .as_object_mut()
                    .expect("just made an object")
                    .insert(TRUST_KEY.into(), Value::Bool(true));
            }
        },
    )
}

/// Remove from `file` every project entry whose key `stale` picks (e.g.
/// folders vibed trusted for a while and has since deleted), the same
/// careful way [`trust`] writes. Ok once a re-read shows none left; a
/// missing file has none.
pub fn forget(file: &Path, stale: impl Fn(&str) -> bool) -> io::Result<()> {
    let any_stale = |v: &Value| {
        v.get("projects")
            .and_then(Value::as_object)
            .is_some_and(|p| p.keys().any(|k| stale(k)))
    };
    if !resolve_links(file).exists() {
        return Ok(());
    }
    update(
        file,
        "forget folders",
        |v| !any_stale(v),
        |projects| projects.retain(|k, _| !stale(k)),
    )
}

/// Read `file` (following links), and unless `done` already holds, change
/// its `projects` object with `apply` and write it back (see the module
/// docs), until a re-read shows `done`. `what` names the change in errors.
fn update(
    file: &Path,
    what: &str,
    done: impl Fn(&Value) -> bool,
    mut apply: impl FnMut(&mut Map<String, Value>),
) -> io::Result<()> {
    // Write where a symlinked config really lives, not over the link.
    let target = resolve_links(file);
    let reread = || -> Option<Value> { serde_json::from_slice(&fs::read(&target).ok()?).ok() };
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(RETRY_DELAY);
        }
        let before = signature(&target);
        let mut v: Value = match fs::read(&target) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{} is not valid JSON; not touching it: {e}",
                        target.display()
                    ),
                )
            })?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => json!({}),
            Err(e) if in_use(&e) => continue,
            Err(e) => return Err(e),
        };
        if done(&v) {
            return Ok(());
        }
        let Some(root) = v.as_object_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is not a JSON object; not touching it", target.display()),
            ));
        };
        let projects = root
            .entry("projects")
            .or_insert_with(|| Value::Object(Map::new()));
        if !projects.is_object() {
            *projects = Value::Object(Map::new());
        }
        apply(projects.as_object_mut().expect("just made an object"));
        let mut bytes = serde_json::to_vec_pretty(&v).map_err(io::Error::other)?;
        bytes.push(b'\n');
        let dir = target.parent().unwrap_or(Path::new("."));
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(&bytes)?;
        tmp.as_file().sync_all()?;
        if let Ok(meta) = fs::metadata(&target) {
            fs::set_permissions(tmp.path(), meta.permissions())?;
        }
        // Claude rewrote it while we were at it: start over from its version.
        if signature(&target) != before {
            continue;
        }
        match tmp.persist(&target) {
            Ok(_) => {}
            // Someone has it open (or is renaming over it) right now.
            Err(e) if in_use(&e.error) => continue,
            Err(e) => return Err(e.error),
        }
        // A concurrent writer may still have renamed its own copy over ours.
        if reread().is_some_and(|v| done(&v)) {
            return Ok(());
        }
    }
    Err(io::Error::other(format!(
        "{} kept changing; could not {what}",
        target.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_one_key_and_keeps_everything_else_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join(".claude.json");
        let original = r#"{
  "numStartups": 42,
  "zeta": {"b": 1, "a": [1, 2.5, "x"]},
  "projects": {
    "/other": {"allowedTools": [], "hasTrustDialogAccepted": false},
    "/repo": {"lastCost": 0.25, "mcpServers": {}}
  },
  "alpha": "ünïcode"
}"#;
        fs::write(&file, original).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        }
        trust(&file, &[PathBuf::from("/repo"), PathBuf::from("/new")]).unwrap();

        let text = fs::read_to_string(&file).unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        // Order of the top-level and nested keys is kept.
        let top: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(top, ["numStartups", "zeta", "projects", "alpha"]);
        let zeta: Vec<&str> = v["zeta"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(zeta, ["b", "a"]);
        assert_eq!(v["zeta"]["a"], json!([1, 2.5, "x"]));
        assert_eq!(v["alpha"], "ünïcode");
        assert_eq!(v["projects"]["/repo"]["lastCost"], 0.25);
        assert_eq!(v["projects"]["/repo"][TRUST_KEY], true);
        assert_eq!(v["projects"]["/new"][TRUST_KEY], true);
        // Untouched entries stay untouched (even an explicit false).
        assert_eq!(v["projects"]["/other"][TRUST_KEY], false);
        assert!(is_trusted(&file, Path::new("/repo")));
        assert!(!is_trusted(&file, Path::new("/other")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o640
            );
        }
        // No temp files left behind.
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);

        // Already trusted: the file isn't rewritten.
        let mtime = fs::metadata(&file).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        trust(&file, &[PathBuf::from("/repo")]).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), mtime);
    }

    #[test]
    fn forget_removes_only_the_picked_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join(".claude.json");
        forget(&file, |_| true).unwrap();
        assert!(!file.exists());
        fs::write(
            &file,
            r#"{"a": 1, "projects": {"/s/1": {"x": 1}, "/repo": {"y": 2}, "/s/2": {}}}"#,
        )
        .unwrap();
        forget(&file, |k| k.starts_with("/s/")).unwrap();
        let v: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(v, json!({"a": 1, "projects": {"/repo": {"y": 2}}}));
        // Nothing to forget: the file isn't rewritten.
        let mtime = fs::metadata(&file).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        forget(&file, |k| k.starts_with("/s/")).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), mtime);
    }

    #[test]
    fn windows_keys_use_forward_slashes_too() {
        assert_eq!(keys_slashed(r"C:\Users\me\repo"), "C:/Users/me/repo");
        assert_eq!(keys_slashed("/home/u"), "/home/u");
    }

    #[test]
    fn missing_file_is_created_and_broken_file_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join(".claude.json");
        trust(&file, &[PathBuf::from("/p")]).unwrap();
        assert!(is_trusted(&file, Path::new("/p")));

        fs::write(&file, "{ not json").unwrap();
        let err = trust(&file, &[PathBuf::from("/p")]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&file).unwrap(), "{ not json");
        fs::write(&file, "[1, 2]").unwrap();
        assert!(trust(&file, &[PathBuf::from("/p")]).is_err());
        assert!(!is_trusted(
            &tmp.path().join("missing.json"),
            Path::new("/p")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_config_is_updated_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real.json");
        fs::write(&real, "{}").unwrap();
        let link = tmp.path().join(".claude.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        trust(&link, &[PathBuf::from("/p")]).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(is_trusted(&real, Path::new("/p")));

        // A dangling (relative) link: the target is created, the link kept.
        let dangling = tmp.path().join("dangling.json");
        std::os::unix::fs::symlink("sub/target.json", &dangling).unwrap();
        fs::create_dir(tmp.path().join("sub")).unwrap();
        trust(&dangling, &[PathBuf::from("/q")]).unwrap();
        assert!(
            fs::symlink_metadata(&dangling)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(is_trusted(
            &tmp.path().join("sub/target.json"),
            Path::new("/q")
        ));
    }

    #[test]
    fn concurrent_rewrites_are_retried() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join(".claude.json");
        fs::write(&file, r#"{"n": 0}"#).unwrap();
        // A "Claude" rewriting the whole file (without our key) in a loop.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let (file, stop) = (file.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut n = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) && n < 3 {
                    std::thread::sleep(Duration::from_millis(5));
                    // Like ours, its read or rename can lose a race on Windows.
                    let Ok(bytes) = fs::read(&file) else { continue };
                    let mut v: Value = serde_json::from_slice(&bytes).unwrap();
                    v["n"] = json!(n);
                    let tmp = file.with_extension("w");
                    fs::write(&tmp, serde_json::to_vec(&v).unwrap()).unwrap();
                    if fs::rename(&tmp, &file).is_ok() {
                        n += 1;
                    }
                }
            })
        };
        trust(&file, &[PathBuf::from("/p")]).unwrap();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.join().unwrap();
        // Our write landed after the writer's last one, or was redone.
        trust(&file, &[PathBuf::from("/p")]).unwrap();
        assert!(is_trusted(&file, Path::new("/p")));
    }
}
